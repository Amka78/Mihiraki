//! クリック位置と同色の**連結領域**をポリゴンへ変換する。
//!
//! フラッドフィル（8 近傍・クリック画素の色と直接比較）でマスクを取り、
//! 内部の穴を埋めて単純連結にしてから、境界エッジを辿って閉じた輪郭（画素角座標）を
//! 生成し、Ramer–Douglas–Peucker で単純化して正規化座標（0..1）のポリゴンで返す。

use std::collections::HashMap;
use std::collections::VecDeque;

use image::DynamicImage;

/// これ以下の画素数しかない領域は範囲として採用しない（ノイズの拾い上げ防止）。
const MIN_REGION_PIXELS: usize = 4;
/// 輪郭の単純化で許容する最大誤差（画素角座標 px）。
const CONTOUR_EPS: f32 = 2.0;
/// 出力ポリゴンの頂点数上限（単純化後も超えたら等間隔で間引く）。
const MAX_VERTICES: usize = 2048;

/// クリック位置 (x, y) と各チャンネル差 tol 以内の色が、8 近傍でつながっている領域を検出し、
/// その輪郭を正規化座標（0..1、画素寸法で割った画素角座標）のポリゴンとして返す。
/// 領域が小さすぎる・輪郭を生成できない場合は None。
pub fn pick_connected_region(
    img: &DynamicImage,
    x: u32,
    y: u32,
    tol: u8,
) -> Option<Vec<(f32, f32)>> {
    let rgb = img.to_rgb8();
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    if w < 2 || h < 2 || x >= rgb.width() || y >= rgb.height() {
        return None;
    }
    let seed: [u8; 3] = {
        let p = rgb.get_pixel(x, y);
        [p[0], p[1], p[2]]
    };

    // フラッドフィル（8 近傍・シード色と直接比較。勾配で領域が広がらない）
    let mut mask = vec![false; w * h];
    let mut queue = VecDeque::new();
    let (sx, sy) = (x as usize, y as usize);
    mask[sy * w + sx] = true;
    queue.push_back((sx, sy));
    while let Some((cx, cy)) = queue.pop_front() {
        for dy in -1i32..=1 {
            for dx in -1i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let (nx, ny) = (cx as i32 + dx, cy as i32 + dy);
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let (nx, ny) = (nx as usize, ny as usize);
                if mask[ny * w + nx] {
                    continue;
                }
                let p = rgb.get_pixel(nx as u32, ny as u32);
                if close([p[0], p[1], p[2]], seed, tol) {
                    mask[ny * w + nx] = true;
                    queue.push_back((nx, ny));
                }
            }
        }
    }
    let count = mask.iter().filter(|&&b| b).count();
    if count < MIN_REGION_PIXELS {
        return None;
    }

    // 内部の穴を埋める（穴のある多角形は even-odd 塗りで誤って含まれるため、
    // 単純連結にして外側の輪郭 1 本にまとめる）
    fill_holes(&mut mask, w, h);

    // 境界エッジのサイクルを辿って輪郭（画素角座標 0..w × 0..h）を得る
    let corner_pts = trace_contour(&mask, w, h)?;

    // 単純化（Ramer–Douglas–Peucker）して正規化
    let simplified = simplify(&corner_pts, CONTOUR_EPS);
    let mut poly: Vec<(f32, f32)> = simplified
        .iter()
        .map(|&(px, py)| (px / w as f32, py / h as f32))
        .collect();
    if poly.len() < 3 {
        return None;
    }
    // 万が一の頂点過多は等間隔で間引く（単純化済みなら通常発生しない）
    if poly.len() > MAX_VERTICES {
        let step = poly.len().div_ceil(MAX_VERTICES).max(1);
        poly = poly.iter().step_by(step).cloned().collect();
        if poly.len() < 3 {
            return None;
        }
    }
    Some(poly)
}

