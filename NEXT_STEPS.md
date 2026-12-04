# spread — 開発・検証メモ（NEXT_STEPS）

スキャン本の見開き閲覧・編集デスクトップアプリ（GPUI 0.2.2 / Rust）。

## 現在の状態（2026-12-04）

| 項目 | 状態 |
|---|---|
| crates/app（M4 編集ツールバー・M5 単独表示切替・表示モード切替） | 実装済み |
| crates/model（EditOp/EditHistory/Book、テスト 18 本） | 実装済み・green |
| Windows release ビルド（cargo-xwin） | 成功 |
| Windows でのウィンドウ起動 | 確認済み（実画像ディレクトリ指定） |
| 実画像での見開き表示・編集操作 | **未検証（要実機確認）** |

## ビルドと実行

```bash
# テスト（ホスト）
cargo test -p model

# Windows バイナリをビルドして起動（WSL から）
./win-run.sh release [画像ファイルまたはディレクトリ...]

# 引数は Linux パス（/mnt/d/...）のまま渡してよい（win-run.sh が wslpath -w で自動変換）
./win-run.sh release "/mnt/d/Linuxの教科書"

# Windows 側から起動する場合
win-run.bat release
```

ウィンドウ内キー: `←/→`・`PgUp/PgDn`・`Space` ページ送り / `V` 見開き・単ページ切替 / `S` 単独表示トグル / `F` フィット・原寸切替 / `R`・`L` ±90° 回転 / `U`・`Shift+U` undo/redo / `Ctrl+Q` 終了。クリックでページ選択（アクセント枠）、ツール選択中のクリック/ドラッグでスポット除去/トリミング。

## 既知の制約・注意点

- **release ビルド限定で動く**。debug ビルドは GPUI が HLSL シェーダーを実行時に `env!("CARGO_MANIFEST_DIR")`（ビルド機 WSL の絶対パス）から読み込むため、Windows 側でパス解決に失敗して `Error creating DirectWriteTextSystem (os error 3)` で panic する（仕様上の制約）。動作確認は必ず `win-run.sh release ...`。
- **gpui 0.2.2 は third_party/gpui に vendor 済み**。release でも gpui の build.rs がシェーダー組み込みをホスト（Linux）で行わないため、`directx_renderer.rs` の include 先を `prebuilt/shaders_bytes.rs` に 1 行パッチしてある（root Cargo.toml の `[patch.crates-io]` で参照）。
  - `prebuilt/shaders_bytes.rs` の再生成（gpui を更新したとき等）: `python3 scripts/gen_shaders_bytes.py`
  - 前提: Windows 側に fxc.exe（Windows Kits 10 の x64）があること。スクリプトは WSL interop で実行する。
- キー名は GPUI の形式に従う（`pageup`/`pagedown` はハイフンなし。`page-up` は InvalidKeystrokeError で panic する）。
- 起動デバッグ用の `dbg_log()`（main.rs）が `C:\temp\spread-debug.log` に書く。初期検証後は削除予定。

## 検証手順（未検証分）

1. スキャン画像のあるディレクトリを決める（1 ページ = 1 画像、自然順で並ぶ）。
2. `./win-run.sh release <そのディレクトリ>` で起動。
3. 見開き 2 枚表示・ページ送り・`V` 切替・`R`/`L` 回転・`U` undo を順に確認。
4. M4: 適用範囲（表示中/全ページ）の切替、各ツールのパラメータ行（−/+ ステッパーと適用）、トリミングのドラッグ→範囲オーバーレイ→リリース、スポットのクリック除去、戻す/やり直しを確認。
5. M5: ページをクリックして選択 →「単独表示」→ そのページ以降の見開きが 1 頁ずれて再ペアリングされること、「見開きに戻す」で復元されることを確認。
6. 表示モード: `F`（またはツールバー「表示」）でフィット/原寸の切替と、ページ選択後に「このページを基準」で縮小倍率が変わることを確認。
7. 問題なければ `Ctrl+Q` で終了。

## 次の優先順

1. 上記の実画像で見開き表示・編集操作の実機確認（ユーザー操作）。
2. 確認が取れたら次機能（EPUB / CBZ 書き出しなど）の設計。