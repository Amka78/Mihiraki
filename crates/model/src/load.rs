//! 本の読み込み（ディレクトリ・CBZ・EPUB・単一画像）。
//!
//! 全経路でページの元画像バイト列を `Page` に保持する（`add_page_with_bytes`）。
//! これによりプロジェクト保存（`crate::project`）が無劣化で書き出せる。

use std::{
    cmp::Ordering,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use image::DynamicImage;
use quick_xml::{Reader, events::Event};
use rayon::prelude::*;
use zip::ZipArchive;

use crate::book::Book;

/// 読み込み失敗。
#[derive(Debug)]
pub enum LoadError {
    Io(io::Error),
    Zip(String),
    /// 読み込める画像が無かった / 中身が壊れていた
    Parse(String),
}

impl From<io::Error> for LoadError {
    fn from(e: io::Error) -> Self {
        LoadError::Io(e)
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Io(e) => write!(f, "IO エラー: {e}"),
            LoadError::Zip(e) => write!(f, "圧縮形式エラー: {e}"),
            LoadError::Parse(e) => write!(f, "解析エラー: {e}"),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LoadError::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// path を 1 冊の本として読み込む（ディレクトリ / .cbz / .epub / 画像 1 枚を自動判別）。
pub fn load_book_from(path: &Path) -> Result<Book, LoadError> {
    if path.is_dir() {
        return load_dir(path);
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("cbz") => load_cbz(path),
        Some("epub") => load_epub(path),
        _ if is_image_file(path) => load_image(path),
        _ => Err(LoadError::Parse(format!(
            "対応していないファイルです: {}",
            path.display()
        ))),
    }
}

/// 起動引数（複数）からの読み込み。既存 CLI 動作を維持する:
/// ディレクトリ引数は直下の画像へ展開し、単一ファイルも含めて自然順で並べる。
/// 引数が .cbz/.epub 1 つだけの場合はアーカイブとして開く。
pub fn load_book_from_args(args: &[PathBuf]) -> Result<Book, LoadError> {
    if args.len() == 1 {
        let ext = args[0]
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if matches!(ext.as_deref(), Some("cbz") | Some("epub")) {
            return load_book_from(&args[0]);
        }
    }

    let mut files: Vec<PathBuf> = Vec::new();
    for arg in args {
        if arg.is_dir() {
            match std::fs::read_dir(arg) {
                Ok(entries) => files.extend(entries.filter_map(|e| e.ok()).map(|e| e.path())),
                Err(e) => return Err(LoadError::Io(e)),
            }
        } else {
            files.push(arg.clone());
        }
    }
    files.retain(|p| is_image_file(p));
    files.sort_by(|a, b| {
        natural_cmp(
            a.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            b.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        )
    });

    let title = args
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Book".to_string());

    let mut book = Book::new(title);
    // デコードはページごとに独立なので rayon で並列化する（順序は保持される）
    let decoded: Vec<Option<(DynamicImage, Vec<u8>)>> = files
        .par_iter()
        .map(|path| {
            let bytes = std::fs::read(path).ok()?;
            let img = image::open(path).ok()?;
            Some((img, bytes))
        })
        .collect();
    for item in decoded {
        // 壊れた 1 枚は読み飛ばす（他ページへの影響なし）
        if let Some((img, bytes)) = item {
            book.add_page_with_bytes(img, bytes);
        }
    }
    if book.page_count() == 0 {
        return Err(LoadError::Parse("画像が見つかりませんでした".to_string()));
    }
    Ok(book)
}

/// ディレクトリ直下の画像を自然順で 1 冊に読み込む。
fn load_dir(dir: &Path) -> Result<Book, LoadError> {
    let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.path()).collect(),
        Err(e) => return Err(LoadError::Io(e)),
    };
    files.retain(|p| is_image_file(p));
    files.sort_by(|a, b| {
        natural_cmp(
            a.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            b.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        )
    });
    if files.is_empty() {
        return Err(LoadError::Parse(format!(
            "画像がありません: {}",
            dir.display()
        )));
    }
    let title = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Book".to_string());
    let mut book = Book::new(title);
    // デコードはページごとに独立なので rayon で並列化する（順序は保持される）
    let decoded: Vec<Option<(DynamicImage, Vec<u8>)>> = files
        .par_iter()
        .map(|path| {
            let bytes = std::fs::read(path).ok()?;
            let img = image::open(path).ok()?;
            Some((img, bytes))
        })
        .collect();
    for item in decoded {
        if let Some((img, bytes)) = item {
            book.add_page_with_bytes(img, bytes);
        }
    }
    if book.page_count() == 0 {
        return Err(LoadError::Parse("画像を開けませんでした".to_string()));
    }
    Ok(book)
}

/// 画像 1 枚を 1 ページの本として読み込む。
fn load_image(path: &Path) -> Result<Book, LoadError> {
    let img = image::open(path).map_err(|e| LoadError::Parse(e.to_string()))?;
    let bytes = std::fs::read(path)?;
    let title = path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Book".to_string());
    let mut book = Book::new(title);
    book.add_page_with_bytes(img, bytes);
    Ok(book)
}

/// CBZ: zip 内の画像エントリを自然順でページ化する。
fn load_cbz(path: &Path) -> Result<Book, LoadError> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file).map_err(|e| LoadError::Zip(e.to_string()))?;

    let mut names: Vec<String> = archive
        .file_names()
        .filter(|n| is_image_file(Path::new(n)))
        .map(|n| n.to_string())
        .collect();
    if names.is_empty() {
        return Err(LoadError::Parse("CBZ に画像がありません".to_string()));
    }
    names.sort_by(|a, b| natural_cmp(a, b));

    let title = path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Book".to_string());
    let mut book = Book::new(title);
    // エントリ読み出し（zip 伸長）は順次・エラーは致命的、デコードのみ並列化する
    let mut entry_bytes: Vec<Vec<u8>> = Vec::with_capacity(names.len());
    for name in &names {
        entry_bytes.push(read_entry(&mut archive, name)?);
    }
    let decoded: Vec<Option<DynamicImage>> = entry_bytes
        .par_iter()
        .map(|bytes| image::load_from_memory(bytes).ok())
        .collect();
    for (bytes, img) in entry_bytes.into_iter().zip(decoded) {
        if let Some(img) = img {
            book.add_page_with_bytes(img, bytes);
        }
    }
    if book.page_count() == 0 {
        return Err(LoadError::Parse("CBZ の画像を開けませんでした".to_string()));
    }
    Ok(book)
}

