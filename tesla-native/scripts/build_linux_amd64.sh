#!/usr/bin/env bash
# Cross-compile Tesla INFOZ (`linux/amd64`) deployment bundle:
# 1) `evui-tesla-daemon`    (100% static x86_64-unknown-linux-musl, zero glibc/C deps, baseline x86-64 ISA)
# 2) `evui-tesla-presenter` (firmware-agnostic C++20 x86_64 VA-API -> X11 + PipeWire presenter)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
TESLA_NATIVE_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$TESLA_NATIVE_DIR/.." && pwd)"
DIST_DIR="$TESLA_NATIVE_DIR/dist/evui-tesla"

rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR/bin"
# 编进程序里的源码路径不带上这台电脑的用户目录。
REMAP="--remap-path-prefix=$REPO_ROOT=/evui --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"

echo "[1/3] Ensuring linux/amd64 builder image (local/evui-tesla-builder:noble-3)..."
if ! docker image inspect local/evui-tesla-builder:noble-3 >/dev/null 2>&1; then
    docker build --platform linux/amd64 -t local/evui-tesla-builder:noble-3 -f "$TESLA_NATIVE_DIR/Dockerfile.builder" "$TESLA_NATIVE_DIR"
fi

echo "[2/3] Building static Rust daemon (x86_64-unknown-linux-musl)..."
RUST_LLD="$(find "${RUSTUP_HOME:-$HOME/.rustup}" -name "rust-lld" 2>/dev/null | head -n 1 || true)"
if [ -n "$RUST_LLD" ] && [ "$(uname -s)" = "Darwin" ]; then
    mkdir -p "$TESLA_NATIVE_DIR/build/toolchain"
    ln -sf "$RUST_LLD" "$TESLA_NATIVE_DIR/build/toolchain/ld.lld"
    MUSL_INC="$TESLA_NATIVE_DIR/build/toolchain/musl-include"
    if [ ! -f "$MUSL_INC/stddef.h" ]; then
        mkdir -p "$MUSL_INC"
        docker run --rm --platform linux/amd64 -v "$MUSL_INC:/out" local/evui-tesla-builder:noble-3 \
            bash -c 'cp -a /usr/include/x86_64-linux-musl/. /out/'
    fi
    MUSL_AR="$(find "${RUSTUP_HOME:-$HOME/.rustup}" /opt/homebrew /usr/local -name "llvm-ar" 2>/dev/null | head -n 1 || true)"
    [ -n "$MUSL_AR" ] || MUSL_AR="$(command -v ar)"
    (
        cd "$REPO_ROOT/evui-core"
        CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-/usr/bin/clang}" \
        AR_x86_64_unknown_linux_musl="${AR_x86_64_unknown_linux_musl:-$MUSL_AR}" \
        CFLAGS_x86_64_unknown_linux_musl="${CFLAGS_x86_64_unknown_linux_musl:---target=x86_64-unknown-linux-musl -isystem $MUSL_INC}" \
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

echo "[3/3] Compiling firmware-agnostic evui-tesla-presenter..."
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

        strip -s /work/dist/evui-tesla/bin/evui-tesla-presenter \
                 /work/dist/evui-tesla/bin/evui-tesla-daemon

        echo "--- ELF Audit ---"
        file /work/dist/evui-tesla/bin/evui-tesla-daemon \
             /work/dist/evui-tesla/bin/evui-tesla-presenter
        echo "--- Smoke Check inside linux/amd64 ---"
        /work/dist/evui-tesla/bin/evui-tesla-daemon --version
        /work/dist/evui-tesla/bin/evui-tesla-presenter --version
    '

mkdir -p "$DIST_DIR/licenses"
# 字体和拼音词库编进了守护进程，许可要求随附声明。
cp -f "$REPO_ROOT/evui-core/crates/evui-tesla-daemon/assets/"{NotoSansSC-OFL,pinyin-LICENSE}.txt "$DIST_DIR/licenses/"

TARBALL="$TESLA_NATIVE_DIR/dist/evui-tesla-linux-amd64.tar.gz"
if [ "$(uname -s)" = "Darwin" ]; then
    COPYFILE_DISABLE=1 tar --no-xattrs --no-mac-metadata -czf "$TARBALL" -C "$TESLA_NATIVE_DIR/dist" evui-tesla
else
    tar -czf "$TARBALL" -C "$TESLA_NATIVE_DIR/dist" evui-tesla
fi

echo "=== Build Complete ==="
ls -lh "$DIST_DIR/bin/"* "$TARBALL"
