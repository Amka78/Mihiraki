//! 編集済みページの書き出し（CBZ / EPUB 3 fixed-layout）。
//!
//! 各ページの履歴適用済み画像をレンダリングし、ZIP コンテナに収める。
//! 書き出しは一時ファイルへの書き出し → rename の順で行い、
//! 途中で失敗した場合は出力先に中途半端なファイルを残さない。

use std::{
    fs::File,
    io::{self, ErrorKind, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use image::DynamicImage;
use zip::{
    write::SimpleFileOptions,
    CompressionMethod, ZipWriter,
};

use crate::book::Book;

/// 書き出しコンテナの種類
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    /// 画像を ZIP に並べただけの形式（リーダーがそのまま表示する）
    Cbz,
    /// EPUB 3 fixed-layout（各ページ = 1 XHTML、原寸 viewport）
    Epub,
}

/// ページ画像のエンコード形式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportImageFormat {
    Jpeg,
    Png,
    Webp,
}

impl ExportImageFormat {
    fn ext(self) -> &'static str {
        match self {
            ExportImageFormat::Jpeg => "jpg",
            ExportImageFormat::Png => "png",
            ExportImageFormat::Webp => "webp",
        }
    }

    fn media_type(self) -> &'static str {
        match self {
            ExportImageFormat::Jpeg => "image/jpeg",
            ExportImageFormat::Png => "image/png",
            ExportImageFormat::Webp => "image/webp",
        }
    }
}

/// 書き出しオプション
#[derive(Debug, Clone, Copy)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub image_format: ExportImageFormat,
    /// JPEG 品質 (1..=100)。JPEG 以外では使われない。
    pub jpeg_quality: u8,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Cbz,
            image_format: ExportImageFormat::Jpeg,
            jpeg_quality: 90,
        }
    }
}

/// 書き出し失敗。
#[derive(Debug)]
pub enum ExportError {
    Io(io::Error),
}

impl From<io::Error> for ExportError {
    fn from(e: io::Error) -> Self {
        ExportError::Io(e)
    }
}

impl From<zip::result::ZipError> for ExportError {
    fn from(e: zip::result::ZipError) -> Self {
        match e {
            zip::result::ZipError::Io(io) => ExportError::Io(io),
            other => ExportError::Io(io::Error::new(ErrorKind::Other, other.to_string())),
        }
    }
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportError::Io(e) => write!(f, "IO エラー: {e}"),
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ExportError::Io(e) => Some(e),
        }
    }
}

/// 全ページを履歴適用済みの画像として out_path へ書き出す。
/// 既存ファイルは上書きする。成功時は Ok(())、失敗時は出力先に何も残さない。
pub fn export_book(
    book: &mut Book,
    options: &ExportOptions,
    out_path: &Path,
) -> Result<(), ExportError> {
    let mut tmp_name = out_path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = Path::new(&tmp_name).to_path_buf();

    let result = (|| -> Result<(), ExportError> {
        let file = File::create(&tmp_path)?;
        match options.format {
            ExportFormat::Cbz => write_cbz(book, options, file),
            ExportFormat::Epub => write_epub(book, options, file),
        }
    })();

    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    // Windows の fs::rename は既存ファイルを上書きしないため先に削除する
    if out_path.exists() {
        std::fs::remove_file(out_path)?;
    }
    std::fs::rename(&tmp_path, out_path)?;
    Ok(())
}

// ---- CBZ ----

fn write_cbz(
    book: &mut Book,
    options: &ExportOptions,
    file: File,
) -> Result<(), ExportError> {
    let ids: Vec<_> = book.pages().iter().map(|p| p.id()).collect();
    let mut zw = ZipWriter::new(file);
    let entry_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let pad = page_name_pad(ids.len());
    for (i, id) in ids.iter().enumerate() {
        let img = book.render_page(*id).ok_or_else(|| {
            io::Error::new(ErrorKind::NotFound, format!("ページ {i} の描画に失敗"))
        })?;
        let bytes = encode_image(img, options);
        let name = format!(
            "page{:0width$}.{}",
            i + 1,
            options.image_format.ext(),
            width = pad
        );
        zw.start_file(name, entry_opts)?;
        zw.write_all(&bytes)?;
    }
    zw.finish()?;
    Ok(())
}

