//! 直線検出による傾き（スキュー）推定と縦位置の検出。
//!
//! ユーザーが指定した矩形範囲内の直線を Hough 変換で検出し、その直線が
//! 水平（または垂直）になるために必要な回転角度を返す。回転そのものは
//! 既存の [`EditOp::Deskew`](crate::ops::EditOp::Deskew) が行うため、
//! ここでは角度・縦位置の推定と補正角の計算だけを持つ。縦位置
//! （[`estimate_horiz_line_y`]）は縦位置整列（[`EditOp::AlignShift`](crate::ops::EditOp::AlignShift)）で使う。

use image::{DynamicImage, GrayImage};

/// 検出に使う縮小後の最大辺（これより大きい矩形は縮小してから処理する）
const ESTIMATE_MAX_EDGE: u32 = 512;
/// 矩形の最小辺（これ未満の範囲は直線検出に使えない）
const MIN_CROP_EDGE: u32 = 24;
/// エッジ画素がこれ未満の範囲は直線なしとみなす
const MIN_EDGE_PIXELS: u32 = 40;
/// Hough 最大票の下限（矩形の対角線に対する割合）。対角線に近い長い直線
/// が 1 本あればこれ以上になる。短い線・ノイズのみでは下回る
const MIN_VOTE_FRACTION: f32 = 0.30;
/// Canny の閾値（白地に黒い直線という想定）
const CANNY_LOW: f32 = 40.0;
const CANNY_HIGH: f32 = 120.0;

/// 直線検出で合わせる方位。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LineOrientation {
    /// 検出した最も強い直線を、水平・垂直のうち近い方へ合わせる（既定）
    Auto,
    /// 水平線 Only を検出し、水平（0°/180°）へ合わせる
    Horizontal,
    /// 垂直線 Only を検出し、垂直（90°）へ合わせる
    Vertical,
}

/// 直線検出の精度プリセット。高いほど角度分辨能が上がるが処理は重くなる。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DeskewPrecision {
    /// 標準: 角度ビン 180（1°）・最大辺 512px・補間なし
    Standard,
    /// 精密: 角度ビン 720（0.25°）・最大辺 512px・サブビン補間あり
    Fine,
    /// 最高: 角度ビン 1800（0.1°）・最大辺 1024px・サブビン補間あり（重い）
    Ultra,
}

/// 直線検出のパラメータ（角度ビン数・縮小上限・サブビン補間・方位）。
#[derive(Clone, Copy)]
pub struct LineDetectConfig {
    pub angle_bins: u32,
    pub max_edge: u32,
    pub interpolate: bool,
    pub orientation: LineOrientation,
}

impl DeskewPrecision {
    /// 精度プリセットと方位から検出パラメータを作る。
    pub fn config(self, orientation: LineOrientation) -> LineDetectConfig {
        let (angle_bins, max_edge, interpolate) = match self {
            DeskewPrecision::Standard => (180, ESTIMATE_MAX_EDGE, false),
            DeskewPrecision::Fine => (720, ESTIMATE_MAX_EDGE, true),
            DeskewPrecision::Ultra => (1800, 1024, true),
        };
        LineDetectConfig {
            angle_bins,
            max_edge,
            interpolate,
            orientation,
        }
    }

    /// UI 表示用のラベル。
    pub fn label(self) -> &'static str {
        match self {
            DeskewPrecision::Standard => "標準",
            DeskewPrecision::Fine => "精密",
            DeskewPrecision::Ultra => "最高",
        }
    }
}

/// 指定矩形（正規化座標 x0,y0-x1,y1）内の最も強い直線の角度を返す。
///
/// 角度は「x 軸（右方向）から時計回り」の 0..180 度（imageproc の Hough と同じ流儀。
/// 0 = 水平線、90 = 垂直線、45 = 右下がりの斜め線）。直線が検出できないときは None。
pub fn estimate_line_angle(
    img: &DynamicImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) -> Option<f32> {
    estimate_line_angle_with(
        img,
        x0,
        y0,
        x1,
        y1,
        &DeskewPrecision::Standard.config(LineOrientation::Auto),
    )
}

/// 精度・方位を指定して直線角度を検出する（[`estimate_line_angle`] の設定版）。
/// サブビン補間により角度ビン未満の小数角度を返せる。
pub fn estimate_line_angle_with(
    img: &DynamicImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    cfg: &LineDetectConfig,
) -> Option<f32> {
    let (small, _, _, _) = scaled_crop_max(img, x0, y0, x1, y1, cfg.max_edge)?;
    hough_line_angle(&small, cfg)
}

/// 指定矩形（正規化座標 x0,y0-x1,y1）内の最も強い「ほぼ水平」な直線の縦位置を返す。
///
/// 縦位置は矩形の中心 x における直線の y を画像全体の高さで正規化した値（0..1）。
/// 縦位置整列（ページ間で文字行・罫線の高さを揃える）に使う。水平から ±15° を
/// 超えて傾いた直線は対象にせず、検出できないときは None。
pub fn estimate_horiz_line_y(
    img: &DynamicImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) -> Option<f32> {
    // 矩形内で最も投票数の多い「線中心」を採用する
    let candidates = horiz_line_candidates(img, x0, y0, x1, y1)?;
    candidates
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1))
        .map(|(y, _)| y)
}

/// 縦位置整列: 基準線（ref_y）の近傍で水平線を探す探索帯の半分の幅（正規化）。
/// ページ間の位置ずれが基準ページで指定した矩形の高さを超えていても検出できるように、
/// 矩形の縦位置は使わず「ref_y ± この値」の帯で探す。
pub const ALIGN_SEARCH_BAND: f32 = 0.1;

/// 湾曲補正: 縦位置の検出に使うサンプル列数（正規化矩形を横方向へこの数だけ分割する）。
pub const CURVE_SAMPLES: usize = 16;

