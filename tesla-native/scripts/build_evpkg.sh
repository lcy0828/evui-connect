#!/usr/bin/env bash
# 生成 EvuiOS 内置应用 evui.connect 的目录，交给 `evpkg pack` 打包签名。
# 输出：tesla-native/dist/evui.connect/　　加 --skip-build 时直接用已有的 dist/evui-tesla。
set -euo pipefail
NATIVE="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$NATIVE/dist/evui.connect"
[ "${1:-}" = "--skip-build" ] || "$NATIVE/scripts/build_linux_amd64.sh"
mkdir -p "$OUT/bin" "$OUT/service" "$OUT/http" "$OUT/licenses"
cp "$NATIVE/evpkg/evpkg.json" "$NATIVE/evpkg/icon.svg" "$OUT/"
cp "$NATIVE/dist/evui-tesla/licenses/"*.txt "$OUT/licenses/"
cp "$NATIVE/evpkg/service/run" "$OUT/service/run"
cp "$NATIVE/evpkg/http/index.html" "$OUT/http/index.html"
cp "$NATIVE/dist/evui-tesla/bin/evui-tesla-daemon" "$NATIVE/dist/evui-tesla/bin/evui-tesla-presenter" "$OUT/bin/"
echo "$OUT"
