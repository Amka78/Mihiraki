//! spread — スキャン本の見開き閲覧・編集アプリ（M3: 見開き表示 + ページ送り）
//!
//! 使い方: app <画像ファイルまたはディレクトリ>...
//! ディレクトリを渡すと直下の画像を自然順でページとして取り込む。

use std::{
    cmp::Ordering,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    actions, div, img, App, Application, Bounds, Context, FocusHandle, Focusable, KeyBinding,
    ObjectFit, Render, RenderImage, SharedString, TitlebarOptions, Window, WindowBounds,
    WindowOptions, prelude::*, px, rgb, rgba, size,
};
use model::book::{Book, PageId};
use model::ops::EditOp;

actions!(
    spread,
    [NextPage, PrevPage, ToggleView, RotateRight, RotateLeft, UndoPage, RedoPage, Quit]
);

const BG_WINDOW: u32 = 0x16161a;
const BG_CANVAS: u32 = 0x1b1b1f;
const BG_PANEL: u32 = 0x23232a;
const FG: u32 = 0xe0e0e0;
const FG_DIM: u32 = 0x9090a0;
const ACCENT: u32 = 0x4f9cf9;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    /// 見開き: 2 ページを左右に並べて表示
    Spread,
    /// 単ページ表示
    Single,
}

struct SpreadWindow {
    focus_handle: FocusHandle,
    book: Book,
    title: SharedString,
    mode: ViewMode,
    /// 最初に表示するページの index（見開きでは左ページ）
    offset: usize,
    /// PageId → (revision, 表示用画像)。revision が変わったら再合成。
    images: HashMap<PageId, (u64, Arc<RenderImage>)>,
}

impl SpreadWindow {
    fn new(focus_handle: FocusHandle, args: &[String]) -> Self {
        let args: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
        let (book, title) = load_book(&args);
        Self {
            focus_handle,
            book,
            title,
            mode: ViewMode::Spread,
            offset: 0,
            images: HashMap::new(),
        }
    }

    fn page_count(&self) -> usize {
        self.book.page_count()
    }

    /// 現在の表示枚数（見開きは 2、末尾では残り枚数）
    fn visible_len(&self) -> usize {
        let count = self.page_count();
        if count == 0 {
            return 0;
        }
        match self.mode {
            ViewMode::Spread => (count - self.offset).min(2),
            ViewMode::Single => 1,
        }
    }

    /// ページ送りの移動量
    fn step(&self) -> usize {
        match self.mode {
            ViewMode::Spread => 2,
            ViewMode::Single => 1,
        }
    }

    fn page_at(&self, index: usize) -> Option<PageId> {
        self.book.pages().get(index).map(|p| p.id())
    }

    /// ページの表示画像。履歴 revision が変わっていたら再合成してキャッシュする。
    fn page_image(&mut self, id: PageId) -> Option<Arc<RenderImage>> {
        let revision = self.book.page(id)?.revision();
        if let Some((cached_rev, cached)) = self.images.get(&id)
            && *cached_rev == revision
        {
            return Some(cached.clone());
        }
        let rendered = self.book.render_page(id)?;
        let image = Arc::new(to_render_image(rendered));
        self.images.insert(id, (revision, image.clone()));
        Some(image)
    }

    fn visible_page_ids(&self) -> Vec<PageId> {
        (self.offset..self.offset + self.visible_len())
            .filter_map(|i| self.page_at(i))
            .collect()
    }

    fn next(&mut self) {
        let count = self.page_count();
        if count == 0 {
            return;
        }
        self.offset = (self.offset + self.step()).min(count - 1);
    }

    fn prev(&mut self) {
        self.offset = self.offset.saturating_sub(self.step());
    }

    fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            ViewMode::Spread => ViewMode::Single,
            ViewMode::Single => ViewMode::Spread,
        };
        let count = self.page_count();
        if count > 0 {
            self.offset = self.offset.min(count - 1);
        }
        // 見開き→単ページは左ページを、その逆は現在ページから開くので offset はそのまま
    }

    /// 表示中ページへ操作を一括適用（M3 では動作確認用の最小操作）
    fn apply_visible(&mut self, op: EditOp) {
        let ids = self.visible_page_ids();
        self.book.apply_op_to(&ids, op);
    }

    fn undo_visible(&mut self) {
        for id in self.visible_page_ids() {
            self.book.undo(id);
        }
    }

    fn redo_visible(&mut self) {
        for id in self.visible_page_ids() {
            self.book.redo(id);
        }
    }

    // ---- アクションハンドラ ----

    fn next_page(&mut self, _: &NextPage, _: &mut Window, cx: &mut Context<Self>) {
        self.next();
        cx.notify();
    }

    fn prev_page(&mut self, _: &PrevPage, _: &mut Window, cx: &mut Context<Self>) {
        self.prev();
        cx.notify();
    }

    fn toggle_view(&mut self, _: &ToggleView, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_mode();
        cx.notify();
    }

    fn rotate_right(&mut self, _: &RotateRight, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_visible(EditOp::Rotate { quarter_turns: 1 });
        cx.notify();
    }

    fn rotate_left(&mut self, _: &RotateLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_visible(EditOp::Rotate { quarter_turns: -1 });
        cx.notify();
    }

    fn undo_page(&mut self, _: &UndoPage, _: &mut Window, cx: &mut Context<Self>) {
        self.undo_visible();
        cx.notify();
    }

    fn redo_page(&mut self, _: &RedoPage, _: &mut Window, cx: &mut Context<Self>) {
        self.redo_visible();
        cx.notify();
    }
}

impl Focusable for SpreadWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SpreadWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.page_count();

        // ヘッダー右側: ページ情報
        let page_info = if count == 0 {
            SharedString::from("—")
        } else if self.visible_len() == 2 {
            SharedString::from(format!(
                "pp. {}–{} / {}",
                self.offset + 1,
                self.offset + 2,
                count
            ))
        } else {
            SharedString::from(format!("p. {} / {}", self.offset + 1, count))
        };
        let mode_label = match self.mode {
            ViewMode::Spread => "見開き",
            ViewMode::Single => "単ページ",
        };

        div()
            .size_full()
            .bg(rgb(BG_WINDOW))
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::next_page))
            .on_action(cx.listener(Self::prev_page))
            .on_action(cx.listener(Self::toggle_view))
            .on_action(cx.listener(Self::rotate_right))
            .on_action(cx.listener(Self::rotate_left))
            .on_action(cx.listener(Self::undo_page))
            .on_action(cx.listener(Self::redo_page))
            .child(header(
                self.title.clone(),
                page_info,
                SharedString::from(mode_label),
            ))
            .child(canvas(self))
            .child(footer())
    }
}

/// 上バー: タイトル | ページ情報・モード
fn header(
    title: SharedString,
    page_info: SharedString,
    mode_label: SharedString,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(44.0))
        .px_4()
        .bg(rgb(BG_PANEL))
        .border_b_1()
        .border_color(rgb(0x000000))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(div().text_base().text_color(rgb(FG)).child(title))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child("スキャン本 見開きエディタ")),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(div().text_sm().text_color(rgb(ACCENT)).child(page_info))
                .child(div().text_xs().text_color(rgb(FG_DIM)).child(mode_label)),
        )
}

/// 中央: ページ表示領域（見開き 2 枚 or 単ページ 1 枚、各ページに番号バッジ）
fn canvas(this: &mut SpreadWindow) -> impl IntoElement {
    let count = this.page_count();
    if count == 0 {
        return div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(FG_DIM))
                    .text_center()
                    .child("画像ファイルまたはディレクトリを引数で指定してください\n例: spread.exe C:\\books\\manga\\"),
            )
            .into_any_element();
    }

    let ids: Vec<(usize, PageId)> = (0..this.visible_len())
        .filter_map(|i| this.page_at(this.offset + i).map(|id| (this.offset + i, id)))
        .collect();

    let mut row = div()
        .flex()
        .flex_1()
        .flex_row()
        .min_h_0()
        .gap_1()
        .px_2()
        .py_2();
    for (index, id) in ids {
        let image = this.page_image(id).unwrap();
        row = row.child(page_tile(index, image));
    }
    row.into_any_element()
}

/// 1 ページ分のタイル。領域いっぱいに画像を収め（Contain）、右下にページ番号を重ねる。
fn page_tile(page_index: usize, image: Arc<RenderImage>) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .relative()
        .bg(rgb(BG_CANVAS))
        .rounded_sm()
        .overflow_hidden()
        .child(img(image).size_full().object_fit(ObjectFit::Contain))
        .child(
            div()
                .absolute()
                .bottom(px(6.0))
                .right(px(10.0))
                .px_1_5()
                .rounded_sm()
                .bg(rgba(0x00000099))
                .text_xs()
                .text_color(rgb(0xffffff))
                .child(format!("{}", page_index + 1)),
        )
}

