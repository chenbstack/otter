#!/bin/sh
# 开发期:用固定证书给二进制重新签名,让 macOS 钥匙串认得它,
# 点一次「始终允许」后,以后每次重新构建都不会再弹密码框。
# (cargo 每次链接出来的是 ad-hoc 签名,哈希每次都变,钥匙串就把它当新程序。)
# 用法:cargo build --bin otter-gui && scripts/dev-sign.sh [--release] [证书名]
#   默认签名 target/debug/otter-gui,加 --release 则签名 target/release/otter-gui。
#   证书名默认取本机第一个 Apple Development 证书,也可用环境变量 OTTER_SIGN_ID 指定。
set -e
PROFILE="debug"
if [ "$1" = "--release" ]; then
  PROFILE="release"
  shift
fi
BIN="$(dirname "$0")/../target/$PROFILE/otter-gui"
ID="${1:-${OTTER_SIGN_ID:-$(security find-identity -v -p codesigning | sed -n 's/.*"\(Apple Development:[^"]*\)".*/\1/p' | head -1)}}"
[ -n "$ID" ] || { echo "没找到代码签名证书(需要 Xcode 里登录的 Apple Development 证书)" >&2; exit 1; }
codesign -f -s "$ID" -i dev.otter.app "$BIN"
echo "已签名 ($PROFILE): $ID"