/// 縦位置整列の対象ページ検出: x0..x1（正規化）と ref_y ± [`ALIGN_SEARCH_BAND`] の帯から、
/// **ref_y に最も近い** ほぼ水平な直線の縦位置（画像全体の高さで正規化 0..1）を返す。
///
/// [`estimate_horiz_line_y`] が「矩形内の最強の線」を返すのに対し、こちらは
/// 「基準線に一番近い線」を返す。ページ間の縦位置ずれが矩形の高さを超えていても
/// 検出でき、帯内に複数の行がある場合も基準線に最も近い行（= 同じ論理行である
/// 可能性が高い）を揃えられる。検出できないときは None。
pub fn estimate_horiz_line_y_near(
    img: &DynamicImage,
    x0: f32,
    x1: f32,
    ref_y: f32,
) -> Option<f32> {
    let (y0b, y1b) = (
        (ref_y - ALIGN_SEARCH_BAND).max(0.0),
        (ref_y + ALIGN_SEARCH_BAND).min(1.0),
    );
    if y1b <= y0b {
        return None;
    }
    let candidates = horiz_line_candidates(img, x0, y0b, x1, y1b)?;
    candidates
        .into_iter()
        .min_by(|a, b| {
            (a.0 - ref_y)
                .abs()
                .partial_cmp(&(b.0 - ref_y).abs())
                .unwrap()
        })
        .map(|(y, _)| y)
}

/// 湾曲補正: 指定矩形（正規化座標）内の線を横方向へ分割し、**分割列ごとの線の縦位置**を
/// 返す（綴じ側の反りなどで線が上下に曲がっているとき、その曲がりの形状を表す）。
///
/// 2 パスで検出する:
/// 1. 各列を矩形全体の縦範囲で検査し、列内で最もエッジの多い行（= 線）を拾って
///    中央値を代表の高さ（y_center）とする（曲線は行が分散するため、Hough の
///    min_vote（画像対角線基準）では拾えない。列 1D の行ヒストグラム*を使う）。
/// 2. y_center ± [`ALIGN_SEARCH_BAND`] の帯に絞ってもう一度各列を検査し、
///    帯内の線の縦位置を返す（他の行を拾いづらくする）。
///
/// 一部の列で検出できなかった場合は前後の検出値から線形補間し、3 点移動平均で
/// 平滑化する。全列で検出できなかった・補間なしで検出可能な列が 3 未満なら None。
/// 返り値は長さ [`CURVE_SAMPLES`] の正規化縦位置（0..1・ページ高基準）。
pub fn estimate_line_curve(
    img: &DynamicImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) -> Option<Vec<f32>> {
    let (iw, ih) = (img.width(), img.height());
    if iw == 0 || ih == 0 || y1 <= y0 {
        return None;
    }
    let n = CURVE_SAMPLES;
    let cols_x: Vec<(f32, f32)> = (0..n)
        .map(|i| {
            let sx = x0 + (x1 - x0) * i as f32 / n as f32;
            let ex = x0 + (x1 - x0) * (i + 1) as f32 / n as f32;
            (sx.min(ex), sx.max(ex))
        })
        .collect();

    // パス 1: 各列で矩形全体の縦範囲の最強行を検出 → 中央値を代表の高さにする
    let pass1: Vec<Option<f32>> = cols_x
        .iter()
        .map(|&(sx, ex)| column_line_y(img, sx, y0, ex, y1))
        .collect();
    let mut known: Vec<f32> = pass1.iter().flatten().copied().collect();
    if known.is_empty() {
        return None;
    }
    known.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let y_center = known[known.len() / 2];

    // パス 2: y_center ± 帯に絞って各列の線を検出（別の行を拾わないように）
    let (y0b, y1b) = (
        (y_center - ALIGN_SEARCH_BAND).max(0.0),
        (y_center + ALIGN_SEARCH_BAND).min(1.0),
    );
    if y1b <= y0b {
        return None;
    }
    let mut ys: Vec<Option<f32>> = Vec::with_capacity(n);
    let mut found = 0usize;
    for &(sx, ex) in &cols_x {
        if let Some(y) = column_line_y(img, sx, y0b, ex, y1b) {
            ys.push(Some(y));
            found += 1;
        } else {
            ys.push(None);
        }
    }
    if found == 0 {
        return None;
    }
    // 補間なしで検出できた列が少なすぎる場合は信頼できない
    if found < 3 {
        return None;
    }
    Some(fill_curve_samples(&ys))
}

/// 列（狭い縦帯）内の水平線の縦位置を、Canny エッジの「行ごとのエッジ数のピーク行」で
/// 推定して返す（正規化 0..1）。Hough は列が狭いと r ビンへの投票が分散して
/// min_vote（画像対角線基準）を下回るため、列の検出には行ヒストグラムを使う。
/// 最もエッジの多い行が [`CURVE_COL_MIN_EDGE_PIXELS`] 未満なら None（線なし）。
fn column_line_y(img: &DynamicImage, x0: f32, y0: f32, x1: f32, y1: f32) -> Option<f32> {
    let (iw, ih) = (img.width(), img.height());
    let px0 = (x0 * iw as f32).clamp(0.0, (iw - 1) as f32) as u32;
    let px1 = (x1 * iw as f32).clamp(0.0, (iw - 1) as f32) as u32;
    let py0 = (y0 * ih as f32).clamp(0.0, (ih - 1) as f32) as u32;
    let py1 = (y1 * ih as f32).clamp(0.0, (ih - 1) as f32) as u32;
    let (cw, ch) = (px1 - px0 + 1, py1 - py0 + 1);
    if cw < 2 || ch < 2 {
        return None;
    }
    let crop = img
        .crop_imm(px0, py0, cw, ch)
        .to_luma8();
    let edges = imageproc::edges::canny(&crop, CANNY_LOW, CANNY_HIGH);
    // 行ごとのエッジ数（3 点移動平均で平滑化）の最大行
    let mut counts = vec![0u32; ch as usize];
    for y in 0..ch as usize {
        let mut c = 0u32;
        for x in 0..cw as usize {
            if edges.get_pixel(x as u32, y as u32)[0] > 0 {
                c += 1;
            }
        }
        counts[y] = c;
    }
    let smooth: Vec<f32> = (0..ch as usize)
        .map(|y| {
            let a = counts[y.saturating_sub(1)] as f32;
            let b = counts[y] as f32;
            let c = counts[(y + 1).min(ch as usize - 1)] as f32;
            (a + b + c) / 3.0
        })
        .collect();
    let (best, best_row) = smooth
        .iter()
        .enumerate()
        .fold((0.0f32, 0usize), |(best, best_row), (y, &v)| {
            if v > best {
                (v, y)
            } else {
                (best, best_row)
            }
        });
    if best < CURVE_COL_MIN_EDGE_PIXELS as f32 {
        return None;
    }
    Some(((py0 as f32 + best_row as f32).clamp(0.0, ih.saturating_sub(1) as f32) / ih as f32).clamp(0.0, 1.0))
}

