//! ウォーターマーク（透かし）除去。
//!
//! 前提（2026-12-10 ユーザー確認済み）: 透かしは**不透明**で、各ページの
//! **ほぼ同じ正規化位置**に写り込む。不透明のため「透かしの下の内容」は観測できず、
//! 完全復元は原理的に不可能（周囲からの近似復元になる）。
//!
//! 方針:
//! - **マスク推定**「透かしは全ページで一定・内容はページごとに変化する」性質を使い、
//!   切り出し（同じ正規化矩形）をページ間で位置合わせ（±[`ALIGN_RANGE`]px 相関探索）した上で、
//!   画素ごと「紙地より暗い（平均偏差 ≥ [`MASK_DEV_THRESHOLD`]）かつ
//!   ページ間ばらつきが小さい（< [`MASK_SPREAD_THRESHOLD`]）」画素を透かしとする。
//!   1 枚だけの切り出しは「紙地（明るい側 95 パーセンタイル）から暗い画素」を仮マスクにする
//!   （内容の文字も暗いので誤って含む。サンプル追加で解消）。
//! - **除去（インペイント）** マスク内のみを、マスク外の周囲画素から 5×5 中央値の
//!   オニオンピール拡散（外側から 1px ずつ縮めながら置換）で埋める。マスク外は一切触らない。
//! - **透かし不在ページのスキップ** マスク画素の紙地からの平均偏差が小さいページは
//!   no-op（適用時に判定）。

use image::{DynamicImage, Rgb, RgbImage};

/// 推定時の最大辺（px）。切り出しはここへ縮小してから解析する（高速化・メモリ削減）。
const ESTIMATE_MAX_EDGE: u32 = 400;
/// マスク判定: 紙地（明るい側 95 パーセンタイル）よりこれ以上暗い画素を候補にする
/// （平均偏差の下限）。
const MASK_DEV_THRESHOLD: u8 = 25;
/// マスク判定: ページ間のばらつき（最大−最小）がこれ**未満**の画素を透かしとみなす
/// （内容はページごとに変化するのでばらつきが大きく、透かしは一定なので小さい）。
const MASK_SPREAD_THRESHOLD: u8 = 35;
/// ページ間の位置合わせの探索範囲（±px）。
const ALIGN_RANGE: i32 = 4;
/// 適用時: マスク画素の紙地からの平均偏差がこれ未満のページは
/// 「透かしが写っていない」とみなして何もしない（no-op）。
const PRESENT_DEV: u8 = 12;
/// マスクの α を「透かし」とみなすしきい値。
const MASK_ALPHA_THRESHOLD: u8 = 128;

/// 推定した透かしのテンプレート。
///
/// 正規化矩形 (x, y, w, h) 内の画素ごと α グリッド（grid_w×grid_h、行優先、0..255）。
/// α ≥ [`MASK_ALPHA_THRESHOLD`] のセルが除去対象。`masked` はマスクセル数（UI 表示用）。
#[derive(Debug, Clone)]
pub struct WatermarkTemplate {
    /// 正規化矩形（0..1）
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// 推定グリッドの寸法（切り出しを最大辺 [`ESTIMATE_MAX_EDGE`] に縮小した寸法）
    pub grid_w: u32,
    pub grid_h: u32,
    /// 画素ごと α（0..255、行優先）
    pub alpha: Vec<u8>,
    /// マスクされたセル数
    pub masked: usize,
}

