use std::collections::HashMap;

use image::DynamicImage;
use serde::{Deserialize, Serialize};

use crate::history::EditHistory;
use crate::ops::EditOp;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PageId(pub u64);

/// 凍結（履歴の焼き込み）前に退避した元状態。
///
/// 凍結時、ページの source・bytes・history がそのまま移動してくる
/// （コピーはしない）。`unfreeze` でこれらを戻せば、焼き込み前の状態が
/// 履歴ごと完全に復元される。複数回の凍結はスタック（後入れ先出し）。
#[derive(Debug, Clone)]
pub struct FreezeLayer {
    pub(crate) source: DynamicImage,
    pub(crate) bytes: Option<Vec<u8>>,
    pub(crate) history: EditHistory,
}

impl FreezeLayer {
    /// 読み込み元バイト列（保存時の無劣化書き出し用）。
    pub fn bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }

    /// 凍結前の履歴（アプリ再起動後も undo できるよう .miho に保存する）。
    pub fn history(&self) -> &EditHistory {
        &self.history
    }
}

/// 1 ページ = 元画像 + 非破壊編集履歴。元画像は決して書き換えない。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page {
    id: PageId,
    #[serde(skip)]
    source: DynamicImage,
    /// 読み込み元の画像バイト列（保存時の無劣化書き出し用）。無ければフォールバックで再エンコードする。
    #[serde(skip)]
    source_bytes: Option<Vec<u8>>,
    /// source が差し替えられるたびに増える世代カウンタ。レンダリング結果キャッシュの
    /// 「元画像が同じか」の判定に使う（凍結・解除で source が変わる）。
    #[serde(skip)]
    source_gen: u64,
    history: EditHistory,
    /// 見開き表示で単独ページとして扱うか（表紙・挿絵の 1 枚差しなど）
    #[serde(default)]
    single_display: bool,
    /// 凍結で退避した元状態のスタック（unfreeze で戻す）。保存は project モジュールが行う。
    #[serde(skip, default)]
    freeze_layers: Vec<FreezeLayer>,
}

impl Page {
    pub fn new(id: PageId, source: DynamicImage) -> Self {
        Self {
            id,
            source,
            source_bytes: None,
            source_gen: 0,
            history: EditHistory::new(),
            single_display: false,
            freeze_layers: Vec::new(),
        }
    }

    /// 読み込み元の画像バイト列を添えて生成する（保存時に無劣化で書き出すため）。
    pub fn with_bytes(id: PageId, source: DynamicImage, source_bytes: Vec<u8>) -> Self {
        Self {
            id,
            source,
            source_bytes: Some(source_bytes),
            source_gen: 0,
            history: EditHistory::new(),
            single_display: false,
            freeze_layers: Vec::new(),
        }
    }

    pub fn id(&self) -> PageId {
        self.id
    }

    /// source の世代（凍結・解除で増える）。
    pub fn source_gen(&self) -> u64 {
        self.source_gen
    }

    /// 読み込み元の画像バイト列（プロジェクト保存時にそのまま使う）。
    pub fn source_bytes(&self) -> Option<&[u8]> {
        self.source_bytes.as_deref()
    }

    /// 見開き表示で単独ページ（1 枚スロット）として扱うか
    pub fn is_single_display(&self) -> bool {
        self.single_display
    }

    pub fn set_single_display(&mut self, single: bool) {
        self.single_display = single;
    }

    /// プロジェクト復元用: 保存済みの履歴（head 位置含む）をそのまま戻す。
    pub fn set_history(&mut self, mut history: EditHistory) {
        // .miho にはプレフィックスハッシュが保存されないため、復元直後に再構築する
        // （再構築しないと差分レンダリングが使えずフルリプレイに落ちるだけで、結果自体は正しい）。
        history.rebuild_prefixes();
        self.history = history;
    }

    /// 凍結（確定・ロック）状態か。凍結済みのページは編集（EditOp 適用・undo/redo）を拒否する。
    ///
    /// 判定は「復元可能な凍結レイヤーがある」こと。凍結後に編集を拒否するため、
    /// ロック下でレイヤーが追加されることはなく、`freeze_layers` の有無が
    /// 「凍結済み」の一貫した指標になる（旧 .miho の複数レイヤーも save/load で再現される）。
    pub fn is_frozen(&self) -> bool {
        !self.freeze_layers.is_empty()
    }

    /// 編集を適用する。凍結（ロック）中のページは拒否して false。
    pub fn apply(&mut self, op: EditOp) -> bool {
        if self.is_frozen() {
            return false;
        }
        self.history.apply(op);
        true
    }

    pub fn undo(&mut self) -> bool {
        if self.is_frozen() {
            return false;
        }
        self.history.undo()
    }