/// 列内線検出の最小エッジ数（狭い列でも 1 本の実線なら十分なエッジが立つ）。
const CURVE_COL_MIN_EDGE_PIXELS: u32 = 6;

/// `ys` の `None` を前後の `Some` から線形補間し、3 点移動平均で平滑化した列を返す。
fn fill_curve_samples(ys: &[Option<f32>]) -> Vec<f32> {
    let mut out: Vec<f32> = Vec::with_capacity(ys.len());
    for (i, v) in ys.iter().enumerate() {
        let val = match v {
            Some(v) => *v,
            None => {
                let left = (0..i).rev().find_map(|j| ys[j].map(|y| (j, y)));
                let right = (i + 1..ys.len()).find_map(|j| ys[j].map(|y| (j, y)));
                match (left, right) {
                    (Some((lj, ly)), Some((rj, ry))) => {
                        ly + (ry - ly) * (i - lj) as f32 / (rj - lj) as f32
                    }
                    (Some((_, y)), None) | (None, Some((_, y))) => y,
                    (None, None) => 0.0,
                }
            }
        };
        out.push(val);
    }
    // 3 点移動平均（両端はそのまま）
    let orig = out.clone();
    for i in 1..out.len().saturating_sub(1) {
        out[i] = (orig[i - 1] + orig[i] + orig[i + 1]) / 3.0;
    }
    out
}

/// 指定矩形（正規化座標）内のほぼ水平な直線の「線中心」候補を列挙する。
///
/// 各候補は (正規化縦位置 0..1, 投票数)。Canny+Hough のピークは 1 本の線の上下
/// エッジに分かれるため、フル解像度で [`LINE_EDGE_MERGE_PX`] 以内の候補は
/// 投票重み付き平均で 1 つの「線中心」へ併合する（線の太さ・エッジの広がりに
/// 影響されず、実線の行間（通常 15px 以上）とは分離できる）。
fn horiz_line_candidates(
    img: &DynamicImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) -> Option<Vec<(f32, u32)>> {
    let ih = img.height() as f32;
    let (small, _, py0, scale) = scaled_crop(img, x0, y0, x1, y1)?;
    let (peaks, rmax) = hough_horiz_peaks(&small)?;
    let cx = small.width() as f32 / 2.0;
    // 各ピークの正規化縦位置と投票数
    let mut cands: Vec<(f32, u32)> = peaks
        .iter()
        .map(|(m, d, v)| {
            let theta = (*m as f32).to_radians();
            let (sin, cos) = theta.sin_cos();
            let r = *d as f32 - rmax as f32;
            let y_small = (r - cx * cos) / sin;
            let y_page = ((py0 as f32 + y_small * scale) / ih as f32).clamp(0.0, 1.0);
            (y_page, *v)
        })
        .collect();
    // 同一の線の両エッジに分かれた候補を 1 つの線中心へ併合
    cands.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let mut merged: Vec<(f32, u32)> = Vec::with_capacity(cands.len());
    for (y, v) in cands {
        if let Some((ly, lv)) = merged.last_mut() {
            if (y - *ly) * ih <= LINE_EDGE_MERGE_PX {
                let total = (*lv as u64) + (v as u64);
                *ly = (*ly * *lv as f32 + y * v as f32) / total as f32;
                *lv = total as u32;
                continue;
            }
        }
        merged.push((y, v));
    }
    Some(merged)
}

/// 直線の線中心候補の併合距離（フル解像度 px）。1 本の線の Canny 上下エッジが
/// 分かれて検出されても線中心へまとめ、別々の行（通常 15px 以上離れている）は
/// まとめないための閾値。
const LINE_EDGE_MERGE_PX: f32 = 8.0;

/// 正規化矩形を画像ピクセル座標へ変換して切り出し、最大辺まで縮小したグレースケール画像と
/// （矩形左上のピクセル座標, 縮小率）を返す。範囲が小さすぎるときは None。
fn scaled_crop(
    img: &DynamicImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
) -> Option<(GrayImage, u32, u32, f32)> {
    scaled_crop_max(img, x0, y0, x1, y1, ESTIMATE_MAX_EDGE)
}

/// [`scaled_crop`] の縮小上限指定版。
fn scaled_crop_max(
    img: &DynamicImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    max_edge: u32,
) -> Option<(GrayImage, u32, u32, f32)> {
    let (iw, ih) = (img.width(), img.height());
    if iw < 2 || ih < 2 {
        return None;
    }
    let (wx0, wx1) = (x0.min(x1), x0.max(x1));
    let (wy0, wy1) = (y0.min(y1), y0.max(y1));
    let px0 = (wx0 * iw as f32).clamp(0.0, (iw - 1) as f32) as u32;
    let py0 = (wy0 * ih as f32).clamp(0.0, (ih - 1) as f32) as u32;
    let px1 = (wx1 * iw as f32).clamp(0.0, (iw - 1) as f32) as u32;
    let py1 = (wy1 * ih as f32).clamp(0.0, (ih - 1) as f32) as u32;
    let cw = px1 - px0 + 1;
    let ch = py1 - py0 + 1;
    if cw < MIN_CROP_EDGE || ch < MIN_CROP_EDGE {
        return None;
    }
    let crop = img.crop_imm(px0, py0, cw, ch);
    // 高速化のため最大辺まで縮小してから処理する
    let scale = (cw.max(ch) as f32 / max_edge.max(1) as f32).max(1.0);
    let (sw, sh) = (
        ((cw as f32 / scale) as u32).max(1),
        ((ch as f32 / scale) as u32).max(1),
    );
    let small = crop.resize_exact(sw, sh, image::imageops::FilterType::Triangle);
    Some((small.to_luma8(), px0, py0, scale))
}