/// 複数ページの切り出し（同じ正規化矩形の位置）から透かしマスクを推定する。
///
/// 切り出しは各ページの同じ正規化位置を矩形で切り取った画像。ページ数は 1 枚以上。
/// 1 枚だけの場合は「紙地より暗い画素」を仮マスクにし、複数枚の場合は位置合わせ後に
/// ページ間ばらつきで内容と透かしを分類する。マスクは 1px 膨張してエッジを覆う。
/// 透かしとみなす画素が 1 つも無ければ None。
pub fn estimate_template(
    crops: &[DynamicImage],
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> Option<WatermarkTemplate> {
    if crops.is_empty() {
        return None;
    }
    let prepared: Vec<RgbImage> = crops.iter().map(prepare_crop).collect();
    let alums: Vec<Vec<u8>> = prepared.iter().map(luminance).collect();
    let (rw, rh) = (prepared[0].width(), prepared[0].height());
    if rw < 2 || rh < 2 {
        return None;
    }
    let paper = paper_luminance(&alums[0]);

    let mut mask = vec![0u8; (rw as usize) * (rh as usize)];

    if prepared.len() == 1 {
        // 1 枚だけ: 紙地から MASK_DEV_THRESHOLD 以上暗い画素を仮マスクにする
        // （内容の文字も暗いので誤って含む。サンプル追加で解消される）
        for (i, &v) in alums[0].iter().enumerate() {
            if paper.saturating_sub(v) >= MASK_DEV_THRESHOLD {
                mask[i] = 1;
            }
        }
    } else {
        // 複数枚: 参照（先頭）に対してシフトを探索し、共通領域で画素ごとに分類する
        let shifts: Vec<(i32, i32)> = prepared[1..]
            .iter()
            .enumerate()
            .map(|(k, crop)| {
                let (cw, ch) = (crop.width(), crop.height());
                best_shift(&alums[0], (rw, rh), &alums[k + 1], (cw, ch))
            })
            .collect();
        // 全ページで有効な共通領域（参照座標系の矩形）
        let mut x0 = 0i64;
        let mut y0 = 0i64;
        let mut x1 = rw as i64;
        let mut y1 = rh as i64;
        for (k, crop) in prepared[1..].iter().enumerate() {
            let (dx, dy) = shifts[k];
            x0 = x0.max(dx.max(0) as i64);
            y0 = y0.max(dy.max(0) as i64);
            x1 = x1.min(dx as i64 + crop.width() as i64).min(rw as i64);
            y1 = y1.min(dy as i64 + crop.height() as i64).min(rh as i64);
        }
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let mut values: Vec<u8> = Vec::with_capacity(prepared.len());
        for gy in y0..y1 {
            for gx in x0..x1 {
                values.clear();
                values.push(alums[0][(gy * rw as i64 + gx) as usize]);
                for (k, &(dx, dy)) in shifts.iter().enumerate() {
                    let ox = gx - dx as i64;
                    let oy = gy - dy as i64;
                    let cw = prepared[k + 1].width() as i64;
                    values.push(alums[k + 1][(oy * cw + ox) as usize]);
                }
                let mut mn = 255u8;
                let mut mx = 0u8;
                let mut sum = 0u32;
                for &v in &values {
                    mn = mn.min(v);
                    mx = mx.max(v);
                    sum += v as u32;
                }
                let mean = (sum / values.len() as u32) as u8;
                let spread = mx - mn;
                if paper.saturating_sub(mean) >= MASK_DEV_THRESHOLD && spread < MASK_SPREAD_THRESHOLD
                {
                    mask[(gy * rw as i64 + gx) as usize] = 1;
                }
            }
        }
    }

    // 1px 膨張（8 近傍）してエッジを覆う
    let mut dilated = mask.clone();
    for y in 0..rh {
        for x in 0..rw {
            if mask[y as usize * rw as usize + x as usize] == 1 {
                continue;
            }
            let mut any = false;
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = x as i64 + dx as i64;
                    let ny = y as i64 + dy as i64;
                    if nx >= 0 && ny >= 0 && nx < rw as i64 && ny < rh as i64
                        && mask[ny as usize * rw as usize + nx as usize] == 1
                    {
                        any = true;
                    }
                }
            }
            if any {
                dilated[y as usize * rw as usize + x as usize] = 1;
            }
        }
    }

    let masked = dilated.iter().filter(|&&v| v == 1).count();
    if masked == 0 {
        return None;
    }
    let alpha: Vec<u8> = dilated.iter().map(|&v| if v == 1 { 255 } else { 0 }).collect();
    Some(WatermarkTemplate {
        x,
        y,
        w,
        h,
        grid_w: rw,
        grid_h: rh,
        alpha,
        masked,
    })
}

