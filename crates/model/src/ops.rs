use image::{DynamicImage, RgbImage, Rgba, RgbaImage, imageops};
use imageproc::geometric_transformations::{Interpolation, rotate_about_center};
use serde::{Deserialize, Serialize};

/// ページ画像に対する非破壊編集操作。
///
/// 元画像は書き換えず、この操作の列が履歴に記録され、表示・エクスポート時に
/// 元画像へ先頭から適用される。プロジェクト保存のため serde 対応。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EditOp {
    /// 90° 単位の回転（0 は無操作）。
    Rotate { quarter_turns: i32 },
    /// スキャンの傾き補正。正の値は時計回り。
    /// fill は回転で四辺にできる隙間の埋め方（旧 .miho は None として読み込む）。
    Deskew {
        degrees: f64,
        #[serde(default)]
        fill: EdgeFill,
    },
    /// 指定矩形（x, y, w, h）で切り出し。
    Crop { x: u32, y: u32, w: u32, h: u32 },
    /// レベル補正: 黒点・白点のリマップとガンマ（1.0 でガンマなし）。
    Level { black: u8, white: u8, gamma: f32 },
    /// メディアンフィルタによるノイズ除去。strength は窓半径 (1..=4)。
    Denoise { strength: u8 },
    /// スポット除去: 指定円の周囲（リング）の中央値で円内を埋める。
    SpotRemove { x: u32, y: u32, radius: u32 },
    /// 指定サイズへの拡大縮小（縦横比を無視して width×height に変形）。
    Resize { width: u32, height: u32 },
    /// 地色統一: フリーハンド範囲（poly、正規化座標 0..1）内の全画素を
    /// 基点色 base へ strength だけ引き寄せる（pixel' = base*strength + pixel*(1-strength)）。
    /// exclude に近い色の画素（除外色）は引き寄せない。
    PullToBase {
        base: [u8; 3],
        poly: Vec<(f32, f32)>,
        strength: f32,
        /// 除外色（複数可）。この色に近い画素は適用値を上げても変化しない。
        #[serde(default)]
        exclude: Vec<[u8; 3]>,
    },
    /// 透かし除去: 正規化矩形 (x, y, w, h) 内の透かし（α グリッド、行優先・u8）
    /// を、マスク外からオニオンピール拡散で埋める。strength はブレンド係数 0..1。
    /// 透かしが写っていないページ（矩形の紙地からの偏差が小さいページ）は no-op。
    WatermarkRemove {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        grid_w: u32,
        grid_h: u32,
        alpha: Vec<u8>,
        strength: f32,
    },
    /// 隙間埋め: 正規化矩形 (x0, y0)-(x1, y1) の帯を、dir 側の端まわりの色で行ごとに塗りつぶす。
    /// 見開きの谷側の余白（画像内の余白 + タイル間の帯）をページ内容側の端の色で埋め、
    /// 2 ページをつながって見せる。色は適用時にそのページの端列から取る（op は矩形と向きだけを持つ）。
    GapFill {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        dir: GapFillDir,
    },
    /// 縦位置整列: ページ内容全体を上下へ移動し、移動元側に白を残す（縦位置のアライメント）。
    /// dy は正規化座標（-1..1、正 = 内容を下方向へ移動 = 上端に白帯ができる）。
    /// キャンバスサイズは元と同じ（シフトではみ出した部分は切り捨て）。
    AlignShift { dy: f32 },
    /// 湾曲補正: 綴じ側の反りで曲がった線を水平に直す。
    /// 検出した「列ごとのシフト」（正規化 -1..1、正 = 内容を下方向へシフト）を持ち、
    /// 適用時に各画素列をその量だけ上下に動かす（列間は幅へ線形補間）。
    /// キャンバスサイズは元と同じ（はみ出した部分は切り捨て・空いた側は白）。
    /// シフトは高さの ±[`WARP_MAX_SHIFT`] でクランプされる。
    WarpV {
        /// 列ごとのシフト（正規化・長さは任意。適用時に画素列へ線形補間）
        dy: Vec<f32>,
    },
    /// 陰影除去: ポリゴン群（polys、各正規化座標 0..1）内の「基準色 base に似ていて暗い」
    /// 画素を、影の濃さに応じた倍率（base の輝度 ÷ 画素の輝度、上限 [`SHADOW_MAX_GAIN`]）
    /// で明るくして base と同じ明るさへ復元する。各チャンネルへ同じ倍率なので色あいは保持。
    /// 基準色と大きく異なる色（文字・図）や極端に暗い画素・基準色より明るい画素は変化しない。
    /// strength は補正率 0..1（1 回で紙らしい画素をほぼ復元、押し直しで収束）。
    ShadowRemove {
        base: [u8; 3],
        polys: Vec<Vec<(f32, f32)>>,
        strength: f32,
    },
}

/// デスキュー回転で四辺（特に四隅）にできる隙間の埋め方。
/// 傾き補正は同一キャンバス内で回転するため、回転角ぶんの三角形が元画像の外側になる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum EdgeFill {
    /// 埋めない（外側は白のまま。従来の動作）
    #[default]
    None,
    /// 端の画素を外側へ引き伸ばす（最も近い端の色を複製）
    Stretch,
    /// 端を鏡像で延長する（境界を折り返して連続させる）
    Mirror,
    /// 端付近の紙色（行ごとの中央値）で塗る（文字を伸ばさない・鏡写しにしない）
    Paper,
}

impl EdgeFill {
    /// UI 表示用の短いラベル。
    pub fn label(self) -> &'static str {
        match self {
            EdgeFill::None => "なし",
            EdgeFill::Stretch => "伸ばす",
            EdgeFill::Mirror => "鏡像",
            EdgeFill::Paper => "紙色",
        }
    }

    /// 切替順（なし → 伸ばす → 鏡像 → 紙色 → なし）。
    pub fn next(self) -> Self {
        match self {
            EdgeFill::None => EdgeFill::Stretch,
            EdgeFill::Stretch => EdgeFill::Mirror,
            EdgeFill::Mirror => EdgeFill::Paper,
            EdgeFill::Paper => EdgeFill::None,
        }
    }
}

/// 湾曲補正のシフト上限（高さの 20%。これを超えるシフトは検出ミスとみなしてクランプ）。
pub const WARP_MAX_SHIFT: f32 = 0.2;

/// 隙間埋めの塗る向き。FillRight = 帯の左端（内容側）の色を右方向へ複製、
/// FillLeft = 帯の右端（内容側）の色を左方向へ複製。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GapFillDir {
    FillRight,
    FillLeft,
}

/// 除外色とみなす色差のしきい値（各 RGB チャンネルの差の最大値がこの値以内）。
const PULL_EXCLUDE_TOL: u8 = 48;
/// 陰影除去: 補正倍率の上限（基準色の輝度 ÷ 画素の輝度。これを超える倍率はノイズ強調になるためクランプ）。
const SHADOW_MAX_GAIN: f32 = 4.0;
/// 陰影除去: 基準色の輝度のこの割合より暗い画素は「内容（文字など）」とみなして補正しない。
/// （影でここまで暗くなる紙は稀で、深すぎる暗部はノイズ強調の原因になるため）。
const SHADOW_MIN_LUM_RATIO: f32 = 0.35;

impl EditOp {
    /// UI 表示用のラベル。
    pub fn label(&self) -> String {
        match self {
            EditOp::Rotate { quarter_turns } => {
                format!("回転 {}°", quarter_turns.rem_euclid(4) * 90)
            }
            EditOp::Deskew { degrees, fill } => {
                let base = format!("デスキュー {:.1}°", degrees);
                if *fill == EdgeFill::None {
                    base
                } else {
                    format!("{base}（端: {}）", fill.label())
                }
            }
            EditOp::Crop { w, h, .. } => format!("トリミング {}×{}", w, h),
            EditOp::Level { black, white, .. } => format!("レベル補正 {}-{}", black, white),
            EditOp::Denoise { strength } => format!("ノイズ除去 {}", strength),
            EditOp::SpotRemove { .. } => "スポット除去".to_string(),
            EditOp::Resize { width, height } => format!("リサイズ {}×{}", width, height),
            EditOp::PullToBase { strength, .. } => format!("地色統一 {:.0}%", strength * 100.0),
            EditOp::WatermarkRemove { strength, .. } => {
                format!("透かし除去 {:.0}%", strength * 100.0)
            }
            EditOp::GapFill { .. } => "隙間埋め".to_string(),
            EditOp::AlignShift { dy } => format!("縦整列 {:+.1}%", dy * 100.0),
            EditOp::WarpV { dy, .. } => {
                let max = dy.iter().map(|d| d.abs()).fold(0.0f32, f32::max);
                format!("湾曲補正（最大 {:+.1}%）", max * 100.0)
            }
            EditOp::ShadowRemove { strength, .. } => {
                format!("陰影除去 {:.0}%", strength * 100.0)
            }
        }
    }

