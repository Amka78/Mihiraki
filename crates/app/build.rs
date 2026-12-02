//! Windows 用: アプリマニフェストを埋め込む。
//!
//! comctl32 はマニフェスト無しだと v5.82 にバインドされ、TaskDialogIndirect が
//! 無くて起動時に 0xC0000139（ENTRYPOINT_NOT_FOUND）で落ちる（GPUI が静的 import
//! するため）。Common-Controls v6.0.0.0 を要求して WinSxS 版へ振り分ける。
//! embed-manifest の既定値は v6 依存 + PerMonitorV2 DPI + asInvoker で丁度よい。

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    embed_manifest::embed_manifest(embed_manifest::new_manifest("Spread"))
        .expect("manifest 埋め込みに失敗");
}