/// 切り出しを推定用に縮小する（max edge [`ESTIMATE_MAX_EDGE`]、拡大はしない）。
fn prepare_crop(img: &DynamicImage) -> RgbImage {
    let (w, h) = (img.width(), img.height());
    let scale = (ESTIMATE_MAX_EDGE as f32 / w.max(1) as f32)
        .min(ESTIMATE_MAX_EDGE as f32 / h.max(1) as f32)
        .min(1.0);
    if scale < 1.0 {
        img.resize(
            (w as f32 * scale).round().max(1.0) as u32,
            (h as f32 * scale).round().max(1.0) as u32,
            image::imageops::FilterType::Triangle,
        )
        .to_rgb8()
    } else {
        img.to_rgb8()
    }
}

/// 輝度（Rec. 601）。
fn luminance(rgb: &RgbImage) -> Vec<u8> {
    rgb.pixels()
        .map(|p| {
            ((p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000) as u8
        })
        .collect()
}

fn luma_of(r: u8, g: u8, b: u8) -> u8 {
    ((r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000) as u8
}

/// 紙地の明るさ = 明るい側 95 パーセンタイル（これより暗い画素が透かし候補）。
fn paper_luminance(lum: &[u8]) -> u8 {
    let mut hist = [0u32; 256];
    for &v in lum {
        hist[v as usize] += 1;
    }
    let total = lum.len() as u64;
    let mut acc = 0u64;
    for (v, &count) in hist.iter().enumerate() {
        acc += count as u64;
        if acc * 100 >= total * 95 {
            return v as u8;
        }
    }
    255
}

/// 参照 (ref) に対する 2 枚目 (other) の最適シフト（±[`ALIGN_RANGE`]px、SSD 最小）。
fn best_shift(
    ref_lum: &[u8],
    (rw, rh): (u32, u32),
    other_lum: &[u8],
    (ow, oh): (u32, u32),
) -> (i32, i32) {
    let (rw, rh, ow, oh) = (rw as i64, rh as i64, ow as i64, oh as i64);
    let mut best = (0i32, 0i32);
    let mut best_score = f64::MAX;
    for dy in -ALIGN_RANGE..=ALIGN_RANGE {
        for dx in -ALIGN_RANGE..=ALIGN_RANGE {
            // other を (dx, dy) ずらしたときの共通領域（参照座標系）で SSD
            let x0 = dx.max(0) as i64;
            let y0 = dy.max(0) as i64;
            let x1 = (dx as i64 + ow).min(rw);
            let y1 = (dy as i64 + oh).min(rh);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let mut s = 0f64;
            let mut n = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let ox = x - dx as i64;
                    let oy = y - dy as i64;
                    let d = ref_lum[(y * rw + x) as usize] as f64
                        - other_lum[(oy * ow + ox) as usize] as f64;
                    s += d * d;
                    n += 1;
                }
            }
            if n > 0 {
                let score = s / n as f64;
                if score < best_score {
                    best_score = score;
                    best = (dx, dy);
                }
            }
        }
    }
    best
}

/// α グリッドを描画用のプレビュー画像にする（masked = 白、それ以外 = 暗いグレー）。
/// UI で「何が除去されるか」を確認するために使う。
pub fn mask_preview(template: &WatermarkTemplate) -> RgbImage {
    let mut img = RgbImage::new(template.grid_w, template.grid_h);
    for (i, &a) in template.alpha.iter().enumerate() {
        let v = if a >= MASK_ALPHA_THRESHOLD { 255 } else { 0x2a };
        let x = (i as u32) % template.grid_w;
        let y = (i as u32) / template.grid_w;
        img.put_pixel(x, y, Rgb([v, v, v]));
    }
    img
}

