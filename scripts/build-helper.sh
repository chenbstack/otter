#!/bin/sh
# 构建服务器端小工具 otter-helper 的两个 Linux 静态二进制(musl),App 构建时编进去(决策 0016)。
# 产物:target/helper/<架构>/otter-helper(x86_64、aarch64)。需要 cargo-zigbuild 和 zig:
#   cargo install cargo-zigbuild --locked;macOS 上 brew install zig;rustup target add 两个 musl 目标。
# 用法:scripts/build-helper.sh [x86_64|aarch64]   不带参数两个都构建;没变化时几乎瞬间完成
# 测试版:HELPER_TEST=1 scripts/build-helper.sh  带 test-dns 特性(Pebble 的假 DNS 服务商),产物在 target/helper-test/,
# 只给 orbtest 用,不会被编进 App
set -e
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/helper"
want="${1:-x86_64 aarch64}"
feat=""; out="$ROOT/target/helper"
if [ -n "$HELPER_TEST" ]; then feat="--features test-dns"; out="$ROOT/target/helper-test"; fi
for arch in $want; do
  triple="$arch-unknown-linux-musl"
  cargo zigbuild --release --target "$triple" $feat >&2
  mkdir -p "$out/$arch"
  cp "target/$triple/release/otter-helper" "$out/$arch/otter-helper"
  echo "$out/$arch/otter-helper $(wc -c < "$out/$arch/otter-helper") 字节"
done
