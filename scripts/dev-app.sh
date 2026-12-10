#!/bin/sh
# 开发期:把二进制(界面 otter-gui + 命令行 otter)打成 target/Otter.app(带图标),签名后启动。
# 用法:cargo build --bin otter-gui && scripts/dev-app.sh [--release] [--no-open]
# 默认使用 target/debug(增量构建);加 --release 则使用 target/release。
# 签名证书同 dev-sign.sh(OTTER_SIGN_ID 可指定)。
set -e
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="debug"
NO_OPEN=0
for arg in "$@"; do
  case "$arg" in
    --release) PROFILE="release" ;;
    --no-open) NO_OPEN=1 ;;
    *) echo "未知参数: $arg" >&2; exit 1 ;;
  esac
done
BIN_DIR="$ROOT/target/$PROFILE"
APP="$ROOT/target/Otter.app"
[ -f "$BIN_DIR/otter-gui" ] || { echo "未找到 $BIN_DIR/otter-gui，请先构建" >&2; exit 1; }
ID="${OTTER_SIGN_ID:-$(security find-identity -v -p codesigning | sed -n 's/.*"\(Apple Development:[^"]*\)".*/\1/p' | head -1)}"
[ -n "$ID" ] || { echo "没找到代码签名证书" >&2; exit 1; }
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN_DIR/otter-gui" "$APP/Contents/MacOS/otter-gui"
CLI_BIN=""
if [ -f "$BIN_DIR/otter" ]; then
  CLI_BIN="$BIN_DIR/otter"
elif [ -f "$ROOT/target/release/otter" ]; then
  CLI_BIN="$ROOT/target/release/otter"
fi
[ -n "$CLI_BIN" ] && cp "$CLI_BIN" "$APP/Contents/MacOS/otter"
cp "$ROOT/assets/logo/otter.icns" "$APP/Contents/Resources/otter.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Otter</string>
  <key>CFBundleDisplayName</key><string>Otter</string>
  <key>CFBundleIdentifier</key><string>dev.otter.app</string>
  <key>CFBundleExecutable</key><string>otter-gui</string>
  <key>CFBundleIconFile</key><string>otter</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>0.1.0</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
[ -f "$APP/Contents/MacOS/otter" ] && codesign -f -s "$ID" -i dev.otter.app.cli "$APP/Contents/MacOS/otter"
codesign -f -s "$ID" -i dev.otter.app "$APP"
echo "已生成并签名 ($PROFILE): $APP"
[ "$NO_OPEN" = "1" ] || open "$APP"