/// Hough 変換で最も強い直線の角度（x 軸から時計回り 0..180°）を返す設定版コア。
///
/// 角度ビンは `cfg.angle_bins` 個（180 なら 1°・720 なら 0.25°・1800 なら 0.1°）。
/// 方位でビン帯を限定する: 水平 = 法線 90°±15°・垂直 = 法線 0°/180°±15°・自動 = 全ビン。
/// `cfg.interpolate` のときは最大ビンの前後投票から放物線補間で小数ビンを推定し、
/// ビン刻み未満の角度を返す。エッジ不足・最大票が閾値未満なら None。
fn hough_line_angle(gray: &GrayImage, cfg: &LineDetectConfig) -> Option<f32> {
    let edges = imageproc::edges::canny(gray, CANNY_LOW, CANNY_HIGH);
    let (w, h) = edges.dimensions();
    let rmax = ((w * w + h * h) as f64).sqrt() as u32;
    let bins = cfg.angle_bins.max(2) as usize;
    let deg_per_bin = 180.0 / bins as f32;

    // 2D Hough accumulator（角度 bins ビン × 距離 2*rmax+1 ビン）。距離は
    // imageproc と同じ式（r = x cosθ + y sinθ、原点は画像左上）。
    let acc_w = 2 * rmax + 1;
    let mut acc = vec![0u32; acc_w as usize * bins];
    let mut edge_count = 0u32;
    let lut: Vec<(f32, f32)> = (0..bins)
        .map(|i| (i as f32 * deg_per_bin).to_radians())
        .map(f32::sin_cos)
        .collect();
    for y in 0..h {
        for x in 0..w {
            if edges.get_pixel(x, y)[0] > 0 {
                edge_count += 1;
                for (m, &(s, c)) in lut.iter().enumerate() {
                    let r = (x as f32) * c + (y as f32) * s;
                    let d = r as i32 + rmax as i32;
                    if d >= 0 && d <= 2 * rmax as i32 {
                        acc[d as usize * bins + m] += 1;
                    }
                }
            }
        }
    }
    if edge_count < MIN_EDGE_PIXELS {
        return None;
    }
    // 方位で許可する法線角度ビン（法線 = 直線の向き - 90°）
    let allowed = |m: usize| -> bool {
        let normal = m as f32 * deg_per_bin;
        match cfg.orientation {
            LineOrientation::Auto => true,
            LineOrientation::Horizontal => (75.0..=105.0).contains(&normal),
            LineOrientation::Vertical => normal <= 15.0 || normal >= 165.0,
        }
    };
    let mut best_m = 0usize;
    let mut best_d = 0u32;
    let mut best_vote = 0u32;
    for m in 0..bins {
        if !allowed(m) {
            continue;
        }
        for d in 0..acc_w {
            let v = acc[d as usize * bins + m];
            if v > best_vote {
                best_vote = v;
                best_m = m;
                best_d = d;
            }
        }
    }
    let min_vote = (rmax as f32 * MIN_VOTE_FRACTION).max(1.0) as u32;
    if best_vote < min_vote {
        return None;
    }
    // サブビン補間: 最大ビンの前後（角度方向）の投票数から放物線の頂点を推定する。
    // 頂点偏移 δ = 0.5 (v_prev - v_next) / (v_prev - 2 v_cur + v_next)、[-0.5, 0.5] にクランプ。
    let mut frac_m = best_m as f32;
    if cfg.interpolate {
        let prev = acc[best_d as usize * bins + (best_m + bins - 1) % bins] as f64;
        let next = acc[best_d as usize * bins + (best_m + 1) % bins] as f64;
        let cur = best_vote as f64;
        let denom = prev - 2.0 * cur + next;
        if denom.abs() > 1e-9 {
            let delta = (0.5 * (prev - next) / denom).clamp(-0.5, 0.5);
            frac_m += delta as f32;
        }
    }
    // 法線角度 → 直線の向き（+90°）
    Some((frac_m * deg_per_bin + 90.0).rem_euclid(180.0))
}