/// `EditOp::WatermarkRemove::apply` の本体。
///
/// α グリッドをページ矩形へバイリニア拡大 → マスク画素の紙地からの平均偏差が
/// [`PRESENT_DEV`] 未満なら no-op（透かしが写っていないページ）→ オニオンピール拡散で
/// マスク内を埋める（埋め替え時に strength で元画像とブレンド）→ マスク外は不変。
pub fn apply_watermark_remove(
    img: &mut DynamicImage,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    grid_w: u32,
    grid_h: u32,
    alpha: &[u8],
    strength: f32,
) {
    if strength <= 0.0 {
        return;
    }
    if grid_w == 0 || grid_h == 0 || alpha.len() != (grid_w as usize) * (grid_h as usize) {
        return;
    }
    let (iw, ih) = (img.width(), img.height());
    if iw < 2 || ih < 2 {
        return;
    }
    // 正規化矩形 → 画素矩形（画像端にクランプ）
    let rx0 = ((x * iw as f32).round().clamp(0.0, iw as f32 - 1.0)) as u32;
    let ry0 = ((y * ih as f32).round().clamp(0.0, ih as f32 - 1.0)) as u32;
    let rx1 = ((x + w) * iw as f32)
        .round()
        .clamp(rx0 as f32 + 1.0, iw as f32) as u32;
    let ry1 = ((y + h) * ih as f32)
        .round()
        .clamp(ry0 as f32 + 1.0, ih as f32) as u32;
    let rw = (rx1 - rx0).min(iw - rx0);
    let rh = (ry1 - ry0).min(ih - ry0);
    if rw < 2 || rh < 2 {
        return;
    }

    let mut rgba = img.to_rgba8();
    let mut mask = build_rect_mask(alpha, grid_w, grid_h, rw, rh);
    if mask.iter().all(|&v| v == 0) {
        return;
    }
    // 透かしが写っているか: マスク画素の紙地（矩形の明るい側 95%）からの平均偏差が
    // 小さければ「このページには透かしが無い」として何もしない
    let paper = rect_paper_luminance(&rgba, rx0, ry0, rw, rh);
    let mut dev_sum = 0u64;
    let mut dev_n = 0u64;
    for y in 0..rh {
        for x in 0..rw {
            if mask[y as usize * rw as usize + x as usize] != 1 {
                continue;
            }
            let p = rgba.get_pixel(rx0 + x, ry0 + y);
            dev_sum += paper.abs_diff(luma_of(p[0], p[1], p[2])) as u64;
            dev_n += 1;
        }
    }
    if dev_n > 0 && (dev_sum as f64 / dev_n as f64) < PRESENT_DEV as f64 {
        return;
    }

    onion_peel_inpaint(&mut rgba, &mut mask, rx0, ry0, rw, rh, strength);
    *img = DynamicImage::ImageRgba8(rgba);
}

/// α グリッド（grid_w×grid_h）を矩形（rw×rh）へバイリニア拡大したマスクを作る。
/// 1 = 透かし（除去対象）、0 = それ以外。
fn build_rect_mask(alpha: &[u8], grid_w: u32, grid_h: u32, rw: u32, rh: u32) -> Vec<u8> {
    let mut mask = vec![0u8; (rw as usize) * (rh as usize)];
    let gw = grid_w as f32;
    let gh = grid_h as f32;
    for y in 0..rh {
        let fy = (y as f32 + 0.5) / rh as f32;
        let gy = fy * (gh - 1.0);
        for x in 0..rw {
            let fx = (x as f32 + 0.5) / rw as f32;
            let gx = fx * (gw - 1.0);
            if bilinear_alpha(alpha, grid_w, gx, gy) >= MASK_ALPHA_THRESHOLD as f32 {
                mask[y as usize * rw as usize + x as usize] = 1;
            }
        }
    }
    mask
}

/// α グリッドのバイリニアサンプル（gx, gy はグリッド座標、範囲内にクランプされる）。
fn bilinear_alpha(alpha: &[u8], grid_w: u32, gx: f32, gy: f32) -> f32 {
    let gw = grid_w as usize;
    let x0 = (gx.floor() as usize).min(gw - 1);
    let y0 = (gy.floor() as usize).min(alpha.len() / gw - 1);
    let x1 = (x0 + 1).min(gw - 1);
    let y1 = (y0 + 1).min(alpha.len() / gw - 1);
    let tx = (gx - x0 as f32).clamp(0.0, 1.0);
    let ty = (gy - y0 as f32).clamp(0.0, 1.0);
    let a00 = alpha[y0 * gw + x0] as f32;
    let a10 = alpha[y0 * gw + x1] as f32;
    let a01 = alpha[y1 * gw + x0] as f32;
    let a11 = alpha[y1 * gw + x1] as f32;
    let top = a00 * (1.0 - tx) + a10 * tx;
    let bot = a01 * (1.0 - tx) + a11 * tx;
    top * (1.0 - ty) + bot * ty
}

