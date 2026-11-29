#!/bin/sh
# 构建服务器端小工具 otter-helper 的两个 Linux 静态二进制(musl),App 构建时编进去(决策 0016)。
# 产物:target/helper/<架构>/otter-helper(x86_64、aarch64)。需要 cargo-zigbuild 和 zig:
#   cargo install cargo-zigbuild --locked;macOS 上 brew install zig;rustup target add 两个 musl 目标。
# 用法:scripts/build-helper.sh [x86_64|aarch64]   不带参数两个都构建;没变化时几乎瞬间完成
set -e
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/helper"
want="${1:-x86_64 aarch64}"
for arch in $want; do
  triple="$arch-unknown-linux-musl"
  cargo zigbuild --release --target "$triple" >&2
  mkdir -p "$ROOT/target/helper/$arch"
  cp "target/$triple/release/otter-helper" "$ROOT/target/helper/$arch/otter-helper"
  echo "$ROOT/target/helper/$arch/otter-helper $(wc -c < "$ROOT/target/helper/$arch/otter-helper") 字节"
done
