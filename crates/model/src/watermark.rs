//! ウォーターマーク（透かし）除去。
//!
//! 前提（2026-12-10 ユーザー確認済み）: 透かしは**不透明**で、各ページの
//! **ほぼ同じ正規化位置**に写り込む。不透明のため「透かしの下の内容」は観測できず、
//! 完全復元は原理的に不可能（周囲からの近似復元になる）。
//!
//! 方針:
//! - **マスク推定**「透かしは全ページで一定・内容はページごとに変化する」性質を使い、
//!   切り出し（同じ正規化矩形）をページ間で位置合わせ（±[`ALIGN_RANGE`]px 相関探索）した上で、
//!   画素ごと「紙地または局所周囲から乖離している（平均偏差 ≥ [`MASK_DEV_THRESHOLD`]）かつ
//!   ページ間ばらつきが小さい（< [`MASK_SPREAD_THRESHOLD`]）」画素を透かしとする。
//!   透かしは墨のように**紙より暗い**ものに限らない（白浮き・光沢・淡い模様・内容の上に
//!   重なる場合も対象）。紙地との比較に加えて局所窓メディアン（[`MASK_LOCAL_HALF`]）との
//!   差分も見るため、周囲の写真などと同程度の明るさでもコントラストで分離できる。
//!   1 枚だけの切り出しは同じ判定で仮マスクを作る（内容の文字も暗いので誤って含む。
//!   サンプル追加で解消）。
//! - **除去（インペイント）** マスク内のみを、マスク外の周囲画素から Telea の
//!   Fast Marching Method で埋める（境界から距離順に確定させ、確定済み画素を
//!   等輝度線方向・距離・レベルセット距離で重み付き平均して伝播）。マスク外は一切触らない。
//! - **透かし不在ページのスキップ** マスク画素の紙地からの平均偏差が小さいページは
//!   no-op（適用時に判定）。

use image::{DynamicImage, Rgb, RgbImage};

