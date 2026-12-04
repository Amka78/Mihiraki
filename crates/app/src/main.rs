//! spread — スキャン本の見開き閲覧・編集アプリ（M4: 編集ツールバー + 一括適用）
//!
//! 使い方: app <画像ファイルまたはディレクトリ>...
//! ディレクトリを渡すと直下の画像を自然順でページとして取り込む。

use std::{
    cmp::Ordering,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    actions, div, img, App, Application, Bounds, ClickEvent, Context, FocusHandle, Focusable,
    KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, Point,
    Pixels, Render, RenderImage, SharedString, TitlebarOptions, Window, WindowBounds,
    WindowOptions, prelude::*, px, rgb, rgba, size,
};
use model::book::{Book, PageId};
use model::ops::EditOp;

actions!(
    spread,
    [NextPage, PrevPage, ToggleView, RotateRight, RotateLeft, UndoPage, RedoPage, ToggleSingle, ToggleFitMode, Quit]
);

const BG_WINDOW: u32 = 0x16161a;
const BG_CANVAS: u32 = 0x1b1b1f;
const BG_PANEL: u32 = 0x23232a;
const FG: u32 = 0xe0e0e0;
const FG_DIM: u32 = 0x9090a0;
const ACCENT: u32 = 0x4f9cf9;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    /// 見開き: 2 ページを左右に並べて表示
    Spread,
    /// 単ページ表示
    Single,
}

/// 選択中の編集ツール
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Rotate,
    Deskew,
    Crop,
    Level,
    Denoise,
    SpotRemove,
}

impl Tool {
    fn label(self) -> &'static str {
        match self {
            Tool::Rotate => "回転",
            Tool::Deskew => "デスキュー",
            Tool::Crop => "トリミング",
            Tool::Level => "レベル",
            Tool::Denoise => "ノイズ",
            Tool::SpotRemove => "スポット",
        }
    }

    /// パラメータ行を表示するツールか（回転は即時適用のため持たない）
    fn has_params(self) -> bool {
        !matches!(self, Tool::Rotate)
    }

    /// ツールバーボタン用の一意 id
    fn id(self) -> &'static str {
        match self {
            Tool::Rotate => "tool-rotate",
            Tool::Deskew => "tool-deskew",
            Tool::Crop => "tool-crop",
            Tool::Level => "tool-level",
            Tool::Denoise => "tool-denoise",
            Tool::SpotRemove => "tool-spot",
        }
    }
}

/// 編集操作の適用範囲
#[derive(Clone, Copy, PartialEq, Eq)]
enum ApplyScope {
    /// 表示中のページだけ
    Visible,
    /// 全ページ
    All,
}

/// 画像の表示方法
#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageFitMode {
    /// 全ページ共通の倍率で、基準ページが画面全体に収まるように縮小する
    FitWindow,
    /// 原寸大（1 画像ピクセル = 1 ディスプレイピクセル）
    ActualSize,
}

/// パラメータ付き操作の現在値
struct ParamState {
    deskew_deg: f64,
    level_black: u8,
    level_white: u8,
    denoise: u8,
    spot_radius: u32,
}

