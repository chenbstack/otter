#!/bin/sh
# 构建独立轻量日志守护进程 otter-logd 的两个 Linux 静态二进制 (musl)。
# 产物：target/logd/<架构>/otter-logd (x86_64、aarch64)。
# 用法：scripts/build-logd.sh [x86_64|aarch64]
set -e
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/logd"
want="${1:-x86_64 aarch64}"
out="$ROOT/target/logd"
for arch in $want; do
  triple="$arch-unknown-linux-musl"
  cargo zigbuild --release --target "$triple" >&2
  mkdir -p "$out/$arch"
  cp "target/$triple/release/otter-logd" "$out/$arch/otter-logd"
  echo "$out/$arch/otter-logd $(wc -c < "$out/$arch/otter-logd") 字节"
done