/// 推定時の最大辺（px）。切り出しはここへ縮小してから解析する（高速化・メモリ削減）。
const ESTIMATE_MAX_EDGE: u32 = 400;
/// マスク判定: 紙地（ヒストグラム最頻値 = モード）または局所窓メディアンから
/// これ以上乖離した画素を候補にする（平均偏差の下限。暗い/明るい両方向）。
/// ページ間ばらつきフィルタ（[`MASK_SPREAD_THRESHOLD`]）と組み合わせるので、
/// 淡い透かし（紙と数階調しか違わない）も拾えるよう 25 → 15 に下げている。
const MASK_DEV_THRESHOLD: u8 = 15;
/// ページ間のばらつき（最大−最小）がこれ**未満**の画素を透かしとみなす
/// （内容はページごとに変化するのでばらつきが大きく、透かしは一定なので小さい）。
const MASK_SPREAD_THRESHOLD: u8 = 35;
/// ページ間の位置合わせの探索範囲（±px）。
const ALIGN_RANGE: i32 = 4;
/// 適用時: マスク画素の紙地からの平均偏差がこれ未満のページは
/// 「透かしが写っていない」とみなして何もしない（no-op）。
const PRESENT_DEV: u8 = 12;
/// マスクの α を「透かし」とみなすしきい値。
const MASK_ALPHA_THRESHOLD: u8 = 128;
/// マスク推定時の局所窓半幅（窓は (2×これ+1)² px）。紙地と同程度の明るさの
/// 透かしを、周囲の内容（写真等）との局所コントラストで検出するための参照値。
const MASK_LOCAL_HALF: i32 = 2;
/// 種マスクの 8 近傍拡張（[`grow_mask`]）の値許容差（±）。淡い透かしで紙地との
/// 偏差が小さくても、端の検出分と同じ値クラスのまとまりとして全域を覆えるようにする。
const MASK_GROW_TOL: u8 = 30;
/// 紙地との輝度差がこれ以下の画素は「背景（内容のエッジ等）」としてマスク候補から外す。
/// 局所コントラスト項は内容ブロックの隣の紙地も拾ってしまうため、
/// 紙地とほぼ同値の画素を除くと、内容の縁の誤検出が防げる。
const MASK_PAPER_MARGIN: u8 = 5;
/// 領域拡張（[`grow_mask`]）の対象にするページ間ばらつきの上限。
/// 拡張は同値クラスで 8 近傍を連鎖するため、種検出（[`MASK_SPREAD_THRESHOLD`]）より
/// 厳しくしておかないと、ばらつきが偶然小さい内容（写真のなめらかな濃淡等）へ
/// 連鎖して誤除去してしまう。真の透かしはページ間でほぼ完全一致（ばらつき ≈ 0）。
const MASK_GROW_SPREAD: u8 = 10;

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
/// 1 枚だけの場合は「紙地または局所周囲から乖離した画素」を仮マスクにし、複数枚の場合は
/// 位置合わせ後にページ間ばらつきで内容と透かしを分類する。その後、種マスクを
/// 同値クラスの低ばらつき領域へ 8 近傍拡張し、最後に 1px 膨張してエッジを覆う。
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
        // 1 枚だけ: 紙地または局所周囲から乖離した画素を仮マスクにする
        // （内容の文字も暗いので誤って含む。サンプル追加で解消される）
        for (i, &v) in alums[0].iter().enumerate() {
            let x = (i % rw as usize) as i64;
            let y = (i / rw as usize) as i64;
            // 紙地の画素（誤差 5 以内）は内容のエッジで局所コントラストが大きくても
            // 種にしない（内容ブロックの縁の紙地が誤検出されるのを防ぐ）
            if paper.abs_diff(v) >= MASK_DEV_THRESHOLD
                || (paper.abs_diff(v) > MASK_PAPER_MARGIN
                    && local_median_luma(&alums[0], rw, rh, x, y).abs_diff(v) >= MASK_DEV_THRESHOLD)
            {
                mask[i] = 1;
            }
        }
        // シングルは全画素が候補（ページ間ばらつきを判定できないため）
        let candidates = vec![1u8; (rw as usize) * (rh as usize)];
        grow_mask(&mut mask, &candidates, &alums[0], rw, rh, paper);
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
        // 領域拡張用: ページ間ばらつきが小さい画素（成長候補 = 極小ばらつき）と各画素の平均値
        let mut grow_cand = vec![0u8; (rw as usize) * (rh as usize)];
        let mut means = vec![0u8; (rw as usize) * (rh as usize)];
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
                if spread < MASK_SPREAD_THRESHOLD
                    // 紙地とほぼ同値（±MASK_PAPER_MARGIN）の画素は背景扱いで候補にしない
                    && paper.abs_diff(mean) > MASK_PAPER_MARGIN
                {
                    means[(gy * rw as i64 + gx) as usize] = mean;
                    if spread < MASK_GROW_SPREAD {
                        grow_cand[(gy * rw as i64 + gx) as usize] = 1;
                    }
                    // 紙地からの乖離（暗い/明るい両方向）に加え、局所周囲（参照ページの
                    // メディアン窓）とのコントラストも見る。内容の上に重なった淡い透かしは、
                    // 明るさが紙地と同程度でも周囲から浮いていればここで検出できる。
                    if paper.abs_diff(mean) >= MASK_DEV_THRESHOLD
                        || local_median_luma(&alums[0], rw, rh, gx, gy).abs_diff(mean)
                            >= MASK_DEV_THRESHOLD
                    {
                        mask[(gy * rw as i64 + gx) as usize] = 1;
                    }
                }
            }
        }
        // 検出できた種（端・模様の一部）から、同じ値クラスの低ばらつき領域へ拡張する。
        // 拡張対象はページ間ばらつきが極小（MASK_GROW_SPREAD 未満）の画素に限る
        // （ばらつきが偶然小さい内容へ連鎖して誤除去するのを防ぐ）。
        grow_mask(&mut mask, &grow_cand, &means, rw, rh, paper);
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

/// ヒストグラムから紙地の明るさを求める（明るい側 ≥128 の最頻値 = モード）。
///
/// 旧実装の「明るい側 95 パーセンタイル」は、**紙より明るい**透かし（白浮き・光沢）が
/// 面積の 5% を超えるとパーセンタイルが透かし側に寄ってしまい、透かしを「紙地」と
/// 誤認して本物の紙地（相対的に暗い）をすべて透かし扱いしてしまう。面積の大半を
/// 占める「紙地」を拾うには最頻値（明るい側から優先）が頑健。
fn paper_from_hist(hist: &[u32; 256]) -> u8 {
    let mut best_v = 127u8;
    let mut best_n = 0u32;
    for (v, &count) in hist.iter().enumerate().skip(128) {
        if count > best_n {
            best_n = count;
            best_v = v as u8;
        }
    }
    if best_n == 0 {
        // 明るい側に画素が無い（暗い原稿）場合は全体の最頻値へフォールバック
        for (v, &count) in hist.iter().enumerate() {
            if count > best_n {
                best_n = count;
                best_v = v as u8;
            }
        }
    }
    best_v
}