impl Default for ParamState {
    fn default() -> Self {
        Self {
            deskew_deg: 0.0,
            level_black: 0,
            level_white: 255,
            denoise: 1,
            spot_radius: 10,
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

/// パラメータの増減指示
#[derive(Clone, Copy)]
enum ParamNudge {
    Deskew(f64),
    LevelBlack(i8),
    LevelWhite(i8),
    Denoise(i8),
    SpotRadius(i32),
}

// レイアウト定数。キャンバスのマウス座標計算と要素の高さで共用する。
const HEADER_H: f32 = 44.0;
const FOOTER_H: f32 = 30.0;
const TOOLBAR_R1_H: f32 = 34.0;
const TOOLBAR_PARAM_H: f32 = 30.0;
const CANVAS_PAD: f32 = 8.0;
const TILE_GAP: f32 = 4.0;

struct SpreadWindow {
    focus_handle: FocusHandle,
    book: Book,
    title: SharedString,
    mode: ViewMode,
    /// 最初に表示するページの index（見開きでは左ページ）
    offset: usize,
    /// PageId → (revision, 表示用画像)。revision が変わったら再合成。
    images: HashMap<PageId, (u64, Arc<RenderImage>)>,
    /// PageId → 表示用画像のピクセル寸法（マウス→画像座標の変換用）
    render_dims: HashMap<PageId, (u32, u32)>,
    /// 選択中の編集ツール
    tool: Tool,
    /// 適用範囲
    scope: ApplyScope,
    params: ParamState,
    /// トリミングのドラッグ中
    drag: Option<DragState>,
    /// クリックで選択中のページ index（単独表示・基準ページの切替対象）
    selected: Option<usize>,
    /// 画像の表示方法
    fit_mode: ImageFitMode,
    /// フィットの縮小基準ページ（None = 自動: 縦が最も大きいページ）
    fit_basis: Option<usize>,
    /// 直前の操作結果の表示メッセージ
    status: Option<String>,
}

impl SpreadWindow {
    fn new(focus_handle: FocusHandle, args: &[String]) -> Self {
        let args: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
        let (book, title) = load_book(&args);
        Self {
            focus_handle,
            book,
            title,
            mode: ViewMode::Spread,
            offset: 0,
            images: HashMap::new(),
            render_dims: HashMap::new(),
            tool: Tool::Rotate,
            scope: ApplyScope::Visible,
            params: ParamState::default(),
            drag: None,
            selected: None,
            fit_mode: ImageFitMode::FitWindow,
            fit_basis: None,
            status: None,
        }
    }

    fn page_count(&self) -> usize {
        self.book.page_count()
    }

    /// 表示スロット列。見開きでは単独指定ページを 1 頁スロット、他を 2 頁スロットに分割する
    /// （単ページモードでは各ページが 1 頁スロット）。ページ index の並びで返す。
    fn slots(&self) -> Vec<Vec<usize>> {
        let n = self.page_count();
        let mut slots = Vec::new();
        let mut i = 0;
        while i < n {
            if matches!(self.mode, ViewMode::Single)
                || self.book.pages()[i].is_single_display()
            {
                slots.push(vec![i]);
                i += 1;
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

    /// 現在の表示枚数（スロットのページ数）
    fn visible_len(&self) -> usize {
        self.current_slot().len()
    }

    /// ページ送りの移動量（スロット単位）
    fn step(&self) -> usize {
        1
    }

    fn page_at(&self, index: usize) -> Option<PageId> {
        self.book.pages().get(index).map(|p| p.id())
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
        self.render_dims.insert(id, (rendered.width(), rendered.height()));
        let image = Arc::new(to_render_image(rendered));
        self.images.insert(id, (revision, image.clone()));
        Some(image)
    }

    /// 画像ピクセル寸法。キャッシュ優先、無ければ合成してキャッシュに載せる。
    fn page_render_dims(&mut self, id: PageId) -> (u32, u32) {
        if let Some(&dims) = self.render_dims.get(&id) {
            return dims;
        }
        let dims = match self.book.page(id) {
            Some(page) => {
                let img = page.render();
                (img.width(), img.height())
            }
            None => (1, 1),
        };
        self.render_dims.insert(id, dims);
        dims
    }

    /// フィット表示の全ページ共通スケール（原寸モードは 1.0）。
    /// 基準ページ（指定 or 縦最大）がタイル 1 枚分の高さに収まる倍率。拡大はしない。
    fn display_scale(&mut self, window: &mut Window) -> f32 {
        match self.fit_mode {
            ImageFitMode::ActualSize => 1.0,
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
    }

    fn prev(&mut self) {
        self.offset = self.offset.saturating_sub(self.step());
    }

    fn toggle_mode(&mut self) {
        let anchor = self.current_slot().first().copied().unwrap_or(0);
        self.mode = match self.mode {
            ViewMode::Spread => ViewMode::Single,
            ViewMode::Single => ViewMode::Spread,
        };
        // 表示中のページを維持するよう、新しいスロット列の該当スロットへ移動する
        self.offset = self.slot_index_of(anchor);
    }

    /// 現在の適用範囲のページ index 一覧
    fn scope_indices(&self) -> Vec<usize> {
        match self.scope {
            ApplyScope::Visible => self.current_slot(),
            ApplyScope::All => (0..self.page_count()).collect(),
        }
    }

    fn scope_ids(&self) -> Vec<PageId> {
        self.scope_indices()
            .into_iter()
            .filter_map(|i| self.page_at(i))
            .collect()
    }

    /// 適用範囲の表示ラベル
    fn scope_label(&self) -> String {
        let count = self.page_count();
        if count == 0 {
            return "—".to_string();
        }
        match self.scope {
            ApplyScope::Visible => {
                let slot = self.current_slot();
                if slot.len() == 2 {
                    format!("pp. {}–{}", slot[0] + 1, slot[1] + 1)
                } else {
                    format!("p. {}", slot.first().map_or(1, |i| i + 1))
                }
            }
            ApplyScope::All => "全ページ".to_string(),
        }
    }

    /// 適用範囲へ操作を一括適用（回転・デスキュー・レベル・ノイズ用）
    fn apply_scoped(&mut self, op: EditOp) {
        let ids = self.scope_ids();
        if ids.is_empty() {
            return;
        }
        self.book.apply_op_to(&ids, op);
        // サイズが変わりうる操作のため、フィット基準の寸法キャッシュを無効化する
        self.render_dims.clear();
        self.status = Some(format!("{}・{}を適用", self.scope_label(), op.label()));
    }

    fn set_tool(&mut self, tool: Tool) {
        self.tool = tool;
        self.drag = None;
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
        }
    }

    /// パラメータ行の「適用」: デスキュー・レベル・ノイズを現在値で適用する
    fn apply_param_tool(&mut self, cx: &mut Context<Self>) {
        let p = &self.params;
        let op = match self.tool {
            Tool::Deskew => EditOp::Deskew { degrees: p.deskew_deg },
            Tool::Level => EditOp::Level {
                black: p.level_black,
                white: p.level_white,
                gamma: 1.0,
            },
            Tool::Denoise => EditOp::Denoise { strength: p.denoise },
            _ => return,
        };
        self.apply_scoped(op);
        cx.notify();
    }

    /// トリミング: アンカーページの矩形を正規化し、適用範囲の各ページへ適用する
    fn apply_crop(&mut self, anchor: usize, x0: u32, y0: u32, x1: u32, y1: u32, cx: &mut Context<Self>) {
        let Some(aid) = self.page_at(anchor) else { return };
        let (aw, ah) = self.page_render_dims(aid);
        let fx0 = x0.min(x1) as f32 / aw.max(1) as f32;
        let fy0 = y0.min(y1) as f32 / ah.max(1) as f32;
        let fx1 = x0.max(x1) as f32 / aw.max(1) as f32;
        let fy1 = y0.max(y1) as f32 / ah.max(1) as f32;
        let mut applied = 0;
        for i in self.scope_indices() {
            let Some(id) = self.page_at(i) else { continue };
            let (w, h) = self.page_render_dims(id);
            let op = EditOp::Crop {
                x: (fx0 * w as f32) as u32,
                y: (fy0 * h as f32) as u32,
                w: ((fx1 - fx0) * w as f32).max(1.0) as u32,
                h: ((fy1 - fy0) * h as f32).max(1.0) as u32,
            };
            if self.book.apply_op(id, op) {
                applied += 1;
            }
        }
        if applied > 0 {
            self.status = Some(format!("{}・トリミングを適用", self.scope_label()));
        }
        self.render_dims.clear();
        cx.notify();
    }

    /// スポット除去: クリック位置を正規化し、適用範囲の各ページへ適用する
    fn apply_spot(&mut self, anchor: usize, x: u32, y: u32, cx: &mut Context<Self>) {
        let Some(aid) = self.page_at(anchor) else { return };
        let (aw, ah) = self.page_render_dims(aid);
        let fx = x as f32 / aw.max(1) as f32;
        let fy = y as f32 / ah.max(1) as f32;
        let radius_frac = self.params.spot_radius as f32 / aw.max(1) as f32;
        let mut applied = 0;
        for i in self.scope_indices() {
            let Some(id) = self.page_at(i) else { continue };
            let (w, h) = self.page_render_dims(id);
            let op = EditOp::SpotRemove {
                x: (fx * w as f32).min(w.saturating_sub(1) as f32) as u32,
                y: (fy * h as f32).min(h.saturating_sub(1) as f32) as u32,
                radius: (radius_frac * w as f32).round().max(1.0) as u32,
            };
            if self.book.apply_op(id, op) {
                applied += 1;
            }
        }
        if applied > 0 {
            self.status = Some(format!("{}・スポット除去を適用", self.scope_label()));
        }
        self.render_dims.clear();
        cx.notify();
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

    // ---- キャンバス（マウス）操作 ----

    /// ツールバー領域の合計高さ（パラメータ行の有無で変わる）
    fn toolbar_height(&self) -> f32 {
        TOOLBAR_R1_H + if self.tool.has_params() { TOOLBAR_PARAM_H } else { 0.0 }
    }

    /// キャンバス領域（ウィンドウ座標）。描画とマウス座標変換で共用。
    fn canvas_bounds(&self, window: &mut Window) -> Bounds<Pixels> {
        let bounds_size = window.bounds().size;
        let h = (f32::from(bounds_size.height) - HEADER_H - self.toolbar_height() - FOOTER_H).max(0.0);
        Bounds {
            origin: Point::new(px(0.0), px(HEADER_H)),
            size: size(px(f32::from(bounds_size.width)), px(h)),
        }
    }

    /// 表示中ページのタイル矩形（ウィンドウ座標）。flex レイアウトと同じ計算。
    fn tile_rects(&self, window: &mut Window) -> Vec<(usize, Bounds<Pixels>)> {
        let count = self.page_count();
        if count == 0 {
            return Vec::new();
        }
        let cb = self.canvas_bounds(window);
        let n = self.visible_len();
        let slot = self.current_slot();
        if slot.len() != n {
            return Vec::new();
        }
        let inner_w = (f32::from(cb.size.width) - CANVAS_PAD * 2.0).max(0.0);
        let tile_w = (inner_w - TILE_GAP * (n as f32 - 1.0)) / n as f32;
        let tile_h = (f32::from(cb.size.height) - CANVAS_PAD * 2.0).max(0.0);
        (0..n)
            .map(|i| {
                let x = f32::from(cb.origin.x) + CANVAS_PAD + i as f32 * (tile_w + TILE_GAP);
                let y = f32::from(cb.origin.y) + CANVAS_PAD;
                (
                    slot[i],
                    Bounds {
                        origin: Point::new(px(x), px(y)),
                        size: size(px(tile_w), px(tile_h)),
                    },
                )
            })
            .collect()
    }

    /// ウィンドウ座標 → (ページ index, 画像ピクセル x, y)。ページ外なら None。
    fn point_to_image(&mut self, p: Point<Pixels>, window: &mut Window) -> Option<(usize, u32, u32)> {
        let (px, py) = (f32::from(p.x), f32::from(p.y));
        for (index, rect) in self.tile_rects(window) {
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

    fn canvas_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.page_count() == 0 {
            return;
        }
        match self.tool {
            Tool::Rotate => {
                // ツールを選んでいないときはページを選択（単独表示切替の対象）
                if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                    self.selected = Some(index);
                    cx.notify();
                }
            }
            Tool::Crop => {
                if let Some((index, _, _)) = self.point_to_image(ev.position, window) {
                    self.drag = Some(DragState {
                        page_index: index,
                        start: ev.position,
                        current: ev.position,
                    });
                    cx.notify();
                }
            }
            Tool::SpotRemove => {
                if let Some((index, x, y)) = self.point_to_image(ev.position, window) {
                    self.apply_spot(index, x, y, cx);
                }
            }
            _ => {}
        }
    }

    fn canvas_mouse_move(&mut self, ev: &MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(drag) = &mut self.drag {
            drag.current = ev.position;
            cx.notify();
        }
    }

    fn canvas_mouse_up(&mut self, ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else { return };
        if self.tool != Tool::Crop {
            return;
        }
        if let (Some((_, x0, y0)), Some((_, x1, y1))) = (
            self.point_to_image(drag.start, window),
            self.point_to_image(ev.position, window),
        ) {
            if x0.abs_diff(x1) >= 8 && y0.abs_diff(y1) >= 8 {
                self.apply_crop(drag.page_index, x0, y0, x1, y1, cx);
            }
        }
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

    // ---- アクションハンドラ ----

    fn next_page(&mut self, _: &NextPage, _: &mut Window, cx: &mut Context<Self>) {
        self.next();
        cx.notify();
    }

    fn prev_page(&mut self, _: &PrevPage, _: &mut Window, cx: &mut Context<Self>) {
        self.prev();
        cx.notify();
    }

    fn toggle_view(&mut self, _: &ToggleView, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_mode();
        cx.notify();
    }

    fn toggle_single_page(&mut self, _: &ToggleSingle, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_single_selected();
        cx.notify();
    }

    fn toggle_fit_mode(&mut self, _: &ToggleFitMode, _: &mut Window, cx: &mut Context<Self>) {
        self.fit_mode = if self.fit_mode == ImageFitMode::FitWindow {
            self.status = Some("表示: 原寸大（共通スケールなし）".to_string());
            ImageFitMode::ActualSize
        } else {
            self.status = Some("表示: ウインドウに合わせて縮小".to_string());
            ImageFitMode::FitWindow
        };
        cx.notify();
    }

    fn rotate_right(&mut self, _: &RotateRight, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_scoped(EditOp::Rotate { quarter_turns: 1 });
        cx.notify();
    }

    fn rotate_left(&mut self, _: &RotateLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_scoped(EditOp::Rotate { quarter_turns: -1 });
        cx.notify();
    }

    fn undo_page(&mut self, _: &UndoPage, _: &mut Window, cx: &mut Context<Self>) {
        self.undo_visible();
        cx.notify();
    }

    fn redo_page(&mut self, _: &RedoPage, _: &mut Window, cx: &mut Context<Self>) {
        self.redo_visible();
        cx.notify();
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
                SharedString::from(format!("pp. {}–{} / {}", slot[0] + 1, slot[1] + 1, count))
            } else {
                SharedString::from(format!("p. {} / {}", slot[0] + 1, count))
            }
        };
        let mode_label = match self.mode {
            ViewMode::Spread => "見開き",
            ViewMode::Single => "単ページ",
        };

        div()
            .size_full()
            .bg(rgb(BG_WINDOW))
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::next_page))
            .on_action(cx.listener(Self::prev_page))
            .on_action(cx.listener(Self::toggle_view))
            .on_action(cx.listener(Self::rotate_right))
            .on_action(cx.listener(Self::rotate_left))
            .on_action(cx.listener(Self::undo_page))
            .on_action(cx.listener(Self::redo_page))
            .on_action(cx.listener(Self::toggle_single_page))
            .on_action(cx.listener(Self::toggle_fit_mode))
            .child(header(
                self.title.clone(),
                page_info,
                SharedString::from(mode_label),
            ))
            .child(canvas(self, window, cx))
            .child(toolbar(self, cx))
            .child(footer())
    }
}

/// 上バー: タイトル | ページ情報・モード
fn header(
    title: SharedString,
    page_info: SharedString,
    mode_label: SharedString,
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
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().text_base().text_color(rgb(FG)).child(title))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("スキャン本 見開きエディタ")),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(div().text_sm().text_color(rgb(ACCENT)).child(page_info))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child(mode_label)),
        )
}

