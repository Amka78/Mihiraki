#!/usr/bin/env bash
# spread を WSL から Windows ネイティブで実行する（cargo-xwin クロスコンパイル + interop）
#
# 使い方:
#   ./win-run.sh            # デバッグビルドして起動
#   ./win-run.sh release    # リリースビルドして起動
#   ./win-run.sh release --project /path/to/book   # アプリへ引数を渡す
#
# 前提: rustup target add x86_64-pc-windows-msvc と cargo install cargo-xwin が済んでいること
set -euo pipefail

TRIPLE=x86_64-pc-windows-msvc
BIN=mihiraki                # crates/app の [[bin]] 名（= 生成される exe 名）に合わせて変更
MODE=${1:-debug}

if ! command -v cargo-xwin >/dev/null 2>&1; then
  echo "[win-run] cargo-xwin がありません。以下で導入してください:" >&2
  echo "  rustup target add $TRIPLE" >&2
  echo "  cargo install cargo-xwin" >&2
  exit 1
fi

case "$MODE" in
  debug)   EXE_SUBDIR=debug;   BUILD_FLAGS=() ;;
  release) EXE_SUBDIR=release; BUILD_FLAGS=(--release) ;;
  *) echo "[win-run] 不明なモード: $MODE (debug | release)" >&2; exit 1 ;;
esac
shift || true   # MODE を消費し、残りをアプリの引数として渡す

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXE="$REPO_DIR/target/$TRIPLE/$EXE_SUBDIR/$BIN.exe"

# --target を明示する（cargo-xwin に任せるとホストターゲットでビルドされるため）
# -p はパッケージ名（app）。BIN は生成される exe 名の指定にのみ使う。
(cd "$REPO_DIR" && cargo xwin build --target "$TRIPLE" -p app "${BUILD_FLAGS[@]}")

if [ ! -f "$EXE" ]; then
  echo "[win-run] バイナリが見つかりません: $EXE" >&2
  exit 1
fi

# Windows プロセスに UNC（\\wsl.localhost\...）を起動ディレクトリとして渡さない
# （emulator.exe の実測と同じ教訓）。/mnt/c は C:\ に変換されて子プロセスへ引き継がれる。
# 端末を閉じると WSL2 の VM 終了に伴いアプリも終了するので、常駐させたいときは
# Windows 側（win-run.bat または Explorer）から起動する。

# アプリは Windows プロセスのため /mnt/* の Linux パスが見えない。
# /mnt/* で始まる引数は wslpath -w で Windows パスへ変換して渡す。
ARGS=()
for arg in "$@"; do
  case "$arg" in
    /mnt/*)
      if wslpath_win=$(wslpath -w "$arg" 2>/dev/null); then
        ARGS+=("$wslpath_win")
      else
        echo "[win-run] パスを変換できません（そのまま渡します）: $arg" >&2
        ARGS+=("$arg")
      fi
      ;;
    *) ARGS+=("$arg") ;;
  esac
done

cd /mnt/c && exec "$EXE" "${ARGS[@]}"