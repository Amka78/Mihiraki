//! プロジェクト保存 / 復元（.miho = 1 つの ZIP）。
//!
//! 構成:
//! - `book.json`: タイトル・各ページの編集履歴（EditOp 列 + head 位置）・単独表示フラグ・表示状態
//! - `images/pageNNNN.{ext}`: 各ページの元画像バイト列（読み込み時に保持したものを無劣化で書き出し）
//!
//! 編集済み画像は保存しない（履歴から毎回合成する。非破壊の理念と同じ）。

use std::{
    fs::File,
    io::{self, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::book::{Book, FreezeLayer, Page};
use crate::history::EditHistory;
use crate::load::LoadError;

/// プロジェクトの保存・復元失敗。
#[derive(Debug)]
pub enum ProjectError {
    Io(io::Error),
    Zip(String),
    Parse(String),
}

impl From<io::Error> for ProjectError {
    fn from(e: io::Error) -> Self {
        ProjectError::Io(e)
    }
}

impl From<zip::result::ZipError> for ProjectError {
    fn from(e: zip::result::ZipError) -> Self {
        match e {
            zip::result::ZipError::Io(io) => ProjectError::Io(io),
            other => ProjectError::Zip(other.to_string()),
        }
    }
}

impl From<LoadError> for ProjectError {
    fn from(e: LoadError) -> Self {
        match e {
            LoadError::Io(io) => ProjectError::Io(io),
            LoadError::Zip(s) => ProjectError::Zip(s),
            LoadError::Parse(s) => ProjectError::Parse(s),
        }
    }
}

impl std::fmt::Display for ProjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProjectError::Io(e) => write!(f, "IO エラー: {e}"),
            ProjectError::Zip(e) => write!(f, "圧縮形式エラー: {e}"),
            ProjectError::Parse(e) => write!(f, "解析エラー: {e}"),
        }
    }
}

impl std::error::Error for ProjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ProjectError::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// 保存する表示状態（アプリ側の関心事。復元時に開いたときの見た目を再現する）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewState {
    /// 見開き / 単ページ
    pub mode: String,
    /// 表示スロット位置（ページ index ではなくスロット単位）
    pub offset: usize,
    /// フィット / 原寸
    pub fit: String,
    /// フィットの縮小基準ページ（None = 自動: 縦最大）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<usize>,
    /// 見開きの左右反転（表示のみ。旧 .miho には無いので default false）
    #[serde(default)]
    pub flip_spread: bool,
    /// 拡大モードの倍率（%。fit = "Zoom" のときに使う。旧 .miho には無いので default 150）
    #[serde(default = "default_zoom_pct")]
    pub zoom_pct: u32,
}

/// 拡大倍率の既定（%）。旧 .miho 復元時のフォールバック。
fn default_zoom_pct() -> u32 {
    150
}

#[derive(Serialize, Deserialize)]
struct PageData {
    image: String,
    #[serde(default)]
    single_display: bool,
    #[serde(default)]
    history: EditHistory,
    /// 凍結（履歴焼き込み）で退避した元状態。復元すると「凍結を戻す」が効く。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    originals: Vec<FreezeLayerData>,
}

/// 1 つの凍結レイヤー。source 画像は ZIP エントリ、履歴は JSON に持つ。
#[derive(Serialize, Deserialize)]
struct FreezeLayerData {
    image: String,
    #[serde(default)]
    history: EditHistory,
}

#[derive(Serialize, Deserialize)]
struct BookData {
    title: String,
    pages: Vec<PageData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    view: Option<ViewState>,
}

/// プロジェクトを out_path へ保存する（一時ファイル → rename。途中失敗で壊れたファイルを残さない）。
pub fn save_project(
    book: &Book,
    view: Option<&ViewState>,
    out_path: &Path,
) -> Result<(), ProjectError> {
    let mut tmp_name = out_path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = Path::new(&tmp_name).to_path_buf();

    let result = (|| -> Result<(), ProjectError> {
        let file = File::create(&tmp_path)?;
        write_project(book, view, file)
    })();

    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if out_path.exists() {
        std::fs::remove_file(out_path)?;
    }
    std::fs::rename(&tmp_path, out_path)?;
    Ok(())
}