/// 中央: ページ表示領域（見開き 2 枚 or 単ページ 1 枚、各ページに番号バッジ）。
/// クリック/ドラッグは選択中ツールに応じて処理する（トリミング・スポット除去）。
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
                    .child("画像ファイルまたはディレクトリを引数で指定してください\n例: spread.exe C:\\books\\manga\\"),
            )
            .into_any_element();
    }

    let ids: Vec<(usize, PageId)> = this
        .current_slot()
        .into_iter()
        .filter_map(|i| this.page_at(i).map(|id| (i, id)))
        .collect();

    // 全ページ共通の表示スケール（原寸 = 1.0 / フィット = 基準ページ基準）
    let scale = this.display_scale(window);

    let mut row = div()
        .relative()
        .flex()
        .flex_1()
        .flex_row()
        .min_h_0()
        .gap_1()
        .px_2()
        .py_2()
        .on_mouse_down(MouseButton::Left, cx.listener(SpreadWindow::canvas_mouse_down))
        .on_mouse_up(MouseButton::Left, cx.listener(SpreadWindow::canvas_mouse_up))
        .on_mouse_move(cx.listener(SpreadWindow::canvas_mouse_move));
    for (index, id) in ids {
        let image = this.page_image(id).unwrap();
        let (img_w, img_h) = this.page_render_dims(id);
        let selected = this.selected == Some(index);
        row = row.child(page_tile(index, image, selected, scale, img_w, img_h));
    }

    // トリミング中の範囲表示（キャンバス座標系）
    if this.tool == Tool::Crop {
        if let Some(drag) = &this.drag {
            row = row.child(crop_overlay(drag));
        }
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

/// 1 ページ分のタイル。画像は共通スケール（scale × ピクセル寸法）で中央に表示し、
/// タイルからはみ出す分はクリップする。selected のときアクセント色の枠線でハイライトする。
fn page_tile(
    page_index: usize,
    image: Arc<RenderImage>,
    selected: bool,
    scale: f32,
    img_w: u32,
    img_h: u32,
) -> impl IntoElement {
    let w = (img_w as f32 * scale).max(1.0);
    let h = (img_h as f32 * scale).max(1.0);
    div()
        .flex_1()
        .min_w_0()
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgb(BG_CANVAS))
        .rounded_sm()
        .overflow_hidden()
        .border_2()
        .border_color(rgb(if selected { ACCENT } else { BG_CANVAS }))
        .child(img(image).w(px(w)).h(px(h)).object_fit(ObjectFit::Fill))
        .child(
            div()
                .absolute()
                .bottom(px(6.0))
                .right(px(10.0))
                .px_1_5()
                .rounded_sm()
                .bg(rgba(0x00000099))
                .text_xs()
                .text_color(rgb(0xffffff))
                .child(format!("{}", page_index + 1)),
        )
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
                .child("←/→・PgUp/PgDn・Space: ページ | V: 見開き/単ページ | U/Shift+U: undo/redo | Ctrl+Q: 終了"),
        )
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("GPUI"))
}