/// 下バー: キー操作一覧
fn footer() -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(30.0))
        .px_4()
        .bg(rgb(BG_PANEL))
        .border_t_1()
        .border_color(rgb(0x000000))
        .child(
            div()
                .text_xs()
                .text_color(rgb(FG_DIM))
                .child("←/→・PgUp/PgDn・Space: ページ | V: 見開き/単ページ | R/L: ±90°回転 | U/Shift+U: undo/redo | Ctrl+Q: 終了"),
        )
        .child(div().text_xs().text_color(rgb(FG_DIM)).child("GPUI"))
}

/// DynamicImage を GPUI の表示画像へ変換する（RenderImage は BGRA を期待）。
fn to_render_image(image: &image::DynamicImage) -> RenderImage {
    let mut data = image.to_rgba8();
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    RenderImage::new(vec![image::Frame::new(data)])
}

// ---- 本の読み込み ----

fn load_book(args: &[PathBuf]) -> (Book, SharedString) {
    let mut files: Vec<PathBuf> = Vec::new();
    for arg in args {
        if arg.is_dir() {
            match std::fs::read_dir(arg) {
                Ok(entries) => files.extend(entries.filter_map(|e| e.ok()).map(|e| e.path())),
                Err(e) => eprintln!("[spread] ディレクトリを読めません: {} ({e})", arg.display()),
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

    let mut book = Book::new(title.clone());
    for path in &files {
        match image::open(path) {
            Ok(img) => {
                book.add_page(img);
            }
            Err(e) => eprintln!("[spread] 画像を開けません: {} ({e})", path.display()),
        }
    }
    if files.is_empty() && !args.is_empty() {
        eprintln!("[spread] 画像が見つかりませんでした");
    }
    (book, title.into())
}

fn is_image_file(path: &Path) -> bool {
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
fn natural_cmp(a: &str, b: &str) -> Ordering {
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

/// 起動デバッグ用の簡易ログ（本番では無効・後で削除する）。
fn dbg_log(label: &str, msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(r"C:\temp\spread-debug.log")
    {
        let _ = writeln!(f, "[{label}] {msg}");
        let _ = f.flush();
    }
}

fn main() {
    eprintln!("SPREAD-DEBUG: main reached");
    std::panic::set_hook(Box::new(|info| {
        dbg_log("panic", &info.to_string());
    }));
    let args: Vec<String> = std::env::args().skip(1).collect();
    dbg_log("main", "args parsed");

    // 自己診断: GPUI の初期化とメインループだけを通して終了する（open_window なし）
    if args.iter().any(|a| a == "--self-test") {
        Application::new().run(move |_cx: &mut App| {
            dbg_log("self-test", "run loop entered");
            std::process::exit(0);
        });
        return;
    }

    Application::new().run(move |cx: &mut App| {
        dbg_log("run", "application initialized");
        cx.bind_keys([
            KeyBinding::new("right", NextPage, None),
            KeyBinding::new("pagedown", NextPage, None),
            KeyBinding::new("space", NextPage, None),
            KeyBinding::new("left", PrevPage, None),
            KeyBinding::new("pageup", PrevPage, None),
            KeyBinding::new("v", ToggleView, None),
            KeyBinding::new("r", RotateRight, None),
            KeyBinding::new("l", RotateLeft, None),
            KeyBinding::new("u", UndoPage, None),
            KeyBinding::new("shift-u", RedoPage, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-q", Quit, None),
        ]);

        let bounds = Bounds::centered(None, size(px(1200.0), px(800.0)), cx);
        match cx.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Spread".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|cx| SpreadWindow::new(cx.focus_handle(), &args)),
        ) {
            Ok(window) => {
                dbg_log("window", "opened");
                window
                    .update(cx, |view, window, cx| {
                        window.focus(&view.focus_handle(cx));
                        cx.activate(true);
                    })
                    .unwrap();
            }
            Err(e) => {
                dbg_log("window", &format!("open_window error: {e:?}"));
                std::process::exit(2);
            }
        }

        dbg_log("run", "key bindings done");
        cx.on_action(|_: &Quit, cx| cx.quit());
    });
}