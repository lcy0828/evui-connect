#!/usr/bin/env bash
# 不上车的整机联调：在 linux/amd64 容器里用打包好的守护进程和上屏程序，对接模拟手机，截图存到 build/bench。
# 先运行 scripts/build_linux_amd64.sh。容器里没有显卡，视频走 CPU 解码；VA-API 和多点触控要上车验证，热点见 tests/hotspot。
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
NATIVE="$(cd "$HERE/../.." && pwd)"
OUT="$NATIVE/build/bench"
IMAGE=local/evui-tesla-bench:2
mkdir -p "$OUT"
docker image inspect "$IMAGE" >/dev/null 2>&1 || docker build --platform linux/amd64 -t "$IMAGE" "$HERE"
(cd "$NATIVE/../evui-core" && CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$NATIVE/build/toolchain/ld.lld" \
    cargo build --release --target x86_64-unknown-linux-musl -p evui-tesla-daemon --example fake_phone --example fake_car)
FAKES="$NATIVE/../evui-core/target/x86_64-unknown-linux-musl/release/examples"
docker run --rm --platform linux/amd64 -v "$HERE:/bench-src:ro" -v "$FAKES:/bench:ro" \
    -v "$NATIVE/dist/evui-tesla:/app:ro" -v "$OUT:/out" "$IMAGE" bash /bench-src/session.sh
"$NATIVE/scripts/build_evpkg.sh" --skip-build >/dev/null
docker run --rm --platform linux/amd64 -v "$HERE:/bench-src:ro" -v "$NATIVE/dist/evui.connect:/pkg:ro" "$IMAGE" bash /bench-src/service.sh
echo "截图与日志：$OUT"