// ---- EPUB 3 fixed-layout ----

const MIMETYPE: &str = "application/epub+zip";

const CONTAINER_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>
"#;

fn write_epub(
    book: &mut Book,
    options: &ExportOptions,
    file: File,
) -> Result<(), ExportError> {
    let count = book.page_count();
    let pad = page_name_pad(count);
    let image_ext = options.image_format.ext();
    let media_type = options.image_format.media_type();
    let ids: Vec<_> = book.pages().iter().map(|p| p.id()).collect();

    // ページごとの原寸（viewport と manifest に必要）。render キャッシュが効くため 2 巡目は軽い。
    let mut dims = Vec::with_capacity(count);
    for id in ids.iter() {
        let (w, h) = book
            .render_page(*id)
            .map(|img| (img.width(), img.height()))
            .unwrap_or((1, 1));
        dims.push((w, h));
    }

    let title = book.title();
    let uuid = make_uuid(title, count);
    let modified = iso8601_utc_modified();

    let mut zw = ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default(); // Deflated が既定

    // mimetype は EPUB の仕様上、必ず先頭・無圧縮
    zw.start_file("mimetype", stored)?;
    zw.write_all(MIMETYPE.as_bytes())?;

    zw.start_file("META-INF/container.xml", deflated)?;
    zw.write_all(CONTAINER_XML.as_bytes())?;

    zw.start_file("OEBPS/content.opf", deflated)?;
    zw.write_all(
        content_opf(title, &uuid, &modified, count, media_type, image_ext, pad).as_bytes(),
    )?;

    zw.start_file("OEBPS/nav.xhtml", deflated)?;
    zw.write_all(nav_xhtml(title, count, pad).as_bytes())?;

    for (i, id) in ids.iter().enumerate() {
        let n = i + 1;
        let (w, h) = dims[i];
        let page_name = format!("page{:0width$}", n, width = pad);
        zw.start_file(format!("OEBPS/pages/{page_name}.xhtml"), deflated)?;
        zw.write_all(page_xhtml(n, w, h, image_ext, page_name.as_str()).as_bytes())?;

        let img = book.render_page(*id).ok_or_else(|| {
            io::Error::new(ErrorKind::NotFound, format!("ページ {n} の描画に失敗"))
        })?;
        let bytes = encode_image(img, options);
        zw.start_file(format!("OEBPS/images/{page_name}.{image_ext}"), deflated)?;
        zw.write_all(&bytes)?;
    }
    zw.finish()?;
    Ok(())
}

/// content.opf（OPF 2.0 互換の書き方はせず EPUB 3 の package 文書）
fn content_opf(
    title: &str,
    uuid: &str,
    modified: &str,
    count: usize,
    media_type: &str,
    image_ext: &str,
    pad: usize,
) -> String {
    let mut manifest = String::new();
    let mut spine = String::new();
    manifest.push_str(
        "    <item id=\"nav\" href=\"nav.xhtml\" media-type=\"application/xhtml+xml\" properties=\"nav\"/>\n",
    );
    for n in 1..=count {
        let page_name = format!("page{:0width$}", n, width = pad);
        manifest.push_str(&format!(
            "    <item id=\"{page_name}\" href=\"pages/{page_name}.xhtml\" media-type=\"application/xhtml+xml\"/>\n"
        ));
        manifest.push_str(&format!(
            "    <item id=\"img{n}\" href=\"images/{page_name}.{image_ext}\" media-type=\"{media_type}\"/>\n"
        ));
        spine.push_str(&format!("    <itemref idref=\"{page_name}\"/>\n"));
    }
    // スキャン本は右綴じ（ページを右から左へ進める）
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<package xmlns=\"http://www.idpf.org/2007/opf\" version=\"3.0\" unique-identifier=\"pub-id\" xml:lang=\"ja\">\n\
  <metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\n\
    <dc:identifier id=\"pub-id\">urn:uuid:{uuid}</dc:identifier>\n\
    <dc:title>{title_esc}</dc:title>\n\
    <dc:language>ja</dc:language>\n\
    <meta property=\"dcterms:modified\">{modified}</meta>\n\
    <meta property=\"rendition:layout\">pre-paginated</meta>\n\
    <meta property=\"rendition:orientation\">auto</meta>\n\
  </metadata>\n\
  <manifest>\n{manifest}  </manifest>\n\
  <spine page-progression-direction=\"rtl\">\n{spine}  </spine>\n\
</package>\n",
        title_esc = xml_escape(title),
    )
}

