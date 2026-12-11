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
            history: EditHistory::new(),
            single_display: false,
            freeze_layers: Vec::new(),
        }
    }

    pub fn id(&self) -> PageId {
        self.id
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
    pub fn set_history(&mut self, history: EditHistory) {
        self.history = history;
    }

    pub fn apply(&mut self, op: EditOp) {
        self.history.apply(op);
    }

    pub fn undo(&mut self) -> bool {
        self.history.undo()
    }

    pub fn redo(&mut self) -> bool {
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
        true
    }
}

/// 1 冊 = 1 プロジェクト。ページの並びと、レンダリング結果のキャッシュを持つ。
#[derive(Debug, Clone, Default)]
pub struct Book {
    title: String,
    next_page_id: u64,
    pages: Vec<Page>,
    /// ページ ID → (revision, レンダリング結果)。revision が変わったら再合成。
    rendered: HashMap<PageId, (u64, DynamicImage)>,
    /// ページ ID → (revision, サムネイル用縮小画像)。revision が変わったら再合成。
    thumbs: HashMap<PageId, (u64, DynamicImage)>,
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

    pub fn remove_page(&mut self, id: PageId) -> bool {
        let before = self.pages.len();
        self.pages.retain(|p| p.id != id);
        self.rendered.remove(&id);
        self.thumbs.remove(&id);
        before != self.pages.len()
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

    /// 単ページへの操作適用。
    pub fn apply_op(&mut self, id: PageId, op: EditOp) -> bool {
        match self.page_mut(id) {
            Some(page) => {
                page.apply(op);
                true
            }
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

    /// レンダリング結果を revision キーでキャッシュして返す（Zed の snapshot の流儀）。
    /// 履歴が変わっている場合のみ再合成する。
    pub fn render_page(&mut self, id: PageId) -> Option<&DynamicImage> {
        let revision = self.page(id)?.revision();
        let fresh = matches!(
            self.rendered.get(&id),
            Some((cached, _)) if *cached == revision
        );
        if !fresh {
            let image = self.page(id)?.render();
            self.rendered.insert(id, (revision, image));
        }
        self.rendered.get(&id).map(|(_, image)| image)
    }

    /// サムネイル用の縮小画像（revision キーでキャッシュ）。
    /// max_w×max_h の枠に縦横比を保って収まるよう縮小する（拡大はしない）。
    pub fn render_thumb(&mut self, id: PageId, max_w: u32, max_h: u32) -> Option<&DynamicImage> {
        let revision = self.page(id)?.revision();
        let fresh = matches!(
            self.thumbs.get(&id),
            Some((cached, _)) if *cached == revision
        );
        if !fresh {
            let image = self.page(id)?.render();
            let (w, h) = (image.width(), image.height());
            let scale = (max_w as f32 / w.max(1) as f32)
                .min(max_h as f32 / h.max(1) as f32)
                .min(1.0);
            let thumb = if scale < 1.0 {
                image.resize(
                    (w as f32 * scale).round().max(1.0) as u32,
                    (h as f32 * scale).round().max(1.0) as u32,
                    image::imageops::FilterType::Triangle,
                )
            } else {
                image
            };
            self.thumbs.insert(id, (revision, thumb));
        }
        self.thumbs.get(&id).map(|(_, image)| image)
    }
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

    #[test]
    fn freeze_layers_are_lifo_and_preserve_bytes() {
        let mut book = Book::new("t");
        let mut jpeg = Vec::new();
        page_img(6, 6, [9, 9, 9])
            .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        let id = book.add_page_with_bytes(page_img(6, 6, [9, 9, 9]), jpeg.clone());
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let first_render = book.page(id).unwrap().render();
        assert!(book.page_mut(id).unwrap().freeze_with(first_render, None));
        book.apply_op(id, EditOp::Rotate { quarter_turns: 1 });
        let second_render = book.page(id).unwrap().render();
        assert!(book.page_mut(id).unwrap().freeze_with(second_render, None));
        assert_eq!(book.page(id).unwrap().freeze_layers().len(), 2);

        // LIFO: 1 回目は 2 つ目のレイヤー（2 回目の凍結前の状態）
        assert!(book.page_mut(id).unwrap().unfreeze());
        assert_eq!(book.page(id).unwrap().history().applied().len(), 1);
        assert!(book.page(id).unwrap().can_unfreeze());
        // 2 回目で最初のレイヤーへ戻る（元バイト列も復元される）
        assert!(book.page_mut(id).unwrap().unfreeze());
        let page = book.page(id).unwrap();
        assert_eq!(page.history().applied().len(), 1);
        assert_eq!(page.source_bytes().unwrap(), jpeg);
        assert!(!page.can_unfreeze());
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
}