/// ほぼ水平（法線角度 75..=105° = 直線の向きが水平 ±15°）な直線のピークを
/// Hough accumulator から列挙する。各ピークは (法線角度ビン, 距離ビン, 投票数)。
///
/// 同じ線が距離方向の隣接ビンに分かれたピークは、距離差 ≤ 2 かつ投票数の多い方へ
/// 併合する（ぼやけ・線幅による二重カウントの防止）。戻り値は (ピーク列, rmax)。
/// エッジ画素不足やピークが 1 つも無いときは None。
fn hough_horiz_peaks(gray: &GrayImage) -> Option<(Vec<(usize, u32, u32)>, u32)> {
    let edges = imageproc::edges::canny(gray, CANNY_LOW, CANNY_HIGH);
    let (w, h) = edges.dimensions();
    let rmax = ((w * w + h * h) as f64).sqrt() as u32;

    let acc_w = 2 * rmax + 1;
    let mut acc = vec![0u32; (acc_w * 180) as usize];
    let mut edge_count = 0u32;
    let lut: Vec<(f32, f32)> = (0..180)
        .map(|deg| (deg as f32).to_radians())
        .map(f32::sin_cos)
        .collect();
    for y in 0..h {
        for x in 0..w {
            if edges.get_pixel(x, y)[0] > 0 {
                edge_count += 1;
                for (m, &(s, c)) in lut.iter().enumerate() {
                    let r = (x as f32) * c + (y as f32) * s;
                    let d = r as i32 + rmax as i32;
                    if d >= 0 && d <= 2 * rmax as i32 {
                        acc[(d as usize) * 180 + m] += 1;
                    }
                }
            }
        }
    }
    if edge_count < MIN_EDGE_PIXELS {
        return None;
    }
    let min_vote = (rmax as f32 * MIN_VOTE_FRACTION).max(1.0) as u32;

    // d 方向のローカル最大をピークとする（等値は右側へ寄せて 1 ピークにする）
    let mut peaks: Vec<(usize, u32, u32)> = Vec::new();
    for m in 75..=105 {
        for d in 1..acc_w - 1 {
            let idx = (d as usize) * 180 + m;
            let v = acc[idx];
            if v >= acc[idx - 180] && v > acc[idx + 180] && v >= min_vote {
                peaks.push((m, d, v));
            }
        }
    }
    if peaks.is_empty() {
        return None;
    }
    // 距離方向の隣接ピーク（同じ線が広がったもの）を併合
    peaks.sort_unstable_by_key(|&(m, d, _)| (m, d));
    let mut merged: Vec<(usize, u32, u32)> = Vec::with_capacity(peaks.len());
    for (m, d, v) in peaks {
        if let Some(last) = merged.last_mut() {
            if last.0 == m && (d as i64 - last.1 as i64).abs() <= 2 {
                if v > last.2 {
                    *last = (m, d, v);
                }
                continue;
            }
        }
        merged.push((m, d, v));
    }
    Some((merged, rmax))
}

/// 直線の角度（0..180、x 軸から時計回り）を、最も近い方位（水平 0°/180° または
/// 垂直 90°）に合わせるための回転角度（度）へ変換する。
///
/// 返り値は -45..45 度で、これを [`EditOp::Deskew`](crate::ops::EditOp::Deskew)
/// の degrees にそのまま渡すと、直線が水平（または垂直）になる向きに画像が回転する。
pub fn straighten_degrees(line_angle: f32) -> f64 {
    let theta = (line_angle as f64).rem_euclid(180.0);
    // 水平に合わせる場合: θ + δ ≡ 0 (mod 180) → δ = -(θ or θ-180)、(-90, 90] に正規化
    let dh = if theta <= 90.0 { -theta } else { 180.0 - theta };
    // 垂直に合わせる場合: θ + δ ≡ 90 (mod 180) → δ = 90 - θ（θ ∈ [0,180) で常に (-90, 90]）
    let dv = 90.0 - theta;
    // どちらが近いか（絶対値の小さい方）
    if dh.abs() <= dv.abs() {
        dh
    } else {
        dv
    }
}