/// nav.xhtml（目次 = ページ一覧）
fn nav_xhtml(title: &str, count: usize, pad: usize) -> String {
    let mut items = String::new();
    for n in 1..=count {
        items.push_str(&format!(
            "    <li><a href=\"pages/page{:0width$}.xhtml\">p.{n}</a></li>\n",
            n,
            width = pad
        ));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE html>\n\
<html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:epub=\"http://www.idpf.org/2007/ops\" xml:lang=\"ja\">\n\
<head><title>{title_esc}</title></head>\n\
<body>\n\
  <nav epub:type=\"toc\">\n\
    <h1>目次</h1>\n\
    <ol>\n{items}  </ol>\n\
  </nav>\n\
</body>\n\
</html>\n",
        title_esc = xml_escape(title),
    )
}

/// ページ XHTML。fixed-layout のため画像の原寸を viewport に指定し、
/// 余白ゼロの div に全幅・全高で貼る。
fn page_xhtml(n: usize, w: u32, h: u32, image_ext: &str, page_name: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE html>\n\
<html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:epub=\"http://www.idpf.org/2007/ops\" xml:lang=\"ja\">\n\
<head>\n\
  <title>p.{n}</title>\n\
  <meta charset=\"utf-8\"/>\n\
  <meta name=\"viewport\" content=\"width={w},height={h}\"/>\n\
</head>\n\
<body style=\"margin:0;padding:0\">\n\
  <div style=\"width:{w}px;height:{h}px\">\n\
    <img src=\"../images/{page_name}.{image_ext}\" alt=\"p.{n}\" style=\"width:100%;height:100%\"/>\n\
  </div>\n\
</body>\n\
</html>\n",
    )
}

// ---- 共通 ----

/// ページ番号のゼロ埋め幅（最低 4 桁）
fn page_name_pad(count: usize) -> usize {
    count.max(1).to_string().len().max(4)
}

/// ページ画像を指定形式のバイト列へエンコードする。JPEG は品質指定。
fn encode_image(img: &DynamicImage, options: &ExportOptions) -> Vec<u8> {
    let mut buf = Vec::new();
    match options.image_format {
        ExportImageFormat::Jpeg => {
            // JPEG はアルファ非対応のため RGB に統一してからエンコードする
            let rgb = img.to_rgb8();
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut buf,
                options.jpeg_quality,
            );
            enc.encode_image(&DynamicImage::ImageRgb8(rgb))
                .expect("in-memory jpeg encode cannot fail");
        }
        ExportImageFormat::Png => {
            img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .expect("in-memory png encode cannot fail");
        }
        ExportImageFormat::Webp => {
            img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::WebP)
                .expect("in-memory webp encode cannot fail");
        }
    }
    buf
}