/// ツールバーのボタン。active のときアクセント色でハイライトする。
/// クリックを取るため状態付き（id 付き）要素にする。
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

/// 適用範囲の選択（表示中 / 全ページ）
fn scope_control(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("適用範囲"))
        .child(tool_button(
            "scope-vis",
            "表示中",
            this.scope == ApplyScope::Visible,
            cx,
            |this, _ev, _w, cx| {
                this.scope = ApplyScope::Visible;
                cx.notify();
            },
        ))
        .child(tool_button(
            "scope-all",
            "全ページ",
            this.scope == ApplyScope::All,
            cx,
            |this, _ev, _w, cx| {
                this.scope = ApplyScope::All;
                cx.notify();
            },
        ))
}

/// 編集ツールの選択ボタン群
fn tool_group(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let mut group = div().flex().flex_row().items_center().gap_1();
    for tool in [
        Tool::Rotate,
        Tool::Deskew,
        Tool::Crop,
        Tool::Level,
        Tool::Denoise,
        Tool::SpotRemove,
    ] {
        group = group.child(tool_button(
            tool.id(),
            tool.label(),
            this.tool == tool,
            cx,
            move |this, _ev, _w, cx| {
                this.set_tool(tool);
                cx.notify();
            },
        ));
    }
    group
}