/// 直線の角度を指定した方位へ合わせる回転角度（度）を返す。
/// `Auto` は [`straighten_degrees`]（近い方位）・`Horizontal` は水平・`Vertical` は垂直へ。
pub fn straighten_degrees_to(line_angle: f32, target: LineOrientation) -> f64 {
    let theta = (line_angle as f64).rem_euclid(180.0);
    let dh = if theta <= 90.0 { -theta } else { 180.0 - theta };
    let dv = 90.0 - theta;
    match target {
        LineOrientation::Auto => {
            if dh.abs() <= dv.abs() {
                dh
            } else {
                dv
            }
        }
        LineOrientation::Horizontal => dh,
        LineOrientation::Vertical => dv,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};
    use imageproc::drawing::draw_line_segment_mut;
    use std::f32::consts::PI;

    /// 白地に黒い直線を引いた画像を生成する。
    /// start/end は画像座標（y 下向き）。
    fn panel_with_line(w: u32, h: u32, from: (f32, f32), to: (f32, f32)) -> DynamicImage {
        let mut img = ImageBuffer::from_pixel(w, h, Rgb([255u8, 255, 255]));
        draw_line_segment_mut(&mut img, from, to, Rgb([0u8, 0, 0]));
        DynamicImage::ImageRgb8(img)
    }

    /// 中心を通り、x 軸から時計回りに angle_deg 傾いた直線を引いた画像。
    fn line_at(w: u32, h: u32, angle_deg: f32) -> DynamicImage {
        let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
        let t = angle_deg * PI / 180.0;
        let half = w.max(h) as f32 * 0.6;
        panel_with_line(
            w,
            h,
            (cx - half * t.cos(), cy - half * t.sin()),
            (cx + half * t.cos(), cy + half * t.sin()),
        )
    }

    #[test]
    fn detects_tilted_line_angle() {
        // 5° 傾いた直線 → 約 5° を検出する
        let img = line_at(500, 360, 5.0);
        let angle = estimate_line_angle(&img, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!((angle - 5.0).abs() <= 2.0, "got {angle}");
    }

    #[test]
    fn detects_negative_tilt() {
        // -4°（14° と同一直線だが -4 の実線として引くと 180 側へ）→ 176 を検出する
        let img = line_at(500, 360, -4.0);
        let angle = estimate_line_angle(&img, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!((angle - 176.0).abs() <= 2.0 || (angle + 4.0).abs() <= 2.0, "got {angle}");
    }

    #[test]
    fn detects_vertical_line() {
        let img = line_at(500, 360, 90.0);
        let angle = estimate_line_angle(&img, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!((angle - 90.0).abs() <= 2.0, "got {angle}");
    }

    #[test]
    fn no_line_on_blank() {
        let img = ImageBuffer::from_pixel(200, 200, Rgb([255u8, 255, 255]));
        let img = DynamicImage::ImageRgb8(img);
        assert!(estimate_line_angle(&img, 0.0, 0.0, 1.0, 1.0).is_none());
    }

    #[test]
    fn no_line_on_short_segment() {
        // 短い線（ベスト票が閾値未満）は直線として採用しない
        let img = panel_with_line(500, 360, (10.0, 180.0), (40.0, 180.0));
        assert!(estimate_line_angle(&img, 0.0, 0.0, 1.0, 1.0).is_none());
    }

    #[test]
    fn tiny_region_is_none() {
        let img = line_at(500, 360, 5.0);
        // 24px 未満の範囲は検出しない
        assert!(estimate_line_angle(&img, 0.0, 0.0, 0.02, 0.02).is_none());
    }

    #[test]
    fn straighten_chooses_nearest_orientation() {
        // 水平に近い → 水平へ（小さな回転）
        assert!((straighten_degrees(5.0) - (-5.0)).abs() < 1e-3);
        assert!((straighten_degrees(175.0) - 5.0).abs() < 1e-3);
        // 垂直に近い → 垂直へ
        assert!((straighten_degrees(88.0) - 2.0).abs() < 1e-3);
        assert!((straighten_degrees(120.0) - (-30.0)).abs() < 1e-3);
        // 境界（45/135）は水平・垂直どちらでも差がない → 水平側
        assert!((straighten_degrees(45.0) - (-45.0)).abs() < 1e-3);
        assert!((straighten_degrees(135.0) - 45.0).abs() < 1e-3);
    }

    #[test]
    fn straighten_to_explicit_orientation() {
        // 88° の線: 垂直へは +2°・水平へは -88°・自動は近い垂直（+2°）
        assert!((straighten_degrees_to(88.0, LineOrientation::Vertical) - 2.0).abs() < 1e-3);
        assert!((straighten_degrees_to(88.0, LineOrientation::Horizontal) - (-88.0)).abs() < 1e-3);
        assert!((straighten_degrees_to(88.0, LineOrientation::Auto) - 2.0).abs() < 1e-3);
        // 5° の線: 水平へは -5°・垂直へは +85°
        assert!((straighten_degrees_to(5.0, LineOrientation::Horizontal) - (-5.0)).abs() < 1e-3);
        assert!((straighten_degrees_to(5.0, LineOrientation::Vertical) - 85.0).abs() < 1e-3);
    }

    #[test]
    fn vertical_orientation_picks_vertical_over_stronger_horizontal() {
        // 強い水平線（全幅）とやや弱い垂直線（88°・全高）が共存する画像。
        // 自動では水平線が勝つが、垂直指定では垂直線（≈88°）を検出する。
        let mut img = line_at(500, 360, 88.0);
        if let DynamicImage::ImageRgb8(buf) = &mut img {
            draw_line_segment_mut(buf, (10.0, 180.0), (490.0, 180.0), Rgb([0u8, 0, 0]));
        }
        let auto = estimate_line_angle(&img, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!(auto <= 3.0 || auto >= 177.0, "auto should be horizontal, got {auto}");
        let vert = estimate_line_angle_with(
            &img,
            0.0,
            0.0,
            1.0,
            1.0,
            &DeskewPrecision::Fine.config(LineOrientation::Vertical),
        )
        .unwrap();
        assert!((vert - 88.0).abs() <= 2.0, "vertical got {vert}");
        let fix = straighten_degrees_to(vert, LineOrientation::Vertical);
        assert!((fix - 2.0).abs() <= 2.0, "fix {fix}");
    }

    #[test]
    fn horizontal_orientation_rejects_vertical_only() {
        // 垂直線だけの画像: 水平指定では検出なし・垂直指定では検出あり
        let img = line_at(500, 360, 90.0);
        assert!(estimate_line_angle_with(
            &img,
            0.0,
            0.0,
            1.0,
            1.0,
            &DeskewPrecision::Standard.config(LineOrientation::Horizontal),
        )
        .is_none());
        let v = estimate_line_angle_with(
            &img,
            0.0,
            0.0,
            1.0,
            1.0,
            &DeskewPrecision::Standard.config(LineOrientation::Vertical),
        )
        .unwrap();
        assert!((v - 90.0).abs() <= 2.0, "got {v}");
    }

    #[test]
    fn fine_precision_resolves_subdegree_angle() {
        // 3.6° の線: 標準（1° ビン）は整数へ量子化、精密（0.25° + 補間）は真値に近い
        let img = line_at(600, 400, 3.6);
        let std = estimate_line_angle_with(
            &img,
            0.0,
            0.0,
            1.0,
            1.0,
            &DeskewPrecision::Standard.config(LineOrientation::Auto),
        )
        .unwrap();
        let fine = estimate_line_angle_with(
            &img,
            0.0,
            0.0,
            1.0,
            1.0,
            &DeskewPrecision::Fine.config(LineOrientation::Auto),
        )
        .unwrap();
        assert!((std - 3.6).abs() <= 1.0, "std {std}");
        assert!((fine - 3.6).abs() <= 0.5, "fine {fine}");
        assert!(
            (fine - 3.6).abs() < (std - 3.6).abs(),
            "fine {fine} should be closer than std {std}"
        );
    }

    #[test]
    fn roundtrip_deskew_undoes_tilt() {
        // 水平線を Deskew(+3°) で傾け、検出 → straighten → 同じ Deskew で戻すと水平に戻る
        let base = line_at(500, 360, 0.0);
        let mut tilted = base.clone();
        crate::ops::EditOp::Deskew { degrees: 3.0, fill: crate::ops::EdgeFill::None }.apply(&mut tilted);
        let angle = estimate_line_angle(&tilted, 0.0, 0.0, 1.0, 1.0).unwrap();
        let fix = straighten_degrees(angle);
        assert!((angle - 3.0).abs() <= 2.0, "angle {angle}");
        let mut restored = tilted;
        crate::ops::EditOp::Deskew { degrees: fix, fill: crate::ops::EdgeFill::None }.apply(&mut restored);
        let after = estimate_line_angle(&restored, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!(after <= 2.0 || after >= 178.0, "after {after}");
    }

    #[test]
    fn detects_horizontal_line_y() {
        // 500x360 の y=120 の水平線 → 120/360
        let img = panel_with_line(500, 360, (10.0, 120.0), (490.0, 120.0));
        let y = estimate_horiz_line_y(&img, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!((y - 120.0 / 360.0).abs() <= 0.01, "got {y}");
    }

    #[test]
    fn detects_horizontal_line_y_in_subrect() {
        // 部分矩形 (0, 0.4)-(1, 0.8) 内の y=200 の線 → 画像全体で正規化した位置
        let img = panel_with_line(500, 360, (10.0, 200.0), (490.0, 200.0));
        let y = estimate_horiz_line_y(&img, 0.0, 0.4, 1.0, 0.8).unwrap();
        assert!((y - 200.0 / 360.0).abs() <= 0.01, "got {y}");
    }

    #[test]
    fn horiz_line_y_tracks_shift() {
        // 60px 下にずれた線は検出位置も 60/360 ずれる
        let a = panel_with_line(500, 360, (10.0, 100.0), (490.0, 100.0));
        let b = panel_with_line(500, 360, (10.0, 160.0), (490.0, 160.0));
        let ya = estimate_horiz_line_y(&a, 0.0, 0.0, 1.0, 1.0).unwrap();
        let yb = estimate_horiz_line_y(&b, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!(((yb - ya) - 60.0 / 360.0).abs() <= 0.01, "ya={ya} yb={yb}");
    }

    #[test]
    fn slightly_tilted_line_y_at_center() {
        // 3° 傾いた直線も水平扱いで検出し、矩形中心 x での y（= 中心）を返す
        let img = line_at(500, 360, 3.0);
        let y = estimate_horiz_line_y(&img, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!((y - 0.5).abs() <= 0.02, "got {y}");
    }

    #[test]
    fn vertical_line_is_not_horizontal() {
        let img = line_at(500, 360, 90.0);
        assert!(estimate_horiz_line_y(&img, 0.0, 0.0, 1.0, 1.0).is_none());
    }

    #[test]
    fn no_horizontal_line_on_blank() {
        let img = ImageBuffer::from_pixel(200, 200, Rgb([255u8, 255, 255]));
        let img = DynamicImage::ImageRgb8(img);
        assert!(estimate_horiz_line_y(&img, 0.0, 0.0, 1.0, 1.0).is_none());
    }

    #[test]
    fn align_shift_roundtrip_matches_reference() {
        // y=160 の線を基準 y=100 へ AlignShift で揃えると、再検出が基準に一致する
        let reference = panel_with_line(500, 360, (10.0, 100.0), (490.0, 100.0));
        let mut page = panel_with_line(500, 360, (10.0, 160.0), (490.0, 160.0));
        let ref_y = estimate_horiz_line_y(&reference, 0.0, 0.0, 1.0, 1.0).unwrap();
        let y = estimate_horiz_line_y(&page, 0.0, 0.0, 1.0, 1.0).unwrap();
        crate::ops::EditOp::AlignShift { dy: ref_y - y }.apply(&mut page);
        let after = estimate_horiz_line_y(&page, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!((after - ref_y).abs() <= 0.01, "after {after} ref {ref_y}");
    }

    /// 診断: ページ高さが異なるケースでも「正規化縦位置」は基準へ揃う（データ上の仕様確認）。
    /// 各ページの直線は ref_y（画像高さで正規化した割合）へ移動し、再検出も一致する。
    #[test]
    fn aligns_lines_across_different_page_heights() {
        use image::{Rgb, RgbImage};
        use imageproc::drawing::draw_line_segment_mut;
        fn page(w: u32, h: u32, y: f32) -> DynamicImage {
            let mut img = RgbImage::from_pixel(w, h, Rgb([255u8, 255, 255]));
            draw_line_segment_mut(&mut img, (10.0, y), ((w - 10) as f32, y), Rgb([0u8, 0, 0]));
            DynamicImage::ImageRgb8(img)
        }
        // 基準: 360 高、y=100 → ref_y = 100/360
        let reference = page(500, 360, 100.0);
        let ref_y = estimate_horiz_line_y(&reference, 0.0, 0.0, 1.0, 1.0).unwrap();
        // 見開き想定: 高さの異なる 2 ページ（線は両方とも ref_y と同じ割合の位置 = すでに揃っている想定）
        let pairs: [(u32, u32, f32); 3] = [
            (500, 360, 100.0), // 同じ高さ・同じ線
            (500, 330, 100.0 * 330.0 / 360.0), // 低いページ・同じ割合
            (500, 400, 100.0 * 400.0 / 360.0), // 高いページ・同じ割合
        ];
        for (w, h, y_line) in pairs {
            let y = estimate_horiz_line_y(&page(w, h, y_line), 0.0, 0.0, 1.0, 1.0).unwrap();
            assert!(
                (y - ref_y).abs() <= 0.01,
                "page {w}x{h} line {y_line}: y={y} ref={ref_y}"
            );
        }
        // 未調整のページ（線が ref_y より 30% 低い位置）をシフトすると再検出が ref_y に一致する
        let mut target = page(500, 400, 100.0 / 360.0 * 400.0 + 120.0);
        let y = estimate_horiz_line_y(&target, 0.0, 0.0, 1.0, 1.0).unwrap();
        let dy = ref_y - y;
        crate::ops::EditOp::AlignShift { dy }.apply(&mut target);
        let after = estimate_horiz_line_y(&target, 0.0, 0.0, 1.0, 1.0).unwrap();
        assert!((after - ref_y).abs() <= 0.01, "after {after} ref {ref_y}");
    }

    /// push 検出（estimate_horiz_line_y_near）: 矩形の縦位置に無くても ref_y の
    /// 近傍（±10%）の帯にあれば検出でき、ref_y に最も近い線を返す。
    #[test]
    fn detects_line_near_ref_y_outside_original_rect() {
        let img = panel_with_line(500, 360, (10.0, 140.0), (490.0, 140.0));
        // 基準 y = 60/360 の帯（±10% = 0.0667..0.2667 → 24..96px）には線が無い。
        // それでも「帯の外」の線は検出されない
        let ref_y = 60.0 / 360.0;
        assert!(estimate_horiz_line_y_near(&img, 0.0, 1.0, ref_y).is_none());
        // 線が帯内（140/360 = 0.389、ref_y = 0.389 の近傍）なら検出される
        let ref_y2 = 140.0 / 360.0;
        let y = estimate_horiz_line_y_near(&img, 0.0, 1.0, ref_y2).unwrap();
        assert!((y - ref_y2).abs() <= 0.01, "y={y}");
        // 帯の端ぎりぎり（ref_y = 0.30、帯 0.20..0.40 = 72..144px → 140px の線は帯内）
        let y = estimate_horiz_line_y_near(&img, 0.0, 1.0, 0.30).unwrap();
        assert!((y - 140.0 / 360.0).abs() <= 0.01, "y={y}");
    }

    /// 帯内に複数の水平線があるとき、最強の線ではなく ref_y に最も近い線を選ぶ。
    #[test]
    fn picks_closest_of_multiple_lines_near_ref_y() {
        // 2 本の線: y=100（目立つ罫線）と y=130。ref_y = 125/360 なら 130 の線を選ぶ
        let mut img = ImageBuffer::from_pixel(500, 360, Rgb([255u8, 255, 255]));
        draw_line_segment_mut(&mut img, (10.0, 100.0), (490.0, 100.0), Rgb([0u8, 0, 0]));
        draw_line_segment_mut(&mut img, (10.0, 130.0), (490.0, 130.0), Rgb([0u8, 0, 0]));
        let img = DynamicImage::ImageRgb8(img);
        // 既存の「矩形内の最強線」は y=100 を返すが
        let strongest = estimate_horiz_line_y(&img, 0.0, 0.2, 1.0, 0.5).unwrap();
        assert!((strongest - 100.0 / 360.0).abs() <= 0.01, "strongest={strongest}");
        // ref_y = 0.35 に近いのは 130/360 = 0.361 の線
        let ref_y = 0.35;
        let y = estimate_horiz_line_y_near(&img, 0.0, 1.0, ref_y).unwrap();
        assert!((y - 130.0 / 360.0).abs() <= 0.01, "y={y}");
    }

    /// 曲線検出: 綴じ側の反りを模した「緩やかな弧」（y = 180 + 15*cos(2πx/500)、
    /// 振幅 30px = ページ高さの ±4%）を列ごとの縦位置として検出する。
    /// 曲線を検出 → dy（平均高さへのシフト）を適用 → 再検出で縦位置が揃うこと。
    #[test]
    fn detects_curved_line_and_flattens_with_warp() {
        // 500x360 に緩やかな弧の罫線を区間を繋いで描く
        let w = 500u32;
        let h = 360u32;
        let mut img = ImageBuffer::from_pixel(w, h, Rgb([255u8, 255, 255]));
        let steps = 200usize;
        for i in 0..steps {
            let x0 = i as f32 / steps as f32 * w as f32;
            let x1 = (i + 1) as f32 / steps as f32 * w as f32;
            let y0 = 180.0 + 15.0 * (2.0 * PI * x0 / w as f32).cos();
            let y1 = 180.0 + 15.0 * (2.0 * PI * x1 / w as f32).cos();
            draw_line_segment_mut(&mut img, (x0, y0), (x1, y1), Rgb([0u8, 0, 0]));
        }
        let img = DynamicImage::ImageRgb8(img);

        // 縦の範囲は弧全体を覆う（0.3..0.7）
        let ys = estimate_line_curve(&img, 0.0, 0.3, 1.0, 0.7).unwrap();
        assert_eq!(ys.len(), CURVE_SAMPLES);
        // 中央列（弧の頂上: y≈165 → ページ上の方）が両端（y≈195）より小さい y になる
        let mid = ys[ys.len() / 2];
        let ends = (ys.first().unwrap() + ys.last().unwrap()) / 2.0;
        assert!(mid < ends - 0.01, "mid={mid} ends={ends}");

        // 平均高さへ揃える dy を適用 → 再検出で縦位置が揃う（分散が小さい）
        let mean = ys.iter().sum::<f32>() / ys.len() as f32;
        let dy: Vec<f32> = ys.iter().map(|y| mean - y).collect();
        let mut img2 = img.clone();
        crate::ops::EditOp::WarpV { dy }.apply(&mut img2);
        let ys2 = estimate_line_curve(&img2, 0.0, 0.4, 1.0, 0.6).unwrap();
        let mean2 = ys2.iter().sum::<f32>() / ys2.len() as f32;
        let variance: f32 = ys2.iter().map(|y| (y - mean2).powi(2)).sum::<f32>() / ys2.len() as f32;
        assert!(
            variance < 1e-4,
            "平直後の分散 {variance}（ys2={ys2:?}）"
        );
    }

    /// 曲線検出: ほぼ水平な線は平坦な縦位置列として返る。
    #[test]
    fn detects_straight_line_as_flat_curve() {
        let img = panel_with_line(500, 360, (10.0, 100.0), (490.0, 100.0));
        let ys = estimate_line_curve(&img, 0.0, 0.1, 1.0, 0.6).unwrap();
        let mean = ys.iter().sum::<f32>() / ys.len() as f32;
        let variance: f32 = ys.iter().map(|y| (y - mean).powi(2)).sum::<f32>() / ys.len() as f32;
        assert!(variance < 1e-4, "分散 {variance}");
        // 曲線は線の高さ（100/360）付近
        assert!((mean - 100.0 / 360.0).abs() <= 0.02, "mean={mean}");
    }

    /// 曲線検出: 空白画像は None（線が無い）。
    #[test]
    fn no_curve_on_blank() {
        let img = panel_with_line(500, 360, (10.0, 100.0), (490.0, 100.0));
        // 線の無い領域（下端の帯）だけを指定する
        let ys = estimate_line_curve(&img, 0.0, 0.7, 1.0, 0.95);
        assert!(ys.is_none());
    }
}