/// 切り出し内の紙地の明るさ（[`paper_from_hist`]）。
fn paper_luminance(lum: &[u8]) -> u8 {
    let mut hist = [0u32; 256];
    for &v in lum {
        hist[v as usize] += 1;
    }
    paper_from_hist(&hist)
}

/// 画素 (x, y) 周辺の (2×[`MASK_LOCAL_HALF`]+1)² 窓の輝度メディアン。
/// 切り出し端では窓が欠ける（クランプ）ので、そのぶん小さな窓で求める。
/// 透かしが紙地と同程度の明るさでも、周囲の内容（写真等）との局所コントラストで
/// 検出するための参照値。
fn local_median_luma(lum: &[u8], w: u32, h: u32, x: i64, y: i64) -> u8 {
    let mut vals = Vec::with_capacity(
        (2 * MASK_LOCAL_HALF + 1) as usize * (2 * MASK_LOCAL_HALF + 1) as usize,
    );
    for dy in -MASK_LOCAL_HALF..=MASK_LOCAL_HALF {
        for dx in -MASK_LOCAL_HALF..=MASK_LOCAL_HALF {
            let nx = x + dx as i64;
            let ny = y + dy as i64;
            if nx >= 0 && ny >= 0 && nx < w as i64 && ny < h as i64 {
                vals.push(lum[(ny * w as i64 + nx) as usize]);
            }
        }
    }
    vals.sort_unstable();
    vals[vals.len() / 2]
}

/// 種マスクを 8 近傍で拡張する（BFS）。
///
/// 「候補（シングルは全画素 / マルチはページ間ばらつきが小さい画素）」かつ
/// 値が現在のセルと ±[`MASK_GROW_TOL`] 以内なら同じ透かし領域として採用する。
/// 淡い透かしは内部がほぼ平坦で紙地からの偏差が小さいため端だけでは検出しきれないが、
/// 端の検出分を種に、同じ値クラスのまとまりとして帯全体を覆えるようにする
/// （内容の上に重なった場合でも、周囲の内容画素はページ間ばらつきが大きく
/// 候補にならないため混入しない）。
fn grow_mask(mask: &mut [u8], candidates: &[u8], values: &[u8], rw: u32, rh: u32, paper: u8) {
    let mut queue: Vec<usize> = mask
        .iter()
        .enumerate()
        .filter(|&(_, &m)| m == 1)
        .map(|(i, _)| i)
        .collect();
    let mut qi = 0usize;
    while qi < queue.len() {
        let idx = queue[qi];
        qi += 1;
        let v = values[idx];
        let x = (idx % rw as usize) as i64;
        let y = (idx / rw as usize) as i64;
        for dy in -1i32..=1 {
            for dx in -1i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = x + dx as i64;
                let ny = y + dy as i64;
                if nx < 0 || ny < 0 || nx >= rw as i64 || ny >= rh as i64 {
                    continue;
                }
                let ni = (ny * rw as i64 + nx) as usize;
                if mask[ni] == 1 || candidates[ni] == 0 {
                    continue;
                }
                // 紙地とほぼ同値（背景）へは拡張しない
                if paper.abs_diff(values[ni]) <= MASK_PAPER_MARGIN {
                    continue;
                }
                if values[ni].abs_diff(v) <= MASK_GROW_TOL {
                    mask[ni] = 1;
                    queue.push(ni);
                }
            }
        }
    }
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
/// [`PRESENT_DEV`] 未満なら no-op（透かしが写っていないページ）→ FMM インペイントで
/// マスク内を周囲から埋める（埋め替え時に strength で元画像とブレンド）→ マスク外は不変。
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
    let mask = build_rect_mask(alpha, grid_w, grid_h, rw, rh);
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

    inpaint_fmm(&mut rgba, &mask, rx0, ry0, rw, rh, strength);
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

/// 矩形領域の紙地の明るさ（[`paper_from_hist`]）。
fn rect_paper_luminance(rgba: &image::RgbaImage, rx0: u32, ry0: u32, rw: u32, rh: u32) -> u8 {
    let mut hist = [0u32; 256];
    for y in ry0..ry0 + rh {
        for x in rx0..rx0 + rw {
            let p = rgba.get_pixel(x, y);
            hist[luma_of(p[0], p[1], p[2]) as usize] += 1;
        }
    }
    paper_from_hist(&hist)
}