/// パラメータ行（ツール選択中のみ表示）。値調整と適用を行う。
fn param_row(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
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
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("角度"))
                .child(stepper("dk-m1", "−1°", ParamNudge::Deskew(-1.0), cx))
                .child(stepper("dk-m01", "−0.1°", ParamNudge::Deskew(-0.1), cx))
                .child(param_value(format!("{:.1}°", this.params.deskew_deg)))
                .child(stepper("dk-p01", "+0.1°", ParamNudge::Deskew(0.1), cx))
                .child(stepper("dk-p1", "+1°", ParamNudge::Deskew(1.0), cx));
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
                    .child("ページ上をドラッグして範囲指定（リリースで適用）"),
            );
        }
        Tool::Rotate => {}
    }

    if matches!(this.tool, Tool::Deskew | Tool::Level | Tool::Denoise) {
        row = row.child(tool_button("apply", "適用", true, cx, |this, _ev, _w, cx| {
            this.apply_param_tool(cx);
        }));
    }
    row = row.child(div().flex_1());
    if let Some(status) = &this.status {
        row = row.child(div().text_xs().text_color(rgb(FG_DIM)).child(status.clone()));
    }
    row.into_any_element()
}

/// 「単独表示/見開きに戻す」トグル。選択中ページが対象。
fn single_toggle_button(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let label = match this
        .selected
        .and_then(|i| this.page_at(i))
        .and_then(|id| this.book.page(id))
    {
        Some(page) if page.is_single_display() => "見開きに戻す",
        _ => "単独表示",
    };
    tool_button("toggle-single", label, false, cx, |this, _ev, _w, cx| {
        this.toggle_single_selected();
        cx.notify();
    })
}