    pub fn redo(&mut self) -> bool {
        if self.is_frozen() {
            return false;
        }
        self.history.redo()
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    pub fn revision(&self) -> u64 {
        self.history.revision()
    }

    pub fn source(&self) -> &DynamicImage {
        &self.source
    }

    pub fn history(&self) -> &EditHistory {
        &self.history
    }

    /// 履歴（head まで）を先頭から元画像へ適用した表示用画像。
    /// 非破壊: 毎回元画像から合成するため、呼び出し側（Book）でキャッシュする。
    pub fn render(&self) -> DynamicImage {
        let mut img = self.source.clone();
        for op in self.history.applied() {
            op.apply(&mut img);
        }
        img
    }

    // ---- 凍結（履歴の焼き込み） ----

    /// 焼き込む履歴があるか（適用中の操作が 1 件以上あるか）。
    pub fn can_freeze(&self) -> bool {
        !self.history.applied().is_empty()
    }

    /// 戻せる凍結レイヤーがあるか。
    pub fn can_unfreeze(&self) -> bool {
        !self.freeze_layers.is_empty()
    }

    /// 凍結レイヤー一覧（.miho 保存用）。
    pub fn freeze_layers(&self) -> &[FreezeLayer] {
        &self.freeze_layers
    }

    /// プロジェクト復元用: 凍結レイヤーを追加する（source は bytes からデコード済み）。
    pub fn add_freeze_layer(
        &mut self,
        source: DynamicImage,
        bytes: Option<Vec<u8>>,
        history: EditHistory,
    ) {
        self.freeze_layers.push(FreezeLayer {
            source,
            bytes,
            history,
        });
    }

    /// 凍結: 現在の (元画像, バイト列, 履歴) をレイヤーへ退避し、焼き込み結果へ差し替える。
    /// 履歴が空（適用中の操作なし）なら何もせず false。
    /// 凍結後は [`Page::is_frozen`] となり編集が拒否されるため、通常は 1 レイヤーのみ
    /// （旧 .miho の複数レイヤーは add_freeze_layer 経由で復元され、LIFO で戻る）。
    pub fn freeze_with(&mut self, new_source: DynamicImage, new_bytes: Option<Vec<u8>>) -> bool {
        if self.history.applied().is_empty() {
            return false;
        }
        self.freeze_layers.push(FreezeLayer {
            source: std::mem::replace(&mut self.source, new_source),
            bytes: self.source_bytes.take(),
            history: std::mem::take(&mut self.history),
        });
        self.source_bytes = new_bytes;
        self.source_gen += 1;
        true
    }

    /// 最後の凍結を戻す: 焼き込み前の (元画像, バイト列, 履歴) を完全復元する。
    /// レイヤーが無ければ false。
    pub fn unfreeze(&mut self) -> bool {
        let Some(layer) = self.freeze_layers.pop() else {
            return false;
        };
        self.source = layer.source;
        self.source_bytes = layer.bytes;
        self.history = layer.history;
        self.source_gen += 1;
        true
    }
}

/// ページのレンダリング結果キャッシュ。
///
/// キーは (source_gen, revision, キャッシュ時点の ops プレフィックス) の 3 つ。
/// - revision が同じ → 同一状態なのでそのまま返す（O(1)）。
/// - source_gen が同じで、キャッシュ時点の ops 列が現在の先頭列と一致する → キャッシュ画像へ
///   追加分の ops だけ適用する（増分レンダリング。通常の追記・undo 後に redo で戻った場合）。
/// - それ以外（undo でキャッシュ点より前に戻った・凍結/解除で source が変わった）→ 元画像から
///   フルリプレイ。
#[derive(Debug, Clone)]
struct RenderCacheEntry {
    source_gen: u64,
    revision: u64,
    /// キャッシュ画像が生成された時点の適用済み操作数。
    prefix_len: usize,
    /// キャッシュ時点のプレフィックスハッシュ（`EditHistory::prefix_hash(prefix_len)`）。
    prefix_hash: u64,
    image: DynamicImage,
}

/// サムネイル用縮小画像のキャッシュ。
#[derive(Debug, Clone)]
struct ThumbEntry {
    source_gen: u64,
    revision: u64,
    image: DynamicImage,
}

/// 1 冊 = 1 プロジェクト。ページの並びと、レンダリング結果のキャッシュを持つ。
#[derive(Debug, Clone, Default)]
pub struct Book {
    title: String,
    next_page_id: u64,
    pages: Vec<Page>,
    /// ページ ID → レンダリング結果キャッシュ（増分レンダリング対応）。
    rendered: HashMap<PageId, RenderCacheEntry>,
    /// ページ ID → サムネイル用縮小画像キャッシュ。
    thumbs: HashMap<PageId, ThumbEntry>,
}

impl Book {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn add_page(&mut self, source: DynamicImage) -> PageId {
        let id = PageId(self.next_page_id);
        self.next_page_id += 1;
        self.pages.push(Page::new(id, source));
        id
    }

    /// 元バイト列付きでページを追加する（ファイル読み込み用）。
    pub fn add_page_with_bytes(&mut self, source: DynamicImage, source_bytes: Vec<u8>) -> PageId {
        let id = PageId(self.next_page_id);
        self.next_page_id += 1;
        self.pages.push(Page::with_bytes(id, source, source_bytes));
        id
    }