/// 矩形領域の紙地の明るさ（明るい側 95 パーセンタイルの輝度）。
fn rect_paper_luminance(rgba: &image::RgbaImage, rx0: u32, ry0: u32, rw: u32, rh: u32) -> u8 {
    let mut hist = [0u32; 256];
    for y in ry0..ry0 + rh {
        for x in rx0..rx0 + rw {
            let p = rgba.get_pixel(x, y);
            hist[luma_of(p[0], p[1], p[2]) as usize] += 1;
        }
    }
    let total = (rw as u64) * (rh as u64);
    let mut acc = 0u64;
    for (v, &count) in hist.iter().enumerate() {
        acc += count as u64;
        if acc * 100 >= total * 95 {
            return v as u8;
        }
    }
    255
}

/// マスク画素（矩形座標 (x, y)）が「既知」か: 矩形外は既知、矩形内は mask == 0 が既知。
fn cell_known(mask: &[u8], rw: u32, rh: u32, x: i64, y: i64) -> bool {
    if x < 0 || y < 0 || x >= rw as i64 || y >= rh as i64 {
        return true;
    }
    mask[y as usize * rw as usize + x as usize] == 0
}

fn has_known_neighbor(mask: &[u8], rw: u32, rh: u32, x: i64, y: i64) -> bool {
    cell_known(mask, rw, rh, x + 1, y)
        || cell_known(mask, rw, rh, x - 1, y)
        || cell_known(mask, rw, rh, x, y + 1)
        || cell_known(mask, rw, rh, x, y - 1)
}