fn write_project(
    book: &Book,
    view: Option<&ViewState>,
    file: File,
) -> Result<(), ProjectError> {
    // ページごとの保存画像バイト列とエントリ名を先に決める
    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(book.page_count());
    let pad = book.page_count().max(1).to_string().len().max(4);
    let mut page_data = Vec::with_capacity(book.page_count());
    for (i, page) in book.pages().iter().enumerate() {
        let name = format!("images/page{:0width$}", i + 1, width = pad);
        let (bytes, ext) = page_bytes(page)?;
        let image_name = format!("{name}.{ext}");
        entries.push((image_name.clone(), bytes));
        // 凍結レイヤー（元状態の退避）も画像エントリとして保存する
        let mut originals = Vec::with_capacity(page.freeze_layers().len());
        for (li, layer) in page.freeze_layers().iter().enumerate() {
            let layer_name = format!("{name}.orig{}.", li + 1);
            let (bytes, ext) = layer_bytes(layer)?;
            let entry_name = format!("{layer_name}{ext}");
            entries.push((entry_name.clone(), bytes));
            originals.push(FreezeLayerData {
                image: entry_name,
                history: layer.history().clone(),
            });
        }
        page_data.push(PageData {
            image: image_name,
            single_display: page.is_single_display(),
            history: page.history().clone(),
            originals,
        });
    }

    let data = BookData {
        title: book.title().to_string(),
        pages: page_data,
        view: view.cloned(),
    };
    let json = serde_json::to_string_pretty(&data)
        .map_err(|e| ProjectError::Parse(format!("book.json 生成失敗: {e}")))?;

    let mut zw = ZipWriter::new(file);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zw.start_file("book.json", deflated)?;
    zw.write_all(json.as_bytes())?;
    for (name, bytes) in entries {
        zw.start_file(&name, deflated)?;
        zw.write_all(&bytes)?;
    }
    zw.finish()?;
    Ok(())
}

/// ページ画像のバイト列（無ければ PNG フォールバック）。(バイト列, 拡張子) を返す。
fn page_bytes(page: &Page) -> Result<(Vec<u8>, &'static str), ProjectError> {
    let bytes = match page.source_bytes() {
        Some(bytes) => bytes.to_vec(),
        // 読み込み後の生成ページ（バイト列なし）は PNG で保存（無劣化）
        None => {
            let mut buf = Vec::new();
            page.source()
                .write_to(&mut io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .map_err(|e| ProjectError::Parse(format!("画像エンコード失敗: {e}")))?;
            buf
        }
    };
    let ext = image::guess_format(&bytes)
        .map(|f| f.extensions_str()[0])
        .unwrap_or("png");
    Ok((bytes, ext))
}

/// 凍結レイヤー画像のバイト列（元バイト列が無ければ PNG フォールバック）。
fn layer_bytes(layer: &FreezeLayer) -> Result<(Vec<u8>, &'static str), ProjectError> {
    let bytes = match layer.bytes() {
        Some(bytes) => bytes.to_vec(),
        None => {
            let mut buf = Vec::new();
            layer
                .source
                .write_to(&mut io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .map_err(|e| ProjectError::Parse(format!("画像エンコード失敗: {e}")))?;
            buf
        }
    };
    let ext = image::guess_format(&bytes)
        .map(|f| f.extensions_str()[0])
        .unwrap_or("png");
    Ok((bytes, ext))
}

/// プロジェクトを読み込み、本と表示状態を復元する。
pub fn load_project(path: &Path) -> Result<(Book, Option<ViewState>), ProjectError> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| ProjectError::Zip(e.to_string()))?;

    let json = read_entry_str(&mut archive, "book.json").map_err(|e| match e {
        ProjectError::Zip(_) => ProjectError::Parse("book.json がありません".to_string()),
        other => other,
    })?;
    let data: BookData = serde_json::from_str(&json)
        .map_err(|e| ProjectError::Parse(format!("book.json の解析に失敗: {e}")))?;

    let mut book = Book::new(data.title);
    for page in &data.pages {
        let bytes = read_entry(&mut archive, &page.image)?;
        let img = image::load_from_memory(&bytes)
            .map_err(|e| ProjectError::Parse(format!("{}: {e}", page.image)))?;
        let id = book.add_page_with_bytes(img, bytes);
        if page.single_display {
            book.page_mut(id).unwrap().set_single_display(true);
        }
        book.page_mut(id).unwrap().set_history(page.history.clone());
        // 凍結レイヤー（元状態の退避）を復元する
        for layer in &page.originals {
            let bytes = read_entry(&mut archive, &layer.image)?;
            let img = image::load_from_memory(&bytes)
                .map_err(|e| ProjectError::Parse(format!("{}: {e}", layer.image)))?;
            book.page_mut(id)
                .unwrap()
                .add_freeze_layer(img, Some(bytes), layer.history.clone());
        }
    }
    Ok((book, data.view))
}