    /// 画像へ適用する。size が変わらない操作もあれば、変わる操作もある。
    pub fn apply(&self, img: &mut DynamicImage) {
        match self {
            EditOp::Rotate { quarter_turns } => match quarter_turns.rem_euclid(4) {
                1 => *img = img.rotate90(),
                2 => *img = img.rotate180(),
                3 => *img = img.rotate270(),
                _ => {}
            },
            EditOp::Deskew { degrees, fill } => {
                if degrees.abs() > f64::EPSILON {
                    if *fill == EdgeFill::None {
                        // imageproc の rotate_about_center はラジアン指定・ImageBuffer 入力
                        let theta = (*degrees as f32).to_radians();
                        let rotated = rotate_about_center(
                            &img.to_rgba8(),
                            theta,
                            Interpolation::Bilinear,
                            RGBA_WHITE,
                        );
                        *img = DynamicImage::ImageRgba8(rotated);
                    } else {
                        let theta = (*degrees as f32).to_radians();
                        *img = DynamicImage::ImageRgba8(rotate_with_fill(
                            &img.to_rgba8(),
                            theta,
                            *fill,
                        ));
                    }
                }
            }
            EditOp::Crop { x, y, w, h } => {
                let (iw, ih) = (img.width(), img.height());
                let x = (*x).min(iw.saturating_sub(1));
                let y = (*y).min(ih.saturating_sub(1));
                let w = (*w).min(iw - x);
                let h = (*h).min(ih - y);
                if w > 0 && h > 0 {
                    // DynamicImage の crop は Rgba8 に正規化される
                    *img = DynamicImage::ImageRgba8(imageops::crop_imm(img, x, y, w, h).to_image());
                }
            }
            EditOp::Level { black, white, gamma } => apply_level(img, *black, *white, *gamma),
            EditOp::Denoise { strength } => {
                if *strength > 0 {
                    *img = DynamicImage::ImageRgb8(median_filter_rgb(
                        &img.to_rgb8(),
                        (*strength).clamp(1, 4) as u32,
                    ));
                }
            }
            EditOp::SpotRemove { x, y, radius } => apply_spot_remove(img, *x, *y, *radius),
            EditOp::Resize { width, height } => {
                if *width > 0 && *height > 0 {
                    *img = img.resize_exact(
                        *width,
                        *height,
                        image::imageops::FilterType::Triangle,
                    );
                }
            }
            EditOp::PullToBase { base, poly, strength, exclude } => {
                apply_pull_to_base(img, *base, poly, *strength, exclude);
            }
            EditOp::WatermarkRemove { x, y, w, h, grid_w, grid_h, alpha, strength } => {
                crate::watermark::apply_watermark_remove(
                    img, *x, *y, *w, *h, *grid_w, *grid_h, alpha, *strength,
                );
            }
            EditOp::GapFill { x0, y0, x1, y1, dir } => {
                apply_gap_fill(img, *x0, *y0, *x1, *y1, *dir);
            }
            EditOp::AlignShift { dy } => apply_align_shift(img, *dy),
            EditOp::WarpV { dy } => apply_warp_v(img, dy),
            EditOp::ShadowRemove { base, polys, strength } => {
                apply_shadow_remove(img, *base, polys, *strength);
            }
        }
    }
}

/// デスキュー回転 + 端の隙間埋め。中心・回転方向は imageproc の rotate_about_center と
/// 同じ（中心 = 画像寸法 / 2、正の角度は時計回り）。出力画素から元画像座標を逆算し、
/// 元画像の外側になる画素を fill に従って埋める。出力寸法は元と同じ。
fn rotate_with_fill(src: &RgbaImage, theta: f32, fill: EdgeFill) -> RgbaImage {
    let (w, h) = src.dimensions();
    let mut out = RgbaImage::new(w, h);
    if w < 2 || h < 2 {
        return src.clone();
    }
    let (s, c) = theta.sin_cos();
    let cx = w as f32 / 2.0;
    let cy = h as f32 / 2.0;
    let max_x = (w - 1) as f32;
    let max_y = (h - 1) as f32;
    // 紙色を取る帯の幅（ページ端のごく内側）。広すぎると文字を拾う
    let sample_w = ((w.min(h) as f32) * 0.02).clamp(4.0, 32.0) as u32;
    // 元画像の外側を参照する画素（紙色モードの 2 パス目で埋める）
    let mut gap = vec![false; w as usize * h as usize];

    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            // dst → src（rotate_about_center の逆写像）
            let sx = cx + c * dx + s * dy;
            let sy = cy - s * dx + c * dy;
            let inside = sx >= 0.0 && sx <= max_x && sy >= 0.0 && sy <= max_y;
            if fill == EdgeFill::Paper && !inside {
                gap[y as usize * w as usize + x as usize] = true;
                continue;
            }
            let (px, py) = match fill {
                EdgeFill::None => (sx, sy),
                EdgeFill::Stretch => (sx.clamp(0.0, max_x), sy.clamp(0.0, max_y)),
                EdgeFill::Mirror => (reflect_coord(sx, max_x), reflect_coord(sy, max_y)),
                EdgeFill::Paper => (sx, sy),
            };
            out.put_pixel(x, y, sample_bilinear(src, px, py));
        }
    }

    if fill == EdgeFill::Paper {
        fill_paper_gaps(&mut out, &gap, w, h, sample_w);
    }
    out
}

/// 座標を 0..=max の範囲へ鏡像で折り返す（境界で連続させる）。
fn reflect_coord(v: f32, max: f32) -> f32 {
    if max <= 0.0 {
        return 0.0;
    }
    let period = max * 2.0;
    let t = v.rem_euclid(period);
    if t > max { period - t } else { t }
}