    /// index 位置（0..=ページ数。末尾は index == page_count()）へ単色ページを挿入する。
    /// 読み込み元バイト列は持たないため、.miho 保存・書き出しでは PNG フォールバックになる。
    /// index が範囲外なら None。サイズは最低 1×1 にクランプする。
    pub fn insert_solid_page(&mut self, index: usize, w: u32, h: u32, color: [u8; 3]) -> Option<PageId> {
        if index > self.pages.len() {
            return None;
        }
        let id = PageId(self.next_page_id);
        self.next_page_id += 1;
        let source = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            w.max(1),
            h.max(1),
            image::Rgb(color),
        ));
        let page = Page::new(id, source);
        let rest = self.pages.split_off(index);
        self.pages.push(page);
        self.pages.extend(rest);
        Some(id)
    }

    /// index 位置（0..=ページ数）のページを複製して、その直後（index + 1）へ挿入する。
    /// 元画像・編集履歴（undo 履歴）・単独表示フラグ・凍結レイヤー・元バイト列は
    /// ページごとコピーされ、複製ページは元と同等に編集・undo できる。
    /// 構造操作なので undo 対象外（ページ挿入と同じ扱い）。index が範囲外なら None。
    pub fn duplicate_page(&mut self, index: usize) -> Option<PageId> {
        if index >= self.pages.len() {
            return None;
        }
        let id = PageId(self.next_page_id);
        self.next_page_id += 1;
        let mut page = self.pages[index].clone();
        page.id = id;
        self.pages.insert(index + 1, page);
        Some(id)
    }

    pub fn remove_page(&mut self, id: PageId) -> bool {
        let before = self.pages.len();
        self.pages.retain(|p| p.id != id);
        self.rendered.remove(&id);
        self.thumbs.remove(&id);
        before != self.pages.len()
    }

    /// index 位置のページを中央で左右に分割し、左半分・右半分の 2 ページで置き換える。
    /// 分割後の各ページは「現在の見た目（履歴適用済み）」の半分を元画像とし、履歴は
    /// 空で始まる（見た目を焼き込む方式）。読み込み元バイト列は持たないため、
    /// .miho 保存・書き出しでは PNG フォールバックになる。構造操作なので undo 対象外
    /// （ページ挿入と同じ扱い）。分割位置は中央固定（奇数幅は左 = w/2、右 = w - w/2）。
    /// `right_first` で書籍上の並び順を選べる: false = 左半分が先（左→右）、
    /// true = 右半分が先（右→左・右綴じ本向け）。
    /// 凍結（ロック）中のページ・index が範囲外・幅 2px 未満は None。
    /// 戻り値は並び順に関わらず (左半分の PageId, 右半分の PageId)。
    pub fn split_page(&mut self, index: usize, right_first: bool) -> Option<(PageId, PageId)> {
        if index >= self.pages.len() || self.pages[index].is_frozen() {
            return None;
        }
        let old = self.pages.remove(index);
        let rendered = old.render();
        let w = rendered.width();
        if w < 2 {
            // 分割できないので元に戻す（1px 幅）
            self.pages.insert(index, old);
            return None;
        }
        let h = rendered.height();
        // image 0.25 の DynamicImage::crop_imm は SubImage ではなく DynamicImage を直接返す
        let left_img = rendered.crop_imm(0, 0, w / 2, h);
        let right_img = rendered.crop_imm(w / 2, 0, w - w / 2, h);
        let left_id = PageId(self.next_page_id);
        self.next_page_id += 1;
        let right_id = PageId(self.next_page_id);
        self.next_page_id += 1;
        // 書籍上の並び順: right_first なら右半分を先頭（index）に置く
        let (first, second) = if right_first {
            (Page::new(right_id, right_img), Page::new(left_id, left_img))
        } else {
            (Page::new(left_id, left_img), Page::new(right_id, right_img))
        };
        self.pages.insert(index, first);
        self.pages.insert(index + 1, second);
        // 旧ページのキャッシュは掃除する（新ページは新しい PageId なので無関係）
        self.rendered.remove(&old.id());
        self.thumbs.remove(&old.id());
        Some((left_id, right_id))
    }

    pub fn page(&self, id: PageId) -> Option<&Page> {
        self.pages.iter().find(|p| p.id == id)
    }

    pub fn page_mut(&mut self, id: PageId) -> Option<&mut Page> {
        self.pages.iter_mut().find(|p| p.id == id)
    }

    pub fn pages(&self) -> &[Page] {
        &self.pages
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// ページの並び順を `ids` の順序へ変更する（ドラッグ&ドロップ並べ替え用）。
    /// `ids` が現在のページ集合と一致（順不同・重複なし）する場合のみ適用し、true を返す。
    /// 一致しない・同じ順序の場合は何も変更せず false を返す。構造操作なので
    /// undo 対象外（ページ挿入と同じ扱い）。履歴・凍結レイヤー・元バイト列は
    /// ページに随伴して移動し、PageId キーのレンダリング/サムネイルキャッシュは無効化不要。
    pub fn reorder_to(&mut self, ids: &[PageId]) -> bool {
        if ids.len() != self.pages.len() {
            return false;
        }
        if ids.iter().any(|id| !self.pages.iter().any(|p| p.id == *id)) {
            return false;
        }
        // 多重集合の一致チェック（重複の検出も兼ねる）。ページ数が少ないので単純な走査で十分。
        let mut remaining: Vec<PageId> = ids.to_vec();
        for page in &self.pages {
            let Some(pos) = remaining.iter().position(|id| *id == page.id) else {
                return false;
            };
            remaining.remove(pos);
        }
        if !remaining.is_empty() {
            return false;
        }
        if ids
            .iter()
            .zip(self.pages.iter())
            .all(|(id, page)| *id == page.id)
        {
            return false;
        }
        let order: HashMap<PageId, usize> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, i))
            .collect();
        self.pages.sort_by_key(|p| order[&p.id]);
        true
    }

    /// 単ページへの操作適用。凍結（ロック）中のページは拒否して false。
    pub fn apply_op(&mut self, id: PageId, op: EditOp) -> bool {
        match self.page_mut(id) {
            Some(page) => page.apply(op),
            None => false,
        }
    }

    /// 一括適用。指定ページそれぞれの履歴に追記するだけなので、
    /// あとからページ単位で個別に undo できる。適用できたページ数を返す。
    pub fn apply_op_to(&mut self, ids: &[PageId], op: EditOp) -> usize {
        ids.iter()
            .filter(|id| self.apply_op(**id, op.clone()))
            .count()
    }

    pub fn undo(&mut self, id: PageId) -> bool {
        self.page_mut(id).map(|p| p.undo()).unwrap_or(false)
    }

    pub fn redo(&mut self, id: PageId) -> bool {
        self.page_mut(id).map(|p| p.redo()).unwrap_or(false)
    }

    /// レンダリング結果を (source 世代, revision, ops プレフィックス) キーでキャッシュして返す。
    ///
    /// 履歴が変わっていれば前回キャッシュへ「追加分の ops」だけを適用して済ませる
    /// （フルリプレイは undo でキャッシュ点より前に戻った場合や凍結/解除など source が
    /// 変わった場合のみ）。非破壊: 元画像と履歴は書き換えない。
    pub fn render_page(&mut self, id: PageId) -> Option<&DynamicImage> {
        let (src_gen, rev, head, head_hash) = {
            let page = self.page(id)?;
            let h = page.history();
            (
                page.source_gen(),
                page.revision(),
                h.head(),
                h.prefix_hash(h.head()),
            )
        };
        // 同一状態ならキャッシュをそのまま返す
        if let Some(c) = self.rendered.get(&id)
            && c.source_gen == src_gen
            && c.revision == rev
        {
            return self.rendered.get(&id).map(|c| &c.image);
        }
        let image = {
            // キャッシュ時点の ops 列が現在の先頭列と一致する場合のみ増分適用
            let cached = self.rendered.get(&id).and_then(|c| {
                let page = self.page(id)?;
                let prefix_ok =
                    c.source_gen == src_gen && c.prefix_len <= head
                        && page.history().prefix_hash(c.prefix_len) == Some(c.prefix_hash);
                if prefix_ok {
                    Some((c.prefix_len, c.image.clone()))
                } else {
                    None
                }
            });
            match cached {
                Some((base_len, mut img)) => {
                    let page = self.page(id)?;
                    for op in &page.history().applied()[base_len..] {
                        op.apply(&mut img);
                    }
                    img
                }
                None => {
                    let page = self.page(id)?;
                    let mut img = page.source().clone();
                    for op in page.history().applied() {
                        op.apply(&mut img);
                    }
                    img
                }
            }
        };
        self.rendered.insert(
            id,
            RenderCacheEntry {
                source_gen: src_gen,
                revision: rev,
                prefix_len: head,
                prefix_hash: head_hash.unwrap_or(0),
                image,
            },
        );
        self.rendered.get(&id).map(|c| &c.image)
    }

    /// サムネイル用の縮小画像（source 世代・revision キーでキャッシュ）。
    /// max_w×max_h の枠に縦横比を保って収まるよう縮小する（拡大はしない）。
    /// フル画像は `render_page` のキャッシュを再利用する（二重にフルレンダーしない）。
    pub fn render_thumb(&mut self, id: PageId, max_w: u32, max_h: u32) -> Option<&DynamicImage> {
        let (src_gen, rev) = {
            let page = self.page(id)?;
            (page.source_gen(), page.revision())
        };
        if let Some(t) = self.thumbs.get(&id)
            && t.source_gen == src_gen
            && t.revision == rev
        {
            return self.thumbs.get(&id).map(|t| &t.image);
        }
        let thumb = {
            let img = self.render_page(id)?;
            let (w, h) = (img.width(), img.height());
            let scale = (max_w as f32 / w.max(1) as f32)
                .min(max_h as f32 / h.max(1) as f32)
                .min(1.0);
            if scale < 1.0 {
                let tw = (w as f32 * scale).round().max(1.0) as u32;
                let th = (h as f32 * scale).round().max(1.0) as u32;
                downscale_pyramid(img, tw, th)
            } else {
                img.clone()
            }
        };
        self.thumbs.insert(id, ThumbEntry { source_gen: src_gen, revision: rev, image: thumb });
        self.thumbs.get(&id).map(|t| &t.image)
    }
}

