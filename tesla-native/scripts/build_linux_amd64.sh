#!/usr/bin/env bash
# Cross-compile Tesla INFOZ (`linux/amd64`) deployment bundle:
# 1) `evui-tesla-daemon`    (100% static x86_64-unknown-linux-musl, zero glibc/C deps, baseline x86-64 ISA)
# 2) `evui-tesla-presenter` (C++20 x86_64 VA-API -> X11 presenter linked against Tesla's exact FFmpeg 6.1 / libva SONAMEs)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
TESLA_NATIVE_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$TESLA_NATIVE_DIR/.." && pwd)"
DIST_DIR="$TESLA_NATIVE_DIR/dist/evui-tesla"

mkdir -p "$DIST_DIR/bin"
# 编进程序里的源码路径不带上这台电脑的用户目录。
REMAP="--remap-path-prefix=$REPO_ROOT=/evui --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"

echo "[1/3] Building static Rust daemon (x86_64-unknown-linux-musl)..."
RUST_LLD="$(find "${RUSTUP_HOME:-$HOME/.rustup}" -name "rust-lld" 2>/dev/null | head -n 1 || true)"
if [ -n "$RUST_LLD" ] && [ "$(uname -s)" = "Darwin" ]; then
    mkdir -p "$TESLA_NATIVE_DIR/build/toolchain"
    ln -sf "$RUST_LLD" "$TESLA_NATIVE_DIR/build/toolchain/ld.lld"
    (
        cd "$REPO_ROOT/evui-core"
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$TESLA_NATIVE_DIR/build/toolchain/ld.lld" \
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C target-cpu=x86-64 $REMAP" \
        cargo build --release --target x86_64-unknown-linux-musl -p evui-tesla-daemon
    )
else
    (
        cd "$REPO_ROOT/evui-core"
        RUSTFLAGS="-C target-cpu=x86-64 $REMAP" \
        cargo build --release --target x86_64-unknown-linux-musl -p evui-tesla-daemon
    )
fi
cp -f "$REPO_ROOT/evui-core/target/x86_64-unknown-linux-musl/release/evui-tesla-daemon" "$DIST_DIR/bin/evui-tesla-daemon"
chmod 755 "$DIST_DIR/bin/evui-tesla-daemon"

echo "[2/3] Ensuring linux/amd64 C++20 VA-API + PipeWire Audio builder image (local/evui-tesla-builder:noble-3)..."
if ! docker image inspect local/evui-tesla-builder:noble-3 >/dev/null 2>&1; then
    docker build --platform linux/amd64 -t local/evui-tesla-builder:noble-3 -f "$TESLA_NATIVE_DIR/Dockerfile.builder" "$TESLA_NATIVE_DIR"
fi

echo "[3/3] Compiling evui-tesla-presenter, libEvuiQtCarView.so & evui-qtcar-verify..."
mkdir -p "$DIST_DIR/apps/EVUIView"
docker run --rm --platform linux/amd64 \
    -v "$TESLA_NATIVE_DIR:/work" \
    -w /work \
    local/evui-tesla-builder:noble-3 \
    bash -c '
        set -euo pipefail
        cmake -S . -B build/linux-amd64 -G Ninja \
            -DCMAKE_BUILD_TYPE=Release \
            -DCMAKE_CXX_FLAGS="-march=x86-64 -mtune=generic" \
            -DEVUI_BUILD_LINUX_PRESENTER=ON \
            -DBUILD_TESTING=ON
        cmake --build build/linux-amd64
        ctest --test-dir build/linux-amd64 --output-on-failure

        cp -f build/linux-amd64/evui-tesla-presenter /work/dist/evui-tesla/bin/evui-tesla-presenter
        cp -f build/linux-amd64/evui-qtcar-verify /work/dist/evui-tesla/bin/evui-qtcar-verify
        cp -f build/linux-amd64/libEvuiQtCarView.so.1 /work/dist/evui-tesla/apps/EVUIView/libEvuiQtCarView.so
        cp -f apps/EVUIView/app.conf /work/dist/evui-tesla/apps/EVUIView/app.conf

        strip -s /work/dist/evui-tesla/bin/evui-tesla-presenter \
                 /work/dist/evui-tesla/bin/evui-qtcar-verify \
                 /work/dist/evui-tesla/bin/evui-tesla-daemon
        strip --strip-unneeded /work/dist/evui-tesla/apps/EVUIView/libEvuiQtCarView.so

        echo "--- ELF Audit ---"
        file /work/dist/evui-tesla/bin/evui-tesla-daemon \
             /work/dist/evui-tesla/bin/evui-tesla-presenter \
             /work/dist/evui-tesla/bin/evui-qtcar-verify \
             /work/dist/evui-tesla/apps/EVUIView/libEvuiQtCarView.so
        echo "--- Exported symbols of libEvuiQtCarView.so ---"
        nm -D --defined-only /work/dist/evui-tesla/apps/EVUIView/libEvuiQtCarView.so
        echo "--- Smoke Check inside linux/amd64 ---"
        /work/dist/evui-tesla/bin/evui-tesla-daemon --version
        /work/dist/evui-tesla/bin/evui-tesla-presenter --version
        /work/dist/evui-tesla/bin/evui-qtcar-verify --version
    '

mkdir -p "$DIST_DIR/scripts" "$DIST_DIR/profiles" "$DIST_DIR/licenses"
# 字体和拼音词库编进了守护进程，许可要求随附声明。
cp -f "$REPO_ROOT/evui-core/crates/evui-tesla-daemon/assets/"{NotoSansSC-OFL,pinyin-LICENSE}.txt "$DIST_DIR/licenses/"
cp -f "$SCRIPT_DIR/car/"*.sh "$DIST_DIR/scripts/"
cp -f "$TESLA_NATIVE_DIR/profiles/infoz-2026.26.300.12.cmake" "$DIST_DIR/profiles/"
chmod 755 "$DIST_DIR/scripts/"*.sh "$SCRIPT_DIR/deploy_to_car.sh"

TARBALL="$TESLA_NATIVE_DIR/dist/evui-tesla-linux-amd64.tar.gz"
if [ "$(uname -s)" = "Darwin" ]; then
    COPYFILE_DISABLE=1 tar --no-xattrs --no-mac-metadata -czf "$TARBALL" -C "$TESLA_NATIVE_DIR/dist" evui-tesla
else
    tar -czf "$TARBALL" -C "$TESLA_NATIVE_DIR/dist" evui-tesla
fi
echo "Packaged deployment archive: $TARBALL"
ls -lh "$DIST_DIR/bin" "$TARBALL"