/// バイリニア補間。座標は 0..=max にクランプし、隣接画素も端で複製する
/// （境界で白が混ざる縞を作らない）。
fn sample_bilinear(img: &RgbaImage, x: f32, y: f32) -> Rgba<u8> {
    let (w, h) = img.dimensions();
    let x = x.clamp(0.0, (w - 1) as f32);
    let y = y.clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let p00 = img.get_pixel(x0, y0).0;
    let p10 = img.get_pixel(x1, y0).0;
    let p01 = img.get_pixel(x0, y1).0;
    let p11 = img.get_pixel(x1, y1).0;
    let mut out = [255u8; 4];
    for (ch, o) in out.iter_mut().enumerate() {
        let top = p00[ch] as f32 * (1.0 - fx) + p10[ch] as f32 * fx;
        let bottom = p01[ch] as f32 * (1.0 - fx) + p11[ch] as f32 * fx;
        *o = (top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8;
    }
    Rgba(out)
}

/// 紙色モード: 行ごとに有効範囲（元画像の内側）の左右端から紙色を中央値で求め、
/// その行の左右の隙間を同じ色で塗る。有効画素が無い行は他の行の紙色で埋める。
fn fill_paper_gaps(out: &mut RgbaImage, gap: &[bool], w: u32, h: u32, sample_w: u32) {
    let is_gap = |x: u32, y: u32| gap[y as usize * w as usize + x as usize];
    let mut fallback: Option<Rgba<u8>> = None;
    for y in 0..h {
        let first = (0..w).find(|&x| !is_gap(x, y));
        let last = (0..w).rev().find(|&x| !is_gap(x, y));
        let (Some(x0), Some(x1)) = (first, last) else {
            continue;
        };
        let left = paper_color(out, y, x0, x1, sample_w, true);
        let right = paper_color(out, y, x0, x1, sample_w, false);
        if fallback.is_none() {
            fallback = Some(left);
        }
        for x in 0..x0 {
            out.put_pixel(x, y, left);
        }
        for x in (x1 + 1)..w {
            out.put_pixel(x, y, right);
        }
    }
    if let Some(color) = fallback {
        for y in 0..h {
            for x in 0..w {
                if is_gap(x, y) {
                    out.put_pixel(x, y, color);
                }
            }
        }
    }
}

/// 有効範囲 [x0, x1] の左右端から sample_w 画素の中央値色を取る（左端 or 右端）。
fn paper_color(
    img: &RgbaImage,
    y: u32,
    x0: u32,
    x1: u32,
    sample_w: u32,
    left: bool,
) -> Rgba<u8> {
    let (start, end) = if left {
        (x0, (x0 + sample_w.saturating_sub(1)).min(x1))
    } else {
        (x1.saturating_sub(sample_w.saturating_sub(1)), x1)
    };
    let mut ch = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for x in start..=end {
        let p = img.get_pixel(x, y).0;
        for (k, v) in ch.iter_mut().enumerate() {
            v.push(p[k]);
        }
    }
    let mut out = [255u8; 4];
    for (k, v) in ch.iter_mut().enumerate() {
        v.sort_unstable();
        out[k] = v[v.len() / 2];
    }
    Rgba(out)
}

/// 地色統一: 正規化座標の多角形（poly）内の画素を base へ strength だけ引き寄せる。
/// 除外色（exclude のいずれかに各チャンネル差 PULL_EXCLUDE_TOL 以内）の画素は変化しない。
fn apply_pull_to_base(
    img: &mut DynamicImage,
    base: [u8; 3],
    poly: &[(f32, f32)],
    strength: f32,
    exclude: &[[u8; 3]],
) {
    if strength <= 0.0 {
        return;
    }
    let (w, h) = (img.width(), img.height());
    if w < 2 || h < 2 {
        return;
    }
    // RGBA で一度に処理（他操作と同じく Rgba8 に正規化される）
    let mut rgba = img.to_rgba8();
    let stride = rgba.width() as usize * 4;
    // DerefMut で生バッファ（Rgba8 は 1 画素 4 バイト連続）を直接触る
    let raw: &mut [u8] = &mut *rgba;
    let strength = strength.clamp(0.0, 1.0) as f32;
    for_each_pixel_in_poly(poly, w, h, |x, y| {
        let o = y as usize * stride + x as usize * 4;
        let p = [raw[o], raw[o + 1], raw[o + 2]];
        // 除外色に近い画素は引き寄せない（適用値を上げても変わらない）
        if is_excluded(p, exclude) {
            return;
        }
        raw[o] = pull_blend(p[0], base[0], strength);
        raw[o + 1] = pull_blend(p[1], base[1], strength);
        raw[o + 2] = pull_blend(p[2], base[2], strength);
        // アルファは変化しない
    });
    *img = DynamicImage::ImageRgba8(rgba);
}

/// 正規化多角形（poly、各頂点 0..1）を画像寸法へスケールし、内部の各画素 (x, y) を f で処理する。
/// 効率のため、まず多角形を画素座標へスケールしてバウンディングボックスを取り、
/// 走査線ごとに辺との交差を数えて範囲内外を判定する（画素ごとの内外判定はしない）。
fn for_each_pixel_in_poly(
    poly: &[(f32, f32)],
    w: u32,
    h: u32,
    mut f: impl FnMut(u32, u32),
) {
    if poly.len() < 3 || w < 2 || h < 2 {
        return;
    }
    // 正規化座標 → 画素座標（画像の端にクランプ）
    let pts: Vec<(f32, f32)> = poly
        .iter()
        .map(|&(fx, fy)| {
            (
                (fx * w as f32).clamp(0.0, (w - 1) as f32),
                (fy * h as f32).clamp(0.0, (h - 1) as f32),
            )
        })
        .collect();
    let mut min_x = f32::MAX;
    let mut max_x = f32::MIN;
    let mut min_y = f32::MAX;
    let mut max_y = f32::MIN;
    for &(x, y) in &pts {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let x0 = (min_x.floor() as i64).max(0);
    let x1 = (max_x.ceil() as i64).min(w as i64 - 1);
    let y0 = (min_y.floor() as i64).max(0);
    let y1 = (max_y.ceil() as i64).min(h as i64 - 1);
    if x0 > x1 || y0 > y1 {
        return;
    }

    let n = pts.len();
    // 走査線ごとに辺との交差 X を求め、交差ペアの間を「範囲内」としてマークする
    // （even-odd 規則。画素ごとの内外判定はしない）
    let mut inside = vec![false; (x1 - x0 + 1) as usize];
    for y in y0..=y1 {
        let yf = y as f32 + 0.5;
        let mut intersections = Vec::with_capacity(n);
        for i in 0..n {
            let (x_a, y_a) = pts[i];
            let (x_b, y_b) = pts[(i + 1) % n];
            if (y_a <= yf && y_b > yf) || (y_b <= yf && y_a > yf) {
                let t = (yf - y_a) / (y_b - y_a);
                intersections.push(x_a + t * (x_b - x_a));
            }
        }
        intersections.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for pair in intersections.chunks(2) {
            if pair.len() < 2 {
                continue;
            }
            let start = (pair[0].ceil() as i64 - x0).max(0);
            let end = (pair[1].floor() as i64 - x0).min(inside.len() as i64 - 1);
            for k in start..=end {
                inside[k as usize] = true;
            }
        }
        for (k, &is_in) in inside.iter().enumerate() {
            if is_in {
                f(x0 as u32 + k as u32, y as u32);
            }
        }
    }
}

const RGBA_WHITE: image::Rgba<u8> = image::Rgba([255, 255, 255, 255]);

/// 陰影除去: polys（正規化多角形の複数）内の「基準色 base に似ていて暗い」画素を、
/// 影の濃さに応じた倍率（base の輝度 ÷ 画素の輝度、上限 SHADOW_MAX_GAIN）で明るくし、
/// base と同じ明るさへ復元する（各チャンネルへ同じ倍率なので色あいは保持）。
/// 補正量は基準色との類似度（各チャンネル差の大きさ、0..1）と strength で重み付けされ、
/// 影の濃淡には自動追従する（深い影ほど大きく明るくなる）。
/// 文字や図など base と大きく異なる色、極端に暗い画素（SHADOW_MIN_LUM_RATIO 未満）、
/// base より明るい画素は変化しない。
fn apply_shadow_remove(
    img: &mut DynamicImage,
    base: [u8; 3],
    polys: &[Vec<(f32, f32)>],
    strength: f32,
) {
    if strength <= 0.0 {
        return;
    }
    let (w, h) = (img.width(), img.height());
    if w < 2 || h < 2 {
        return;
    }
    let base_lum = luminance(base[0] as f32, base[1] as f32, base[2] as f32);
    if base_lum <= 1.0 {
        // 基準色が黒に近い場合は「暗い = 影」とみなせないため補正しない
        return;
    }
    let mut rgba = img.to_rgba8();
    let stride = rgba.width() as usize * 4;
    let raw: &mut [u8] = &mut *rgba;
    let strength = strength.clamp(0.0, 1.0);
    let (br, bg, bb) = (base[0] as f32, base[1] as f32, base[2] as f32);
    for poly in polys {
        for_each_pixel_in_poly(poly, w, h, |x, y| {
            let o = y as usize * stride + x as usize * 4;
            let (pr, pg, pb) = (raw[o] as f32, raw[o + 1] as f32, raw[o + 2] as f32);
            let lum = luminance(pr, pg, pb);
            // 影は「基準色より暗い」こと。明るい画素と極端に暗い画素（文字など）は対象外
            if lum >= base_lum || lum < base_lum * SHADOW_MIN_LUM_RATIO {
                return;
            }
            // 基準色との類似度（0..1）。各チャンネル差の最大値が 0 なら 1、255 なら 0
            let max_diff = (pr - br).abs().max((pg - bg).abs()).max((pb - bb).abs());
            let sim = (1.0 - max_diff / 255.0).clamp(0.0, 1.0);
            if sim <= 0.0 {
                return;
            }
            let gain = (base_lum / lum).min(SHADOW_MAX_GAIN);
            let w_eff = sim * strength;
            raw[o] = blend_gain(pr, gain, w_eff);
            raw[o + 1] = blend_gain(pg, gain, w_eff);
            raw[o + 2] = blend_gain(pb, gain, w_eff);
            // アルファは変化しない
        });
    }
    *img = DynamicImage::ImageRgba8(rgba);
}

/// Rec.601 輝度（0..255 相当）。
fn luminance(r: f32, g: f32, b: f32) -> f32 {
    0.299 * r + 0.587 * g + 0.114 * b
}

/// 補正: p を gain 倍（重み w でブレンド）= p * (1 + (gain - 1) * w)。丸めて 0..255 にクランプ。
fn blend_gain(p: f32, gain: f32, w: f32) -> u8 {
    (p * (1.0 + (gain - 1.0) * w)).round().clamp(0.0, 255.0) as u8
}

/// 画素が除外色（いずれかに各チャンネル差 PULL_EXCLUDE_TOL 以内）かどうか。
fn is_excluded(pixel: [u8; 3], exclude: &[[u8; 3]]) -> bool {
    exclude.iter().any(|e| {
        pixel[0].abs_diff(e[0]) <= PULL_EXCLUDE_TOL
            && pixel[1].abs_diff(e[1]) <= PULL_EXCLUDE_TOL
            && pixel[2].abs_diff(e[2]) <= PULL_EXCLUDE_TOL
    })
}

/// 地色統一のブレンド: pixel' = base*strength + pixel*(1-strength)。
fn pull_blend(pixel: u8, base: u8, strength: f32) -> u8 {
    ((base as f32) * strength + pixel as f32 * (1.0 - strength))
        .round()
        .clamp(0.0, 255.0) as u8
}

/// 各チャンネル独立のメディアンフィルタ（image 0.25 には median_filter が無いため自前）。
/// 窓は (2*radius+1)²、境界は窓内の有効ピクセルのみで中央値を取る。
/// 生バッファを直接走査する（get_pixel の画素ごとの関数呼び出しを避ける）。
fn median_filter_rgb(img: &RgbImage, radius: u32) -> RgbImage {
    let (w, h) = img.dimensions();
    let r = radius as i64;
    let stride = w as usize * 3;
    let in_raw = img.as_raw();
    let mut out = RgbImage::new(w, h);
    let out_raw: &mut [u8] = &mut *out;
    for y in 0..h {
        for x in 0..w {
            let mut chans = [Vec::new(), Vec::new(), Vec::new()];
            for dy in -r..=r {
                for dx in -r..=r {
                    let xx = x as i64 + dx;
                    let yy = y as i64 + dy;
                    if xx >= 0 && yy >= 0 && xx < w as i64 && yy < h as i64 {
                        let o = yy as usize * stride + xx as usize * 3;
                        chans[0].push(in_raw[o]);
                        chans[1].push(in_raw[o + 1]);
                        chans[2].push(in_raw[o + 2]);
                    }
                }
            }
            for c in 0..3 {
                chans[c].sort_unstable();
            }
            let o = y as usize * stride + x as usize * 3;
            out_raw[o] = chans[0][chans[0].len() / 2];
            out_raw[o + 1] = chans[1][chans[1].len() / 2];
            out_raw[o + 2] = chans[2][chans[2].len() / 2];
        }
    }
    out
}

/// 黒点 black を 0、白点 white を 255 にリマップし、ガンマ補正をかける。
/// ガンマの指数は 1/gamma（gamma > 1 で暗部が明るくなる）。
/// 生バッファを直接走査する（get_pixel + from_fn の画素ごとの関数呼び出しを避ける）。
fn apply_level(img: &mut DynamicImage, black: u8, white: u8, gamma: f32) {
    if black >= white {
        return;
    }
    let black = black as f32;
    let range = (white as f32 - black).max(1.0);
    let exponent = if gamma > 0.0 { 1.0 / gamma } else { 1.0 };
    let map = move |v: u8| -> u8 {
        let v = (v as f32 - black).clamp(0.0, 255.0) * 255.0 / range / 255.0;
        let v = v.powf(exponent);
        (v * 255.0).round().clamp(0.0, 255.0) as u8
    };

    let src = img.to_rgb8();
    let (w, h) = (src.width(), src.height());
    let in_raw = src.as_raw();
    let mut out = Vec::with_capacity(in_raw.len());
    for p in in_raw.chunks_exact(3) {
        out.push(map(p[0]));
        out.push(map(p[1]));
        out.push(map(p[2]));
    }
    *img = DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, out).unwrap());
}