/// Telea の Fast Marching Method（FMM）によるインペイント。
///
/// マスク内の画素を「境界からの距離が小さい順」に確定させながら、
/// 確定済みの周囲画素の重み付き平均で値を埋める。重みは
/// 等輝度線（アイソフォート）方向の寄与 × 距離減衰 × レベルセット距離で、
/// グラデーションや文字の輪郭を周囲の情報から自然に引き継ぐ。
/// マスク外の画素は一切触らない（窓は確定済み画素のみを参照する）。
const FMM_RADIUS: i32 = 3; // 重み付き平均の窓半径（(2r+1)×(2r+1) = 7×7）

/// マスク状態（パッド付き作業バッファ用）。
const FMM_KNOWN: u8 = 0; // 確定済み（もともと既知、または埋め済み）
const FMM_BAND: u8 = 1; // 境界（ヒープ上の候補）
const FMM_INSIDE: u8 = 2; // 未確定（マスク内）

/// FMM ヒープ用エントリ（距離の小さい順に取り出す）。
struct BandEntry {
    d: f32,
    idx: usize,
}

impl PartialEq for BandEntry {
    fn eq(&self, other: &Self) -> bool {
        self.d.total_cmp(&other.d) == std::cmp::Ordering::Equal && self.idx == other.idx
    }
}
impl Eq for BandEntry {}
impl PartialOrd for BandEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for BandEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // BinaryHeap は最大優先なので、距離は反転して比較する（小さい距離が先に出る）
        other
            .d
            .total_cmp(&self.d)
            .then_with(|| other.idx.cmp(&self.idx))
    }
}

/// FMM インペイント本体。矩形 (rx0, ry0, rw, rh) の mask == 1 の画素だけを
/// パッド付きバッファで埋めて書き戻す。置換値は strength で元の値とブレンドする
/// （strength 1.0 で完全な修復値、0 は無変化）。
fn inpaint_fmm(
    rgba: &mut image::RgbaImage,
    mask: &[u8],
    rx0: u32,
    ry0: u32,
    rw: u32,
    rh: u32,
    strength: f32,
) {
    let (iw, ih) = (rgba.width() as i64, rgba.height() as i64);
    let pad = FMM_RADIUS as usize;
    let pw = rw as usize + pad * 2;
    let ph = rh as usize + pad * 2;
    // パッド付き作業バッファ（RGBA を 1 次元に展開。パッドは画像端でクランプして複製）
    let mut buf = vec![0u8; pw * ph * 4];
    for oy in 0..ph {
        let iy = (ry0 as i64 + oy as i64 - pad as i64).clamp(0, ih - 1);
        for ox in 0..pw {
            let ix = (rx0 as i64 + ox as i64 - pad as i64).clamp(0, iw - 1);
            let p = rgba.get_pixel(ix as u32, iy as u32);
            let bi = (oy * pw + ox) * 4;
            buf[bi..bi + 4].copy_from_slice(&p.0);
        }
    }
    let mut flag = vec![FMM_KNOWN; pw * ph];
    let mut dist = vec![0f32; pw * ph]; // 境界からの距離 T（既知画素は 0）
    let mut heap = std::collections::BinaryHeap::<BandEntry>::new();
    // マスク内（矩形の内側だけ）を未確定にする
    for y in 0..rh as usize {
        for x in 0..rw as usize {
            if mask[y * rw as usize + x] == 1 {
                flag[(y + pad) * pw + x + pad] = FMM_INSIDE;
            }
        }
    }
    // 境界 = 未確定で既知の 4 近傍を持つ画素（距離 0 でヒープへ・値を今計算する）
    for y in 0..rh as usize {
        for x in 0..rw as usize {
            let i = (y + pad) * pw + x + pad;
            if flag[i] == FMM_INSIDE && has_known_neighbor(&flag, pw, ph, x + pad, y + pad) {
                flag[i] = FMM_BAND;
                fill_fmm_pixel(&mut buf, &flag, &dist, pw, ph, x + pad, y + pad, 0.0, strength);
                heap.push(BandEntry { d: 0.0, idx: i });
            }
        }
    }
    // 距離の小さい順に確定し、4 近傍の未確定画素は距離と値を計算して境界へ加える
    while let Some(entry) = heap.pop() {
        if flag[entry.idx] != FMM_BAND {
            continue; // 重複エントリ（FMM では事実上発生しないが安全のため）
        }
        flag[entry.idx] = FMM_KNOWN;
        let x = entry.idx % pw;
        let y = entry.idx / pw;
        for (dx, dy) in [(1i32, 0), (-1, 0), (0, 1), (0, -1)] {
            let nx = x as i64 + dx as i64;
            let ny = y as i64 + dy as i64;
            if nx < 0 || ny < 0 || nx >= pw as i64 || ny >= ph as i64 {
                continue;
            }
            let ni = ny as usize * pw + nx as usize;
            if flag[ni] != FMM_INSIDE {
                continue;
            }
            let t = fmm_distance(&flag, &dist, pw, ph, nx as usize, ny as usize);
            dist[ni] = t;
            flag[ni] = FMM_BAND;
            fill_fmm_pixel(&mut buf, &flag, &dist, pw, ph, nx as usize, ny as usize, t, strength);
            heap.push(BandEntry { d: t, idx: ni });
        }
    }
    // マスク内だけ元画像へ書き戻す（マスク外は一切触らない）
    for y in 0..rh as usize {
        for x in 0..rw as usize {
            if mask[y * rw as usize + x] == 1 {
                let si = (y + pad) * pw + x + pad;
                let bi = si * 4;
                rgba.put_pixel(
                    rx0 + x as u32,
                    ry0 + y as u32,
                    image::Rgba([buf[bi], buf[bi + 1], buf[bi + 2], buf[bi + 3]]),
                );
            }
        }
    }
}