/// 各チャンネルの差がすべて tol 以内（同色とみなす）。
fn close(a: [u8; 3], b: [u8; 3], tol: u8) -> bool {
    a[0].abs_diff(b[0]) <= tol && a[1].abs_diff(b[1]) <= tol && a[2].abs_diff(b[2]) <= tol
}

/// 外側から到達できない 0 画素（穴）を 1 に塗りつぶす。
fn fill_holes(mask: &mut [bool], w: usize, h: usize) {
    let mut reach = vec![false; w * h];
    let mut queue = VecDeque::new();
    let mut push = |x: usize, y: usize, mask: &[bool], reach: &mut [bool], queue: &mut VecDeque<(usize, usize)>| {
        if !mask[y * w + x] && !reach[y * w + x] {
            reach[y * w + x] = true;
            queue.push_back((x, y));
        }
    };
    for x in 0..w {
        push(x, 0, mask, &mut reach, &mut queue);
        push(x, h - 1, mask, &mut reach, &mut queue);
    }
    for y in 0..h {
        push(0, y, mask, &mut reach, &mut queue);
        push(w - 1, y, mask, &mut reach, &mut queue);
    }
    while let Some((cx, cy)) = queue.pop_front() {
        for dy in -1i32..=1 {
            for dx in -1i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let (nx, ny) = (cx as i32 + dx, cy as i32 + dy);
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                push(nx as usize, ny as usize, mask, &mut reach, &mut queue);
            }
        }
    }
    for i in 0..mask.len() {
        if !mask[i] && !reach[i] {
            mask[i] = true;
        }
    }
}

/// マスクの境界エッジを辿って閉じた輪郭（画素角座標の列）を返す。
/// 穴埋め済みの単純連結マスク前提。扱えない場合は None。
fn trace_contour(mask: &[bool], w: usize, h: usize) -> Option<Vec<(f32, f32)>> {
    // 各隅 → そこから出る境界エッジの終点一覧（無向・両端に記録）
    let mut adj: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
    let mut add = |a: (usize, usize), b: (usize, usize), adj: &mut HashMap<(usize, usize), Vec<(usize, usize)>>| {
        adj.entry(a).or_default().push(b);
        adj.entry(b).or_default().push(a);
    };
    for y in 0..h {
        for x in 0..w {
            if !mask[y * w + x] {
                continue;
            }
            // 上辺: 上隣がマスク外（画像端を含む）
            if y == 0 || !mask[(y - 1) * w + x] {
                add((x, y), (x + 1, y), &mut adj);
            }
            // 下辺
            if y + 1 == h || !mask[(y + 1) * w + x] {
                add((x, y + 1), (x + 1, y + 1), &mut adj);
            }
            // 左辺
            if x == 0 || !mask[y * w + x - 1] {
                add((x, y), (x, y + 1), &mut adj);
            }
            // 右辺
            if x + 1 == w || !mask[y * w + x + 1] {
                add((x + 1, y), (x + 1, y + 1), &mut adj);
            }
        }
    }
    // 最も左上の、境界エッジを持つ隅から開始
    let mut keys: Vec<(usize, usize)> = adj.keys().copied().collect();
    keys.sort_by_key(|&(x, y)| (y, x));
    let Some(&start) = keys.iter().find(|k| !adj[k].is_empty()) else {
        return None;
    };
    let mut pts: Vec<(f32, f32)> = Vec::new();
    let mut cur = start;
    pts.push((cur.0 as f32, cur.1 as f32));
    let (mut ldx, mut ldy) = (0i32, 0i32);
    loop {
        // 現在の隅からまだ使っていない境界エッジを 1 本選ぶ（直進優先、なければ任意）
        let outgoing = adj.get(&cur).cloned().unwrap_or_default();
        let nxt = outgoing
            .iter()
            .find(|&&(x2, y2)| x2 as i32 - cur.0 as i32 == ldx && y2 as i32 - cur.1 as i32 == ldy)
            .copied()
            .or_else(|| outgoing.first().copied());
        let Some(nxt) = nxt else { break };
        // エッジを使用済みにする（両端から除去）
        if let Some(list) = adj.get_mut(&cur) {
            if let Some(i) = list.iter().position(|&p| p == nxt) {
                list.remove(i);
            }
        }
        if let Some(list) = adj.get_mut(&nxt) {
            if let Some(i) = list.iter().position(|&p| p == cur) {
                list.remove(i);
            }
        }
        if nxt == start {
            break; // 閉じた
        }
        ldx = nxt.0 as i32 - cur.0 as i32;
        ldy = nxt.1 as i32 - cur.1 as i32;
        cur = nxt;
        pts.push((cur.0 as f32, cur.1 as f32));
        if pts.len() > w.saturating_add(h).saturating_mul(4) + 64 {
            // 無限ループガード（異常なマスクで閉じない場合）
            return None;
        }
    }
    if pts.len() < 3 {
        return None;
    }
    Some(pts)
}