/// 指定円（中心 x, y, 半径 radius）を、その周囲のリング状領域の中央値で塗りつぶす。
/// 生バッファを直接走査する（get_pixel/put_pixel の画素ごとの関数呼び出しを避ける）。
fn apply_spot_remove(img: &mut DynamicImage, x: u32, y: u32, radius: u32) {
    let r = radius.max(1) as i64;
    let mut rgb = img.to_rgb8();
    let (w, h) = (rgb.width(), rgb.height());
    let cx = (x as i64).min(w as i64 - 1).max(0);
    let cy = (y as i64).min(h as i64 - 1).max(0);
    let stride = w as usize * 3;
    let raw: &mut [u8] = &mut *rgb;

    let mut ring: Vec<(u8, u8, u8)> = Vec::new();
    let (x0, x1) = ((cx - 2 * r).max(0) as u32, ((cx + 2 * r).min(w as i64 - 1) as u32));
    let (y0, y1) = ((cy - 2 * r).max(0) as u32, ((cy + 2 * r).min(h as i64 - 1) as u32));
    for yy in y0..=y1 {
        for xx in x0..=x1 {
            let dx = xx as i64 - cx;
            let dy = yy as i64 - cy;
            let d = ((dx * dx + dy * dy) as f64).sqrt();
            if d > r as f64 && d <= 2.0 * r as f64 {
                let o = yy as usize * stride + xx as usize * 3;
                ring.push((raw[o], raw[o + 1], raw[o + 2]));
            }
        }
    }
    if ring.is_empty() {
        return;
    }
    let median = |idx: usize| -> u8 {
        let mut v: Vec<u8> = ring
            .iter()
            .map(|p| match idx {
                0 => p.0,
                1 => p.1,
                _ => p.2,
            })
            .collect();
        v.sort_unstable();
        v[v.len() / 2]
    };
    let fill = [median(0), median(1), median(2)];
    for yy in (cy - r).max(0) as u32..=(cy + r).min(h as i64 - 1) as u32 {
        for xx in (cx - r).max(0) as u32..=(cx + r).min(w as i64 - 1) as u32 {
            let dx = xx as i64 - cx;
            let dy = yy as i64 - cy;
            if dx * dx + dy * dy <= r * r {
                let o = yy as usize * stride + xx as usize * 3;
                raw[o] = fill[0];
                raw[o + 1] = fill[1];
                raw[o + 2] = fill[2];
            }
        }
    }
    *img = DynamicImage::ImageRgb8(rgb);
}

/// 隙間埋め: 正規化矩形 (x0, y0)-(x1, y1) の帯を、dir 側の端列の色で行ごとに塗りつぶす。
/// FillRight = 帯の左端（内容側）の列の色を右方向へ複製、FillLeft = 帯の右端の列の色を左方向へ複製。
/// 色はサンプル列全体を先に取り出し、各サンプルの ±2 行の中央値を取る（端のインク等のノイズ対策）。
/// 帯が 1px 未満（正規化座標の丸めで潰れた）・ページ外は no-op。帯の外には影響しない。
fn apply_gap_fill(img: &mut DynamicImage, x0: f32, y0: f32, x1: f32, y1: f32, dir: GapFillDir) {
    let (w, h) = (img.width(), img.height());
    if w < 2 || h == 0 {
        return;
    }
    let fx0 = (x0 * w as f32).clamp(0.0, (w - 1) as f32).round() as u32;
    let fx1 = (x1 * w as f32).clamp(0.0, (w - 1) as f32).round() as u32;
    let fy0 = (y0 * h as f32).clamp(0.0, (h - 1) as f32).round() as u32;
    let fy1 = (y1 * h as f32).clamp(0.0, (h - 1) as f32).round() as u32;
    if fx0 >= fx1 || fy0 >= fy1 {
        return;
    }
    // サンプル列 = 帯の内容側の外 1 列（塗りつぶしの影響を受けない）
    let src_x = match dir {
        GapFillDir::FillRight => fx0.saturating_sub(1),
        GapFillDir::FillLeft => (fx1 + 1).min(w - 1),
    };
    let mut rgba = img.to_rgba8();
    let stride = rgba.width() as usize * 4;
    // サンプル列を先に取り出しておく（行の塗り順に依存しない）
    let col: Vec<[u8; 4]> = {
        let raw: &[u8] = &*rgba;
        (0..h)
            .map(|y| {
                let o = y as usize * stride + src_x as usize * 4;
                [raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]
            })
            .collect()
    };
    let median5 = |mut v: [u8; 5]| {
        v.sort_unstable();
        v[2]
    };
    let raw: &mut [u8] = &mut *rgba;
    for y in fy0..=fy1 {
        let mut cs = [[0u8; 5], [0u8; 5], [0u8; 5]];
        for (k, dy) in (-2i64..=2).enumerate() {
            let yy = (y as i64 + dy).clamp(0, h as i64 - 1) as usize;
            cs[0][k] = col[yy][0];
            cs[1][k] = col[yy][1];
            cs[2][k] = col[yy][2];
        }
        let fill = [median5(cs[0]), median5(cs[1]), median5(cs[2])];
        // 帯の行を一括で塗る（アルファは変化しない）
        let o = y as usize * stride + fx0 as usize * 4;
        for (k, x) in (fx0..=fx1).enumerate() {
            let o = o + k * 4;
            raw[o] = fill[0];
            raw[o + 1] = fill[1];
            raw[o + 2] = fill[2];
        }
    }
    *img = DynamicImage::ImageRgba8(rgba);
}