/// 画素 (x, y)（パッド付き座標）が確定済みの 4 近傍を持つか。
fn has_known_neighbor(flag: &[u8], pw: usize, ph: usize, x: usize, y: usize) -> bool {
    (x > 0 && flag[y * pw + x - 1] == FMM_KNOWN)
        || (x + 1 < pw && flag[y * pw + x + 1] == FMM_KNOWN)
        || (y > 0 && flag[(y - 1) * pw + x] == FMM_KNOWN)
        || (y + 1 < ph && flag[(y + 1) * pw + x] == FMM_KNOWN)
}

/// FMM の距離更新（1 次精度・上流差分）。未確定（INSIDE）以外の近傍の距離を使う。
/// 両軸に確定値があれば二次方程式 (T - t1)² + (T - t2)² = 1 の解、片側だけなら +1。
fn fmm_distance(flag: &[u8], dist: &[f32], pw: usize, ph: usize, x: usize, y: usize) -> f32 {
    let t_of = |nx: i64, ny: i64| -> f32 {
        if nx >= 0
            && ny >= 0
            && (nx as usize) < pw
            && (ny as usize) < ph
            && flag[ny as usize * pw + nx as usize] != FMM_INSIDE
        {
            dist[ny as usize * pw + nx as usize]
        } else {
            f32::INFINITY
        }
    };
    let t1 = t_of(x as i64 - 1, y as i64).min(t_of(x as i64 + 1, y as i64));
    let t2 = t_of(x as i64, y as i64 - 1).min(t_of(x as i64, y as i64 + 1));
    if t1.is_finite() && t2.is_finite() {
        let d = t1 - t2;
        let t = if d * d <= 2.0 {
            (t1 + t2 + (2.0 - d * d).sqrt()) * 0.5
        } else {
            t1.min(t2) + 1.0
        };
        t.max(t1).max(t2)
    } else if t1.is_finite() {
        t1 + 1.0
    } else if t2.is_finite() {
        t2 + 1.0
    } else {
        1.0 // 孤立（実質起きない）
    }
}