/// 表示方法（フィット / 原寸）と縮小基準ページの指定コントロール
fn display_control(this: &mut SpreadWindow, cx: &mut Context<SpreadWindow>) -> impl IntoElement {
    let basis_text = match this.fit_basis {
        Some(b) => format!("基準: p.{}", b + 1),
        None => "基準: 自動（縦最大）".to_string(),
    };
    div()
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
            "set-basis",
            "このページを基準",
            false,
            cx,
            |this, _ev, _w, cx| match this.selected {
                Some(i) => {
                    // 同じページをもう一度押すと自動（縦最大）へ戻す
                    this.fit_basis = if this.fit_basis == Some(i) { None } else { Some(i) };
                    let label = match this.fit_basis {
                        Some(b) => format!("基準: p.{}", b + 1),
                        None => "基準: 自動（縦最大）".to_string(),
                    };
                    this.status = Some(format!("縮小基準を {} に設定", label));
                    cx.notify();
                }
                None => {
                    this.status = Some("ページをクリックして選択してください".to_string());
                    cx.notify();
                }
            },
        ))
        .child(div().text_xs().text_color(rgb(FG_DIM)).child(basis_text))
}

/// 編集ツールバー: 適用範囲・表示・ツール・undo/redo（+ パラメータ行）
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
            .child(scope_control(this, cx))
            .child(display_control(this, cx))
            .child(tool_group(this, cx))
            .child(single_toggle_button(this, cx))
            .child(div().flex_1())
            .child(tool_button("undo", "戻す", false, cx, |this, _ev, _w, cx| {
                this.undo_visible();
                cx.notify();
            }))
            .child(tool_button("redo", "やり直し", false, cx, |this, _ev, _w, cx| {
                this.redo_visible();
                cx.notify();
            })),
    );

    if this.tool.has_params() {
        bar = bar.child(param_row(this, cx));
    }
    bar.into_any_element()
}

