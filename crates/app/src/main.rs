//! spread — スキャン本の見開き閲覧・編集アプリ（M4: 編集ツールバー + 一括適用）
//!
//! 使い方: app <画像ファイルまたはディレクトリ>...
//! ディレクトリを渡すと直下の画像を自然順でページとして取り込む。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use std::sync::mpsc::TryRecvError;

use gpui::{
    actions, anchored, deferred, div, img, AnyElement, App, Application, Bounds, ClickEvent,
    Context, CursorStyle, DragMoveEvent, FocusHandle, Focusable, KeyBinding, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, PathPromptOptions, Point, Pixels,
    Render, RenderImage, ScrollHandle, ScrollWheelEvent, SharedString, TitlebarOptions, Window,
    WindowBounds, WindowOptions, prelude::*, px, rgb, rgba, size,
};
use model::book::{Book, PageId};
use model::export::{
    ExportError, ExportFormat, ExportImageFormat, ExportOptions, FreezeResult, PngLevel,
    compute_align_shifts, compute_freeze, compute_warp_shifts, estimate_export_size,
    export_book_snapshot, freeze_page_now,
};
use model::load::{load_book_from, load_book_from_args};
use model::deskew::{
    estimate_horiz_line_y, estimate_horiz_line_y_near, estimate_line_angle_with, estimate_line_curve,
    straighten_degrees_to, DeskewPrecision, LineOrientation, ALIGN_SEARCH_BAND,
};
use model::ops::{EditOp, EdgeFill, GapFillDir};
use model::project::{ViewState, is_project_file, load_project, save_project};
use model::watermark::{WatermarkTemplate, estimate_template, mask_preview};
use image::GenericImageView;

actions!(
    spread,
    [NextPage, PrevPage, ToggleView, RotateRight, RotateLeft, UndoPage, RedoPage, ToggleSingle, ToggleFitMode, Quit, OpenBook, SaveBook, ExportBook]
);

const BG_WINDOW: u32 = 0x16161a;
const BG_CANVAS: u32 = 0x1b1b1f;
const BG_PANEL: u32 = 0x23232a;
const FG: u32 = 0xe0e0e0;
const FG_DIM: u32 = 0x9090a0;
const ACCENT: u32 = 0x4f9cf9;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    /// 見開き: 2 ページを左右に並べて表示（既定）。
    /// ページごとの単独表示フラグ（S キー）は引き続き有効。
    Spread,
    /// 全ページ単独表示
    AllSingle,
    /// 先頭ページのみ単独、以降をすべて見開き（表紙 1 枚差しの定番レイアウト）。
    /// 2 ページ目以降の単独表示フラグは引き続き有効。
    CoverSingle,
}

impl ViewMode {
    fn label(self) -> &'static str {
        match self {
            ViewMode::Spread => "見開き",
            ViewMode::AllSingle => "全単独",
            ViewMode::CoverSingle => "表紙のみ単独",
        }
    }
}

/// 選択中の編集ツール
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    /// ツール未選択（キャンバスのクリック = ページ選択）。
    /// ツールバーで選択中のツールをもう一度押すとここへ戻る
    None,
    Deskew,
    /// 縦位置整列: 基準ページの水平線の縦位置を検出し、他ページをそれに揃えて上下シフト
    Align,
    /// 湾曲補正: 綴じ側の反りで曲がった線を含む範囲をドラッグして曲線を検出し、
    /// 各ページの線を水平な一直線へ揃える（列ごとの上下シフト）
    Warp,
    Crop,
    Level,
    Denoise,
    SpotRemove,
    Resize,
    /// 地色統一: 基点色 + フリーハンド範囲内の色を基点色へ引き寄せる
    ColorMatch,
    /// 陰影除去: 基準色 + 陰影範囲（複数）内の「基準色に似て暗い」紙を明るさ復元
    ShadowRemove,
    /// 透かし除去: 矩形切り出し → マスク推定 → 全ページ一括でインペイント
    Watermark,
    /// 隙間処理: 見開きの谷側の帯を周囲（ページ内容側の端）の色で埋める
    GapFill,
    /// ページ挿入: 表示中スロットの前/後へ単色ページを 1 枚挿入する（undo 対象外の構造操作）
    Insert,
    /// ページ分割: クリックしたページを中央で左右 2 ページに分割する（undo 対象外の構造操作）
    Split,
}

impl Tool {
    fn label(self) -> &'static str {
        match self {
            Tool::None => "選択",
            Tool::Deskew => "デスキュー",
            Tool::Align => "縦整列",
            Tool::Warp => "湾曲補正",
            Tool::Crop => "トリミング",
            Tool::Level => "レベル",
            Tool::Denoise => "ノイズ",
            Tool::SpotRemove => "スポット",
            Tool::Resize => "リサイズ",
            Tool::ColorMatch => "地色統一",
            Tool::ShadowRemove => "陰影除去",
            Tool::Watermark => "透かし",
            Tool::GapFill => "隙間",
            Tool::Insert => "挿入",
            Tool::Split => "分割",
        }
    }

    /// パラメータ行を表示するツールか（回転は即時適用のため持たない）
    fn has_params(self) -> bool {
        !matches!(self, Tool::None)
    }

    /// ツールバーボタン用の一意 id
    fn id(self) -> &'static str {
        match self {
            Tool::None => "tool-none",
            Tool::Deskew => "tool-deskew",
            Tool::Align => "tool-align",
            Tool::Warp => "tool-warp",
            Tool::Crop => "tool-crop",
            Tool::Level => "tool-level",
            Tool::Denoise => "tool-denoise",
            Tool::SpotRemove => "tool-spot",
            Tool::Resize => "tool-resize",
            Tool::ColorMatch => "tool-color",
            Tool::ShadowRemove => "tool-shadow",
            Tool::Watermark => "tool-watermark",
            Tool::GapFill => "tool-gap",
            Tool::Insert => "tool-insert",
            Tool::Split => "tool-split",
        }
    }
}

/// 編集操作の適用範囲
#[derive(Clone, Copy, PartialEq, Eq)]
enum ApplyScope {
    /// 見開きの左ページ（単ページ表示中は選択不可・非表示）
    Left,
    /// 見開きの右ページ（単ページ表示中は選択不可・非表示）
    Right,
    /// 表示中のページだけ（見開き 2 枚、または単ページ 1 枚）
    Visible,
}

/// 凍結（履歴焼き込み）の状態表示。
enum FreezeState {
    /// 未実行
    Idle,
    /// バックグラウンドで焼き込み計算中。進捗は共有カウンタから読む。
    Running(Arc<Mutex<ExportProgress>>),
    /// 完了メッセージ
    Done(String),
    /// 失敗メッセージ
    Err(String),
}

/// 画像の表示方法
#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageFitMode {
    /// 全ページ共通の倍率で、基準ページが画面全体に収まるように縮小する
    FitWindow,
    /// 原寸大（1 画像ピクセル = 1 ディスプレイピクセル）
    ActualSize,
    /// 拡大（zoom_pct % の共通倍率。100% 超でも拡大表示でき、はみ出しはスクロールでパン）
    Zoom,
}

/// パラメータ付き操作の現在値
struct ParamState {
    deskew_deg: f64,
    /// デスキュー回転で四辺にできる隙間の埋め方
    deskew_fill: EdgeFill,
    level_black: u8,
    level_white: u8,
    denoise: u8,
    spot_radius: u32,
    resize_w: u32,
    resize_h: u32,
}

impl Default for ParamState {
    fn default() -> Self {
        Self {
            deskew_deg: 0.0,
            deskew_fill: EdgeFill::None,
            level_black: 0,
            level_white: 255,
            denoise: 1,
            spot_radius: 10,
            resize_w: 1000,
            resize_h: 1400,
        }
    }
}

/// キャンバス上のドラッグ状態（トリミングの範囲指定）
struct DragState {
    /// ドラッグ開始ページの index
    page_index: usize,
    start: Point<Pixels>,
    current: Point<Pixels>,
}

/// 隙間処理: 確定済みの帯（ページごとの正規化矩形 + 塗る向き）
#[derive(Clone)]
struct GapBand {
    page: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    dir: GapFillDir,
}

/// デスキュー: 角度の指定方法（手動ステッパー / 直線指定による自動検出）
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeskewMode {
    Manual,
    /// ページ上をドラッグした範囲内の直線を検出して角度を自動設定する
    LineRect,
}

/// デスキュー: 直線指定で検出した直線（表示用）。正規化矩形と直線の角度（0..180、x 軸から時計回り）
#[derive(Clone)]
struct DeskewLine {
    page: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    angle: f32,
}

/// メニューバーの開いているメニュー
#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuId {
    File,
    Edit,
    View,
    Help,
}

/// ページ一覧の右クリックで開くコンテキストメニュー（対象ページとカーソル位置）。
/// 複製 / 削除の 2 項目。
#[derive(Clone, Copy)]
struct CtxMenu {
    /// 対象ページの index（一覧の行 index）
    page: usize,
    /// メニューを表示するカーソル位置（ウィンドウ座標）
    pos: Point<Pixels>,
}

/// 領域（地色統一・陰影除去）の右クリックで開くコンテキストメニュー。
#[derive(Clone, Copy)]
struct RegionCtx {
    /// 対象領域の index（選択中のツールの領域リスト）
    region: usize,
    /// メニューを表示するカーソル位置（ウィンドウ座標）
    pos: Point<Pixels>,
}

/// 領域の平行移動（ドラッグ）中。選択中の領域をまとめて移動する。
#[derive(Clone, Copy)]
struct RegionDrag {
    /// 直前のカーソル位置（ウィンドウ座標）
    last: Point<Pixels>,
}

/// 領域の頂点変形（ドラッグ）中。クリックした頂点をカーソルへ追従させる。
#[derive(Clone, Copy)]
struct VertexDrag {
    /// 対象領域の index（選択中のツールの領域リスト）
    region: usize,
    /// 頂点が載っているページ index
    page: usize,
    /// 頂点の index（そのページのポリゴン内）
    vertex: usize,
}

/// 縦位置整列: 基準ページで検出した基準線（正規化矩形 + 画像高さで正規化した縦位置 0..1）
#[derive(Clone)]
struct AlignRef {
    page: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    y: f32,
}

/// 湾曲補正: 基準ページで検出した曲線（正規化矩形 + 列ごとの縦位置 0..1）
#[derive(Clone)]
struct WarpRef {
    page: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    ys: Vec<f32>,
}

/// 隙間処理: 確定済みの帯の一覧（1 ドラッグで左ページの右帯・右ページの左帯など複数になる）
#[derive(Clone)]
struct GapBands {
    bands: Vec<GapBand>,
}

/// トリミング: 調整中の青枠（アンカーページと画像ピクセル座標の矩形）。
/// クリックで画像全体に枠を表示し、辺・角をドラッグして縮小し「適用」で確定する。
#[derive(Clone, Copy)]
struct CropFrame {
    page_index: usize,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl CropFrame {
    fn full(page_index: usize, w: u32, h: u32) -> Self {
        Self {
            page_index,
            x0: 0,
            y0: 0,
            x1: w,
            y1: h,
        }
    }
}

/// トリミング: 青枠の調整対象（四隅 / 四辺 / 枠全体の移動）
#[derive(Clone, Copy)]
enum CropHandle {
    /// 四隅（0=左上, 1=右上, 2=右下, 3=左下）
    Corner(usize),
    /// 四辺（0=上, 1=右, 2=下, 3=左）
    Edge(usize),
    /// 枠全体の移動
    Move,
}

/// トリミング: 進行中の枠調整。マウス移動量をドラッグ開始時の辺・角へ反映する
#[derive(Clone, Copy)]
struct CropAdjust {
    handle: CropHandle,
    /// ドラッグ開始時の枠（画像 px）
    frame: CropFrame,
    /// ドラッグ開始時のマウス位置（画像 px）
    start: (f32, f32),
}

/// トリミング枠のハンドル位置に応じたマウスカーソル（角=斜めリサイズ・辺=縦横リサイズ・内側=移動）
fn crop_handle_cursor(h: CropHandle) -> CursorStyle {
    match h {
        // 角 0=左上・2=右下 は nwse、1=右上・3=左下 は nesw
        CropHandle::Corner(k) => {
            if k % 2 == 0 {
                CursorStyle::ResizeUpLeftDownRight
            } else {
                CursorStyle::ResizeUpRightDownLeft
            }
        }
        // 辺 0=上・2=下 は ns、1=右・3=左 は ew
        CropHandle::Edge(k) => {
            if k % 2 == 0 {
                CursorStyle::ResizeUpDown
            } else {
                CursorStyle::ResizeLeftRight
            }
        }
        CropHandle::Move => CursorStyle::ClosedHand,
    }
}

/// 地色統一: フリーハンド範囲の描画中状態（ウィンドウ座標の頂点列）
struct FreehandState {
    /// 描画開始ページの index
    page_index: usize,
    /// 蓄積した頂点（ウィンドウ座標）
    points: Vec<Point<Pixels>>,
    /// マウス現在位置（ウィンドウ座標）
    current: Point<Pixels>,
}

/// 地色統一: 確定済みの範囲（ページ index → そのページの正規化座標 0..1 の頂点列）。
/// 見開きをまたいで指定した場合は、ページごとのポリゴンに分割して保持する。
#[derive(Clone)]
struct ColorPoly {
    /// (ページ index, 正規化多角形の頂点列)。複数ページにまたがると 2 件以上になる。
    polys: Vec<(usize, Vec<(f32, f32)>)>,
}

/// 地色統一の範囲の指定方法（すべて正規化多角形へ変換して扱う）
#[derive(Clone, Copy, PartialEq, Eq)]
enum RangeShape {
    /// ドラッグでフリーハンド（軌跡の頂点を蓄積）
    Freehand,
    /// ドラッグで矩形
    Rect,
    /// ドラッグ（中心 → 外周）で円
    Circle,
    /// クリックで頂点を追加し、直線で結ぶ多角形（最初の点の近くをクリック / 確定で閉じる）
    Polygon,
    /// クリックした色と連結した同色領域を検出して範囲として追加
    SameColor,
}

/// 地色統一の作業モード（明示的に切り替える。基点色の誤サンプルを防ぐ）
#[derive(Clone, Copy, PartialEq, Eq)]
enum ColorToolMode {
    /// ページをクリックすると基点色をサンプルする
    BaseColor,
    /// ページをクリックすると除外色を追加する（複数可。この色に近い画素は引き寄せない）
    ExcludeColor,
    /// ページ上で範囲を指定する（指定方法は RangeShape に従う）
    Range,
}

/// 陰影除去の作業モード
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShadowToolMode {
    /// ページをクリックすると基準色（影の無い紙の色）をサンプルする
    BaseColor,
    /// ページ上で陰影範囲を指定する（複数エリアを追加できる）
    Range,
}

/// 透かし除去の作業モード
#[derive(Clone, Copy, PartialEq, Eq)]
enum WatermarkToolMode {
    /// ページ上を矩形ドラッグして透かしの範囲を切り出す（Crop と同じ操作感）
    Cutout,
    /// 切り出した矩形のまま別ページをクリックしてサンプル追加（再推定で精度を上げる）
    Sample,
}

/// リサイズの数値直接入力の対象（幅/高さ）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResizeAxis {
    Width,
    Height,
}

/// パラメータの増減指示
#[derive(Clone, Copy)]
enum ParamNudge {
    Deskew(f64),
    LevelBlack(i8),
    LevelWhite(i8),
    Denoise(i8),
    SpotRadius(i32),
    /// ページ挿入: 幅・高さの個別指定
    InsertW(i32),
    InsertH(i32),
    WatermarkStrength(i8),
    /// 地色統一: 適用率の増減（%）
    PullStrength(i32),
    /// 陰影除去: 補正率の増減（%）
    ShadowStrength(i32),
    /// 同色領域: 色差しきい値の増減
    PickTol(i8),
}

// レイアウト定数。キャンバスのマウス座標計算と要素の高さで共用する。
/// メニューバー（ファイル/編集/表示/ヘルプ）の高さ
const MENU_H: f32 = 28.0;
/// キャンバス座標の原点 = ヘッダー 44px + メニューバー 28px
const HEADER_H: f32 = 44.0 + MENU_H;
const FOOTER_H: f32 = 30.0;
const TOOLBAR_R1_H: f32 = 34.0;
const TOOLBAR_PARAM_H: f32 = 30.0;
/// 編集行（適用範囲 + 凍結）の高さ
const TOOLBAR_EDIT_H: f32 = 30.0;
const CANVAS_PAD: f32 = 8.0;
/// 見開き 2 ページ間の隙間（ユーザー要望で 0: 見開きは 2 枚を隣接表示する）
const TILE_GAP: f32 = 0.0;
/// 右サイドパネル（ページ一覧）の幅
const PANEL_W: f32 = 184.0;
/// 拡大モードの倍率（%）: 既定・最小・最大・刻み
const ZOOM_DEFAULT: u32 = 150;
const ZOOM_MIN: u32 = 25;
const ZOOM_MAX: u32 = 400;
const ZOOM_STEP: u32 = 25;
/// パネル内サムネイルの縮小キャッシュ上限（モデルの render_thumb に渡す）
const THUMB_MAX_W: u32 = 160;
const THUMB_MAX_H: u32 = 240;
/// パネル内サムネイルの表示枠
const THUMB_BOX_W: f32 = 44.0;
const THUMB_BOX_H: f32 = 60.0;
/// ページ一覧の行高さ（サムネイル 60 + 上下パディング 4×2）と行間（gap_1）。
/// ドロップ位置の計算とドロップ位置線の描画で同じピッチを使う。
const LIST_ROW_H: f32 = THUMB_BOX_H + 8.0;
const LIST_ROW_GAP: f32 = 4.0;
const LIST_ROW_PITCH: f32 = LIST_ROW_H + LIST_ROW_GAP;
/// 地色統一: 適用率の既定値（%）
const PULL_STRENGTH_DEFAULT: i32 = 25;
/// 陰影除去: 補正率の既定値（%）
const SHADOW_STRENGTH_DEFAULT: i32 = 100;
/// 同色領域: 色差しきい値の既定値（各 RGB チャンネルの差）
const PICK_TOL_DEFAULT: u8 = 24;
/// 地色統一・陰影除去: 反対側のページへ範囲を配るとき左右反転する（既定 ON）
const MIRROR_RANGES_DEFAULT: bool = true;
/// 同色領域: 色差しきい値のステッパー刻み
const PICK_TOL_STEP: i8 = 8;
/// 地色統一: 適用率のステッパー刻み（%）
const PULL_STRENGTH_STEP: i32 = 10;
/// 地色統一: フリーハンド描画中に頂点を追加する間隔（px）
const PULL_VERTEX_STEP: f32 = 4.0;
/// 地色統一: これ以上動いたらクリックではなくドラッグ（範囲指定）とみなす距離（px）
const PULL_MIN_DRAG: f32 = 6.0;
/// 地色統一: 多点指定で「最初の点の近く」とみなす距離（px、これをクリックすると確定）
const PULL_CLOSE_DIST: f32 = 12.0;
/// 地色統一: 円の多角形近似の分割数
const CIRCLE_SEGMENTS: u32 = 32;
/// キャンバス上の確定済みガイド・領域の「有効」色（緑）
const COLOR_OK: u32 = 0x3fb950;
/// キャンバス上の選択中領域の色（白い紙・暗い画面のどちらでも目立つ暖色）
const COLOR_SEL: u32 = 0xff5533;
/// 透かし除去: 適用強度の初期値
const WM_STRENGTH_DEFAULT: f32 = 1.0;
/// 透かし除去: 適用強度の増減ステップ
const WM_STRENGTH_STEP: f32 = 0.1;

struct SpreadWindow {
    focus_handle: FocusHandle,
    book: Book,
    title: SharedString,
    mode: ViewMode,
    /// 最初に表示するページの index（見開きでは左ページ）
    offset: usize,
    /// PageId → (revision, 表示用画像)。revision が変わったら再合成。
    images: HashMap<PageId, (u64, Arc<RenderImage>)>,
    /// PageId → (revision, 表示用画像のピクセル寸法)。マウス→画像座標の変換用。
    /// revision が変わったら再算出する（履歴が変われば寸法も変わり得るため。
    /// リサイズ適用後は一覧の W×H 表示も必ず新しい値になる）。
    render_dims: HashMap<PageId, (u64, (u32, u32))>,
    /// PageId → (revision, パネル用サムネイル画像)
    thumbs: HashMap<PageId, (u64, Arc<RenderImage>)>,
    /// 選択中の編集ツール
    tool: Tool,
    /// 適用範囲
    scope: ApplyScope,
    /// 一括適用対象のチェック状態（ページ index 分。右のページ一覧で切替）
    checked: Vec<bool>,
    /// 全選択 / 左のみ / 右のみ を「表示中のページ以降」に限定するモード（チェックブロックのトグル）
    checked_from_current: bool,
    /// ページ挿入: 位置（前 = true / 後 = false）
    insert_before: bool,
    /// ページ挿入: 背景色（ページクリックでサンプル）。None なら未設定
    insert_color: Option<[u8; 3]>,
    /// ページ挿入: 幅・高さ（「基準ページに揃える」か個別ステッパーで設定）
    insert_w: u32,
    insert_h: u32,
    /// ページ分割: クリックで選択した分割対象ページ（None = 未選択）
    split_sel: Option<usize>,
    /// ページ分割: 右半分を先頭にするか（false = 左→右・既定、true = 右→左・右綴じ本向け）
    split_right_first: bool,
    params: ParamState,
    /// リサイズの数値直接入力（編集中の軸と入力テキスト。None = 入力中でない）
    resize_edit: Option<(ResizeAxis, String)>,
    /// トリミングのドラッグ中
    drag: Option<DragState>,
    /// トリミング: 現在の青枠（画像全体から縮小していく）
    crop: Option<CropFrame>,
    /// トリミング: 進行中の枠調整（辺・角・移動）
    crop_adjust: Option<CropAdjust>,
    /// 見開きの左右反転（表示のみ。全見開きスロットで左右が入れ替わる）
    flip_spread: bool,
    /// スポット除去: ホバー中の適用円プレビュー（ページ index, 正規化中心 fx, fy, 正規化半径）
    spot_hover: Option<(usize, f32, f32, f32)>,
    /// スポット除去: 最後に適用した円（ページ index, 正規化中心 fx, fy, 正規化半径）。
    /// 適用範囲がどこだったかを示すため、次の適用まで保持する
    spot_applied: Option<(usize, f32, f32, f32)>,
    /// キャンバスのスクロールオフセット（px。実寸表示などでコンテンツが画面より大きい場合に使う）
    scroll_x: f32,
    scroll_y: f32,
    /// 地色統一: フリーハンド範囲の描画中
    freehand: Option<FreehandState>,
    /// 地色統一: 基点色（ページをクリックしてサンプル）
    base_color: Option<[u8; 3]>,
    /// 地色統一: 確定済みの適用範囲（複数エリア。確定するたびに追加される）
    color_polys: Vec<ColorPoly>,
    /// 地色統一: 現在の作業モード（基点色サンプル / 除外色 / 範囲指定）
    color_mode: ColorToolMode,
    /// 地色統一: 範囲の指定方法（フリーハンド / 矩形 / 円 / 多点）
    range_shape: RangeShape,
    /// 地色統一: 除外色一覧（複数可。適用時に op へスナップショットされる）
    exclude_colors: Vec<[u8; 3]>,
    /// 地色統一: 事前設定する適用率（0..100%。「適用」でこの率を 1 回適用する）
    pull_strength_pct: i32,
    /// 陰影除去: 作業モード（基準色サンプル / 範囲指定）
    shadow_mode: ShadowToolMode,
    /// 陰影除去: 基準色（影の無い紙の色。ページをクリックしてサンプル）
    shadow_base: Option<[u8; 3]>,
    /// 陰影除去: 確定済みの陰影範囲（複数の囲い。適用時に全範囲へ補正される）
    shadow_polys: Vec<ColorPoly>,
    /// 陰影除去: 補正率（0..100%）
    shadow_strength_pct: i32,
    /// 地色統一・陰影除去: 反対側のページへ範囲を配るとき左右反転する
    mirror_ranges: bool,
    /// 同色領域: 色差しきい値（各チャンネル差 0..255。範囲の形「同色領域」で使う）
    pick_tol: u8,
    /// 領域（地色統一・陰影除去）: 選択中の領域 index（アクティブなツールの領域リスト）
    region_sel: Vec<usize>,
    /// 領域: 平行移動のドラッグ中（選択中の領域をまとめて移動）
    region_drag: Option<RegionDrag>,
    /// 領域: 頂点変形のドラッグ中
    vertex_drag: Option<VertexDrag>,
    /// 領域: 右クリック コンテキストメニュー（この領域を削除）
    region_ctx: Option<RegionCtx>,
    /// 透かし除去: 作業モード（切り出し / サンプル追加）
    watermark_mode: WatermarkToolMode,
    /// 透かし除去: 切り出した範囲（正規化 x, y, w, h）
    watermark_rect: Option<(f32, f32, f32, f32)>,
    /// 透かし除去: サンプルしたページ（ページ index → そのページの矩形切り出し）
    watermark_crops: Vec<(usize, image::DynamicImage)>,
    /// 透かし除去: 推定したテンプレート（確定後は緑の輪郭を描画）
    watermark_template: Option<WatermarkTemplate>,
    /// 透かし除去: 適用強度（0..1）
    watermark_strength: f32,
    /// 透かし除去: マスクのプレビュー画像（パラメータ行に表示）
    watermark_preview: Option<Arc<RenderImage>>,
    /// 隙間処理: 確定済みの帯（見開きの谷側）。「適用」で各ページへ push される
    gap_bands: Option<GapBands>,
    /// デスキュー: 角度の指定方法
    deskew_mode: DeskewMode,
    /// デスキュー: 直線指定で合わせる方位（自動 / 水平 / 垂直）
    deskew_orient: LineOrientation,
    /// デスキュー: 直線検出の精度（標準 / 精密 / 最高）
    deskew_precision: DeskewPrecision,
    /// デスキュー: 直線指定で検出した直線（表示用）
    deskew_line: Option<DeskewLine>,
    /// 縦位置整列: 基準線（基準ページでドラッグして検出。別の本の読み込み・ページ挿入でクリア）
    align_ref: Option<AlignRef>,
    /// 縦位置整列: 一括適用のバックグラウンド直線検出ジョブ（進捗カウンタ）
    align_detect: Option<Arc<Mutex<ExportProgress>>>,
    /// 湾曲補正: 基準ページで検出した曲線（基準ページでドラッグして検出。別の本の読み込み・ページ挿入でクリア）
    warp_ref: Option<WarpRef>,
    /// 湾曲補正: 一括適用のバックグラウンド曲線検出ジョブ（進捗カウンタ）
    warp_detect: Option<Arc<Mutex<ExportProgress>>>,
    /// メニューバー: 開いているメニュー（外クリック・Esc・項目実行で閉じる）
    menu_open: Option<MenuId>,
    /// ページ一覧の右クリック コンテキストメニュー（対象ページ + カーソル位置）
    ctx_menu: Option<CtxMenu>,
    /// ヘルプ: ショートカット一覧ダイアログの表示
    help_panel: bool,
    /// クリックで選択中のページ index（単独表示・基準ページの切替対象）
    selected: Option<usize>,
    /// 画像の表示方法
    fit_mode: ImageFitMode,
    /// 拡大モードの倍率（%。ImageFitMode::Zoom のときに使う）
    zoom_pct: u32,
    /// フィットの縮小基準ページ（None = 自動: 縦が最も大きいページ）
    fit_basis: Option<usize>,
    /// 直前の操作結果の表示メッセージ
    status: Option<String>,
    /// 書き出しのコンテナ形式
    export_format: ExportFormat,
    /// 書き出しページ画像のエンコード形式
    export_image_format: ExportImageFormat,
    /// 書き出しの JPEG 品質（1..=100・JPEG 選択時のみ有効）
    export_jpeg_quality: u8,
    /// 書き出しの PNG 圧縮レベル（PNG 選択時のみ有効）
    export_png_level: model::export::PngLevel,
    /// 書き出しの WebP 品質（1..=100・非可逆 VP8・WebP 選択時のみ有効）
    export_webp_quality: u8,
    /// 書き出しサイズの見積り（実行中は進捗、完了は合計バイト数）
    estimate_outcome: EstimateOutcome,
    /// 書き出しの進捗・結果（書き出しダイアログに表示）
    export_outcome: ExportOutcome,
    /// 凍結（履歴焼き込み）の状態表示
    freeze_state: FreezeState,
    /// 一括適用（トリミング等）の実行中ジョブ。ops 適用は軽量（履歴追記）なので
    /// メインスレッドでチャンク単位に適用し、実行中は画面ロック + ビジー表示を行う。
    batch: Option<BatchJob>,
    /// 一括分割（チェックページをまとめて分割）の実行中ジョブ。構造操作なので
    /// 既存のバッチ（ops 適用）とは別枠で、対象 index を降順にチャンク分割する。
    split_batch: Option<SplitBatchJob>,
    /// 読み込み元ディレクトリ（書き出し先の基準）
    source_dir: Option<PathBuf>,
    /// 現在のプロジェクトファイル（.miho）。None なら未保存。
    current_project: Option<PathBuf>,
    /// 「開く」パネル表示中か
    open_panel: bool,
    /// 「書き出し」ダイアログ表示中か
    export_panel: bool,
    /// 開くパネルのパス入力。true の間はキー入力がここへ流れる。
    path_input: String,
    path_input_active: bool,
    /// 最近開いたパス（表示用・先頭が最新、最大 4 件）
    recent: Vec<PathBuf>,
    /// ページ並べ替え: ドラッグ中の行 index（右パネルのページ一覧）
    drag_from: Option<usize>,
    /// ページ並べ替え: ドロップ位置（0..=ページ数。「行 at の前」に挿入。ページ数 = 末尾）
    drop_at: Option<usize>,
    /// ページ並べ替え: ドラッグ中の最新ポインタ位置（ウィンドウ座標。自動スクロールとドロップ位置再計算用）
    page_drag_pos: Option<Point<Pixels>>,
    /// ページ並べ替え: ドラッグ中の一覧ビューポート bounds（自動スクロールの端判定用）
    page_drag_bounds: Option<Bounds<Pixels>>,
    /// ページ並べ替え: ドラッグ中の連続自動スクロールタスクが起動中か
    page_drag_scrolling: bool,
    /// ページ並べ替え: ページ一覧のスクロール状態（ドラッグ中の端自動スクロール用）
    list_scroll: ScrollHandle,
}

/// 書き出し行の表示。
enum ExportOutcome {
    /// 未実行。既定の出力先を薄色で表示する。
    Idle,
    /// バックグラウンドで書き出し中。進捗は共有カウンタから読む。
    Running(Arc<Mutex<ExportProgress>>),
    /// 成功。書き出した先の絶対パスを表示。
    Ok(String),
    /// 失敗。理由を表示。
    Err(String),
}

/// 書き出し進捗（作業スレッドが更新し、UI は render 時に読む）。
struct ExportProgress {
    done: usize,
    total: usize,
}

/// 書き出しサイズ見積りの状態（書き出しダイアログに表示）。
enum EstimateOutcome {
    /// 未実行
    Idle,
    /// 見積り計算中（全ページをエンコードして合計を測る）
    Running(Arc<Mutex<ExportProgress>>),
    /// 完了。合計バイト数。
    Ok(usize),
    /// 失敗。理由。
    Err(String),
}

/// 一括適用の実行中ジョブ（ops は適用前に組み立て済みで、適用のみをチャンクで行う）。
struct BatchJob {
    /// ビジー表示用ラベル（例: トリミング・デスキュー 2.0°）
    label: String,
    /// 適用予定の ops（ページと対）
    ops: Vec<(PageId, EditOp)>,
    /// 次に適用する ops の位置
    next: usize,
    /// 適用済み数（進捗表示）
    applied: usize,
    /// 完了時のステータスメッセージ
    done_message: String,
}

/// 一括分割の実行中ジョブ。分割は構造操作（ページ数が変わる）で EditOp に載せられないため、
/// 既存のバッチ（ops 適用）とは別に、対象 index を降順で 1 ページずつ分割するチャンクループで
/// 実行し、ビジー表示（全面ロック + 進捗）を出す。
struct SplitBatchJob {
    /// 分割予定のページ index。**降順**（後ろから分割すると、分割で増えたページが
    /// これから分割する手前の index に影響しないため、途中で index を補正する必要がない）
    targets: Vec<usize>,
    /// 次に分割する targets の位置
    next: usize,
    /// 分割済み数（進捗表示）
    done: usize,
    /// 完了時のステータスメッセージ（凍結スキップ等を含む）
    done_message: String,
    /// 表示維持用: 開始時点のスプレッド先頭ページ（分割でページが消えた場合は従来位置へ）
    anchor: Option<PageId>,
}

impl SpreadWindow {
    fn new(focus_handle: FocusHandle, args: &[String]) -> Self {
        let args: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
        // 読み込み元ディレクトリ（書き出し先の基準）: 最初のディレクトリ引数、なければ先頭ファイルの親
        let source_dir = args.iter().find_map(|p| {
            if p.is_dir() {
                Some(p.clone())
            } else {
                p.parent().map(|d| d.to_path_buf())
            }
        });
        let (book, title) = match load_book_from_args(&args) {
            Ok(book) => {
                let title = book.title().to_string();
                (book, title)
            }
            Err(e) => {
                eprintln!("[spread] 読み込み失敗: {e}");
                (Book::new("Book"), "Book".to_string())
            }
        };
        let current_project = args.first().filter(|p| is_project_file(p)).cloned();
        let mut recent: Vec<PathBuf> = Vec::new();
        if let Some(p) = current_project.clone() {
            recent.push(p);
        } else if let Some(d) = source_dir.clone() {
            recent.push(d);
        }
        let checked = vec![false; book.page_count()];
        Self {
            focus_handle,
            book,
            title: SharedString::from(title),
            mode: ViewMode::Spread,
            offset: 0,
            images: HashMap::new(),
            render_dims: HashMap::new(),
            thumbs: HashMap::new(),
            tool: Tool::None,
            scope: ApplyScope::Visible,
            checked,
            checked_from_current: false,
            insert_before: true,
            insert_color: None,
            insert_w: 1000,
            insert_h: 1400,
            split_sel: None,
            split_right_first: false,
            params: ParamState::default(),
            resize_edit: None,
            drag: None,
            crop: None,
            crop_adjust: None,
            flip_spread: false,
            freehand: None,
            spot_hover: None,
            spot_applied: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            base_color: None,
            color_polys: Vec::new(),
            color_mode: ColorToolMode::BaseColor,
            range_shape: RangeShape::Freehand,
            exclude_colors: Vec::new(),
            pull_strength_pct: PULL_STRENGTH_DEFAULT,
            shadow_mode: ShadowToolMode::BaseColor,
            shadow_base: None,
            shadow_polys: Vec::new(),
            shadow_strength_pct: SHADOW_STRENGTH_DEFAULT,
            mirror_ranges: MIRROR_RANGES_DEFAULT,
            pick_tol: PICK_TOL_DEFAULT,
            region_sel: Vec::new(),
            region_drag: None,
            vertex_drag: None,
            region_ctx: None,
            watermark_mode: WatermarkToolMode::Cutout,
            watermark_rect: None,
            watermark_crops: Vec::new(),
            watermark_template: None,
            watermark_strength: WM_STRENGTH_DEFAULT,
            watermark_preview: None,
            gap_bands: None,
            deskew_mode: DeskewMode::Manual,
            deskew_orient: LineOrientation::Auto,
            deskew_precision: DeskewPrecision::Standard,
            deskew_line: None,
            align_ref: None,
            align_detect: None,
            warp_ref: None,
            warp_detect: None,
            menu_open: None,
            ctx_menu: None,
            help_panel: false,
            selected: None,
            fit_mode: ImageFitMode::FitWindow,
            zoom_pct: ZOOM_DEFAULT,
            fit_basis: None,
            status: None,
            export_format: ExportFormat::Cbz,
            export_image_format: ExportImageFormat::Jpeg,
            export_jpeg_quality: 90,
            export_png_level: model::export::PngLevel::default(),
            export_webp_quality: 90,
            estimate_outcome: EstimateOutcome::Idle,
            export_outcome: ExportOutcome::Idle,
            freeze_state: FreezeState::Idle,
            batch: None,
            split_batch: None,
            source_dir,
            current_project,
            open_panel: false,
            export_panel: false,
            path_input: String::new(),
            path_input_active: false,
            recent,
            drag_from: None,
            drop_at: None,
            page_drag_pos: None,
            page_drag_bounds: None,
            page_drag_scrolling: false,
            list_scroll: ScrollHandle::new(),
        }
    }

    fn page_count(&self) -> usize {
        self.book.page_count()
    }

    /// ページ index を単独スロットとして扱うか。
    /// 全体設定（表示モード）とページごとの単独表示フラグ（S キー）で決まる。
    fn is_single_slot(&self, i: usize) -> bool {
        self.book.pages()[i].is_single_display()
            || match self.mode {
                ViewMode::AllSingle => true,
                ViewMode::CoverSingle => i == 0,
                ViewMode::Spread => false,
            }
    }

    /// 表示スロット列。見開きでは単独指定ページを 1 頁スロット、他を 2 頁スロットに分割する
    /// （全単独・表紙のみ単独は全体設定で決まる）。ページ index の並びで返す。
    /// flip_spread が有効なとき、2 頁スロットは左右を反転して [i+1, i] の並びにする。
    fn slots(&self) -> Vec<Vec<usize>> {
        let n = self.page_count();
        let mut slots = Vec::new();
        let mut i = 0;
        while i < n {
            if self.is_single_slot(i) {
                slots.push(vec![i]);
                i += 1;
            } else if self.flip_spread && i + 1 < n {
                slots.push(vec![i + 1, i]);
                i += 2;
            } else {
                let mut pair = vec![i];
                if i + 1 < n {
                    pair.push(i + 1);
                }
                slots.push(pair);
                i += 2;
            }
        }
        slots
    }

    /// 表示スロット数
    fn slot_count(&self) -> usize {
        self.slots().len()
    }

    /// 現在位置のスロット（ページ index の並び。ページが無ければ空）
    fn current_slot(&self) -> Vec<usize> {
        let slots = self.slots();
        slots
            .get(self.offset.min(slots.len().saturating_sub(1)))
            .cloned()
            .unwrap_or_default()
    }

    /// 指定ページを含むスロットの index（含まれなければ 0）
    fn slot_index_of(&self, page: usize) -> usize {
        self.slots()
            .iter()
            .position(|slot| slot.contains(&page))
            .unwrap_or(0)
    }

    /// ページ送りの移動量（スロット単位）
    fn step(&self) -> usize {
        1
    }

    fn page_at(&self, index: usize) -> Option<PageId> {
        self.book.pages().get(index).map(|p| p.id())
    }

    /// ページ index が凍結（ロック）状態か。凍結ページは編集を拒否される。
    fn is_frozen(&self, index: usize) -> bool {
        self.book.pages().get(index).is_some_and(|p| p.is_frozen())
    }

    /// PageId からページ index を求める（構造変更後の再正規化用）。
    fn index_of_page(&self, id: PageId) -> Option<usize> {
        self.book.pages().iter().position(|p| p.id() == id)
    }

    /// ページの表示画像。履歴 revision が変わっていたら再合成してキャッシュする。
    fn page_image(&mut self, id: PageId) -> Option<Arc<RenderImage>> {
        let revision = self.book.page(id)?.revision();
        if let Some((cached_rev, cached)) = self.images.get(&id)
            && *cached_rev == revision
        {
            return Some(cached.clone());
        }
        let rendered = self.book.render_page(id)?;
        self.render_dims.insert(id, (revision, (rendered.width(), rendered.height())));
        let image = Arc::new(to_render_image(rendered));
        self.images.insert(id, (revision, image.clone()));
        Some(image)
    }

    /// 画像ピクセル寸法。revision が一致するキャッシュがあればそのまま使い、
    /// 変わっていれば合成（履歴 revision キャッシュ）し直して載せる。
    /// revision 照合なので、適用経路が無効化を忘れても古い寸法は残らない
    /// （リサイズ適用後にページ一覧の W×H が更新されない問題の対策）。
    fn page_render_dims(&mut self, id: PageId) -> (u32, u32) {
        let revision = self.book.page(id).map(|p| p.revision()).unwrap_or(0);
        if let Some(&(cached_rev, dims)) = self.render_dims.get(&id) {
            if cached_rev == revision {
                return dims;
            }
        }
        let dims = match self.book.render_page(id) {
            Some(img) => (img.width(), img.height()),
            None => (1, 1),
        };
        self.render_dims.insert(id, (revision, dims));
        dims
    }

    /// ページのサムネイル画像（パネル用・縮小キャッシュ）。revision が変わったら再合成。
    fn page_thumb(&mut self, id: PageId) -> Option<Arc<RenderImage>> {
        let revision = self.book.page(id)?.revision();
        if let Some((cached_rev, cached)) = self.thumbs.get(&id)
            && *cached_rev == revision
        {
            return Some(cached.clone());
        }
        let thumb = self.book.render_thumb(id, THUMB_MAX_W, THUMB_MAX_H)?;
        let image = Arc::new(to_render_image(thumb));
        self.thumbs.insert(id, (revision, image.clone()));
        Some(image)
    }

    /// 表示の全ページ共通スケール（原寸モードは 1.0・拡大モードは zoom_pct/100）。
    /// フィットは基準ページ（指定 or 縦最大）がタイル 1 枚分の高さに収まる倍率。拡大はしない。
    fn display_scale(&mut self, window: &mut Window) -> f32 {
        match self.fit_mode {
            ImageFitMode::ActualSize => 1.0,
            ImageFitMode::Zoom => (self.zoom_pct as f32 / 100.0).max(0.01),
            ImageFitMode::FitWindow => {
                let count = self.page_count();
                if count == 0 {
                    return 1.0;
                }
                let basis = match self.fit_basis {
                    Some(i) => i.min(count - 1),
                    None => self.tallest_page_index(),
                };
                let Some(id) = self.page_at(basis) else { return 1.0 };
                let (_, basis_h) = self.page_render_dims(id);
                if basis_h == 0 {
                    return 1.0;
                }
                let tile_h = f32::from(self.canvas_bounds(window).size.height) - CANVAS_PAD * 2.0;
                (tile_h / basis_h as f32).min(1.0).max(0.01)
            }
        }
    }

    /// 縦が最も大きいページの index（全ページの render 済み寸法から）
    fn tallest_page_index(&mut self) -> usize {
        let mut best = 0usize;
        let mut best_h = 0u32;
        for i in 0..self.page_count() {
            let Some(id) = self.page_at(i) else { continue };
            let (_, h) = self.page_render_dims(id);
            if h > best_h {
                best_h = h;
                best = i;
            }
        }
        best
    }

    /// タイル内での画像の表示矩形（共通スケール・中央配置）
    fn image_display_rect(
        &mut self,
        tile: Bounds<Pixels>,
        img_w: u32,
        img_h: u32,
        window: &mut Window,
    ) -> Bounds<Pixels> {
        let scale = self.display_scale(window);
        let w = img_w as f32 * scale;
        let h = img_h as f32 * scale;
        let x = f32::from(tile.origin.x) + (f32::from(tile.size.width) - w) / 2.0;
        let y = f32::from(tile.origin.y) + (f32::from(tile.size.height) - h) / 2.0;
        Bounds {
            origin: Point::new(px(x), px(y)),
            size: size(px(w), px(h)),
        }
    }

    fn visible_page_ids(&self) -> Vec<PageId> {
        self.current_slot()
            .into_iter()
            .filter_map(|i| self.page_at(i))
            .collect()
    }

    fn next(&mut self) {
        let count = self.slot_count();
        if count == 0 {
            return;
        }
        self.offset = (self.offset + self.step()).min(count - 1);
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
    }

    fn prev(&mut self) {
        self.offset = self.offset.saturating_sub(self.step());
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
    }

    /// 表示レイアウト（見開き / 全単独 / 表紙のみ単独）を切り替える。
    /// 全単独では「左」「右」の概念が無いため適用範囲を表示中へ戻し、
    /// 表示中のページを維持するよう新しいスロット列の該当スロットへ移動する。
    fn apply_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        let anchor = self.current_slot().first().copied().unwrap_or(0);
        self.mode = mode;
        if matches!(self.mode, ViewMode::AllSingle)
            && matches!(self.scope, ApplyScope::Left | ApplyScope::Right)
        {
            self.scope = ApplyScope::Visible;
        }
        self.offset = self.slot_index_of(anchor);
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.status = Some(match mode {
            ViewMode::Spread => "表示: 見開き".to_string(),
            ViewMode::AllSingle => "表示: 全ページ単独".to_string(),
            ViewMode::CoverSingle => "表示: 表紙のみ単独（以降見開き）".to_string(),
        });
        cx.notify();
    }

    /// 現在の適用範囲のページ index 一覧
    fn scope_indices(&self) -> Vec<usize> {
        match self.scope {
            ApplyScope::Left => self.current_slot().into_iter().take(1).collect(),
            ApplyScope::Right => self
                .current_slot()
                .get(1)
                .map(|&i| vec![i])
                .unwrap_or_default(),
            ApplyScope::Visible => self.current_slot(),
        }
    }

    /// 画像上で範囲・枠などを直接指定したページへ適用範囲を合わせる（範囲操作の既定値）。
    /// 見開きの 2 頁スロットでは表示上の左右（左右反転を考慮）で左/右、単ページでは表示中。
    fn scope_follow_page(&mut self, index: usize) {
        let slot = self.current_slot();
        self.scope = if slot.len() == 2 && slot[0] == index {
            ApplyScope::Left
        } else if slot.len() == 2 && slot[1] == index {
            ApplyScope::Right
        } else {
            ApplyScope::Visible
        };
    }

    /// ページがスロットのどちら側か（0 = 表示上の左、1 = 表示上の右）。単ページは None。
    fn slot_side_of(&self, page: usize) -> Option<usize> {
        for slot in self.slots() {
            if let Some(pos) = slot.iter().position(|&p| p == page) {
                return (slot.len() == 2).then_some(pos);
            }
        }
        None
    }

    /// 範囲（ページごとのポリゴン）を指定ページへ配るときのポリゴン列を決める。
    /// 範囲は「描いた見開き」に属するものとして扱い、`slot`（表示中の見開き）のページで
    /// 描かれた範囲だけを配る。別の見開きで描いた範囲が「同じ側」という理由だけで
    /// 現在のページへ適用されるのを防ぐ（一括適用のテンプレートも表示中の見開きの範囲）。
    /// そのページ向けのポリゴンがあればそのまま使う。無ければ同じ側で描かれたポリゴンを
    /// 使い、それも無ければ（反対側の）ポリゴンを `mirror_ranges` に従って左右反転して配る。
    /// 戻り値の bool は左右反転して配ったかどうか。
    fn region_polys_for_page(
        &self,
        slot: &[usize],
        polys: &[(usize, Vec<(f32, f32)>)],
        target: usize,
    ) -> (Vec<Vec<(f32, f32)>>, bool) {
        let scoped: Vec<(usize, Vec<(f32, f32)>)> = polys
            .iter()
            .filter(|(page, _)| slot.contains(page))
            .cloned()
            .collect();
        if scoped.is_empty() {
            return (Vec::new(), false);
        }
        let direct: Vec<Vec<(f32, f32)>> = scoped
            .iter()
            .filter(|(page, _)| *page == target)
            .map(|(_, pts)| pts.clone())
            .collect();
        if !direct.is_empty() {
            return (direct, false);
        }
        let side = self.slot_side_of(target);
        if side.is_some() {
            let same_side: Vec<Vec<(f32, f32)>> = scoped
                .iter()
                .filter(|(page, _)| self.slot_side_of(*page) == side)
                .map(|(_, pts)| pts.clone())
                .collect();
            if !same_side.is_empty() {
                return (same_side, false);
            }
        }
        if self.mirror_ranges && side.is_some() {
            let mirrored = scoped
                .iter()
                .map(|(_, pts)| pts.iter().map(|&(x, y)| (1.0 - x, y)).collect())
                .collect();
            return (mirrored, true);
        }
        (scoped.iter().map(|(_, pts)| pts.clone()).collect(), false)
    }

    /// 適用範囲の表示ラベル
    fn scope_label(&self) -> String {
        let count = self.page_count();
        if count == 0 {
            return "—".to_string();
        }
        match self.scope {
            ApplyScope::Left => {
                if let Some(&i) = self.current_slot().first() {
                    format!("左ページ p.{}", i + 1)
                } else {
                    "左ページ —".to_string()
                }
            }
            ApplyScope::Right => {
                if let Some(&i) = self.current_slot().get(1) {
                    format!("右ページ p.{}", i + 1)
                } else {
                    "右ページ —".to_string()
                }
            }
            ApplyScope::Visible => {
                let slot = self.current_slot();
                if slot.len() == 2 {
                    // 表示順（左右反転時は降順）に関わらず書籍順で表示する
                    let (a, b) = (slot[0].min(slot[1]), slot[0].max(slot[1]));
                    format!("pp. {}–{}", a + 1, b + 1)
                } else {
                    format!("p. {}", slot.first().map_or(1, |i| i + 1))
                }
            }
        }
    }

    // ---- 一括適用対象（チェック） ----

    /// チェック ON のページ index 一覧（本の並び順）
    fn checked_indices(&self) -> Vec<usize> {
        (0..self.page_count())
            .filter(|&i| self.checked.get(i).copied().unwrap_or(false))
            .collect()
    }

    /// チェック ON の枚数
    fn checked_count(&self) -> usize {
        self.checked_indices().len()
    }

    /// ページ i のチェックをトグルする（一括適用対象）
    fn toggle_checked(&mut self, i: usize) {
        if i < self.checked.len() {
            self.checked[i] = !self.checked[i];
        }
    }

    /// 全ページをチェックする（一括適用対象）。
    /// 「表示中のページ以降」モードなら、現在表示中のスロットの先頭ページから末尾まで。
    fn select_all_checked(&mut self) {
        self.checked = if self.checked_from_current {
            let from = self.current_slot().first().copied().unwrap_or(0);
            (0..self.page_count()).map(|i| i >= from).collect()
        } else {
            vec![true; self.page_count()]
        };
    }

    /// チェックをすべて解除する
    fn clear_all_checked(&mut self) {
        self.checked = vec![false; self.page_count()];
    }

    /// 各スロットの左ページ（表示上の左。単独スロットは 1 枚目）だけをチェックする。
    /// 「表示中のページ以降」モードなら、表示中スロットの先頭ページ以降の左ページのみ。
    fn select_left_checked(&mut self) {
        let from = self
            .checked_from_current
            .then(|| self.current_slot().first().copied())
            .flatten();
        self.checked = vec![false; self.page_count()];
        for slot in self.slots() {
            if let Some(&i) = slot.first()
                && i < self.checked.len()
                && from.is_none_or(|f| i >= f)
            {
                self.checked[i] = true;
            }
        }
    }

    /// 各スロットの右ページ（表示上の右）だけをチェックする。
    /// 「表示中のページ以降」モードなら、表示中スロットの先頭ページ以降の右ページのみ。
    fn select_right_checked(&mut self) {
        let from = self
            .checked_from_current
            .then(|| self.current_slot().first().copied())
            .flatten();
        self.checked = vec![false; self.page_count()];
        for slot in self.slots() {
            if let Some(&i) = slot.get(1)
                && i < self.checked.len()
                && from.is_none_or(|f| i >= f)
            {
                self.checked[i] = true;
            }
        }
    }

    /// 指定ページ index 群へ操作を適用する（id 変換 + 適用 + 寸法キャッシュ無効化）。
    /// 適用できたページ数を返す。
    fn apply_to_pages(&mut self, indices: &[usize], op: EditOp) -> usize {
        let ids: Vec<PageId> = indices.iter().filter_map(|&i| self.page_at(i)).collect();
        let n = self.book.apply_op_to(&ids, op);
        if n > 0 {
            self.render_dims.clear();
        }
        n
    }

    /// バックグラウンド/チャンク処理が実行中か。実行中は全面スクリム + 入力ガードで
    /// 画面の操作を遮断し、ツールバーとスクリムに ⏳ ビジー表示を出す。
    fn is_processing(&self) -> bool {
        self.batch.is_some()
            || self.split_batch.is_some()
            || self.align_detect.is_some()
            || self.warp_detect.is_some()
            || matches!(self.freeze_state, FreezeState::Running(_))
            || matches!(self.export_outcome, ExportOutcome::Running(_))
            || matches!(self.estimate_outcome, EstimateOutcome::Running(_))
    }

    /// ビジー表示用の (ラベル, 完了数, 総数)。実行中でなければ None。
    fn busy_info(&self) -> Option<(String, usize, usize)> {
        if let Some(job) = &self.batch {
            let total = job.ops.len();
            return Some((format!("{}を適用", job.label), job.applied, total));
        }
        if let Some(job) = &self.split_batch {
            let total = job.targets.len();
            return Some(("ページ分割".to_string(), job.done, total));
        }
        if let Some(p) = &self.align_detect {
            let p = p.lock().unwrap();
            return Some(("縦整列（直線検出）".to_string(), p.done, p.total));
        }
        if let Some(p) = &self.warp_detect {
            let p = p.lock().unwrap();
            return Some(("湾曲補正（曲線検出）".to_string(), p.done, p.total));
        }
        if let FreezeState::Running(p) = &self.freeze_state {
            let p = p.lock().unwrap();
            return Some(("凍結".to_string(), p.done, p.total));
        }
        if let ExportOutcome::Running(p) = &self.export_outcome {
            let p = p.lock().unwrap();
            return Some(("書き出し".to_string(), p.done, p.total));
        }
        if let EstimateOutcome::Running(p) = &self.estimate_outcome {
            let p = p.lock().unwrap();
            return Some(("サイズ見積り".to_string(), p.done, p.total));
        }
        None
    }

    /// 一括適用を開始する: 事前に組み立てた ops をチャンク単位で適用しながら進捗と
    /// 画面ロックを出す。適用（履歴追記）自体は軽いのでメインスレッドで行い、
    /// 重い再合成はフレーム側の差分レンダリングが担う。ops が空なら何もしない。
    /// 凍結（ロック）中のページの ops はここで除外し、スキップ件数を完了メッセージへ反映する。
    fn start_batch(
        &mut self,
        cx: &mut Context<Self>,
        label: &str,
        ops: Vec<(PageId, EditOp)>,
        done_message: String,
    ) {
        // 実行中の再入は防ぐ（二重適用で履歴に同じ ops が 2 回入る事故の防止。
        // 通常は全面スクリムが操作を遮断するが、防御としても確認する）
        if self.batch.is_some() || ops.is_empty() {
            return;
        }
        // 凍結（ロック）ページを除く（編集は拒否されるため、ops 側で先に除外して
        // 件数を正確に報告する）
        let mut frozen = 0;
        let editable: Vec<(PageId, EditOp)> = ops
            .into_iter()
            .filter_map(|(id, op)| {
                if self.book.page(id).is_some_and(|p| p.is_frozen()) {
                    frozen += 1;
                    None
                } else {
                    Some((id, op))
                }
            })
            .collect();
        if editable.is_empty() {
            // 全部が凍結だったときは適用せずに案内する
            if frozen > 0 {
                self.status = Some(
                    "対象ページはすべて凍結（ロック）されています（凍結を戻してから適用してください）"
                        .to_string(),
                );
                cx.notify();
            }
            return;
        }
        let mut done_message = done_message;
        if frozen > 0 {
            done_message.push_str(&format!("（凍結 {frozen} ページはロックのためスキップ）"));
        }
        self.batch = Some(BatchJob {
            label: label.to_string(),
            ops: editable,
            next: 0,
            applied: 0,
            done_message,
        });
        cx.notify();
        let this = cx.entity().downgrade();
        App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
            poll_batch_apply(this, cx).await
        })
        .detach();
    }

    /// 適用範囲へ操作を一括適用（回転・デスキュー・レベル・ノイズ・地色統一用）。
    /// 凍結（ロック）ページは対象外となり、スキップ件数をステータスへ報告する
    fn apply_scoped(&mut self, op: EditOp) {
        let ids = self.scope_indices();
        if ids.is_empty() {
            return;
        }
        let frozen = ids.iter().filter(|&&i| self.is_frozen(i)).count();
        let label = op.label();
        self.apply_to_pages(&ids, op);
        let mut msg = format!("{}・{}を適用", self.scope_label(), label);
        if frozen > 0 {
            msg.push_str(&format!("（凍結 {frozen} ページはロックのためスキップ）"));
        }
        self.status = Some(msg);
    }

    /// 「一括適用」ボタン: 現在選択中のツールの適用操作を、チェック ON ページへ適用する。
    /// 位置依存の操作（スポット除去・挿入）と表示を見ながら回す回転（±90°）は対象外。
    fn bulk_apply(&mut self, cx: &mut Context<Self>) {
        match self.tool {
            Tool::Deskew | Tool::Level | Tool::Denoise | Tool::Resize => {
                self.apply_param_checked(cx);
            }
            Tool::Align => self.apply_align_checked(cx),
            Tool::Warp => self.apply_warp_checked(cx),
            Tool::Crop => self.apply_crop_checked(cx),
            Tool::GapFill => self.apply_gap_checked(cx),
            Tool::ColorMatch => self.apply_color_checked(cx),
            Tool::ShadowRemove => self.apply_shadow_checked(cx),
            Tool::Watermark => self.apply_watermark(cx),
            Tool::SpotRemove => {
                self.status = Some(
                    "スポット除去はページをクリックして適用します（一括適用の対象外です）".to_string(),
                );
                cx.notify();
            }
            Tool::Insert => {
                self.status = Some(
                    "ページ挿入は一括適用の対象外です（位置の前/後と「挿入」ボタンで行います）".to_string(),
                );
                cx.notify();
            }
            Tool::Split => {
                self.apply_split_checked(cx);
            }
            Tool::None => {
                self.status = Some(
                    "ツールを選択してください（選択中のツール操作をチェックしたページへ一括適用します）"
                        .to_string(),
                );
                cx.notify();
            }
        }
        cx.notify();
    }

    fn set_tool(&mut self, tool: Tool) {
        // TEMP DIAGNOSTIC: ツール切替の順番を実測する
        println!(
            "[TEMP DIAG] set_tool from={} to={}",
            self.tool.label(),
            tool.label()
        );
        self.tool = tool;
        self.resize_edit = None;
        self.drag = None;
        self.freehand = None;
        // 領域の選択・ドラッグ・右クリックメニューはツール切替で解除
        // （領域そのもの（地色範囲・陰影範囲）はセッション状態として保持する）
        self.region_sel.clear();
        self.region_drag = None;
        self.vertex_drag = None;
        self.region_ctx = None;
        // トリミングの青枠はツールを離れたら破棄する（再選択で作り直し）
        if tool != Tool::Crop {
            self.crop = None;
            self.crop_adjust = None;
        }
        // デスキューの検出直線はツールを離れたら破棄する
        if tool != Tool::Deskew {
            self.deskew_line = None;
        }
        // 基点色・範囲はセッション状態として保持する（ツールを離れても失わない）
        // リサイズは表示中ページの現在サイズを初期値にする（適用直前の実寸を基準に調整）
        if tool == Tool::Resize {
            if let Some(index) = self.current_slot().first().copied()
                && let Some(id) = self.page_at(index)
            {
                let (w, h) = self.page_render_dims(id);
                if w > 0 && h > 0 {
                    self.params.resize_w = w;
                    self.params.resize_h = h;
                }
            }
        }
        // ページ挿入は現在の基準ページ（「このページを基準」未指定なら縦最大）の実寸を初期値にする
        if tool == Tool::Insert && self.page_count() > 0 {
            let basis = self
                .fit_basis
                .map(|b| b.min(self.page_count() - 1))
                .unwrap_or_else(|| self.tallest_page_index());
            if let Some(id) = self.page_at(basis) {
                let (w, h) = self.page_render_dims(id);
                if w > 0 && h > 0 {
                    self.insert_w = w;
                    self.insert_h = h;
                }
            }
        }
    }

    /// パラメータの増減（範囲内にクランプ）
    fn nudge_param(&mut self, nudge: ParamNudge) {
        match nudge {
            ParamNudge::Deskew(d) => {
                self.params.deskew_deg = (self.params.deskew_deg + d).clamp(-5.0, 5.0);
            }
            ParamNudge::LevelBlack(d) => {
                let v = (self.params.level_black as i32 + d as i32).clamp(0, 255) as u8;
                self.params.level_black = v.min(self.params.level_white.saturating_sub(1));
            }
            ParamNudge::LevelWhite(d) => {
                let v = (self.params.level_white as i32 + d as i32).clamp(0, 255) as u8;
                self.params.level_white = v.max(self.params.level_black.saturating_add(1));
            }
            ParamNudge::Denoise(d) => {
                self.params.denoise =
                    (self.params.denoise as i32 + d as i32).clamp(1, 4) as u8;
            }
            ParamNudge::SpotRadius(d) => {
                self.params.spot_radius =
                    (self.params.spot_radius as i32 + d).clamp(1, 100) as u32;
            }
            ParamNudge::InsertW(d) => {
                self.insert_w = (self.insert_w as i32 + d).clamp(1, 20000) as u32;
            }
            ParamNudge::InsertH(d) => {
                self.insert_h = (self.insert_h as i32 + d).clamp(1, 20000) as u32;
            }
            ParamNudge::WatermarkStrength(d) => {
                self.watermark_strength = (self.watermark_strength + d as f32 * WM_STRENGTH_STEP)
                    .clamp(WM_STRENGTH_STEP, 1.0);
            }
            ParamNudge::PullStrength(d) => {
                self.pull_strength_pct = (self.pull_strength_pct + d).clamp(0, 100);
            }
            ParamNudge::ShadowStrength(d) => {
                self.shadow_strength_pct = (self.shadow_strength_pct + d).clamp(0, 100);
            }
            ParamNudge::PickTol(d) => {
                self.pick_tol = (self.pick_tol as i32 + d as i32 * PICK_TOL_STEP as i32)
                    .clamp(0, 255) as u8;
            }
        }
    }

    /// パラメータツールの現在値から操作を組み立てる（デスキュー・レベル・ノイズ・リサイズのみ）
    fn param_op(&self) -> Option<EditOp> {
        let p = &self.params;
        match self.tool {
            Tool::Deskew => Some(EditOp::Deskew {
                degrees: p.deskew_deg,
                fill: p.deskew_fill,
            }),
            Tool::Level => Some(EditOp::Level {
                black: p.level_black,
                white: p.level_white,
                gamma: 1.0,
            }),
            Tool::Denoise => Some(EditOp::Denoise { strength: p.denoise }),
            Tool::Resize => Some(EditOp::Resize {
                width: p.resize_w,
                height: p.resize_h,
            }),
            _ => None,
        }
    }

    /// パラメータ行の「適用」: デスキュー・レベル・ノイズ・リサイズを適用範囲（表示中/左/右）へ適用する
    fn apply_param_tool(&mut self, cx: &mut Context<Self>) {
        let Some(op) = self.param_op() else { return };
        let indices = self.scope_indices();
        let label = op.label();
        let ops: Vec<(PageId, EditOp)> = indices
            .iter()
            .filter_map(|&i| self.page_at(i).map(|id| (id, op.clone())))
            .collect();
        let done_message = format!("{}・{}を適用", self.scope_label(), label);
        self.start_batch(cx, &label, ops, done_message);
    }

    /// 一括適用: パラメータツールの現在値をチェック ON ページへ適用する
    fn apply_param_checked(&mut self, cx: &mut Context<Self>) {
        let Some(op) = self.param_op() else {
            self.status = Some("このツールは一括適用の対象外です".to_string());
            cx.notify();
            return;
        };
        let indices = self.checked_indices();
        if indices.is_empty() {
            self.status = Some("チェックしたページがありません（右のページ一覧でチェックしてください）".to_string());
            cx.notify();
            return;
        }
        let label = op.label();
        let ops: Vec<(PageId, EditOp)> = indices
            .iter()
            .filter_map(|&i| self.page_at(i).map(|id| (id, op.clone())))
            .collect();
        let n = ops.len();
        let done_message = format!("チェック {n} ページ・{label}を適用");
        self.start_batch(cx, &label, ops, done_message);
    }

    /// 青枠を対象ページ index 群の各ページの ops として組み立てる（適用はしない）。
    /// 適用は `start_batch` で行う（フレームごとに進捗と画面ロックを出す）。
    fn build_crop_ops(&mut self, indices: &[usize]) -> Option<Vec<(PageId, EditOp)>> {
        let c = self.crop?;
        let aid = self.page_at(c.page_index)?;
        let (aw, ah) = self.page_render_dims(aid);
        let fx0 = c.x0 as f32 / aw.max(1) as f32;
        let fy0 = c.y0 as f32 / ah.max(1) as f32;
        let fx1 = c.x1 as f32 / aw.max(1) as f32;
        let fy1 = c.y1 as f32 / ah.max(1) as f32;
        let mut ops = Vec::new();
        for &i in indices {
            let Some(id) = self.page_at(i) else { continue };
            let (w, h) = self.page_render_dims(id);
            let op = EditOp::Crop {
                x: (fx0 * w as f32).min(w.saturating_sub(1) as f32) as u32,
                y: (fy0 * h as f32).min(h.saturating_sub(1) as f32) as u32,
                w: ((fx1 - fx0) * w as f32).max(1.0) as u32,
                h: ((fy1 - fy0) * h as f32).max(1.0) as u32,
            };
            ops.push((id, op));
        }
        self.crop = None;
        self.crop_adjust = None;
        Some(ops)
    }

    /// トリミング: 青枠を適用範囲（表示中/左/右）の各ページへ適用する。「適用」ボタンで呼ばれる。
    fn apply_crop_frame(&mut self, cx: &mut Context<Self>) {
        if self.crop.is_none() {
            self.status = Some("画像をクリックして青枠を表示してください".to_string());
            cx.notify();
            return;
        }
        let indices = self.scope_indices();
        let Some(ops) = self.build_crop_ops(&indices) else {
            self.status = Some("枠のページが読み込めません".to_string());
            cx.notify();
            return;
        };
        let done_message = format!("{}・トリミングを適用", self.scope_label());
        self.start_batch(cx, "トリミング", ops, done_message);
    }

    /// 一括適用: 青枠をチェック ON ページへ適用する。
    fn apply_crop_checked(&mut self, cx: &mut Context<Self>) {
        if self.crop.is_none() {
            self.status = Some("画像をクリックして青枠を表示してください".to_string());
            cx.notify();
            return;
        }
        let indices = self.checked_indices();
        if indices.is_empty() {
            self.status = Some("チェックしたページがありません（右のページ一覧でチェックしてください）".to_string());
            cx.notify();
            return;
        }
        let Some(ops) = self.build_crop_ops(&indices) else {
            self.status = Some("枠のページが読み込めません".to_string());
            cx.notify();
            return;
        };
        let n = ops.len();
        let done_message = format!("チェック {n} ページ・トリミングを適用");
        self.start_batch(cx, "トリミング", ops, done_message);
    }

    /// 隙間処理: ドラッグ矩形を各ページのタイルと交差させて帯へ分割し、正規化して確定する。
    /// 塗る向きは帯がページのどちら半分にあるかで決める（左半分 = 帯の右端の色を左へ = FillLeft、
    /// 右半分 = 帯の左端の色を右へ = FillRight）。見開きの左ページは右半分、右ページは左半分になる。
    fn finalize_gap(&mut self, drag: DragState, window: &mut Window) {
        let (dx0, dy0) = (f32::from(drag.start.x), f32::from(drag.start.y) - HEADER_H);
        let (dx1, dy1) = (f32::from(drag.current.x), f32::from(drag.current.y) - HEADER_H);
        let (dx0, dx1) = (dx0.min(dx1), dx0.max(dx1));
        let (dy0, dy1) = (dy0.min(dy1), dy0.max(dy1));
        if dx1 - dx0 < PULL_MIN_DRAG || dy1 - dy0 < PULL_MIN_DRAG {
            self.status = Some(
                "隙間の指定が小さすぎます。見開きの谷側（2 枚の間）をドラッグしてください".to_string(),
            );
            return;
        }
        self.gap_bands = Some(GapBands { bands: Vec::new() });
        for (index, rect) in self.canvas_tiles(window) {
            let (rx0, ry0) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
            let (rx1, ry1) = (
                rx0 + f32::from(rect.size.width),
                ry0 + f32::from(rect.size.height),
            );
            let ix0 = dx0.max(rx0);
            let iy0 = dy0.max(ry0);
            let ix1 = dx1.min(rx1);
            let iy1 = dy1.min(ry1);
            if ix1 - ix0 < PULL_MIN_DRAG || iy1 - iy0 < PULL_MIN_DRAG {
                continue;
            }
            let fx0 = ((ix0 - rx0) / (rx1 - rx0)).clamp(0.0, 1.0);
            let fy0 = ((iy0 - ry0) / (ry1 - ry0)).clamp(0.0, 1.0);
            let fx1 = ((ix1 - rx0) / (rx1 - rx0)).clamp(0.0, 1.0);
            let fy1 = ((iy1 - ry0) / (ry1 - ry0)).clamp(0.0, 1.0);
            let dir = if (fx0 + fx1) / 2.0 < 0.5 {
                GapFillDir::FillLeft
            } else {
                GapFillDir::FillRight
            };
            self.gap_bands.as_mut().unwrap().bands.push(GapBand {
                page: index,
                x0: fx0,
                y0: fy0,
                x1: fx1,
                y1: fy1,
                dir,
            });
        }
        let Some(g) = &self.gap_bands else { return };
        if g.bands.is_empty() {
            self.status = Some(
                "隙間の指定がページの外です。見開きの谷側（2 枚の間）をドラッグしてください".to_string(),
            );
            self.gap_bands = None;
            return;
        }
        // 帯を指定したページを適用範囲の既定値にする（見開きをまたぐ帯は表示中のまま）
        let (mut pages, band_count): (Vec<usize>, usize) = match &self.gap_bands {
            Some(g) => (g.bands.iter().map(|b| b.page).collect(), g.bands.len()),
            None => return,
        };
        pages.sort_unstable();
        pages.dedup();
        if let [page] = pages.as_slice() {
            self.scope_follow_page(*page);
        }
        self.status = Some(format!(
            "隙間を指定（{band_count} ページの帯・緑の囲い）。「適用」で適用範囲へ埋めます"
        ));
    }

    /// 隙間処理: 確定済みの帯を、指定ページ index 群の各ページへの `EditOp::GapFill` の
/// 列として組み立てる（適用はしない。`start_batch` でチャンク適用する）。
/// 色は適用時にそのページの端列から取るので、ページごとの地色に合わせて埋まる。
fn build_gap_ops(&mut self, indices: &[usize]) -> Vec<(PageId, EditOp)> {
        let Some(g) = self.gap_bands.clone() else { return Vec::new() };
        let mut ops = Vec::new();
        for band in &g.bands {
            for &p in indices {
                let Some(id) = self.page_at(p) else { continue };
                ops.push((
                    id,
                    EditOp::GapFill {
                        x0: band.x0,
                        y0: band.y0,
                        x1: band.x1,
                        y1: band.y1,
                        dir: band.dir,
                    },
                ));
            }
        }
        ops
    }

    /// 隙間処理「適用」: 確定済みの帯を適用範囲（表示中/左/右）のページへ適用する。
    /// 帯が適用範囲のページに無ければ何もしない（帯のページへ範囲を合わせる運用）。
    fn apply_gap(&mut self, cx: &mut Context<Self>) {
        if self.gap_bands.is_none() {
            self.status = Some(
                "見開きの谷側（2 枚の間）をドラッグして隙間の帯を指定してください".to_string(),
            );
            cx.notify();
            return;
        }
        let targets = self.scope_indices();
        // 適用範囲内にある帯だけを、その帯のページへ適用する
        let mut band_apply = 0;
        if let Some(g) = &self.gap_bands {
            for band in &g.bands {
                if !targets.contains(&band.page) {
                    continue;
                }
                let op = EditOp::GapFill {
                    x0: band.x0,
                    y0: band.y0,
                    x1: band.x1,
                    y1: band.y1,
                    dir: band.dir,
                };
                if let Some(id) = self.page_at(band.page)
                    && self.book.apply_op(id, op)
                {
                    band_apply += 1;
                }
            }
        }
        if band_apply > 0 {
            self.render_dims.clear();
        }
        self.status = Some(if band_apply > 0 {
            format!("{}・隙間埋めを適用", self.scope_label())
        } else {
            "適用範囲に隙間の帯がありません（帯のあるページへ適用範囲を合わせてください）".to_string()
        });
        cx.notify();
    }

    /// 一括適用: 確定済みの各帯を、チェック ON ページの全ページへ適用する。
    fn apply_gap_checked(&mut self, cx: &mut Context<Self>) {
        if self.gap_bands.is_none() {
            self.status = Some(
                "見開きの谷側（2 枚の間）をドラッグして隙間の帯を指定してください".to_string(),
            );
            cx.notify();
            return;
        }
        let indices = self.checked_indices();
        if indices.is_empty() {
            self.status = Some("チェックしたページがありません（右のページ一覧でチェックしてください）".to_string());
            cx.notify();
            return;
        }
        let ops = self.build_gap_ops(&indices);
        let n = ops.len();
        let done_message = format!("チェック {n} ページ・隙間埋めを適用");
        self.start_batch(cx, "隙間埋め", ops, done_message);
    }

    /// デスキュー: 直線指定モードのドラッグ矩形をアンカーページの正規化座標へ変換し、
    /// 範囲内の直線を検出して補正角度をパラメータへ反映する。検出した直線は緑で表示する。
    fn finalize_deskew_line(&mut self, drag: DragState, window: &mut Window) {
        let Some(id) = self.page_at(drag.page_index) else { return };
        // アンカーページのタイル矩形（描画と同一の計算）。先に取っておく（render 借用と分離）
        let mut hit = None;
        for (index, r) in self.canvas_tiles(window) {
            if index == drag.page_index {
                hit = Some(r);
                break;
            }
        }
        let Some(rect) = hit else { return };
        let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
        let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
        if rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let (dx0, dy0) = (f32::from(drag.start.x), f32::from(drag.start.y) - HEADER_H);
        let (dx1, dy1) = (f32::from(drag.current.x), f32::from(drag.current.y) - HEADER_H);
        let fx0 = ((dx0.min(dx1) - rx) / rw).clamp(0.0, 1.0);
        let fy0 = ((dy0.min(dy1) - ry) / rh).clamp(0.0, 1.0);
        let fx1 = ((dx0.max(dx1) - rx) / rw).clamp(0.0, 1.0);
        let fy1 = ((dy0.max(dy1) - ry) / rh).clamp(0.0, 1.0);
        let Some(img) = self.book.render_page(id) else { return };
        if img.width() < 2 || img.height() < 2 {
            return;
        }
        // TEMP DIAGNOSTIC: デスキーの選択範囲（正規化 bbox）を実測する
        println!(
            "[TEMP DIAG] deskew_line page={} x {fx0:.3}..{fx1:.3} y {fy0:.3}..{fy1:.3}",
            drag.page_index
        );
        let cfg = self.deskew_precision.config(self.deskew_orient);
        match estimate_line_angle_with(img, fx0, fy0, fx1, fy1, &cfg) {
            Some(angle) => {
                let fix = straighten_degrees_to(angle, self.deskew_orient);
                self.deskew_line = Some(DeskewLine {
                    page: drag.page_index,
                    x0: fx0,
                    y0: fy0,
                    x1: fx1,
                    y1: fy1,
                    angle,
                });
                self.params.deskew_deg = fix;
                let orient_label = match self.deskew_orient {
                    LineOrientation::Auto => "自動",
                    LineOrientation::Horizontal => "水平",
                    LineOrientation::Vertical => "垂直",
                };
                self.status = Some(format!(
                    "直線を検出: {angle:.2}° → 補正 {fix:.2}°（{orient_label}・{}）。「適用」でページ全体を回転",
                    self.deskew_precision.label()
                ));
            }
            None => {
                self.status = Some(
                    "直線を検出できませんでした。傾きのある直線を含む範囲をもう一度ドラッグしてください"
                        .to_string(),
                );
            }
        }
    }

    /// 縦位置整列: ドラッグ矩形をアンカーページの正規化座標へ変換し、範囲内の水平線の
    /// 縦位置を検出して基準線にする。検出した線は緑の水平ガイドで表示する。
    fn finalize_align_ref(&mut self, drag: DragState, window: &mut Window) {
        let Some(id) = self.page_at(drag.page_index) else { return };
        // アンカーページのタイル矩形（描画と同一の計算）。先に取っておく（render 借用と分離）
        let mut hit = None;
        for (index, r) in self.canvas_tiles(window) {
            if index == drag.page_index {
                hit = Some(r);
                break;
            }
        }
        let Some(rect) = hit else { return };
        let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
        let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
        if rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let (dx0, dy0) = (f32::from(drag.start.x), f32::from(drag.start.y) - HEADER_H);
        let (dx1, dy1) = (f32::from(drag.current.x), f32::from(drag.current.y) - HEADER_H);
        let fx0 = ((dx0.min(dx1) - rx) / rw).clamp(0.0, 1.0);
        let fy0 = ((dy0.min(dy1) - ry) / rh).clamp(0.0, 1.0);
        let fx1 = ((dx0.max(dx1) - rx) / rw).clamp(0.0, 1.0);
        let fy1 = ((dy0.max(dy1) - ry) / rh).clamp(0.0, 1.0);
        let Some(img) = self.book.render_page(id) else { return };
        if img.width() < 2 || img.height() < 2 {
            return;
        }
        match estimate_horiz_line_y(img, fx0, fy0, fx1, fy1) {
            Some(y) => {
                self.align_ref = Some(AlignRef {
                    page: drag.page_index,
                    x0: fx0,
                    y0: fy0,
                    x1: fx1,
                    y1: fy1,
                    y,
                });
                self.status = Some(format!(
                    "基準線を検出: p.{} y={:.1}%。「適用」で対象ページをこの高さに揃える",
                    drag.page_index + 1,
                    y * 100.0
                ));
            }
            None => {
                self.status = Some(
                    "水平線を検出できませんでした。文字行・罫線を含む範囲をもう一度ドラッグしてください"
                        .to_string(),
                );
            }
        }
    }

    /// 湾曲補正: ドラッグ確定で範囲内の水平線の曲線（列ごとの縦位置）を検出する。
    /// warp_ref に保存し、適用時は各ページの曲線を「水平な一直線」に揃える。
    fn finalize_warp_ref(&mut self, drag: DragState, window: &mut Window) {
        let Some(id) = self.page_at(drag.page_index) else { return };
        // アンカーページのタイル矩形（描画と同一の計算）。先に取っておく（render 借用と分離）
        let mut hit = None;
        for (index, r) in self.canvas_tiles(window) {
            if index == drag.page_index {
                hit = Some(r);
                break;
            }
        }
        let Some(rect) = hit else { return };
        let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
        let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
        if rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let (dx0, dy0) = (f32::from(drag.start.x), f32::from(drag.start.y) - HEADER_H);
        let (dx1, dy1) = (f32::from(drag.current.x), f32::from(drag.current.y) - HEADER_H);
        let fx0 = ((dx0.min(dx1) - rx) / rw).clamp(0.0, 1.0);
        let fy0 = ((dy0.min(dy1) - ry) / rh).clamp(0.0, 1.0);
        let fx1 = ((dx0.max(dx1) - rx) / rw).clamp(0.0, 1.0);
        let fy1 = ((dy0.max(dy1) - ry) / rh).clamp(0.0, 1.0);
        let Some(img) = self.book.render_page(id) else { return };
        if img.width() < 2 || img.height() < 2 {
            return;
        }
        match estimate_line_curve(img, fx0, fy0, fx1, fy1) {
            Some(ys) => {
                let mean = ys.iter().sum::<f32>() / ys.len() as f32;
                self.warp_ref = Some(WarpRef {
                    page: drag.page_index,
                    x0: fx0,
                    y0: fy0,
                    x1: fx1,
                    y1: fy1,
                    ys: ys.clone(),
                });
                self.status = Some(format!(
                    "曲線を検出: p.{} 曲線の高さ {:.1}〜{:.1}%。「適用」で線を水平（高さ {:.1}%）に揃える",
                    drag.page_index + 1,
                    ys.iter().cloned().fold(f32::MAX, f32::min) * 100.0,
                    ys.iter().cloned().fold(f32::MIN, f32::max) * 100.0,
                    mean * 100.0
                ));
            }
            None => {
                self.status = Some(
                    "水平線を検出できませんでした。文字行・罫線を含む範囲をもう一度ドラッグしてください"
                        .to_string(),
                );
            }
        }
    }

    /// 湾曲補正: 対象ページごとに基準曲線と同じ横範囲・ref_y 近傍の帯の水平線の曲線を
    /// 検出し、「そのページの線を水平な一直線にする」列ごとのシフト（dy = 平均 - 各列）から
    /// WarpV op を組み立てる。(ops, 曲線が検出できなかったページ数) を返す。
    /// すでに水平（シフト幅 0.5px 未満）のページは ops に含めない。
    /// 表示中ページの同期検出用（一括適用は compute_warp_shifts をバックグラウンドで使う）。
    fn build_warp_ops(&mut self, indices: &[usize]) -> (Vec<(PageId, EditOp)>, usize) {
        let Some(r) = self.warp_ref.clone() else {
            return (Vec::new(), 0);
        };
        let ref_y = r.ys.iter().sum::<f32>() / r.ys.len() as f32;
        let mut ops = Vec::new();
        let mut undetected = 0;
        for &i in indices {
            let Some(id) = self.page_at(i) else { continue };
            let Some(img) = self.book.render_page(id) else {
                undetected += 1;
                continue;
            };
            let (y0b, y1b) = (
                (ref_y - ALIGN_SEARCH_BAND).max(0.0),
                (ref_y + ALIGN_SEARCH_BAND).min(1.0),
            );
            match estimate_line_curve(img, r.x0, y0b, r.x1, y1b) {
                Some(ys) => {
                    let h = img.height() as f32;
                    let mean = ys.iter().sum::<f32>() / ys.len() as f32;
                    let dy: Vec<f32> = ys.iter().map(|y| mean - y).collect();
                    if dy.iter().map(|d| d.abs()).fold(0.0f32, f32::max) * h < 0.5 {
                        continue;
                    }
                    ops.push((id, EditOp::WarpV { dy }));
                }
                None => undetected += 1,
            }
        }
        (ops, undetected)
    }

    /// 湾曲補正「適用」: 適用範囲（表示中/左/右）のページの曲線を水平な一直線に揃える。
    fn apply_warp(&mut self, cx: &mut Context<Self>) {
        if self.warp_ref.is_none() {
            self.status = Some(
                "基準ページでドラッグして曲線（文字行・罫線）を含む範囲を指定してください".to_string(),
            );
            cx.notify();
            return;
        }
        let indices = self.scope_indices();
        let (ops, undetected) = self.build_warp_ops(&indices);
        if ops.is_empty() {
            self.status = Some(if undetected > 0 {
                format!("補正できるページがありません（{undetected} ページで曲線が検出できませんでした）")
            } else {
                "対象ページはすでに水平です".to_string()
            });
            cx.notify();
            return;
        }
        let n = ops.len();
        let mut done_message = format!("{}・湾曲補正 {n} ページを適用", self.scope_label());
        if undetected > 0 {
            done_message.push_str(&format!("（{undetected} ページは曲線が検出できずスキップ）"));
        }
        self.start_batch(cx, "湾曲補正", ops, done_message);
    }

    /// 縦位置整列: 対象ページごとに基準線と同じ横範囲・ref_y 近傍の帯の水平線を検出し、
    /// 基準線との差から AlignShift op を組み立てる。(ops, 直線が検出できなかったページ数) を返す。
    /// すでに揃っているページ（シフト 0.5px 未満）は ops に含めない。
    /// 検出は `estimate_horiz_line_y_near`（ref_y ± 10% の帯で最寄りの線）なので、
    /// ページ間の位置ずれが基準ページで指定した矩形の高さを超えていても検出できる。
    /// 表示中ページの同期検出用（一括適用は compute_align_shifts をバックグラウンドで使う）。
    fn build_align_ops(&mut self, indices: &[usize]) -> (Vec<(PageId, EditOp)>, usize) {
        let Some(r) = self.align_ref.clone() else {
            return (Vec::new(), 0);
        };
        let mut ops = Vec::new();
        let mut undetected = 0;
        for &i in indices {
            let Some(id) = self.page_at(i) else { continue };
            let Some(img) = self.book.render_page(id) else {
                undetected += 1;
                continue;
            };
            match estimate_horiz_line_y_near(img, r.x0, r.x1, r.y) {
                Some(y) => {
                    let dy = r.y - y;
                    if (dy * img.height() as f32).abs() >= 0.5 {
                        ops.push((id, EditOp::AlignShift { dy }));
                    }
                }
                None => undetected += 1,
            }
        }
        (ops, undetected)
    }

    /// 縦位置整列「適用」: 適用範囲（表示中/左/右）のページを基準線の高さに揃える。
    fn apply_align(&mut self, cx: &mut Context<Self>) {
        if self.align_ref.is_none() {
            self.status = Some(
                "基準ページでドラッグして基準線（文字行・罫線）を指定してください".to_string(),
            );
            cx.notify();
            return;
        }
        let indices = self.scope_indices();
        let (ops, undetected) = self.build_align_ops(&indices);
        if ops.is_empty() {
            self.status = Some(if undetected > 0 {
                format!("整列できるページがありません（{undetected} ページで直線が検出できませんでした）")
            } else {
                "対象ページはすでに基準線に揃っています".to_string()
            });
            cx.notify();
            return;
        }
        let n = ops.len();
        let mut done_message = format!("{}・縦整列 {n} ページを適用", self.scope_label());
        if undetected > 0 {
            done_message.push_str(&format!("（{undetected} ページは直線が検出できずスキップ）"));
        }
        self.start_batch(cx, "縦整列", ops, done_message);
    }

    /// 一括適用: チェック ON ページを基準線の高さに揃える。直線検出には各ページの
    /// レンダリングが必要なため、スナップショットを取ってバックグラウンドで計算し
    /// （凍結と同じ方式）、完了後に組み立てた ops をメインスレッドでチャンク適用する。
    fn apply_align_checked(&mut self, cx: &mut Context<Self>) {
        if self.align_detect.is_some() || self.batch.is_some() {
            return;
        }
        let Some(r) = self.align_ref.clone() else {
            self.status = Some(
                "基準ページでドラッグして基準線（文字行・罫線）を指定してください".to_string(),
            );
            cx.notify();
            return;
        };
        let targets = self.checked_indices();
        if targets.is_empty() {
            self.status = Some("チェックしたページがありません（右のページ一覧でチェックしてください）".to_string());
            cx.notify();
            return;
        }
        // 軽量スナップショット（元バイト列 + 履歴）+ 適用時の編集検出用 revision を取る
        let snapshot = self.book.export_snapshot();
        let revisions: Vec<u64> = self.book.pages().iter().map(|p| p.revision()).collect();
        let progress = Arc::new(Mutex::new(ExportProgress {
            done: 0,
            total: targets.len(),
        }));
        self.align_detect = Some(progress.clone());
        cx.notify();

        let (done_tx, done_rx) = mpsc::channel::<Vec<(usize, f32)>>();
        let progress2 = progress.clone();
        let targets2 = targets.clone();
        let (x0, x1, ref_y) = (r.x0, r.x1, r.y);
        cx.background_executor()
            .spawn(async move {
                let shifts = compute_align_shifts(
                    &snapshot,
                    &targets2,
                    x0,
                    x1,
                    ref_y,
                    &mut |done, total| {
                        *progress2.lock().unwrap() = ExportProgress { done, total };
                    },
                );
                let _ = done_tx.send(shifts);
            })
            .detach();
        let this = cx.entity().downgrade();
        App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
            poll_align_detect(this, cx, revisions, targets, progress, done_rx).await
        })
        .detach();
    }

    /// 一括適用: チェック ON ページの曲線を水平な一直線に揃える（湾曲補正）。
    /// 曲線検出には各ページのレンダリングが必要なため、スナップショットを取って
    /// バックグラウンドで計算し（縦位置整列と同じ方式）、完了後に組み立てた ops を
    /// メインスレッドでチャンク適用する。
    fn apply_warp_checked(&mut self, cx: &mut Context<Self>) {
        if self.warp_detect.is_some() || self.batch.is_some() {
            return;
        }
        let Some(r) = self.warp_ref.clone() else {
            self.status = Some(
                "基準ページでドラッグして曲線（文字行・罫線）を含む範囲を指定してください".to_string(),
            );
            cx.notify();
            return;
        };
        let targets = self.checked_indices();
        if targets.is_empty() {
            self.status = Some("チェックしたページがありません（右のページ一覧でチェックしてください）".to_string());
            cx.notify();
            return;
        }
        // 軽量スナップショット（元バイト列 + 履歴）+ 適用時の編集検出用 revision を取る
        let snapshot = self.book.export_snapshot();
        let revisions: Vec<u64> = self.book.pages().iter().map(|p| p.revision()).collect();
        let progress = Arc::new(Mutex::new(ExportProgress {
            done: 0,
            total: targets.len(),
        }));
        self.warp_detect = Some(progress.clone());
        cx.notify();

        let (done_tx, done_rx) = mpsc::channel::<Vec<(usize, Vec<f32>)>>();
        let progress2 = progress.clone();
        let targets2 = targets.clone();
        let (x0, x1, ref_y) = (r.x0, r.x1, r.ys.iter().sum::<f32>() / r.ys.len() as f32);
        cx.background_executor()
            .spawn(async move {
                let shifts = compute_warp_shifts(
                    &snapshot,
                    &targets2,
                    x0,
                    x1,
                    ref_y,
                    &mut |done, total| {
                        *progress2.lock().unwrap() = ExportProgress { done, total };
                    },
                );
                let _ = done_tx.send(shifts);
            })
            .detach();
        let this = cx.entity().downgrade();
        App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
            poll_warp_detect(this, cx, revisions, targets, progress, done_rx).await
        })
        .detach();
    }

    /// スポット除去: クリック位置を正規化し、**クリックしたページのみ**へ適用する
    /// （見開き表示でも他ページには及ばない。地色統一と同じ「選択したページのみ」の原則）。
    fn apply_spot(&mut self, anchor: usize, x: u32, y: u32, cx: &mut Context<Self>) {
        let Some(aid) = self.page_at(anchor) else { return };
        // 凍結（ロック）中のページは編集できない
        if self.is_frozen(anchor) {
            self.status = Some(format!(
                "p.{} は凍結（ロック）されているため編集できません（凍結を戻すか別のページへ）",
                anchor + 1
            ));
            cx.notify();
            return;
        }
        let (aw, ah) = self.page_render_dims(aid);
        // クリックしたページを適用範囲の既定値にする（凍結など後続操作の対象を合わせる）
        self.scope_follow_page(anchor);
        let fx = x as f32 / aw.max(1) as f32;
        let fy = y as f32 / ah.max(1) as f32;
        let radius_frac = self.params.spot_radius as f32 / aw.max(1) as f32;
        // 適用した位置を記録（次の適用まで緑の輪郭で表示する）
        self.spot_applied = Some((anchor, fx, fy, radius_frac));
        let (w, h) = (aw, ah);
        let op = EditOp::SpotRemove {
            x: (fx * w as f32).min(w.saturating_sub(1) as f32) as u32,
            y: (fy * h as f32).min(h.saturating_sub(1) as f32) as u32,
            radius: (radius_frac * w as f32).round().max(1.0) as u32,
        };
        if self.book.apply_op(aid, op) {
            self.status = Some(format!("p.{}・スポット除去を適用", anchor + 1));
        }
        self.render_dims.clear();
        cx.notify();
    }

    // ---- 地色統一（基点色 + フリーハンド範囲） ----

    /// ウィンドウ座標の画素色を読み取る（表示中のレンダリング結果から）。
    fn sample_color_at(&mut self, pos: Point<Pixels>, window: &mut Window) -> Option<[u8; 3]> {
        let (index, x, y) = self.point_to_image(pos, window)?;
        let id = self.page_at(index)?;
        let img = self.book.render_page(id)?;
        let p = img.get_pixel(x, y);
        Some([p[0], p[1], p[2]])
    }

    /// クリック位置の画素を基点色としてサンプルする。
    fn sample_base_color(&mut self, pos: Point<Pixels>, window: &mut Window) {
        let Some([r, g, b]) = self.sample_color_at(pos, window) else {
            return;
        };
        self.base_color = Some([r, g, b]);
        self.status = Some(format!("基点色を選択: #{r:02X}{g:02X}{b:02X}"));
    }

    /// 地色統一: 確定した囲い（ページ分割済み）を範囲リストへ追加して選択する。
    /// 複数エリアを重ねて指定できる（新しい囲いは置き換えではなく追加）。
    fn add_color_poly(&mut self, polys: Vec<(usize, Vec<(f32, f32)>)>, done_label: &str) {
        // 見開きをまたぐ範囲は両ページへ配る前提なので適用範囲を表示中にする
        if polys.len() >= 2 {
            self.scope = ApplyScope::Visible;
        }
        let idx = self.color_polys.len();
        // TEMP DIAGNOSTIC: 地色範囲の追加内容（ページ・正規化 bbox）を実測する
        for (page, pts) in &polys {
            println!(
                "[TEMP DIAG] add_color_poly region={} page={} bbox={}",
                idx + 1,
                page,
                diag_bbox(pts)
            );
        }
        self.color_polys.push(ColorPoly { polys });
        self.region_sel.clear();
        self.region_sel.push(idx);
        self.status = Some(format!(
            "地色範囲 {} エリア目を追加（{done_label}）。適用率を設定して「適用」で基点色へ近づけます",
            idx + 1
        ));
    }

    /// 範囲指定が無効だったことを知らせる（確定済みの囲いは保持する）。
    fn invalid_color_poly(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
    }

    /// フリーハンド描画をページごとの正規化多角形へ分割する（3 頂点以上のページのみ採用）。
    /// 各頂点をその頂点が載っているページへ振り分ける（見開きをまたいだ囲いはページごとに分割）。
    fn split_freehand_by_page(
        &mut self,
        fh: &FreehandState,
        window: &mut Window,
    ) -> Vec<(usize, Vec<(f32, f32)>)> {
        // ページ → 頂点リスト（ウィンドウ座標を正規化して蓄積）
        let mut by_page: Vec<(usize, Vec<(f32, f32)>)> = Vec::new();
        for &p in &fh.points {
            // ページ上の頂点はそのページへ。ページの外（画面の隅など）にはみ出した頂点は
            // 作図開始ページの端（正規化 0..1 にクランプ）へ寄せて有効にする
            let hit = match self.point_to_image(p, window) {
                Some((idx, x, y)) => Some((idx, x as f32, y as f32)),
                None => match self.point_to_page_image(p, fh.page_index, window) {
                    Some((x, y)) => Some((fh.page_index, x, y)),
                    None => None,
                },
            };
            if let Some((idx, x, y)) = hit {
                let Some(id) = self.page_at(idx) else { continue };
                let (w, h) = self.page_render_dims(id);
                if w == 0 || h == 0 {
                    continue;
                }
                match by_page.iter_mut().find(|(i, _)| *i == idx) {
                    Some((_, pts)) => pts.push((x / w as f32, y / h as f32)),
                    None => by_page.push((idx, vec![(x / w as f32, y / h as f32)])),
                }
            }
        }
        by_page
            .into_iter()
            .filter(|(_, pts)| pts.len() >= 3)
            .collect()
    }

    /// フリーハンド描画をページごとの正規化多角形へ確定する。
    /// 有効なページが 1 つも無ければ範囲を通知し、無効だったことをステータスで知らせる。
    fn finalize_color_poly(&mut self, fh: &FreehandState, window: &mut Window) {
        let polys = self.split_freehand_by_page(fh, window);
        if polys.is_empty() {
            self.invalid_color_poly(format!(
                "範囲が小さすぎるかページの外で、囲いとして無効です。もう一度ドラッグしてください"
            ));
            return;
        }
        let total: usize = polys.iter().map(|(_, pts)| pts.len()).sum();
        let pages = polys.len();
        let done_label = if pages >= 2 {
            format!("{} ページにまたがる範囲（合計 {} 頂点）", pages, total)
        } else {
            format!("{} 頂点", total)
        };
        self.add_color_poly(polys, &done_label);
    }

    /// 矩形 / 円のドラッグをページごとの正規化多角形へ変換する。
    /// 矩形はドラッグ矩形と各ページのタイル矩形の交差で分割（見開きをまたげる）。
    /// 円は中心があるページ（ドラッグ開始ページ）にのみ適用する。
    /// 有効な多角形が 1 つも無ければ Err(無効理由) を返す。
    fn box_shape_polys(
        &mut self,
        drag: &DragState,
        window: &mut Window,
    ) -> Result<Vec<(usize, Vec<(f32, f32)>)>, String> {
        // ドラッグ矩形をキャンバス座標系（ヘッダー除き）にしてから、各ページのタイルと交差させる
        let dx0 = f32::from(drag.start.x).min(f32::from(drag.current.x));
        let dx1 = f32::from(drag.start.x).max(f32::from(drag.current.x));
        let dy0 = f32::from(drag.start.y).min(f32::from(drag.current.y)) - HEADER_H;
        let dy1 = f32::from(drag.start.y).max(f32::from(drag.current.y)) - HEADER_H;

        if self.range_shape == RangeShape::Circle {
            // 円: 中心（開始点）のページのみに適用する（ページまたぎは円の分割にならないため）。
            let Some((idx0, x0, y0)) = self.point_to_image(drag.start, window) else {
                return Err("範囲が確定できませんでした（ページ上で指定してください）".to_string());
            };
            let Some(id) = self.page_at(idx0) else {
                return Err("範囲が確定できませんでした（ページ上で指定してください）".to_string());
            };
            let (w, h) = self.page_render_dims(id);
            if w == 0 || h == 0 {
                return Err("範囲が確定できませんでした（ページ上で指定してください）".to_string());
            }
            // 描画中の円と同じくウィンドウ座標で半径を取り、表示スケールで画像 px に直して正規化する
            let r_window = ((f32::from(drag.current.x) - f32::from(drag.start.x)).powi(2)
                + (f32::from(drag.current.y) - f32::from(drag.start.y)).powi(2))
            .sqrt();
            let r_img = r_window / self.display_scale(window).max(0.01);
            if r_img < PULL_MIN_DRAG {
                return Err("円が小さすぎます。中心から外へドラッグしてください".to_string());
            }
            let cx = x0 as f32;
            let cy = y0 as f32;
            let poly: Vec<(f32, f32)> = (0..CIRCLE_SEGMENTS)
                .map(|i| {
                    let a = std::f32::consts::TAU * i as f32 / CIRCLE_SEGMENTS as f32;
                    ((cx + r_img * a.cos()) / w as f32, (cy + r_img * a.sin()) / h as f32)
                })
                .collect();
            return Ok(vec![(idx0, poly)]);
        }

        // 矩形: 各ページのタイルと交差させる（交差が一定サイズ以上のページへ分割）
        let tiles = self.canvas_tiles(window);
        let mut polys: Vec<(usize, Vec<(f32, f32)>)> = Vec::new();
        for (index, rect) in tiles {
            let (rx0, ry0) = (
                f32::from(rect.origin.x),
                f32::from(rect.origin.y),
            );
            let (rx1, ry1) = (
                rx0 + f32::from(rect.size.width),
                ry0 + f32::from(rect.size.height),
            );
            let ix0 = dx0.max(rx0);
            let iy0 = dy0.max(ry0);
            let ix1 = dx1.min(rx1);
            let iy1 = dy1.min(ry1);
            let (iw, ih) = (ix1 - ix0, iy1 - iy0);
            if iw < PULL_MIN_DRAG || ih < PULL_MIN_DRAG {
                continue;
            }
            let fx0 = ((ix0 - rx0) / (rx1 - rx0)).clamp(0.0, 1.0);
            let fy0 = ((iy0 - ry0) / (ry1 - ry0)).clamp(0.0, 1.0);
            let fx1 = ((ix1 - rx0) / (rx1 - rx0)).clamp(0.0, 1.0);
            let fy1 = ((iy1 - ry0) / (ry1 - ry0)).clamp(0.0, 1.0);
            polys.push((
                index,
                vec![
                    (fx0, fy0),
                    (fx1, fy0),
                    (fx1, fy1),
                    (fx0, fy1),
                ],
            ));
        }
        if polys.is_empty() {
            return Err("矩形が小さすぎるかページの外で、囲いとして無効です。もう一度ドラッグしてください".to_string());
        }
        Ok(polys)
    }

    /// 矩形 / 円のドラッグを地色統一の範囲として確定する。
    /// 有効なページが 1 つも無ければ範囲を通知し、無効だったことをステータスで知らせる。
    fn finalize_box_shape(&mut self, drag: DragState, window: &mut Window) {
        let is_circle = self.range_shape == RangeShape::Circle;
        match self.box_shape_polys(&drag, window) {
            Ok(polys) => {
                let pages = polys.len();
                let label = if is_circle {
                    "円".to_string()
                } else if pages >= 2 {
                    format!("{} ページにまたがる矩形", pages)
                } else {
                    "矩形".to_string()
                };
                self.add_color_poly(polys, &label);
            }
            Err(message) => self.invalid_color_poly(message),
        }
    }

    /// 陰影除去: 確定した囲い（ページ分割済み）を陰影範囲リストへ追加して選択する。
    fn add_shadow_poly(&mut self, polys: Vec<(usize, Vec<(f32, f32)>)>, done_label: &str) {
        // 見開きをまたぐ範囲は両ページへ配る前提なので適用範囲を表示中にする
        if polys.len() >= 2 {
            self.scope = ApplyScope::Visible;
        }
        let regions = self.shadow_polys.len() + 1;
        self.shadow_polys.push(ColorPoly { polys });
        self.region_sel.clear();
        self.region_sel.push(self.shadow_polys.len() - 1);
        self.status = Some(format!(
            "陰影範囲 {regions} エリア目を追加（{done_label}）。「適用」で補正します"
        ));
    }

    /// 陰影除去: 範囲指定が無効だったことを知らせる（確認済みの範囲は保持する）。
    fn invalid_shadow_poly(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
    }

    /// 陰影除去: フリーハンド描画の確定（陰影範囲リストへ追加する）。
    fn finalize_shadow_poly(&mut self, fh: &FreehandState, window: &mut Window) {
        let polys = self.split_freehand_by_page(fh, window);
        if polys.is_empty() {
            self.invalid_shadow_poly(
                "範囲が小さすぎるかページの外で、囲いとして無効です。もう一度ドラッグしてください",
            );
            return;
        }
        let total: usize = polys.iter().map(|(_, pts)| pts.len()).sum();
        let pages = polys.len();
        let label = if pages >= 2 {
            format!("{} ページにまたがる範囲（合計 {} 頂点）", pages, total)
        } else {
            format!("{} 頂点", total)
        };
        self.add_shadow_poly(polys, &label);
    }

    /// 陰影除去: 矩形 / 円ドラッグの確定（陰影範囲リストへ追加する）。
    fn finalize_shadow_box(&mut self, drag: DragState, window: &mut Window) {
        let is_circle = self.range_shape == RangeShape::Circle;
        match self.box_shape_polys(&drag, window) {
            Ok(polys) => {
                let pages = polys.len();
                let label = if is_circle {
                    "円".to_string()
                } else if pages >= 2 {
                    format!("{} ページにまたがる矩形", pages)
                } else {
                    "矩形".to_string()
                };
                self.add_shadow_poly(polys, &label);
            }
            Err(message) => self.invalid_shadow_poly(message),
        }
    }

    /// 多点指定: クリックで頂点を追加する。最初の点の近くをクリックすると確定する。
    /// 見開きの別ページをクリックした場合は同じ多角形へ頂点を追加し続ける
    /// （確定後に finalize_color_poly がページごとに分割する）。
    fn polygon_click(&mut self, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        // ページ外のクリックは作図中のページへ寄せて続行できる（確定時にページ端へクランプされる）
        let index = match self.point_to_image(pos, window) {
            Some((i, _, _)) => i,
            None => match &self.freehand {
                Some(fh) => fh.page_index,
                None => return,
            },
        };
        let continuing = matches!(&self.freehand, Some(fh) if {
            fh.page_index == index
                || (self.current_slot().contains(&fh.page_index) && self.current_slot().contains(&index))
        });
        if !continuing {
            // 範囲を描き始めたページを適用範囲の既定値にする
            self.scope_follow_page(index);
            // 新しい多角形を始める（表示外のページをクリックした場合など。確認済みの範囲は保持する）
            self.freehand = Some(FreehandState {
                page_index: index,
                points: vec![pos],
                current: pos,
            });
            self.drag = None;
            self.status = Some(format!(
                "多角形の始点（p.{}）。クリックで頂点を追加し、最初の点の近くをクリック（または「確定」）で閉じる",
                index + 1
            ));
            cx.notify();
            return;
        }
        // 最初の点に近ければ確定、そうでなければ頂点を追加
        let closes = self.freehand.as_ref().is_some_and(|fh| {
            fh.points.first().is_some_and(|&first| {
                let dx = f32::from(pos.x) - f32::from(first.x);
                let dy = f32::from(pos.y) - f32::from(first.y);
                (dx * dx + dy * dy).sqrt() <= PULL_CLOSE_DIST
            })
        });
        if closes {
            if let Some(fh) = self.freehand.take() {
                self.finalize_color_poly(&fh, window);
            }
        } else if let Some(fh) = &mut self.freehand {
            fh.points.push(pos);
            fh.current = pos;
            cx.notify();
        }
    }

    /// 陰影除去: 多点指定のクリック処理。最初の点の近くをクリックすると確定して
    /// 陰影範囲リストへ追加する（polygon_click と同じ操作感）。
    fn shadow_polygon_click(
        &mut self,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // ページ外のクリックは作図中のページへ寄せて続行できる（確定時にページ端へクランプされる）
        let index = match self.point_to_image(pos, window) {
            Some((i, _, _)) => i,
            None => match &self.freehand {
                Some(fh) => fh.page_index,
                None => return,
            },
        };
        let continuing = matches!(&self.freehand, Some(fh) if {
            fh.page_index == index
                || (self.current_slot().contains(&fh.page_index) && self.current_slot().contains(&index))
        });
        if !continuing {
            // 範囲を描き始めたページを適用範囲の既定値にする
            self.scope_follow_page(index);
            // 新しい多角形を始める（確認済みの陰影範囲は保持する）
            self.freehand = Some(FreehandState {
                page_index: index,
                points: vec![pos],
                current: pos,
            });
            self.drag = None;
            self.status = Some(format!(
                "多角形の始点（p.{}）。クリックで頂点を追加し、最初の点の近くをクリック（または「確定」）で閉じて陰影範囲へ追加",
                index + 1
            ));
            cx.notify();
            return;
        }
        // 最初の点に近ければ確定、そうでなければ頂点を追加
        let closes = self.freehand.as_ref().is_some_and(|fh| {
            fh.points.first().is_some_and(|&first| {
                let dx = f32::from(pos.x) - f32::from(first.x);
                let dy = f32::from(pos.y) - f32::from(first.y);
                (dx * dx + dy * dy).sqrt() <= PULL_CLOSE_DIST
            })
        });
        if closes {
            if let Some(fh) = self.freehand.take() {
                self.finalize_shadow_poly(&fh, window);
            }
        } else if let Some(fh) = &mut self.freehand {
            fh.points.push(pos);
            fh.current = pos;
            cx.notify();
        }
    }

    /// 地色統一: 事前設定した適用率（pull_strength_pct）で 1 回適用し、履歴へ 1 件追加する。
    /// 押すたびに同じ適用率で収束する（設定率を変えずに複数回押すと累積で近づく）。
    /// 確定済みの複数範囲（各ページのポリゴンへ分割済み）を、ページごとに 1 操作として適用する。
    /// 除外色は適用時点の一覧を op へスナップショットする（後から変えても適用済み履歴は変わらない）。
    fn apply_color_match(&mut self, cx: &mut Context<Self>) {
        let Some(base) = self.base_color else {
            self.status = Some("「基点色を設定」で基点色を選択してください".to_string());
            cx.notify();
            return;
        };
        if self.color_polys.is_empty() {
            self.status = Some("「範囲を指定」で適用範囲を指定してください".to_string());
            cx.notify();
            return;
        };
        if self.pull_strength_pct <= 0 {
            self.status = Some("適用率が 0% です。「適用率」の + で上げてください".to_string());
            cx.notify();
            return;
        }
        let strength = self.pull_strength_pct as f32 / 100.0;
        // 適用範囲（表示中/左/右）の各ページへ範囲を配る。範囲を描いていないページにも配り、
        // 反対側のページでは mirror_ranges に従って左右反転する
        // TEMP DIAGNOSTIC: 適用時の適用範囲・範囲リスト・deskew 直線を実測する
        println!(
            "[TEMP DIAG] apply_color_match scope={} targets={:?} mirror={} deskew_line={:?}",
            self.scope_label(),
            self.scope_indices(),
            self.mirror_ranges,
            self.deskew_line.as_ref().map(|l| (l.page, l.x0, l.y0, l.x1, l.y1, l.angle))
        );
        for (i, region) in self.color_polys.iter().enumerate() {
            for (page, pts) in &region.polys {
                println!(
                    "[TEMP DIAG] apply region={} page={} bbox={}",
                    i + 1,
                    page,
                    diag_bbox(pts)
                );
            }
        }
        let mut applied = 0;
        let mut applied_pages = Vec::new();
        let mut any_mirrored = false;
        let slot = self.current_slot();
        for page_index in self.scope_indices() {
            let Some(id) = self.page_at(page_index) else { continue };
            let mut page_ops = 0;
            let mut page_mirrored = false;
            for region in &self.color_polys {
                let (polys, mirrored) =
                    self.region_polys_for_page(&slot, &region.polys, page_index);
                page_mirrored |= mirrored;
                for pts in polys {
                    // TEMP DIAGNOSTIC: 実際に適用するポリゴン（mirror 後）を実測する
                    println!(
                        "[TEMP DIAG] apply page={} mirrored={} bbox={}",
                        page_index,
                        mirrored,
                        diag_bbox(&pts)
                    );
                    if self.book.apply_op(
                        id,
                        EditOp::PullToBase {
                            base,
                            poly: pts,
                            strength,
                            exclude: self.exclude_colors.clone(),
                        },
                    ) {
                        page_ops += 1;
                    }
                }
            }
            if page_ops > 0 {
                applied += page_ops;
                applied_pages.push(page_index);
                any_mirrored |= page_mirrored;
            }
        }
        if applied > 0 {
            let pages_label = if applied_pages.len() >= 2 {
                format!(
                    "p.{}",
                    applied_pages
                        .iter()
                        .map(|i| (i + 1).to_string())
                        .collect::<Vec<_>>()
                        .join(", p.")
                )
            } else {
                format!("p.{}", applied_pages[0] + 1)
            };
            let mirror_note = if any_mirrored { "・反対側は左右反転" } else { "" };
            self.status = Some(format!(
                "{pages_label}・地色統一を適用（適用率 {}%）{mirror_note}",
                self.pull_strength_pct
            ));
        } else {
            self.status = Some("地色統一を適用できるページがありません".to_string());
        }
        self.render_dims.clear();
        cx.notify();
    }

    /// 一括適用: 地色統一の現在の基点色+全範囲を、チェック ON ページの各ページへ適用する。
    /// 範囲は正規化多角形なので、寸法の異なるチェックページにもそのまま効く。
    fn apply_color_checked(&mut self, cx: &mut Context<Self>) {
        let indices = self.checked_indices();
        if indices.is_empty() {
            self.status = Some("チェックしたページがありません（右のページ一覧でチェックしてください）".to_string());
            cx.notify();
            return;
        }
        let Some(base) = self.base_color else {
            self.status = Some("「基点色を設定」で基点色を選択してください".to_string());
            cx.notify();
            return;
        };
        if self.color_polys.is_empty() {
            self.status = Some("「範囲を指定」で適用範囲を指定してください".to_string());
            cx.notify();
            return;
        };
        if self.pull_strength_pct <= 0 {
            self.status = Some("適用率が 0% です。「適用率」の + で上げてください".to_string());
            cx.notify();
            return;
        }
        let strength = self.pull_strength_pct as f32 / 100.0;
        // 確定済みの全範囲を各チェックページへ適用する（反対側のページは左右反転して配る）
        let mut ops = Vec::new();
        let mut any_mirrored = false;
        let slot = self.current_slot();
        for &pageno in &indices {
            let Some(id) = self.page_at(pageno) else { continue };
            for region in &self.color_polys {
                let (polys, mirrored) =
                    self.region_polys_for_page(&slot, &region.polys, pageno);
                any_mirrored |= mirrored;
                for pts in polys {
                    ops.push((
                        id,
                        EditOp::PullToBase {
                            base,
                            poly: pts,
                            strength,
                            exclude: self.exclude_colors.clone(),
                        },
                    ));
                }
            }
        }
        if ops.is_empty() {
            self.status = Some("地色統一を適用できませんでした".to_string());
            cx.notify();
            return;
        }
        let mirror_note = if any_mirrored { "・反対側は左右反転" } else { "" };
        let done_message = format!(
            "チェック {} ページ・地色統一を適用（適用率 {}%）{mirror_note}",
            indices.len(),
            self.pull_strength_pct
        );
        self.start_batch(cx, "地色統一", ops, done_message);
    }

    /// 陰影除去: 確定済みの全範囲（複数エリア × ページ分割、正規化座標）を、
    /// 表示中/左/右の各ページへ 1 操作として適用する（各ページの全エリアをまとめて 1 回の undo）。
    /// 押すたびに同じ補正率で復元が進む。
    fn apply_shadow_match(&mut self, cx: &mut Context<Self>) {
        let Some(base) = self.shadow_base else {
            self.status = Some("「基準色を設定」で基準色を選択してください".to_string());
            cx.notify();
            return;
        };
        if self.shadow_polys.is_empty() {
            self.status = Some("「陰影範囲を指定」で陰影の範囲を指定してください".to_string());
            cx.notify();
            return;
        }
        if self.shadow_strength_pct <= 0 {
            self.status = Some("補正率が 0% です。「補正率」の + で上げてください".to_string());
            cx.notify();
            return;
        }
        let strength = self.shadow_strength_pct as f32 / 100.0;
        // 適用範囲（表示中/左/右）の各ページへ範囲を配る。範囲を描いていないページにも配り、
        // 反対側のページでは mirror_ranges に従って左右反転する
        let mut applied = 0;
        let mut applied_pages = Vec::new();
        let mut any_mirrored = false;
        let slot = self.current_slot();
        for page_index in self.scope_indices() {
            let Some(id) = self.page_at(page_index) else { continue };
            let mut list: Vec<Vec<(f32, f32)>> = Vec::new();
            let mut page_mirrored = false;
            for region in &self.shadow_polys {
                let (polys, mirrored) =
                    self.region_polys_for_page(&slot, &region.polys, page_index);
                page_mirrored |= mirrored;
                list.extend(polys);
            }
            if list.is_empty() {
                continue;
            }
            if self.book.apply_op(
                id,
                EditOp::ShadowRemove {
                    base,
                    polys: list,
                    strength,
                },
            ) {
                applied += 1;
                applied_pages.push(page_index);
                any_mirrored |= page_mirrored;
            }
        }
        if applied > 0 {
            let pages_label = if applied_pages.len() >= 2 {
                format!(
                    "p.{}",
                    applied_pages
                        .iter()
                        .map(|i| (i + 1).to_string())
                        .collect::<Vec<_>>()
                        .join(", p.")
                )
            } else {
                format!("p.{}", applied_pages[0] + 1)
            };
            let mirror_note = if any_mirrored { "・反対側は左右反転" } else { "" };
            self.status = Some(format!(
                "{pages_label}・陰影除去を適用（補正率 {}%）{mirror_note}",
                self.shadow_strength_pct
            ));
        } else {
            self.status = Some("陰影除去を適用できるページがありません".to_string());
        }
        self.render_dims.clear();
        cx.notify();
    }

    /// 一括適用: 陰影除去の現在の基準色 + 全範囲を、チェック ON ページの各ページへ適用する。
    /// 範囲は正規化多角形なので、寸法の異なるチェックページにもそのまま効く。
    fn apply_shadow_checked(&mut self, cx: &mut Context<Self>) {
        let indices = self.checked_indices();
        if indices.is_empty() {
            self.status = Some("チェックしたページがありません（右のページ一覧でチェックしてください）".to_string());
            cx.notify();
            return;
        }
        let Some(base) = self.shadow_base else {
            self.status = Some("「基準色を設定」で基準色を選択してください".to_string());
            cx.notify();
            return;
        };
        if self.shadow_polys.is_empty() {
            self.status = Some("「陰影範囲を指定」で陰影の範囲を指定してください".to_string());
            cx.notify();
            return;
        }
        if self.shadow_strength_pct <= 0 {
            self.status = Some("補正率が 0% です。「補正率」の + で上げてください".to_string());
            cx.notify();
            return;
        }
        // 全エリアのポリゴンを各チェックページへ配る（1 ページ 1 操作。反対側は左右反転）
        let strength = self.shadow_strength_pct as f32 / 100.0;
        let mut ops = Vec::new();
        let mut any_mirrored = false;
        let slot = self.current_slot();
        for &pageno in &indices {
            let Some(id) = self.page_at(pageno) else { continue };
            let mut list: Vec<Vec<(f32, f32)>> = Vec::new();
            for region in &self.shadow_polys {
                let (polys, mirrored) =
                    self.region_polys_for_page(&slot, &region.polys, pageno);
                any_mirrored |= mirrored;
                list.extend(polys);
            }
            if list.is_empty() {
                continue;
            }
            ops.push((
                id,
                EditOp::ShadowRemove {
                    base,
                    polys: list,
                    strength,
                },
            ));
        }
        if ops.is_empty() {
            self.status = Some("陰影除去を適用できませんでした".to_string());
            cx.notify();
            return;
        }
        let mirror_note = if any_mirrored { "・反対側は左右反転" } else { "" };
        let done_message = format!(
            "チェック {} ページ・陰影除去を適用（補正率 {}%）{mirror_note}",
            indices.len(),
            self.shadow_strength_pct
        );
        self.start_batch(cx, "陰影除去", ops, done_message);
    }

    // ---- 透かし除去 ----

    /// 現在の透かし矩形（正規化座標）でページ index の画像を切り出す。
    /// 切り出しは表示中のレンダリング結果から取る（WYSIWYG）。
    fn watermark_crop_from(&mut self, index: usize) -> Option<image::DynamicImage> {
        let Some((rx, ry, rw, rh)) = self.watermark_rect else {
            return None;
        };
        let Some(id) = self.page_at(index) else {
            return None;
        };
        let (w, h) = self.page_render_dims(id);
        if w == 0 || h == 0 {
            return None;
        }
        let x0 = (rx * w as f32).round() as u32;
        let y0 = (ry * h as f32).round() as u32;
        let cw = ((rw * w as f32).round() as u32).min(w.saturating_sub(x0));
        let ch = ((rh * h as f32).round() as u32).min(h.saturating_sub(y0));
        if cw < 2 || ch < 2 {
            return None;
        }
        let rendered = self.book.render_page(id)?;
        Some(image::DynamicImage::ImageRgba8(
            image::imageops::crop_imm(rendered, x0, y0, cw, ch).to_image(),
        ))
    }

    /// 現在のサンプル列からマスクを推定し、テンプレートとプレビューを更新する。
    fn estimate_watermark(&mut self) {
        self.watermark_template = None;
        self.watermark_preview = None;
        let Some(rect) = self.watermark_rect else {
            return;
        };
        if self.watermark_crops.is_empty() {
            return;
        }
        let crops: Vec<image::DynamicImage> = self
            .watermark_crops
            .iter()
            .map(|(_, c)| c.clone())
            .collect();
        if let Some(t) = estimate_template(&crops, rect.0, rect.1, rect.2, rect.3) {
            let preview = image::DynamicImage::ImageRgb8(mask_preview(&t));
            self.watermark_preview = Some(Arc::new(to_render_image(&preview)));
            self.watermark_template = Some(t);
        }
    }

    /// 「切り出し」のドラッグ確定: 正規化矩形をセットし、アンカーページを最初のサンプルにする。
    fn finalize_watermark_cutout(&mut self, drag: DragState, window: &mut Window) {
        let (Some((_, x0, y0)), Some((_, x1, y1))) = (
            self.point_to_image(drag.start, window),
            self.point_to_image(drag.current, window),
        ) else {
            self.status = Some("透かしの範囲はページ上で指定してください".to_string());
            return;
        };
        if x0.abs_diff(x1) < 8 || y0.abs_diff(y1) < 8 {
            self.status = Some("矩形が小さすぎます。もう一度ドラッグしてください".to_string());
            return;
        }
        let Some(aid) = self.page_at(drag.page_index) else {
            return;
        };
        let (aw, ah) = self.page_render_dims(aid);
        let (fx0, fy0) = (
            x0.min(x1) as f32 / aw.max(1) as f32,
            y0.min(y1) as f32 / ah.max(1) as f32,
        );
        let (fx1, fy1) = (
            x0.max(x1) as f32 / aw.max(1) as f32,
            y0.max(y1) as f32 / ah.max(1) as f32,
        );
        self.watermark_rect = Some((fx0, fy0, fx1 - fx0, fy1 - fy0));
        // アンカーページを最初のサンプルにする
        self.watermark_crops.clear();
        if let Some(crop) = self.watermark_crop_from(drag.page_index) {
            self.watermark_crops.push((drag.page_index, crop));
        }
        self.estimate_watermark();
        let n = self.watermark_crops.len();
        let masks = self.watermark_template.as_ref().map(|t| t.masked).unwrap_or(0);
        let hint = if self.watermark_template.is_some() {
            "「除去を適用」で全ページに適用。別ページで「サンプル追加」すると精度が上がります"
        } else {
            "透かしらしい暗い領域がありません。範囲を変えるか、別ページでサンプル追加してください"
        };
        self.status = Some(format!(
            "透かしを切り出し（{n} ページ・マスク {masks} セル）。{hint}"
        ));
    }

    /// 「サンプル追加」のクリック: 既存矩形のまま別ページを同じ位置で切り出して再推定する。
    fn sample_watermark_page(&mut self, index: usize) {
        if self.watermark_rect.is_none() {
            self.status = Some("先に「切り出し」で透かしの範囲を指定してください".to_string());
            return;
        }
        let Some(crop) = self.watermark_crop_from(index) else {
            self.status = Some(format!("p.{} からの切り出しに失敗しました", index + 1));
            return;
        };
        // 同じページをクリックしたら置き換え、それ以外は追加
        self.watermark_crops.retain(|(i, _)| *i != index);
        self.watermark_crops.push((index, crop));
        self.estimate_watermark();
        let n = self.watermark_crops.len();
        let hint = if self.watermark_template.is_some() {
            format!("現在 {n} ページのサンプル（マスク {} セル）で再推定しました", self.watermark_template.as_ref().map(|t| t.masked).unwrap_or(0))
        } else {
            "透かしらしい暗い領域がありません。別ページのサンプルを追加してください".to_string()
        };
        self.status = Some(format!("p.{} をサンプル追加: {}", index + 1, hint));
    }

    /// 「除去を適用」: 全ページへ透かし除去 op を push する（適用は render 時遅延なので軽い）。
    /// 透かしが写っていないページは適用時に自動で no-op になる。
    fn apply_watermark(&mut self, cx: &mut Context<Self>) {
        let Some(t) = &self.watermark_template else {
            self.status = Some(
                "先に「切り出し」で透かしの矩形を指定してください（マスクが推定できませんでした）"
                    .to_string(),
            );
            cx.notify();
            return;
        };
        if self.page_count() == 0 {
            return;
        }
        // チェック ON ページだけに適用する（透かしが写っていないページを外せてスキップ扱いになる）
        let indices = self.checked_indices();
        if indices.is_empty() {
            self.status = Some("チェックしたページがありません（右のページ一覧でチェックしてください）".to_string());
            cx.notify();
            return;
        }
        let ids: Vec<PageId> = indices.iter().filter_map(|&i| self.page_at(i)).collect();
        let op = EditOp::WatermarkRemove {
            x: t.x,
            y: t.y,
            w: t.w,
            h: t.h,
            grid_w: t.grid_w,
            grid_h: t.grid_h,
            alpha: t.alpha.clone(),
            strength: self.watermark_strength,
        };
        let ops: Vec<(PageId, EditOp)> = ids.into_iter().map(|id| (id, op.clone())).collect();
        let n = ops.len();
        let done_message = format!(
            "チェック {n} ページに透かし除去を適用（強度 {:.0}%。透かしの無いページは自動でスキップ）",
            self.watermark_strength * 100.0
        );
        self.start_batch(cx, "透かし除去", ops, done_message);
    }

    /// 選択中ページの単独表示/見開きを切り替える。
    /// スロット分割が変わるため、表示中のページを維持するよう現在位置を再正規化する。
    fn toggle_single_selected(&mut self) {
        let Some(index) = self.selected else {
            self.status = Some("ページをクリックして選択してください".to_string());
            return;
        };
        let Some(id) = self.page_at(index) else { return };
        let Some(page) = self.book.page_mut(id) else { return };
        let single = !page.is_single_display();
        page.set_single_display(single);
        self.status = Some(format!(
            "p.{} を{}",
            index + 1,
            if single { "単独表示に変更" } else { "見開きに戻す" }
        ));
        let target = index;
        self.offset = self.slot_index_of(target);
    }

    /// パネルのサムネイルクリックで該当ページへ移動する（スロット単位の位置に正規化）
    fn jump_to(&mut self, page: usize, cx: &mut Context<Self>) {
        if page >= self.page_count() {
            return;
        }
        self.selected = Some(page);
        self.offset = self.slot_index_of(page);
        self.status = Some(format!("p.{} に移動", page + 1));
        cx.notify();
    }

    // ---- キャンバス（マウス）操作 ----

    /// ツールバー領域の合計高さ（パラメータ行 / 開くダイアログの有無には影響されない）
    fn toolbar_height(&self) -> f32 {
        TOOLBAR_R1_H
            + TOOLBAR_EDIT_H
            // 地色統一・陰影除去と透かし除去とページ挿入は 2 行構成（モード行 + 状態行）、他は 1 行
            + if matches!(
                self.tool,
                Tool::ColorMatch | Tool::ShadowRemove | Tool::Watermark | Tool::Insert
            ) {
                TOOLBAR_PARAM_H * 2.0
            } else if self.tool.has_params() {
                TOOLBAR_PARAM_H
            } else {
                0.0
            }
    }

    /// キャンバス領域（ウィンドウ座標）。描画とマウス座標変換で共用。
    /// 右サイドパネル分の幅を差し引く。
    fn canvas_bounds(&self, window: &mut Window) -> Bounds<Pixels> {
        let bounds_size = window.bounds().size;
        let h = (f32::from(bounds_size.height) - HEADER_H - self.toolbar_height() - FOOTER_H).max(0.0);
        let w = (f32::from(bounds_size.width) - PANEL_W).max(0.0);
        Bounds {
            origin: Point::new(px(0.0), px(HEADER_H)),
            size: size(px(w), px(h)),
        }
    }

    /// 表示中ページのタイル矩形（キャンバス相対座標）。
    /// 各タイルは画像の表示サイズ（共通スケール × ピクセル寸法）そのものとし、
    /// グループ（タイル列）をキャンバス内で横・縦とも中央に配置する。
    /// 描画（canvas）とマウス座標変換（point_to_image）で同じ関数を使う。
    fn canvas_tiles(&mut self, window: &mut Window) -> Vec<(usize, Bounds<Pixels>)> {
        let count = self.page_count();
        if count == 0 {
            return Vec::new();
        }
        let cb = self.canvas_bounds(window);
        let slot = self.current_slot();
        let scale = self.display_scale(window);

        // (ページ index, タイル幅, タイル高さ)
        let mut items: Vec<(usize, f32, f32)> = Vec::with_capacity(slot.len());
        for &i in &slot {
            let Some(id) = self.page_at(i) else { continue };
            let (iw, ih) = self.page_render_dims(id);
            items.push((i, iw as f32 * scale, ih as f32 * scale));
        }
        let group_w: f32 = items
            .iter()
            .enumerate()
            .map(|(k, (_, w, _))| if k == 0 { *w } else { *w + TILE_GAP })
            .sum();
        let group_h = items.iter().map(|(_, _, h)| *h).fold(0.0f32, f32::max);

        let x0 = ((f32::from(cb.size.width) - group_w) / 2.0).max(0.0);
        let y0 = ((f32::from(cb.size.height) - group_h) / 2.0).max(0.0);
        // スクロール範囲 = コンテンツがキャンバスより大きい分（収まっているときは 0 にクランプ）
        let scroll_max_x = (group_w - f32::from(cb.size.width)).max(0.0);
        let scroll_max_y = (group_h - f32::from(cb.size.height)).max(0.0);
        self.scroll_x = self.scroll_x.clamp(0.0, scroll_max_x);
        self.scroll_y = self.scroll_y.clamp(0.0, scroll_max_y);
        // タイルは中央配置 x0/y0 からスクロール分だけずらして描く。
        // 収まっているときは x0/y0 > 0（中央）かつ scroll = 0 なので従来どおり中央表示。
        let mut x = x0 - self.scroll_x;
        let mut out = Vec::with_capacity(items.len());
        for (index, w, h) in items {
            out.push((
                index,
                Bounds {
                    origin: Point::new(px(x), px(y0 - self.scroll_y + (group_h - h) / 2.0)),
                    size: size(px(w.max(1.0)), px(h.max(1.0))),
                },
            ));
            x += w + TILE_GAP;
        }
        out
    }

    /// ウィンドウ座標 → 指定ページの画像ピクセル座標（f32）。画像外なら端にクランプ。
    /// トリミングの枠調整で、ポインタが枠の画像から外れても追従できるようにする。
    fn point_to_page_image(
        &mut self,
        p: Point<Pixels>,
        page_index: usize,
        window: &mut Window,
    ) -> Option<(f32, f32)> {
        let Some(id) = self.page_at(page_index) else { return None };
        let (iw, ih) = self.page_render_dims(id);
        let (px, py) = (f32::from(p.x), f32::from(p.y) - HEADER_H);
        for (index, rect) in self.canvas_tiles(window) {
            if index != page_index {
                continue;
            }
            let fit = self.image_display_rect(rect, iw, ih, window);
            let (fx0, fy0, fw, fh) = (
                f32::from(fit.origin.x),
                f32::from(fit.origin.y),
                f32::from(fit.size.width),
                f32::from(fit.size.height),
            );
            if fw <= 0.0 || fh <= 0.0 {
                return None;
            }
            let fx = ((px - fx0) / fw).clamp(0.0, 1.0);
            let fy = ((py - fy0) / fh).clamp(0.0, 1.0);
            return Some((fx * iw as f32, fy * ih as f32));
        }
        None
    }

    /// トリミング: ウィンドウ座標のクリック位置が青枠のどのハンドル（四隅/四辺/内側）に
    /// 当たるかを判定する。枠の外なら None。
    fn crop_handle_at(&mut self, p: Point<Pixels>, window: &mut Window) -> Option<CropHandle> {
        let crop = self.crop?;
        let Some(id) = self.page_at(crop.page_index) else { return None };
        let (iw, ih) = self.page_render_dims(id);
        let (px, py) = (f32::from(p.x), f32::from(p.y) - HEADER_H);
        for (index, rect) in self.canvas_tiles(window) {
            if index != crop.page_index {
                continue;
            }
            let fit = self.image_display_rect(rect, iw, ih, window);
            let (fx0, fy0, fw, fh) = (
                f32::from(fit.origin.x),
                f32::from(fit.origin.y),
                f32::from(fit.size.width),
                f32::from(fit.size.height),
            );
            let to_x = |ix: u32| fx0 + (ix as f32 / iw.max(1) as f32) * fw;
            let to_y = |iy: u32| fy0 + (iy as f32 / ih.max(1) as f32) * fh;
            let (qx0, qy0, qx1, qy1) = (
                to_x(crop.x0),
                to_y(crop.y0),
                to_x(crop.x1),
                to_y(crop.y1),
            );
            const CORNER_R: f32 = 13.0;
            const EDGE_R: f32 = 10.0;
            let corners = [
                (0usize, (qx0, qy0)),
                (1usize, (qx1, qy0)),
                (2usize, (qx1, qy1)),
                (3usize, (qx0, qy1)),
            ];
            for (k, (cx, cy)) in corners {
                if (px - cx).abs() <= CORNER_R && (py - cy).abs() <= CORNER_R {
                    return Some(CropHandle::Corner(k));
                }
            }
            if (py - qy0).abs() <= EDGE_R && px >= qx0 - EDGE_R && px <= qx1 + EDGE_R {
                return Some(CropHandle::Edge(0));
            }
            if (px - qx1).abs() <= EDGE_R && py >= qy0 - EDGE_R && py <= qy1 + EDGE_R {
                return Some(CropHandle::Edge(1));
            }
            if (py - qy1).abs() <= EDGE_R && px >= qx0 - EDGE_R && px <= qx1 + EDGE_R {
                return Some(CropHandle::Edge(2));
            }
            if (px - qx0).abs() <= EDGE_R && py >= qy0 - EDGE_R && py <= qy1 + EDGE_R {
                return Some(CropHandle::Edge(3));
            }
            if px > qx0 && px < qx1 && py > qy0 && py < qy1 {
                return Some(CropHandle::Move);
            }
            return None;
        }
        None
    }

    /// キャンバス上のマウスカーソル。処理中は待機（砂時計）、トリミング枠は辺・角でリサイズ／
    /// 内側で移動、範囲指定系ツール（地色統一・デスキュー・透かし・隙間・スポット）は十字。
    fn canvas_cursor(&mut self, window: &mut Window) -> CursorStyle {
        if self.is_processing() {
            return CursorStyle::Wait;
        }
        if self.tool == Tool::Crop {
            if let Some(adj) = self.crop_adjust {
                return crop_handle_cursor(adj.handle);
            }
            if self.crop.is_some()
                && let Some(h) = self.crop_handle_at(window.mouse_position(), window)
            {
                return crop_handle_cursor(h);
            }
            return CursorStyle::Arrow;
        }
        if matches!(
            self.tool,
            Tool::ColorMatch | Tool::Deskew | Tool::Watermark | Tool::GapFill | Tool::SpotRemove
        ) {
            return CursorStyle::Crosshair;
        }
        CursorStyle::Arrow
    }

    /// ウィンドウ座標 → (ページ index, 画像ピクセル x, y)。ページ外なら None。
    fn point_to_image(&mut self, p: Point<Pixels>, window: &mut Window) -> Option<(usize, u32, u32)> {
        // canvas_tiles はキャンバス相対座標（ヘッダー分を除く）
        let (px, py) = (f32::from(p.x), f32::from(p.y) - HEADER_H);
        for (index, rect) in self.canvas_tiles(window) {
            let (rx, ry, rw, rh) = (
                f32::from(rect.origin.x),
                f32::from(rect.origin.y),
                f32::from(rect.size.width),
                f32::from(rect.size.height),
            );
            if px < rx || px > rx + rw || py < ry || py > ry + rh {
                continue;
            }
            let Some(id) = self.page_at(index) else { continue };
            let (img_w, img_h) = self.page_render_dims(id);
            let fit = self.image_display_rect(rect, img_w, img_h, window);
            let (fx0, fy0, fw, fh) = (
                f32::from(fit.origin.x),
                f32::from(fit.origin.y),
                f32::from(fit.size.width),
                f32::from(fit.size.height),
            );
            if px < fx0 || px > fx0 + fw || py < fy0 || py > fy0 + fh {
                continue; // タイル内でも画像外（余白）クリック
            }
            let fx = ((px - fx0) / fw).clamp(0.0, 1.0);
            let fy = ((py - fy0) / fh).clamp(0.0, 1.0);
            return Some((index, (fx * img_w as f32) as u32, (fy * img_h as f32) as u32));
        }
        None
    }

    // ---- 領域（地色統一・陰影除去）の選択・移動・頂点変形・削除 ----

    /// アクティブなツールの領域リスト（地色統一 / 陰影除去）。
    fn region_list(&self) -> Option<&Vec<ColorPoly>> {
        match self.tool {
            Tool::ColorMatch => Some(&self.color_polys),
            Tool::ShadowRemove => Some(&self.shadow_polys),
            _ => None,
        }
    }

    fn region_list_mut(&mut self) -> Option<&mut Vec<ColorPoly>> {
        match self.tool {
            Tool::ColorMatch => Some(&mut self.color_polys),
            Tool::ShadowRemove => Some(&mut self.shadow_polys),
            _ => None,
        }
    }

    /// 領域を選択する。toggle（Ctrl/Shift 押下）なら追加・解除、そうでなければ単一選択へ切替。
    fn select_region(&mut self, r: usize, toggle: bool) {
        if toggle {
            if let Some(i) = self.region_sel.iter().position(|&x| x == r) {
                self.region_sel.remove(i);
            } else {
                self.region_sel.push(r);
            }
        } else {
            self.region_sel.clear();
            self.region_sel.push(r);
        }
    }

    /// キャンバス位置がどの領域の頂点に当たるか:
    /// (領域 index, ページ index, 頂点 index)。10px 以内の頂点を返す（無ければ None）。
    fn vertex_at(&mut self, p: Point<Pixels>, window: &mut Window) -> Option<(usize, usize, usize)> {
        const VERTEX_GRAB_R: f32 = 10.0;
        let px = f32::from(p.x);
        let py = f32::from(p.y) - HEADER_H;
        let tiles = self.canvas_tiles(window);
        let list = self.region_list()?;
        for (r, poly) in list.iter().enumerate() {
            for (page, pts) in &poly.polys {
                let Some((_, rect)) = tiles.iter().find(|(t, _)| t == page) else { continue };
                let canvas_pts = poly_canvas_pts(rect, pts);
                for (v, &(vx, vy)) in canvas_pts.iter().enumerate() {
                    if (vx - px).powi(2) + (vy - py).powi(2) <= VERTEX_GRAB_R * VERTEX_GRAB_R {
                        return Some((r, *page, v));
                    }
                }
            }
        }
        None
    }

    /// キャンバス位置がどの領域に当たるか（内部 or 輪郭の 8px 以内）。無ければ None。
    fn region_at(&mut self, p: Point<Pixels>, window: &mut Window) -> Option<usize> {
        const EDGE_R: f32 = 8.0;
        let px = f32::from(p.x);
        let py = f32::from(p.y) - HEADER_H;
        let tiles = self.canvas_tiles(window);
        let list = self.region_list()?;
        for (r, poly) in list.iter().enumerate() {
            for (page, pts) in &poly.polys {
                let Some((_, rect)) = tiles.iter().find(|(t, _)| t == page) else { continue };
                let canvas_pts = poly_canvas_pts(rect, pts);
                if point_in_poly_canvas(px, py, &canvas_pts) {
                    return Some(r);
                }
                // 細い範囲でも掴めるよう輪郭の近傍も当たりにする
                let n = canvas_pts.len();
                for i in 0..n {
                    if dist_to_segment(px, py, canvas_pts[i], canvas_pts[(i + 1) % n]) <= EDGE_R {
                        return Some(r);
                    }
                }
            }
        }
        None
    }

    /// 選択中の領域をキャンバス座標の移動量で平行移動する。
    /// 各ページのタイル幅で正規化シフトへ変換して適用し、領域全体が 0..1 に収まるようクランプする。
    fn move_selected_regions(&mut self, dx: f32, dy: f32, window: &mut Window) {
        let tiles = self.canvas_tiles(window);
        let sel = self.region_sel.clone();
        let Some(list) = self.region_list_mut() else { return };
        for r in sel {
            let Some(poly) = list.get_mut(r) else { continue };
            for (page, pts) in &mut poly.polys {
                let Some((_, rect)) = tiles.iter().find(|(t, _)| t == page) else { continue };
                let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
                if rw <= 0.0 || rh <= 0.0 {
                    continue;
                }
                let (dnx, dny) = (dx / rw, dy / rh);
                let (mut min_x, mut max_x, mut min_y, mut max_y) =
                    (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
                for &(fx, fy) in pts.iter() {
                    min_x = min_x.min(fx);
                    max_x = max_x.max(fx);
                    min_y = min_y.min(fy);
                    max_y = max_y.max(fy);
                }
                let dcx = dnx.clamp(-min_x, 1.0 - max_x);
                let dcy = dny.clamp(-min_y, 1.0 - max_y);
                for pt in pts.iter_mut() {
                    pt.0 += dcx;
                    pt.1 += dcy;
                }
            }
        }
    }

    /// 領域を削除する（右クリック メニュー）。選択 index も調整する。
    fn delete_region(&mut self, r: usize, cx: &mut Context<Self>) {
        self.region_ctx = None;
        let removed = self
            .region_list_mut()
            .and_then(|list| (r < list.len()).then(|| list.remove(r)));
        if removed.is_some() {
            self.region_sel.retain(|&x| x != r);
            for s in self.region_sel.iter_mut() {
                if *s > r {
                    *s -= 1;
                }
            }
            self.status = Some("領域を削除しました".to_string());
        }
        cx.notify();
    }

    /// 範囲の形「同色領域」: クリック位置と連結した同色領域（色差しきい値以内・8 近傍）を
    /// 検出し、現在のツール（地色統一 / 陰影除去）の範囲リストへ追加する。検出は表示中の
    /// レンダリング結果（履歴適用済み）に対して行う。
    fn pick_same_color(&mut self, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((index, x, y)) = self.point_to_image(pos, window) else {
            self.status = Some("ページ上でクリックしてください".to_string());
            cx.notify();
            return;
        };
        // 領域を指定したページを適用範囲の既定値にする
        self.scope_follow_page(index);
        let Some(id) = self.page_at(index) else { return };
        let Some(img) = self.book.render_page(id) else { return };
        let Some(poly) = model::region::pick_connected_region(&img, x, y, self.pick_tol) else {
            self.status = Some(
                "同色の領域が見つかりません（色差しきい値が小さすぎるか、領域が小さすぎます）"
                    .to_string(),
            );
            cx.notify();
            return;
        };
        // 現在のツールがそのまま追加先になる（同色領域は範囲の形として統合された）
        let target_label = match self.tool {
            Tool::ShadowRemove => "陰影除去",
            _ => "地色統一",
        };
        let verts = poly.len();
        let polys = vec![(index, poly)];
        match self.tool {
            Tool::ShadowRemove => {
                self.add_shadow_poly(polys, &format!("同色領域 {} 頂点", verts))
            }
            _ => self.add_color_poly(polys, &format!("同色領域 {} 頂点", verts)),
        }
        self.status = Some(format!(
            "同色領域（{} 頂点）を「{}」の範囲へ追加しました（色差 {}）",
            verts,
            target_label,
            self.pick_tol
        ));
        cx.notify();
    }

    /// キャンバスでの右クリック。範囲モードの領域に当たれば「この領域を削除」メニューを開く。
    fn canvas_right_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_processing() {
            return;
        }
        self.region_ctx = None;
        if self.page_count() == 0 {
            return;
        }
        let in_range = match self.tool {
            Tool::ColorMatch => self.color_mode == ColorToolMode::Range,
            Tool::ShadowRemove => self.shadow_mode == ShadowToolMode::Range,
            _ => false,
        };
        if in_range
            && let Some(r) = self.region_at(ev.position, window)
        {
            self.region_ctx = Some(RegionCtx {
                region: r,
                pos: ev.position,
            });
        }
        cx.notify();
    }

    fn canvas_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // 処理中は全面スクリムが受け取るが、念のため二重にガードする
        if self.is_processing() {
            return;
        }
        if self.page_count() == 0 {
            return;
        }
        // 領域（地色統一・陰影除去の範囲モード）: クリックが既存領域の頂点/内部に当たれば
        // 頂点変形・選択・移動を開始する（空き領域クリックは従来どおり新規作図へ）
        let in_range = match self.tool {
            Tool::ColorMatch => self.color_mode == ColorToolMode::Range,
            Tool::ShadowRemove => self.shadow_mode == ShadowToolMode::Range,
            _ => false,
        };
        if in_range {
            // 頂点ヒットが最優先（頂点ドラッグで変形）。その領域だけを選択する
            if let Some((r, page, v)) = self.vertex_at(ev.position, window) {
                self.vertex_drag = Some(VertexDrag { region: r, page, vertex: v });
                self.select_region(r, false);
                self.drag = None;
                self.freehand = None;
                cx.notify();
                return;
            }
            // 領域の内部/輪郭ヒット: 選択（Ctrl/Shift で追加・解除）+ まとめて移動
            if let Some(r) = self.region_at(ev.position, window) {
                let toggle = ev.modifiers.control || ev.modifiers.shift;
                self.select_region(r, toggle);
                self.region_drag = Some(RegionDrag { last: ev.position });
                self.drag = None;
                self.freehand = None;
                cx.notify();
                return;
            }
        }
        match self.tool {
            Tool::None => {
                // ツール未選択: クリックはページを選択（単独表示切替の対象）
                if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                    self.selected = Some(index);
                    cx.notify();
                }
            }
            // デスキュー: 直線指定モードのときだけドラッグで範囲を指定する
            Tool::Deskew => {
                if self.deskew_mode == DeskewMode::LineRect {
                    if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                        // 範囲を指定したページを適用範囲の既定値にする
                        self.scope_follow_page(index);
                        // 新しい範囲を描き直すため、検出済みの直線を一旦消す
                        self.deskew_line = None;
                        self.drag = Some(DragState {
                            page_index: index,
                            start: ev.position,
                            current: ev.position,
                        });
                        cx.notify();
                    }
                }
            }
            // 縦位置整列: ドラッグで基準線の範囲を指定する（範囲内の水平線の縦位置を検出）
            Tool::Align => {
                if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                    // 範囲を指定したページを適用範囲の既定値にする
                    self.scope_follow_page(index);
                    // 新しい範囲を描き直すため、検出済みの基準線を一旦消す
                    self.align_ref = None;
                    self.drag = Some(DragState {
                        page_index: index,
                        start: ev.position,
                        current: ev.position,
                    });
                    cx.notify();
                }
            }
            Tool::Warp => {
                if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                    // 範囲を指定したページを適用範囲の既定値にする
                    self.scope_follow_page(index);
                    // 新しい範囲を描き直すため、検出済みの曲線を一旦消す
                    self.warp_ref = None;
                    self.drag = Some(DragState {
                        page_index: index,
                        start: ev.position,
                        current: ev.position,
                    });
                    cx.notify();
                }
            }
            Tool::Crop => {
                // 画像内クリックでページを決める。画像の外でも、既存枠の辺/角の反応領域内
                // （±10px/±13px、枠の上側・角の外側半分は画像の外に出る）ならその枠の
                // ページとして扱い、ハンドルを掴めるようにする。
                let handle = self.crop_handle_at(ev.position, window);
                let hit = self.point_to_image(ev.position, window);
                let index = match hit {
                    Some((index, _, _)) => Some(index),
                    None => (handle.is_some()).then(|| self.crop.map(|c| c.page_index)).flatten(),
                };
                let Some(index) = index else { return };
                // 枠を作ったページを適用範囲の既定値にする
                self.scope_follow_page(index);
                let Some(id) = self.page_at(index) else { return };
                let (w, h) = self.page_render_dims(id);
                // ドラッグ開始の画像座標（画像外クリックは画像端へクランプして使う）
                let start = match hit {
                    Some((_, ix, iy)) => (ix as f32, iy as f32),
                    None => self
                        .point_to_page_image(ev.position, index, window)
                        .unwrap_or((w as f32 / 2.0, h as f32 / 2.0)),
                };
                // クリックで青枠を作る・既存枠の辺/角/内側をつかむ
                let (frame, fresh) = match self.crop.filter(|c| c.page_index == index) {
                    Some(c) => match handle {
                        Some(_) => (c, false),
                        // 枠の外側クリック: 枠を画像全体へ戻して作り直す
                        None => {
                            let f = CropFrame::full(index, w, h);
                            (f, true)
                        }
                    },
                    // 初回クリック: 画像全体に青枠を表示
                    None => {
                        let f = CropFrame::full(index, w, h);
                        (f, true)
                    }
                };
                self.crop = Some(frame);
                self.crop_adjust = Some(CropAdjust {
                    handle: handle.unwrap_or(CropHandle::Move),
                    frame,
                    start,
                });
                self.drag = Some(DragState {
                    page_index: index,
                    start: ev.position,
                    current: ev.position,
                });
                if fresh {
                    self.status = Some(format!(
                        "p.{} に青枠を表示。枠の辺・角をドラッグして調整し「適用」で確定",
                        index + 1
                    ));
                }
                cx.notify();
            }
            Tool::SpotRemove => {
                if let Some((index, x, y)) = self.point_to_image(ev.position, window) {
                    self.apply_spot(index, x, y, cx);
                }
            }
            // 地色統一: モードで操作を分ける。基点色/除外色モードはクリックで色を選択、
            // 範囲モードは形状（フリーハンド/矩形/円/多点）に従って範囲を指定する
            Tool::ColorMatch => match self.color_mode {
                ColorToolMode::BaseColor => {
                    self.sample_base_color(ev.position, window);
                    cx.notify();
                }
                ColorToolMode::ExcludeColor => {
                    if let Some(color) = self.sample_color_at(ev.position, window) {
                        if !self.exclude_colors.contains(&color) {
                            self.exclude_colors.push(color);
                        }
                        self.status = Some(format!(
                            "除外色を追加: #{:02X}{:02X}{:02X}（この色に近い画素は引き寄せない）",
                            color[0], color[1], color[2]
                        ));
                    }
                    cx.notify();
                }
                ColorToolMode::Range => match self.range_shape {
                    RangeShape::Freehand => {
                        if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                            // 範囲を描き始めたページを適用範囲の既定値にする
                            self.scope_follow_page(index);
                            // 新しい囲いを描き始める（確認済みの範囲は保持して追加していく）
                            self.freehand = Some(FreehandState {
                                page_index: index,
                                points: vec![ev.position],
                                current: ev.position,
                            });
                            self.drag = None;
                            cx.notify();
                        }
                    }
                    RangeShape::Rect | RangeShape::Circle => {
                        if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                            // 範囲を描き始めたページを適用範囲の既定値にする
                            self.scope_follow_page(index);
                            self.drag = Some(DragState {
                                page_index: index,
                                start: ev.position,
                                current: ev.position,
                            });
                            self.freehand = None;
                            cx.notify();
                        }
                    }
                    RangeShape::Polygon => {
                        self.polygon_click(ev.position, window, cx);
                    }
                    // 同色領域: クリック位置と連結した同色領域を検出して範囲リストへ追加する
                    RangeShape::SameColor => {
                        self.pick_same_color(ev.position, window, cx);
                    }
                },
            },
            // 陰影除去: 基準色モードはクリックで色を選択、範囲モードは形状に従って範囲を指定する
            Tool::ShadowRemove => match self.shadow_mode {
                ShadowToolMode::BaseColor => {
                    if let Some(color) = self.sample_color_at(ev.position, window) {
                        self.shadow_base = Some(color);
                        self.status = Some(format!(
                            "基準色を選択: #{:02X}{:02X}{:02X}（影の無い紙の色）。次に「陰影範囲を指定」で影の範囲を囲みます",
                            color[0], color[1], color[2]
                        ));
                    }
                    cx.notify();
                }
                ShadowToolMode::Range => match self.range_shape {
                    RangeShape::Freehand => {
                        if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                            // 範囲を描き始めたページを適用範囲の既定値にする
                            self.scope_follow_page(index);
                            // 新しい囲いを描き始める（確定済みの陰影範囲は保持する）
                            self.freehand = Some(FreehandState {
                                page_index: index,
                                points: vec![ev.position],
                                current: ev.position,
                            });
                            self.drag = None;
                            cx.notify();
                        }
                    }
                    RangeShape::Rect | RangeShape::Circle => {
                        if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                            // 範囲を描き始めたページを適用範囲の既定値にする
                            self.scope_follow_page(index);
                            self.drag = Some(DragState {
                                page_index: index,
                                start: ev.position,
                                current: ev.position,
                            });
                            self.freehand = None;
                            cx.notify();
                        }
                    }
                    RangeShape::Polygon => {
                        self.shadow_polygon_click(ev.position, window, cx);
                    }
                    // 同色領域: クリック位置と連結した同色領域を検出して範囲リストへ追加する
                    RangeShape::SameColor => {
                        self.pick_same_color(ev.position, window, cx);
                    }
                },
            },
            // 透かし除去: 切り出しモードは矩形ドラッグ、サンプルモードはクリックで追加
            Tool::Watermark => match self.watermark_mode {
                WatermarkToolMode::Cutout => {
                    if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                        self.drag = Some(DragState {
                            page_index: index,
                            start: ev.position,
                            current: ev.position,
                        });
                        cx.notify();
                    }
                }
                WatermarkToolMode::Sample => {
                    if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                        self.sample_watermark_page(index);
                        cx.notify();
                    }
                }
            },
            // 隙間処理: 見開きの谷側を矩形ドラッグで帯を指定（確定は mouse_up、適用はボタン）
            Tool::GapFill => {
                if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                    // 新しい帯を描き直すため、確定済みの囲いを一旦消す
                    self.gap_bands = None;
                    self.drag = Some(DragState {
                        page_index: index,
                        start: ev.position,
                        current: ev.position,
                    });
                    cx.notify();
                }
            }
            // ページ挿入: クリックで背景色をサンプル（表示中のページ上の色を使う）
            Tool::Insert => {
                if let Some(color) = self.sample_color_at(ev.position, window) {
                    self.insert_color = Some(color);
                    self.status = Some(format!(
                        "背景色を選択: #{:02X}{:02X}{:02X}",
                        color[0], color[1], color[2]
                    ));
                }
                cx.notify();
            }
            // ページ分割: クリックで分割対象ページを選択（パラメータ行の「分割」で確定）
            Tool::Split => {
                if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                    if self.book.pages().get(index).is_some_and(|p| p.is_frozen()) {
                        self.status =
                            Some(format!("p.{} は凍結されているため分割できません", index + 1));
                        cx.notify();
                        return;
                    }
                    // 同じページをもう一度クリックすると選択解除
                    self.split_sel = if self.split_sel == Some(index) { None } else { Some(index) };
                    self.status = match self.split_sel {
                        Some(i) => Some(format!(
                            "p.{} を分割対象に選択。パラメータ行の「分割」で中央から左右に分割します",
                            i + 1
                        )),
                        None => Some("分割対象の選択を解除しました".to_string()),
                    };
                }
                cx.notify();
            }
            _ => {}
        }
    }

    fn canvas_mouse_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        // 処理中は全面スクリムが受け取るが、念のため二重にガードする
        if self.is_processing() {
            return;
        }
        // スポット除去: クリックしたら適用される範囲（半径 spot_radius の円）を
        // ホバー位置にプレビューする。ページ外では消す。
        if self.tool == Tool::SpotRemove {
            self.spot_hover = self.point_to_image(ev.position, window).map(|(index, x, y)| {
                let Some(id) = self.page_at(index) else {
                    return (index, 0.0, 0.0, 0.0);
                };
                let (w, h) = self.page_render_dims(id);
                let fx = x as f32 / w.max(1) as f32;
                let fy = y as f32 / h.max(1) as f32;
                // apply_spot と同じ「アンカーページ幅基準」の正規化半径
                let r = self.params.spot_radius as f32 / w.max(1) as f32;
                (index, fx, fy, r)
            });
            cx.notify();
            return;
        }
        // 領域（地色統一・陰影除去）: 選択中をまとめて移動 / 頂点変形。新規作図より優先する
        if self.tool == Tool::ColorMatch || self.tool == Tool::ShadowRemove {
            if let Some(mut rd) = self.region_drag {
                let dx = f32::from(ev.position.x) - f32::from(rd.last.x);
                let dy = f32::from(ev.position.y) - f32::from(rd.last.y);
                rd.last = ev.position;
                self.region_drag = Some(rd);
                if dx != 0.0 || dy != 0.0 {
                    self.move_selected_regions(dx, dy, window);
                    cx.notify();
                }
                return;
            }
            if let Some(vd) = self.vertex_drag {
                if let Some((x, y)) = self.point_to_page_image(ev.position, vd.page, window) {
                    let (w, h) = match self.page_at(vd.page) {
                        Some(id) => self.page_render_dims(id),
                        None => (0, 0),
                    };
                    if w > 0 && h > 0 {
                        let (nx, ny) = (
                            (x / w as f32).clamp(0.0, 1.0),
                            (y / h as f32).clamp(0.0, 1.0),
                        );
                        if let Some(poly) = self.region_list_mut().and_then(|l| l.get_mut(vd.region))
                            && let Some((_, pts)) = poly.polys.iter_mut().find(|(p, _)| *p == vd.page)
                            && let Some(pt) = pts.get_mut(vd.vertex)
                        {
                            pt.0 = nx;
                            pt.1 = ny;
                        }
                    }
                }
                cx.notify();
                return;
            }
        }
        // 地色統一・陰影除去: フリーハンド形状のときだけ一定間隔で頂点を蓄積する（多点はクリックのみ）
        let freehand_active = (self.tool == Tool::ColorMatch
            && self.color_mode == ColorToolMode::Range
            && self.range_shape == RangeShape::Freehand)
            || (self.tool == Tool::ShadowRemove
                && self.shadow_mode == ShadowToolMode::Range
                && self.range_shape == RangeShape::Freehand);
        if freehand_active {
            if let Some(fh) = &mut self.freehand {
                let last = fh.points.last().copied().unwrap_or(fh.current);
                let dx = (f32::from(ev.position.x) - f32::from(last.x)).abs();
                let dy = (f32::from(ev.position.y) - f32::from(last.y)).abs();
                if dx >= PULL_VERTEX_STEP || dy >= PULL_VERTEX_STEP {
                    fh.points.push(ev.position);
                }
                fh.current = ev.position;
                cx.notify();
                return;
            }
        }
        // トリミング: 青枠の辺・角（または枠全体）のドラッグを枠へ反映する
        if self.tool == Tool::Crop {
            if let Some(adj) = self.crop_adjust {
                let Some(id) = self.page_at(adj.frame.page_index) else {
                    return;
                };
                let (pw, ph) = self.page_render_dims(id);
                if let Some((mx, my)) =
                    self.point_to_page_image(ev.position, adj.frame.page_index, window)
                {
                    let dx = mx - adj.start.0;
                    let dy = my - adj.start.1;
                    const MIN_CROP: i64 = 8;
                    let (fw, fh) = (pw as i64, ph as i64);
                    let (x0, y0, x1, y1) = (
                        adj.frame.x0 as i64,
                        adj.frame.y0 as i64,
                        adj.frame.x1 as i64,
                        adj.frame.y1 as i64,
                    );
                    let (mut nx0, mut ny0, mut nx1, mut ny1) = (x0, y0, x1, y1);
                    match adj.handle {
                        CropHandle::Corner(k) => match k {
                            0 => {
                                nx0 = (x0 as f32 + dx).round() as i64;
                                ny0 = (y0 as f32 + dy).round() as i64;
                            }
                            1 => {
                                nx1 = (x1 as f32 + dx).round() as i64;
                                ny0 = (y0 as f32 + dy).round() as i64;
                            }
                            2 => {
                                nx1 = (x1 as f32 + dx).round() as i64;
                                ny1 = (y1 as f32 + dy).round() as i64;
                            }
                            _ => {
                                nx0 = (x0 as f32 + dx).round() as i64;
                                ny1 = (y1 as f32 + dy).round() as i64;
                            }
                        },
                        CropHandle::Edge(k) => match k {
                            0 => {
                                ny0 = (y0 as f32 + dy).round() as i64;
                            }
                            1 => {
                                nx1 = (x1 as f32 + dx).round() as i64;
                            }
                            2 => {
                                ny1 = (y1 as f32 + dy).round() as i64;
                            }
                            _ => {
                                nx0 = (x0 as f32 + dx).round() as i64;
                            }
                        },
                        // 枠全体の移動（枠の幅・高さを保って画像内に収める）
                        CropHandle::Move => {
                            let w = x1 - x0;
                            let h = y1 - y0;
                            nx0 = (x0 as f32 + dx).round() as i64;
                            nx1 = nx0 + w;
                            ny0 = (y0 as f32 + dy).round() as i64;
                            ny1 = ny0 + h;
                            if nx0 < 0 {
                                nx1 -= nx0;
                                nx0 = 0;
                            }
                            if nx1 > fw {
                                nx0 -= nx1 - fw;
                                nx1 = fw;
                            }
                            if nx0 < 0 {
                                nx0 = 0;
                                nx1 = nx0 + w;
                            }
                            if ny0 < 0 {
                                ny1 -= ny0;
                                ny0 = 0;
                            }
                            if ny1 > fh {
                                ny0 -= ny1 - fh;
                                ny1 = fh;
                            }
                            if ny0 < 0 {
                                ny0 = 0;
                                ny1 = ny0 + h;
                            }
                        }
                    }
                    nx0 = nx0.clamp(0, nx1 - MIN_CROP);
                    nx1 = nx1.clamp(nx0 + MIN_CROP, fw);
                    ny0 = ny0.clamp(0, ny1 - MIN_CROP);
                    ny1 = ny1.clamp(ny0 + MIN_CROP, fh);
                    self.crop = Some(CropFrame {
                        page_index: adj.frame.page_index,
                        x0: nx0 as u32,
                        y0: ny0 as u32,
                        x1: nx1 as u32,
                        y1: ny1 as u32,
                    });
                    cx.notify();
                }
                return;
            }
        }
        if let Some(drag) = &mut self.drag {
            drag.current = ev.position;
            cx.notify();
        }
    }

    /// ホイールスクロール: 実寸表示などでコンテンツがキャンバスより大きいときに、
    /// スクロールオフセットを動かす（収まっているときは canvas_tiles 側で 0 にクランプされる）。
    fn canvas_scroll_wheel(&mut self, ev: &ScrollWheelEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.is_processing() {
            return;
        }
        if self.page_count() == 0 {
            return;
        }
        let delta = ev.delta.pixel_delta(px(40.0));
        self.scroll_x -= f32::from(delta.x);
        self.scroll_y -= f32::from(delta.y);
        cx.notify();
    }

    fn canvas_mouse_up(&mut self, _ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        // 処理中は全面スクリムが受け取るが、念のため二重にガードする
        if self.is_processing() {
            return;
        }
        // 領域の平行移動 / 頂点変形の終了（選択操作は mouse_down で完了済み）
        if self.region_drag.is_some() || self.vertex_drag.is_some() {
            self.region_drag = None;
            self.vertex_drag = None;
            cx.notify();
            return;
        }
        // 地色統一（範囲モード）: 形状に応じて範囲を確定する。小さすぎる指定は無効と知らせる
        if self.tool == Tool::ColorMatch {
            if self.color_mode == ColorToolMode::Range {
                match self.range_shape {
                    RangeShape::Freehand => {
                        if let Some(fh) = self.freehand.take() {
                            let first = fh.points.first().copied().unwrap_or(fh.current);
                            let dx = (f32::from(fh.current.x) - f32::from(first.x)).abs();
                            let dy = (f32::from(fh.current.y) - f32::from(first.y)).abs();
                            if dx >= PULL_MIN_DRAG || dy >= PULL_MIN_DRAG {
                                self.finalize_color_poly(&fh, window);
                            } else {
                                self.invalid_color_poly(
                                    "ドラッグが小さすぎて範囲になりません。もう一度ドラッグしてください",
                                );
                            }
                        }
                    }
                    RangeShape::Polygon => { /* 確定は最初の点の近くクリックまたは「確定」ボタンで行う */ }
                    RangeShape::Rect | RangeShape::Circle => {
                        if let Some(drag) = self.drag.take() {
                            self.finalize_box_shape(drag, window);
                        }
                    }
                    // 同色領域はクリックで即時検出する（ドラッグ確定なし）
                    RangeShape::SameColor => {}
                }
            }
            cx.notify();
            return;
        }
        // 陰影除去（範囲モード）: 形状に応じて範囲を確定し、陰影範囲リストへ追加する
        if self.tool == Tool::ShadowRemove {
            if self.shadow_mode == ShadowToolMode::Range {
                match self.range_shape {
                    RangeShape::Freehand => {
                        if let Some(fh) = self.freehand.take() {
                            let first = fh.points.first().copied().unwrap_or(fh.current);
                            let dx = (f32::from(fh.current.x) - f32::from(first.x)).abs();
                            let dy = (f32::from(fh.current.y) - f32::from(first.y)).abs();
                            if dx >= PULL_MIN_DRAG || dy >= PULL_MIN_DRAG {
                                self.finalize_shadow_poly(&fh, window);
                            } else {
                                self.invalid_shadow_poly(
                                    "ドラッグが小さすぎて範囲になりません。もう一度ドラッグしてください",
                                );
                            }
                        }
                    }
                    RangeShape::Polygon => { /* 確定は最初の点の近くクリックまたは「確定」ボタンで行う */ }
                    RangeShape::Rect | RangeShape::Circle => {
                        if let Some(drag) = self.drag.take() {
                            self.finalize_shadow_box(drag, window);
                        }
                    }
                    // 同色領域はクリックで即時検出する（ドラッグ確定なし）
                    RangeShape::SameColor => {}
                }
            }
            cx.notify();
            return;
        }
        // 透かし除去（切り出しモード）: ドラッグ確定で正規化矩形 + テンプレート推定
        if self.tool == Tool::Watermark {
            if self.watermark_mode == WatermarkToolMode::Cutout
                && let Some(drag) = self.drag.take()
            {
                self.finalize_watermark_cutout(drag, window);
            }
            cx.notify();
            return;
        }
        // トリミング: ドラッグ終了 = 青枠の調整完了（削除は「適用」ボタンで行う）
        if self.tool == Tool::Crop {
            self.drag = None;
            self.crop_adjust = None;
            cx.notify();
            return;
        }
        // 隙間処理: ドラッグ確定で「見開きの谷側の帯」として確定する（適用は「適用」ボタン）
        if self.tool == Tool::GapFill {
            if let Some(drag) = self.drag.take() {
                self.finalize_gap(drag, window);
            }
            cx.notify();
            return;
        }
        // 縦位置整列: ドラッグ確定で範囲内の水平線（基準線）の縦位置を検出する
        if self.tool == Tool::Align {
            if let Some(drag) = self.drag.take() {
                self.finalize_align_ref(drag, window);
            }
            cx.notify();
            return;
        }
        // 湾曲補正: ドラッグ確定で範囲内の水平線の曲線を検出する
        if self.tool == Tool::Warp {
            if let Some(drag) = self.drag.take() {
                self.finalize_warp_ref(drag, window);
            }
            cx.notify();
            return;
        }
        // デスキュー: 直線指定モードのドラッグ確定で範囲内の直線を検出する
        if self.tool == Tool::Deskew && self.deskew_mode == DeskewMode::LineRect {
            if let Some(drag) = self.drag.take() {
                self.finalize_deskew_line(drag, window);
            }
            cx.notify();
            return;
        }
        let _ = self.drag.take();
        cx.notify();
    }

    fn undo_visible(&mut self) {
        for id in self.visible_page_ids() {
            self.book.undo(id);
        }
        self.render_dims.clear();
    }

    fn redo_visible(&mut self) {
        for id in self.visible_page_ids() {
            self.book.redo(id);
        }
        self.render_dims.clear();
    }

    // ---- ページ挿入 ----

    /// 「挿入」ボタン。表示中スロットの前/後へ単色ページを 1 枚挿入する。
    /// ページ構造の操作のため undo（U）は対象外（U はページ内編集履歴のみを巻き戻す）。
    fn do_insert(&mut self, cx: &mut Context<Self>) {
        if self.page_count() == 0 {
            self.status = Some("ページがありません".to_string());
            return;
        }
        let Some([r, g, b]) = self.insert_color else {
            self.status = Some("背景色を設定してください（ページをクリックで色を選択）".to_string());
            return;
        };
        // 挿入位置: 表示中スロットを本の並び順 index で決める
        // （見開き・左右反転の表示状態に依存しない。前 = 最小 index、後 = 最大 index + 1）
        let slot = self.current_slot();
        if slot.is_empty() {
            return;
        }
        let first = *slot.iter().min().unwrap();
        let last = *slot.iter().max().unwrap();
        let index = if self.insert_before { first } else { last + 1 };
        // サイズは model 側で 1×1 にクランプされる
        let old_count = self.page_count();
        let Some(_id) = self
            .book
            .insert_solid_page(index, self.insert_w, self.insert_h, [r, g, b])
        else {
            self.status = Some("挿入位置が不正です".to_string());
            return;
        };
        // 挿入後に index がずれる状態を修正する（fit_basis は同じ論理ページを維持）
        if let Some(b) = self.fit_basis
            && b >= index
            && b < old_count
        {
            self.fit_basis = Some(b + 1);
        }
        // チェック状態も挿入位置以降を +1 シフトし、挿入ページは未チェックにする
        self.checked.insert(index.min(self.checked.len()), false);
        // 構造変更で参照がずれる一時状態（ページ index を保持するもの）はクリアする
        self.crop = None;
        self.crop_adjust = None;
        self.gap_bands = None;
        self.freehand = None;
        self.color_polys.clear();
        self.shadow_polys.clear();
        self.region_sel.clear();
        self.region_drag = None;
        self.vertex_drag = None;
        self.region_ctx = None;
        self.spot_applied = None;
        self.watermark_crops.clear();
        self.align_ref = None;
        self.align_detect = None;
        self.warp_ref = None;
        self.warp_detect = None;
        self.drag = None;
        self.split_sel = None;

        // 挿入ページを表示する（offset はスロット基準なので再正規化）
        self.selected = Some(index);
        self.offset = self.slot_index_of(index);
        let where_label = if self.insert_before {
            format!("p.{} の前", first + 1)
        } else {
            format!("p.{} の後", last + 1)
        };
        self.status = Some(format!(
            "#{:02X}{:02X}{:02X}・{}×{} のページを {} に挿入しました",
            r, g, b, self.insert_w, self.insert_h, where_label
        ));
        cx.notify();
    }

    // ---- ページ並べ替え（右パネルのドラッグ&ドロップ）----

    /// ページ並べ替え: ポインタのウィンドウ Y 座標からドロップ位置（0..=ページ数）を計算する。
    /// 行は固定ピッチ（LIST_ROW_PITCH）で、各行の中央線が「前/後」の境界。
    /// ScrollHandle.offset() は下スクロールほど負なので、引いてコンテンツ座標へ直す。
    fn list_drop_at(&self, y: Pixels, bounds: Bounds<Pixels>) -> usize {
        let off_y: f32 = self.list_scroll.offset().y.into();
        let content_y = f32::from(y) - f32::from(bounds.top()) - off_y;
        let at = ((content_y + LIST_ROW_GAP + LIST_ROW_H * 0.5) / LIST_ROW_PITCH).floor();
        (at.max(0.0) as usize).min(self.page_count())
    }

    /// ドラッグ&ドロップでページを並べ替える。`from` はドラッグ元の行 index、
    /// `at` はドロップ位置（0..=ページ数。「行 at の前」に挿入。ページ数 = 末尾）。
    /// undo 対象外（構造操作。ページ挿入と同じ扱い）。
    fn do_reorder(&mut self, from: usize, at: usize, cx: &mut Context<Self>) {
        let n = self.page_count();
        self.drop_at = None;
        self.drag_from = None;
        self.page_drag_pos = None;
        self.page_drag_bounds = None;
        if from >= n {
            return;
        }
        let at = at.min(n);
        // at と同じ位置（行 at の前 = at==from、行 at-1 の後 = at==from+1）は no-op。
        // それ以外は「ポインタが行の前後どちら」かで最終位置を決める。
        let pos = if at > from { at - 1 } else { at };
        if pos == from {
            return;
        }

        // ドラッグ元を除いた並びの pos へ挿入した PageId 列を組み立てる
        let ids: Vec<PageId> = self.book.pages().iter().map(|p| p.id()).collect();
        let dragged = ids[from];
        let mut rest: Vec<PageId> = Vec::with_capacity(n);
        rest.extend(ids.iter().take(from));
        rest.extend(ids.iter().skip(from + 1));
        rest.insert(pos, dragged);
        // 古い index → 新しい index のマップ
        let new_of: HashMap<PageId, usize> =
            rest.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        // 表示維持用: 現在のスプレッド先頭ページを PageId でアンカーする
        let anchor = self.current_slot().first().copied().and_then(|i| ids.get(i).copied());

        if !self.book.reorder_to(&rest) {
            return;
        }
        let remap = |old: usize| new_of[&ids[old]];

        // 選択ページは移動したページに追従する
        self.selected = Some(remap(from));
        // チェック状態はページに随伴して並べ替える
        let mut new_checked = vec![false; n];
        for old in 0..n {
            new_checked[new_of[&ids[old]]] = self.checked[old];
        }
        self.checked = new_checked;
        // 基準ページ（fit_basis）もページに追従して再マップする
        if let Some(b) = self.fit_basis {
            self.fit_basis = Some(remap(b));
        }
        // index を持つ一時編集状態はページ挿入と同じ方針でクリアする
        self.crop = None;
        self.crop_adjust = None;
        self.gap_bands = None;
        self.freehand = None;
        self.color_polys.clear();
        self.shadow_polys.clear();
        self.region_sel.clear();
        self.region_drag = None;
        self.vertex_drag = None;
        self.region_ctx = None;
        self.spot_applied = None;
        self.watermark_crops.clear();
        self.align_ref = None;
        self.warp_ref = None;
        self.deskew_line = None;
        self.split_sel = None;
        // 表示を維持する（アンカーしたページを含むスロットへ再正規化）
        self.offset = anchor
            .and_then(|id| new_of.get(&id).copied())
            .map(|i| self.slot_index_of(i))
            .unwrap_or(0);

        self.status = Some(format!("p.{} を {} の位置へ移動しました", from + 1, pos + 1));
        cx.notify();
    }

    // ---- ページ複製・削除（右クリック コンテキストメニュー）----

    /// ページを複製して元の直後に挿入する。履歴ごとコピーされるので、コピーは元と同等に
    /// 編集・undo できる。undo 対象外（構造操作。ページ挿入と同じ扱い）。
    fn do_duplicate(&mut self, page: usize, cx: &mut Context<Self>) {
        self.ctx_menu = None;
        if page >= self.page_count() {
            return;
        }
        // 表示維持用: 現在スプレッドの先頭ページを PageId でアンカーする
        let anchor = self.current_slot().first().copied().and_then(|i| self.page_at(i));
        if self.book.duplicate_page(page).is_none() {
            return;
        }
        // index がずれる状態を修正（挿入位置 = page + 1。page 自身の index は変わらない）
        if let Some(b) = self.fit_basis
            && b > page
        {
            self.fit_basis = Some(b + 1);
        }
        self.checked.insert((page + 1).min(self.checked.len()), false);
        if let Some(s) = self.selected
            && s > page
        {
            self.selected = Some(s + 1);
        }
        // 表示を維持する（アンカーしたページを含むスロットへ再正規化）
        self.offset = anchor
            .and_then(|id| self.index_of_page(id))
            .map(|i| self.slot_index_of(i))
            .unwrap_or(self.offset);
        // index を持つ一時編集状態はクリア（挿入と同じ方針）
        self.crop = None;
        self.crop_adjust = None;
        self.gap_bands = None;
        self.freehand = None;
        self.color_polys.clear();
        self.shadow_polys.clear();
        self.region_sel.clear();
        self.region_drag = None;
        self.vertex_drag = None;
        self.region_ctx = None;
        self.spot_applied = None;
        self.watermark_crops.clear();
        self.align_ref = None;
        self.warp_ref = None;
        self.deskew_line = None;
        self.split_sel = None;
        self.status = Some(format!("p.{} を複製して p.{} に挿入しました", page + 1, page + 2));
        cx.notify();
    }

    /// ページを削除する。undo 対象外（構造操作）。最後の 1 ページは保護して削除しない。
    fn do_delete(&mut self, page: usize, cx: &mut Context<Self>) {
        self.ctx_menu = None;
        if page >= self.page_count() {
            return;
        }
        if self.page_count() == 1 {
            self.status = Some("最後の 1 ページは削除できません".to_string());
            cx.notify();
            return;
        }
        // 表示維持用: 現在スプレッドの先頭ページ（削除前 index）
        let anchor = self.current_slot().first().copied();
        let Some(id) = self.page_at(page) else { return };
        let removed_was_anchor = anchor == Some(page);
        self.book.remove_page(id);
        // index がずれる状態を修正（削除位置より後は -1）
        self.checked.remove(page);
        self.fit_basis = match self.fit_basis {
            Some(b) if b == page => None,
            Some(b) if b > page => Some(b - 1),
            b => b,
        };
        self.selected = match self.selected {
            Some(s) if s == page => Some(page.min(self.page_count().saturating_sub(1))),
            Some(s) if s > page => Some(s - 1),
            s => s,
        };
        // 表示: アンカーページが残っていればそのスロットへ、消えた場合は従来位置のまま
        // （後方のページが繰り上がって同じ位置を見せる）
        self.offset = if let Some(a) = anchor
            && !removed_was_anchor
        {
            let a = if a > page { a - 1 } else { a };
            self.slot_index_of(a)
        } else {
            self.offset.min(self.slot_count().saturating_sub(1))
        };
        // index を持つ一時編集状態はクリア（挿入と同じ方針）
        self.crop = None;
        self.crop_adjust = None;
        self.gap_bands = None;
        self.freehand = None;
        self.color_polys.clear();
        self.shadow_polys.clear();
        self.region_sel.clear();
        self.region_drag = None;
        self.vertex_drag = None;
        self.region_ctx = None;
        self.spot_applied = None;
        self.watermark_crops.clear();
        self.align_ref = None;
        self.warp_ref = None;
        self.deskew_line = None;
        self.split_sel = None;
        self.status = Some(format!("p.{} を削除しました", page + 1));
        cx.notify();
    }

    // ---- ページ分割（ツールバー「分割」）----

    /// ページ page を中央で左右に分割し、分割によって index がずれる状態
    /// （fit_basis / selected / checked）を修正する。分割後の 2 ページは
    /// 「現在の見た目（履歴適用済み）」の半分を元画像とし、履歴は空で始まる
    /// （見た目を焼き込み）。undo 対象外（構造操作。ページ挿入と同じ扱い）。
    /// 成功で true。範囲外・凍結・幅 2px 未満は false。
    fn split_page_remap(&mut self, page: usize) -> bool {
        if page >= self.page_count() {
            return false;
        }
        let Some((_left_id, _right_id)) = self.book.split_page(page, self.split_right_first) else {
            return false;
        };
        // index がずれる状態を修正（分割位置 = page。元ページが左右 2 ページに置き換わる）
        if let Some(b) = self.fit_basis
            && b > page
        {
            self.fit_basis = Some(b + 1);
        }
        // チェック状態: 元ページのチェックを先頭ページ（元と同じ位置）へ引き継ぎ、2 ページ目は未チェック
        let old_checked = self.checked.get(page).copied().unwrap_or(false);
        self.checked.remove(page.min(self.checked.len()));
        self.checked.insert(page.min(self.checked.len()), old_checked);
        self.checked.insert((page + 1).min(self.checked.len()), false);
        // 選択は先頭ページ（元ページと同じ位置）へ
        if let Some(s) = self.selected
            && s > page
        {
            self.selected = Some(s + 1);
        }
        true
    }

    /// クリックで選択したページを中央で左右に分割する（1 ページ分割）。
    fn do_split(&mut self, cx: &mut Context<Self>) {
        let Some(page) = self.split_sel else {
            self.status = Some("分割するページをクリックで選択してください".to_string());
            cx.notify();
            return;
        };
        if page >= self.page_count() {
            self.split_sel = None;
            cx.notify();
            return;
        }
        if self.book.pages()[page].is_frozen() {
            self.status = Some(format!("p.{} は凍結されているため分割できません", page + 1));
            cx.notify();
            return;
        }
        // 表示維持用: 現在スプレッドの先頭ページを PageId でアンカーする
        let anchor = self.current_slot().first().copied().and_then(|i| self.page_at(i));
        if !self.split_page_remap(page) {
            self.status = Some(format!("p.{} を分割できませんでした", page + 1));
            self.split_sel = None;
            cx.notify();
            return;
        }
        // 表示を維持する（アンカーしたページを含むスロットへ再正規化）
        self.offset = anchor
            .and_then(|id| self.index_of_page(id))
            .map(|i| self.slot_index_of(i))
            .unwrap_or(self.offset);
        // index を持つ一時編集状態はクリア（挿入と同じ方針）
        self.crop = None;
        self.crop_adjust = None;
        self.gap_bands = None;
        self.freehand = None;
        self.color_polys.clear();
        self.shadow_polys.clear();
        self.region_sel.clear();
        self.region_drag = None;
        self.vertex_drag = None;
        self.region_ctx = None;
        self.spot_applied = None;
        self.watermark_crops.clear();
        self.align_ref = None;
        self.warp_ref = None;
        self.deskew_line = None;
        self.split_sel = None;
        // ページ数が 1 増える（表示も 1 ページぶん増えるためスロット数を確認）
        let order = if self.split_right_first { "右→左" } else { "左→右" };
        self.status = Some(format!(
            "p.{} を左右 2 ページ（p.{}・p.{}）に分割しました（{}・{} ページ）",
            page + 1,
            page + 1,
            page + 2,
            order,
            self.page_count()
        ));
        cx.notify();
    }

    /// チェック ON のページをまとめて分割する（一括適用）。分割は構造操作なので
    /// EditOp のバッチとは別に、対象を **降順**（後ろから）で 1 ページずつ分割する
    /// チャンクループ（`poll_split_apply`）で実行し、ビジー表示（全面ロック + 進捗）を出す。
    /// 凍結（ロック）ページは対象外としてスキップ報告する。
    fn apply_split_checked(&mut self, cx: &mut Context<Self>) {
        if self.is_processing() {
            return;
        }
        let mut targets = self.checked_indices();
        if targets.is_empty() {
            self.status = Some(
                "チェックしたページがありません（一括分割するページをチェックしてください）"
                    .to_string(),
            );
            cx.notify();
            return;
        }
        // 凍結（ロック）ページを外す（one-page 分割と同じ方針: ロックは保護する）
        let mut frozen = 0;
        targets.retain(|&i| {
            if i < self.page_count() && self.book.pages()[i].is_frozen() {
                frozen += 1;
                false
            } else {
                true
            }
        });
        if targets.is_empty() {
            self.status = Some(
                "対象ページはすべて凍結（ロック）されています（凍結を戻してから分割してください）"
                    .to_string(),
            );
            cx.notify();
            return;
        }
        // 後ろから分割する（分割で増えたページが、まだ分割していない手前の index を
        // ずらさないため。降順なら各対象 index がそのまま有効）
        targets.sort_unstable();
        targets.reverse();
        let anchor = self.current_slot().first().copied().and_then(|i| self.page_at(i));
        let order = if self.split_right_first { "右→左" } else { "左→右" };
        let mut done_message = format!(
            "チェック {} ページを左右 2 ページに分割しました（{}・{} ページ）",
            targets.len(),
            order,
            self.page_count() + targets.len()
        );
        if frozen > 0 {
            done_message.push_str(&format!("（凍結 {frozen} ページはロックのためスキップ）"));
        }
        // index を持つ一時編集状態は分割前にクリア（挿入と同じ方針）
        self.crop = None;
        self.crop_adjust = None;
        self.gap_bands = None;
        self.freehand = None;
        self.color_polys.clear();
        self.shadow_polys.clear();
        self.region_sel.clear();
        self.region_drag = None;
        self.vertex_drag = None;
        self.region_ctx = None;
        self.spot_applied = None;
        self.watermark_crops.clear();
        self.align_ref = None;
        self.warp_ref = None;
        self.deskew_line = None;
        self.split_sel = None;
        self.split_batch = Some(SplitBatchJob {
            targets,
            next: 0,
            done: 0,
            done_message,
            anchor,
        });
        cx.notify();
        let this = cx.entity().downgrade();
        App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
            poll_split_apply(this, cx).await
        })
        .detach();
    }

    /// 一括分割を 1 チャンク進める（`poll_split_apply` から呼ばれる）。
    /// 残りが無ければ完了処理（表示再正規化・ステータス）を行って true を返す。
    fn split_batch_step(&mut self, cx: &mut Context<Self>) -> bool {
        // このチャンクで分割する対象 index を先に取り出す。targets は降順なので、
        // 分割で増えたページが手前（未分割）の index に影響しない。
        let chunk: Vec<usize> = match self.split_batch.as_ref() {
            Some(job) => {
                let end = (job.next + SPLIT_CHUNK).min(job.targets.len());
                job.targets[job.next..end].to_vec()
            }
            None => return true,
        };
        if chunk.is_empty() {
            return true;
        }
        // 分割を実行する（この間に split_batch を借用しないため、先に chunk を取り出してある）
        for page in chunk {
            if self.split_page_remap(page) {
                if let Some(job) = self.split_batch.as_mut() {
                    job.done += 1;
                }
            }
        }
        // 進捗位置を進める
        let finished = {
            let job = self.split_batch.as_mut().unwrap();
            job.next = (job.next + SPLIT_CHUNK).min(job.targets.len());
            job.next >= job.targets.len()
        };
        if !finished {
            cx.notify();
            return false;
        }
        // 完了: 表示をアンカーで再正規化し、ステータスを確定する
        let (anchor, done_message) = {
            let job = self.split_batch.as_mut().unwrap();
            (job.anchor, std::mem::take(&mut job.done_message))
        };
        self.split_batch = None;
        if let Some(anchor_id) = anchor
            && let Some(i) = self.index_of_page(anchor_id)
        {
            self.offset = self.slot_index_of(i);
        }
        self.status = Some(done_message);
        cx.notify();
        true
    }

    /// フィット縮小の基準ページを設定する（ページ一覧の右クリック コンテキストメニュー用）。
    /// 同じページをもう一度選ぶと自動（縦最大）へ戻す（従来のツールバーボタンと同じ挙動）。
    fn do_set_basis(&mut self, page: usize, cx: &mut Context<Self>) {
        self.ctx_menu = None;
        if page >= self.page_count() {
            return;
        }
        self.fit_basis = if self.fit_basis == Some(page) { None } else { Some(page) };
        let label = match self.fit_basis {
            Some(b) => format!("基準: p.{}", b + 1),
            None => "基準: 自動（縦最大）".to_string(),
        };
        self.status = Some(format!("縮小基準を {} に設定", label));
        cx.notify();
    }

    /// 単ページ凍結（右クリック コンテキストメニュー用・同期）。
    /// 現在の編集結果を元バイト列と同じ形式で焼き込み、以後の編集をロックする。
    fn freeze_one(&mut self, page: usize, cx: &mut Context<Self>) {
        self.ctx_menu = None;
        let Some(id) = self.page_at(page) else { return };
        if freeze_page_now(&mut self.book, id) {
            self.images.clear();
            self.render_dims.clear();
            self.thumbs.clear();
            self.status = Some(format!(
                "p.{} を凍結しました（ロック中・編集するには凍結を戻す）",
                page + 1
            ));
        } else {
            self.status = Some(format!("p.{} は凍結する履歴がありません", page + 1));
        }
        cx.notify();
    }

    /// 単ページ凍結解除（右クリック コンテキストメニュー用）。凍結レイヤーが 1 つ戻り、
    /// 履歴ごと復元されて編集できるようになる。
    fn unfreeze_one(&mut self, page: usize, cx: &mut Context<Self>) {
        self.ctx_menu = None;
        let Some(id) = self.page_at(page) else { return };
        if self.book.page_mut(id).is_some_and(|p| p.unfreeze()) {
            self.images.clear();
            self.render_dims.clear();
            self.thumbs.clear();
            self.status = Some(format!("p.{} の凍結を戻しました（編集可）", page + 1));
        } else {
            self.status = Some(format!("p.{} は凍結されていません", page + 1));
        }
        cx.notify();
    }

    // ---- 書き出し ----

    /// 既定の書き出し先。読み込み元ディレクトリの隣に <title>_mihiraki.cbz|.epub を置く。
    fn export_path(&self) -> Option<PathBuf> {
        let dir = self.source_dir.as_ref()?;
        let ext = match self.export_format {
            ExportFormat::Cbz => "cbz",
            ExportFormat::Epub => "epub",
        };
        Some(dir.join(format!(
            "{}_mihiraki.{ext}",
            sanitize_file_name(self.title.as_ref())
        )))
    }

    /// 「書き出し」ボタン。全ページを履歴適用済みの画像として書き出す。
    /// 本のスナップショット（元バイト列 + 編集履歴）を取ってバックグラウンドスレッドで
    /// 処理するため、書き出し中も UI は操作できる（進捗はダイアログに表示）。
    fn do_export(&mut self, cx: &mut Context<SpreadWindow>) {
        if matches!(self.export_outcome, ExportOutcome::Running(_)) {
            return;
        }
        let Some(path) = self.export_path() else {
            self.export_outcome = ExportOutcome::Err("画像を読み込んでください".to_string());
            return;
        };
        if self.page_count() == 0 {
            self.export_outcome = ExportOutcome::Err("ページがありません".to_string());
            return;
        }
        let options = ExportOptions {
            format: self.export_format,
            image_format: self.export_image_format,
            jpeg_quality: self.export_jpeg_quality,
            png_level: self.export_png_level,
            webp_quality: self.export_webp_quality,
        };
        // 軽量スナップショット（デコード済み画像はコピーしない）を取り、以後は本に触らない
        let snapshot = self.book.export_snapshot();
        let progress = Arc::new(Mutex::new(ExportProgress {
            done: 0,
            total: snapshot.page_count(),
        }));
        self.export_outcome = ExportOutcome::Running(progress.clone());
        cx.notify();

        // 書き出し自体はバックグラウンドスレッドで実行し、進捗は共有カウンタへ書き込む
        let (done_tx, done_rx) = mpsc::channel::<Result<(), ExportError>>();
        let progress2 = progress.clone();
        let path2 = path.clone();
        cx.background_executor()
            .spawn(async move {
                let result = export_book_snapshot(
                    &snapshot,
                    &options,
                    &path2,
                    &mut |done, total| {
                        *progress2.lock().unwrap() = ExportProgress { done, total };
                    },
                );
                let _ = done_tx.send(result);
            })
            .detach();
        // UI 側: 完了まで進捗の再描画を促す（Window が閉じられたら中断）
        let this = cx.entity().downgrade();
        App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
            poll_export_progress(this, cx, path, progress, done_rx).await
        })
        .detach();
    }

    /// 「見積り」ボタン: 全ページを指定の圧縮率（JPEG/WebP 品質 / PNG レベル）で実際に
    /// エンコードし、書き出しファイルの概算サイズ（画像バイト合計）を測る。
    /// 書き出し本体と同じバックグラウンド方式で、実行中は進捗を表示する。
    fn do_estimate_export(&mut self, cx: &mut Context<SpreadWindow>) {
        if matches!(self.estimate_outcome, EstimateOutcome::Running(_)) {
            return;
        }
        if self.page_count() == 0 {
            self.estimate_outcome = EstimateOutcome::Err("ページがありません".to_string());
            cx.notify();
            return;
        }
        let options = ExportOptions {
            format: self.export_format,
            image_format: self.export_image_format,
            jpeg_quality: self.export_jpeg_quality,
            png_level: self.export_png_level,
            webp_quality: self.export_webp_quality,
        };
        let snapshot = self.book.export_snapshot();
        let progress = Arc::new(Mutex::new(ExportProgress {
            done: 0,
            total: snapshot.page_count(),
        }));
        self.estimate_outcome = EstimateOutcome::Running(progress.clone());
        cx.notify();

        let (done_tx, done_rx) = mpsc::channel::<Result<usize, ExportError>>();
        let progress2 = progress.clone();
        cx.background_executor()
            .spawn(async move {
                let result = estimate_export_size(&snapshot, &options, &mut |done, total| {
                    *progress2.lock().unwrap() = ExportProgress { done, total };
                });
                let _ = done_tx.send(result);
            })
            .detach();
        let this = cx.entity().downgrade();
        App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
            poll_estimate_progress(this, cx, progress, done_rx).await
        })
        .detach();
    }

    // ---- 凍結（履歴の焼き込み / 戻し） ----

    /// 「凍結」ボタン。適用範囲内の各ページについて、履歴を元画像へ焼き込み履歴を空にする。
    /// 焼き込み前の状態（元画像・バイト列・履歴）はページ内に保持され、「凍結を戻す」で復元できる。
    /// 焼き込み計算はバックグラウンドで行う（書き出しと同じ方式）。実行中に編集されたページは
    /// 上書きを避けるためスキップして報告する。
    /// 対象は適用範囲（表示中/左/右）のページ。チェックしたページの一括凍結は
    /// ページ一覧の右クリックメニュー（`do_freeze_targets`）から行う。
    fn do_freeze(&mut self, cx: &mut Context<SpreadWindow>) {
        let targets = self.scope_indices();
        self.do_freeze_targets(targets, cx);
    }

    /// 凍結の実処理。対象ページ index 列（適用範囲 / 右クリックのチェック一括）を受け取る。
    fn do_freeze_targets(&mut self, targets: Vec<usize>, cx: &mut Context<SpreadWindow>) {
        if matches!(self.freeze_state, FreezeState::Running(_)) {
            return;
        }
        if self.page_count() == 0 {
            self.freeze_state = FreezeState::Err("ページがありません".to_string());
            cx.notify();
            return;
        }
        let has_work = targets
            .iter()
            .any(|&i| self.book.pages().get(i).is_some_and(|p| p.can_freeze()));
        if targets.is_empty() || !has_work {
            self.freeze_state = if targets.is_empty() {
                FreezeState::Done("対象ページがありません".to_string())
            } else {
                FreezeState::Done("焼き込む履歴がありません".to_string())
            };
            cx.notify();
            return;
        }
        // 軽量スナップショット（元バイト列 + 履歴）+ 適用時の編集検出用 revision を取る
        let snapshot = self.book.export_snapshot();
        let revisions: Vec<u64> = self.book.pages().iter().map(|p| p.revision()).collect();
        let progress = Arc::new(Mutex::new(ExportProgress {
            done: 0,
            total: targets.len(),
        }));
        self.freeze_state = FreezeState::Running(progress.clone());
        cx.notify();

        let (done_tx, done_rx) = mpsc::channel::<Result<Vec<FreezeResult>, ExportError>>();
        let progress2 = progress.clone();
        cx.background_executor()
            .spawn(async move {
                let result = compute_freeze(&snapshot, &targets, &mut |done, total| {
                    *progress2.lock().unwrap() = ExportProgress { done, total };
                });
                let _ = done_tx.send(result);
            })
            .detach();
        let this = cx.entity().downgrade();
        App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
            poll_freeze_apply(this, cx, revisions, progress, done_rx).await
        })
        .detach();
    }

    /// 「凍結を戻す」ボタン。適用範囲内の各ページの最後の凍結を取り消し、焼き込み前の
    /// （元画像・バイト列・履歴）を完全復元する。履歴も戻るため凍結前の undo も再び使える。
    fn do_unfreeze(&mut self, cx: &mut Context<SpreadWindow>) {
        let targets = self.scope_indices();
        self.do_unfreeze_targets(targets, cx);
    }

    /// 凍結を戻す実処理。対象ページ index 列（適用範囲 / 右クリックのチェック一括）を受け取る。
    fn do_unfreeze_targets(&mut self, targets: Vec<usize>, cx: &mut Context<SpreadWindow>) {
        if matches!(self.freeze_state, FreezeState::Running(_)) {
            return;
        }
        let mut restored = 0;
        let mut restored_pages: Vec<usize> = Vec::new();
        for i in targets {
            let Some(id) = self.page_at(i) else { continue };
            if self.book.page_mut(id).is_some_and(|p| p.unfreeze()) {
                restored += 1;
                restored_pages.push(i);
            }
        }
        if restored > 0 {
            self.images.clear();
            self.render_dims.clear();
            self.thumbs.clear();
        }
        self.freeze_state = FreezeState::Done(if restored > 0 {
            format!("{} の凍結を戻しました", page_list_label(&restored_pages))
        } else {
            "戻す凍結がありません".to_string()
        });
        cx.notify();
    }

    // ---- 開く / 保存 ----

    /// パスを 1 冊の本として開く（ディレクトリ / 画像 / .cbz / .epub / .miho 自動判別）。
    /// .miho は複数可: 本と表示状態を復元する。成功時 true。
    fn open_path(&mut self, path: &Path) -> bool {
        if is_project_file(path) {
            return match load_project(path) {
                Ok((book, view)) => {
                    self.book = book;
                    self.title = SharedString::from(self.book.title().to_string());
                    self.source_dir = path.parent().map(|d| d.to_path_buf());
                    self.current_project = Some(path.to_path_buf());
                    self.apply_view(view.as_ref());
                    let message = format!("p.1〜{} を復元: {}", self.page_count(), path.display());
                    self.reset_after_open(path, &message);
                    true
                }
                Err(e) => {
                    self.status = Some(format!("プロジェクトを開けません: {e}"));
                    false
                }
            };
        }
        match load_book_from(path) {
            Ok(book) => {
                self.book = book;
                self.title = SharedString::from(self.book.title().to_string());
                self.current_project = None;
                self.source_dir = if path.is_dir() {
                    Some(path.to_path_buf())
                } else {
                    path.parent().map(|d| d.to_path_buf())
                };
                self.mode = ViewMode::Spread;
                self.fit_mode = ImageFitMode::FitWindow;
                self.zoom_pct = ZOOM_DEFAULT;
                self.fit_basis = None;
                self.offset = 0;
                self.flip_spread = false;
                let message = format!("p.1〜{} を読み込み: {}", self.page_count(), path.display());
                self.reset_after_open(path, &message);
                true
            }
            Err(e) => {
                self.status = Some(format!("開けません: {e}"));
                false
            }
        }
    }

    /// 開いた直後の状態リセット（キャッシュ・選択・履歴表示・最近の一覧）。
    fn reset_after_open(&mut self, path: &Path, message: &str) {
        self.images.clear();
        self.render_dims.clear();
        self.thumbs.clear();
        self.selected = None;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.drag = None;
        self.freehand = None;
        self.crop = None;
        self.crop_adjust = None;
        // flip_spread（見開きの左右反転）は表示状態 (.miho の view) として復元するため
        // ここではリセットしない。プロジェクト以外を開くときは open_path 側で戻す。
        self.base_color = None;
        self.color_polys.clear();
        self.gap_bands = None;
        self.deskew_mode = DeskewMode::Manual;
        self.deskew_orient = LineOrientation::Auto;
        self.deskew_precision = DeskewPrecision::Standard;
        self.deskew_line = None;
        self.align_ref = None;
        self.align_detect = None;
        self.warp_ref = None;
        self.warp_detect = None;
        self.menu_open = None;
        self.ctx_menu = None;
        self.region_ctx = None;
        self.help_panel = false;
        self.color_mode = ColorToolMode::BaseColor;
        self.range_shape = RangeShape::Freehand;
        self.exclude_colors.clear();
        self.pull_strength_pct = PULL_STRENGTH_DEFAULT;
        self.shadow_mode = ShadowToolMode::BaseColor;
        self.shadow_base = None;
        self.shadow_polys.clear();
        self.shadow_strength_pct = SHADOW_STRENGTH_DEFAULT;
        self.mirror_ranges = MIRROR_RANGES_DEFAULT;
        self.pick_tol = PICK_TOL_DEFAULT;
        self.region_sel.clear();
        self.region_drag = None;
        self.vertex_drag = None;
        self.insert_before = true;
        self.insert_color = None;
        self.insert_w = 1000;
        self.insert_h = 1400;
        self.split_sel = None;
        self.split_right_first = false;
        self.drag_from = None;
        self.drop_at = None;
        self.page_drag_pos = None;
        self.page_drag_bounds = None;
        self.watermark_mode = WatermarkToolMode::Cutout;
        self.watermark_rect = None;
        self.watermark_crops.clear();
        self.watermark_template = None;
        self.watermark_strength = WM_STRENGTH_DEFAULT;
        self.watermark_preview = None;
        self.scope = ApplyScope::Visible;
        self.checked = vec![false; self.page_count()];
        self.tool = Tool::None;
        self.params = ParamState::default();
        self.export_outcome = ExportOutcome::Idle;
        self.estimate_outcome = EstimateOutcome::Idle;
        self.freeze_state = FreezeState::Idle;
        let slots = self.slot_count();
        self.offset = self.offset.min(slots.saturating_sub(1));
        self.status = Some(message.to_string());
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_path_buf());
        self.recent.truncate(4);
    }

    /// 保存された表示状態を適用する（ページ数が変わっていても安全に収める）。
    fn apply_view(&mut self, view: Option<&ViewState>) {
        self.mode = ViewMode::Spread;
        self.fit_mode = ImageFitMode::FitWindow;
        self.zoom_pct = ZOOM_DEFAULT;
        self.fit_basis = None;
        self.offset = 0;
        self.flip_spread = false;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        if let Some(v) = view {
            // 旧 .miho の "Single" は互換で「全ページ単独」へ読み替える
            self.mode = match v.mode.as_str() {
                "AllSingle" | "Single" => ViewMode::AllSingle,
                "CoverSingle" => ViewMode::CoverSingle,
                _ => ViewMode::Spread,
            };
            if v.fit == "ActualSize" {
                self.fit_mode = ImageFitMode::ActualSize;
            } else if v.fit == "Zoom" {
                self.fit_mode = ImageFitMode::Zoom;
                self.zoom_pct = v.zoom_pct.clamp(ZOOM_MIN, ZOOM_MAX);
            }
            let slots = self.slot_count();
            self.offset = v.offset.min(slots.saturating_sub(1));
            self.fit_basis = v.basis.filter(|&b| b < self.page_count());
            // 見開きの左右反転（表示のみ）も復元する（旧 .miho は default false）
            self.flip_spread = v.flip_spread;
        }
    }

    /// 保存先: 既存プロジェクトなら同じ場所、未保存なら読み込み元の隣に <title>_mihiraki.miho。
    fn save_path(&self) -> Option<PathBuf> {
        if let Some(p) = &self.current_project {
            return Some(p.clone());
        }
        let dir = self.source_dir.as_ref()?;
        Some(dir.join(format!(
            "{}_mihiraki.miho",
            sanitize_file_name(self.title.as_ref())
        )))
    }

    /// 現在の本と表示状態を .miho に保存する。
    fn do_save(&mut self) {
        let view = ViewState {
            mode: match self.mode {
                ViewMode::Spread => "Spread".to_string(),
                ViewMode::AllSingle => "AllSingle".to_string(),
                ViewMode::CoverSingle => "CoverSingle".to_string(),
            },
            offset: self.offset,
            fit: match self.fit_mode {
                ImageFitMode::FitWindow => "FitWindow".to_string(),
                ImageFitMode::ActualSize => "ActualSize".to_string(),
                ImageFitMode::Zoom => "Zoom".to_string(),
            },
            basis: self.fit_basis,
            flip_spread: self.flip_spread,
            zoom_pct: self.zoom_pct,
        };
        let Some(path) = self.save_path() else {
            self.status = Some("保存先が決まりません（本を読み込んでください）".to_string());
            return;
        };
        match save_project(&self.book, Some(&view), &path) {
            Ok(()) => {
                self.current_project = Some(path.clone());
                self.status = Some(format!("保存しました: {}", path.display()));
            }
            Err(e) => self.status = Some(format!("保存に失敗: {e}")),
        }
    }

    /// ファイル選択用の OS ダイアログオプション（「参照…」）。
    fn files_prompt() -> PathPromptOptions {
        PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("開く")),
        }
    }

    /// フォルダ選択用の OS ダイアログオプション（「フォルダ参照…」）。
    /// Windows の IFileOpenDialog はファイルとフォルダを同一ダイアログで選べないため分ける。
    fn folders_prompt() -> PathPromptOptions {
        PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from("フォルダを開く")),
        }
    }

    /// 参照ボタン（ファイル / フォルダ）。OS のネイティブダイアログ（Windows: IFileOpenDialog）
    /// を開き、選ばれたパスをパス入力欄へ入れる（確定は「開く」/エンター）。
    /// ダイアログは非同期のため App::spawn + WeakEntity::update で反映する。
    fn start_path_browse(&mut self, options: PathPromptOptions, cx: &mut Context<SpreadWindow>) {
        let this = cx.entity().downgrade();
        App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
            let picked = match cx.update(|app| app.prompt_for_paths(options)) {
                Ok(rx) => match rx.await {
                    Ok(Ok(Some(mut paths))) => {
                        if !paths.is_empty() {
                            Some(paths.remove(0))
                        } else {
                            None
                        }
                    }
                    _ => None,
                },
                Err(_) => None,
            };
            let _ = this.update(&mut *cx, |this, cx| {
                if let Some(path) = picked {
                    this.path_input = path.to_string_lossy().into_owned();
                    // ダイアログ内のパス欄はアクティブのまま（Enter で即開ける）
                    this.path_input_active = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 開くパネルのパス入力に対するキー処理（アクティブ中のみ呼ばれる）。
    fn handle_path_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        cx.stop_propagation();
        match key {
            "escape" => {
                self.path_input.clear();
                self.path_input_active = false;
                self.open_panel = false;
            }
            "enter" => {
                self.path_input_active = false;
                let p = PathBuf::from(self.path_input.trim());
                if !p.as_os_str().is_empty() && self.open_path(&p) {
                    self.path_input.clear();
                    self.open_panel = false;
                }
            }
            "backspace" => {
                self.path_input.pop();
            }
            _ if ev.keystroke.modifiers.control && key == "v" => {
                // 貼り付け（日本語 IME 相当の入力は GPUI 0.2.2 に無いため、貼り付けで補う）
                if let Some(item) = cx.read_from_clipboard()
                    && let Some(text) = item.text()
                {
                    self.path_input.push_str(&text);
                }
            }
            _ if ev.keystroke.modifiers.control => {}
            _ => {
                if key.chars().count() == 1 && !ev.keystroke.modifiers.alt {
                    self.path_input.push_str(key);
                }
            }
        }
        cx.notify();
    }

    /// リサイズの数値直接入力（幅/高さ）のキー処理。
    /// 数字のみ受け付け、Enter で確定（1..=20000 にクランプ）・Esc でキャンセル。
    /// 編集中は他のキーバインドへ伝播しない（パス入力と同じ流儀）。
    fn handle_resize_edit_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        cx.stop_propagation();
        let Some((axis, text)) = &mut self.resize_edit else { return };
        // 上限 20000 は 5 桁（nudge_param のクランプと同一）
        const DIGIT_LIMIT: usize = 5;
        match key {
            "escape" => self.resize_edit = None,
            "enter" => {
                let value = text.trim().parse::<u32>().unwrap_or(1).clamp(1, 20000);
                let axis = *axis;
                self.resize_edit = None;
                match axis {
                    ResizeAxis::Width => self.params.resize_w = value,
                    ResizeAxis::Height => self.params.resize_h = value,
                }
            }
            "backspace" => {
                text.pop();
            }
            _ if ev.keystroke.modifiers.control && key == "v" => {
                // 貼り付け（数字以外は無視）
                if let Some(item) = cx.read_from_clipboard()
                    && let Some(clip) = item.text()
                {
                    for c in clip.chars() {
                        if c.is_ascii_digit() && text.chars().count() < DIGIT_LIMIT {
                            text.push(c);
                        }
                    }
                }
            }
            _ if ev.keystroke.modifiers.control || ev.keystroke.modifiers.alt => {}
            _ => {
                if key.chars().count() == 1
                    && key.chars().all(|c| c.is_ascii_digit())
                    && text.chars().count() < DIGIT_LIMIT
                {
                    text.push_str(key);
                }
            }
        }
        cx.notify();
    }

    /// いずれかのテキスト入力中（開くダイアログのパス / リサイズの数値）は
    /// キーバインドを無効化する（入力が優先）
    fn text_input_active(&self) -> bool {
        self.path_input_active || self.resize_edit.is_some()
    }

    // ---- アクションハンドラ ----
    // パス入力中はキーバインドを無効化する（入力が優先）

    fn next_page(&mut self, _: &NextPage, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        self.next();
        cx.notify();
    }

    fn prev_page(&mut self, _: &PrevPage, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        self.prev();
        cx.notify();
    }

    /// V キー: 表示レイアウトを 3 状態で循環する（見開き → 全単独 → 表紙のみ単独 → …）。
    fn toggle_view(&mut self, _: &ToggleView, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        let next = match self.mode {
            ViewMode::Spread => ViewMode::AllSingle,
            ViewMode::AllSingle => ViewMode::CoverSingle,
            ViewMode::CoverSingle => ViewMode::Spread,
        };
        self.apply_view_mode(next, cx);
    }

    fn toggle_single_page(&mut self, _: &ToggleSingle, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        self.toggle_single_selected();
        cx.notify();
    }

    fn toggle_fit_mode(&mut self, _: &ToggleFitMode, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        self.fit_mode = match self.fit_mode {
            ImageFitMode::FitWindow => {
                self.status = Some("表示: 原寸大（共通スケールなし）".to_string());
                ImageFitMode::ActualSize
            }
            ImageFitMode::ActualSize => {
                self.status = Some(format!("表示: 拡大（{}%）", self.zoom_pct));
                ImageFitMode::Zoom
            }
            ImageFitMode::Zoom => {
                self.status = Some("表示: ウインドウに合わせて縮小".to_string());
                ImageFitMode::FitWindow
            }
        };
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        cx.notify();
    }

    fn rotate_right(&mut self, _: &RotateRight, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        self.apply_scoped(EditOp::Rotate { quarter_turns: 1 });
        cx.notify();
    }

    fn rotate_left(&mut self, _: &RotateLeft, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        self.apply_scoped(EditOp::Rotate { quarter_turns: -1 });
        cx.notify();
    }

    fn open_book(&mut self, _: &OpenBook, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_processing() {
            return;
        }
        self.menu_open = None;
        self.open_panel = true;
        self.path_input_active = true;
        self.export_panel = false;
        cx.notify();
    }

    fn save_book(&mut self, _: &SaveBook, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_processing() {
            return;
        }
        self.menu_open = None;
        self.do_save();
        cx.notify();
    }

    fn export_book(&mut self, _: &ExportBook, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_processing() {
            return;
        }
        self.menu_open = None;
        self.export_panel = true;
        self.open_panel = false;
        self.path_input_active = false;
        cx.notify();
    }

    fn quit_app(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }

    fn undo_page(&mut self, _: &UndoPage, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        self.undo_visible();
        cx.notify();
    }

    fn redo_page(&mut self, _: &RedoPage, _: &mut Window, cx: &mut Context<Self>) {
        if self.text_input_active() || self.is_processing() {
            return;
        }
        self.redo_visible();
        cx.notify();
    }
}

/// 書き出し完了まで進捗の再描画を促す（do_export の続き。フォアグラウンドで動く）。
/// 進捗が変わったときだけ `notify` し、50ms ごとに完了を確認する。
async fn poll_export_progress(
    this: gpui::WeakEntity<SpreadWindow>,
    cx: &mut gpui::AsyncApp,
    path: PathBuf,
    progress: Arc<Mutex<ExportProgress>>,
    done_rx: mpsc::Receiver<Result<(), ExportError>>,
) {
    let mut last_seen = (0usize, 0usize);
    loop {
        match done_rx.try_recv() {
            Ok(result) => {
                let _ = this.update(&mut *cx, |this, cx| {
                    this.export_outcome = match result {
                        Ok(()) => ExportOutcome::Ok(path.display().to_string()),
                        Err(e) => ExportOutcome::Err(format!("書き出しに失敗: {e}")),
                    };
                    cx.notify();
                });
                break;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => break,
        }
        let current = {
            let p = progress.lock().unwrap();
            (p.done, p.total)
        };
        if current != last_seen {
            last_seen = current;
            if this
                .update(&mut *cx, |this, cx| {
                    if matches!(this.export_outcome, ExportOutcome::Running(_)) {
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
        }
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
}

/// サイズ見積りの完了まで進捗の再描画を促す（do_estimate_export の続き）。
/// 進捗が変わったときだけ `notify` し、50ms ごとに完了を確認する。
async fn poll_estimate_progress(
    this: gpui::WeakEntity<SpreadWindow>,
    cx: &mut gpui::AsyncApp,
    progress: Arc<Mutex<ExportProgress>>,
    done_rx: mpsc::Receiver<Result<usize, ExportError>>,
) {
    let mut last_seen = (0usize, 0usize);
    loop {
        match done_rx.try_recv() {
            Ok(result) => {
                let _ = this.update(&mut *cx, |this, cx| {
                    this.estimate_outcome = match result {
                        Ok(bytes) => EstimateOutcome::Ok(bytes),
                        Err(e) => EstimateOutcome::Err(format!("見積りに失敗: {e}")),
                    };
                    cx.notify();
                });
                break;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => break,
        }
        let current = {
            let p = progress.lock().unwrap();
            (p.done, p.total)
        };
        if current != last_seen {
            last_seen = current;
            if this
                .update(&mut *cx, |this, cx| {
                    if matches!(this.estimate_outcome, EstimateOutcome::Running(_)) {
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
        }
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
}

/// 凍結計算の完了待ちと適用（do_freeze の続き）。
/// 完了したらメインスレッドでページへ適用する（source/bytes/history の移動のみ・高速）。
/// スナップショット取得後に編集されたページ（revision 不一致）は上書きを避けてスキップする。
async fn poll_freeze_apply(
    this: gpui::WeakEntity<SpreadWindow>,
    cx: &mut gpui::AsyncApp,
    revisions: Vec<u64>,
    progress: Arc<Mutex<ExportProgress>>,
    done_rx: mpsc::Receiver<Result<Vec<FreezeResult>, ExportError>>,
) {
    let mut last_seen = (0usize, 0usize);
    loop {
        match done_rx.try_recv() {
            Ok(Ok(results)) => {
                let _ = this.update(&mut *cx, |this, cx| {
                    let mut applied = 0;
                    let mut skipped = 0;
                    let mut applied_pages: Vec<usize> = Vec::new();
                    for r in results {
                        let Some(&page_rev) = revisions.get(r.index) else { continue };
                        let Some(id) = this.page_at(r.index) else { continue };
                        if this.book.pages().get(r.index).map(|p| p.revision()) != Some(page_rev) {
                            skipped += 1;
                            continue;
                        }
                        if this
                            .book
                            .page_mut(id)
                            .is_some_and(|p| p.freeze_with(r.source, Some(r.bytes)))
                        {
                            applied += 1;
                            applied_pages.push(r.index);
                        }
                    }
                    if applied > 0 {
                        // 焼き込みで source が差し替わり revision が巻き戻るため表示キャッシュを全消しする
                        this.images.clear();
                        this.render_dims.clear();
                        this.thumbs.clear();
                    }
                    let mut msg = if applied > 0 {
                        format!("{} を凍結", page_list_label(&applied_pages))
                    } else {
                        format!("{} ページを凍結", applied)
                    };
                    if skipped > 0 {
                        msg.push_str(&format!("（{} ページは編集されたためスキップ）", skipped));
                    }
                    if applied == 0 {
                        msg = "焼き込む履歴がありません".to_string();
                    }
                    this.freeze_state = FreezeState::Done(msg);
                    cx.notify();
                });
                // ページ一覧の凍結マーク（🔒・琥珀背景）を確実に描き直す
                let _ = cx.refresh();
                break;
            }
            Ok(Err(e)) => {
                let _ = this.update(&mut *cx, |this, cx| {
                    this.freeze_state = FreezeState::Err(format!("凍結に失敗: {e}"));
                    cx.notify();
                });
                break;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => break,
        }
        let current = {
            let p = progress.lock().unwrap();
            (p.done, p.total)
        };
        if current != last_seen {
            last_seen = current;
            if this
                .update(&mut *cx, |this, cx| {
                    if matches!(this.freeze_state, FreezeState::Running(_)) {
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
        }
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
}

/// 縦位置整列の直線検出の完了待ちと適用（apply_align_checked の続き）。
/// 検出結果から ops を組み立ててチャンク適用する。スナップショット取得後に編集された
/// ページ（revision 不一致）は上書きを避けてスキップする。
async fn poll_align_detect(
    this: gpui::WeakEntity<SpreadWindow>,
    cx: &mut gpui::AsyncApp,
    revisions: Vec<u64>,
    targets: Vec<usize>,
    progress: Arc<Mutex<ExportProgress>>,
    done_rx: mpsc::Receiver<Vec<(usize, f32)>>,
) {
    let mut last_seen = (0usize, 0usize);
    loop {
        match done_rx.try_recv() {
            Ok(shifts) => {
                let _ = this.update(&mut *cx, |this, cx| {
                    this.align_detect = None;
                    let mut ops = Vec::new();
                    let mut edited = 0;
                    let mut frozen = 0;
                    for (index, dy) in &shifts {
                        let Some(&page_rev) = revisions.get(*index) else { continue };
                        let Some(id) = this.page_at(*index) else { continue };
                        if this.book.pages().get(*index).map(|p| p.revision()) != Some(page_rev) {
                            edited += 1;
                            continue;
                        }
                        // 検出中に凍結されたページは対象外（ロック）
                        if this.book.pages().get(*index).is_some_and(|p| p.is_frozen()) {
                            frozen += 1;
                            continue;
                        }
                        ops.push((id, EditOp::AlignShift { dy: *dy }));
                    }
                    // 検出できなかった・すでに揃っているページ（検出ジョブの結果に含まれない）
                    let undetected = targets.len().saturating_sub(shifts.len());
                    if ops.is_empty() {
                        this.status = Some(if frozen > 0 {
                            format!("整列できるページがありません（凍結 {frozen} ページはロックのためスキップ）")
                        } else if undetected > 0 {
                            format!(
                                "整列できるページがありません（{undetected} ページは直線が検出できないかすでに揃っています）"
                            )
                        } else {
                            "チェックしたページはすでに基準線に揃っています".to_string()
                        });
                        cx.notify();
                        return;
                    }
                    let n = ops.len();
                    let mut done_message = format!("チェック {n} ページ・縦整列を適用");
                    if frozen > 0 {
                        done_message.push_str(&format!(
                            "（凍結 {frozen} ページはロックのためスキップ）"
                        ));
                    }
                    if undetected > 0 {
                        done_message.push_str(&format!(
                            "（{undetected} ページは直線が検出できないかすでに揃っておりスキップ）"
                        ));
                    }
                    if edited > 0 {
                        done_message.push_str(&format!("（{edited} ページは編集されたためスキップ）"));
                    }
                    this.start_batch(cx, "縦整列", ops, done_message);
                });
                break;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                let _ = this.update(&mut *cx, |this, cx| {
                    this.align_detect = None;
                    cx.notify();
                });
                break;
            }
        }
        let current = {
            let p = progress.lock().unwrap();
            (p.done, p.total)
        };
        if current != last_seen {
            last_seen = current;
            if this
                .update(&mut *cx, |this, cx| {
                    if this.align_detect.is_some() {
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
        }
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
}

/// 湾曲補正: チェック一括適用の曲線検出ジョブ完了後、revision が一致したページだけ
/// WarpV op を組み立てて start_batch で適用する（検出中に編集・凍結されたページはスキップ）。
async fn poll_warp_detect(
    this: gpui::WeakEntity<SpreadWindow>,
    cx: &mut gpui::AsyncApp,
    revisions: Vec<u64>,
    targets: Vec<usize>,
    progress: Arc<Mutex<ExportProgress>>,
    done_rx: mpsc::Receiver<Vec<(usize, Vec<f32>)>>,
) {
    let mut last_seen = (0usize, 0usize);
    loop {
        match done_rx.try_recv() {
            Ok(shifts) => {
                let _ = this.update(&mut *cx, |this, cx| {
                    this.warp_detect = None;
                    let mut ops = Vec::new();
                    let mut edited = 0;
                    let mut frozen = 0;
                    for (index, dy) in &shifts {
                        let Some(&page_rev) = revisions.get(*index) else { continue };
                        let Some(id) = this.page_at(*index) else { continue };
                        if this.book.pages().get(*index).map(|p| p.revision()) != Some(page_rev) {
                            edited += 1;
                            continue;
                        }
                        // 検出中に凍結されたページは対象外（ロック）
                        if this.book.pages().get(*index).is_some_and(|p| p.is_frozen()) {
                            frozen += 1;
                            continue;
                        }
                        ops.push((id, EditOp::WarpV { dy: dy.clone() }));
                    }
                    // 検出できなかった・すでに水平なページ（検出ジョブの結果に含まれない）
                    let undetected = targets.len().saturating_sub(shifts.len());
                    if ops.is_empty() {
                        this.status = Some(if frozen > 0 {
                            format!("補正できるページがありません（凍結 {frozen} ページはロックのためスキップ）")
                        } else if undetected > 0 {
                            format!(
                                "補正できるページがありません（{undetected} ページは曲線が検出できないかすでに水平です）"
                            )
                        } else {
                            "チェックしたページはすでに水平です".to_string()
                        });
                        cx.notify();
                        return;
                    }
                    let n = ops.len();
                    let mut done_message = format!("チェック {n} ページ・湾曲補正を適用");
                    if frozen > 0 {
                        done_message.push_str(&format!(
                            "（凍結 {frozen} ページはロックのためスキップ）"
                        ));
                    }
                    if undetected > 0 {
                        done_message.push_str(&format!(
                            "（{undetected} ページは曲線が検出できないかすでに水平でスキップ）"
                        ));
                    }
                    if edited > 0 {
                        done_message.push_str(&format!("（{edited} ページは編集されたためスキップ）"));
                    }
                    this.start_batch(cx, "湾曲補正", ops, done_message);
                });
                break;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                let _ = this.update(&mut *cx, |this, cx| {
                    this.warp_detect = None;
                    cx.notify();
                });
                break;
            }
        }
        let current = {
            let p = progress.lock().unwrap();
            (p.done, p.total)
        };
        if current != last_seen {
            last_seen = current;
            if this
                .update(&mut *cx, |this, cx| {
                    if this.warp_detect.is_some() {
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
        }
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
}
const BATCH_CHUNK: usize = 4;

async fn poll_batch_apply(this: gpui::WeakEntity<SpreadWindow>, cx: &mut gpui::AsyncApp) {
    loop {
        let finished = this
            .update(&mut *cx, |this, cx| {
                let Some(job) = this.batch.as_mut() else { return true };
                let end = (job.next + BATCH_CHUNK).min(job.ops.len());
                for (id, op) in job.ops[job.next..end].iter() {
                    if this.book.apply_op(*id, op.clone()) {
                        job.applied += 1;
                    }
                    // サイズが変わり得る操作（crop 等）のため、適用ページの寸法キャッシュを破棄
                    // （次フレームで render キャッシュから安価に再取得される）
                    this.render_dims.remove(id);
                }
                job.next = end;
                if job.next < job.ops.len() {
                    cx.notify();
                    return false;
                }
                let done_message = std::mem::take(&mut job.done_message);
                this.batch = None;
                this.status = Some(done_message);
                cx.notify();
                true
            })
            .unwrap_or(true);
        if finished {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(40))
            .await;
    }
}

const SPLIT_CHUNK: usize = 2;

/// 一括分割のチャンクループ。対象 index は降順（後ろから）なので、分割で増えた
/// ページが手前の未分割 index をずらさない。各ページは `split_page_remap` で
/// index 依存状態（fit_basis / selected / checked）も同時に正しく保たれる。
async fn poll_split_apply(this: gpui::WeakEntity<SpreadWindow>, cx: &mut gpui::AsyncApp) {
    loop {
        let finished = this
            .update(&mut *cx, |this, cx| this.split_batch_step(cx))
            .unwrap_or(true);
        if finished {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(40))
            .await;
    }
}

impl Focusable for SpreadWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SpreadWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.page_count();

        // ヘッダー右側: ページ情報（表示スロットの実ページ番号）
        let page_info = if count == 0 {
            SharedString::from("—")
        } else {
            let slot = self.current_slot();
            if slot.len() == 2 {
                // 表示順（左右反転時は降順）に関わらず書籍順で表示する
                let (a, b) = (slot[0].min(slot[1]), slot[0].max(slot[1]));
                SharedString::from(format!("pp. {}–{} / {}", a + 1, b + 1, count))
            } else {
                SharedString::from(format!("p. {} / {}", slot[0] + 1, count))
            }
        };

        div()
            .size_full()
            .bg(rgb(BG_WINDOW))
            .relative()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle(cx))
            // メニュー・コンテキストメニューの外側クリックで閉じる
            // （メニュー項目・ツールボタンは伝播を止めるので届かない）
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _ev, _w, cx| {
                if this.menu_open.is_some() {
                    this.menu_open = None;
                    cx.notify();
                }
                if this.ctx_menu.is_some() {
                    this.ctx_menu = None;
                    cx.notify();
                }
                if this.region_ctx.is_some() {
                    this.region_ctx = None;
                    cx.notify();
                }
            }))
            // ページ並べ替えドラッグがドロップされずに終わった（キャンセル）場合の後始末。
            // バブルの末尾なのでドロップ成功時は on_drop 側で既に状態がクリア済み
            // （伝播が止まる）で、ここには来ない。
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _ev, _w, cx| {
                if (this.drag_from.is_some() || this.drop_at.is_some()) && cx.has_active_drag() {
                    this.drag_from = None;
                    this.drop_at = None;
                    this.page_drag_pos = None;
                    this.page_drag_bounds = None;
                    cx.notify();
                }
            }))
            .on_action(cx.listener(Self::open_book))
            .on_action(cx.listener(Self::save_book))
            .on_action(cx.listener(Self::export_book))
            .on_action(cx.listener(Self::quit_app))
            .on_action(cx.listener(Self::next_page))
            .on_action(cx.listener(Self::prev_page))
            .on_action(cx.listener(Self::toggle_view))
            .on_action(cx.listener(Self::rotate_right))
            .on_action(cx.listener(Self::rotate_left))
            .on_action(cx.listener(Self::undo_page))
            .on_action(cx.listener(Self::redo_page))
            .on_action(cx.listener(Self::toggle_single_page))
            .on_action(cx.listener(Self::toggle_fit_mode))
            // Explorer からのドラッグ&ドロップ（ディレクトリ・画像・.cbz/.epub/.miho）を開く
            .on_drop::<Vec<PathBuf>>(cx.listener(|this, paths: &Vec<PathBuf>, _w, cx| {
                if let Some(first) = paths.first() && this.open_path(first) {
                    this.open_panel = false;
                    this.path_input_active = false;
                }
                cx.notify();
            }))
            // 開くダイアログのパス入力（ダイアログ表示中のみ処理、キーバインドへの伝播も止める）
            .on_key_down(cx.listener(|this, ev, _w, cx| {
                // 処理中はキー操作を一切受け付けない（ダイアログの状態も固定する）
                if this.is_processing() {
                    return;
                }
                if this.resize_edit.is_some() {
                    this.handle_resize_edit_key(ev, cx);
                } else if this.path_input_active || this.open_panel {
                    this.handle_path_key(ev, cx);
                } else if ev.keystroke.key.as_str() == "escape" {
                    // Esc は手前から: 領域メニュー → コンテキストメニュー → メニュー → ヘルプ → 書き出し
                    if this.region_ctx.is_some() {
                        this.region_ctx = None;
                        cx.stop_propagation();
                        cx.notify();
                    } else if this.ctx_menu.is_some() {
                        this.ctx_menu = None;
                        cx.stop_propagation();
                        cx.notify();
                    } else if this.menu_open.is_some() {
                        this.menu_open = None;
                        cx.stop_propagation();
                        cx.notify();
                    } else if this.help_panel {
                        this.help_panel = false;
                        cx.stop_propagation();
                        cx.notify();
                    } else if this.export_panel {
                        this.export_panel = false;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }
            }))
            .child(header(self.title.clone(), page_info))
            .child(menu_bar(self, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(canvas(self, window, cx))
                    .child(side_panel(self, cx)),
            )
            .child(toolbar(self, cx))
            .child(footer())
            // モーダル（開く / 書き出し）は最前面。通常時は空要素で描画コストを抑える。
            // 処理中（一括適用・凍結・書き出し）は全面スクリムで操作を遮断する。
            .child(if self.open_panel {
                open_dialog(self, cx).into_any_element()
            } else if self.export_panel {
                export_dialog(self, cx).into_any_element()
            } else if self.help_panel {
                help_dialog(cx).into_any_element()
            } else if self.is_processing() {
                busy_scrim(self, cx).into_any_element()
            } else {
                div().into_any_element()
            })
            // ページ一覧の右クリック コンテキストメニュー（カーソル位置に開く）
            .child(if let Some(m) = &self.ctx_menu {
                deferred(anchored().position(m.pos).child(ctx_menu_panel(self, cx))).into_any_element()
            } else {
                div().into_any_element()
            })
            // 領域（地色統一・陰影除去）の右クリック コンテキストメニュー（この領域を削除）
            .child(if let Some(m) = &self.region_ctx {
                deferred(anchored().position(m.pos).child(region_menu_panel(self, m.region, cx))).into_any_element()
            } else {
                div().into_any_element()
            })
    }
}

/// 右パネル用の表示セクション: モード切替（見開き / 全単独 / 表紙のみ単独）+ 左右反転。
/// ヘッダーから移設（2026-12-11 ユーザー指示「ページ一覧の側に配置すべき」）。選択中は
/// アクセント色でハイライトする。モードボタンはパネル幅（184px）に収めるため padding を詰める。
fn view_mode_section(mode: ViewMode, flip: bool, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let mode_btn = |id: &'static str,
                    label: &'static str,
                    active: bool,
                    target: ViewMode,
                    cx: &mut Context<SpreadWindow>| {
        div()
            .id(id)
            .flex()
            .items_center()
            .h(px(22.0))
            .px_1()
            .rounded_sm()
            .bg(rgb(if active { ACCENT } else { BG_CANVAS }))
            .text_xs()
            .text_color(rgb(FG))
            .on_click(cx.listener(move |this, _ev, _w, cx| {
                this.apply_view_mode(target, cx);
            }))
            .child(label)
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .px_2()
        .pb_2()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(mode_btn(
                    "mode-spread",
                    "見開き",
                    mode == ViewMode::Spread,
                    ViewMode::Spread,
                    cx,
                ))
                .child(mode_btn(
                    "mode-all-single",
                    "全単独",
                    mode == ViewMode::AllSingle,
                    ViewMode::AllSingle,
                    cx,
                ))
                .child(mode_btn(
                    "mode-cover-single",
                    "表紙のみ",
                    mode == ViewMode::CoverSingle,
                    ViewMode::CoverSingle,
                    cx,
                )),
        )
        .child(tool_button("flip-spread", "左右反転", flip, cx, |this, _ev, _w, cx| {
            // 表示位置だけを入れ替える（本のページ順は変えない）。現在ページを保持する
            let anchor = this.current_slot().first().copied().unwrap_or(0);
            this.flip_spread = !this.flip_spread;
            this.offset = this.slot_index_of(anchor);
            this.status = Some(if this.flip_spread {
                "表示: 見開きの左右を反転（右側に先のページ）".to_string()
            } else {
                "表示: 見開きの左右反転を解除".to_string()
            });
            cx.notify();
        }))
}

/// 上バー: タイトル（長いときは省略記号で切れる）| ページ情報。
/// 開く / 保存 / 書き出しはファイルメニュー（Ctrl+O/S/E）から（2026-12-12 統合でボタン削除）。
fn header(
    title: SharedString,
    page_info: SharedString,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(44.0))
        .px_4()
        .bg(rgb(BG_PANEL))
        .border_b_1()
        .border_color(rgb(0x000000))
        // 左グループは flex_1 + min_w_0 にしてタイトル長・窓幅の大小でも縮み、
        // タイトルは省略記号（…）で切れる（右側のページ情報とかぶらない）
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_base()
                        .text_color(rgb(FG))
                        .truncate()
                        .child(title),
                )
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("スキャン本 見開きエディタ")),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(div().text_sm().text_color(rgb(ACCENT)).child(page_info)),
        )
}

/// メニューバー: ファイル / 編集 / 表示 / ヘルプ。
/// クリックでドロップダウンを開閉し、開いている間はホバーで隣のメニューへ切り替わる。
/// 外クリック（ルートの on_mouse_down）・Esc・項目実行で閉じる。
fn menu_bar(this: &SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .h(px(MENU_H))
        .px_2()
        .bg(rgb(BG_PANEL))
        .border_b_1()
        .border_color(rgb(0x000000));
    for (menu, id, label) in [
        (MenuId::File, "menu-file", "ファイル"),
        (MenuId::Edit, "menu-edit", "編集"),
        (MenuId::View, "menu-view", "表示"),
        (MenuId::Help, "menu-help", "ヘルプ"),
    ] {
        let open = this.menu_open == Some(menu);
        // ボタンの背景は透明（外枠の箱が上の罫線とかぶらない）。開閉は文字色（FG/FG_DIM）で示す。
        let mut title = div()
            .id(id)
            .relative()
            .h(px(MENU_H))
            .flex()
            .items_center()
            .px_2()
            .text_xs()
            .text_color(rgb(if open { FG } else { FG_DIM }))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _ev, _w, cx| {
                cx.stop_propagation();
                this.menu_open = if this.menu_open == Some(menu) { None } else { Some(menu) };
                cx.notify();
            }))
            .on_mouse_move(cx.listener(move |this, _ev, _w, cx| {
                if this.menu_open.is_some() && this.menu_open != Some(menu) {
                    this.menu_open = Some(menu);
                    cx.notify();
                }
            }))
            .child(label);
        if open {
            // ドロップダウンはタイトル上端・左端に置いた 0×0 の絶対配置アンカーから
            // MENU_H（= ボタン高さ）だけ下へ張り出す。タイトルの items_center などの
            // フレックス整列の影響を受けないため、ボタンのすぐ下に確定する。
            // deferred で最前面、anchored で画面端に収める。
            title = title.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(0.0))
                    .h(px(0.0))
                    .child(deferred(
                        anchored()
                            .offset(Point::new(px(0.0), px(MENU_H)))
                            .child(menu_panel(menu, this, cx)),
                    )),
            );
        }
        row = row.child(title);
    }
    row
}

/// ドロップダウン本体。項目は menu_item（実行後にメニューを閉じる）。
fn menu_panel(
    menu: MenuId,
    this: &SpreadWindow,
    cx: &mut Context<SpreadWindow>,
) -> impl IntoElement {
    let mut panel = div()
        .occlude()
        .flex()
        .flex_col()
        .min_w(px(240.0))
        .py_1()
        .rounded_sm()
        .bg(rgb(BG_PANEL))
        .border_1()
        .border_color(rgb(0x000000))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation());
    match menu {
        MenuId::File => {
            panel = panel
                .child(menu_item("mi-open", "開く…", "Ctrl+O", cx, |this, _w, cx| {
                    this.open_panel = true;
                    this.path_input_active = true;
                    this.export_panel = false;
                    cx.notify();
                }))
                .child(menu_item("mi-save", "保存", "Ctrl+S", cx, |this, _w, cx| {
                    this.do_save();
                    cx.notify();
                }))
                .child(menu_item("mi-export", "書き出し…", "Ctrl+E", cx, |this, _w, cx| {
                    this.export_panel = true;
                    this.open_panel = false;
                    this.path_input_active = false;
                    cx.notify();
                }))
                .child(menu_separator())
                .child(menu_item("mi-quit", "終了", "Ctrl+Q", cx, |_this, _w, cx| {
                    cx.quit();
                }));
        }
        MenuId::Edit => {
            panel = panel
                .child(menu_item("mi-undo", "元に戻す", "U", cx, |this, w, cx| {
                    this.undo_page(&UndoPage, w, cx);
                }))
                .child(menu_item("mi-redo", "やり直し", "Shift+U", cx, |this, w, cx| {
                    this.redo_page(&RedoPage, w, cx);
                }));
        }
        MenuId::View => {
            let single_label = match this
                .selected
                .and_then(|i| this.page_at(i))
                .and_then(|id| this.book.page(id))
            {
                Some(page) if page.is_single_display() => "見開きに戻す",
                _ => "単独表示",
            };
            let fit_label = match this.fit_mode {
                ImageFitMode::FitWindow => "フィット: ウィンドウ".to_string(),
                ImageFitMode::ActualSize => "フィット: 原寸大".to_string(),
                ImageFitMode::Zoom => format!("フィット: 拡大（{}%）", this.zoom_pct),
            };
            panel = panel
                .child(menu_item("mi-single", single_label, "S", cx, |this, w, cx| {
                    this.toggle_single_page(&ToggleSingle, w, cx);
                }))
                .child(menu_item("mi-fit", fit_label, "F", cx, |this, w, cx| {
                    this.toggle_fit_mode(&ToggleFitMode, w, cx);
                }))
                .child(menu_item("mi-viewmode", "表示モード切替", "V", cx, |this, w, cx| {
                    this.toggle_view(&ToggleView, w, cx);
                }))
                .child(menu_item("mi-fullscreen", "全画面", "", cx, |_this, w, _cx| {
                    w.toggle_fullscreen();
                }));
        }
        MenuId::Help => {
            panel = panel.child(menu_item("mi-keys", "ショートカット一覧", "", cx, |this, _w, cx| {
                this.help_panel = true;
                cx.notify();
            }));
        }
    }
    panel
}

/// メニュー項目: 左にラベル・右にショートカット表記。クリックでメニューを閉じてから実行する。
fn menu_item(
    id: &'static str,
    label: impl Into<SharedString>,
    shortcut: &'static str,
    cx: &mut Context<SpreadWindow>,
    f: impl Fn(&mut SpreadWindow, &mut Window, &mut Context<SpreadWindow>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_4()
        .h(px(26.0))
        .px_3()
        .text_xs()
        .text_color(rgb(FG))
        .hover(|s| s.bg(rgb(BG_CANVAS)))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _ev, w, cx| {
            this.menu_open = None;
            f(this, w, cx);
            cx.notify();
        }))
        .child(label.into())
        .child(div().text_color(rgb(FG_DIM)).child(shortcut))
}

fn menu_separator() -> impl IntoElement {
    div().h(px(1.0)).my_1().mx_2().bg(rgb(0x000000))
}

/// ページ一覧の右クリック コンテキストメニュー（基準設定 / 前後・先頭・末尾移動 / 凍結・凍結を戻す / 複製 / 削除）。
/// `deferred(anchored().position(カーソル位置))` で開く。「凍結」は編集履歴があるページだけ、
/// 「凍結を戻す」は凍結済みページだけに出る。チェックしたページがあるときは
/// 「チェックした N ページを凍結 / の凍結を戻す」（一括）も出す。
fn ctx_menu_panel(this: &SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let page = this.ctx_menu.map(|m| m.page).unwrap_or(0);
    let is_basis = this.fit_basis == Some(page);
    let can_freeze = this
        .book
        .pages()
        .get(page)
        .is_some_and(|p| p.can_freeze() && !p.is_frozen());
    let can_unfreeze = this.book.pages().get(page).is_some_and(|p| p.can_unfreeze());
    // チェックしたページの一括凍結 / 凍結を戻す（普段は適用範囲だが、まとめて確定したいとき用）
    let checked = this.checked_indices();
    let checked_freezable = checked
        .iter()
        .filter(|&&i| {
            this.book
                .pages()
                .get(i)
                .is_some_and(|p| p.can_freeze() && !p.is_frozen())
        })
        .count();
    let checked_frozen = checked
        .iter()
        .filter(|&&i| this.book.pages().get(i).is_some_and(|p| p.can_unfreeze()))
        .count();
    let mut items: Vec<AnyElement> = Vec::new();
    items.push(
        menu_item(
            "ctx-basis",
            if is_basis { "このページを基準（解除）" } else { "このページを基準" },
            "",
            cx,
            move |this, _w, cx| {
                this.do_set_basis(page, cx);
            },
        )
        .into_any_element(),
    );
    // 前後・先頭・末尾への移動（ドラッグ&ドロップの代替。メニューで確実に移動できる）
    if page > 0 {
        items.push(
            menu_item("ctx-move-first", "先頭へ移動", "", cx, move |this, _w, cx| {
                this.ctx_menu = None;
                this.do_reorder(page, 0, cx);
            })
            .into_any_element(),
        );
        items.push(
            menu_item("ctx-move-prev", "1 つ前へ移動", "", cx, move |this, _w, cx| {
                this.ctx_menu = None;
                this.do_reorder(page, page - 1, cx);
            })
            .into_any_element(),
        );
    }
    if page + 1 < this.page_count() {
        items.push(
            menu_item("ctx-move-next", "1 つ後ろへ移動", "", cx, move |this, _w, cx| {
                this.ctx_menu = None;
                this.do_reorder(page, page + 2, cx);
            })
            .into_any_element(),
        );
        items.push(
            menu_item("ctx-move-last", "末尾へ移動", "", cx, move |this, _w, cx| {
                this.ctx_menu = None;
                let n = this.page_count();
                this.do_reorder(page, n, cx);
            })
            .into_any_element(),
        );
    }
    if can_unfreeze {
        items.push(menu_separator().into_any_element());
        items.push(
            menu_item("ctx-unfreeze", format!("凍結を戻す（p.{}）", page + 1), "", cx, move |this, _w, cx| {
                this.unfreeze_one(page, cx);
            })
            .into_any_element(),
        );
    } else if can_freeze {
        items.push(menu_separator().into_any_element());
        items.push(
            menu_item("ctx-freeze", format!("凍結（p.{}）", page + 1), "", cx, move |this, _w, cx| {
                this.freeze_one(page, cx);
            })
            .into_any_element(),
        );
    }
    // チェックしたページをまとめて凍結 / 凍結を戻す
    if checked_freezable > 0 || checked_frozen > 0 {
        items.push(menu_separator().into_any_element());
    }
    if checked_freezable > 0 {
        items.push(
            menu_item(
                "ctx-freeze-checked",
                format!("チェックした {checked_freezable} ページを凍結"),
                "",
                cx,
                move |this, _w, cx| {
                    this.ctx_menu = None;
                    let targets = this.checked_indices();
                    this.do_freeze_targets(targets, cx);
                },
            )
            .into_any_element(),
        );
    }
    if checked_frozen > 0 {
        items.push(
            menu_item(
                "ctx-unfreeze-checked",
                format!("チェックした {checked_frozen} ページの凍結を戻す"),
                "",
                cx,
                move |this, _w, cx| {
                    this.ctx_menu = None;
                    let targets = this.checked_indices();
                    this.do_unfreeze_targets(targets, cx);
                },
            )
            .into_any_element(),
        );
    }
    items.push(menu_separator().into_any_element());
    items.push(
        menu_item("ctx-dup", format!("複製（p.{}）", page + 1), "", cx, move |this, _w, cx| {
            this.do_duplicate(page, cx);
        })
        .into_any_element(),
    );
    items.push(
        menu_item("ctx-del", "削除", "", cx, move |this, _w, cx| {
            this.do_delete(page, cx);
        })
        .into_any_element(),
    );
    let mut panel = div()
        .occlude()
        .flex()
        .flex_col()
        .min_w(px(180.0))
        .py_1()
        .rounded_sm()
        .bg(rgb(BG_PANEL))
        .border_1()
        .border_color(rgb(0x000000))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation());
    for item in items {
        panel = panel.child(item);
    }
    panel
}

/// 領域（地色統一・陰影除去）の右クリック コンテキストメニュー（この領域を削除）。
/// `deferred(anchored().position(カーソル位置))` で開く。
fn region_menu_panel(this: &SpreadWindow, region: usize, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let region_label = match this.tool {
        Tool::ShadowRemove => "陰影範囲",
        _ => "地色範囲",
    };
    let mut items: Vec<AnyElement> = Vec::new();
    items.push(
        menu_item(
            "rg-delete",
            format!("{} #{} を削除", region_label, region + 1),
            "",
            cx,
            move |this, _w, cx| {
                this.region_ctx = None;
                this.delete_region(region, cx);
            },
        )
        .into_any_element(),
    );
    let mut panel = div()
        .occlude()
        .flex()
        .flex_col()
        .min_w(px(180.0))
        .py_1()
        .rounded_sm()
        .bg(rgb(BG_PANEL))
        .border_1()
        .border_color(rgb(0x000000))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation());
    for item in items {
        panel = panel.child(item);
    }
    panel
}

/// ヘルプ: ショートカット一覧（モーダル）。パネル外クリック・Esc・✕ で閉じる。
fn help_dialog(cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let keys: &[(&str, &str)] = &[
        ("ページ送り / 戻し", "→・PageDown・Space / ←・PageUp"),
        ("開く / 保存 / 書き出し", "Ctrl+O / Ctrl+S / Ctrl+E"),
        ("元に戻す / やり直し", "U / Shift+U"),
        ("単独表示（選択ページ）", "S"),
        ("フィット/原寸/拡大切替", "F"),
        ("表示モード切替", "V"),
        ("右回転 / 左回転", "R / L"),
        ("終了", "Ctrl+Q"),
        ("メニュー・ダイアログを閉じる", "Esc"),
    ];
    let mut panel = div()
        .id("help-dialog")
        .occlude()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .w(px(480.0))
        .rounded_sm()
        .bg(rgb(BG_PANEL))
        .border_1()
        .border_color(rgb(0x000000))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(div().text_sm().text_color(rgb(FG)).child("ショートカット一覧"))
                .child(tool_button("help-cancel", "✕", false, cx, |this, _ev, _w, cx| {
                    this.help_panel = false;
                    cx.notify();
                })),
        );
    for (label, key) in keys {
        panel = panel.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_4()
                .h(px(24.0))
                .text_xs()
                .child(div().text_color(rgb(FG)).child(*label))
                .child(div().text_color(rgb(FG_DIM)).child(*key)),
        );
    }
    panel = panel.child(
        div()
            .pt_1()
            .text_xs()
            .text_color(rgb(FG_DIM))
            .child("ツール切替・ページめくり・ドラッグ操作はマウスで行います"),
    );
    div()
        .id("help-scrim")
        .occlude()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000099))
        .on_mouse_down(MouseButton::Left, cx.listener(|this, _ev, _w, cx| {
            this.help_panel = false;
            cx.notify();
        }))
        .child(panel)
}

/// 中央: ページ表示領域（見開き 2 枚 or 単ページ 1 枚、各ページに番号バッジ）。
/// クリック/ドラッグは選択中ツールに応じて処理する（トリミング・スポット除去）。
/// OS からのドラッグ中はドロップヒントを重ねる。
fn canvas(
    this: &mut SpreadWindow,
    window: &mut Window,
    cx: &mut Context<SpreadWindow>,
) -> impl IntoElement {
    let count = this.page_count();
    if count == 0 {
        return div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(FG_DIM))
                    .text_center()
                    .child("画像ファイルまたはディレクトリを引数で指定してください\n例: mihiraki.exe C:\\books\\manga\\"),
            )
            .into_any_element();
    }

    // タイル矩形は canvas_tiles と同一の計算（描画とマウス変換が一致する）
    let tiles = this.canvas_tiles(window);
    // ツール・トリミング枠・処理状態に応じたマウスカーソル
    let canvas_cursor = this.canvas_cursor(window);

    let mut row = div()
        .relative()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .cursor(canvas_cursor)
        .on_mouse_down(MouseButton::Left, cx.listener(SpreadWindow::canvas_mouse_down))
        .on_mouse_down(MouseButton::Right, cx.listener(SpreadWindow::canvas_right_down))
        .on_mouse_up(MouseButton::Left, cx.listener(SpreadWindow::canvas_mouse_up))
        .on_mouse_move(cx.listener(SpreadWindow::canvas_mouse_move))
        .on_scroll_wheel(cx.listener(SpreadWindow::canvas_scroll_wheel));
    for (index, rect) in &tiles {
        let Some(id) = this.page_at(*index) else { continue };
        let Some(image) = this.page_image(id) else { continue };
        row = row.child(page_tile(rect.clone(), image));
        // ページ番号は画像の外側（タイルの直下）に表示する
        row = row.child(page_number_badge(*index + 1, *rect));
    }

    // 隙間処理: ドラッグ中は半透明矩形、確定後は緑の閉じた輪郭（ページごとの帯）で表示する
    if this.tool == Tool::GapFill {
        if let Some(drag) = &this.drag {
            row = row.child(crop_overlay(drag));
        }
        if let Some(g) = &this.gap_bands {
            for band in &g.bands {
                if let Some((_, rect)) = tiles.iter().find(|(i, _)| *i == band.page) {
                    let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
                    let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
                    let pts = vec![
                        (rx + band.x0 * rw, ry + band.y0 * rh),
                        (rx + band.x1 * rw, ry + band.y0 * rh),
                        (rx + band.x1 * rw, ry + band.y1 * rh),
                        (rx + band.x0 * rw, ry + band.y1 * rh),
                    ];
                    row = row.child(poly_vertex_dots(&pts, COLOR_OK, 4.0, true));
                }
            }
        }
    }

    // デスキュー: 直線指定モードのドラッグ中は半透明矩形、検出後は検出直線を緑で描画する
    if this.tool == Tool::Deskew && this.deskew_mode == DeskewMode::LineRect {
        if let Some(drag) = &this.drag {
            row = row.child(crop_overlay(drag));
        }
        if let Some(l) = &this.deskew_line {
            if let Some((_, rect)) = tiles.iter().find(|(i, _)| *i == l.page) {
                let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
                let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
                let (cx_, cy_) = ((l.x0 + l.x1) / 2.0, (l.y0 + l.y1) / 2.0);
                let half = ((l.x1 - l.x0).powi(2) + (l.y1 - l.y0).powi(2)).sqrt() / 2.0;
                let t = l.angle.to_radians();
                let pts = vec![
                    (rx + (cx_ - half * t.cos()) * rw, ry + (cy_ - half * t.sin()) * rh),
                    (rx + (cx_ + half * t.cos()) * rw, ry + (cy_ + half * t.sin()) * rh),
                ];
                row = row.child(poly_vertex_dots(&pts, COLOR_OK, 4.0, false));
            }
        }
    }

    // 縦位置整列: ドラッグ中は半透明矩形、検出後は基準線の縦位置に緑の水平ガイドを描画する
    if this.tool == Tool::Align {
        if let Some(drag) = &this.drag {
            row = row.child(crop_overlay(drag));
        }
        if let Some(r) = &this.align_ref {
            if let Some((_, rect)) = tiles.iter().find(|(i, _)| *i == r.page) {
                let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
                let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
                let pts = vec![
                    (rx + r.x0 * rw, ry + r.y * rh),
                    (rx + r.x1 * rw, ry + r.y * rh),
                ];
                row = row.child(poly_vertex_dots(&pts, COLOR_OK, 4.0, false));
            }
        }
    }
    // 湾曲補正: ドラッグ中は半透明矩形、検出後は曲線ガイド（列ごとの縦位置）を描画する
    if this.tool == Tool::Warp {
        if let Some(drag) = &this.drag {
            row = row.child(crop_overlay(drag));
        }
        if let Some(r) = &this.warp_ref {
            if let Some((_, rect)) = tiles.iter().find(|(i, _)| *i == r.page) {
                let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
                let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
                let n = r.ys.len().max(2) as f32;
                let pts: Vec<(f32, f32)> = r
                    .ys
                    .iter()
                    .enumerate()
                    .map(|(i, y)| (rx + (r.x0 + (r.x1 - r.x0) * i as f32 / (n - 1.0)) * rw, ry + y * rh))
                    .collect();
                row = row.child(poly_vertex_dots(&pts, COLOR_OK, 3.0, false));
            }
        }
    }

    // 地色統一・陰影除去: 描画中はアクセント色（青）、確定後は緑の閉じた輪郭（選択中は暖色の太線）で区別する。
    if (this.tool == Tool::ColorMatch && this.color_mode == ColorToolMode::Range)
        || (this.tool == Tool::ShadowRemove && this.shadow_mode == ShadowToolMode::Range)
    {
        match this.range_shape {
            RangeShape::Freehand => {
                if let Some(fh) = &this.freehand {
                    let mut pts: Vec<(f32, f32)> = fh
                        .points
                        .iter()
                        .map(|p| (f32::from(p.x), f32::from(p.y) - HEADER_H))
                        .collect();
                    pts.push((f32::from(fh.current.x), f32::from(fh.current.y) - HEADER_H));
                    row = row.child(poly_vertex_dots(&pts, ACCENT, 3.0, false));
                }
            }
            RangeShape::Rect => {
                // 矩形は crop と同じ半透明の範囲表示
                if let Some(drag) = &this.drag {
                    row = row.child(crop_overlay(drag));
                }
            }
            RangeShape::Circle => {
                if let Some(drag) = &this.drag {
                    let cx = f32::from(drag.start.x);
                    let cy = f32::from(drag.start.y) - HEADER_H;
                    let dx = f32::from(drag.current.x) - f32::from(drag.start.x);
                    let dy = f32::from(drag.current.y) - f32::from(drag.start.y);
                    let radius = (dx * dx + dy * dy).sqrt();
                    let pts: Vec<(f32, f32)> = (0..CIRCLE_SEGMENTS)
                        .map(|i| {
                            let a = std::f32::consts::TAU * i as f32 / CIRCLE_SEGMENTS as f32;
                            (cx + radius * a.cos(), cy + radius * a.sin())
                        })
                        .collect();
                    row = row.child(poly_vertex_dots(&pts, ACCENT, 3.0, true));
                }
            }
            RangeShape::Polygon => {
                if let Some(fh) = &this.freehand {
                    let pts: Vec<(f32, f32)> = fh
                        .points
                        .iter()
                        .map(|p| (f32::from(p.x), f32::from(p.y) - HEADER_H))
                        .collect();
                    row = row.child(poly_vertex_dots(&pts, ACCENT, 4.0, false));
                    // 始点に大きめのマーカー（閉じる位置の目印）
                    if let Some(&first) = fh.points.first() {
                        row = row.child(
                            div()
                                .absolute()
                                .left(px(f32::from(first.x) - 2.5))
                                .top(px(f32::from(first.y) - HEADER_H - 2.5))
                                .w(px(5.0))
                                .h(px(5.0))
                                .rounded_full()
                                .bg(rgb(0xffffff)),
                        );
                    }
                }
            }
            // 同色領域はクリックで即時検出する（ドラッグ中の描画なし）
            RangeShape::SameColor => {}
        }
    }
    // 確定済みの領域（地色統一・陰影除去・同色領域）。全形状共通の正規化多角形で、
    // 見開きをまたいだ範囲はページごとのポリゴンに分割されているので、各ページに描く。
    // 未選択は緑、選択中は暖色の太線（= 頂点ドラッグのハンドルとしても機能する）。
    if let Some(regions) = this.region_list() {
        for elem in region_outline_elements(&tiles, regions, &this.region_sel) {
            row = row.child(elem);
        }
    }

    // 透かし除去: 切り出し中は crop と同じ半透明の範囲、テンプレート確定後は
    // 緑の輪郭（正規化矩形）を各表示ページに描く。
    if this.tool == Tool::Watermark {
        if this.watermark_mode == WatermarkToolMode::Cutout {
            if let Some(drag) = &this.drag {
                row = row.child(crop_overlay(drag));
            }
        }
        if let Some(t) = &this.watermark_template {
            for (_, rect) in &tiles {
                let (rx, ry, rw, rh) = (
                    f32::from(rect.origin.x),
                    f32::from(rect.origin.y),
                    f32::from(rect.size.width),
                    f32::from(rect.size.height),
                );
                let pts = vec![
                    (rx + t.x * rw, ry + t.y * rh),
                    (rx + (t.x + t.w) * rw, ry + t.y * rh),
                    (rx + (t.x + t.w) * rw, ry + (t.y + t.h) * rh),
                    (rx + t.x * rw, ry + (t.y + t.h) * rh),
                ];
                row = row.child(poly_vertex_dots(&pts, COLOR_OK, 4.0, true));
            }
        }
    }

    // ページ分割: 選択中の分割対象ページを緑の枠で示す（分割位置 = 中央の縦線も表示）
    if this.tool == Tool::Split {
        if let Some(i) = this.split_sel {
            if let Some((_, rect)) = tiles.iter().find(|(idx, _)| *idx == i) {
                let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
                let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
                // ページの外周 = 緑の閉じた輪郭
                let border = vec![
                    (rx, ry),
                    (rx + rw, ry),
                    (rx + rw, ry + rh),
                    (rx, ry + rh),
                ];
                row = row.child(poly_vertex_dots(&border, COLOR_OK, 3.0, true));
                // 中央の分割線 = 縦の点線（左右のページに分割される位置）
                let mid = rx + rw / 2.0;
                let line = vec![(mid, ry + 2.0), (mid, ry + rh - 2.0)];
                row = row.child(poly_vertex_dots(&line, COLOR_OK, 3.0, false));
                // 順序バッジ: 先頭ページに「1」・2 ページ目に「2」（左→右 / 右→左 を視覚化）
                let left_no = if this.split_right_first { "2" } else { "1" };
                let right_no = if this.split_right_first { "1" } else { "2" };
                for (bx, no) in [(rx + rw / 4.0, left_no), (rx + rw * 3.0 / 4.0, right_no)] {
                    row = row.child(
                        div()
                            .absolute()
                            .left(px(bx - 10.0))
                            .top(px(ry + rh / 2.0 - 10.0))
                            .w(px(20.0))
                            .h(px(20.0))
                            .rounded_full()
                            .bg(rgb(COLOR_OK))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(rgb(0xffffff))
                            .child(no),
                    );
                }
            }
        }
    }

    // スポット除去: 適用範囲（円）を表示する。
    // ホバー中は青い半透明の塗り（適用される場所）、適用済みは緑の輪郭（適用した場所）。
    const SPOT_HOVER_FILL: u32 = 0x4f9cf933;
    if this.tool == Tool::SpotRemove {
        // ホバー中（クリックしたら適用される範囲のプレビュー）
        if let Some((hindex, fx, fy, rf)) = this.spot_hover {
            if let Some((_, hrect)) = tiles.iter().find(|(i, _)| *i == hindex) {
                let hcenter = (
                    f32::from(hrect.origin.x) + fx * f32::from(hrect.size.width),
                    f32::from(hrect.origin.y) + fy * f32::from(hrect.size.height),
                );
                let hradius = rf * f32::from(hrect.size.width);
                row = row.child(spot_circle_fill(hcenter, hradius, SPOT_HOVER_FILL));
            }
        }
        // 適用済み（最後のクリック位置。次の適用まで保持）
        if let Some((aindex, fx, fy, rf)) = this.spot_applied {
            if let Some((_, arect)) = tiles.iter().find(|(i, _)| *i == aindex) {
                let acenter = (
                    f32::from(arect.origin.x) + fx * f32::from(arect.size.width),
                    f32::from(arect.origin.y) + fy * f32::from(arect.size.height),
                );
                let aradius = rf * f32::from(arect.size.width);
                let apts = spot_circle_points(acenter, aradius);
                row = row.child(poly_vertex_dots(&apts, COLOR_OK, 3.0, true));
            }
        }
    }

    // トリミング: 青枠（画像全体から始まり、辺・角をドラッグで調整。「適用」で確定）。
    // 枠外は暗幕で覆い、四隅にハンドルを表示する。
    if this.tool == Tool::Crop
        && let Some(crop) = this.crop
        && let Some((_, rect)) = tiles.iter().find(|(i, _)| *i == crop.page_index)
        && let Some(id) = this.page_at(crop.page_index)
    {
        let (iw, ih) = this.page_render_dims(id);
        let fit = this.image_display_rect(*rect, iw, ih, window);
        let (fx0, fy0, fw, fh) = (
            f32::from(fit.origin.x),
            f32::from(fit.origin.y),
            f32::from(fit.size.width),
            f32::from(fit.size.height),
        );
        let to_x = |ix: u32| fx0 + (ix as f32 / iw.max(1) as f32) * fw;
        let to_y = |iy: u32| fy0 + (iy as f32 / ih.max(1) as f32) * fh;
        let (px0, py0, px1, py1) = (
            to_x(crop.x0),
            to_y(crop.y0),
            to_x(crop.x1),
            to_y(crop.y1),
        );
        let mut overlay = div()
            // 枠外の暗幕（上・下・左・右）
            .child(
                div()
                    .absolute()
                    .left(px(fx0))
                    .top(px(fy0))
                    .w(px(fw))
                    .h(px((py0 - fy0).max(0.0)))
                    .bg(rgba(0x00000055)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(fx0))
                    .top(px(py1))
                    .w(px(fw))
                    .h(px((fy0 + fh - py1).max(0.0)))
                    .bg(rgba(0x00000055)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(fx0))
                    .top(px(py0))
                    .w(px((px0 - fx0).max(0.0)))
                    .h(px((py1 - py0).max(0.0)))
                    .bg(rgba(0x00000055)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(px1))
                    .top(px(py0))
                    .w(px((fx0 + fw - px1).max(0.0)))
                    .h(px((py1 - py0).max(0.0)))
                    .bg(rgba(0x00000055)),
            )
            // 枠線（青）
            .child(
                div()
                    .absolute()
                    .left(px(px0))
                    .top(px(py0))
                    .w(px((px1 - px0).max(1.0)))
                    .h(px((py1 - py0).max(1.0)))
                    .border_2()
                    .border_color(rgb(ACCENT)),
            );
        // 四隅のハンドル（判定領域 CORNER_R=±13px に対応して大きく描く）
        for (hx, hy) in [(px0, py0), (px1, py0), (px1, py1), (px0, py1)] {
            overlay = overlay.child(
                div()
                    .absolute()
                    .left(px(hx - 7.0))
                    .top(px(hy - 7.0))
                    .w(px(14.0))
                    .h(px(14.0))
                    .bg(rgb(ACCENT)),
            );
        }
        row = row.child(overlay);
    }

    // スクロールバー（コンテンツがキャンバスより大きいときだけ表示）。
    // div スクロール（content_size ベース）では絶対配置のタイルが対象外のため、
    // アプリ側でオフセットを管理し、はみ出し量からバー位置を描く。
    let cb = this.canvas_bounds(window);
    let (cw, ch) = {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (_, rect) in &tiles {
            let x0 = f32::from(rect.origin.x);
            let y0 = f32::from(rect.origin.y);
            let x1 = x0 + f32::from(rect.size.width);
            let y1 = y0 + f32::from(rect.size.height);
            min_x = min_x.min(x0);
            max_x = max_x.max(x1);
            min_y = min_y.min(y0);
            max_y = max_y.max(y1);
        }
        (max_x - min_x, max_y - min_y)
    };
    let vw = f32::from(cb.size.width);
    let vh = f32::from(cb.size.height);
    const BAR_W: f32 = 6.0;
    const BAR_COLOR: u32 = 0x9090a0aa;
    if ch > vh {
        let bar_h = ((vh * vh / ch).max(24.0)).min(vh);
        let t = (this.scroll_y / (ch - vh)).clamp(0.0, 1.0);
        let bar_y = t * (vh - bar_h);
        row = row.child(
            div()
                .absolute()
                .right(px(2.0))
                .top(px(bar_y))
                .w(px(BAR_W))
                .h(px(bar_h))
                .rounded_full()
                .bg(rgba(BAR_COLOR)),
        );
    }
    if cw > vw {
        let bar_w = ((vw * vw / cw).max(24.0)).min(vw);
        let t = (this.scroll_x / (cw - vw)).clamp(0.0, 1.0);
        let bar_x = t * (vw - bar_w);
        row = row.child(
            div()
                .absolute()
                .left(px(bar_x))
                .bottom(px(2.0))
                .w(px(bar_w))
                .h(px(BAR_W))
                .rounded_full()
                .bg(rgba(BAR_COLOR)),
        );
    }
    row.into_any_element()
}
fn crop_overlay(drag: &DragState) -> impl IntoElement {
    let x0 = f32::from(drag.start.x).min(f32::from(drag.current.x));
    let x1 = f32::from(drag.start.x).max(f32::from(drag.current.x));
    let y0 = (f32::from(drag.start.y).min(f32::from(drag.current.y)) - HEADER_H).max(0.0);
    let y1 = (f32::from(drag.start.y).max(f32::from(drag.current.y)) - HEADER_H).max(0.0);
    div()
        .absolute()
        .left(px(x0))
        .top(px(y0))
        .w(px((x1 - x0).max(1.0)))
        .h(px((y1 - y0).max(1.0)))
        .border_1()
        .border_color(rgb(ACCENT))
        .bg(rgba(0x4f9cf933))
}

/// スポット除去: 適用範囲の円（塗りつぶし）。中心と半径はキャンバス座標。
fn spot_circle_fill(center: (f32, f32), radius: f32, color: u32) -> impl IntoElement {
    let (cx, cy) = center;
    let d = (radius * 2.0).max(1.0);
    div()
        .absolute()
        .left(px(cx - radius))
        .top(px(cy - radius))
        .w(px(d))
        .h(px(d))
        .rounded_full()
        .bg(rgba(color))
}

/// スポット除去: 適用範囲の円（輪郭）の頂点列。poly_vertex_dots に渡して描く。
fn spot_circle_points(center: (f32, f32), radius: f32) -> Vec<(f32, f32)> {
    (0..CIRCLE_SEGMENTS)
        .map(|i| {
            let a = std::f32::consts::TAU * i as f32 / CIRCLE_SEGMENTS as f32;
            (center.0 + radius * a.cos(), center.1 + radius * a.sin())
        })
        .collect()
}

/// 地色統一の範囲表示: キャンバス座標の頂点列をドットで描く。
/// 隣り合う点の間は PULL_VERTEX_STEP 間隔で補間して線に見せ、closed なら終点 → 始点も補間する。
/// 描画中（closed = false）は青の開いた折れ線、確定後（closed = true）は緑の閉じた輪郭になる。
fn poly_vertex_dots(points_canvas: &[(f32, f32)], color: u32, dot_px: f32, closed: bool) -> impl IntoElement {
    let mut pts: Vec<(f32, f32)> = Vec::new();
    for pair in points_canvas.windows(2) {
        push_interpolated(&mut pts, pair[0], pair[1]);
    }
    if closed && points_canvas.len() >= 2 {
        // 閉じる辺（最後の頂点 → 最初の頂点）
        push_interpolated(&mut pts, *points_canvas.last().unwrap(), points_canvas[0]);
    }
    let r = dot_px / 2.0;
    let mut wrap = div().absolute().left(px(0.0)).top(px(0.0));
    for &(x, y) in &pts {
        wrap = wrap.child(
            div()
                .absolute()
                .left(px(x - r))
                .top(px(y - r))
                .w(px(dot_px))
                .h(px(dot_px))
                .rounded_full()
                .bg(rgb(color)),
        );
    }
    wrap
}

/// 正規化多角形（0..1）をページタイルのキャンバス座標へ変換する（輪郭描画・ヒットテスト共用）。
fn poly_canvas_pts(rect: &Bounds<Pixels>, pts: &[(f32, f32)]) -> Vec<(f32, f32)> {
    let (rx, ry) = (f32::from(rect.origin.x), f32::from(rect.origin.y));
    let (rw, rh) = (f32::from(rect.size.width), f32::from(rect.size.height));
    pts.iter()
        .map(|&(fx, fy)| (rx + fx * rw, ry + fy * rh))
        .collect()
}

/// キャンバス座標の点 (x, y) が多角形（キャンバス座標の頂点列）の内部か（even-odd 規則）。
fn point_in_poly_canvas(x: f32, y: f32, pts: &[(f32, f32)]) -> bool {
    let n = pts.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    for i in 0..n {
        let (x1, y1) = pts[i];
        let (x2, y2) = pts[(i + 1) % n];
        if (y1 > y) != (y2 > y) {
            let t = (y - y1) / (y2 - y1);
            if x < x1 + t * (x2 - x1) {
                inside = !inside;
            }
        }
    }
    inside
}

/// 点 (x, y) と線分 (a)-(b) の距離（px）。
fn dist_to_segment(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 <= 0.0 {
        return ((x - a.0).powi(2) + (y - a.1).powi(2)).sqrt();
    }
    let t = (((x - a.0) * dx + (y - a.1) * dy) / len2).clamp(0.0, 1.0);
    let (px, py) = (a.0 + t * dx, a.1 + t * dy);
    ((x - px).powi(2) + (y - py).powi(2)).sqrt()
}

/// 確定済み領域の輪郭要素列（未選択 = 緑、選択中 = 暖色の太線）。
/// 選択中は頂点ドットを大きくして、頂点ドラッグのハンドルとしても機能させる。
/// 未選択 → 選択の順で並べる（選択を前面に描く）。
fn region_outline_elements(
    tiles: &[(usize, Bounds<Pixels>)],
    regions: &[ColorPoly],
    sel: &[usize],
) -> Vec<AnyElement> {
    let mut out = Vec::new();
    for selected in [false, true] {
        for (i, poly) in regions.iter().enumerate() {
            if sel.contains(&i) != selected {
                continue;
            }
            let color = if selected { COLOR_SEL } else { COLOR_OK };
            let dot = if selected { 5.0 } else { 4.0 };
            for (page_index, pts) in &poly.polys {
                if let Some((_, rect)) = tiles.iter().find(|(t, _)| t == page_index) {
                    let canvas_pts = poly_canvas_pts(rect, pts);
                    out.push(poly_vertex_dots(&canvas_pts, color, dot, true).into_any_element());
                }
            }
        }
    }
    out
}

/// 2 点間を PULL_VERTEX_STEP 間隔で補間し、終点以外を out へ追加する。
fn push_interpolated(out: &mut Vec<(f32, f32)>, from: (f32, f32), to: (f32, f32)) {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len <= PULL_VERTEX_STEP {
        out.push(from);
        return;
    }
    let count = (len / PULL_VERTEX_STEP).ceil() as usize;
    for k in 0..count {
        let t = k as f32 / count as f32;
        out.push((from.0 + dx * t, from.1 + dy * t));
    }
}

/// 1 ページ分のタイル。矩形は canvas_tiles が算出した内容サイズ（共通スケール × ピクセル寸法）
/// の通りに絶対配置し、画像はタイル全体に描画する。ページ番号は画像の外側
/// （page_number_badge）に表示するため、タイル自体には何も重ねない。
fn page_tile(rect: Bounds<Pixels>, image: Arc<RenderImage>) -> impl IntoElement {
    let w = f32::from(rect.size.width);
    let h = f32::from(rect.size.height);
    div()
        .absolute()
        .left(px(f32::from(rect.origin.x)))
        .top(px(f32::from(rect.origin.y)))
        .w(px(w))
        .h(px(h))
        .overflow_hidden()
        .child(img(image).w(px(w)).h(px(h)).object_fit(ObjectFit::Fill))
}

/// ページ番号バッジ。画像の外側（タイルの直下・中央）に表示する。
fn page_number_badge(page_no: usize, rect: Bounds<Pixels>) -> impl IntoElement {
    div()
        .absolute()
        .left(px(f32::from(rect.origin.x) + f32::from(rect.size.width) / 2.0 - 11.0))
        .top(px(f32::from(rect.origin.y) + f32::from(rect.size.height) + 4.0))
        .w(px(22.0))
        .h(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .bg(rgba(0x00000099))
        .text_xs()
        .text_color(rgb(0xffffff))
        .child(format!("{}", page_no))
}

/// 枠内に収まる縦横比維持の表示サイズ（拡大はしない）
fn fit_dims(iw: u32, ih: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    let scale = (max_w / iw.max(1) as f32)
        .min(max_h / ih.max(1) as f32)
        .min(1.0);
    ((iw as f32 * scale).max(1.0), (ih as f32 * scale).max(1.0))
}

/// ページ並べ替え: ドラッグ中の連続自動スクロール。ポインタが一覧の上下端ゾーンにある間、
/// マウス移動の有無に関係なく一定周期でスクロールし、最新ポインタ位置からドロップ位置を
/// 再計算する（ホイールスクロールへの追従も兼ねる）。ドラッグ終了で抜ける。
async fn page_drag_autoscroll(this: gpui::WeakEntity<SpreadWindow>, cx: &mut gpui::AsyncApp) {
    loop {
        cx.background_executor()
            .timer(Duration::from_millis(16))
            .await;
        let Ok(keep) = this.update(&mut *cx, |this, cx| {
            if !cx.has_active_drag() || this.drag_from.is_none() {
                this.page_drag_scrolling = false;
                this.page_drag_pos = None;
                this.page_drag_bounds = None;
                return false;
            }
            let (Some(pos), Some(b)) = (this.page_drag_pos, this.page_drag_bounds) else {
                return true;
            };
            // ポインタが一覧の外にある間はスクロールも再計算もしない
            if !b.contains(&pos) {
                return true;
            }
            let at = this.list_drop_at(pos.y, b);
            if this.drop_at != Some(at) {
                this.drop_at = Some(at);
                cx.notify();
            }
            // 端 32px ゾーンで連続スクロール（端に近いほど速い）。offset は下方向ほど負。
            let handle = this.list_scroll.clone();
            let off = handle.offset();
            let off_y: f32 = off.y.into();
            let max_y: f32 = handle.max_offset().height.into();
            let y: f32 = pos.y.into();
            let top: f32 = b.top().into();
            let bottom: f32 = b.bottom().into();
            const EDGE: f32 = 32.0;
            let mut ny = off_y;
            if y < top + EDGE {
                let depth = ((top + EDGE - y) / EDGE).clamp(0.0, 1.0);
                ny = (off_y + (4.0 + 14.0 * depth)).min(0.0);
            } else if y > bottom - EDGE {
                let depth = ((y - (bottom - EDGE)) / EDGE).clamp(0.0, 1.0);
                ny = (off_y - (4.0 + 14.0 * depth)).max(-max_y);
            }
            if (ny - off_y).abs() > 0.01 {
                handle.set_offset(Point::new(off.x, px(ny)));
                cx.notify();
            }
            true
        }) else {
            break;
        };
        if !keep {
            break;
        }
    }
}

/// ページ並べ替えのドラッグ&ドロップ: ドラッグ開始時に運ぶデータ。
/// ゴースト表示に必要な情報をスナップショットする（アプリ状態に触らず描画できるように）。
#[derive(Clone)]
struct DragPayload {
    /// ドラッグ元のページ index（一覧の行 index）
    index: usize,
    /// ゴースト表示用のサムネイル（ページ一覧の表示用キャッシュと同じもの）
    thumb: Option<Arc<RenderImage>>,
    /// ゴースト表示用のラベル（p.N）
    label: SharedString,
}

/// ドラッグ中のゴースト描画（カーソルに追従して半透明の行を表示する）。
struct PageDragGhost {
    thumb: Option<Arc<RenderImage>>,
    label: SharedString,
}

impl Render for PageDragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut thumb_box = div()
            .w(px(THUMB_BOX_W))
            .h(px(THUMB_BOX_H))
            .rounded_sm()
            .bg(rgb(0x00000033))
            .overflow_hidden();
        if let Some(thumb) = &self.thumb {
            thumb_box = thumb_box
                .child(img(thumb.clone()).w(px(THUMB_BOX_W)).h(px(THUMB_BOX_H)).object_fit(ObjectFit::Fill));
        }
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_1()
            .py_1()
            .rounded_sm()
            .bg(rgb(0x00000099))
            .child(thumb_box)
            .child(div().text_xs().text_color(rgb(FG)).child(self.label.clone()))
    }
}

/// 右サイドパネル: 上に寸法最大ページ（フィット自動基準と同じく縦最大）の大きめタイル、
/// 下に全ページのサムネイル一覧。クリックで該当ページへ移動する。
fn side_panel(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let count = this.page_count();
    let mut panel = div()
        .w(px(PANEL_W))
        .flex()
        .flex_col()
        .bg(rgb(BG_PANEL))
        .border_l_1()
        .border_color(rgb(0x000000))
        .child(
            div()
                .px_2()
                .pt_2()
                .pb_1()
                .text_xs()
                .text_color(rgb(FG_DIM))
                .child("表示"),
        )
        .child(view_mode_section(this.mode, this.flip_spread, cx))
        .child(
            div()
                .px_2()
                .pt_2()
                .pb_1()
                .text_xs()
                .text_color(rgb(FG_DIM))
                .child("最大ページ"),
        );

    if count == 0 {
        return panel
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(rgb(FG_DIM))
                    .child("画像なし"),
            )
            .into_any_element();
    }

    // 寸法最大ページを大きめのタイルで表示（クリックで移動）
    let biggest = this.tallest_page_index();
    if let Some(id) = this.page_at(biggest)
        && let Some(thumb) = this.page_thumb(id)
    {
        let (iw, ih) = this.page_render_dims(id);
        let (tw, th) = fit_dims(iw, ih, PANEL_W - 28.0, 170.0);
        panel = panel.child(
            div()
                .id("panel-big")
                .mx_2()
                .my_1()
                .p_1()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .rounded_sm()
                .bg(rgb(BG_CANVAS))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _ev, _w, cx| this.jump_to(biggest, cx)))
                .child(img(thumb).w(px(tw)).h(px(th)).object_fit(ObjectFit::Fill))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG))
                        .child(format!("p.{}（縦最大）", biggest + 1)),
                ),
        );
    }

    // 全ページのサムネイル一覧（スクロール可能）。ドラッグのドロップ判定・端自動スクロールは
    // このコンテナでまとめて行う（行ごとの判定は隙間や位置線で取りこぼすため）。
    let mut list = div()
        .id("panel-list")
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_1()
        .px_1()
        .pb_1()
        .overflow_y_scroll()
        .scrollbar_width(px(6.0))
        .track_scroll(&this.list_scroll)
        .on_drag_move::<DragPayload>(cx.listener(
            move |this, ev: &DragMoveEvent<DragPayload>, window, cx| {
                // drag_move はドラッグ中、登録済みの全要素へホバー判定なしで届く。
                // 一覧の外ではポインタ位置だけ記録し、判定・スクロールはしない。
                this.page_drag_pos = Some(ev.event.position);
                if !ev.bounds.contains(&ev.event.position) {
                    return;
                }
                if this.drag_from.is_none() {
                    this.drag_from = Some(ev.drag(cx).index);
                    // ドラッグ中は「掴み中」カーソル（Windows では四方向矢印）
                    cx.set_active_drag_cursor_style(CursorStyle::ClosedHand, window);
                }
                this.page_drag_bounds = Some(ev.bounds);
                let at = this.list_drop_at(ev.event.position.y, ev.bounds);
                if this.drop_at != Some(at) {
                    this.drop_at = Some(at);
                    cx.notify();
                }
                // 端の連続自動スクロールタスクはドラッグにつき 1 本だけ起動する
                if !this.page_drag_scrolling {
                    this.page_drag_scrolling = true;
                    let weak = cx.entity().downgrade();
                    App::spawn(cx, async move |cx: &mut gpui::AsyncApp| {
                        page_drag_autoscroll(weak, cx).await;
                    })
                    .detach();
                }
            },
        ))
        .on_drop::<DragPayload>(cx.listener(move |this, payload: &DragPayload, _w, cx| {
            let from = payload.index;
            let at = this.drop_at.unwrap_or(from);
            this.do_reorder(from, at, cx);
        }));
    let current_slot = this.current_slot();
    for i in 0..count {
        let Some(id) = this.page_at(i) else { continue };
        let current = current_slot.contains(&i);
        // 現在の表示寸法（履歴適用後）。一覧のサムネイルと寸法表示の両方で使う
        let (pw, ph) = this.page_render_dims(id);
        let checked = this.checked.get(i).copied().unwrap_or(false);
        // 凍結（ロック）中は背景を琥珀色にし、ラベルに鍵マークを付ける
        let frozen = this.is_frozen(i);
        let label = SharedString::from(if frozen {
            format!("p.{} 🔒", i + 1)
        } else {
            format!("p.{}", i + 1)
        });
        let dragging_from_here = this.drag_from == Some(i);

        let mut thumb_box = div()
            .w(px(THUMB_BOX_W))
            .h(px(THUMB_BOX_H))
            .flex()
            .items_center()
            .justify_center()
            .rounded_sm()
            .bg(rgb(0x00000033))
            .overflow_hidden();
        if let Some(thumb) = this.page_thumb(id) {
            let (tw, th) = fit_dims(pw, ph, THUMB_BOX_W, THUMB_BOX_H);
            thumb_box = thumb_box
                .child(img(thumb).w(px(tw)).h(px(th)).object_fit(ObjectFit::Fill));
        }

        let row = div()
            .id(SharedString::from(format!("thumb-{}", i)))
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_1()
            .py_1()
            .rounded_sm()
            .bg(rgb(if frozen {
                0x4a3a20
            } else if current {
                0x2f4055
            } else if checked {
                0x2d4a3a
            } else {
                BG_CANVAS
            }))
            .opacity(if dragging_from_here { 0.45 } else { 1.0 })
            .cursor_grab()
            // ドラッグ&ドロップ並べ替え: 行を掴んでドラッグするとゴーストが追従する。
            // ドロップ位置の判定と確定は一覧コンテナ側で行う（隙間や余白で離しても
            // 取りこぼさない）。クリック＝移動はドラッグとの共存でそのまま効く。
            .on_drag(
                DragPayload {
                    index: i,
                    thumb: this.page_thumb(id),
                    label: label.clone(),
                },
                |payload, _offset, _w, cx| {
                    cx.new(|_| PageDragGhost {
                        thumb: payload.thumb.clone(),
                        label: payload.label.clone(),
                    })
                },
            )
            // 右クリックでコンテキストメニュー（基準 / 前後移動 / 凍結・チェック一括凍結 / 複製 / 削除）をカーソル位置に開く
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, ev: &MouseDownEvent, _w, cx| {
                this.ctx_menu = Some(CtxMenu { page: i, pos: ev.position });
                this.menu_open = None;
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _ev, _w, cx| this.jump_to(i, cx)))
            // チェックボックス（一括適用対象のトグル。行クリック＝移動とは独立して効く）
            .child(
                div()
                    .id(SharedString::from(format!("check-{}", i)))
                    .w(px(14.0))
                    .h(px(14.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(if checked { ACCENT } else { 0x3a4252 }))
                    .bg(rgb(if checked { ACCENT } else { BG_CANVAS }))
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        this.toggle_checked(i);
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .child(if checked {
                        div().text_xs().text_color(rgb(0xffffff)).child("✓").into_any_element()
                    } else {
                        div().into_any_element()
                    }),
            )
            .child(thumb_box)
            // ページ番号 + 縦横寸法（表示寸法の W×H）
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .child(div().text_xs().text_color(rgb(FG)).child(label))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(FG_DIM))
                            .child(format!("{pw}×{ph}")),
                    ),
            );
        list = list.child(row);
    }

    // ドロップ位置の線: 行間に挿入するとドラッグ中に行がずれて判定が揺れるため、
    // コンテンツ座標の絶対配置オーバーレイで描く（スクロールコンテナがオフセットを
    // 適用するので、自動スクロール中も正しい内容位置に留まる）。
    if let Some(at) = this.drop_at {
        let line_top = if at == 0 {
            0.0
        } else if at >= count {
            count as f32 * LIST_ROW_PITCH - LIST_ROW_GAP - 2.0
        } else {
            at as f32 * LIST_ROW_PITCH - LIST_ROW_GAP * 0.5 - 1.0
        };
        // ビューポート外には描かない（bounds はドラッグ中の drag_move で記録済み）
        let visible = this.page_drag_bounds.map_or(true, |b| {
            let off_y: f32 = this.list_scroll.offset().y.into();
            let rel = line_top + off_y;
            rel >= -2.0 && rel <= f32::from(b.size.height)
        });
        if visible {
            list = list.child(
                div()
                    .absolute()
                    .top(px(line_top))
                    .left(px(4.0))
                    .right(px(4.0))
                    .h(px(2.0))
                    .rounded_sm()
                    .bg(rgb(ACCENT)),
            );
        }
    }

    // チェック操作（一括適用の対象選択）+ ページ一覧
    panel = panel
        .child(
            div()
                .px_2()
                .pt_2()
                .pb_1()
                .text_xs()
                .text_color(rgb(FG_DIM))
                .child("チェック（一括適用対象）"),
        )
        // 全選択 / 左のみ / 右のみ の対象を「表示中のページ以降」に限定するかどうか
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .px_2()
                .pb_1()
                .child(
                    div()
                        .id("check-from-current")
                        .w(px(14.0))
                        .h(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_sm()
                        .border_1()
                        .border_color(rgb(if this.checked_from_current {
                            ACCENT
                        } else {
                            0x3a4252
                        }))
                        .bg(rgb(if this.checked_from_current {
                            ACCENT
                        } else {
                            BG_CANVAS
                        }))
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.checked_from_current = !this.checked_from_current;
                            this.status = Some(if this.checked_from_current {
                                "全選択・左のみ・右のみは表示中のページ以降を対象にします".to_string()
                            } else {
                                "全選択・左のみ・右のみは全ページ（全スロット）を対象にします".to_string()
                            });
                            cx.notify();
                        }))
                        .child(if this.checked_from_current {
                            div()
                                .text_xs()
                                .text_color(rgb(0xffffff))
                                .child("✓")
                                .into_any_element()
                        } else {
                            div().into_any_element()
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("表示中のページ以降のみ"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap_1()
                .px_2()
                .pb_1()
                .child(tool_button("check-all", "全選択", false, cx, |this, _ev, _w, cx| {
                    this.select_all_checked();
                    cx.notify();
                }))
                .child(tool_button("check-none", "全解除", false, cx, |this, _ev, _w, cx| {
                    this.clear_all_checked();
                    cx.notify();
                })),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap_1()
                .px_2()
                .pb_1()
                .child(tool_button("check-left", "左のみ", false, cx, |this, _ev, _w, cx| {
                    this.select_left_checked();
                    this.status = Some("見開きの左ページを一括選択（チェック）しました".to_string());
                    cx.notify();
                }))
                .child(tool_button("check-right", "右のみ", false, cx, |this, _ev, _w, cx| {
                    this.select_right_checked();
                    this.status = Some("見開きの右ページを一括選択（チェック）しました".to_string());
                    cx.notify();
                })),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .px_2()
                .pb_1()
                // 一括適用: 現在選択中のツール操作をチェック ON ページへ適用する
                .child(tool_button("bulk-apply", busy_label(this, "一括適用"), true, cx, |this, _ev, _w, cx| {
                    this.bulk_apply(cx);
                }))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(if this.checked_count() > 0 { ACCENT } else { FG_DIM }))
                        .child(format!("{} 枚", this.checked_count())),
                ),
        )
        .child(
            div()
                .px_2()
                .pt_1()
                .pb_1()
                .text_xs()
                .text_color(rgb(FG_DIM))
                .child("ページ一覧"),
        )
        .child(list);
    panel.into_any_element()
}

/// 下バー: キー操作一覧
fn footer() -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(FOOTER_H))
        .px_4()
        .bg(rgb(BG_PANEL))
        .border_t_1()
        .border_color(rgb(0x000000))
        .child(
            div()
                .text_xs()
                .text_color(rgb(FG_DIM))
                .child("←/→・PgUp/PgDn・Space: ページ | V: 見開き/単ページ | S: 単独表示 | F: フィット/原寸/拡大 | U/Shift+U: undo/redo | Ctrl+Q: 終了"),
        )
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("GPUI"))
}

/// ツールバーのボタン。active のときアクセント色でハイライトする。
/// クリックを取るため状態付き（id 付き）要素にする。処理中はラベルを「処理中…」へ
/// 差し替えられる（`busy_label`）。実行中は全面スクリムが操作を遮断するため押せない。
fn tool_button(
    id: &'static str,
    label: &'static str,
    active: bool,
    cx: &mut Context<SpreadWindow>,
    handler: impl Fn(&mut SpreadWindow, &ClickEvent, &mut Window, &mut Context<SpreadWindow>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(22.0))
        .px_2()
        .rounded_sm()
        .bg(rgb(if active { ACCENT } else { BG_CANVAS }))
        .text_xs()
        .text_color(rgb(FG))
        .on_click(cx.listener(handler))
        .child(label)
}

/// 動的ラベル版のツールバーボタン（切替のたびに表示が変わるもの）。
fn tool_button_dynamic(
    id: &'static str,
    label: String,
    active: bool,
    cx: &mut Context<SpreadWindow>,
    handler: impl Fn(&mut SpreadWindow, &ClickEvent, &mut Window, &mut Context<SpreadWindow>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(22.0))
        .px_2()
        .rounded_sm()
        .bg(rgb(if active { ACCENT } else { BG_CANVAS }))
        .text_xs()
        .text_color(rgb(FG))
        .on_click(cx.listener(handler))
        .child(label)
}

/// 処理中のボタン表記。全面ロック中はどのボタンも押せないため、
/// 実行系ボタン（適用・一括適用・凍結・書き出し等）のラベルを「処理中…」へ変える。
fn busy_label(this: &SpreadWindow, normal: &'static str) -> &'static str {
    if this.is_processing() {
        "処理中…"
    } else {
        normal
    }
}

/// パラメータの -/+ ステッパー
fn stepper(
    id: &'static str,
    label: &'static str,
    nudge: ParamNudge,
    cx: &mut Context<SpreadWindow>,
) -> impl IntoElement {
    tool_button(id, label, false, cx, move |this, _ev, _w, cx| {
        this.nudge_param(nudge);
        cx.notify();
    })
}

/// 数値表示（固定幅・中央寄せ）
fn param_value(text: String) -> impl IntoElement {
    div()
        .w(px(56.0))
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(rgb(FG))
        .child(text)
}

/// 数値直接入力フィールド（リサイズの幅/高さ）。クリックで編集を開始し、
/// 編集中は枠をアクセント色で強調する（以後のキー入力は handle_resize_edit_key が処理）。
fn resize_field(
    id: &'static str,
    text: String,
    editing: bool,
    cx: &mut Context<SpreadWindow>,
    handler: impl Fn(&mut SpreadWindow, &ClickEvent, &mut Window, &mut Context<SpreadWindow>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .w(px(72.0))
        .h(px(22.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(rgb(if editing { ACCENT } else { 0x3a4252 }))
        .bg(rgb(BG_CANVAS))
        .text_xs()
        .text_color(rgb(FG))
        .on_click(cx.listener(handler))
        .child(text)
}

/// ページ番号の一覧ラベル（p.2, p.3 / 多いときは p.2〜p.40（39 ページ））。
/// TEMP DIAGNOSTIC: 正規化ポリゴンの bbox をログ用に要約する。
fn diag_bbox(pts: &[(f32, f32)]) -> String {
    if pts.is_empty() {
        return "empty".to_string();
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(x, y) in pts {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    format!("x {x0:.3}..{x1:.3} y {y0:.3}..{y1:.3} n={}", pts.len())
}

fn page_list_label(pages: &[usize]) -> String {
    match pages {
        [] => "0 ページ".to_string(),
        [only] => format!("p.{}", only + 1),
        [first, .., last] if pages.len() > 4 => {
            format!("p.{}〜p.{}（{} ページ）", first + 1, last + 1, pages.len())
        }
        _ => format!(
            "p.{}",
            pages
                .iter()
                .map(|i| (i + 1).to_string())
                .collect::<Vec<_>>()
                .join(", p.")
        ),
    }
}

/// バイト数を人が読みやすい表記（KB / MB）へ。1 KB = 1000 B。
fn format_size(bytes: usize) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

/// 編集行: 適用範囲（左/右/表示中、単ページ表示中は左/右を非表示）+ 凍結 / 凍結を戻す。
/// 凍結・凍結を戻すは適用範囲のページに適用する（実行中は無効化・進捗を右端に表示）。
/// チェックしたページの一括凍結はページ一覧の右クリックメニューから行う。
fn edit_row(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    // 「左」「右」の適用範囲は見開き系（見開き・表紙のみ単独）のときだけ意味を持つ
    let in_spread = matches!(this.mode, ViewMode::Spread | ViewMode::CoverSingle);
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .h(px(TOOLBAR_EDIT_H))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("適用範囲"));

    if in_spread {
        row = row
            .child(tool_button("scope-left", "左", this.scope == ApplyScope::Left, cx, |this, _ev, _w, cx| {
                if matches!(this.freeze_state, FreezeState::Running(_)) {
                    return;
                }
                this.scope = ApplyScope::Left;
                this.freeze_state = FreezeState::Idle;
                cx.notify();
            }))
            .child(tool_button("scope-right", "右", this.scope == ApplyScope::Right, cx, |this, _ev, _w, cx| {
                if matches!(this.freeze_state, FreezeState::Running(_)) {
                    return;
                }
                this.scope = ApplyScope::Right;
                this.freeze_state = FreezeState::Idle;
                cx.notify();
            }));
    }
    row = row
        .child(tool_button("scope-vis", "表示中", this.scope == ApplyScope::Visible, cx, |this, _ev, _w, cx| {
            if matches!(this.freeze_state, FreezeState::Running(_)) {
                return;
            }
            this.scope = ApplyScope::Visible;
            this.freeze_state = FreezeState::Idle;
            cx.notify();
        }))
        .child(div().w(px(10.0)))
        .child(tool_button("freeze", busy_label(this, "凍結"), false, cx, |this, _ev, _w, cx| {
            this.do_freeze(cx);
            cx.notify();
        }))
        .child(tool_button("unfreeze", "凍結を戻す", false, cx, |this, _ev, _w, cx| {
            this.do_unfreeze(cx);
            cx.notify();
        }))
        .child(div().w(px(8.0)))
        .child(
            div()
                .text_xs()
                .text_color(rgb(FG_DIM))
                .child(format!("対象: {}", this.scope_label())),
        );

    row = row.child(div().flex_1()).child(match &this.freeze_state {
        FreezeState::Idle => div()
            .text_xs()
            .text_color(rgb(FG_DIM))
            .child("凍結: 適用範囲の履歴を焼き込んでロック（凍結を戻すで復元可）")
            .into_any_element(),
        FreezeState::Running(progress) => {
            let (done, total) = {
                let p = progress.lock().unwrap();
                (p.done, p.total)
            };
            let pct = if total > 0 { done.saturating_mul(100) / total } else { 0 };
            div()
                .text_xs()
                .text_color(rgb(ACCENT))
                .child(format!("凍結中… {done}/{total} ({pct}%)"))
                .into_any_element()
        }
        FreezeState::Done(msg) => div()
            .text_xs()
            .text_color(rgb(FG))
            .child(msg.clone())
            .into_any_element(),
        FreezeState::Err(msg) => div()
            .text_xs()
            .text_color(rgb(0xff6b6b))
            .child(msg.clone())
            .into_any_element(),
    });
    row.into_any_element()
}

/// 編集ツールの選択ボタン群。選択中のツールをもう一度押すと解除（未選択 = ページ選択）。
/// 回転（±90°）はデスキューのパラメータ行に統合したため、ここには置かない。
fn tool_group(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let mut group = div().flex().flex_row().items_center().gap_1();
    for tool in [
        Tool::Deskew,
        Tool::Align,
        Tool::Warp,
        Tool::Crop,
        Tool::Level,
        Tool::Denoise,
        Tool::SpotRemove,
        Tool::Resize,
        Tool::ColorMatch,
        Tool::ShadowRemove,
        Tool::Watermark,
        Tool::GapFill,
        Tool::Insert,
        Tool::Split,
    ] {
        group = group.child(tool_button(
            tool.id(),
            tool.label(),
            this.tool == tool,
            cx,
            move |this, _ev, _w, cx| {
                // 選択中のツールをもう一度押すと解除（未選択状態 = クリックでページ選択）
                if this.tool == tool {
                    this.set_tool(Tool::None);
                } else {
                    this.set_tool(tool);
                }
                cx.notify();
            },
        ));
    }
    group
}

/// 地色統一: 範囲の形（フリーハンド / 矩形 / 円 / 多点）の選択行。
/// 多点の作図中は頂点数と「確定」ボタンを表示する。
fn color_shape_row(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let shape = this.range_shape;
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .h(px(TOOLBAR_PARAM_H))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("範囲の形"))
        .child(tool_button("shape-freehand", "手書き", shape == RangeShape::Freehand, cx, |this, _ev, _w, cx| {
            this.range_shape = RangeShape::Freehand;
            this.freehand = None;
            this.drag = None;
            cx.notify();
        }))
        .child(tool_button("shape-rect", "矩形", shape == RangeShape::Rect, cx, |this, _ev, _w, cx| {
            this.range_shape = RangeShape::Rect;
            this.freehand = None;
            this.drag = None;
            cx.notify();
        }))
        .child(tool_button("shape-circle", "円", shape == RangeShape::Circle, cx, |this, _ev, _w, cx| {
            this.range_shape = RangeShape::Circle;
            this.freehand = None;
            this.drag = None;
            cx.notify();
        }))
        .child(tool_button("shape-poly", "多点", shape == RangeShape::Polygon, cx, |this, _ev, _w, cx| {
            this.range_shape = RangeShape::Polygon;
            this.freehand = None;
            this.drag = None;
            cx.notify();
        }))
        .child(tool_button("shape-samecolor", "同色領域", shape == RangeShape::SameColor, cx, |this, _ev, _w, cx| {
            this.range_shape = RangeShape::SameColor;
            this.freehand = None;
            this.drag = None;
            this.status = Some(
                "同色領域: ページをクリックすると、クリック位置の色と連結した同色領域を検出して範囲へ追加します"
                    .to_string(),
            );
            cx.notify();
        }));

    // 反対側のページへ配るときの左右反転（見開きの谷側を両ページに揃える用途）
    row = row
        .child(div().w(px(12.0)))
        .child(tool_button("range-mirror", "左右反転", this.mirror_ranges, cx, |this, _ev, _w, cx| {
            this.mirror_ranges = !this.mirror_ranges;
            this.status = Some(if this.mirror_ranges {
                "左右反転: 反対側のページへ配るとき範囲を左右反転します".to_string()
            } else {
                "左右反転なし: 範囲を同じ位置のまま反対側のページへ配ります".to_string()
            });
            cx.notify();
        }));

    // 同色領域: 色差しきい値（クリック位置の色と各チャンネル差 tol 以内を同色とみなす）
    if shape == RangeShape::SameColor {
        row = row
            .child(div().w(px(10.0)))
            .child(div().text_xs().text_color(rgb(FG_DIM)).child("色差しきい値"))
            .child(stepper("pk-tol-m", "−8", ParamNudge::PickTol(-1), cx))
            .child(param_value(format!("{}", this.pick_tol)))
            .child(stepper("pk-tol-p", "+8", ParamNudge::PickTol(1), cx));
    }

    // 多点の作図状況（頂点数 + 確定ボタン）
    if shape == RangeShape::Polygon {
        let n = this
            .freehand
            .as_ref()
            .map(|fh| fh.points.len())
            .unwrap_or(0);
        row = row
            .child(div().w(px(10.0)))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(if n >= 3 { 0x3fb950 } else { FG_DIM }))
                    .child(format!("n 点: {}", n)),
            );
        if n >= 3 {
            row = row.child(tool_button("cm-poly-done", "確定", true, cx, |this, _ev, window, cx| {
                if let Some(fh) = this.freehand.take() {
                    if this.tool == Tool::ShadowRemove {
                        this.finalize_shadow_poly(&fh, window);
                    } else {
                        this.finalize_color_poly(&fh, window);
                    }
                }
                cx.notify();
            }));
        }
    }
    row.into_any_element()
}

/// 透かし除去: モード（切り出し / サンプル追加）の選択行。
fn watermark_mode_row(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let mode = this.watermark_mode;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .h(px(TOOLBAR_PARAM_H))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("モード"))
        .child(tool_button("wm-mode-cutout", "切り出し", mode == WatermarkToolMode::Cutout, cx, |this, _ev, _w, cx| {
            this.watermark_mode = WatermarkToolMode::Cutout;
            this.drag = None;
            cx.notify();
        }))
        .child(tool_button("wm-mode-sample", "サンプル追加", mode == WatermarkToolMode::Sample, cx, |this, _ev, _w, cx| {
            this.watermark_mode = WatermarkToolMode::Sample;
            this.drag = None;
            this.status = Some(
                "別ページをクリックすると、切り出した矩形のままサンプルを追加して再推定します"
                    .to_string(),
            );
            cx.notify();
        }))
        .child(div().w(px(10.0)))
        .child(
            div()
                .text_xs()
                .text_color(rgb(if this.watermark_template.is_some() { 0x3fb950 } else { FG_DIM }))
                .child(match &this.watermark_template {
                    Some(t) => format!("マスク: {} セル", t.masked),
                    None => "未確定".to_string(),
                }),
        )
}

/// ページ挿入: 位置（前/後）とサイズ（基準ページに揃える / 個別 W×H）の設定行。
fn insert_size_row(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .h(px(TOOLBAR_PARAM_H))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("位置"))
        .child(tool_button("in-before", "前", this.insert_before, cx, |this, _ev, _w, cx| {
            this.insert_before = true;
            cx.notify();
        }))
        .child(tool_button("in-after", "後", !this.insert_before, cx, |this, _ev, _w, cx| {
            this.insert_before = false;
            cx.notify();
        }))
        .child(div().w(px(12.0)))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("サイズ"))
        .child(tool_button(
            "in-basis",
            "基準ページに揃える",
            false,
            cx,
            |this, _ev, _w, cx| {
                let count = this.page_count();
                if count == 0 {
                    this.status = Some("ページがありません".to_string());
                    cx.notify();
                    return;
                }
                // 基準ページ（「このページを基準」で選んだページ。未指定なら縦最大）
                let basis = this
                    .fit_basis
                    .map(|b| b.min(count - 1))
                    .unwrap_or_else(|| this.tallest_page_index());
                let Some(id) = this.page_at(basis) else { return };
                let (w, h) = this.page_render_dims(id);
                this.insert_w = w;
                this.insert_h = h;
                this.status = Some(format!(
                    "挿入サイズを基準ページ p.{} の実寸（{}×{}）に設定",
                    basis + 1,
                    w,
                    h
                ));
                cx.notify();
            },
        ))
        .child(div().w(px(12.0)))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("幅"))
        .child(stepper("in-w-m100", "−100", ParamNudge::InsertW(-100), cx))
        .child(stepper("in-w-m10", "−10", ParamNudge::InsertW(-10), cx))
        .child(param_value(format!("{}", this.insert_w)))
        .child(stepper("in-w-p10", "+10", ParamNudge::InsertW(10), cx))
        .child(stepper("in-w-p100", "+100", ParamNudge::InsertW(100), cx))
        .child(div().w(px(12.0)))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("高さ"))
        .child(stepper("in-h-m100", "−100", ParamNudge::InsertH(-100), cx))
        .child(stepper("in-h-m10", "−10", ParamNudge::InsertH(-10), cx))
        .child(param_value(format!("{}", this.insert_h)))
        .child(stepper("in-h-p10", "+10", ParamNudge::InsertH(10), cx))
        .child(stepper("in-h-p100", "+100", ParamNudge::InsertH(100), cx))
        .child(div().w(px(8.0)))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("px"))
}

/// パラメータ行（ツール選択中のみ表示）。値調整と適用を行う。
/// デスキュー「直線を指定」専用の行: 合わせる方位（自動/水平/垂直）と検出精度（標準/精密/最高）。
/// 変更すると検出済み直線はクリアされ、範囲を再ドラッグして再検出する。
fn deskew_line_row(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .h(px(TOOLBAR_PARAM_H))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("方位"))
        .child(tool_button("dk-or-auto", "自動", this.deskew_orient == LineOrientation::Auto, cx, |this, _ev, _w, cx| {
            this.deskew_orient = LineOrientation::Auto;
            this.deskew_line = None;
            cx.notify();
        }))
        .child(tool_button("dk-or-h", "水平", this.deskew_orient == LineOrientation::Horizontal, cx, |this, _ev, _w, cx| {
            this.deskew_orient = LineOrientation::Horizontal;
            this.deskew_line = None;
            cx.notify();
        }))
        .child(tool_button("dk-or-v", "垂直", this.deskew_orient == LineOrientation::Vertical, cx, |this, _ev, _w, cx| {
            this.deskew_orient = LineOrientation::Vertical;
            this.deskew_line = None;
            cx.notify();
        }))
        .child(div().w(px(10.0)))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("精度"))
        .child(tool_button("dk-pr-std", "標準", this.deskew_precision == DeskewPrecision::Standard, cx, |this, _ev, _w, cx| {
            this.deskew_precision = DeskewPrecision::Standard;
            this.deskew_line = None;
            cx.notify();
        }))
        .child(tool_button("dk-pr-fine", "精密", this.deskew_precision == DeskewPrecision::Fine, cx, |this, _ev, _w, cx| {
            this.deskew_precision = DeskewPrecision::Fine;
            this.deskew_line = None;
            cx.notify();
        }))
        .child(tool_button("dk-pr-ultra", "最高", this.deskew_precision == DeskewPrecision::Ultra, cx, |this, _ev, _w, cx| {
            this.deskew_precision = DeskewPrecision::Ultra;
            this.deskew_line = None;
            cx.notify();
        }))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("標準=1° / 精密=0.25° / 最高=0.1°（最高は重い）"))
}

fn param_row(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    // 地色統一は「範囲の形」行 + 状態行、透かし除去は「モード」行 + 状態行の 2 行構成
    let mut bar = div().flex().flex_col();
    if this.tool == Tool::ColorMatch || this.tool == Tool::ShadowRemove {
        bar = bar.child(color_shape_row(this, cx));
    } else if this.tool == Tool::Watermark {
        bar = bar.child(watermark_mode_row(this, cx));
    } else if this.tool == Tool::Insert {
        bar = bar.child(insert_size_row(this, cx));
    } else if this.tool == Tool::Deskew && this.deskew_mode == DeskewMode::LineRect {
        bar = bar.child(deskew_line_row(this, cx));
    }

    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .h(px(TOOLBAR_PARAM_H));

    match this.tool {
        Tool::Deskew => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("指定方法"))
                .child(tool_button(
                    "dk-mode-manual",
                    "手動",
                    this.deskew_mode == DeskewMode::Manual,
                    cx,
                    |this, _ev, _w, cx| {
                        this.deskew_mode = DeskewMode::Manual;
                        this.deskew_line = None;
                        cx.notify();
                    },
                ))
                .child(tool_button(
                    "dk-mode-line",
                    "直線を指定",
                    this.deskew_mode == DeskewMode::LineRect,
                    cx,
                    |this, _ev, _w, cx| {
                        this.deskew_mode = DeskewMode::LineRect;
                        this.deskew_line = None;
                        this.status = Some(
                            "水平（または垂直）にしたい直線を含む範囲をページ上でドラッグしてください"
                                .to_string(),
                        );
                        cx.notify();
                    },
                ))
                .child(div().w(px(10.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("角度"))
                .child(stepper("dk-m1", "−1°", ParamNudge::Deskew(-1.0), cx))
                .child(stepper("dk-m01", "−0.1°", ParamNudge::Deskew(-0.1), cx))
                .child(param_value(format!("{:.2}°", this.params.deskew_deg)))
                .child(stepper("dk-p01", "+0.1°", ParamNudge::Deskew(0.1), cx))
                .child(stepper("dk-p1", "+1°", ParamNudge::Deskew(1.0), cx))
                .child(div().w(px(10.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("回転"))
                .child(tool_button("dk-rot-ccw", "−90°", false, cx, |this, _ev, _w, cx| {
                    // 適用範囲を ±90° 回転（R/L キーと同一動作・undo 可）
                    this.apply_scoped(EditOp::Rotate { quarter_turns: -1 });
                    this.deskew_line = None;
                    cx.notify();
                }))
                .child(tool_button("dk-rot-cw", "+90°", false, cx, |this, _ev, _w, cx| {
                    this.apply_scoped(EditOp::Rotate { quarter_turns: 1 });
                    this.deskew_line = None;
                    cx.notify();
                }))
                .child(div().w(px(10.0)))
                .child(tool_button_dynamic(
                    "dk-fill",
                    format!("端: {}", this.params.deskew_fill.label()),
                    this.params.deskew_fill != EdgeFill::None,
                    cx,
                    |this, _ev, _w, cx| {
                        this.params.deskew_fill = this.params.deskew_fill.next();
                        this.status = Some(format!(
                            "端の隙間の埋め方: {}（クリックで なし→伸ばす→鏡像→紙色）",
                            this.params.deskew_fill.label()
                        ));
                        cx.notify();
                    },
                ))
                .child(div().w(px(10.0)))
                .child(match &this.deskew_line {
                    Some(l) => div()
                        .text_xs()
                        .text_color(rgb(0x3fb950))
                        .child(format!("検出: {:.2}°", l.angle))
                        .into_any_element(),
                    None => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("未検出")
                        .into_any_element(),
                });
        }
        Tool::Level => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("黒点"))
                .child(stepper("lb-m5", "−5", ParamNudge::LevelBlack(-5), cx))
                .child(stepper("lb-m1", "−1", ParamNudge::LevelBlack(-1), cx))
                .child(param_value(format!("{}", this.params.level_black)))
                .child(stepper("lb-p1", "+1", ParamNudge::LevelBlack(1), cx))
                .child(stepper("lb-p5", "+5", ParamNudge::LevelBlack(5), cx))
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("白点"))
                .child(stepper("lw-m5", "−5", ParamNudge::LevelWhite(-5), cx))
                .child(stepper("lw-m1", "−1", ParamNudge::LevelWhite(-1), cx))
                .child(param_value(format!("{}", this.params.level_white)))
                .child(stepper("lw-p1", "+1", ParamNudge::LevelWhite(1), cx))
                .child(stepper("lw-p5", "+5", ParamNudge::LevelWhite(5), cx));
        }
        Tool::Denoise => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("強度"))
                .child(stepper("dn-m1", "−1", ParamNudge::Denoise(-1), cx))
                .child(param_value(format!("{}", this.params.denoise)))
                .child(stepper("dn-p1", "+1", ParamNudge::Denoise(1), cx));
        }
        Tool::SpotRemove => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("半径"))
                .child(stepper("sp-m5", "−5", ParamNudge::SpotRadius(-5), cx))
                .child(param_value(format!("{}", this.params.spot_radius)))
                .child(stepper("sp-p5", "+5", ParamNudge::SpotRadius(5), cx))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("ページ上の除去位置をクリック"),
                );
        }
        Tool::Crop => {
            row = row.child(
                div()
                    .text_xs()
                    .text_color(rgb(FG_DIM))
                    .child("画像をクリック → 青枠の辺・角をドラッグで調整")
                    .child(tool_button(
                        "crop-apply",
                        busy_label(this, "適用"),
                        this.crop.is_some(),
                        cx,
                        |this, _ev, _w, cx| {
                            this.apply_crop_frame(cx);
                            cx.notify();
                        },
                    )),
            );
        }
        Tool::Resize => {
            // 幅・高さは数値の直接入力（クリックで編集開始 → 数字入力 → Enter で確定 /
            // Esc でキャンセル。編集中はフィールド枠をアクセント色で強調、値は入力テキスト表示）
            let editing_w = matches!(&this.resize_edit, Some((ResizeAxis::Width, _)));
            let editing_h = matches!(&this.resize_edit, Some((ResizeAxis::Height, _)));
            let w_text = match &this.resize_edit {
                Some((ResizeAxis::Width, t)) => t.clone(),
                _ => this.params.resize_w.to_string(),
            };
            let h_text = match &this.resize_edit {
                Some((ResizeAxis::Height, t)) => t.clone(),
                _ => this.params.resize_h.to_string(),
            };
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("幅"))
                .child(resize_field(
                    "rz-w",
                    w_text,
                    editing_w,
                    cx,
                    move |this, _ev, _w, cx| {
                        if !matches!(&this.resize_edit, Some((ResizeAxis::Width, _))) {
                            this.resize_edit =
                                Some((ResizeAxis::Width, this.params.resize_w.to_string()));
                        }
                        cx.notify();
                    },
                ))
                .child(div().w(px(10.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("高さ"))
                .child(resize_field(
                    "rz-h",
                    h_text,
                    editing_h,
                    cx,
                    move |this, _ev, _w, cx| {
                        if !matches!(&this.resize_edit, Some((ResizeAxis::Height, _))) {
                            this.resize_edit =
                                Some((ResizeAxis::Height, this.params.resize_h.to_string()));
                        }
                        cx.notify();
                    },
                ))
                .child(div().w(px(8.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("px"))
                .child(div().w(px(12.0)))
                .child(tool_button(
                    "rz-basis",
                    "基準ページに揃える",
                    false,
                    cx,
                    |this, _ev, _w, cx| {
                        let count = this.page_count();
                        if count == 0 {
                            this.status = Some("ページがありません".to_string());
                            cx.notify();
                            return;
                        }
                        // 基準ページ（「このページを基準」で選んだページ。未指定なら縦最大）
                        let basis = this
                            .fit_basis
                            .map(|b| b.min(count - 1))
                            .unwrap_or_else(|| this.tallest_page_index());
                        let Some(id) = this.page_at(basis) else { return };
                        let (w, h) = this.page_render_dims(id);
                        this.params.resize_w = w;
                        this.params.resize_h = h;
                        this.status = Some(format!(
                            "リサイズを基準ページ p.{} のサイズ（{}×{}）に設定",
                            basis + 1,
                            w,
                            h
                        ));
                        cx.notify();
                    },
                ));
        }
        Tool::ColorMatch => {
            // モードを明示的に切り替える（基点色/除外色の誤サンプル防止）
            row = row
                .child(tool_button("cm-mode-color", "基点色を設定", this.color_mode == ColorToolMode::BaseColor, cx, |this, _ev, _w, cx| {
                    this.color_mode = ColorToolMode::BaseColor;
                    this.freehand = None;
                    cx.notify();
                }))
                .child(tool_button("cm-mode-exclude", "除外色を設定", this.color_mode == ColorToolMode::ExcludeColor, cx, |this, _ev, _w, cx| {
                    this.color_mode = ColorToolMode::ExcludeColor;
                    this.freehand = None;
                    cx.notify();
                }))
                .child(tool_button("cm-mode-range", "範囲を指定", this.color_mode == ColorToolMode::Range, cx, |this, _ev, _w, cx| {
                    this.color_mode = ColorToolMode::Range;
                    this.freehand = None;
                    cx.notify();
                }))
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("基点色"))
                .child(match this.base_color {
                    Some([r, g, b]) => div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .w(px(16.0))
                                .h(px(16.0))
                                .rounded_sm()
                                .border_1()
                                .border_color(rgb(0x000000))
                                .bg(rgb((r as u32) << 16 | (g as u32) << 8 | b as u32)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(FG))
                                .child(format!("#{r:02X}{g:02X}{b:02X}")),
                        )
                        .into_any_element(),
                    None => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child(match this.color_mode {
                            ColorToolMode::BaseColor => "未選択（クリックで選択）".to_string(),
                            _ => "未選択".to_string(),
                        })
                        .into_any_element(),
                })
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("除外色"))
                .child(if this.exclude_colors.is_empty() {
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("なし")
                        .into_any_element()
                } else {
                    let mut wrap = div().flex().items_center().gap_1();
                    for &[r, g, b] in this.exclude_colors.iter().take(6) {
                        wrap = wrap.child(
                            div()
                                .w(px(12.0))
                                .h(px(12.0))
                                .rounded_sm()
                                .border_1()
                                .border_color(rgb(0x000000))
                                .bg(rgb((r as u32) << 16 | (g as u32) << 8 | b as u32)),
                        );
                    }
                    if this.exclude_colors.len() > 6 {
                        wrap = wrap.child(
                            div()
                                .text_xs()
                                .text_color(rgb(FG_DIM))
                                .child(format!("+{}", this.exclude_colors.len() - 6)),
                        );
                    }
                    wrap.into_any_element()
                })
                .child(tool_button("cm-exclude-clear", "クリア", false, cx, |this, _ev, _w, cx| {
                    this.exclude_colors.clear();
                    cx.notify();
                }))
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("範囲"))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(if this.color_polys.is_empty() { FG_DIM } else { 0x3fb950 }))
                        .child(if this.color_polys.is_empty() {
                            "未指定".to_string()
                        } else {
                            let total: usize = this
                                .color_polys
                                .iter()
                                .map(|p| p.polys.iter().map(|(_, pts)| pts.len()).sum::<usize>())
                                .sum();
                            let regions = this.color_polys.len();
                            let sel = this.region_sel.len();
                            if regions == 1 {
                                format!("{} 頂点（1 エリア）", total)
                            } else if sel > 0 {
                                format!("{} 頂点・{} エリア（{} 選択中）", total, regions, sel)
                            } else {
                                format!("{} 頂点・{} エリア", total, regions)
                            }
                        }),
                )
                .child(tool_button("cm-clear", "クリア", false, cx, |this, _ev, _w, cx| {
                    this.base_color = None;
                    this.color_polys.clear();
                    this.region_sel.clear();
                    this.freehand = None;
                    this.drag = None;
                    cx.notify();
                }))
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("適用率"))
                .child(stepper("cm-rate-m10", "−10%", ParamNudge::PullStrength(-10), cx))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG))
                        .child(format!("{}%", this.pull_strength_pct)),
                )
                .child(stepper("cm-rate-p10", "+10%", ParamNudge::PullStrength(10), cx))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child(match this.color_mode {
                            ColorToolMode::BaseColor => "ページをクリックで基点色を選択".to_string(),
                            ColorToolMode::ExcludeColor => "クリックで除外色を追加（この色は引き寄せない）".to_string(),
                            ColorToolMode::Range => "範囲をドラッグ指定（追加可）→ 適用率を設定して「適用」".to_string(),
                        }),
                );
        }
        Tool::ShadowRemove => {
            // モードを明示的に切り替える（基準色の誤サンプル防止）
            let region_total: usize = this
                .shadow_polys
                .iter()
                .map(|p| p.polys.iter().map(|(_, pts)| pts.len()).sum::<usize>())
                .sum();
            let region_count = this.shadow_polys.len();
            row = row
                .child(tool_button("sm-mode-color", "基準色を設定", this.shadow_mode == ShadowToolMode::BaseColor, cx, |this, _ev, _w, cx| {
                    this.shadow_mode = ShadowToolMode::BaseColor;
                    this.freehand = None;
                    cx.notify();
                }))
                .child(tool_button("sm-mode-range", "陰影範囲を指定", this.shadow_mode == ShadowToolMode::Range, cx, |this, _ev, _w, cx| {
                    this.shadow_mode = ShadowToolMode::Range;
                    this.freehand = None;
                    cx.notify();
                }))
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("基準色"))
                .child(match this.shadow_base {
                    Some([r, g, b]) => div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .w(px(16.0))
                                .h(px(16.0))
                                .rounded_sm()
                                .border_1()
                                .border_color(rgb(0x000000))
                                .bg(rgb((r as u32) << 16 | (g as u32) << 8 | b as u32)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(FG))
                                .child(format!("#{r:02X}{g:02X}{b:02X}")),
                        )
                        .into_any_element(),
                    None => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child(match this.shadow_mode {
                            ShadowToolMode::BaseColor => "未選択（クリックで選択）".to_string(),
                            _ => "未選択".to_string(),
                        })
                        .into_any_element(),
                })
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("陰影範囲"))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(if region_count > 0 { 0x3fb950 } else { FG_DIM }))
                        .child(if region_count == 0 {
                            "未指定".to_string()
                        } else if region_count == 1 {
                            format!("{} 頂点（1 エリア）", region_total)
                        } else {
                            let sel = this.region_sel.len();
                            if sel > 0 {
                                format!("{} 頂点・{} エリア（{} 選択中）", region_total, region_count, sel)
                            } else {
                                format!("{} 頂点・{} エリア", region_total, region_count)
                            }
                        }),
                )
                .child(tool_button("sm-clear", "クリア", false, cx, |this, _ev, _w, cx| {
                    this.shadow_base = None;
                    this.shadow_polys.clear();
                    this.region_sel.clear();
                    this.freehand = None;
                    this.drag = None;
                    cx.notify();
                }))
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("補正率"))
                .child(stepper("sm-rate-m10", "−10%", ParamNudge::ShadowStrength(-10), cx))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG))
                        .child(format!("{}%", this.shadow_strength_pct)),
                )
                .child(stepper("sm-rate-p10", "+10%", ParamNudge::ShadowStrength(10), cx))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child(match this.shadow_mode {
                            ShadowToolMode::BaseColor => "影の無い紙の色をクリックで選択".to_string(),
                            ShadowToolMode::Range => "影の範囲をドラッグ指定（複数追加可）→ 補正率を設定して「適用」".to_string(),
                        }),
                );
        }
        Tool::Watermark => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("マスク"))
                .child(match &this.watermark_preview {
                    Some(p) => {
                        let (iw, ih) = this
                            .watermark_template
                            .as_ref()
                            .map(|t| (t.grid_w, t.grid_h))
                            .unwrap_or((1, 1));
                        let (tw, th) = fit_dims(iw, ih, 150.0, 28.0);
                        div()
                            .child(img(p.clone()).w(px(tw)).h(px(th)).object_fit(ObjectFit::Fill))
                            .into_any_element()
                    }
                    None => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("未指定")
                        .into_any_element(),
                })
                .child(div().w(px(12.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("適用強度"))
                .child(stepper("wm-s-m10", "−10%", ParamNudge::WatermarkStrength(-1), cx))
                .child(param_value(format!("{:.0}%", this.watermark_strength * 100.0)))
                .child(stepper("wm-s-p10", "+10%", ParamNudge::WatermarkStrength(1), cx))
                .child(tool_button("wm-apply", busy_label(this, "除去を適用"), true, cx, |this, _ev, _w, cx| {
                    this.apply_watermark(cx);
                }))
                .child(div().w(px(8.0)))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child(match this.watermark_mode {
                            WatermarkToolMode::Cutout => {
                                "ページ上をドラッグで透かしの範囲を切り出し".to_string()
                            }
                            WatermarkToolMode::Sample => {
                                if this.watermark_rect.is_some() {
                                    format!(
                                        "{} ページのサンプル（クリックで追加・再推定）",
                                        this.watermark_crops.len()
                                    )
                                } else {
                                    "先に「切り出し」で範囲を指定".to_string()
                                }
                            }
                        }),
                );
        }
        Tool::GapFill => {
            row = row
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("見開きの谷側（2 枚の間）をドラッグで指定"),
                )
                .child(div().w(px(10.0)))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(if this.gap_bands.is_some() { 0x3fb950 } else { FG_DIM }))
                        .child(match &this.gap_bands {
                            Some(g) => format!("{} ページの帯（有効）", g.bands.len()),
                            None => "未指定".to_string(),
                        }),
                )
                .child(div().w(px(10.0)))
                .child(tool_button(
                    "gap-apply",
                    busy_label(this, "適用"),
                    this.gap_bands.is_some(),
                    cx,
                    |this, _ev, _w, cx| {
                        this.apply_gap(cx);
                        cx.notify();
                    },
                ))
                .child(tool_button("gap-clear", "クリア", false, cx, |this, _ev, _w, cx| {
                    this.gap_bands = None;
                    cx.notify();
                }));
        }
        // ページ挿入: 背景色（クリックでサンプル）+ 挿入ボタン
        Tool::Insert => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("背景色"))
                .child(match this.insert_color {
                    Some([r, g, b]) => div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .w(px(16.0))
                                .h(px(16.0))
                                .rounded_sm()
                                .border_1()
                                .border_color(rgb(0x000000))
                                .bg(rgb((r as u32) << 16 | (g as u32) << 8 | b as u32)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(FG))
                                .child(format!("#{r:02X}{g:02X}{b:02X}")),
                        )
                        .into_any_element(),
                    None => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("未設定（ページをクリックで選択）")
                        .into_any_element(),
                })
                .child(div().w(px(12.0)))
                .child(tool_button("in-do", "挿入", true, cx, |this, _ev, _w, cx| {
                    this.do_insert(cx);
                    cx.notify();
                }));
        }
        Tool::Split => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("分割対象"))
                .child(match this.split_sel {
                    Some(i) => div()
                        .text_xs()
                        .text_color(rgb(0x3fb950))
                        .child(format!("p.{}", i + 1))
                        .into_any_element(),
                    None => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("未選択（ページをクリックで選択）")
                        .into_any_element(),
                })
                .child(div().w(px(12.0)))
                .child(tool_button("sp-do", "分割", this.split_sel.is_some(), cx, |this, _ev, _w, cx| {
                    this.do_split(cx);
                    cx.notify();
                }))
                .child(div().w(px(8.0)))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("順序"))
                .child(tool_button("sp-order-lr", "左→右", !this.split_right_first, cx, |this, _ev, _w, cx| {
                    this.split_right_first = false;
                    cx.notify();
                }))
                .child(tool_button("sp-order-rl", "右→左", this.split_right_first, cx, |this, _ev, _w, cx| {
                    this.split_right_first = true;
                    cx.notify();
                }))
                .child(div().w(px(8.0)))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("中央で 2 ページに分割（undo 対象外・順序は左→右/右→左・チェック + 一括適用でまとめ分割）"),
                );
        }
        Tool::Align => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("基準線"))
                .child(match &this.align_ref {
                    Some(r) => div()
                        .text_xs()
                        .text_color(rgb(0x3fb950))
                        .child(format!("p.{} y={:.1}%", r.page + 1, r.y * 100.0))
                        .into_any_element(),
                    None => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("未設定（ページをドラッグして文字行・罫線を指定）")
                        .into_any_element(),
                })
                .child(div().w(px(10.0)))
                .child(tool_button("al-clear", "クリア", false, cx, |this, _ev, _w, cx| {
                    this.align_ref = None;
                    cx.notify();
                }));
        }
        Tool::Warp => {
            row = row
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("曲線"))
                .child(match &this.warp_ref {
                    Some(r) => {
                        let mean: f32 = r.ys.iter().sum::<f32>() / r.ys.len() as f32;
                        let (lo, hi) = (
                            r.ys.iter().cloned().fold(f32::MAX, f32::min),
                            r.ys.iter().cloned().fold(f32::MIN, f32::max),
                        );
                        div()
                            .text_xs()
                            .text_color(rgb(0x3fb950))
                            .child(format!("p.{} {:.1}〜{:.1}%（→ {:.1}%）", r.page + 1, lo * 100.0, hi * 100.0, mean * 100.0))
                            .into_any_element()
                    }
                    None => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("未設定（ページをドラッグして曲線の線を指定）")
                        .into_any_element(),
                })
                .child(div().w(px(10.0)))
                .child(tool_button("wp-clear", "クリア", false, cx, |this, _ev, _w, cx| {
                    this.warp_ref = None;
                    cx.notify();
                }));
        }
        Tool::None => {}
    }

    let apply_label = "適用";
    if matches!(
        this.tool,
        Tool::Deskew
            | Tool::Align
            | Tool::Warp
            | Tool::Level
            | Tool::Denoise
            | Tool::Resize
            | Tool::ColorMatch
            | Tool::ShadowRemove
    ) {
        row = row.child(
            tool_button("apply", busy_label(this, apply_label), true, cx, |this, _ev, _w, cx| {
                match this.tool {
                    Tool::ColorMatch => this.apply_color_match(cx),
                    Tool::ShadowRemove => this.apply_shadow_match(cx),
                    Tool::Align => this.apply_align(cx),
                    Tool::Warp => this.apply_warp(cx),
                    _ => this.apply_param_tool(cx),
                }
            }),
        );
    }
    row = row.child(div().flex_1());
    // 処理中はステータス行へ ⏳ ビジー表示（進捗）を出し、通常の状態表示と差し替える
    if let Some((label, done, total)) = this.busy_info() {
        let pct = if total > 0 { done.saturating_mul(100) / total } else { 0 };
        row = row.child(
            div()
                .text_xs()
                .text_color(rgb(ACCENT))
                .child(format!("⏳ {label}… {done}/{total} ({pct}%)")),
        );
    } else if let Some(status) = &this.status {
        row = row.child(div().text_xs().text_color(rgb(FG_DIM)).child(status.clone()));
    }
    bar.child(row).into_any_element()
}

/// 表示方法（フィット / 原寸 / 拡大）と縮小基準ページの状態表示。
/// 拡大選択時は倍率ステッパー（−/+）をinline表示する。
/// 基準ページの設定はページ一覧の右クリック コンテキストメニュー（「このページを基準」）から行う。
fn display_control(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let basis_text = match this.fit_basis {
        Some(b) => format!("基準: p.{}", b + 1),
        None => "基準: 自動（縦最大）".to_string(),
    };
    let zoom_active = this.fit_mode == ImageFitMode::Zoom;
    let zoom_pct = this.zoom_pct;
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("表示"))
        .child(tool_button(
            "fit-mode",
            "フィット",
            this.fit_mode == ImageFitMode::FitWindow,
            cx,
            |this, _ev, _w, cx| {
                this.fit_mode = ImageFitMode::FitWindow;
                this.status = Some("表示: ウインドウに合わせて縮小".to_string());
                cx.notify();
            },
        ))
        .child(tool_button(
            "actual-mode",
            "原寸",
            this.fit_mode == ImageFitMode::ActualSize,
            cx,
            |this, _ev, _w, cx| {
                this.fit_mode = ImageFitMode::ActualSize;
                this.status = Some("表示: 原寸大（共通スケールなし）".to_string());
                cx.notify();
            },
        ))
        .child(tool_button(
            "zoom-mode",
            "拡大",
            zoom_active,
            cx,
            |this, _ev, _w, cx| {
                this.fit_mode = ImageFitMode::Zoom;
                this.status = Some(format!("表示: 拡大（{}%）", this.zoom_pct));
                cx.notify();
            },
        ));
    if zoom_active {
        row = row
            .child(tool_button("zoom-minus", "−", false, cx, |this, _ev, _w, cx| {
                this.zoom_pct = this.zoom_pct.saturating_sub(ZOOM_STEP).max(ZOOM_MIN);
                this.status = Some(format!("表示: 拡大（{}%）", this.zoom_pct));
                cx.notify();
            }))
            .child(div().text_xs().text_color(rgb(FG)).child(format!("{}%", zoom_pct)))
            .child(tool_button("zoom-plus", "＋", false, cx, |this, _ev, _w, cx| {
                this.zoom_pct = (this.zoom_pct + ZOOM_STEP).min(ZOOM_MAX);
                this.status = Some(format!("表示: 拡大（{}%）", this.zoom_pct));
                cx.notify();
            }));
    }
    row.child(div().text_xs().text_color(rgb(FG_DIM)).child(basis_text))
}

/// 編集ツールバー: 表示・ツール（+ 編集行・パラメータ行）。
/// undo/redo・単独表示はツールバーに置かず、キー（U / Shift+U / S）と
/// メニューバー（編集 / 表示）からのみ操作する（2026-12-13 ツールバーのボタンを削除）。
fn toolbar(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let mut bar = div()
        .flex()
        .flex_col()
        .bg(rgb(BG_PANEL))
        .border_t_1()
        .border_color(rgb(0x000000));

    bar = bar.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .h(px(TOOLBAR_R1_H))
            .child(display_control(this, cx))
            .child(tool_group(this, cx)),
    );

    bar = bar.child(edit_row(this, cx));
    if this.tool.has_params() {
        bar = bar.child(param_row(this, cx));
    }
    bar.into_any_element()
}

/// 開くダイアログ（モーダル）: 全面スクリム + 中央パネル（パス入力欄 + 最近開いた本）。
/// パネルは occlude で背面を遮断し、パネル外クリック（スクリム）で閉じる。
fn open_dialog(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let mut panel = div()
        .id("open-dialog")
        .occlude()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .w(px(680.0))
        .rounded_sm()
        .bg(rgb(BG_PANEL))
        .border_1()
        .border_color(rgb(0x000000))
        // タイトル行 + 閉じる
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(div().text_sm().text_color(rgb(FG)).child("本を開く"))
                .child(tool_button("open-cancel", "✕", false, cx, |this, _ev, _w, cx| {
                    this.path_input.clear();
                    this.path_input_active = false;
                    this.open_panel = false;
                    cx.notify();
                })),
        )
        // パス入力行
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("パス"))
                .child(path_field(this, cx))
                .child(tool_button("open-browse", "参照…", false, cx, |this, _ev, _w, cx| {
                    this.start_path_browse(SpreadWindow::files_prompt(), cx);
                }))
                .child(tool_button("open-browse-dir", "フォルダ参照…", false, cx, |this, _ev, _w, cx| {
                    this.start_path_browse(SpreadWindow::folders_prompt(), cx);
                }))
                .child(tool_button("open-go", "開く", true, cx, |this, _ev, _w, cx| {
                    let p = PathBuf::from(this.path_input.trim());
                    if !p.as_os_str().is_empty() && this.open_path(&p) {
                        this.path_input.clear();
                        this.path_input_active = false;
                        this.open_panel = false;
                    }
                    cx.notify();
                })),
        );

    if !this.recent.is_empty() {
        let mut recent = div().flex().flex_col().gap_1();
        for (i, path) in this.recent.clone().iter().enumerate() {
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let path = path.clone();
            recent = recent.child(
                div()
                    .id(SharedString::from(format!("recent-{i}")))
                    .flex()
                    .items_center()
                    .h(px(24.0))
                    .px_2()
                    .rounded_sm()
                    .bg(rgb(BG_CANVAS))
                    .text_xs()
                    .text_color(rgb(FG))
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        if this.open_path(&path) {
                            this.path_input_active = false;
                            this.open_panel = false;
                        }
                        cx.notify();
                    }))
                    .child(label),
            );
        }
        panel = panel
            .child(div().text_xs().text_color(rgb(FG_DIM)).child("最近"))
            .child(recent);
    }

    panel = panel.child(
        div()
            .text_xs()
            .text_color(rgb(FG_DIM))
            .child("フォルダ・.cbz/.epub/.miho をドロップ、またはエンターで開く"),
    );

    // 全面スクリム: パネル外クリックで閉じる。パネルは occlude なので
    // パネル内クリックはここ（スクリム）まで伝播しない。
    div()
        .id("open-scrim")
        .occlude()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000099))
        .on_mouse_down(MouseButton::Left, cx.listener(|this, _ev, _w, cx| {
            this.path_input_active = false;
            this.open_panel = false;
            cx.notify();
        }))
        .child(panel)
}

/// パス入力欄。クリックでアクティブ化（以後のキー入力がここへ流れる）。
fn path_field(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let active = this.path_input_active;
    let text = this.path_input.clone();
    let hint = if active {
        "パスを入力（エンターで開く / Esc で閉じる）"
    } else {
        "クリックしてパス入力（ドロップでも開けます）"
    };
    div()
        .id("path-field")
        .flex()
        .items_center()
        .h(px(22.0))
        .w(px(340.0))
        .px_2()
        .rounded_sm()
        .bg(rgb(if active { 0x2a2f3a } else { BG_CANVAS }))
        .border_1()
        .border_color(rgb(if active { ACCENT } else { 0x000000 }))
        .on_click(cx.listener(|this, _ev, _w, cx| {
            this.path_input_active = true;
            cx.notify();
        }))
        .child(if text.is_empty() {
            div()
                .text_xs()
                .text_color(rgb(FG_DIM))
                .child(hint)
                .into_any_element()
        } else {
            div()
                .text_xs()
                .text_color(rgb(FG))
                .child(text)
                .into_any_element()
        })
}

/// 書き出しダイアログ（モーダル）: 全面スクリム + 中央パネル。
/// 形式（CBZ/EPUB）と画像形式（JPEG/PNG/WEBP）を選んで「書き出し」で実行する。
/// 実行中は進捗を表示し、形式の変更を無効化する（既存の Running ガード）。
fn export_dialog(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let panel = div()
        .id("export-dialog")
        .occlude()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .w(px(560.0))
        .rounded_sm()
        .bg(rgb(BG_PANEL))
        .border_1()
        .border_color(rgb(0x000000))
        // タイトル行 + 閉じる
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(div().text_sm().text_color(rgb(FG)).child("書き出し"))
                .child(tool_button("export-cancel", "✕", false, cx, |this, _ev, _w, cx| {
                    this.export_panel = false;
                    cx.notify();
                })),
        )
        // 形式（コンテナ）
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("形式"))
                .child(tool_button(
                    "export-cbz",
                    "CBZ",
                    this.export_format == ExportFormat::Cbz,
                    cx,
                    |this, _ev, _w, cx| {
                        if matches!(this.export_outcome, ExportOutcome::Running(_)) {
                            return;
                        }
                        this.export_format = ExportFormat::Cbz;
                        this.export_outcome = ExportOutcome::Idle;
                        cx.notify();
                    },
                ))
                .child(tool_button(
                    "export-epub",
                    "EPUB",
                    this.export_format == ExportFormat::Epub,
                    cx,
                    |this, _ev, _w, cx| {
                        if matches!(this.export_outcome, ExportOutcome::Running(_)) {
                            return;
                        }
                        this.export_format = ExportFormat::Epub;
                        this.export_outcome = ExportOutcome::Idle;
                        cx.notify();
                    },
                )),
        )
        // 画像形式
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("画像"))
                .child(tool_button(
                    "img-jpeg",
                    "JPEG",
                    this.export_image_format == ExportImageFormat::Jpeg,
                    cx,
                    |this, _ev, _w, cx| {
                        if matches!(this.export_outcome, ExportOutcome::Running(_)) {
                            return;
                        }
                        this.export_image_format = ExportImageFormat::Jpeg;
                        this.export_outcome = ExportOutcome::Idle;
                        this.estimate_outcome = EstimateOutcome::Idle;
                        cx.notify();
                    },
                ))
                .child(tool_button(
                    "img-png",
                    "PNG",
                    this.export_image_format == ExportImageFormat::Png,
                    cx,
                    |this, _ev, _w, cx| {
                        if matches!(this.export_outcome, ExportOutcome::Running(_)) {
                            return;
                        }
                        this.export_image_format = ExportImageFormat::Png;
                        this.export_outcome = ExportOutcome::Idle;
                        this.estimate_outcome = EstimateOutcome::Idle;
                        cx.notify();
                    },
                ))
                .child(tool_button(
                    "img-webp",
                    "WEBP",
                    this.export_image_format == ExportImageFormat::Webp,
                    cx,
                    |this, _ev, _w, cx| {
                        if matches!(this.export_outcome, ExportOutcome::Running(_)) {
                            return;
                        }
                        this.export_image_format = ExportImageFormat::Webp;
                        this.export_outcome = ExportOutcome::Idle;
                        this.estimate_outcome = EstimateOutcome::Idle;
                        cx.notify();
                    },
                )),
        )
        // 圧縮率（JPEG/WebP 品質 / PNG 圧縮レベル）
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("圧縮率"))
                .child(match this.export_image_format {
                    ExportImageFormat::Jpeg => {
                        // JPEG: 品質 1..=100（ステッパー ±5。変更で見積りを無効化）
                        let q = this.export_jpeg_quality;
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FG))
                                    .child(format!("品質 {q}"))
                                    .into_any_element(),
                            )
                            .child(
                                tool_button(
                                    "exp-q-m5",
                                    "−5",
                                    false,
                                    cx,
                                    |this, _ev, _w, cx| {
                                        this.export_jpeg_quality =
                                            this.export_jpeg_quality.saturating_sub(5).max(1);
                                        this.estimate_outcome = EstimateOutcome::Idle;
                                        cx.notify();
                                    },
                                )
                                .into_any_element(),
                            )
                            .child(
                                tool_button(
                                    "exp-q-p5",
                                    "+5",
                                    false,
                                    cx,
                                    |this, _ev, _w, cx| {
                                        this.export_jpeg_quality =
                                            this.export_jpeg_quality.saturating_add(5).min(100);
                                        this.estimate_outcome = EstimateOutcome::Idle;
                                        cx.notify();
                                    },
                                )
                                .into_any_element(),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FG_DIM))
                                    .child("（高いほど綺麗・大きい）")
                                    .into_any_element(),
                            )
                            .into_any_element()
                    }
                    ExportImageFormat::Png => {
                        // PNG: 圧縮レベル 3 択（可逆圧縮なので品質ではなく速度/サイズ）
                        let level = this.export_png_level;
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                tool_button(
                                    "exp-png-fast",
                                    "高速",
                                    level == PngLevel::Fast,
                                    cx,
                                    |this, _ev, _w, cx| {
                                        this.export_png_level = PngLevel::Fast;
                                        this.estimate_outcome = EstimateOutcome::Idle;
                                        cx.notify();
                                    },
                                )
                                .into_any_element(),
                            )
                            .child(
                                tool_button(
                                    "exp-png-std",
                                    "標準",
                                    level == PngLevel::Standard,
                                    cx,
                                    |this, _ev, _w, cx| {
                                        this.export_png_level = PngLevel::Standard;
                                        this.estimate_outcome = EstimateOutcome::Idle;
                                        cx.notify();
                                    },
                                )
                                .into_any_element(),
                            )
                            .child(
                                tool_button(
                                    "exp-png-best",
                                    "最高",
                                    level == PngLevel::Best,
                                    cx,
                                    |this, _ev, _w, cx| {
                                        this.export_png_level = PngLevel::Best;
                                        this.estimate_outcome = EstimateOutcome::Idle;
                                        cx.notify();
                                    },
                                )
                                .into_any_element(),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FG_DIM))
                                    .child("（可逆圧縮。サイズ差は小さめ）")
                                    .into_any_element(),
                            )
                            .into_any_element()
                    }
                    ExportImageFormat::Webp => {
                        // WebP: 非可逆 VP8 の品質 1..=100（ステッパー ±5。変更で見積りを無効化）
                        let q = this.export_webp_quality;
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FG))
                                    .child(format!("品質 {q}"))
                                    .into_any_element(),
                            )
                            .child(
                                tool_button(
                                    "exp-wq-m5",
                                    "−5",
                                    false,
                                    cx,
                                    |this, _ev, _w, cx| {
                                        this.export_webp_quality =
                                            this.export_webp_quality.saturating_sub(5).max(1);
                                        this.estimate_outcome = EstimateOutcome::Idle;
                                        cx.notify();
                                    },
                                )
                                .into_any_element(),
                            )
                            .child(
                                tool_button(
                                    "exp-wq-p5",
                                    "+5",
                                    false,
                                    cx,
                                    |this, _ev, _w, cx| {
                                        this.export_webp_quality =
                                            this.export_webp_quality.saturating_add(5).min(100);
                                        this.estimate_outcome = EstimateOutcome::Idle;
                                        cx.notify();
                                    },
                                )
                                .into_any_element(),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(FG_DIM))
                                    .child("（高いほど綺麗・大きい）")
                                    .into_any_element(),
                            )
                            .into_any_element()
                    }
                }),
        )
        // サイズ見積り: 全ページを指定の圧縮率でエンコードして合計バイト数を測る
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    tool_button(
                        "do-estimate",
                        busy_label(this, "見積り"),
                        true,
                        cx,
                        |this, _ev, _w, cx| {
                            this.do_estimate_export(cx);
                            cx.notify();
                        },
                    )
                    .into_any_element(),
                )
                .child(match &this.estimate_outcome {
                    EstimateOutcome::Idle => div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child("全ページをこの圧縮率でエンコードした合計サイズを算出")
                        .into_any_element(),
                    EstimateOutcome::Running(progress) => {
                        let (done, total) = {
                            let p = progress.lock().unwrap();
                            (p.done, p.total)
                        };
                        let pct = if total > 0 {
                            done.saturating_mul(100) / total
                        } else {
                            0
                        };
                        div()
                            .text_xs()
                            .text_color(rgb(ACCENT))
                            .child(format!("見積り中… {done}/{total} ({pct}%)"))
                            .into_any_element()
                    }
                    EstimateOutcome::Ok(bytes) => {
                        let bytes = *bytes;
                        let size = format_size(bytes);
                        let per_page = if this.page_count() > 0 {
                            format!(
                                "・ページ平均 {}",
                                format_size(bytes / this.page_count().max(1))
                            )
                        } else {
                            String::new()
                        };
                        div()
                            .text_xs()
                            .text_color(rgb(0x3fb950))
                            .child(format!("約 {size}{per_page}"))
                            .into_any_element()
                    }
                    EstimateOutcome::Err(msg) => div()
                        .text_xs()
                        .text_color(rgb(0xff6b6b))
                        .child(msg.clone())
                        .into_any_element(),
                }),
        )
        // 出力先（自動決定: 読み込み元の隣に <title>_mihiraki.cbz|.epub）
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("出力先"))
                .child(div().flex_1().text_xs().text_color(rgb(FG_DIM)).child(
                    this.export_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "画像を読み込むと出力先が決まります".to_string()),
                )),
        )
        // 実行 / 進捗・結果
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(tool_button("do-export", busy_label(this, "書き出し"), true, cx, |this, _ev, _w, cx| {
                    this.do_export(cx);
                    cx.notify();
                }))
                .child(div().flex_1())
                .child(match &this.export_outcome {
                    ExportOutcome::Idle => div().into_any_element(),
                    ExportOutcome::Running(progress) => {
                        let (done, total) = {
                            let p = progress.lock().unwrap();
                            (p.done, p.total)
                        };
                        let pct = if total > 0 {
                            done.saturating_mul(100) / total
                        } else {
                            0
                        };
                        div()
                            .text_xs()
                            .text_color(rgb(ACCENT))
                            .child(format!("書き出し中… {done}/{total} ({pct}%)"))
                            .into_any_element()
                    }
                    ExportOutcome::Ok(path) => div()
                        .text_xs()
                        .text_color(rgb(FG))
                        .child(format!("書き出しました: {path}"))
                        .into_any_element(),
                    ExportOutcome::Err(msg) => div()
                        .text_xs()
                        .text_color(rgb(0xff6b6b))
                        .child(msg.clone())
                        .into_any_element(),
                }),
        );

    // 全面スクリム: パネル外クリックで閉じる（開くダイアログと同じ流儀）。
    // パネルは occlude なのでパネル内クリックはここまで伝播しない。
    div()
        .id("export-scrim")
        .occlude()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000099))
        .on_mouse_down(MouseButton::Left, cx.listener(|this, _ev, _w, cx| {
            this.export_panel = false;
            cx.notify();
        }))
        .child(panel)
}

/// 処理中の全面スクリム: 画面全体の操作を遮断（occlude で背面へ伝播しない）し、
/// 中央に ⏳ ビジー表示（ラベル + 進捗）を出す。指カーソル等もここで吸収される。
fn busy_scrim(this: &SpreadWindow, _cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let (label, done, total) = this
        .busy_info()
        .unwrap_or_else(|| ("処理中".to_string(), 0, 0));
    let pct = if total > 0 {
        done.saturating_mul(100) / total
    } else {
        0
    };
    div()
        .id("busy-scrim")
        .occlude()
        .cursor(CursorStyle::Wait)
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000088))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .p_3()
                .rounded_sm()
                .bg(rgb(BG_PANEL))
                .border_1()
                .border_color(rgb(0x000000))
                .child(div().text_sm().text_color(rgb(ACCENT)).child("⏳"))
                .child(div().text_sm().text_color(rgb(FG)).child(label))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(FG_DIM))
                        .child(format!("{done}/{total} ({pct}%)")),
                ),
        )
}

/// DynamicImage を GPUI の表示画像へ変換する（RenderImage は BGRA を期待）。
fn to_render_image(image: &image::DynamicImage) -> RenderImage {
    let mut data = image.to_rgba8();
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    RenderImage::new(vec![image::Frame::new(data)])
}

/// ファイル名として使えない文字を _ に置換する（Windows の予約文字）。
fn sanitize_file_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// 起動デバッグ用の簡易ログ（本番では無効・後で削除する）。
/// C:\temp が無い/書けない環境でも残るよう、%TEMP% へフォールバックする。
fn dbg_log(label: &str, msg: &str) {
    use std::io::Write;
    let paths = [
        std::path::PathBuf::from(r"C:\temp\spread-debug.log"),
        std::env::temp_dir().join("spread-debug.log"),
    ];
    for path in paths {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "[{label}] {msg}");
            let _ = f.flush();
            return;
        }
    }
}

fn main() {
    eprintln!("SPREAD-DEBUG: main reached");
    std::panic::set_hook(Box::new(|info| {
        // ターミナル（win-run.sh 経由）とログファイルの両方へ残す。
        // UI コールバック内の panic はアンワインドできず abort するため、
        // ここで出さないと原因が失われる。
        let bt = std::backtrace::Backtrace::force_capture();
        eprintln!("PANIC: {info}\n{bt}");
        dbg_log("panic", &format!("{info}\n{bt}"));
    }));
    let args: Vec<String> = std::env::args().skip(1).collect();
    dbg_log("main", "args parsed");

    // 自己診断: GPUI の初期化とメインループだけを通して終了する（open_window なし）
    if args.iter().any(|a| a == "--self-test") {
        Application::new().run(move |_cx: &mut App| {
            dbg_log("self-test", "run loop entered");
            std::process::exit(0);
        });
        return;
    }

    Application::new().run(move |cx: &mut App| {
        dbg_log("run", "application initialized");
        cx.bind_keys([
            KeyBinding::new("right", NextPage, None),
            KeyBinding::new("pagedown", NextPage, None),
            KeyBinding::new("space", NextPage, None),
            KeyBinding::new("left", PrevPage, None),
            KeyBinding::new("pageup", PrevPage, None),
            KeyBinding::new("v", ToggleView, None),
            KeyBinding::new("r", RotateRight, None),
            KeyBinding::new("l", RotateLeft, None),
            KeyBinding::new("u", UndoPage, None),
            KeyBinding::new("shift-u", RedoPage, None),
            KeyBinding::new("s", ToggleSingle, None),
            KeyBinding::new("f", ToggleFitMode, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-q", Quit, None),
            KeyBinding::new("ctrl-o", OpenBook, None),
            KeyBinding::new("ctrl-s", SaveBook, None),
            KeyBinding::new("ctrl-e", ExportBook, None),
        ]);

        let bounds = Bounds::centered(None, size(px(1200.0), px(800.0)), cx);
        match cx.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Mihiraki".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|cx| SpreadWindow::new(cx.focus_handle(), &args)),
        ) {
            Ok(window) => {
                dbg_log("window", "opened");
                window
                    .update(cx, |view, window, cx| {
                        window.focus(&view.focus_handle(cx));
                        cx.activate(true);
                    })
                    .unwrap();
            }
            Err(e) => {
                dbg_log("window", &format!("open_window error: {e:?}"));
                std::process::exit(2);
            }
        }

        dbg_log("run", "key bindings done");
        cx.on_action(|_: &Quit, cx| cx.quit());
    });
}