/// オニオンピール拡散: マスク領域を外側から 1px ずつ縮めながら、
/// 窓（5×5）内の「既知」画素の中央値で置換する。マスク外の画素は一切触らない。
/// 置換時に strength で元の値とブレンドする（strength 1.0 で完全な修復値）。
fn onion_peel_inpaint(
    rgba: &mut image::RgbaImage,
    mask: &mut [u8],
    rx0: u32,
    ry0: u32,
    rw: u32,
    rh: u32,
    strength: f32,
) {
    let rw_u = rw as usize;
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    // 初期境界: 既知の 4 近傍を持つマスク画素
    for y in 0..rh {
        for x in 0..rw {
            let i = y as usize * rw_u + x as usize;
            if mask[i] == 1 && has_known_neighbor(mask, rw, rh, x as i64, y as i64) {
                mask[i] = 2; // キュー済み
                queue.push_back(i);
            }
        }
    }
    while let Some(i) = queue.pop_front() {
        let x = (i % rw_u) as u32;
        let y = (i / rw_u) as u32;
        // 5×5 窓内の既知画素の中央値（RGB 独立）
        let mut rs = [0u8; 25];
        let mut gs = [0u8; 25];
        let mut bs = [0u8; 25];
        let mut n = 0usize;
        for dy in -2i64..=2 {
            for dx in -2i64..=2 {
                let xx = x as i64 + dx;
                let yy = y as i64 + dy;
                // 画像の外は参照できない（既知扱いにはしない）
                if xx < 0 || yy < 0 {
                    continue;
                }
                let ix = rx0 as i64 + xx;
                let iy = ry0 as i64 + yy;
                if ix >= rgba.width() as i64 || iy >= rgba.height() as i64 {
                    continue;
                }
                if !cell_known(mask, rw, rh, xx, yy) {
                    continue;
                }
                let p = rgba.get_pixel(ix as u32, iy as u32);
                rs[n] = p[0];
                gs[n] = p[1];
                bs[n] = p[2];
                n += 1;
            }
        }
        if n == 0 {
            continue; // 既知画素が 1 つも無い（孤立）→ そのまま残す
        }
        rs[..n].sort_unstable();
        gs[..n].sort_unstable();
        bs[..n].sort_unstable();
        let med_r = rs[n / 2];
        let med_g = gs[n / 2];
        let med_b = bs[n / 2];
        // 元の値（まだマスクのまま・未書き込み）と strength でブレンドする
        let p = rgba.get_pixel(rx0 + x, ry0 + y);
        let blend = |orig: u8, med: u8| {
            (orig as f32 * (1.0 - strength) + med as f32 * strength)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        rgba.put_pixel(
            rx0 + x,
            ry0 + y,
            image::Rgba([blend(p[0], med_r), blend(p[1], med_g), blend(p[2], med_b), p[3]]),
        );
        mask[i] = 0;
        // 4 近傍のマスク画素を境界へ追加（今埋めた画素が「既知」になった）
        for (dx, dy) in [(1i32, 0), (-1, 0), (0, 1), (0, -1)] {
            let nx = x as i64 + dx as i64;
            let ny = y as i64 + dy as i64;
            if nx < 0 || ny < 0 || nx >= rw as i64 || ny >= rh as i64 {
                continue;
            }
            let ni = ny as usize * rw_u + nx as usize;
            if mask[ni] == 1 && has_known_neighbor(mask, rw, rh, nx, ny) {
                mask[ni] = 2;
                queue.push_back(ni);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ページごとに異なる内容：明るい紙地 + シード依存の位置・濃さで内容ブロックを置く。
    /// 内容はページ間で重ならないようシードでオフセットする（透かしと区別するため）。
    fn paper_content(w: u32, h: u32, seed: u64) -> RgbImage {
        let mut img = RgbImage::from_pixel(w, h, Rgb([232, 232, 232]));
        let offx = (seed % 5) as u32;
        let offy = ((seed >> 4) % 5) as u32;
        let mut y = offy;
        while y + 3 < h {
            let mut x = offx;
            while x + 3 < w {
                let v = 70 + (((seed * 13) as u32 + x / 3 + y) % 120) as u8;
                for dy in 0..4 {
                    for dx in 0..4 {
                        img.put_pixel(x + dx, y + dy, Rgb([v, v, v]));
                    }
                }
                x += 12;
            }
            y += 12;
        }
        img
    }

    /// 不透明の透かし（暗いグレーの帯）。正規化矩形 rect 内の一部（y 0.42..0.58）に描く。
    fn composite_watermark(
        img: &mut DynamicImage,
        rect: (f32, f32, f32, f32),
        color: [u8; 3],
    ) {
        let (nx, ny, nw, nh) = rect;
        let (w, h) = (img.width(), img.height());
        let x0 = (nx * w as f32) as u32;
        let x1 = ((nx + nw) * w as f32) as u32;
        let y_lo = (ny * h as f32 + nh * h as f32 * 0.42) as u32;
        let y_hi = (ny * h as f32 + nh * h as f32 * 0.58) as u32;
        let rgb = img.as_mut_rgb8().unwrap();
        for y in y_lo..y_hi {
            for x in x0..x1 {
                rgb.put_pixel(x, y, Rgb(color));
            }
        }
    }

    /// 透かし入りページ（内容 + 透かし帯）を作る。
    fn watermarked_page(w: u32, h: u32, seed: u64) -> DynamicImage {
        let mut img = DynamicImage::ImageRgb8(paper_content(w, h, seed));
        composite_watermark(&mut img, (0.35, 0.45, 0.3, 0.12), [95, 95, 95]);
        img
    }

    /// ページから透かし矩形を切り出す。
    fn crop_rect(img: &DynamicImage) -> DynamicImage {
        let (w, h) = (img.width(), img.height());
        let x0 = (0.35 * w as f32) as u32;
        let y0 = (0.45 * h as f32) as u32;
        let cw = (0.3 * w as f32) as u32;
        let ch = (0.12 * h as f32) as u32;
        DynamicImage::ImageRgba8(image::imageops::crop_imm(img, x0, y0, cw, ch).to_image())
    }

    /// グリッド座標 → 正規化座標（セル中心）での矩形内判定。
    fn in_rect(fx: f32, fy: f32) -> bool {
        // 透かし帯: 矩形内の y 0.42..0.58
        fx >= 0.0 && fx <= 1.0 && fy >= 0.42 && fy <= 0.58
    }

    fn cell_frac(t: &WatermarkTemplate, inner: impl Fn(f32, f32) -> bool) -> (usize, usize) {
        let mut masked = 0;
        let mut total = 0;
        for gy in 0..t.grid_h {
            for gx in 0..t.grid_w {
                let fx = (gx as f32 + 0.5) / t.grid_w as f32;
                let fy = (gy as f32 + 0.5) / t.grid_h as f32;
                if inner(fx, fy) {
                    total += 1;
                    if t.alpha[(gy * t.grid_w + gx) as usize] >= MASK_ALPHA_THRESHOLD {
                        masked += 1;
                    }
                }
            }
        }
        (masked, total)
    }

    #[test]
    fn estimate_with_three_pages_separates_watermark_from_content() {
        let crops: Vec<DynamicImage> = [1u64, 7, 13]
            .iter()
            .map(|&seed| crop_rect(&watermarked_page(800, 1200, seed)))
            .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();

        // 透かし帯（グリフ）のセルはほぼすべてマスクされる
        let (glyph_masked, glyph_total) = cell_frac(&t, in_rect);
        assert!(glyph_total > 0);
        assert!(
            glyph_masked as f32 / glyph_total as f32 >= 0.9,
            "透かし帯はほぼマスクされる: {glyph_masked}/{glyph_total}"
        );
        // 帯の外（紙地 + 内容のみ）はほとんどマスクされない
        let (paper_masked, paper_total) = cell_frac(&t, |fx, fy| {
            fx >= 0.08
                && fx <= 0.92
                && ((fy >= 0.05 && fy <= 0.35) || (fy >= 0.62 && fy <= 0.92))
        });
        assert!(paper_total > 0);
        assert!(
            paper_masked as f32 / paper_total as f32 <= 0.1,
            "内容・紙地はマスクされない: {paper_masked}/{paper_total}"
        );
    }

    #[test]
    fn estimate_with_two_pages_still_works() {
        let crops: Vec<DynamicImage> = [3u64, 5]
            .iter()
            .map(|&seed| crop_rect(&watermarked_page(800, 1200, seed)))
            .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();
        let (glyph_masked, glyph_total) = cell_frac(&t, in_rect);
        assert!(glyph_masked as f32 / glyph_total as f32 >= 0.85);
    }

    #[test]
    fn estimate_single_crop_uses_dark_pixels_and_refines_with_more() {
        let single = crop_rect(&watermarked_page(800, 1200, 1));
        let t = estimate_template(&[single], 0.35, 0.45, 0.3, 0.12).unwrap();
        // 透かし帯はマスクされる
        let (glyph_masked, glyph_total) = cell_frac(&t, in_rect);
        assert!(glyph_masked as f32 / glyph_total as f32 >= 0.9);
        // 1 枚だけなので内容の文字（暗いブロック）も誤って含む
        let (band_only, _) = cell_frac(&t, in_rect);
        assert!(
            t.masked as usize > band_only,
            "1 枚サンプルは暗い内容も含む（サンプル追加で解消される）"
        );

        // 3 ページで再推定すると内容が消える
        let crops: Vec<DynamicImage> = [1u64, 7, 13]
            .iter()
            .map(|&seed| crop_rect(&watermarked_page(800, 1200, seed)))
            .collect();
        let refined = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();
        assert!(
            refined.masked < t.masked,
            "サンプル追加でマスクが精緻化される: {} -> {}",
            t.masked,
            refined.masked
        );
    }

    #[test]
    fn estimate_none_when_no_dark_area() {
        let blank = DynamicImage::ImageRgb8(RgbImage::from_pixel(100, 100, Rgb([240, 240, 240])));
        assert!(estimate_template(&[blank], 0.0, 0.0, 1.0, 1.0).is_none());
    }

    #[test]
    fn estimate_aligns_slightly_different_page_sizes() {
        // ページ寸法が少し異なっても同じ正規化位置の透かしを検出できる
        let crops: Vec<DynamicImage> = [
            crop_rect(&watermarked_page(800, 1200, 2)),
            crop_rect(&watermarked_page(824, 1188, 9)),
        ]
        .into_iter()
        .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();
        let (glyph_masked, glyph_total) = cell_frac(&t, in_rect);
        assert!(glyph_masked as f32 / glyph_total as f32 >= 0.8);
    }

    #[test]
    fn apply_inpaints_mask_and_leaves_outside_untouched() {
        let page = watermarked_page(800, 1200, 4);
        let crops: Vec<DynamicImage> = [1u64, 7, 13]
            .iter()
            .map(|&seed| crop_rect(&watermarked_page(800, 1200, seed)))
            .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();

        let before = page.clone();
        let mut after = page;
        EditOpWrapper::new(t).apply(&mut after);

        // 透かし帯の中心は暗い色でなくなる（周囲の紙地で埋められる）
        let after_center = after.to_rgba8();
        let center = after_center.get_pixel(400, 612);
        let lum = luma_of(center[0], center[1], center[2]);
        assert!(lum > 150, "透かし帯が埋められている: lum={lum}");

        // 帯の外（±4px の余白込み）は一切変化しない
        let before_rgba = before.to_rgba8();
        let after_rgba = after.to_rgba8();
        let mut changed = 0usize;
        for y in 0..1200 {
            for x in 0..800 {
                let in_band = x >= 276 && x < 524 && y >= 596 && y < 628;
                if in_band {
                    continue;
                }
                if before_rgba.get_pixel(x, y) != after_rgba.get_pixel(x, y) {
                    changed += 1;
                }
            }
        }
        assert_eq!(changed, 0, "マスク外 ({changed} px) は不変でなければならない");
    }

    #[test]
    fn apply_strength_zero_is_identity() {
        let mut page = watermarked_page(800, 1200, 4);
        let crops: Vec<DynamicImage> = [1u64, 7, 13]
            .iter()
            .map(|&seed| crop_rect(&watermarked_page(800, 1200, seed)))
            .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();

        let before = page.clone();
        let mut op = EditOpWrapper::new(t);
        op.strength = 0.0;
        op.apply(&mut page);
        assert_eq!(page.to_rgba8(), before.to_rgba8(), "strength 0 は無変化");
    }

    #[test]
    fn apply_absent_page_is_noop() {
        let crops: Vec<DynamicImage> = [1u64, 7, 13]
            .iter()
            .map(|&seed| crop_rect(&watermarked_page(800, 1200, seed)))
            .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();

        // 透かしの無いページ（その矩形は紙地だけ）へ適用すると何も起きない
        let mut absent = DynamicImage::ImageRgb8(RgbImage::from_pixel(800, 1200, Rgb([232, 232, 232])));
        let before = absent.clone();
        EditOpWrapper::new(t).apply(&mut absent);
        assert_eq!(absent.to_rgba8(), before.to_rgba8(), "透かし不在ページは no-op");
    }

    #[test]
    fn watermark_op_serde_roundtrip() {
        use crate::ops::EditOp;
        let op = EditOp::WatermarkRemove {
            x: 0.1,
            y: 0.2,
            w: 0.3,
            h: 0.4,
            grid_w: 12,
            grid_h: 8,
            alpha: vec![0, 255, 128, 7],
            strength: 1.0,
        };
        let json = serde_json::to_string(&op).unwrap();
        let back: EditOp = serde_json::from_str(&json).unwrap();
        assert_eq!(op, back);
    }

    /// テスト用の薄いラッパー（EditOp::WatermarkRemove と同一の apply を公開）。
    struct EditOpWrapper {
        t: crate::watermark::WatermarkTemplate,
        strength: f32,
    }
    impl EditOpWrapper {
        fn new(t: crate::watermark::WatermarkTemplate) -> Self {
            Self { t, strength: 1.0 }
        }
        fn apply(&self, img: &mut DynamicImage) {
            crate::watermark::apply_watermark_remove(
                img,
                self.t.x,
                self.t.y,
                self.t.w,
                self.t.h,
                self.t.grid_w,
                self.t.grid_h,
                &self.t.alpha,
                self.strength,
            );
        }
    }
}