/// Ramer–Douglas–Peucker による単純化（collinear 点を除去して頂点数を減らす）。
fn simplify(pts: &[(f32, f32)], eps: f32) -> Vec<(f32, f32)> {
    if pts.len() <= 3 {
        return pts.to_vec();
    }
    fn dist_to_line(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        if len2 <= 0.0 {
            return ((p.0 - a.0).powi(2) + (p.1 - a.1).powi(2)).sqrt();
        }
        let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0);
        // 叉積の絶対値 / 線分長
        let cross = dx * (p.1 - a.1) - dy * (p.0 - a.0);
        (cross.abs() / len2.sqrt()).max(0.0)
    }
    fn rdp(pts: &[(f32, f32)], eps: f32, out: &mut Vec<(f32, f32)>) {
        let first = pts[0];
        let last = pts[pts.len() - 1];
        if pts.len() <= 2 {
            out.push(first);
            return;
        }
        let mut max_d = 0.0f32;
        let mut idx = 0usize;
        for i in 1..pts.len() - 1 {
            let d = dist_to_line(pts[i], first, last);
            if d > max_d {
                max_d = d;
                idx = i;
            }
        }
        if max_d > eps {
            rdp(&pts[..=idx], eps, out);
            rdp(&pts[idx..], eps, out);
        } else {
            out.push(first);
        }
    }
    let mut out = Vec::new();
    rdp(pts, eps, &mut out);
    out.push(pts[pts.len() - 1]);
    // 連続する重複頂点（分割点の二重 push など）を除去
    let mut deduped: Vec<(f32, f32)> = Vec::with_capacity(out.len());
    for p in out {
        if deduped.last() != Some(&p) {
            deduped.push(p);
        }
    }
    deduped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> DynamicImage {
        let mut img = image::RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, image::Rgb(f(x, y)));
            }
        }
        DynamicImage::ImageRgb8(img)
    }

    /// 正規化ポリゴンに点（画素座標）が含まれるか（even-odd 規則・テスト用）。
    fn poly_contains(poly: &[(f32, f32)], x: f32, y: f32, w: u32, h: u32) -> bool {
        let (px, py) = (x / w as f32, y / h as f32);
        let mut inside = false;
        let n = poly.len();
        for i in 0..n {
            let (x1, y1) = poly[i];
            let (x2, y2) = poly[(i + 1) % n];
            if (y1 > py) != (y2 > py) {
                let t = (py - y1) / (y2 - y1);
                if px < x1 + t * (x2 - x1) {
                    inside = !inside;
                }
            }
        }
        inside
    }

    #[test]
    fn pick_selects_solid_square() {
        // 20x20 の白い紙に 8x8 の赤い正方形（(6,6)〜(13,13)）。中心をクリック → 正方形だけ選ばれる
        let img = rgb(20, 20, |x, y| {
            if (6..14).contains(&x) && (6..14).contains(&y) {
                [200, 0, 0]
            } else {
                [255, 255, 255]
            }
        });
        let poly = pick_connected_region(&img, 10, 10, 10).expect("正方形を検出");
        assert!(poly.len() >= 4, "頂点数: {}", poly.len());
        assert!(poly_contains(&poly, 6.0, 6.0, 20, 20));
        assert!(poly_contains(&poly, 13.0, 13.0, 20, 20));
        // 外側（白い紙）は含まれない
        assert!(!poly_contains(&poly, 3.0, 3.0, 20, 20));
        assert!(!poly_contains(&poly, 16.0, 16.0, 20, 20));
    }

    #[test]
    fn pick_respects_tolerance_chain() {
        // 中心 100 → 周囲 115（tol 20 で連結）→ 外側 150（連結しない）
        let img = rgb(20, 20, |x, y| {
            if (5..15).contains(&x) && (5..15).contains(&y) {
                if (8..12).contains(&x) && (8..12).contains(&y) {
                    [100, 100, 100]
                } else {
                    [115, 115, 115]
                }
            } else {
                [150, 150, 150]
            }
        });
        let poly = pick_connected_region(&img, 10, 10, 20).expect("連結領域を検出");
        // 内側・リングは含む
        assert!(poly_contains(&poly, 10.0, 10.0, 20, 20));
        assert!(poly_contains(&poly, 6.0, 6.0, 20, 20));
        // 外側（tol 外・非連結）は含まれない
        assert!(!poly_contains(&poly, 2.0, 2.0, 20, 20));
        assert!(!poly_contains(&poly, 16.0, 16.0, 20, 20));
    }

    #[test]
    fn pick_only_connected_blob() {
        // 同じ色の 2 つの別々のブロブ。片方をクリックしても他方は選ばれない
        let img = rgb(30, 20, |x, y| {
            if (2..8).contains(&x) && (5..15).contains(&y) || (20..26).contains(&x) && (5..15).contains(&y) {
                [80, 80, 255]
            } else {
                [255, 255, 255]
            }
        });
        let poly = pick_connected_region(&img, 5, 10, 10).expect("左のブロブを検出");
        assert!(poly_contains(&poly, 5.0, 10.0, 30, 20));
        assert!(!poly_contains(&poly, 23.0, 10.0, 30, 20), "離れた同色は選ばない");
    }

    #[test]
    fn pick_fills_inner_hole() {
        // ドーナツ（外側リング + 内側の穴）。穴は塗りつぶされて単純連結になる
        let img = rgb(20, 20, |x, y| {
            let d2 = (x as i32 - 10).pow(2) + (y as i32 - 10).pow(2);
            if (20..130).contains(&d2) {
                [60, 60, 60]
            } else {
                [255, 255, 255]
            }
        });
        let poly = pick_connected_region(&img, 10, 5, 10).expect("リングを検出");
        // リング自体は含む
        assert!(poly_contains(&poly, 10.0, 5.0, 20, 20));
        // 穴の中心は単純連結化により領域に含まれる（穴は残さない仕様）
        assert!(poly_contains(&poly, 10.0, 10.0, 20, 20));
    }

    #[test]
    fn pick_tiny_region_returns_none() {
        let img = rgb(10, 10, |x, y| {
            if x < 2 && y < 2 {
                [10, 10, 10]
            } else {
                [255, 255, 255]
            }
        });
        assert!(pick_connected_region(&img, 0, 0, 5).is_none(), "小さすぎる領域は None");
    }

    #[test]
    fn pick_normalized_inside_unit() {
        let img = rgb(25, 30, |_x, _y| [200, 200, 0]);
        let poly = pick_connected_region(&img, 12, 15, 10).expect("全面を検出");
        for &(fx, fy) in &poly {
            assert!((0.0..=1.0).contains(&fx), "fx={fx}");
            assert!((0.0..=1.0).contains(&fy), "fy={fy}");
        }
    }
}