/// 画像を 0.5 倍ずつ段階的に縮小してから最終サイズへ丸める（ピラミッド縮小）。
/// 大きな縮小率（例: 3000px → 160px）では、1 回の Triangle resize が出力画素ごとに
/// 広いソース領域をサンプリングするのに対し、0.5 倍ステップでは常に 4:1 のサンプリングで
/// 済むため全コストが大幅に下がる。縦横比は各ステップで保持される。
fn downscale_pyramid(img: &DynamicImage, tw: u32, th: u32) -> DynamicImage {
    let (mut w, mut h) = (img.width(), img.height());
    if w <= tw || h <= th {
        return img.clone();
    }
    let mut cur = img.clone();
    // 両辺が目標の 2 倍を下回るまで 0.5 倍を繰り返す（最後に正確なサイズへ合わせる）
    while (w.max(1) > tw.saturating_mul(2)) || (h.max(1) > th.saturating_mul(2)) {
        let nw = (w / 2).max(1);
        let nh = (h / 2).max(1);
        cur = cur.resize(nw, nh, image::imageops::FilterType::Triangle);
        w = nw;
        h = nh;
    }
    if w != tw || h != th {
        cur = cur.resize(tw.max(1), th.max(1), image::imageops::FilterType::Triangle);
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn page_img(w: u32, h: u32, color: [u8; 3]) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, Rgb(color)))
    }

    #[test]
    fn add_remove_and_lookup() {
        let mut book = Book::new("テスト");
        let a = book.add_page(page_img(2, 2, [255, 0, 0]));
        let b = book.add_page(page_img(2, 2, [0, 255, 0]));
        assert_eq!(book.page_count(), 2);
        assert!(book.page(a).is_some());
        assert!(book.remove_page(a));
        assert_eq!(book.page_count(), 1);
        assert!(book.page(a).is_none());
        assert!(!book.remove_page(a));
        assert_eq!(book.page(b).unwrap().id(), b);
    }

    #[test]
    fn render_reflects_history_and_cache_invalidates_on_revision() {
        let mut book = Book::new("テスト");
        let id = book.add_page(page_img(4, 2, [10, 20, 30]));

        let first = book.render_page(id).unwrap().width();
        assert_eq!(first, 4);

        // 回転 90° → 寸法が変わり、キャッシュも作り直される
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let rotated = book.render_page(id).unwrap();
        assert_eq!(rotated.width(), 2);
        assert_eq!(rotated.height(), 4);

        // undo → 元の寸法に戻る（キャッシュが revision ごとに無効化されている）
        assert!(book.undo(id));
        let restored = book.render_page(id).unwrap();
        assert_eq!(restored.width(), 4);
    }

    #[test]
    fn batch_apply_keeps_per_page_undo() {
        let mut book = Book::new("テスト");
        let a = book.add_page(page_img(4, 2, [255, 0, 0]));
        let b = book.add_page(page_img(4, 2, [0, 255, 0]));

        assert_eq!(
            book.apply_op_to(&[a, b], EditOp::Rotate { quarter_turns: 1 }),
            2
        );
        assert_eq!(book.pages()[0].history().applied().len(), 1);
        assert_eq!(book.pages()[1].history().applied().len(), 1);
        assert_eq!(book.render_page(a).unwrap().width(), 2); // 90° で寸法が入れ替わる
        assert_eq!(book.render_page(b).unwrap().width(), 2);

        // ページ a だけ undo → b は回転されたまま
        assert!(book.undo(a));
        assert_eq!(book.render_page(a).unwrap().width(), 4);
        assert_eq!(book.render_page(b).unwrap().width(), 2);
        assert_eq!(book.pages()[1].history().applied().len(), 1);
        assert!(book.page_mut(b).is_some());
    }

    #[test]
    fn render_is_immutable_to_source() {
        let mut book = Book::new("テスト");
        let id = book.add_page(page_img(4, 2, [100, 100, 100]));
        let source_before = book.page(id).unwrap().source().clone();
        book.apply_op(id, EditOp::Denoise { strength: 1 });
        let _ = book.render_page(id);
        assert_eq!(*book.page(id).unwrap().source(), source_before);
    }

    #[test]
    fn single_display_flag_defaults_false_and_toggles() {
        let mut book = Book::new("テスト");
        let id = book.add_page(page_img(2, 2, [0, 0, 0]));
        assert!(!book.page(id).unwrap().is_single_display());
        book.page_mut(id).unwrap().set_single_display(true);
        assert!(book.page(id).unwrap().is_single_display());
        book.page_mut(id).unwrap().set_single_display(false);
        assert!(!book.page(id).unwrap().is_single_display());
    }

    #[test]
    fn thumb_fits_bounds_and_invalidates_on_edit() {
        let mut book = Book::new("テスト");
        let id = book.add_page(page_img(400, 800, [10, 10, 10]));

        // 400x800 を 100x100 枠に収める == 50x100（縮小のみ）
        let t = book.render_thumb(id, 100, 100).unwrap();
        assert_eq!((t.width(), t.height()), (50, 100));

        // 回転 90° → 800x400 になり枠に合わせて 100x50 に再生成される（revision で無効化）
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let t2 = book.render_thumb(id, 100, 100).unwrap();
        assert_eq!((t2.width(), t2.height()), (100, 50));

        // 枠より小さい画像は拡大しない
        let small = book.add_page(page_img(10, 10, [0, 0, 0]));
        assert_eq!((book.render_thumb(small, 100, 100).unwrap().width(), book.render_thumb(small, 100, 100).unwrap().height()), (10, 10));
    }

    #[test]
    fn freeze_bakes_history_and_unfreeze_restores_everything() {
        let mut book = Book::new("t");
        let id = book.add_page(page_img(20, 30, [10, 20, 30]));
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        book.apply_op(id, EditOp::Denoise { strength: 2 });

        // 凍結前: 履歴 2 件・回転で寸法が入れ替わる
        let before = book.render_page(id).unwrap().clone();
        assert_eq!((before.width(), before.height()), (30, 20));
        assert!(book.page(id).unwrap().can_freeze());
        assert!(!book.page(id).unwrap().can_unfreeze());

        // 凍結: 焼き込み結果が source になり、履歴が空になる
        assert!(book.page_mut(id).unwrap().freeze_with(before.clone(), None));
        let page = book.page(id).unwrap();
        assert_eq!((page.source().width(), page.source().height()), (30, 20));
        assert!(!page.can_freeze());
        assert!(page.can_unfreeze());
        assert_eq!(page.history().applied().len(), 0);
        assert_eq!(page.freeze_layers().len(), 1);
        // 焼き込み結果が render そのまま
        assert_eq!(book.render_page(id).unwrap().width(), 30);

        // 凍結を戻す: 元画像・バイト列・履歴が完全に復元される
        assert!(book.page_mut(id).unwrap().unfreeze());
        let page = book.page(id).unwrap();
        assert_eq!((page.source().width(), page.source().height()), (20, 30));
        assert_eq!(page.history().applied().len(), 2);
        assert!(!page.can_unfreeze());
        // 履歴も戻るので undo が効く
        assert!(book.undo(id));
        assert!(book.undo(id));
        assert_eq!(book.render_page(id).unwrap().width(), 20);
    }

    #[test]
    fn freeze_with_empty_history_is_noop() {
        let mut book = Book::new("t");
        let id = book.add_page(page_img(4, 4, [1, 2, 3]));
        assert!(!book.page(id).unwrap().can_freeze());
        assert!(!book.page_mut(id).unwrap().freeze_with(page_img(9, 9, [0, 0, 0]), None));
        // source は差し替わらない
        assert_eq!(book.page(id).unwrap().source().width(), 4);
        assert!(!book.page(id).unwrap().can_unfreeze());
    }

    /// 凍結（ロック）中のページは編集を拒否し、凍結を戻すと履歴ごと復元されて編集できる。
    /// 元バイト列（JPEG）も保持される。
    #[test]
    fn freeze_locks_page_until_unfreeze_and_preserves_bytes() {
        let mut book = Book::new("t");
        let mut jpeg = Vec::new();
        page_img(6, 6, [9, 9, 9])
            .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        let id = book.add_page_with_bytes(page_img(6, 6, [9, 9, 9]), jpeg.clone());
        assert!(book.apply_op(id, EditOp::Rotate { quarter_turns: 1 }));
        let first_render = book.page(id).unwrap().render();
        assert!(book.page_mut(id).unwrap().freeze_with(first_render, None));
        assert!(book.page(id).unwrap().is_frozen());

        // 凍結後は編集（適用・undo）を拒否する
        assert!(!book.apply_op(id, EditOp::Rotate { quarter_turns: 1 }));
        assert!(!book.undo(id));
        assert_eq!(book.page(id).unwrap().history().applied().len(), 0);

        // 凍結を戻すと履歴ごと復元され、編集も再び可能になる
        assert!(book.page_mut(id).unwrap().unfreeze());
        assert!(!book.page(id).unwrap().is_frozen());
        assert_eq!(book.page(id).unwrap().history().applied().len(), 1);
        assert_eq!(book.page(id).unwrap().source_bytes().unwrap(), jpeg);
        assert!(book.apply_op(id, EditOp::Rotate { quarter_turns: 1 }));
        assert_eq!(book.page(id).unwrap().history().applied().len(), 2);
    }

    /// 旧 .miho の複数レイヤー（凍結→編集→凍結）は add_freeze_layer 経由で復元され、
    /// LIFO で unfreeze できる（load 互換パスと同じ）。
    #[test]
    fn freeze_layers_are_lifo_and_preserve_bytes() {
        let mut book = Book::new("t");
        let mut jpeg = Vec::new();
        page_img(6, 6, [9, 9, 9])
            .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        let id = book.add_page_with_bytes(page_img(6, 6, [9, 9, 9]), jpeg.clone());
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let first = book.page(id).unwrap().render();
        assert!(book.page_mut(id).unwrap().freeze_with(first.clone(), None));
        // 旧仕様を模して 2 つ目のレイヤーを直接積む（ロック後の apply は拒否されるため
        // レイヤー追加は復元パス（load）と同じ add_freeze_layer を使う）
        let second = book.page(id).unwrap().render();
        let hist = book.page(id).unwrap().history().clone();
        book.page_mut(id)
            .unwrap()
            .add_freeze_layer(second.clone(), None, hist);
        assert_eq!(book.page(id).unwrap().freeze_layers().len(), 2);

        // LIFO: 1 回目は 2 つ目のレイヤー（2 回目の凍結前の状態 = 履歴空）
        assert!(book.page_mut(id).unwrap().unfreeze());
        assert_eq!(book.page(id).unwrap().history().applied().len(), 0);
        assert!(book.page(id).unwrap().can_unfreeze());
        // 2 回目で最初のレイヤーへ戻る（元バイト列も復元される）
        assert!(book.page_mut(id).unwrap().unfreeze());
        let page = book.page(id).unwrap();
        assert_eq!(page.history().applied().len(), 1);
        assert_eq!(page.source_bytes().unwrap(), jpeg);
        assert!(!page.can_unfreeze());
        assert!(!page.is_frozen());
    }

    #[test]
    fn insert_solid_page_at_front_middle_end() {
        let mut book = Book::new("挿入テスト");
        let a = book.add_page(page_img(2, 2, [255, 0, 0]));
        let b = book.add_page(page_img(2, 2, [0, 255, 0]));

        // 末尾挿入（index = len）
        let c = book.insert_solid_page(2, 5, 6, [0, 0, 255]).unwrap();
        // 先頭挿入
        let d = book.insert_solid_page(0, 3, 4, [200, 200, 200]).unwrap();
        // 中間挿入（index 2 = a と b の間）
        let e = book.insert_solid_page(2, 1, 1, [128, 128, 128]).unwrap();

        assert_eq!(book.page_count(), 5);
        let ids: Vec<PageId> = book.pages().iter().map(|p| p.id()).collect();
        assert_eq!(ids, vec![d, a, e, b, c]);

        // 指定色・サイズの単色画像になる。読み込み元バイト列は持たない（PNG フォールバック）
        let img = book.render_page(e).unwrap();
        assert_eq!((img.width(), img.height()), (1, 1));
        assert!(book.page(e).unwrap().source_bytes().is_none());
        let img = book.render_page(c).unwrap();
        assert_eq!((img.width(), img.height()), (5, 6));
        assert_eq!(img.to_rgb8().get_pixel(4, 5), &image::Rgb([0, 0, 255]));
    }

    #[test]
    fn insert_solid_page_bounds_and_min_size() {
        let mut book = Book::new("挿入テスト");
        book.add_page(page_img(2, 2, [255, 0, 0]));
        // index == len は末尾挿入として有効
        assert!(book.insert_solid_page(1, 1, 1, [0, 0, 0]).is_some());
        // 範囲外は None
        assert!(book.insert_solid_page(3, 1, 1, [0, 0, 0]).is_none());
        // サイズ 0 は 1×1 にクランプされる
        let id = book.insert_solid_page(0, 0, 0, [9, 9, 9]).unwrap();
        let img = book.render_page(id).unwrap();
        assert_eq!((img.width(), img.height()), (1, 1));
        assert_eq!(img.to_rgb8().get_pixel(0, 0), &image::Rgb([9, 9, 9]));
    }

    /// 並べ替え: 先頭→末尾 / 末尾→先頭 / 中間移動で順序が変わり、ページの中身・履歴は随伴する。
    #[test]
    fn reorder_moves_pages_and_keeps_contents() {
        let mut book = Book::new("並べ替えテスト");
        let a = book.add_page(page_img(3, 2, [255, 0, 0]));
        let b = book.add_page(page_img(3, 2, [0, 255, 0]));
        let c = book.add_page(page_img(3, 2, [0, 0, 255]));

        let id_of = |book: &Book| -> Vec<PageId> { book.pages().iter().map(|p| p.id()).collect() };

        // 先頭を末尾へ
        assert!(book.reorder_to(&[b, c, a]));
        assert_eq!(id_of(&book), vec![b, c, a]);
        // 末尾を先頭へ
        assert!(book.reorder_to(&[a, b, c]));
        assert_eq!(id_of(&book), vec![a, b, c]);
        // 中間（c を先頭へ）
        assert!(book.reorder_to(&[c, a, b]));
        assert_eq!(id_of(&book), vec![c, a, b]);

        // 移動後もページの中身（元画像）はページに随伴している（先頭 = c = 青）
        let first = book.render_page(book.pages()[0].id()).unwrap().to_rgb8();
        assert_eq!(first.get_pixel(1, 1), &image::Rgb([0, 0, 255]));

        // ページに随伴した編集履歴も並べ替え後もそのページに残る（undo できる）
        book.apply_op(c, EditOp::Rotate { quarter_turns: 1 });
        let rotated = book.render_page(c).unwrap();
        assert_eq!((rotated.width(), rotated.height()), (2, 3));
        assert!(book.undo(c));
        let restored = book.render_page(c).unwrap();
        assert_eq!((restored.width(), restored.height()), (3, 2));
        // レンダリングキャッシュ（PageId キー）も並べ替え後もそのページに対して正しく効く
        book.apply_op(c, EditOp::Rotate { quarter_turns: 1 });
        let cached = book.render_page(c).unwrap();
        assert_eq!((cached.width(), cached.height()), (2, 3));
        assert_eq!(book.render_page(c).unwrap().width(), 2);
    }

    #[test]
    fn reorder_rejects_invalid_and_noop_sequences() {
        let mut book = Book::new("並べ替えテスト");
        let a = book.add_page(page_img(2, 2, [255, 0, 0]));
        let b = book.add_page(page_img(2, 2, [0, 255, 0]));
        let other = PageId(999);

        // 要素数不一致
        assert!(!book.reorder_to(&[a]));
        // 存在しない ID を含む
        assert!(!book.reorder_to(&[a, other]));
        // 重複（多重集合の不一致）
        assert!(!book.reorder_to(&[a, a]));
        // 同じ順序は no-op（false・順序も不変）
        assert!(!book.reorder_to(&[a, b]));
        let ids: Vec<PageId> = book.pages().iter().map(|p| p.id()).collect();
        assert_eq!(ids, vec![a, b]);
    }

    /// 複製: 元ページの直後に挿入され、中身・履歴・単独表示フラグ・凍結レイヤーが
    /// ページごとコピーされる。複製と元は独立して編集・undo できる。
    #[test]
    fn duplicate_inserts_after_original_with_full_content() {
        let mut book = Book::new("複製テスト");
        let a = book.add_page_with_bytes(page_img(3, 2, [10, 20, 30]), vec![1, 2, 3]);
        let b = book.add_page(page_img(2, 2, [200, 200, 200]));
        // 編集済みにする（履歴あり）
        book.apply_op(a, EditOp::Rotate { quarter_turns: 1 });
        book.page_mut(a).unwrap().set_single_display(true);

        // 先頭ページ（index 1 = b の前）を複製 → b の直前にコピーが挿入される
        let dup = book.duplicate_page(0).unwrap();
        assert_ne!(dup, a);
        let ids: Vec<PageId> = book.pages().iter().map(|p| p.id()).collect();
        assert_eq!(ids, vec![a, dup, b]);

        // 複製は元と同じ中身・履歴・単独表示フラグ・元バイト列を持つ
        assert_eq!(book.pages()[1].render().width(), 2); // 回転後 3x2 → 2x3
        assert_eq!(book.pages()[1].history().applied().len(), 1);
        assert!(book.pages()[1].is_single_display());
        assert_eq!(book.pages()[1].source_bytes().unwrap(), &[1, 2, 3]);

        // 複製を undo しても元には影響しない（独立した履歴）
        assert!(book.undo(dup));
        assert_eq!(book.render_page(dup).unwrap().width(), 3);
        assert_eq!(book.render_page(a).unwrap().width(), 2);
        // 複製へさらに編集しても元は変わらない
        book.apply_op(dup, EditOp::Rotate { quarter_turns: 1 });
        let dup_rot = book.render_page(dup).unwrap();
        assert_eq!((dup_rot.width(), dup_rot.height()), (2, 3)); // undo 後の 3x2 に回転 → 2x3
        assert_eq!(book.render_page(a).unwrap().width(), 2);

        // 末尾を複製すると末尾の次（最後）に挿入される
        let dup2 = book.duplicate_page(book.page_count() - 1).unwrap();
        let ids: Vec<PageId> = book.pages().iter().map(|p| p.id()).collect();
        assert_eq!(*ids.last().unwrap(), dup2);
    }

    /// 複製: ページの前に挿入されるコピーの内容が正しいこと、範囲外は None。
    #[test]
    fn duplicate_rejects_out_of_range() {
        let mut book = Book::new("複製テスト");
        book.add_page(page_img(2, 2, [10, 20, 30]));
        assert!(book.duplicate_page(1).is_none());
        assert!(book.duplicate_page(2).is_none());
    }

    /// 増分レンダリング: キャッシュ以降の新增分 ops だけを適用しても、
    /// フルリプレイ（Page::render）と完全に同じ結果になる。
    #[test]
    fn render_delta_matches_full_replay() {
        let mut book = Book::new("増分テスト");
        let id = book.add_page(page_img(4, 2, [10, 20, 30]));
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let _ = book.render_page(id); // キャッシュ構築（head 1 の時点）

        // 新增分（Crop 1 個）だけをキャッシュへ適用する経路
        book.apply_op(id, EditOp::Crop { x: 1, y: 0, w: 2, h: 3 });
        let delta = book.render_page(id).unwrap().clone();
        let full = book.page(id).unwrap().render();
        // 回転後の 2x4 へ crop はクランプされる: x=1, w=2.min(2-1)=1, h=3 → 1x3
        assert_eq!((delta.width(), delta.height()), (1, 3));
        assert_eq!(delta.to_rgb8(), full.to_rgb8());
    }

    /// undo/redo/別 ops への置き換えで増分キャッシュが正しく無効化される:
    /// - undo でキャッシュ点より前に戻ったらフルリプレイ
    /// - redo でキャッシュ点へ戻ったらキャッシュ再利用（同じ結果）
    /// - head での別 ops への置き換えはハッシュ不一致でフルリプレイに落ちる
    #[test]
    fn render_cache_invalidates_on_undo_redo_and_replacement() {
        let mut book = Book::new("キャッシュ無効化テスト");
        let id = book.add_page(page_img(4, 2, [10, 20, 30]));

        // head 1: 3x1 に crop → キャッシュ
        book.apply_op(id, EditOp::Crop { x: 0, y: 0, w: 3, h: 1 });
        let cached = book.render_page(id).unwrap().clone();
        assert_eq!((cached.width(), cached.height()), (3, 1));

        // undo でキャッシュ点より前に戻る → フルリプレイ（4x2 の元に戻る）
        assert!(book.undo(id));
        let restored = book.render_page(id).unwrap().clone();
        assert_eq!((restored.width(), restored.height()), (4, 2));

        // redo でキャッシュ点（head 1）へ戻る → 同じ ops 列なのでキャッシュ再利用
        assert!(book.redo(id));
        let redone = book.render_page(id).unwrap().clone();
        assert_eq!((redone.width(), redone.height()), (3, 1));
        assert_eq!(redone.to_rgb8(), cached.to_rgb8());

        // head 1 で別の ops（Crop → Rotate）へ置き換え → ハッシュ不一致でフルリプレイ。
        // 注意: apply は head より先を破棄するため、履歴は [Rotate{1}] のみ。
        // 元画像 4x2 の 90° 回転 = 2x4（キャッシュの 3x1 へ回転を足すと 1x3 になり誤り）
        assert!(book.undo(id));
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let replaced = book.render_page(id).unwrap().clone();
        assert_eq!((replaced.width(), replaced.height()), (2, 4));

        // さらに追記（Crop 1x1）しても増分で追従する
        book.apply_op(id, EditOp::Crop { x: 0, y: 0, w: 1, h: 1 });
        let appended = book.render_page(id).unwrap().clone();
        assert_eq!((appended.width(), appended.height()), (1, 1));
    }

    /// 凍結・解除で source が差し替わると確実にフルリプレイへ落ちる
    /// （source_gen キーによる無効化。履歴ハッシュだけでは検知できない）。
    #[test]
    fn render_cache_invalidates_across_freeze_unfreeze() {
        let mut book = Book::new("凍結テスト");
        let id = book.add_page(page_img(4, 2, [10, 20, 30]));
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let pre = book.render_page(id).unwrap().clone();
        assert_eq!((pre.width(), pre.height()), (2, 4));

        // 凍結: source が焼き込み結果へ差し替わり、履歴が空になる
        let frozen = book.page(id).unwrap().render();
        assert!(book.page_mut(id).unwrap().freeze_with(frozen.clone(), None));
        let after_freeze = book.render_page(id).unwrap().clone();
        assert_eq!((after_freeze.width(), after_freeze.height()), (2, 4));
        assert_eq!(after_freeze.to_rgb8(), frozen.to_rgb8());

        // 解除: 元の source と履歴が復元される（増分キャッシュは取り違えない）
        assert!(book.page_mut(id).unwrap().unfreeze());
        let restored = book.render_page(id).unwrap().clone();
        assert_eq!((restored.width(), restored.height()), (2, 4));
        assert_eq!(restored.to_rgb8(), pre.to_rgb8());
    }

    /// サムネイルはフル画像キャッシュ（render_page）を再利用しつつ、編集で正しく更新される。
    #[test]
    fn thumb_reuses_render_and_reflects_edits() {
        let mut book = Book::new("サムネイルテスト");
        let id = book.add_page(page_img(400, 800, [10, 10, 10]));
        let t = book.render_thumb(id, 100, 100).unwrap().clone();
        assert_eq!((t.width(), t.height()), (50, 100));

        // 編集後は縮小画像も更新される（回転で寸法が入れ替わる）
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let t2 = book.render_thumb(id, 100, 100).unwrap().clone();
        assert_eq!((t2.width(), t2.height()), (100, 50));
    }

    /// ピラミッド縮小: 大きな画像でも指定寸法へ縮小され、縦横比と内容（単色）が保たれる。
    #[test]
    fn thumb_pyramid_downscales_large_page() {
        let mut book = Book::new("ピラミッドテスト");
        let id = book.add_page(page_img(3000, 2000, [10, 10, 10]));
        // 3000x2000 → 160x240 枠に収める = 160x106.7 → 160x107
        let t = book.render_thumb(id, 160, 240).unwrap().clone();
        assert_eq!((t.width(), t.height()), (160, 107));
        // 単色画像は縮小後も単色のまま
        let rgb = t.to_rgb8();
        assert_eq!(rgb.get_pixel(80, 53), &image::Rgb([10, 10, 10]));
        assert_eq!(rgb.get_pixel(0, 0), &image::Rgb([10, 10, 10]));
        assert_eq!(rgb.get_pixel(159, 106), &image::Rgb([10, 10, 10]));
    }

    /// 分割: 偶数幅のページを中央で左右に分割し、2 ページで置き換わる。
    /// 左右の内容は元ページの対応する半分と一致する（見た目を焼き込み）。
    #[test]
    fn split_page_halves_even_width() {
        let mut book = Book::new("分割テスト");
        // 4x1: 左 2 画素を赤・右 2 画素を青にして左右の区別を付ける
        let mut img = RgbImage::new(4, 1);
        img.put_pixel(0, 0, Rgb([255, 0, 0]));
        img.put_pixel(1, 0, Rgb([200, 0, 0]));
        img.put_pixel(2, 0, Rgb([0, 0, 255]));
        img.put_pixel(3, 0, Rgb([0, 0, 200]));
        let id = book.add_page(DynamicImage::ImageRgb8(img));

        let (left, right) = book.split_page(0, false).unwrap();
        assert_eq!(book.page_count(), 2);
        // 左 = 元の左半分（2x1: 赤系）、右 = 右半分（2x1: 青系）
        let l = book.page(left).unwrap().render().to_rgb8();
        let r = book.page(right).unwrap().render().to_rgb8();
        assert_eq!((l.width(), l.height()), (2, 1));
        assert_eq!((r.width(), r.height()), (2, 1));
        assert_eq!(l.get_pixel(0, 0), &Rgb([255, 0, 0]));
        assert_eq!(l.get_pixel(1, 0), &Rgb([200, 0, 0]));
        assert_eq!(r.get_pixel(0, 0), &Rgb([0, 0, 255]));
        assert_eq!(r.get_pixel(1, 0), &Rgb([0, 0, 200]));
        // 元ページは無くなっていて、分割後の 2 ページの履歴は空
        assert!(book.page(id).is_none());
        assert_eq!(book.page(left).unwrap().history().applied().len(), 0);
        assert_eq!(book.page(right).unwrap().history().applied().len(), 0);
        // 途中のページを分割すると、右側のページが後ろに残り順序が保たれる
        let a = book.add_page(page_img(2, 2, [1, 2, 3]));
        let b = book.add_page(page_img(2, 2, [4, 5, 6]));
        let c = book.add_page(page_img(2, 2, [7, 8, 9]));
        let (l2, r2) = book.split_page(1, false).unwrap();
        let ids: Vec<PageId> = book.pages().iter().map(|p| p.id()).collect();
        // 分割前: [left, right, a, b, c] → index 1 (right) を分割 → [left, l2, r2, a, b, c]
        assert_eq!(ids, vec![left, l2, r2, a, b, c]);
        let _ = (a, b, c);
    }

    /// 分割: 奇数幅のページは左 = w/2、右 = w - w/2 で割り当てられる。
    #[test]
    fn split_page_odd_width_assigns_extra_to_right() {
        let mut book = Book::new("分割テスト");
        let id = book.add_page(page_img(5, 2, [10, 10, 10]));
        let (left, right) = book.split_page(0, false).unwrap();
        let l = book.page(left).unwrap().source();
        let r = book.page(right).unwrap().source();
        assert_eq!((l.width(), l.height()), (2, 2));
        assert_eq!((r.width(), r.height()), (3, 2));
        let _ = id;
    }

    /// 分割: 範囲外・凍結（ロック）ページ・幅 2px 未満は拒否して None。
    #[test]
    fn split_page_rejects_out_of_range_frozen_and_too_narrow() {
        let mut book = Book::new("分割テスト");
        let id = book.add_page(page_img(4, 4, [10, 10, 10]));
        // 範囲外
        assert!(book.split_page(1, false).is_none());
        assert!(book.split_page(5, false).is_none());
        // 幅 1px は分割できない
        let narrow = book.add_page(page_img(1, 4, [10, 10, 10]));
        assert!(book.split_page(1, false).is_none());
        assert_eq!(book.page_count(), 2);

        // 凍結ページは拒否（構造操作だがロックは保護する）
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let first_render = book.page(id).unwrap().render();
        assert!(book.page_mut(id).unwrap().freeze_with(first_render, None));
        assert!(book.split_page(0, false).is_none());
        // 凍結ページはそのまま残る
        assert!(book.page(id).is_some());
        assert_eq!(book.page_count(), 2);
        let _ = narrow;
    }

    /// 分割: 編集履歴があるページは「見た目を焼き込む」ので、履歴適用後の画像が割り当てられ、
    /// 分割後の 2 ページの履歴は空（undo は分割後の編集だけが対象）。
    #[test]
    fn split_page_bakes_rendered_appearance() {
        let mut book = Book::new("分割テスト");
        let mut img = RgbImage::new(6, 1);
        img.put_pixel(0, 0, Rgb([10, 0, 0]));
        img.put_pixel(1, 0, Rgb([10, 0, 0]));
        img.put_pixel(2, 0, Rgb([10, 0, 0]));
        img.put_pixel(3, 0, Rgb([0, 10, 0]));
        img.put_pixel(4, 0, Rgb([0, 10, 0]));
        img.put_pixel(5, 0, Rgb([0, 10, 0]));
        let id = book.add_page(DynamicImage::ImageRgb8(img));
        // レベル補正で色を変えてから分割する
        assert!(book.apply_op(id, EditOp::Level { black: 0, white: 128, gamma: 1.0 }));
        let (left, right) = book.split_page(0, false).unwrap();
        let l = book.page(left).unwrap().render().to_rgb8();
        let r = book.page(right).unwrap().render().to_rgb8();
        // レベル補正（white=128 で強めに明るく）の結果が左右に焼き込まれる
        assert_eq!(l.get_pixel(0, 0), &Rgb([20, 0, 0]));
        assert_eq!(r.get_pixel(0, 0), &Rgb([0, 20, 0]));
        assert_eq!(book.page(left).unwrap().history().applied().len(), 0);
        assert_eq!(book.page(right).unwrap().history().applied().len(), 0);
    }

    /// 分割: right_first = true なら右半分が書籍上の先頭（index）になる（右綴じ本向け）。
    /// 戻り値は並び順に関わらず (左半分, 右半分) の PageId。
    #[test]
    fn split_page_right_first_orders_right_half_first() {
        let mut book = Book::new("分割順序テスト");
        // 4x1: 左 2 画素を赤・右 2 画素を青
        let mut img = RgbImage::new(4, 1);
        img.put_pixel(0, 0, Rgb([255, 0, 0]));
        img.put_pixel(1, 0, Rgb([200, 0, 0]));
        img.put_pixel(2, 0, Rgb([0, 0, 255]));
        img.put_pixel(3, 0, Rgb([0, 0, 200]));
        book.add_page(DynamicImage::ImageRgb8(img));

        let (left, right) = book.split_page(0, true).unwrap();
        assert_eq!(book.page_count(), 2);
        // 書籍上の並びは [右半分（青）, 左半分（赤）]
        let ids: Vec<PageId> = book.pages().iter().map(|p| p.id()).collect();
        assert_eq!(ids, vec![right, left]);
        let first = book.pages()[0].render().to_rgb8();
        let second = book.pages()[1].render().to_rgb8();
        assert_eq!(first.get_pixel(0, 0), &Rgb([0, 0, 255]));
        assert_eq!(second.get_pixel(0, 0), &Rgb([255, 0, 0]));
        // 奇数幅でも右半分（大きい側）が先頭になる
        let mut book2 = Book::new("分割順序テスト奇数");
        book2.add_page(page_img(5, 2, [10, 10, 10]));
        let (l2, r2) = book2.split_page(0, true).unwrap();
        assert_eq!(book2.pages()[0].id(), r2);
        assert_eq!((book2.pages()[0].source().width(), book2.pages()[0].source().height()), (3, 2));
        assert_eq!(book2.pages()[1].id(), l2);
        assert_eq!((book2.pages()[1].source().width(), book2.pages()[1].source().height()), (2, 2));
    }
}