/// EPUB 3 / 2: OPF の spine 順に各ページ XHTML の最初の img を辿ってページ化する。
/// ページ番号が EPUB 側で表紙を別扱いする場合でも、spine 順をそのまま本の順序にする。
fn load_epub(path: &Path) -> Result<Book, LoadError> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file).map_err(|e| LoadError::Zip(e.to_string()))?;

    // META-INF/container.xml → OPF パス
    let container = read_entry_str(&mut archive, "META-INF/container.xml")?;
    let opf_path = parse_container(&container)
        .ok_or_else(|| LoadError::Parse("container.xml に OPF が見つかりません".to_string()))?;

    // OPF → title / manifest / spine
    let opf = read_entry_str(&mut archive, &opf_path)?;
    let opf_dir = parent_dir(&opf_path);
    let parsed = parse_opf(&opf).ok_or_else(|| LoadError::Parse("OPF を解析できません".to_string()))?;

    let title = parsed
        .title
        .filter(|t| !t.is_empty())
        .or_else(|| {
            path.file_stem()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "Book".to_string());
    let mut book = Book::new(title);

    // spine 順のたどりは順次（XHTML から画像パスを解決するため）。画像バイト列を
    // 集めてからデコードのみ並列化する（デコードが一番重い処理のため）。
    let mut img_bytes: Vec<Vec<u8>> = Vec::new();
    for idref in &parsed.spine {
        let Some((href, media)) = parsed.manifest.get(idref) else {
            continue; // spine が manifest に無い項目は読み飛ばす
        };
        if media.starts_with("image/") {
            // 画像を直接 spine に置く固定レイアウト
            let full = resolve_zip_path(&opf_dir, href);
            img_bytes.push(read_entry(&mut archive, &full)?);
            continue;
        }
        if media != "application/xhtml+xml" {
            continue; // svg 等は未対応（スキップ）
        }
        let full = resolve_zip_path(&opf_dir, href);
        let xhtml = read_entry_str(&mut archive, &full)?;
        let Some(img_src) = first_img_src(&xhtml) else {
            continue; // 画像の無いページ（扉・目次等）はページ番号に含めない
        };
        let img_path = resolve_zip_path(&parent_dir(&full), &img_src);
        img_bytes.push(read_entry(&mut archive, &img_path)?);
    }
    let decoded: Vec<Option<DynamicImage>> = img_bytes
        .par_iter()
        .map(|bytes| image::load_from_memory(bytes).ok())
        .collect();
    for (bytes, img) in img_bytes.into_iter().zip(decoded) {
        if let Some(img) = img {
            book.add_page_with_bytes(img, bytes);
        }
    }

    if book.page_count() == 0 {
        return Err(LoadError::Parse(
            "EPUB からページ画像を取り出せませんでした".to_string(),
        ));
    }
    Ok(book)
}

