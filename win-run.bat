@echo off

rem spread を Windows 側からビルド・起動する（ビルドは WSL 内の cargo-xwin を経由）

rem

rem 使い方:

rem   win-run.bat            (デバッグビルドして起動)

rem   win-run.bat release    (リリースビルドして起動)

rem

rem - リポジトリは WSL 側の LINUX_DIR に固定する（Windows 側からは \\wsl.localhost でアクセス）

rem - ビルドは wsl 経由、exe の Windows パスは wslpath -w で解決して start で起動する

rem - アプリに引数を渡したい場合は win-run.sh を使う

rem - LINUX_DIR / BIN は構成に合わせて変更する

setlocal EnableExtensions



set "LINUX_DIR=/home/amka78/private/spread"

set "TRIPLE=x86_64-pc-windows-msvc"

set "BIN=mihiraki"

set "CARGO_FLAGS="

set "EXE_SUBDIR=debug"



if /i "%~1"=="release" (

  set "CARGO_FLAGS=--release"

  set "EXE_SUBDIR=release"

)



echo [win-run] WSL 側でビルド: %LINUX_DIR%

wsl bash -lc "cd '%LINUX_DIR%' && cargo xwin build --target %TRIPLE% -p %BIN% %CARGO_FLAGS%" || exit /b 1



rem Windows パス（\\wsl.localhost\...）は wslpath -w で解決する

rem （%~dp0 を wslpath に渡すと pushd の一時ドライブに書き換わって Failed to translate になるため使わない）

for /f "usebackq delims=" %%i in (`wsl wslpath -w "%LINUX_DIR%/target/%TRIPLE%/%EXE_SUBDIR%/%BIN%.exe"`) do set "EXE=%%i"

if not defined EXE (

  echo [win-run] バイナリの Windows パスを解決できませんでした 1>&2

  exit /b 1

)



echo [win-run] 起動: %EXE%

rem /D で起動ディレクトリを Windows ネイティブのフォルダに固定（UNC を避ける）

start "" /D "%USERPROFILE%" "%EXE%"

exit /b 0
