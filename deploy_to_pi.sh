#!/bin/bash
set -e

# Configuration
IMAGE_NAME="pi-headunit-builder"
PI_HOST="192.168.1.100"  # CHANGE THIS to your Pi's IP
PI_USER="root"
BIN_NAME="pi-headunit"
REMOTE_PATH="/usr/bin/$BIN_NAME"

BUILD_ONLY=false
WATCH_LOGS=false
DEBUG_BUILD=false

# Parse arguments
while [[ "$#" -gt 0 ]]; do
    case $1 in
        -b|--build-only) BUILD_ONLY=true ;;
        -w|--watch) WATCH_LOGS=true ;;
        -d|--debug) DEBUG_BUILD=true ;;
        *) echo "Unknown parameter passed: $1"; exit 1 ;;
    esac
    shift
done

echo "🔨 Building $BIN_NAME for aarch64..."

BUILD_TYPE="release"
BUILD_FLAG="--release"

if [ "$DEBUG_BUILD" = true ]; then
    BUILD_TYPE="debug"
    BUILD_FLAG=""
    echo "   (Debug build)"
else
    echo "   (Release build - optimized)"
fi

# Use Docker for compilation if available
if command -v docker &> /dev/null; then
    echo "🐳 Using Docker for compilation..."
    
    # Check if toolchain exists from build_image.sh
    if [ ! -f "buildroot/output/host/bin/cargo" ]; then
        echo "❌ Buildroot toolchain not found in buildroot/output/host/bin/"
        echo "   Please run ./build_with_docker.sh first to build the toolchain."
        exit 1
    fi

    docker run --rm \
        -v "$(pwd):/build" \
        -w /build/pi-headunit \
        -e PATH="/build/buildroot/output/host/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
        -e CARGO_HOME="/build/.cargo" \
        -e CC_x86_64_unknown_linux_gnu="gcc" \
        -e CXX_x86_64_unknown_linux_gnu="g++" \
        -e CC_aarch64_unknown_linux_gnu="aarch64-buildroot-linux-gnu-gcc" \
        -e CXX_aarch64_unknown_linux_gnu="aarch64-buildroot-linux-gnu-g++" \
        -e AR_aarch64_unknown_linux_gnu="aarch64-buildroot-linux-gnu-ar" \
        -e RUSTFLAGS="-C linker=aarch64-buildroot-linux-gnu-gcc" \
        -e CFLAGS_aarch64_unknown_linux_gnu="-march=armv8-a+crc+crypto" \
        -e PKG_CONFIG_PATH="/build/buildroot/output/host/aarch64-buildroot-linux-gnu/sysroot/usr/lib/pkgconfig" \
        -e PKG_CONFIG_SYSROOT_DIR="/build/buildroot/output/host/aarch64-buildroot-linux-gnu/sysroot" \
        -e BINDGEN_EXTRA_CLANG_ARGS="--sysroot /build/buildroot/output/host/aarch64-buildroot-linux-gnu/sysroot --target=aarch64-linux-gnu" \
        $IMAGE_NAME \
        cargo build $BUILD_FLAG --target aarch64-unknown-linux-gnu

    BIN_PATH="target/aarch64-unknown-linux-gnu/$BUILD_TYPE/$BIN_NAME"
    
elif command -v cross &> /dev/null; then
    cross build $BUILD_FLAG --target aarch64-unknown-linux-gnu --manifest-path pi-headunit/Cargo.toml
    BIN_PATH="pi-headunit/target/aarch64-unknown-linux-gnu/$BUILD_TYPE/$BIN_NAME"
else
    echo "⚠️  'cross' not found. Using cargo with aarch64-unknown-linux-gnu target."
    echo "   Install target: rustup target add aarch64-unknown-linux-gnu"
    echo "   You may need a linker (gcc-aarch64-linux-gnu)."
    cargo build $BUILD_FLAG --target aarch64-unknown-linux-gnu --manifest-path pi-headunit/Cargo.toml
    BIN_PATH="pi-headunit/target/aarch64-unknown-linux-gnu/$BUILD_TYPE/$BIN_NAME"
fi

if [ "$BUILD_ONLY" = true ]; then
    echo "✅ Build complete! (Skipping deployment)"
    exit 0
fi

echo "🚀 Deploying to $PI_HOST..."
# Stop service, upload, restart
ssh $PI_USER@$PI_HOST "if command -v systemctl >/dev/null; then systemctl stop pi-headunit || true; else /etc/init.d/S99piheadunit stop || true; fi"
scp $BIN_PATH $PI_USER@$PI_HOST:$REMOTE_PATH
ssh $PI_USER@$PI_HOST "chmod +x $REMOTE_PATH && if command -v systemctl >/dev/null; then systemctl start pi-headunit; else /etc/init.d/S99piheadunit start; fi"

echo "✅ Deployed and restarted!"
echo "📜 Logs:"
if [ "$WATCH_LOGS" = true ]; then
    ssh $PI_USER@$PI_HOST "if command -v journalctl >/dev/null; then journalctl -u pi-headunit -f; else tail -f /var/log/messages; fi"
else
    ssh $PI_USER@$PI_HOST "if command -v journalctl >/dev/null; then journalctl -u pi-headunit -n 20 --no-pager; else tail -n 20 /var/log/messages; fi"
fi