// ---- zip / XML ヘルパー ----

fn read_entry<R: Read + io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
) -> Result<Vec<u8>, LoadError> {
    let mut entry = archive
        .by_name(name)
        .map_err(|e| LoadError::Zip(format!("{name}: {e}")))?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_entry_str<R: Read + io::Seek>(archive: &mut ZipArchive<R>, name: &str) -> Result<String, LoadError> {
    let bytes = read_entry(archive, name)?;
    String::from_utf8(bytes).map_err(|e| LoadError::Parse(format!("{name}: {e}")))
}

/// container.xml から最初の OPF の full-path を取り出す。
fn parse_container(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(&e) == b"rootfile" {
                    if let Some(full_path) = attr(&e, "full-path") {
                        return Some(full_path);
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

struct ParsedOpf {
    title: Option<String>,
    /// id → (href, media-type)
    manifest: std::collections::HashMap<String, (String, String)>,
    /// 読み順の idref 一覧
    spine: Vec<String>,
}

/// OPF の title / manifest / spine を読み取る。
fn parse_opf(xml: &str) -> Option<ParsedOpf> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut parsed = ParsedOpf {
        title: None,
        manifest: std::collections::HashMap::new(),
        spine: Vec::new(),
    };
    let mut in_metadata = false;
    let mut in_title = false;
    let mut title_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                match local_name(&e) {
                    b"metadata" => in_metadata = true,
                    b"manifest" => {}
                    b"title" if in_metadata => {
                        in_title = true;
                        title_buf.clear();
                    }
                    b"item" => {
                        if let (Some(id), Some(href), Some(media)) =
                            (attr(&e, "id"), attr(&e, "href"), attr(&e, "media-type"))
                        {
                            parsed.manifest.insert(id, (href, media));
                        }
                    }
                    b"itemref" => {
                        if let Some(idref) = attr(&e, "idref") {
                            parsed.spine.push(idref);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                match local_name(&e) {
                    b"metadata" => in_metadata = true,
                    b"item" => {
                        if let (Some(id), Some(href), Some(media)) =
                            (attr(&e, "id"), attr(&e, "href"), attr(&e, "media-type"))
                        {
                            parsed.manifest.insert(id, (href, media));
                        }
                    }
                    b"itemref" => {
                        if let Some(idref) = attr(&e, "idref") {
                            parsed.spine.push(idref);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if in_title {
                    title_buf.push_str(&unescape_text(t.as_ref()));
                }
            }
            Ok(Event::End(e)) => {
                match end_local_name(&e) {
                    b"metadata" => in_metadata = false,
                    b"title" => {
                        if in_title {
                            in_title = false;
                            if parsed.title.is_none() {
                                parsed.title = Some(title_buf.trim().to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }
    Some(parsed)
}

/// XHTML から最初の <img src="..."> を取り出す（src は生の属性値）。
fn first_img_src(xhtml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xhtml);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(&e) == b"img" {
                    return attr(&e, "src");
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

/// タグ名のローカル名（dc:title → title）を返す。
fn local_name<'a>(e: &'a quick_xml::events::BytesStart<'a>) -> &'a [u8] {
    e.local_name().into_inner()
}

/// 終端タグ名のローカル名を返す。
fn end_local_name<'a>(e: &'a quick_xml::events::BytesEnd<'a>) -> &'a [u8] {
    e.local_name().into_inner()
}

/// 属性値を取り出す（エンティティ簡易解除つき）。
fn attr(e: &quick_xml::events::BytesStart, target: &str) -> Option<String> {
    for a in e.attributes().with_checks(false).flatten() {
        if a.key.as_ref() == target.as_bytes() {
            return Some(unescape_text(&a.value));
        }
    }
    None
}

/// XML エンティティ 5 種の簡易解除（属性・テキスト共用）。
fn unescape_text(s: &[u8]) -> String {
    let s = String::from_utf8_lossy(s);
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// "/" 区切りの相対パスを base_dir を基準に解決する（.. / . を正規化）。
fn resolve_zip_path(base_dir: &str, href: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in base_dir.split('/').chain(href.split('/')) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            seg => parts.push(seg),
        }
    }
    parts.join("/")
}

/// パス文字列の親ディレクトリ（"/" 区切り）。
fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// 画像ファイルかどうか（拡張子で判定）。
pub fn is_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tif" | "tiff"
            )
        })
}

/// 自然順比較: 連続する数字を桁数→数値で比較する（page10 > page2 になる）。
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    fn take_digits(it: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
        let mut digits = String::new();
        while let Some(&c) = it.peek() {
            if c.is_ascii_digit() {
                digits.push(c);
                it.next();
            } else {
                break;
            }
        }
        digits
    }

    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(da), Some(db)) if da.is_ascii_digit() && db.is_ascii_digit() => {
                let na = take_digits(&mut ia);
                let nb = take_digits(&mut ib);
                let (sa, sb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                match sa.len().cmp(&sb.len()) {
                    Ordering::Equal => match sa.cmp(sb) {
                        Ordering::Equal => {} // "01" vs "1" などは次の文字へ
                        other => return other,
                    },
                    other => return other,
                }
            }
            (Some(ca), Some(cb)) => {
                match ca.cmp(cb) {
                    Ordering::Equal => {}
                    other => return other,
                }
                ia.next();
                ib.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;
    use std::io::Write;

    #[test]
    fn natural_cmp_orders_numbers_by_value() {
        let mut names = vec!["page10.jpg", "page2.jpg", "page1.jpg", "page01.jpg"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["page1.jpg", "page01.jpg", "page2.jpg", "page10.jpg"]);
    }

    #[test]
    fn resolve_path_normalizes_dotdot() {
        assert_eq!(resolve_zip_path("OEBPS/Text", "../Images/p1.jpg"), "OEBPS/Images/p1.jpg");
        assert_eq!(resolve_zip_path("", "Images/p1.jpg"), "Images/p1.jpg");
        assert_eq!(resolve_zip_path("OEBPS", "Text/./p1.xhtml"), "OEBPS/Text/p1.xhtml");
    }

    #[test]
    fn parse_container_finds_opf() {
        let xml = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        assert_eq!(parse_container(xml).as_deref(), Some("OEBPS/content.opf"));
    }

    #[test]
    fn parse_opf_reads_title_manifest_spine() {
        let xml = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>サンプル &amp; 本</dc:title>
    <dc:language>ja</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="p1" href="Text/p1.xhtml" media-type="application/xhtml+xml"/>
    <item id="i1" href="Images/p1.jpg" media-type="image/jpeg"/>
    <item id="p2" href="Text/p2.xhtml" media-type="application/xhtml+xml"/>
    <item id="i2" href="Images/p2.jpg" media-type="image/jpeg"/>
  </manifest>
  <spine page-progression-direction="rtl">
    <itemref idref="p1"/><itemref idref="p2"/>
  </spine>
</package>"#;
        let opf = parse_opf(xml).unwrap();
        assert_eq!(opf.title.as_deref(), Some("サンプル & 本"));
        assert_eq!(opf.spine, vec!["p1".to_string(), "p2".to_string()]);
        assert_eq!(opf.manifest.get("p1").unwrap().0, "Text/p1.xhtml");
        assert_eq!(opf.manifest.get("i1").unwrap().1, "image/jpeg");
    }

    #[test]
    fn first_img_src_finds_relative_src() {
        let xhtml = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>p.1</title></head>
<body style="margin:0"><div style="width:100px;height:200px">
<img src="../Images/p1.webp" alt="p.1" style="width:100%;height:100%"/>
</div></body></html>"#;
        assert_eq!(first_img_src(xhtml).as_deref(), Some("../Images/p1.webp"));
    }

    fn page_img(w: u32, h: u32, color: [u8; 3]) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(w, h, image::Rgb(color)))
    }

    /// 2 ページ分の画像バイト列（PNG エンコード）を返す
    fn png_bytes(w: u32, h: u32, color: [u8; 3]) -> Vec<u8> {
        let mut buf = Vec::new();
        page_img(w, h, color)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn load_cbz_reads_pages_in_natural_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manga.cbz");
        let a = png_bytes(10, 20, [255, 0, 0]);
        let b = png_bytes(20, 30, [0, 255, 0]);
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, bytes) in [("page2.png", &a), ("page1.png", &b)] {
                zw.start_file(name, opts).unwrap();
                zw.write_all(bytes).unwrap();
            }
            zw.finish().unwrap();
        }
        let book = load_cbz(&path).unwrap();
        assert_eq!(book.title(), "manga");
        assert_eq!(book.page_count(), 2);
        // ページ順は自然順（page1 → page2）
        let p1 = book.pages()[0].source_bytes().unwrap();
        assert_eq!(p1, b);
        assert_eq!(book.pages()[1].source_bytes().unwrap(), a);
    }

    #[test]
    fn load_epub_reads_pages_in_spine_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.epub");
        let img1 = png_bytes(10, 20, [255, 0, 0]);
        let img2 = png_bytes(20, 30, [0, 255, 0]);
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            let deflated = zip::write::SimpleFileOptions::default();
            zw.start_file("mimetype", stored).unwrap();
            zw.write_all(b"application/epub+zip").unwrap();
            zw.start_file("META-INF/container.xml", deflated).unwrap();
            zw.write_all(b"<?xml version=\"1.0\"?><container version=\"1.0\" xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\"><rootfiles><rootfile full-path=\"OEBPS/content.opf\" media-type=\"application/oebps-package+xml\"/></rootfiles></container>").unwrap();
            let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="uid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>EPUB テスト</dc:title></metadata>
<manifest>
<item id="p1" href="Text/p1.xhtml" media-type="application/xhtml+xml"/>
<item id="i1" href="Images/p1.png" media-type="image/png"/>
<item id="p2" href="Text/p2.xhtml" media-type="application/xhtml+xml"/>
<item id="i2" href="Images/p2.png" media-type="image/png"/>
<item id="cover" href="Images/cover.png" media-type="image/png"/>
</manifest>
<spine page-progression-direction="rtl">
<itemref idref="p2"/><itemref idref="p1"/><itemref idref="p2"/>
</spine>
</package>"#;
            zw.start_file("OEBPS/content.opf", deflated).unwrap();
            zw.write_all(opf.as_bytes()).unwrap();
            // p1: img src は相対 ../Images/p1.png、p2 は absolute のまま
            let p1 = r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><img src="../Images/p1.png"/></body></html>"#;
            let p2 = r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><img src="../Images/p2.png"/></body></html>"#;
            for (name, content) in [
                ("OEBPS/Text/p1.xhtml", p1),
                ("OEBPS/Text/p2.xhtml", p2),
            ] {
                zw.start_file(name, deflated).unwrap();
                zw.write_all(content.as_bytes()).unwrap();
            }
            for (name, bytes) in [
                ("OEBPS/Images/p1.png", &img1),
                ("OEBPS/Images/p2.png", &img2),
            ] {
                zw.start_file(name, deflated).unwrap();
                zw.write_all(bytes).unwrap();
            }
            zw.finish().unwrap();
        }
        let book = load_epub(&path).unwrap();
        assert_eq!(book.title(), "EPUB テスト");
        // spine 順 = p2 → p1 → p2
        assert_eq!(book.page_count(), 3);
        assert_eq!(book.pages()[0].source_bytes().unwrap(), img2);
        assert_eq!(book.pages()[1].source_bytes().unwrap(), img1);
        assert_eq!(book.pages()[2].source_bytes().unwrap(), img2);
    }

    #[test]
    fn load_book_from_dispatch_dispatches_by_extension() {
        let dir = tempfile::tempdir().unwrap();
        let img = png_bytes(5, 5, [1, 2, 3]);
        let img_path = dir.path().join("p1.png");
        std::fs::write(&img_path, &img).unwrap();
        let book = load_book_from(&img_path).unwrap();
        assert_eq!(book.page_count(), 1);
        assert_eq!(book.pages()[0].source_bytes().unwrap(), img);
    }
}