/// DynamicImage を GPUI の表示画像へ変換する（RenderImage は BGRA を期待）。
fn to_render_image(image: &image::DynamicImage) -> RenderImage {
    let mut data = image.to_rgba8();
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    RenderImage::new(vec![image::Frame::new(data)])
}

// ---- 本の読み込み ----

fn load_book(args: &[PathBuf]) -> (Book, SharedString) {
    let mut files: Vec<PathBuf> = Vec::new();
    for arg in args {
        if arg.is_dir() {
            match std::fs::read_dir(arg) {
                Ok(entries) => files.extend(entries.filter_map(|e| e.ok()).map(|e| e.path())),
                Err(e) => eprintln!("[spread] ディレクトリを読めません: {} ({e})", arg.display()),
            }
        } else {
            files.push(arg.clone());
        }
    }
    files.retain(|p| is_image_file(p));
    files.sort_by(|a, b| {
        natural_cmp(
            a.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            b.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        )
    });

    let title = args
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Book".to_string());

    let mut book = Book::new(title.clone());
    for path in &files {
        match image::open(path) {
            Ok(img) => {
                book.add_page(img);
            }
            Err(e) => eprintln!("[spread] 画像を開けません: {} ({e})", path.display()),
        }
    }
    if files.is_empty() && !args.is_empty() {
        eprintln!("[spread] 画像が見つかりませんでした");
    }
    (book, title.into())
}

