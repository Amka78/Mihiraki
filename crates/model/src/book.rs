use std::collections::HashMap;

use image::DynamicImage;
use serde::{Deserialize, Serialize};

use crate::history::EditHistory;
use crate::ops::EditOp;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PageId(pub u64);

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
}

impl Page {
    pub fn new(id: PageId, source: DynamicImage) -> Self {
        Self {
            id,
            source,
            source_bytes: None,
            history: EditHistory::new(),
            single_display: false,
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
            .filter(|id| self.apply_op(**id, op))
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
}