/// 縦位置整列: ページ内容全体を dy（正規化・正 = 下方向）だけ上下へシフトし、
/// 移動元側を白で埋める。キャンバスサイズは不変で、はみ出した部分は切り捨て。
/// 行のコピーは生バッファの copy_within（memmove）で一括に行う。
fn apply_align_shift(img: &mut DynamicImage, dy: f32) {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return;
    }
    let shift = (dy.clamp(-1.0, 1.0) * h as f32).round() as i64;
    if shift == 0 {
        return;
    }
    let mut rgba = img.to_rgba8();
    let stride = w as usize * 4;
    let len = h as usize * stride;
    let raw: &mut [u8] = &mut *rgba;
    let s = shift.unsigned_abs() as usize;
    let moved = (h as usize - s) * stride;
    if shift > 0 {
        // 内容が下へ移動: 行 [0, h-s) を行 [s, h) へコピーし、上側 s 行を白で埋める
        raw.copy_within(0..moved, s * stride);
        for px in raw[..s * stride].chunks_exact_mut(4) {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
    } else {
        // 内容が上へ移動: 行 [s, h) を行 [0, h-s) へコピーし、下側 s 行を白で埋める
        raw.copy_within(s * stride..s * stride + moved, 0);
        for px in raw[len - s * stride..].chunks_exact_mut(4) {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    *img = DynamicImage::ImageRgba8(rgba);
}

/// 湾曲補正: 各画素列を dy（列ごと・正規化・正 = 下方向）だけ上下にシフトする。
/// dy の長さは任意で、画素列位置へ線形補間する。列と列の間はそのまま垂直に動かす
/// （綴じ側の反りで曲がった線を、各列のシフトで水平な一直線へ揃える）。
/// キャンバスサイズは不変・はみ出した部分は切り捨て・空いた側は白で埋める。
/// シフトは高さの ±[`WARP_MAX_SHIFT`] にクランプする（検出ミスでの極端な変形を防ぐ）。
fn apply_warp_v(img: &mut DynamicImage, dy: &[f32]) {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 || dy.is_empty() {
        return;
    }
    // 列ごとのシフト量（正規化 → ピクセル・整数）。全 0 なら何もしない
    let n = dy.len();
    let shifts: Vec<i64> = (0..w)
        .map(|x| {
            let t = if w <= 1 {
                0.0
            } else {
                x as f32 / (w - 1) as f32 * (n.max(1) - 1) as f32
            };
            let i0 = t.floor().clamp(0.0, (n - 1) as f32) as usize;
            let i1 = (i0 + 1).min(n - 1);
            let frac = t - i0 as f32;
            let d = dy[i0] * (1.0 - frac) + dy[i1] * frac;
            (d.clamp(-WARP_MAX_SHIFT, WARP_MAX_SHIFT) * h as f32).round() as i64
        })
        .collect();
    if shifts.iter().all(|&s| s == 0) {
        return;
    }
    // 出力を白で初期化し、各列を対応するシフト位置へコピーする（列方向のコピーなので
    // copy_within は使えず、列ごとに y を走査してコピーする）
    let src = img.to_rgba8();
    let mut dst = image::RgbaImage::from_pixel(w, h, image::Rgba([255, 255, 255, 255]));
    let (sw, sh) = src.dimensions();
    let stride = sw as usize * 4;
    let sraw: &[u8] = src.as_raw();
    let draw: &mut [u8] = dst.as_mut();
    for x in 0..w as usize {
        let s = shifts[x];
        let xo = x * 4;
        for y in 0..sh as usize {
            let sy = y as i64 - s;
            if sy < 0 || sy >= sh as i64 {
                continue; // 白のまま
            }
            let si = sy as usize * stride + xo;
            let di = y * stride + xo;
            draw[di..di + 4].copy_from_slice(&sraw[si..si + 4]);
        }
    }
    *img = DynamicImage::ImageRgba8(dst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma, Rgb};

    /// w×h の画像で、ピクセル値が x + w*y になるパターン（小サイズ限定の u8）。
    fn pattern(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| {
            Rgb([(x + w * y) as u8, 0, 0])
        }))
    }

    fn gray(v: u8) -> DynamicImage {
        DynamicImage::ImageLuma8(GrayImage::from_pixel(1, 1, Luma([v])))
    }

    fn pixel0(img: &DynamicImage) -> u8 {
        img.to_rgb8().get_pixel(0, 0)[0]
    }

    #[test]
    fn rotate_180_twice_is_identity() {
        let img = pattern(3, 2);
        let mut a = img.clone();
        let mut b = img.clone();
        EditOp::Rotate { quarter_turns: 2 }.apply(&mut a);
        EditOp::Rotate { quarter_turns: 2 }.apply(&mut a);
        EditOp::Rotate { quarter_turns: 4 }.apply(&mut b);
        // quarter_turns 4 = 一周
        assert_eq!(a.to_rgb8(), img.to_rgb8());
        assert_eq!(b.to_rgb8(), img.to_rgb8());
    }

    #[test]
    fn pull_to_base_mixes_inside_polygon_only() {
        // 10x10 を赤で塗り、下半分（y 0.5〜1.0）の長方形範囲を白へ 50% 引き寄せる
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(10, 10, Rgb([200, 0, 0])));
        let poly = vec![(0.0f32, 0.5), (1.0, 0.5), (1.0, 1.0), (0.0, 1.0)];
        EditOp::PullToBase {
            base: [255, 255, 255],
            poly: poly.clone(),
            strength: 0.5,
            exclude: vec![],
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        // 範囲内（下半分）: 200*0.5 + 255*0.5 = 227.5 → 228
        assert_eq!(rgb.get_pixel(0, 5), &Rgb([228, 128, 128]));
        assert_eq!(rgb.get_pixel(9, 9), &Rgb([228, 128, 128]));
        // 範囲外（上半分）: 変化しない
        assert_eq!(rgb.get_pixel(0, 0), &Rgb([200, 0, 0]));
        assert_eq!(rgb.get_pixel(9, 4), &Rgb([200, 0, 0]));
    }

    #[test]
    fn pull_to_base_strength_accumulates_toward_base() {
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([100, 100, 100])));
        let poly = vec![(0.0f32, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        let op = EditOp::PullToBase {
            base: [255, 255, 255],
            poly,
            strength: 0.25,
            exclude: vec![],
        };
        // 1 回目: 100*0.75 + 255*0.25 = 138.75 → 139
        op.apply(&mut img);
        assert_eq!(img.to_rgb8().get_pixel(1, 1), &Rgb([139, 139, 139]));
        // 2 回目: 139*0.75 + 255*0.25 = 168 → 白に近づく
        op.apply(&mut img);
        assert_eq!(img.to_rgb8().get_pixel(1, 1), &Rgb([168, 168, 168]));
    }

    #[test]
    fn pull_to_base_scales_polygon_to_image_size() {
        // 同じ正規化範囲を異なる寸法（8x8 と 16x16）へ適用して、右下隅が混ざること
        for size in [8u32, 16u32] {
            let mut img =
                DynamicImage::ImageRgb8(RgbImage::from_pixel(size, size, Rgb([10, 10, 10])));
            let poly = vec![
                (0.5f32, 0.5),
                (1.0, 0.5),
                (1.0, 1.0),
                (0.5, 1.0),
            ];
            EditOp::PullToBase {
                base: [250, 250, 250],
                poly: poly.clone(),
                strength: 1.0,
                exclude: vec![],
            }
            .apply(&mut img);
            let rgb = img.to_rgb8();
            // 範囲内の右下: 完全に基点色へ
            assert_eq!(rgb.get_pixel(size - 1, size - 1), &Rgb([250, 250, 250]), "size {size}");
            // 範囲外の左上: 変化しない
            assert_eq!(rgb.get_pixel(0, 0), &Rgb([10, 10, 10]), "size {size}");
        }
    }

    #[test]
    fn pull_to_base_with_few_points_is_noop() {
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([7, 7, 7])));
        EditOp::PullToBase {
            base: [255, 255, 255],
            poly: vec![(0.0, 0.0), (1.0, 1.0)],
            strength: 1.0,
            exclude: vec![],
        }
        .apply(&mut img);
        assert_eq!(img.to_rgb8().get_pixel(0, 0), &Rgb([7, 7, 7]));
    }

    #[test]
    fn pull_to_base_respects_exclude_colors() {
        // 範囲全体を白へ 100% 引き寄せても、除外色（黒）の画素は変化しない
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 8, |x, _| {
            // 左半分は黒（除外対象）、右半分は濃いグレー（引き寄せ対象）
            let v = if x < 4 { 0 } else { 90 };
            Rgb([v, v, v])
        }));
        let poly = vec![(0.0f32, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        EditOp::PullToBase {
            base: [255, 255, 255],
            poly,
            strength: 1.0,
            exclude: vec![[0, 0, 0]],
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        // 黒（除外色）は完全にそのまま
        assert_eq!(rgb.get_pixel(0, 0), &Rgb([0, 0, 0]));
        assert_eq!(rgb.get_pixel(3, 7), &Rgb([0, 0, 0]));
        // 90 は黒から離れているので引き寄せられる（→ 255）
        assert_eq!(rgb.get_pixel(4, 0), &Rgb([255, 255, 255]));
        assert_eq!(rgb.get_pixel(7, 7), &Rgb([255, 255, 255]));
    }

    #[test]
    fn pull_to_base_exclude_tolerance_and_multiple_colors() {
        // 複数の除外色があり、しきい値（各チャンネル ±48）付近で判定が切り替わる
        let is_ex = |c: [u8; 3], ex: &[[u8; 3]]| is_excluded(c, ex);
        // 除外色 [100, 0, 0] に対してチャンネル差 48 までが除外、49 は対象
        assert!(is_ex([148, 0, 0], &[[100, 0, 0]]));
        assert!(is_ex([100, 48, 48], &[[100, 0, 0]]));
        assert!(!is_ex([149, 0, 0], &[[100, 0, 0]]));
        assert!(!is_ex([100, 49, 0], &[[100, 0, 0]]));
        // 複数除外色: どれかに近ければ除外
        assert!(is_ex([200, 200, 200], &[[100, 100, 100], [200, 200, 200]]));
        assert!(!is_ex([200, 200, 40], &[[100, 100, 100], [200, 200, 200]]));
    }

    #[test]
    fn pull_to_base_exclude_holds_against_repeated_apply() {
        // 適用値を上げても（複数回適用しても）除外画素は動かない
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_fn(4, 4, |x, _| {
            let v = if x < 2 { 20 } else { 200 };
            Rgb([v, v, v])
        }));
        let poly = vec![(0.0f32, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        let op = EditOp::PullToBase {
            base: [255, 255, 255],
            poly: poly.clone(),
            strength: 0.5,
            exclude: vec![[20, 20, 20]],
        };
        for _ in 0..3 {
            op.apply(&mut img);
        }
        let rgb = img.to_rgb8();
        // 除外色 20 は何度適用しても変化しない
        assert_eq!(rgb.get_pixel(0, 0), &Rgb([20, 20, 20]));
        // 200 は白へほぼ収束
        let v = rgb.get_pixel(3, 0)[0];
        assert!(v > 240, "3 回適用で白に寄っている: {v}");
    }

    #[test]
    fn shadow_remove_brightens_shadowed_paper() {
        // 10x10 をグレー 100 で塗り、下半分（y 0.5〜1.0）を基準色 200 の明るさまで復元する。
        // グレー 100: sim = 1 - 100/255 = 0.60784、gain = 2.0 → 100 * (1 + 1*0.60784) = 160.78 → 161
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(10, 10, Rgb([100, 100, 100])));
        let poly = vec![(0.0f32, 0.5), (1.0, 0.5), (1.0, 1.0), (0.0, 1.0)];
        EditOp::ShadowRemove {
            base: [200, 200, 200],
            polys: vec![poly],
            strength: 1.0,
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        // 範囲内（下半分）: 明るさが復元される
        assert_eq!(rgb.get_pixel(0, 5), &Rgb([161, 161, 161]));
        assert_eq!(rgb.get_pixel(9, 9), &Rgb([161, 161, 161]));
        // 範囲外（上半分）: 変化しない
        assert_eq!(rgb.get_pixel(0, 0), &Rgb([100, 100, 100]));
        assert_eq!(rgb.get_pixel(9, 4), &Rgb([100, 100, 100]));
    }

    #[test]
    fn shadow_remove_ignores_dark_content_and_bright() {
        // 極端に暗い画素（文字）と基準色より明るい画素は変化しない。中間の影だけ復元される
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 8, |x, _| {
            let v = if x < 3 { 30 } else if x < 6 { 130 } else { 230 };
            Rgb([v, v, v])
        }));
        let poly = vec![(0.0f32, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        EditOp::ShadowRemove {
            base: [200, 200, 200],
            polys: vec![poly],
            strength: 1.0,
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        // 30（基準輝度の 15% < SHADOW_MIN_LUM_RATIO）: 文字として対象外
        assert_eq!(rgb.get_pixel(0, 0), &Rgb([30, 30, 30]));
        // 130（影）: sim = 1 - 70/255 = 0.72549、gain = 200/130 → 130 * (1 + 0.53846*0.72549) = 180.79 → 181
        assert_eq!(rgb.get_pixel(4, 0), &Rgb([181, 181, 181]));
        // 230（基準色より明るい）: 対象外
        assert_eq!(rgb.get_pixel(7, 0), &Rgb([230, 230, 230]));
    }

    #[test]
    fn shadow_remove_is_proportional_to_shadow_depth() {
        // 影が深い（暗い）ほど補正後も明るく戻る。どちらも基準色を超えない
        let mk = |v| {
            let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([v, v, v])));
            let poly = vec![(0.0f32, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
            EditOp::ShadowRemove {
                base: [200, 200, 200],
                polys: vec![poly],
                strength: 1.0,
            }
            .apply(&mut img);
            img.to_rgb8().get_pixel(1, 1)[0]
        };
        // 浅い影 150 → 150 * (1 + (200/150-1) * (1-50/255)) = 190.19 → 190
        assert_eq!(mk(150), 190);
        // 深い影 100 → 161（shallow より大きく、基準色 200 未満）
        assert_eq!(mk(100), 161);
    }

    #[test]
    fn shadow_remove_strength_scales_correction() {
        // 補正率 50% なら 1 回の適用で半分だけ復元する
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([100, 100, 100])));
        let poly = vec![(0.0f32, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        EditOp::ShadowRemove {
            base: [200, 200, 200],
            polys: vec![poly],
            strength: 0.5,
        }
        .apply(&mut img);
        // sim = 0.60784、w = 0.30392 → 100 * (1 + 1*0.30392) = 130.39 → 130
        assert_eq!(img.to_rgb8().get_pixel(1, 1), &Rgb([130, 130, 130]));
    }

    #[test]
    fn shadow_remove_multiple_polys_only_inside() {
        // 2 つの離れた範囲だけが補正され、範囲外・隙間は変化しない
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(10, 10, Rgb([100, 100, 100])));
        let polys = vec![
            vec![(0.0f32, 0.0), (0.3, 0.0), (0.3, 0.3), (0.0, 0.3)],
            vec![(0.7f32, 0.7), (1.0, 0.7), (1.0, 1.0), (0.7, 1.0)],
        ];
        EditOp::ShadowRemove {
            base: [200, 200, 200],
            polys,
            strength: 1.0,
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        assert_eq!(rgb.get_pixel(0, 0), &Rgb([161, 161, 161]));
        assert_eq!(rgb.get_pixel(8, 8), &Rgb([161, 161, 161]));
        // 範囲外（中央・左右の隙間）は変化しない
        assert_eq!(rgb.get_pixel(5, 5), &Rgb([100, 100, 100]));
        assert_eq!(rgb.get_pixel(5, 0), &Rgb([100, 100, 100]));
        assert_eq!(rgb.get_pixel(0, 9), &Rgb([100, 100, 100]));
    }

    #[test]
    fn shadow_remove_serde_roundtrip_and_label() {
        let op = EditOp::ShadowRemove {
            base: [200, 220, 180],
            polys: vec![vec![(0.25f32, 0.1), (0.8, 0.1), (0.8, 0.7), (0.25, 0.7)]],
            strength: 0.8,
        };
        let json = serde_json::to_string(&op).unwrap();
        let back: EditOp = serde_json::from_str(&json).unwrap();
        assert_eq!(back, op);
        assert!(op.label().contains("陰影除去 80%"));
    }

    #[test]
    fn shadow_remove_few_points_is_noop() {
        // 3 頂点未満の範囲は無視される
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([100, 100, 100])));
        EditOp::ShadowRemove {
            base: [200, 200, 200],
            polys: vec![vec![(0.0, 0.0), (1.0, 1.0)]],
            strength: 1.0,
        }
        .apply(&mut img);
        assert_eq!(img.to_rgb8().get_pixel(0, 0), &Rgb([100, 100, 100]));
    }

    #[test]
    fn crop_extracts_rect() {
        let mut img = pattern(4, 4);
        EditOp::Crop { x: 1, y: 1, w: 2, h: 2 }.apply(&mut img);
        let rgb = img.to_rgb8();
        assert_eq!((rgb.width(), rgb.height()), (2, 2));
        assert_eq!(rgb.get_pixel(0, 0)[0], 5); // 1 + 4*1
        assert_eq!(rgb.get_pixel(1, 1)[0], 10); // 2 + 4*2
    }

    #[test]
    fn level_maps_black_and_white_points() {
        let cases = [(0u8, 0u8), (64, 128), (128, 255), (255, 255)];
        for (input, expected) in cases {
            let mut img = gray(input);
            EditOp::Level { black: 0, white: 128, gamma: 1.0 }.apply(&mut img);
            assert_eq!(pixel0(&img), expected, "input={}", input);
        }
    }

    #[test]
    fn level_gamma_brightens_darks() {
        let mut img = gray(64);
        EditOp::Level { black: 0, white: 255, gamma: 2.0 }.apply(&mut img);
        assert_eq!(pixel0(&img), 128); // 255 * (64/255)^(1/2) ≈ 127.7
    }

    #[test]
    fn level_noop_when_black_ge_white() {
        let mut img = gray(200);
        EditOp::Level { black: 255, white: 128, gamma: 1.0 }.apply(&mut img);
        assert_eq!(pixel0(&img), 200);
    }

    #[test]
    fn denoise_removes_isolated_pixel() {
        let mut img = DynamicImage::ImageLuma8(GrayImage::from_fn(5, 5, |x, y| {
            Luma([if (x, y) == (2, 2) { 255 } else { 0 }])
        }));
        EditOp::Denoise { strength: 1 }.apply(&mut img);
        let out = img.to_luma8();
        assert_eq!(out.get_pixel(2, 2)[0], 0, "中央の孤立画素が消える");
        assert_eq!((out.width(), out.height()), (5, 5));
    }

    #[test]
    fn spot_remove_fills_disc_from_ring() {
        // 黒背景に半径 2 の白い円 → 周囲リングは黒なので中央値で黒に埋まる
        let mut img = DynamicImage::ImageLuma8(GrayImage::from_fn(9, 9, |x, y| {
            let dx = x as i64 - 4;
            let dy = y as i64 - 4;
            Luma([if dx * dx + dy * dy <= 4 { 255 } else { 0 }])
        }));
        EditOp::SpotRemove { x: 4, y: 4, radius: 2 }.apply(&mut img);
        let out = img.to_luma8();
        assert!(out.get_pixel(4, 4)[0] < 128, "円内が埋まる");
        assert_eq!((out.width(), out.height()), (9, 9));
    }

    #[test]
    fn deskew_zero_is_identity() {
        let img = pattern(3, 2);
        let mut a = img.clone();
        EditOp::Deskew { degrees: 0.0, fill: EdgeFill::None }.apply(&mut a);
        assert_eq!(a.to_rgb8(), img.to_rgb8());
    }

    #[test]
    fn deskew_slight_is_approx_identity_in_interior() {
        // 微小角のデスキューは白背景で四隅を埋める（imageproc の仕様）。
        // 中心から離れた黒い領域がくずれず、寸法が保たれることを検証する。
        let mut img = DynamicImage::ImageLuma8(GrayImage::from_pixel(16, 16, Luma([0])));
        EditOp::Deskew { degrees: 1.5, fill: EdgeFill::None }.apply(&mut img);
        let out = img.to_rgba8();
        assert_eq!((out.width(), out.height()), (16, 16));
        // 中央 4x4 は完全に黒のまま
        for y in 6..10 {
            for x in 6..10 {
                assert_eq!(out.get_pixel(x, y)[0], 0, "中央は黒のまま ({},{})", x, y);
            }
        }
    }

    #[test]
    fn deskew_slight_keeps_dimensions_and_white_background() {
        // 目的: 微小角では寸法が保たれ、隅は白で埋まる
        let mut img = DynamicImage::ImageLuma8(GrayImage::from_pixel(8, 8, Luma([0])));
        EditOp::Deskew { degrees: 1.5, fill: EdgeFill::None }.apply(&mut img);
        let out = img.to_rgba8();
        assert_eq!((out.width(), out.height()), (8, 8));
        // 中央付近は黒のまま、どこかに白背景が現れる
        assert_eq!(out.get_pixel(4, 4)[0], 0);
        let has_white = out.pixels().any(|p| p[0] > 200 && p[1] > 200 && p[2] > 200);
        assert!(has_white, "回転によって白背景が現れる");
    }

    #[test]
    fn deskew_fill_modes_fill_edge_gaps_with_paper_color() {
        // 一様な紙色の画像を傾けると四辺に隙間ができるが、埋め方（伸ばす/鏡像/紙色）の
        // どれでも紙色のまま埋まり、白い三角形が残らない。
        let paper = [180u8, 172, 160];
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(32, 40, Rgb(paper)));
        for fill in [EdgeFill::Stretch, EdgeFill::Mirror, EdgeFill::Paper] {
            let mut a = img.clone();
            EditOp::Deskew { degrees: 6.0, fill }.apply(&mut a);
            let out = a.to_rgba8();
            assert_eq!((out.width(), out.height()), (32, 40));
            for (x, y, p) in out.enumerate_pixels() {
                for ch in 0..3 {
                    assert!(
                        (p[ch] as i32 - paper[ch] as i32).abs() <= 2,
                        "{fill:?} の端に紙色でない画素 ({x},{y}) ch={ch}: {p:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn deskew_fill_none_keeps_white_corners() {
        // 従来どおり fill=None では回転の外側が白のまま残る
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(32, 40, Rgb([180, 172, 160])));
        EditOp::Deskew { degrees: 6.0, fill: EdgeFill::None }.apply(&mut img);
        let out = img.to_rgba8();
        assert!(out.pixels().any(|p| p[0] > 240 && p[1] > 240 && p[2] > 240));
    }

    #[test]
    fn deskew_fill_serde_defaults_to_none_and_roundtrips() {
        // 旧 .miho（fill フィールドなし）は None として読める
        let old: EditOp = serde_json::from_str(r#"{"Deskew":{"degrees":1.5}}"#).unwrap();
        assert_eq!(old, EditOp::Deskew { degrees: 1.5, fill: EdgeFill::None });
        let op = EditOp::Deskew { degrees: 1.5, fill: EdgeFill::Paper };
        let back: EditOp = serde_json::from_str(&serde_json::to_string(&op).unwrap()).unwrap();
        assert_eq!(op, back);
    }

    #[test]
    fn edge_fill_cycles_through_all_modes() {
        let mut fill = EdgeFill::None;
        for expected in [EdgeFill::Stretch, EdgeFill::Mirror, EdgeFill::Paper, EdgeFill::None] {
            fill = fill.next();
            assert_eq!(fill, expected);
        }
        assert_eq!(EdgeFill::Paper.label(), "紙色");
    }

    #[test]
    fn labels_are_human_readable() {
        assert_eq!(EditOp::Rotate { quarter_turns: 1 }.label(), "回転 90°");
        assert_eq!(EditOp::Rotate { quarter_turns: -1 }.label(), "回転 270°");
        assert_eq!(EditOp::Crop { x: 0, y: 0, w: 12, h: 34 }.label(), "トリミング 12×34");
        assert_eq!(EditOp::Deskew { degrees: 1.25, fill: EdgeFill::None }.label(), "デスキュー 1.2°");
        assert_eq!(
            EditOp::Deskew { degrees: 1.25, fill: EdgeFill::Mirror }.label(),
            "デスキュー 1.2°（端: 鏡像）"
        );
        assert_eq!(EditOp::Resize { width: 100, height: 200 }.label(), "リサイズ 100×200");
    }

    #[test]
    fn resize_changes_dimensions_exact() {
        let mut img = pattern(3, 2);
        EditOp::Resize { width: 12, height: 6 }.apply(&mut img);
        assert_eq!((img.width(), img.height()), (12, 6));
    }

    #[test]
    fn resize_zero_dimension_is_noop() {
        let mut img = pattern(3, 2);
        EditOp::Resize { width: 0, height: 10 }.apply(&mut img);
        assert_eq!((img.width(), img.height()), (3, 2));
        EditOp::Resize { width: 10, height: 0 }.apply(&mut img);
        assert_eq!((img.width(), img.height()), (3, 2));
    }

    #[test]
    fn gap_fill_copies_band_from_left_edge() {
        // 左半分（内容側）が紙色 A、右帯が別色 B。帯 (0.5, 0)-(1, 1) を FillRight で埋める。
        let a = [200, 190, 180];
        let b = [40, 40, 40];
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 4, |x, _| {
            if x < 4 {
                Rgb(a)
            } else {
                Rgb(b)
            }
        }));
        EditOp::GapFill {
            x0: 0.5,
            y0: 0.0,
            x1: 1.0,
            y1: 1.0,
            dir: GapFillDir::FillRight,
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        // 右帯（列 4..8）がすべて紙色 A に、内容側（列 0..4）は不変
        for x in 4..8 {
            for y in 0..4 {
                assert_eq!(rgb.get_pixel(x, y), &Rgb(a), "band x={x}");
            }
        }
        for y in 0..4 {
            assert_eq!(rgb.get_pixel(0, y), &Rgb(a), "content x=0");
            assert_eq!(rgb.get_pixel(3, y), &Rgb(a), "content x=3");
        }
    }

    #[test]
    fn gap_fill_copies_band_from_right_edge() {
        // 右半分（内容側）が紙色 A、左帯が別色 B。帯 (0, 0)-(0.5, 1) を FillLeft で埋める。
        let a = [210, 180, 160];
        let b = [50, 60, 70];
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 4, |x, _| {
            if x >= 4 {
                Rgb(a)
            } else {
                Rgb(b)
            }
        }));
        EditOp::GapFill {
            x0: 0.0,
            y0: 0.0,
            x1: 0.5,
            y1: 1.0,
            dir: GapFillDir::FillLeft,
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        // 左帯（列 0..=4）がすべて紙色 A に、内容側（列 5..8）は不変
        for x in 0..=4 {
            for y in 0..4 {
                assert_eq!(rgb.get_pixel(x, y), &Rgb(a), "band x={x}");
            }
        }
        for y in 0..4 {
            assert_eq!(rgb.get_pixel(7, y), &Rgb(a), "content x=7");
        }
    }

    #[test]
    fn gap_fill_partial_height_only() {
        // 高さ 4 の画像で帯の y 範囲 0.25..0.75 → 行 1..=3 だけ塗られる
        let a = [200, 190, 180];
        let b = [40, 40, 40];
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 4, |x, _| {
            if x < 4 {
                Rgb(a)
            } else {
                Rgb(b)
            }
        }));
        EditOp::GapFill {
            x0: 0.5,
            y0: 0.25,
            x1: 1.0,
            y1: 0.75,
            dir: GapFillDir::FillRight,
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        // 行 1..=3 は紙色 A に。行 0（y 0.25 より上）は元のまま B
        for y in 1..4 {
            for x in 4..8 {
                assert_eq!(rgb.get_pixel(x, y), &Rgb(a), "row {y} band");
            }
        }
        for x in 4..8 {
            assert_eq!(rgb.get_pixel(x, 0), &Rgb(b), "row 0 untouched");
        }
    }

    #[test]
    fn gap_fill_median_ignores_single_ink_row() {
        // サンプル列の 1 行だけインク（黒）でも、±2 行の中央値で紙色 A になる
        let a = [200, 190, 180];
        let b = [40, 40, 40];
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 5, |x, y| {
            // サンプル列（x=3、帯 4..=7 の外側）に y=1 だけ黒を置く
            if x == 3 && y == 1 {
                Rgb([0, 0, 0])
            } else if x < 4 {
                Rgb(a)
            } else {
                Rgb(b)
            }
        }));
        EditOp::GapFill {
            x0: 0.5,
            y0: 0.0,
            x1: 1.0,
            y1: 1.0,
            dir: GapFillDir::FillRight,
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        for y in 0..5 {
            for x in 4..8 {
                assert_eq!(rgb.get_pixel(x, y), &Rgb(a), "row {y} band");
            }
        }
    }

    #[test]
    fn gap_fill_tiny_band_is_noop() {
        // 帯幅が 1px 未満に丸められる（x0=0.4999 → 4、x1=0.5 → 4）と no-op
        let a = [200, 190, 180];
        let b = [40, 40, 40];
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 4, |x, _| {
            if x < 4 {
                Rgb(a)
            } else {
                Rgb(b)
            }
        }));
        let before = img.to_rgb8();
        let mut img2 = img.clone();
        EditOp::GapFill {
            x0: 0.4999,
            y0: 0.0,
            x1: 0.5,
            y1: 1.0,
            dir: GapFillDir::FillRight,
        }
        .apply(&mut img2);
        assert_eq!(img2.to_rgb8(), before);
    }

    #[test]
    fn gap_fill_serde_roundtrip() {
        let op = EditOp::GapFill {
            x0: 0.1,
            y0: 0.2,
            x1: 0.9,
            y1: 1.0,
            dir: GapFillDir::FillLeft,
        };
        let json = serde_json::to_string(&op).unwrap();
        let back: EditOp = serde_json::from_str(&json).unwrap();
        assert_eq!(op, back);
        assert_eq!(back.label(), "隙間埋め");
    }

    #[test]
    fn align_shift_moves_content_down_and_fills_white() {
        // 3x4 のパターンを dy=+0.25（1 行）下へ → 上行は白、各行は 1 行下へ
        let mut img = pattern(3, 4);
        EditOp::AlignShift { dy: 0.25 }.apply(&mut img);
        let rgb = img.to_rgb8();
        assert_eq!((rgb.width(), rgb.height()), (3, 4));
        for x in 0..3 {
            assert_eq!(rgb.get_pixel(x, 0), &Rgb([255, 255, 255]));
            assert_eq!(rgb.get_pixel(x, 1)[0], x as u8); // 元の行 0
            assert_eq!(rgb.get_pixel(x, 3)[0], (x + 3 * 2) as u8); // 元の行 2
        }
    }

    #[test]
    fn align_shift_moves_content_up_and_fills_white() {
        let mut img = pattern(3, 4);
        EditOp::AlignShift { dy: -0.25 }.apply(&mut img);
        let rgb = img.to_rgb8();
        assert_eq!((rgb.width(), rgb.height()), (3, 4));
        for x in 0..3 {
            assert_eq!(rgb.get_pixel(x, 3), &Rgb([255, 255, 255]));
            assert_eq!(rgb.get_pixel(x, 0)[0], (x + 3) as u8); // 元の行 1
        }
    }

    #[test]
    fn align_shift_zero_and_tiny_are_noop() {
        let img = pattern(3, 4);
        for dy in [0.0, 0.01, -0.01] {
            let mut a = img.clone();
            EditOp::AlignShift { dy }.apply(&mut a);
            assert_eq!(a.to_rgb8(), img.to_rgb8(), "dy={dy}");
        }
    }

    #[test]
    fn align_shift_full_is_all_white() {
        let mut img = pattern(3, 4);
        EditOp::AlignShift { dy: 1.0 }.apply(&mut img);
        let rgb = img.to_rgb8();
        assert_eq!((rgb.width(), rgb.height()), (3, 4));
        assert!(rgb.pixels().all(|p| *p == Rgb([255, 255, 255])));
    }

    #[test]
    fn align_shift_scales_with_page_height() {
        // 同じ dy（正規化）でもページ高さでシフト行数が変わる（4 行→1 行、8 行→2 行）
        for (h, shift) in [(4u32, 1u32), (8, 2)] {
            let mut img = DynamicImage::ImageRgb8(RgbImage::from_fn(3, h, |_, y| {
                Rgb([if y == 0 { 10 } else { 200 }, 0, 0])
            }));
            EditOp::AlignShift { dy: 0.25 }.apply(&mut img);
            let rgb = img.to_rgb8();
            for x in 0..3 {
                assert_eq!(rgb.get_pixel(x, 0), &Rgb([255, 255, 255]), "h={h}");
                assert_eq!(rgb.get_pixel(x, shift)[0], 10, "h={h}");
            }
        }
    }

    #[test]
    fn align_shift_serde_roundtrip() {
        let op = EditOp::AlignShift { dy: -0.125 };
        let json = serde_json::to_string(&op).unwrap();
        let back: EditOp = serde_json::from_str(&json).unwrap();
        assert_eq!(op, back);
        assert_eq!(back.label(), "縦整列 -12.5%");
    }

    /// 湾曲補正: dy が列ごとに異なる上下シフトになり、列間は補間される。
    #[test]
    fn warp_v_shifts_columns_independently() {
        // 4x4 のパターン。左半分を下へ 1 行、右半分はそのまま（dy = [0.25, 0.25, 0, 0]）
        let mut img = pattern(4, 4);
        EditOp::WarpV {
            dy: vec![0.25, 0.25, 0.0, 0.0],
        }
        .apply(&mut img);
        let rgb = img.to_rgb8();
        assert_eq!((rgb.width(), rgb.height()), (4, 4));
        // 左 2 列: 行 0 は白・行 1 は元の行 0
        for x in 0..2usize {
            assert_eq!(rgb.get_pixel(x as u32, 0), &Rgb([255, 255, 255]), "x={x}");
            assert_eq!(rgb.get_pixel(x as u32, 1)[0], x as u8, "x={x}");
        }
        // 右 2 列: 変化なし（元の行 0 が行 0 のまま）
        for x in 2..4usize {
            assert_eq!(rgb.get_pixel(x as u32, 0)[0], x as u8, "x={x}");
        }
    }

    /// 湾曲補正: 極端な dy は WARP_MAX_SHIFT にクランプされる。
    #[test]
    fn warp_v_clamps_large_shift() {
        let mut img = pattern(4, 16);
        // dy = 1.0 は ±20%（16 行 × 0.2 = 3.2 → 3 行）にクランプされる
        EditOp::WarpV { dy: vec![1.0] }.apply(&mut img);
        let rgb = img.to_rgb8();
        assert_eq!((rgb.width(), rgb.height()), (4, 16));
        // 上 3 行は白・4 行目は元の行 0 が来る
        for x in 0..4u32 {
            assert_eq!(rgb.get_pixel(x, 0), &Rgb([255, 255, 255]));
            assert_eq!(rgb.get_pixel(x, 3)[0], x as u8);
        }
    }

    #[test]
    fn warp_v_zero_is_noop_and_serde_roundtrip() {
        let img = pattern(3, 4);
        let mut a = img.clone();
        EditOp::WarpV { dy: vec![0.0; 4] }.apply(&mut a);
        assert_eq!(a.to_rgb8(), img.to_rgb8());

        let op = EditOp::WarpV {
            dy: vec![0.05, -0.02, 0.01],
        };
        let json = serde_json::to_string(&op).unwrap();
        let back: EditOp = serde_json::from_str(&json).unwrap();
        assert_eq!(op, back);
        assert_eq!(back.label(), "湾曲補正（最大 +5.0%）");
    }
}