fn read_entry<R: io::Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<Vec<u8>, ProjectError> {
    use io::Read;
    let mut entry = archive
        .by_name(name)
        .map_err(|e| ProjectError::Zip(format!("{name}: {e}")))?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_entry_str<R: io::Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<String, ProjectError> {
    let bytes = read_entry(archive, name)?;
    String::from_utf8(bytes).map_err(|e| ProjectError::Parse(format!("{name}: {e}")))
}

/// プロジェクトファイルかどうか（拡張子で判定）。
pub fn is_project_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("miho"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;
    use crate::ops::EditOp;

    fn page_img(w: u32, h: u32, color: [u8; 3]) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(w, h, image::Rgb(color)))
    }

    #[test]
    fn save_load_roundtrip_preserves_history_and_bytes() {
        let mut book = Book::new("保存テスト");
        // バイト列付きページ（JPEG 由来の想定）
        let mut png = Vec::new();
        page_img(8, 6, [10, 20, 30])
            .write_to(&mut io::Cursor::new(&mut png), image::ImageFormat::Jpeg)
            .unwrap();
        let a = book.add_page_with_bytes(page_img(8, 6, [10, 20, 30]), png.clone());
        // 履歴（回転後に undo して head 位置をずらす）
        book.apply_op(a, EditOp::Rotate { quarter_turns: 1 });
        book.apply_op(a, EditOp::Denoise { strength: 2 });
        book.undo(a);
        book.page_mut(a).unwrap().set_single_display(true);
        // バイト列なしページ（フォールバック PNG 保存）
        book.add_page(page_img(4, 4, [1, 2, 3]));

        let view = ViewState {
            mode: "Single".to_string(),
            offset: 1,
            fit: "ActualSize".to_string(),
            basis: None,
            flip_spread: true,
            zoom_pct: 150,
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.miho");
        save_project(&book, Some(&view), &path).unwrap();

        let (mut loaded, loaded_view) = load_project(&path).unwrap();
        assert_eq!(loaded.title(), "保存テスト");
        assert_eq!(loaded.page_count(), 2);
        assert_eq!(loaded.pages()[0].source_bytes().unwrap(), png);
        // 履歴（applied = head まで）と undo/redo 位置が保持されている
        let p0 = loaded.page(a).unwrap();
        assert_eq!(p0.history().applied().len(), 1);
        assert!(p0.can_redo());
        assert!(p0.is_single_display());
        // 表示状態
        assert_eq!(loaded_view, Some(view));
        // 単独表示・履歴反映後のレンダリング寸法（回転適用 = 6x8）
        assert_eq!(
            (loaded.render_page(a).unwrap().width(), loaded.render_page(a).unwrap().height()),
            (6, 8)
        );
        // 履歴の redo も効く（redo で Denoise が載る）
        assert!(loaded.redo(a));
        assert_eq!(loaded.pages()[0].history().applied().len(), 2);
    }

    #[test]
    fn save_overwrites_and_leaves_no_tmp() {
        let mut book = Book::new("t");
        book.add_page(page_img(5, 5, [0, 0, 0]));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.miho");
        save_project(&book, None, &path).unwrap();
        save_project(&book, None, &path).unwrap();
        assert!(!path.with_extension("miho.tmp").exists());
        assert!(path.exists());
    }

    #[test]
    fn save_load_roundtrip_preserves_freeze_layers() {
        let mut book = Book::new("凍結テスト");
        let a = book.add_page(page_img(6, 8, [5, 5, 5]));
        book.apply_op(a, EditOp::Rotate { quarter_turns: 1 });
        let first = book.page(a).unwrap().render();
        assert!(book.page_mut(a).unwrap().freeze_with(first, None));
        // 凍結後は編集（ロック）される
        assert!(!book.apply_op(a, EditOp::Rotate { quarter_turns: 1 }));
        // 旧仕様の 2 レイヤー（凍結→編集→凍結）は復元パスと同じ add_freeze_layer で再現
        let second = book.page(a).unwrap().render();
        let hist = book.page(a).unwrap().history().clone();
        book.page_mut(a).unwrap().add_freeze_layer(second, None, hist);
        assert_eq!(book.page(a).unwrap().freeze_layers().len(), 2);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.miho");
        save_project(&book, None, &path).unwrap();

        let (mut loaded, _) = load_project(&path).unwrap();
        // レイヤーが復元され、unfreeze で最後のレイヤーから順に戻る
        assert_eq!(loaded.pages()[0].freeze_layers().len(), 2);
        assert!(loaded.pages()[0].is_frozen());
        assert!(loaded.page_mut(a).unwrap().unfreeze());
        assert_eq!(loaded.pages()[0].history().applied().len(), 0);
        assert!(loaded.page_mut(a).unwrap().unfreeze());
        let page = loaded.pages()[0].id();
        // 元状態（source 6x8・履歴 1 件）が完全に戻る。履歴を適用すると 8x6
        assert_eq!((loaded.page(page).unwrap().source().width(), loaded.page(page).unwrap().source().height()), (6, 8));
        assert_eq!(loaded.pages()[0].history().applied().len(), 1);
        assert_eq!(
            (loaded.render_page(page).unwrap().width(), loaded.render_page(page).unwrap().height()),
            (8, 6)
        );
        assert!(!loaded.pages()[0].can_unfreeze());
        // 解除後は編集も可能になる
        assert!(loaded.apply_op(a, EditOp::Rotate { quarter_turns: 1 }));
        assert_eq!(loaded.pages()[0].history().applied().len(), 2);
    }

    #[test]
    fn load_missing_json_is_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.miho");
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut zw = ZipWriter::new(file);
            zw.start_file("other.txt", SimpleFileOptions::default()).unwrap();
            zw.write_all(b"x").unwrap();
            zw.finish().unwrap();
        }
        assert!(matches!(load_project(&path), Err(ProjectError::Parse(_))));
    }

    #[test]
    fn is_project_file_detects_extension() {
        assert!(is_project_file(Path::new("book.miho")));
        assert!(is_project_file(Path::new("BOOK.MIHO")));
        assert!(!is_project_file(Path::new("book.cbz")));
    }

    /// Book の page(PageId) が使えることの確認用（ロード後に ID を引き継ぐ想定なしのため、
    /// a の ID は新 Book とは一致しないことに注意: 復元後は index でアクセスする）。
    #[test]
    fn restored_pages_are_accessible_by_new_ids() {
        let mut book = Book::new("t");
        let mut png = Vec::new();
        page_img(2, 2, [9, 9, 9])
            .write_to(&mut io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let a = book.add_page_with_bytes(page_img(2, 2, [9, 9, 9]), png);
        book.apply_op(a, EditOp::Rotate { quarter_turns: 2 });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.miho");
        save_project(&book, None, &path).unwrap();
        let (mut loaded, _) = load_project(&path).unwrap();
        assert_eq!(loaded.pages().len(), 1);
        // 復元後は index 経由でアクセスし、履歴は適用された状態で再現される
        let p0 = loaded.pages()[0].id();
        assert_eq!(
            (loaded.render_page(p0).unwrap().width(), loaded.render_page(p0).unwrap().height()),
            (2, 2) // 180° 回転で寸法は不変、履歴 1 件
        );
        assert_eq!(loaded.pages()[0].history().applied().len(), 1);
    }
}