/// XML 属性・テキスト用のエスケープ
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// EPUB の dc:identifier 用 UUID（128 ビットを 2 つのハッシュから合成。RFC 4122 準拠はしない）。
fn make_uuid(title: &str, count: usize) -> String {
    use std::hash::{Hash, Hasher};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let part = |salt: u8| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        salt.hash(&mut h);
        title.hash(&mut h);
        count.hash(&mut h);
        nanos.hash(&mut h);
        h.finish()
    };
    let (a, b) = (part(1), part(2));
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        (a >> 32) as u32,
        (a >> 16) as u16 & 0xffff,
        a as u16,
        (b >> 48) as u16,
        b & 0xffff_ffff_ffff
    )
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// dcterms:modified 用の ISO 8601 UTC 文字列。
fn iso8601_utc_modified() -> String {
    let secs = now_unix_secs();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// ユリウス通日から (年, 月, 日) へ（Howard Hinnant の civil_from_days アルゴリズム）
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    use image::{Rgb, RgbImage};
    use zip::ZipArchive;

    fn page_img(w: u32, h: u32, color: [u8; 3]) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, Rgb(color)))
    }

    /// 2 ページの本を temp ディレクトリに書き出して、zip を開いて検証する関数
    fn export_and_open(
        format: ExportFormat,
        image_format: ExportImageFormat,
    ) -> (tempfile::TempDir, ZipArchive<std::fs::File>, Vec<String>) {
        let mut book = Book::new("テスト本");
        book.add_page(page_img(20, 30, [255, 0, 0]));
        book.add_page(page_img(10, 40, [0, 255, 0]));
        let options = ExportOptions {
            format,
            image_format,
            ..ExportOptions::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let ext = match format {
            ExportFormat::Cbz => "cbz",
            ExportFormat::Epub => "epub",
        };
        let out = dir.path().join(format!("book.{ext}"));
        export_book(&mut book, &options, &out).unwrap();
        let file = std::fs::File::open(&out).unwrap();
        let archive = ZipArchive::new(file).unwrap();
        let names: Vec<String> = archive.file_names().map(|s| s.to_string()).collect();
        (dir, archive, names)
    }

    #[test]
    fn cbz_contains_numbered_pages() {
        let (_dir, mut archive, names) =
            export_and_open(ExportFormat::Cbz, ExportImageFormat::Jpeg);
        assert_eq!(names, vec!["page0001.jpg", "page0002.jpg"]);
        // 1 ページ目をデコードすると原寸が得られる
        let mut bytes = Vec::new();
        archive.by_name("page0001.jpg").unwrap().read_to_end(&mut bytes).unwrap();
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (20, 30));
    }

    #[test]
    fn cbz_pages_decode_to_expected_size() {
        for fmt in [
            ExportImageFormat::Jpeg,
            ExportImageFormat::Png,
            ExportImageFormat::Webp,
        ] {
            let (_dir, mut archive, _) = export_and_open(ExportFormat::Cbz, fmt);
            let ext = fmt.ext();
            let mut bytes = Vec::new();
            archive.by_name(&format!("page0002.{ext}")).unwrap().read_to_end(&mut bytes).unwrap();
            let img = image::load_from_memory(&bytes).unwrap();
            assert_eq!((img.width(), img.height()), (10, 40), "{fmt:?} で原寸が保たれる");
        }
    }

    #[test]
    fn epub_has_required_layout() {
        let (_dir, mut archive, names) =
            export_and_open(ExportFormat::Epub, ExportImageFormat::Jpeg);

        // mimetype が先頭・無圧縮・指定内容
        let mut first = archive.by_index(0).unwrap();
        assert_eq!(first.name(), "mimetype");
        assert_eq!(first.compression(), CompressionMethod::Stored);
        let mut mimetype = String::new();
        first.read_to_string(&mut mimetype).unwrap();
        assert_eq!(mimetype, "application/epub+zip");

        assert!(names.contains(&"META-INF/container.xml".to_string()));
        assert!(names.contains(&"OEBPS/content.opf".to_string()));
        assert!(names.contains(&"OEBPS/nav.xhtml".to_string()));
        assert!(names.contains(&"OEBPS/pages/page0001.xhtml".to_string()));
        assert!(names.contains(&"OEBPS/pages/page0002.xhtml".to_string()));
        assert!(names.contains(&"OEBPS/images/page0001.jpg".to_string()));
        assert!(names.contains(&"OEBPS/images/page0002.jpg".to_string()));
    }

    #[test]
    fn epub_opf_lists_manifest_and_spine_in_order() {
        let (_dir, mut archive, _) =
            export_and_open(ExportFormat::Epub, ExportImageFormat::Png);
        let mut opf = String::new();
        archive.by_name("OEBPS/content.opf").unwrap().read_to_string(&mut opf).unwrap();

        assert!(opf.contains("<dc:title>テスト本</dc:title>"));
        assert!(opf.contains("<dc:language>ja</dc:language>"));
        assert!(opf.contains("urn:uuid:"));
        assert!(opf.contains("pre-paginated"));
        assert!(opf.contains("page-progression-direction=\"rtl\""));
        // manifest と spine のページ順
        let manifest_pos = opf.find("<manifest>").unwrap();
        let spine_pos = opf.find("<spine").unwrap();
        assert!(opf[manifest_pos..].find("page0001").unwrap() < opf[manifest_pos..].find("page0002").unwrap());
        assert!(opf[spine_pos..].find("page0001").unwrap() < opf[spine_pos..].find("page0002").unwrap());
        // 画像の media-type
        assert!(opf.contains("media-type=\"image/png\""));
        assert!(opf.contains("href=\"images/page0001.png\""));
    }

    #[test]
    fn epub_page_xhtml_has_viewport_and_image_src() {
        let (_dir, mut archive, _) =
            export_and_open(ExportFormat::Epub, ExportImageFormat::Webp);
        let mut page = String::new();
        archive.by_name("OEBPS/pages/page0002.xhtml").unwrap().read_to_string(&mut page).unwrap();
        assert!(page.contains("width=10,height=40"), "2 ページ目の原寸 viewport: {page}");
        assert!(page.contains("src=\"../images/page0002.webp\""));
    }

    #[test]
    fn epub_nav_lists_all_pages() {
        let (_dir, mut archive, _) =
            export_and_open(ExportFormat::Epub, ExportImageFormat::Jpeg);
        let mut nav = String::new();
        archive.by_name("OEBPS/nav.xhtml").unwrap().read_to_string(&mut nav).unwrap();
        assert!(nav.contains("pages/page0001.xhtml"));
        assert!(nav.contains("pages/page0002.xhtml"));
        assert!(nav.contains("p.2"));
    }

    #[test]
    fn title_special_chars_are_escaped() {
        let mut book = Book::new("A&B <本> \"x\"");
        book.add_page(page_img(5, 5, [0, 0, 0]));
        let options = ExportOptions {
            format: ExportFormat::Epub,
            ..ExportOptions::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("book.epub");
        export_book(&mut book, &options, &out).unwrap();
        let file = std::fs::File::open(&out).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        let mut opf = String::new();
        archive.by_name("OEBPS/content.opf").unwrap().read_to_string(&mut opf).unwrap();
        assert!(opf.contains("<dc:title>A&amp;B &lt;本&gt; &quot;x&quot;</dc:title>"));
    }

    #[test]
    fn export_overwrites_existing_file() {
        let mut book = Book::new("t");
        book.add_page(page_img(5, 5, [1, 2, 3]));
        let options = ExportOptions::default();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("book.cbz");
        std::fs::write(&out, b"old content").unwrap();
        export_book(&mut book, &options, &out).unwrap();
        let file = std::fs::File::open(&out).unwrap();
        let archive = ZipArchive::new(file).unwrap();
        assert_eq!(archive.len(), 1);
    }

    #[test]
    fn export_failure_leaves_no_output() {
        let mut book = Book::new("t");
        book.add_page(page_img(5, 5, [1, 2, 3]));
        let options = ExportOptions::default();
        let out = Path::new("/nonexistent-dir-xyz/sub/book.cbz");
        assert!(export_book(&mut book, &options, out).is_err());
        assert!(!out.exists());
    }

    #[test]
    fn page_name_pad_grows_with_page_count() {
        assert_eq!(page_name_pad(2), 4);
        assert_eq!(page_name_pad(999), 4);
        assert_eq!(page_name_pad(10_000), 5);
    }

    #[test]
    fn xml_escape_covers_special_chars() {
        assert_eq!(
            xml_escape("a<b>&c\"d'e"),
            "a&lt;b&gt;&amp;c&quot;d&apos;e"
        );
    }

    #[test]
    fn civil_from_days_known_dates() {
        // 1970-01-01, 2000-01-01, 2026-12-05
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(10_957), (2000, 1, 1));
        // 1970..2025 の 56 年（うちうるう年 14）→ 20454 日、+2026 年の 1/1〜11/30 の 334 日
        // → 20788 が 2026-11-30 で、2026-12-05 は 20792
        assert_eq!(civil_from_days(20_792), (2026, 12, 5));
    }
}