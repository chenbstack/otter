#!/bin/sh
# 构建独立轻量入侵防护守护进程 otter-guard 的两个 Linux 静态二进制 (musl)。
# 产物：target/guard/<架构>/otter-guard (x86_64、aarch64)。
# 用法：scripts/build-guard.sh [x86_64|aarch64]
set -e
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/guard"
want="${1:-x86_64 aarch64}"
out="$ROOT/target/guard"
for arch in $want; do
  triple="$arch-unknown-linux-musl"
  cargo zigbuild --release --target "$triple" >&2
  mkdir -p "$out/$arch"
  cp "target/$triple/release/otter-guard" "$out/$arch/otter-guard"
  echo "$out/$arch/otter-guard $(wc -c < "$out/$arch/otter-guard") 字节"
done
