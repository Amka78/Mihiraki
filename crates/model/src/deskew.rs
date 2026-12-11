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
    let (small, _, _, _) = scaled_crop(img, x0, y0, x1, y1)?;
    let (best_m, _, _) = hough_best_line(&small, false)?;
    // Hough の角度ビンは「線の法線」の角度（r = x cosθ + y sinθ が一定になる向き）。
    // 直線の向き（x 軸から時計回り）は法線 + 90°（0..180 に正規化）。
    Some((best_m as f32 + 90.0).rem_euclid(180.0))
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
    let ih = img.height();
    let (small, _, py0, scale) = scaled_crop(img, x0, y0, x1, y1)?;
    let (best_m, best_d, rmax) = hough_best_line(&small, true)?;
    // 法線角度 θ の直線 r = x cosθ + y sinθ を矩形中心 x で解いて y を求める
    let theta = (best_m as f32).to_radians();
    let (sin, cos) = theta.sin_cos();
    let r = best_d as f32 - rmax as f32;
    let cx = small.width() as f32 / 2.0;
    let y_small = (r - cx * cos) / sin;
    let y_page = py0 as f32 + y_small * scale;
    Some((y_page / ih as f32).clamp(0.0, 1.0))
}

/// 正規化矩形を画像ピクセル座標へ変換して切り出し、最大辺まで縮小したグレースケール画像と
/// （矩形左上のピクセル座標, 縮小率）を返す。範囲が小さすぎるときは None。
fn scaled_crop(
    img: &DynamicImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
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
    let scale = (cw.max(ch) as f32 / ESTIMATE_MAX_EDGE as f32).max(1.0);
    let (sw, sh) = (
        ((cw as f32 / scale) as u32).max(1),
        ((ch as f32 / scale) as u32).max(1),
    );
    let small = crop.resize_exact(sw, sh, image::imageops::FilterType::Triangle);
    Some((small.to_luma8(), px0, py0, scale))
}

/// Hough 変換で最も強い直線を探す共通コア。(法線角度ビン 0..180, 距離ビン, rmax) を返す。
/// horiz_only のときは法線角度 75..=105°（直線の向きが水平 ±15°）のビンだけを採用する。
fn hough_best_line(gray: &GrayImage, horiz_only: bool) -> Option<(usize, u32, u32)> {
    // Canny でエッジを検出
    let edges = imageproc::edges::canny(gray, CANNY_LOW, CANNY_HIGH);
    let (w, h) = edges.dimensions();
    let rmax = ((w * w + h * h) as f64).sqrt() as u32;

    // 2D Hough accumulator（角度 180 ビン × 距離 2*rmax+1 ビン）。距離は
    // imageproc と同じ式（r = x cosθ + y sinθ、原点は画像左上）。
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
    // 最大票のセルを採用（horiz_only は水平 ±15° の法線ビンに限定）
    let m_range = if horiz_only { 75..=105 } else { 0..=179 };
    let mut best_m = 0usize;
    let mut best_d = 0u32;
    let mut best_vote = 0u32;
    for m in m_range {
        for d in 0..acc_w {
            let v = acc[(d as usize) * 180 + m];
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
    Some((best_m, best_d, rmax))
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
    fn roundtrip_deskew_undoes_tilt() {
        // 水平線を Deskew(+3°) で傾け、検出 → straighten → 同じ Deskew で戻すと水平に戻る
        let base = line_at(500, 360, 0.0);
        let mut tilted = base.clone();
        crate::ops::EditOp::Deskew { degrees: 3.0 }.apply(&mut tilted);
        let angle = estimate_line_angle(&tilted, 0.0, 0.0, 1.0, 1.0).unwrap();
        let fix = straighten_degrees(angle);
        assert!((angle - 3.0).abs() <= 2.0, "angle {angle}");
        let mut restored = tilted;
        crate::ops::EditOp::Deskew { degrees: fix }.apply(&mut restored);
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
}