/// 画素 (x, y) の値を確定済み（KNOWN）の周囲画素の重み付き平均で計算する。
/// 重み = 等輝度線方向の寄与（アイソフォートに沿うほど大）× 距離減衰 × レベルセット距離。
/// 周囲に確定画素が無い（孤立）場合は元のまま残す。
fn fill_fmm_pixel(
    buf: &mut [u8],
    flag: &[u8],
    dist: &[f32],
    pw: usize,
    ph: usize,
    x: usize,
    y: usize,
    t: f32,
    strength: f32,
) {
    let bi = (y * pw + x) * 4;
    let (orig_r, orig_g, orig_b) = (buf[bi] as f64, buf[bi + 1] as f64, buf[bi + 2] as f64);
    // 等輝度線方向: 確定画素への平面フィットで求めた勾配の法線（単位ベクトル）
    let (gx, gy) = fmm_gradient(buf, flag, pw, ph, x, y);
    let nlen = (gx * gx + gy * gy).sqrt();
    let has_dir = nlen > 1e-9;
    let (nx_u, ny_u) = if has_dir { (-gy / nlen, gx / nlen) } else { (0.0, 0.0) };
    let mut wsum = 0f64;
    let mut sum = [0f64; 3];
    for dy in -FMM_RADIUS..=FMM_RADIUS {
        let ny = y as i64 + dy as i64;
        if ny < 0 || ny >= ph as i64 {
            continue;
        }
        for dx in -FMM_RADIUS..=FMM_RADIUS {
            let nxx = x as i64 + dx as i64;
            if nxx < 0 || nxx >= pw as i64 {
                continue;
            }
            let nj = ny as usize * pw + nxx as usize;
            if flag[nj] != FMM_KNOWN {
                continue;
            }
            let (sx, sy) = (dx as f64, dy as f64);
            let d2 = sx * sx + sy * sy;
            if d2 == 0.0 {
                continue; // 自分自身は除外（埋め直しはしない）
            }
            let dir = if has_dir {
                (sx * nx_u + sy * ny_u).abs() / d2.sqrt() // |s・N| / (|s||N|)
            } else {
                1.0 // 平坦（勾配なし）なら方向の好みなし
            };
            let dst = 1.0 / d2;
            let lev = 1.0 / (1.0 + (t - dist[nj]).abs() as f64);
            let w = dir * dst * lev;
            let nb = nj * 4;
            wsum += w;
            sum[0] += buf[nb] as f64 * w;
            sum[1] += buf[nb + 1] as f64 * w;
            sum[2] += buf[nb + 2] as f64 * w;
        }
    }
    if wsum > 0.0 {
        let mix = |orig: f64, v: f64| {
            ((v / wsum) * strength as f64 + orig * (1.0 - strength as f64))
                .round()
                .clamp(0.0, 255.0) as u8
        };
        buf[bi] = mix(orig_r, sum[0]);
        buf[bi + 1] = mix(orig_g, sum[1]);
        buf[bi + 2] = mix(orig_b, sum[2]);
    }
    // wsum == 0（周囲に確定画素なし・孤立）→ 元のまま残す
}

