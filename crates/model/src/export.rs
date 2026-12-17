//! 編集済みページの書き出し（CBZ / EPUB 3 fixed-layout）。
//!
//! 各ページの履歴適用済み画像をレンダリングし、ZIP コンテナに収める。
//! 書き出しは一時ファイルへの書き出し → rename の順で行い、
//! 途中で失敗した場合は出力先に中途半端なファイルを残さない。
//!
//! UI をブロックしないためのバックグラウンド書き出しは、
//! [`Book::export_snapshot`]（元バイト列 + 編集履歴の軽量スナップショット）を取ってから
//! [`export_book_snapshot`] を別スレッドで呼ぶ。

use std::{
    fs::File,
    io::{self, ErrorKind, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use rayon::prelude::*;
use image::DynamicImage;
use crate::book::PageId;
use zip::{
    write::SimpleFileOptions,
    CompressionMethod, ZipWriter,
};

use crate::book::Book;
use crate::history::EditHistory;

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

/// PNG の圧縮レベル（可逆圧縮なので品質の概念はなく、速度/サイズのトレードオフ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PngLevel {
    /// 高速（既定。画質は変わらずファイルサイズは大きめ）
    #[default]
    Fast,
    /// 標準
    Standard,
    /// 最高圧縮（エンコードは遅いが少し小さくなる）
    Best,
}

impl PngLevel {
    pub fn label(self) -> &'static str {
        match self {
            PngLevel::Fast => "高速",
            PngLevel::Standard => "標準",
            PngLevel::Best => "最高",
        }
    }

    fn compression_type(self) -> image::codecs::png::CompressionType {
        match self {
            PngLevel::Fast => image::codecs::png::CompressionType::Fast,
            PngLevel::Standard => image::codecs::png::CompressionType::Default,
            PngLevel::Best => image::codecs::png::CompressionType::Best,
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
    /// PNG 圧縮レベル。PNG 以外では使われない。
    pub png_level: PngLevel,
    /// WebP 品質 (1..=100・非可逆 VP8)。WebP 以外では使われない。
    pub webp_quality: u8,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Cbz,
            image_format: ExportImageFormat::Jpeg,
            jpeg_quality: 90,
            png_level: PngLevel::default(),
            webp_quality: 90,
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

/// 書き出し用のページスナップショット。
///
/// 元バイト列（デコード前）+ 編集履歴だけを保持する軽量な複製で、
/// UI スレッドで安価に作れる（デコードした画像データはコピーしない）。
#[derive(Clone)]
pub struct PageSnapshot {
    bytes: Vec<u8>,
    history: EditHistory,
}

/// 書き出し用の本スナップショット（タイトル + ページ列）。
#[derive(Clone)]
pub struct BookSnapshot {
    title: String,
    pages: Vec<PageSnapshot>,
}

impl BookSnapshot {
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }
}

impl Book {
    /// 書き出し用のスナップショットを取る（バックグラウンドスレッドへの受け渡し用）。
    ///
    /// 読み込み元バイト列を保持するページはそれをそのまま使い（無劣化）、
    /// 保持しないページ（プログラム生成）は PNG へエンコードして埋める
    /// （`.miho` 保存と同じフォールバック。PNG は無劣化）。
    pub fn export_snapshot(&self) -> BookSnapshot {
        BookSnapshot {
            title: self.title().to_string(),
            pages: self
                .pages()
                .iter()
                .map(|page| PageSnapshot {
                    bytes: match page.source_bytes() {
                        Some(bytes) => bytes.to_vec(),
                        None => {
                            let mut buf = Vec::new();
                            page.source()
                                .write_to(&mut io::Cursor::new(&mut buf), image::ImageFormat::Png)
                                .expect("in-memory png encode cannot fail");
                            buf
                        }
                    },
                    history: page.history().clone(),
                })
                .collect(),
        }
    }
}

/// 並列処理のチャンク単位 = 論理コア数 × CHUNK_PER_CORE。1 チャンク分の計算が終わる
/// たびに進捗を報告する（`&mut dyn FnMut` はスレッドを跨げないため、並列計算と
/// 進捗報告は同一スレッド内でチャンク単位に切り替える）。
const CHUNK_PER_CORE: usize = 4;

/// スナップショットの 1 ページをデコードし、履歴を適用した画像を返す。
/// ページごとに独立した純計算なので、並列（rayon）の処理単位に使える。
fn render_snapshot_page(page: &PageSnapshot) -> Result<DynamicImage, ExportError> {
    let mut img = image::load_from_memory(&page.bytes).map_err(|e| {
        ExportError::Io(io::Error::new(
            ErrorKind::InvalidData,
            format!("ページ画像の復元に失敗: {e}"),
        ))
    })?;
    for op in page.history.applied() {
        op.apply(&mut img);
    }
    Ok(img)
}

/// スナップショットの全ページを並列に「デコード → 履歴適用 → エンコード」し、
/// ページ順どおりのバイト列を返す。エンコードは CPU バウンドのため、
/// コア数が多いほど書き出しが速くなる（進捗はチャンク単位で報告）。
fn render_encode_all(
    snapshot: &BookSnapshot,
    options: &ExportOptions,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Vec<Vec<u8>>, ExportError> {
    let count = snapshot.pages.len();
    let chunk = chunk_size();
    let mut out = Vec::with_capacity(count);
    let mut done = 0usize;
    for slice in snapshot.pages.chunks(chunk) {
        let batch: Result<Vec<Vec<u8>>, ExportError> = slice
            .par_iter()
            .map(|page| {
                let img = render_snapshot_page(page)?;
                Ok(encode_image(&img, options))
            })
            .collect();
        let batch = batch?;
        done += batch.len();
        out.extend(batch);
        progress(done, count);
    }
    Ok(out)
}

/// EPUB 用: 全ページを並列にレンダリングし、(寸法, エンコード済みバイト列) を返す。
/// 寸法と画像バイト列を 1 パスで得る（デコードは 1 ページ 1 回）。
fn render_encode_with_dims(
    snapshot: &BookSnapshot,
    options: &ExportOptions,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Vec<((u32, u32), Vec<u8>)>, ExportError> {
    let count = snapshot.pages.len();
    let chunk = chunk_size();
    let mut out = Vec::with_capacity(count);
    let mut done = 0usize;
    for slice in snapshot.pages.chunks(chunk) {
        let batch: Result<Vec<((u32, u32), Vec<u8>)>, ExportError> = slice
            .par_iter()
            .map(|page| {
                let img = render_snapshot_page(page)?;
                let dims = (img.width(), img.height());
                let bytes = encode_image(&img, options);
                Ok((dims, bytes))
            })
            .collect();
        let batch = batch?;
        done += batch.len();
        out.extend(batch);
        progress(done, count);
    }
    Ok(out)
}

/// 並列チャンクのサイズ（論理コア数 × 4、最低 1）。
fn chunk_size() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().saturating_mul(CHUNK_PER_CORE))
        .unwrap_or(1)
        .max(1)
}

/// 凍結（履歴焼き込み）の計算結果 1 ページ分。
pub struct FreezeResult {
    /// スナップショット内の位置（= `Book::pages()` の index）
    pub index: usize,
    /// 焼き込み結果の画像。ページの source にそのまま使う。
    pub source: DynamicImage,
    /// 元形式で再エンコードしたバイト列。source_bytes に使う。
    pub bytes: Vec<u8>,
}

/// 対象ページの履歴を焼き込む計算。バックグラウンドスレッドで呼ぶ。
///
/// ページごとに「元バイト列をデコード → 適用中の履歴を適用 → 元形式で再エンコード」し、
/// 結果を返す。適用中の履歴が無いページはスキップ（結果に含めない）。
/// ページは互いに独立なので rayon で並列に計算する（進捗はチャンク単位で報告）。
/// `progress(done, total)` の total は焼き込み対象ページ数。
pub fn compute_freeze(
    snapshot: &BookSnapshot,
    targets: &[usize],
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Vec<FreezeResult>, ExportError> {
    // 焼き込み対象（履歴が空でないページ）の index 列に絞る
    let indices: Vec<usize> = snapshot
        .pages
        .iter()
        .enumerate()
        .filter(|(i, snap)| targets.contains(i) && !snap.history.applied().is_empty())
        .map(|(i, _)| i)
        .collect();
    let total = indices.len();
    let chunk = chunk_size();
    let mut results = Vec::with_capacity(total);
    let mut done = 0usize;
    for slice in indices.chunks(chunk) {
        let batch: Result<Vec<FreezeResult>, ExportError> = slice
            .par_iter()
            .map(|&i| {
                let snap = &snapshot.pages[i];
                let img = render_snapshot_page(snap)?;
                let options = ExportOptions {
                    format: ExportFormat::Cbz,
                    image_format: freeze_image_format(&snap.bytes),
                    ..ExportOptions::default()
                };
                let bytes = encode_image(&img, &options);
                Ok(FreezeResult {
                    index: i,
                    source: img,
                    bytes,
                })
            })
            .collect();
        let batch = batch?;
        done += batch.len();
        results.extend(batch);
        progress(done, total);
    }
    Ok(results)
}

/// 単ページ凍結（右クリック コンテキストメニュー用・同期）。現在の編集結果を
/// 元バイト列と同じ形式（判定不可は PNG）で再エンコードし、`freeze_with` で source を
/// 焼き込み履歴を空にする。履歴が空・ページが無い・凍結済みは false。
/// 1 ページだけなのでレンダリング + エンコードを同期で行う（一括は compute_freeze）。
pub fn freeze_page_now(book: &mut Book, id: PageId) -> bool {
    let Some(img) = book.render_page(id).cloned() else {
        return false;
    };
    let bytes = book
        .page(id)
        .and_then(|p| p.source_bytes())
        .map(|b| freeze_image_format(b))
        .unwrap_or(ExportImageFormat::Png);
    let bytes = encode_image(
        &img,
        &ExportOptions {
            format: ExportFormat::Cbz,
            image_format: bytes,
            ..ExportOptions::default()
        },
    );
    book.page_mut(id)
        .map(|p| p.freeze_with(img, Some(bytes)))
        .unwrap_or(false)
}

/// 凍結結果の再エンコード形式。元バイト列と同じ形式を使い、
/// 判定できない場合（と PNG 以外の可逆でない形式）は PNG にフォールバックする。
fn freeze_image_format(bytes: &[u8]) -> ExportImageFormat {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::Jpeg) => ExportImageFormat::Jpeg,
        Ok(image::ImageFormat::WebP) => ExportImageFormat::Webp,
        _ => ExportImageFormat::Png,
    }
}

/// 縦位置整列: スナップショットの対象ページから正規化矩形内の水平線を検出し、
/// 基準縦位置 ref_y（正規化 0..1）との差 dy を求めるバックグラウンド計算。
///
/// 直線が検出できてかつ 0.5px 以上のシフトが必要なページだけ (index, dy) を返す
/// （検出できない・すでに揃っている・デコード失敗のページは結果に含めない）。
/// ページは互いに独立なので rayon で並列に計算する（進捗はチャンク単位で報告）。
/// `progress(done, total)` の total は対象ページ数。
/// 縦位置整列の一括適用: 対象ページそれぞれで基準線（x0..x1 の横範囲 + ref_y 近傍の帯）を
/// 検出し、基準線との差 dy を返す。すでに揃っている（0.5px 未満）ページは含めない。
/// 縦位置の探索は [`crate::deskew::estimate_horiz_line_y_near`]（ref_y ± 10% の帯・最寄りの線）を
/// 使うため、ページ間の位置ずれが基準ページで指定した矩形の高さを超えていても検出できる。
pub fn compute_align_shifts(
    snapshot: &BookSnapshot,
    targets: &[usize],
    x0: f32,
    x1: f32,
    ref_y: f32,
    progress: &mut dyn FnMut(usize, usize),
) -> Vec<(usize, f32)> {
    let total = targets.len();
    let chunk = chunk_size();
    let mut results = Vec::new();
    let mut done = 0usize;
    for slice in targets.chunks(chunk) {
        let batch: Vec<(usize, f32)> = slice
            .par_iter()
            .filter_map(|&i| {
                let snap = snapshot.pages.get(i)?;
                let img = render_snapshot_page(snap).ok()?;
                let y = crate::deskew::estimate_horiz_line_y_near(&img, x0, x1, ref_y)?;
                let dy = ref_y - y;
                if (dy * img.height() as f32).abs() < 0.5 {
                    return None;
                }
                Some((i, dy))
            })
            .collect();
        done += slice.len();
        results.extend(batch);
        progress(done, total);
    }
    results
}

/// 湾曲補正の一括適用: 対象ページそれぞれで基準矩形（x0..x1）・ref_y 近傍の帯から
/// 線の曲線を検出し、「そのページの線を水平な一直線にする」列ごとのシフト
/// （dy = 各列の検出高さ - 平均高さ、正規化・列の長さは CURVE_SAMPLES）を返す。
/// 曲線を検出できたページだけを含める（検出できない・シフト幅 0.5px 未満のページは除く）。
/// 縦位置整列と同じ「スナップショット + rayon チャンク並列 + 進捗報告」方式。
pub fn compute_warp_shifts(
    snapshot: &BookSnapshot,
    targets: &[usize],
    x0: f32,
    x1: f32,
    ref_y: f32,
    progress: &mut dyn FnMut(usize, usize),
) -> Vec<(usize, Vec<f32>)> {
    let total = targets.len();
    let chunk = chunk_size();
    let mut results = Vec::new();
    let mut done = 0usize;
    for slice in targets.chunks(chunk) {
        let batch: Vec<(usize, Vec<f32>)> = slice
            .par_iter()
            .filter_map(|&i| {
                let snap = snapshot.pages.get(i)?;
                let img = render_snapshot_page(snap).ok()?;
                let (y0b, y1b) = (
                    (ref_y - crate::deskew::ALIGN_SEARCH_BAND).max(0.0),
                    (ref_y + crate::deskew::ALIGN_SEARCH_BAND).min(1.0),
                );
                let ys = crate::deskew::estimate_line_curve(&img, x0, y0b, x1, y1b)?;
                let h = img.height() as f32;
                let mean = ys.iter().sum::<f32>() / ys.len() as f32;
                // 各列: 平均高さへ揃えるシフト。0.5px 未満はすでに水平なので含めない
                let dy: Vec<f32> = ys.iter().map(|y| mean - y).collect();
                if dy.iter().map(|d| d.abs()).fold(0.0f32, f32::max) * h < 0.5 {
                    return None;
                }
                Some((i, dy))
            })
            .collect();
        done += slice.len();
        results.extend(batch);
        progress(done, total);
    }
    results
}

/// 全ページを履歴適用済みの画像として out_path へ書き出す。
/// 既存ファイルは上書きする。成功時は Ok(())、失敗時は出力先に何も残さない。
pub fn export_book(
    book: &mut Book,
    options: &ExportOptions,
    out_path: &Path,
) -> Result<(), ExportError> {
    export_book_progress(book, options, out_path, &mut |_, _| {})
}

/// 進捗コールバック付きの書き出し。`progress(done, total)` はページ単位で
/// 進捗が変わるたびに呼ばれる（total は形式ごとの作業ステップ数）。
pub fn export_book_progress(
    book: &mut Book,
    options: &ExportOptions,
    out_path: &Path,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<(), ExportError> {
    export_book_snapshot(&book.export_snapshot(), options, out_path, progress)
}

/// スナップショットを書き出す（バックグラウンドスレッド用の本体）。
///
/// スナップショット（元バイト列 + 編集履歴）から直接レンダリングするため、
/// 元の本とは独立に動く（書き出し中も UI 側で元の本を編集・保存しても影響しない）。
/// ページのデコード・エンコードは rayon で並列実行する。
pub fn export_book_snapshot(
    snapshot: &BookSnapshot,
    options: &ExportOptions,
    out_path: &Path,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<(), ExportError> {
    let mut tmp_name = out_path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = Path::new(&tmp_name).to_path_buf();

    let result = (|| -> Result<(), ExportError> {
        let file = File::create(&tmp_path)?;
        match options.format {
            ExportFormat::Cbz => write_cbz(snapshot, options, file, progress),
            ExportFormat::Epub => write_epub(snapshot, options, file, progress),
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

/// 書き出しサイズの見積り（全ページを指定オプションで実際にエンコードして合計バイト数を測る）。
///
/// 書き出し本体と同じレンダリング → エンコードを行うため誤差はほぼ無い（ZIP ヘッダ等の
/// コンテナ分は含まない。CBZ/EPUB とも画像は既にエンコード済みなためコンテナの差分は小さく、
/// エンコードバイト合計が実使用サイズの支配項になる）。CPU バウンドなので並列チャンクで実行し、
/// 進捗はチャンク単位で報告する（`progress(done, total)`、total はページ数）。
pub fn estimate_export_size(
    snapshot: &BookSnapshot,
    options: &ExportOptions,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<usize, ExportError> {
    let encoded = render_encode_all(snapshot, options, progress)?;
    Ok(encoded.iter().map(|b| b.len()).sum())
}

/// 書き出し実行部（CBZ）。ページの「デコード → 履歴適用 → エンコード」は並列で行い、
/// ZIP ヘッダ（順序が意味を持つ）のみ直列で書き出す。
fn write_cbz(
    snapshot: &BookSnapshot,
    options: &ExportOptions,
    file: File,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<(), ExportError> {
    let count = snapshot.pages.len();
    let encoded = render_encode_all(snapshot, options, progress)?;
    let mut zw = ZipWriter::new(file);
    let entry_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let pad = page_name_pad(count);
    for (i, bytes) in encoded.into_iter().enumerate() {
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
    snapshot: &BookSnapshot,
    options: &ExportOptions,
    file: File,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<(), ExportError> {
    let count = snapshot.pages.len();
    let pad = page_name_pad(count);
    let image_ext = options.image_format.ext();
    let media_type = options.image_format.media_type();
    // 全ページを並列にレンダリングし、寸法 + エンコード済みバイト列を 1 パスで得る
    let arts = render_encode_with_dims(snapshot, options, progress)?;

    let title = snapshot.title.clone();
    let uuid = make_uuid(&title, count);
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
        content_opf(&title, &uuid, &modified, count, media_type, image_ext, pad).as_bytes(),
    )?;

    zw.start_file("OEBPS/nav.xhtml", deflated)?;
    zw.write_all(nav_xhtml(&title, count, pad).as_bytes())?;

    for (i, ((w, h), bytes)) in arts.into_iter().enumerate() {
        let n = i + 1;
        let page_name = format!("page{:0width$}", n, width = pad);
        zw.start_file(format!("OEBPS/pages/{page_name}.xhtml"), deflated)?;
        zw.write_all(page_xhtml(n, w, h, image_ext, page_name.as_str()).as_bytes())?;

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

/// ページ画像を指定形式のバイト列へエンコードする。
/// JPEG/WebP は品質 (1..=100)・PNG は圧縮レベル。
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
            // PNG は可逆圧縮なので品質を持たず、圧縮レベル（速度/サイズのトレードオフ）を指定する
            let enc = image::codecs::png::PngEncoder::new_with_quality(
                &mut buf,
                options.png_level.compression_type(),
                image::codecs::png::FilterType::Adaptive,
            );
            img.write_with_encoder(enc)
                .expect("in-memory png encode cannot fail");
        }
        ExportImageFormat::Webp => {
            // image crate の WebP エンコーダは lossless (VP8L) 固定のため、libwebp
            // バインディング（webp crate）で非可逆 VP8 エンコードする。品質 1..=100 で
            // サイズと画質のバランスを取る（高品質ほど綺麗で大きい）。
            // webp crate の from_image は RGB8/RGBA8 のみ対応で、グレースケール
            // （Luma8/LumaA8）や 16bit 画像は Err("Unimplemented") を返すため、
            // JPEG と同様にアルファ有無で RGB/RGBA へ変換してからエンコードする。
            let webp_out = if img.color().has_alpha() {
                let rgba = img.to_rgba8();
                let encoder = webp::Encoder::from_rgba(rgba.as_ref(), rgba.width(), rgba.height());
                encoder.encode(options.webp_quality as f32)
            } else {
                let rgb = img.to_rgb8();
                let encoder = webp::Encoder::from_rgb(rgb.as_ref(), rgb.width(), rgb.height());
                encoder.encode(options.webp_quality as f32)
            };
            buf.extend_from_slice(&webp_out);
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

    use crate::ops::EditOp;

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
    fn export_applies_history_after_snapshot_rebuild() {
        // スナップショット経由（export_book = スナップショットを取って再構成）でも
        // 履歴適用済みの画像が書き出されること。
        let mut book = Book::new("t");
        let a = book.add_page(page_img(20, 30, [1, 2, 3]));
        book.apply_op(a, EditOp::Rotate { quarter_turns: 1 });
        let options = ExportOptions {
            format: ExportFormat::Cbz,
            ..ExportOptions::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("book.cbz");
        export_book(&mut book, &options, &out).unwrap();
        let mut archive = ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut bytes = Vec::new();
        archive.by_name("page0001.jpg").unwrap().read_to_end(&mut bytes).unwrap();
        let img = image::load_from_memory(&bytes).unwrap();
        // 90° 回転で寸法が入れ替わる
        assert_eq!((img.width(), img.height()), (30, 20));
    }

    #[test]
    fn export_progress_is_monotonic_and_reaches_total() {
        let mut book = Book::new("t");
        for c in 0..3 {
            book.add_page(page_img(10, 10, [c, c, c]));
        }
        for format in [ExportFormat::Cbz, ExportFormat::Epub] {
            let options = ExportOptions {
                format,
                ..ExportOptions::default()
            };
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("book.out");
            let mut steps = Vec::new();
            export_book_progress(&mut book, &options, &out, &mut |done, total| {
                steps.push((done, total));
            })
            .unwrap();
            // 最終ステップで total == done になり、進捗は単調増加する
            // （どちらの形式も総数 = ページ数。並列エンコードの進捗はチャンク単位で報告）
            let expected_total = 3;
            assert_eq!(steps.last(), Some(&(expected_total, expected_total)), "{format:?}: {steps:?}");
            assert!(
                steps.windows(2).all(|w| w[0].0 <= w[1].0),
                "{format:?} で進捗が単調増加でない: {steps:?}"
            );
        }
    }

    #[test]
    fn compute_freeze_bakes_history_and_skips_empty() {
        let mut book = Book::new("t");
        // 1 枚目: 履歴あり（回転 90°）・JPEG バイト列付き
        let mut jpeg = Vec::new();
        page_img(20, 30, [10, 20, 30])
            .write_to(&mut io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        let a = book.add_page_with_bytes(page_img(20, 30, [10, 20, 30]), jpeg);
        book.apply_op(a, EditOp::Rotate { quarter_turns: 1 });
        // 2 枚目: 履歴なし
        book.add_page(page_img(5, 5, [1, 2, 3]));
        // 3 枚目: 履歴あり・PNG
        let third = book.add_page(page_img(8, 4, [0, 0, 0]));
        book.apply_op(third, EditOp::Deskew { degrees: 0.0, fill: crate::ops::EdgeFill::None });

        let snapshot = book.export_snapshot();
        let mut steps = Vec::new();
        let results = compute_freeze(&snapshot, &[0, 1, 2], &mut |done, total| {
            steps.push((done, total));
        })
        .unwrap();

        // 回転 90° で寸法が入れ替わる（2 枚目は履歴なしなので含まれない）
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].index, 0);
        assert_eq!(
            (results[0].source.width(), results[0].source.height()),
            (30, 20)
        );
        assert_eq!(results[1].index, 2);
        // total は焼き込み対象（履歴あり）ページ数 = 2、最終ステップで done == total
        assert_eq!(steps.last(), Some(&(2, 2)));
        assert!(steps.windows(2).all(|w| w[0].0 <= w[1].0));

        // 再エンコードは元形式（JPEG → JPEG）になる
        assert_eq!(
            image::guess_format(&results[0].bytes).unwrap(),
            image::ImageFormat::Jpeg
        );
    }

    #[test]
    fn compute_freeze_respects_targets() {
        let mut book = Book::new("t");
        let a = book.add_page(page_img(4, 4, [1, 1, 1]));
        book.apply_op(a, EditOp::Rotate { quarter_turns: 2 });
        let b = book.add_page(page_img(4, 4, [2, 2, 2]));
        book.apply_op(b, EditOp::Rotate { quarter_turns: 1 });
        let snapshot = book.export_snapshot();
        // 0 番目だけを対象にする
        let results = compute_freeze(&snapshot, &[0], &mut |_, _| {}).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].index, 0);
    }

    #[test]
    fn compute_align_shifts_detects_and_skips() {
        use imageproc::drawing::draw_line_segment_mut;
        fn page_with_line(y: f32) -> DynamicImage {
            let mut img = RgbImage::from_pixel(500, 360, Rgb([255u8, 255, 255]));
            draw_line_segment_mut(&mut img, (10.0, y), (490.0, y), Rgb([0u8, 0, 0]));
            DynamicImage::ImageRgb8(img)
        }
        let p0 = page_with_line(100.0);
        let ref_y = crate::deskew::estimate_horiz_line_y(&p0, 0.0, 0.0, 1.0, 1.0).unwrap();
        let mut book = Book::new("t");
        book.add_page(p0);
        book.add_page(page_with_line(120.0)); // ref(≈100) から 20px ずれ（ref の ±10% 帯内）
        book.add_page(page_img(500, 360, [255, 255, 255])); // 直線なし
        let snapshot = book.export_snapshot();
        let mut steps = Vec::new();
        let results = compute_align_shifts(
            &snapshot,
            &[0, 1, 2],
            0.0,
            1.0,
            ref_y,
            &mut |done, total| steps.push((done, total)),
        );
        // 0 枚目は基準と一致（dy≈0）、2 枚目は直線なし → 1 枚目だけ残る
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, 1);
        assert!(
            (results[0].1 - (-20.0 / 360.0)).abs() <= 0.01,
            "dy={}",
            results[0].1
        );
        // total は対象ページ数 = 3、最終ステップで done == total
        assert_eq!(steps.last(), Some(&(3, 3)));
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

    /// PNG 圧縮レベル: 各レベルでエンコードでき、内容（画素値）は変わらない。
    /// 最高圧縮の方が高速より小さくなる（同じ画像・可逆圧縮なので）。
    #[test]
    fn png_level_changes_size_but_not_pixels() {
        // ノイズより平坦な画像の方が可逆圧縮の差が出やすいため、大きな単色 + ノイズ帯を使う
        let mut img = RgbImage::new(64, 64);
        for (x, y, p) in img.enumerate_pixels_mut() {
            if x < 48 {
                *p = Rgb([200, 180, 160]);
            } else {
                *p = Rgb([((x * 7) % 256) as u8, ((y * 13) % 256) as u8, 128]);
            }
        }
        let dyn_img = DynamicImage::ImageRgb8(img);
        let mut opts = ExportOptions::default();
        opts.image_format = ExportImageFormat::Png;

        opts.png_level = PngLevel::Fast;
        let fast = encode_image(&dyn_img, &opts);
        opts.png_level = PngLevel::Best;
        let best = encode_image(&dyn_img, &opts);

        // どちらも PNG としてデコードでき、画素が完全一致する（可逆）
        for bytes in [&fast, &best] {
            let dec = image::load_from_memory(bytes).unwrap().to_rgb8();
            assert_eq!(dec, dyn_img.to_rgb8());
        }
        // 平坦部分が大きい場合、Best は Fast 以上に小さくなるか同程度
        assert!(
            best.len() <= fast.len() + 64,
            "best={} fast={}",
            best.len(),
            fast.len()
        );
    }

    /// サイズ見積り: 全ページ分のエンコードバイト合計を返し、進捗は最終的に done == ページ数。
    #[test]
    fn estimate_export_size_sums_all_pages() {
        let mut book = Book::new("見積り");
        book.add_page(page_img(30, 20, [200, 190, 180]));
        book.add_page(page_img(30, 20, [10, 90, 200]));
        book.add_page(page_img(30, 20, [250, 250, 250]));
        let snapshot = book.export_snapshot();
        let mut opts = ExportOptions::default();
        opts.image_format = ExportImageFormat::Jpeg;
        opts.jpeg_quality = 50;

        let mut steps = Vec::new();
        let total = estimate_export_size(&snapshot, &opts, &mut |done, count| {
            steps.push((done, count));
        })
        .unwrap();
        assert!(total > 0, "合計バイト数が 0");
        assert_eq!(steps.last(), Some(&(3, 3)));
        assert!(steps.windows(2).all(|w| w[0].0 <= w[1].0));

        // 同じ条件で CBZ を実際に書き出し、画像バイト合計が書き出しサイズの支配項になっている
        // （ZIP は Deflated だが実画像は既に圧縮済みのため大きくは縮まない。テスト画像は
        // 単色主体で ZIP 側がさらに縮めることがあるため、合計を大きく超えないことだけ確認）
        let dir = std::env::temp_dir().join(format!("miho_estimate_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("est.cbz");
        export_book_snapshot(&snapshot, &opts, &path, &mut |_, _| {}).unwrap();
        let file_len = std::fs::metadata(&path).unwrap().len() as usize;
        assert!(
            file_len <= total * 2 + 4096,
            "file={file_len} images={total}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 圧縮率（JPEG 品質）でサイズ見積りが変わる: 低品質ほど小さくなる。
    #[test]
    fn estimate_changes_with_jpeg_quality() {
        let mut book = Book::new("品質");
        // 写真らしい複雑な画像（平坦だと品質差が出にくい）
        let mut img = RgbImage::new(80, 80);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgb([
                ((x * 3 + y) % 256) as u8,
                ((x ^ (y * 5)) % 256) as u8,
                ((x * y) % 256) as u8,
            ]);
        }
        book.add_page(DynamicImage::ImageRgb8(img));
        book.add_page(page_img(80, 80, [120, 120, 120]));
        let snapshot = book.export_snapshot();

        let mut low = ExportOptions::default();
        low.image_format = ExportImageFormat::Jpeg;
        low.jpeg_quality = 30;
        let mut high = low;
        high.jpeg_quality = 95;

        let low_size = estimate_export_size(&snapshot, &low, &mut |_, _| {}).unwrap();
        let high_size = estimate_export_size(&snapshot, &high, &mut |_, _| {}).unwrap();
        assert!(
            low_size < high_size,
            "低品質の方が小さくなるはず: low={low_size} high={high_size}"
        );
    }

    /// WebP 品質（非可逆 VP8）: 品質を下げると小さくなり、どちらも WebP として
    /// デコードできて寸法が保たれる。
    #[test]
    fn webp_quality_changes_size() {
        // ノイズ主体の画像の方が非可逆圧縮の品質差が出やすい
        let mut img = RgbImage::new(64, 64);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgb([
                ((x * 7 + y * 3) % 256) as u8,
                ((x * 11 + y * 5) % 256) as u8,
                ((x * 13 + y * 17) % 256) as u8,
            ]);
        }
        let dyn_img = DynamicImage::ImageRgb8(img);
        let mut opts = ExportOptions::default();
        opts.image_format = ExportImageFormat::Webp;

        opts.webp_quality = 10;
        let low = encode_image(&dyn_img, &opts);
        opts.webp_quality = 95;
        let high = encode_image(&dyn_img, &opts);

        for bytes in [&low, &high] {
            let dec = image::load_from_memory(bytes).unwrap();
            assert_eq!((dec.width(), dec.height()), (64, 64));
        }
        assert!(
            low.len() < high.len(),
            "低品質の方が小さいはず: low={} high={}",
            low.len(),
            high.len()
        );
    }

    /// WebP 品質でもサイズ見積りが変わる（低品質ほど小さい）。
    #[test]
    fn estimate_changes_with_webp_quality() {
        let mut book = Book::new("品質webp");
        let mut img = RgbImage::new(80, 80);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgb([
                ((x * 3 + y) % 256) as u8,
                ((x ^ (y * 5)) % 256) as u8,
                ((x * y) % 256) as u8,
            ]);
        }
        book.add_page(DynamicImage::ImageRgb8(img));
        book.add_page(page_img(80, 80, [120, 120, 120]));
        let snapshot = book.export_snapshot();

        let mut low = ExportOptions::default();
        low.image_format = ExportImageFormat::Webp;
        low.webp_quality = 30;
        let mut high = low;
        high.webp_quality = 95;

        let low_size = estimate_export_size(&snapshot, &low, &mut |_, _| {}).unwrap();
        let high_size = estimate_export_size(&snapshot, &high, &mut |_, _| {}).unwrap();
        assert!(
            low_size < high_size,
            "低品質の方が小さくなるはず: low={low_size} high={high_size}"
        );
    }

    /// WebP 書き出しはグレースケール（Luma8/LumaA8）や 16bit RGB でも落ちない。
    /// webp クレートの from_image は RGB8/RGBA8 しか受け付けず、それ以外は
    /// Err("Unimplemented") を返す（以前は expect で panic していた）ため、
    /// encode_image 側で対応形式へ変換している（2026-12-17 のクラッシュ修正の回帰テスト）。
    #[test]
    fn webp_encodes_grayscale_and_16bit() {
        let mut opts = ExportOptions::default();
        opts.image_format = ExportImageFormat::Webp;
        opts.webp_quality = 90;

        let gray =
            DynamicImage::ImageLuma8(image::GrayImage::from_pixel(8, 8, image::Luma([200])));
        let gray_webp = encode_image(&gray, &opts);
        assert!(image::load_from_memory(&gray_webp).is_ok());

        let gray_a = DynamicImage::ImageLumaA8(
            image::GrayAlphaImage::from_pixel(8, 8, image::LumaA([200, 128])),
        );
        let gray_a_webp = encode_image(&gray_a, &opts);
        assert!(image::load_from_memory(&gray_a_webp).is_ok());

        let rgb16 = DynamicImage::ImageRgb16(image::ImageBuffer::from_pixel(
            8,
            8,
            image::Rgb([0x8000u16, 0x4000, 0x2000]),
        ));
        let rgb16_webp = encode_image(&rgb16, &opts);
        assert!(image::load_from_memory(&rgb16_webp).is_ok());
    }
}