fn is_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tif" | "tiff"
            )
        })
}

/// 自然順比較: 連続する数字を桁数→数値で比較する（page10 > page2 になる）。
fn natural_cmp(a: &str, b: &str) -> Ordering {
    fn take_digits(it: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
        let mut digits = String::new();
        while let Some(&c) = it.peek() {
            if c.is_ascii_digit() {
                digits.push(c);
                it.next();
            } else {
                break;
            }
        }
        digits
    }

    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(da), Some(db)) if da.is_ascii_digit() && db.is_ascii_digit() => {
                let na = take_digits(&mut ia);
                let nb = take_digits(&mut ib);
                let (sa, sb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                match sa.len().cmp(&sb.len()) {
                    Ordering::Equal => match sa.cmp(sb) {
                        Ordering::Equal => {} // "01" vs "1" などは次の文字へ
                        other => return other,
                    },
                    other => return other,
                }
            }
            (Some(ca), Some(cb)) => {
                match ca.cmp(cb) {
                    Ordering::Equal => {}
                    other => return other,
                }
                ia.next();
                ib.next();
            }
        }
    }
}

/// 起動デバッグ用の簡易ログ（本番では無効・後で削除する）。
fn dbg_log(label: &str, msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(r"C:\temp\spread-debug.log")
    {
        let _ = writeln!(f, "[{label}] {msg}");
        let _ = f.flush();
    }
}

fn main() {
    eprintln!("SPREAD-DEBUG: main reached");
    std::panic::set_hook(Box::new(|info| {
        dbg_log("panic", &info.to_string());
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
        ]);

        let bounds = Bounds::centered(None, size(px(1200.0), px(800.0)), cx);
        match cx.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Spread".into()),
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