/// 窓内の確定画素（KNOWN）へ平面 I ≈ a + gx·u + gy·v を最小二乗フィットして勾配を返す。
fn fmm_gradient(buf: &[u8], flag: &[u8], pw: usize, ph: usize, x: usize, y: usize) -> (f64, f64) {
    let mut suu = 0f64;
    let mut svv = 0f64;
    let mut suv = 0f64;
    let mut sui = 0f64;
    let mut svi = 0f64;
    let mut n = 0usize;
    for dy in -FMM_RADIUS..=FMM_RADIUS {
        let ny = y as i64 + dy as i64;
        if ny < 0 || ny >= ph as i64 {
            continue;
        }
        for dx in -FMM_RADIUS..=FMM_RADIUS {
            let nxx = x as i64 + dx as i64;
            if nxx < 0 || nxx >= pw as i64 {
                continue;
            }
            let nj = ny as usize * pw + nxx as usize;
            if flag[nj] != FMM_KNOWN {
                continue;
            }
            let nb = nj * 4;
            let lum =
                buf[nb] as f64 * 0.299 + buf[nb + 1] as f64 * 0.587 + buf[nb + 2] as f64 * 0.114;
            let (u, v) = (dx as f64, dy as f64);
            suu += u * u;
            svv += v * v;
            suv += u * v;
            sui += u * lum;
            svi += v * lum;
            n += 1;
        }
    }
    if n < 3 {
        return (0.0, 0.0); // 3 点以上ないと平面が定まらない
    }
    let det = suu * svv - suv * suv;
    if det.abs() < 1e-12 {
        return (0.0, 0.0); // 画素が一直線上などで退化
    }
    let gx = (sui * svv - svi * suv) / det;
    let gy = (svi * suu - sui * suv) / det;
    (gx, gy)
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

    /// 紙地より明るい（白浮きした）透かしも、暗い方向と同じようにマスクされる。
    /// 旧判定は「紙地より暗い」方向しか見ないため、紙(210)より明るい透かし(245)は
    /// 検出できなかった。
    #[test]
    fn estimate_detects_watermark_brighter_than_paper() {
        fn white_page(w: u32, h: u32, seed: u64) -> DynamicImage {
            let mut img = DynamicImage::ImageRgb8(paper_content(w, h, seed));
            // 紙地を 22 段暗くして（232 → 210）、透かしを紙より明るくする
            let rgb = img.as_mut_rgb8().unwrap();
            for p in rgb.pixels_mut() {
                *p = Rgb([
                    p[0].saturating_sub(22),
                    p[1].saturating_sub(22),
                    p[2].saturating_sub(22),
                ]);
            }
            composite_watermark(&mut img, (0.35, 0.45, 0.3, 0.12), [245, 245, 245]);
            img
        }
        let crops: Vec<DynamicImage> = [1u64, 7, 13]
            .iter()
            .map(|&seed| crop_rect(&white_page(400, 600, seed)))
            .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();
        let (band, total) = cell_frac(&t, in_rect);
        assert!(total > 0);
        assert!(
            band as f32 / total as f32 >= 0.9,
            "紙より明るい透かしもマスクされる: {band}/{total}"
        );
        let (outside, outside_total) = cell_frac(&t, |fx, fy| {
            fx >= 0.08
                && fx <= 0.92
                && ((fy >= 0.05 && fy <= 0.35) || (fy >= 0.62 && fy <= 0.92))
        });
        assert!(
            outside as f32 / outside_total as f32 <= 0.1,
            "内容・紙地はマスクされない: {outside}/{outside_total}"
        );
    }

    /// 紙地と数階調しか違わない淡い透かし（232 の紙に 215）もマスクされる。
    /// 旧閾値 25 では偏差 17 は拾えなかった（15 へ引き下げて対応）。
    #[test]
    fn estimate_detects_faint_watermark_near_paper() {
        fn faint_page(w: u32, h: u32, seed: u64) -> DynamicImage {
            let mut img = DynamicImage::ImageRgb8(paper_content(w, h, seed));
            composite_watermark(&mut img, (0.35, 0.45, 0.3, 0.12), [215, 215, 215]);
            img
        }
        let crops: Vec<DynamicImage> = [1u64, 7, 13]
            .iter()
            .map(|&seed| crop_rect(&faint_page(400, 600, seed)))
            .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.12).unwrap();
        let (band, total) = cell_frac(&t, in_rect);
        assert!(total > 0);
        assert!(
            band as f32 / total as f32 >= 0.9,
            "紙地近傍の淡い透かしをマスク: {band}/{total}"
        );
        let (outside, outside_total) = cell_frac(&t, |fx, fy| {
            fx >= 0.08
                && fx <= 0.92
                && ((fy >= 0.05 && fy <= 0.35) || (fy >= 0.62 && fy <= 0.92))
        });
        assert!(
            outside as f32 / outside_total as f32 <= 0.1,
            "内容・紙地はマスクされない: {outside}/{outside_total}"
        );
    }

    /// ページごとに模様が変わる「内容（写真）」の上に重なった淡い透かしでも、
    /// 透かし領域だけマスクされ、内容側はマスクされない。
    /// 写真はページ間で必ず 60 段は値が離れるよう作る（ばらつき > 閾値で除外される）。
    #[test]
    fn estimate_detects_light_watermark_over_image_content() {
        fn photo_page(w: u32, h: u32, seed: u64) -> DynamicImage {
            let mut img = DynamicImage::ImageRgb8(paper_content(w, h, seed));
            let (w, h) = (img.width(), img.height());
            // 写真領域（透かし矩形の下側 2/3 に重なる）: ページ間で同じ位置の
            // 画素値が必ず 30 段ずつずれる（ばらつき = 60 > MASK_SPREAD_THRESHOLD）
            let (px0, py0) = ((0.35 * w as f32) as u32, (0.50 * h as f32) as u32);
            let (pw, ph) = ((0.3 * w as f32) as u32, (0.13 * h as f32) as u32);
            {
                let rgb = img.as_mut_rgb8().unwrap();
                let off = 30 * (seed % 4) as u8;
                for y in py0..py0 + ph {
                    for x in px0..px0 + pw {
                        let v = 60 + ((x * 13 + y * 17) % 73) as u8 + off;
                        rgb.put_pixel(x, y, Rgb([v, v, v]));
                    }
                }
            }
            // 淡い透かし帯を写真の上に重ねる。左半分は 215（紙 232 から偏差 17 = 種検出）・
            // 右半分は 218（偏差 14 = 種にはならないが、215 側から同値クラス拡張で覆われる）
            let (bx0, by0) = ((0.35 * w as f32) as u32, (0.50 * h as f32) as u32);
            let (bw, bh) = ((0.3 * w as f32) as u32, (0.075 * h as f32) as u32);
            {
                let rgb = img.as_mut_rgb8().unwrap();
                for y in by0..by0 + bh {
                    for x in bx0..bx0 + bw {
                        let v = if (x - bx0) * 2 < bw { 215 } else { 218 };
                        rgb.put_pixel(x, y, Rgb([v, v, v]));
                    }
                }
            }
            img
        }
        // 透かし矩形は高さ 0.18（写真域まで含む）
        let crop = |img: &DynamicImage| {
            let (w, h) = (img.width(), img.height());
            let x0 = (0.35 * w as f32) as u32;
            let y0 = (0.45 * h as f32) as u32;
            DynamicImage::ImageRgba8(
                image::imageops::crop_imm(img, x0, y0, (0.3 * w as f32) as u32, (0.18 * h as f32) as u32)
                    .to_image(),
            )
        };
        let crops: Vec<DynamicImage> = [1u64, 7, 13]
            .iter()
            .map(|&seed| crop(&photo_page(400, 600, seed)))
            .collect();
        let t = estimate_template(&crops, 0.35, 0.45, 0.3, 0.18).unwrap();
        // 透かし帯: ページ y 0.50..0.575 → 矩形（y 0.45..0.63）内 fy 0.278..0.694
        let (band, total) = cell_frac(&t, |_fx, fy| fy >= 0.278 && fy <= 0.694);
        assert!(total > 0);
        assert!(
            band as f32 / total as f32 >= 0.9,
            "内容の上に重なった淡い透かし帯をマスク: {band}/{total}"
        );
        // 帯の外（写真のみ・紙と内容のみ）はほとんどマスクされない
        let (outside, outside_total) =
            cell_frac(&t, |_fx, fy| (fy >= 0.78 && fy <= 0.95) || (fy <= 0.2));
        assert!(outside_total > 0);
        assert!(
            outside as f32 / outside_total as f32 <= 0.1,
            "内容・紙地はマスクされない: {outside}/{outside_total}"
        );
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

    /// 矩形全域をマスクするテンプレート（apply 系テスト用）。
    fn solid_template(x: f32, y: f32, w: f32, h: f32, grid_w: u32, grid_h: u32) -> WatermarkTemplate {
        WatermarkTemplate {
            x,
            y,
            w,
            h,
            grid_w,
            grid_h,
            alpha: vec![255; (grid_w * grid_h) as usize],
            masked: (grid_w * grid_h) as usize,
        }
    }

    #[test]
    fn apply_fmm_reconstructs_flat_paper_exactly() {
        // 均一な紙地に透かし帯を重ねたページ: マスク全域が紙地と完全に一致する
        let mut page = DynamicImage::ImageRgb8(RgbImage::from_pixel(400, 600, Rgb([232, 232, 232])));
        composite_watermark(&mut page, (0.1, 0.45, 0.8, 0.1), [95, 95, 95]);
        let t = solid_template(0.1, 0.45, 0.8, 0.1, 32, 8);
        let mut after = page;
        EditOpWrapper::new(t).apply(&mut after);
        let after = after.to_rgba8();
        let (x0, x1) = ((0.1 * 400.0) as u32, (0.9 * 400.0) as u32);
        let (y0, y1) = ((0.45 * 600.0) as u32, (0.55 * 600.0) as u32);
        for y in y0..y1 {
            for x in x0..x1 {
                let p = after.get_pixel(x, y);
                assert_eq!(
                    [p[0], p[1], p[2]],
                    [232, 232, 232],
                    "マスク内 ({x},{y}) が紙地に一致する"
                );
            }
        }
    }

    #[test]
    fn apply_fmm_preserves_horizontal_gradient() {
        // 横方向だけ変化するグラデーション（列ごとに一定）上の透かし帯を除去すると、
        // 帯の各列が上下の既知列と同じ値に復元される（縦方向に引き伸ばしてしまわない）
        let (w, h) = (400u32, 600u32);
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let v = (232 - x * 52 / (w - 1)) as u8;
                img.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let mut page = DynamicImage::ImageRgb8(img);
        composite_watermark(&mut page, (0.1, 0.45, 0.8, 0.1), [95, 80, 70]);
        let t = solid_template(0.1, 0.45, 0.8, 0.1, 32, 8);
        let mut after = page;
        EditOpWrapper::new(t).apply(&mut after);
        let after = after.to_rgba8();
        // 帯の縁（前線が横から来る部分）は避けて内側で検証する
        let (x0, x1) = ((0.1 * w as f32) as u32 + 4, (0.9 * w as f32) as u32 - 4);
        let (y0, y1) = ((0.45 * h as f32) as u32, (0.55 * h as f32) as u32);
        let mut max_dev = 0i32;
        for x in x0..x1 {
            let expect = (232 - x * 52 / (w - 1)) as i32;
            for y in y0..y1 {
                let p = after.get_pixel(x, y);
                for &c in &[p[0], p[1], p[2]] {
                    max_dev = max_dev.max((c as i32 - expect).abs());
                }
            }
        }
        assert!(
            max_dev <= 4,
            "水平グラデーションが列ごとに復元される（縦に引き伸ばさない）: max_dev={max_dev}"
        );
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