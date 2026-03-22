#!/bin/bash
#
# Incremental build script for Pi Head Unit
#
# Usage:
#   ./build_incremental.sh          # Rebuild pi-headunit + regenerate image
#   ./build_incremental.sh full     # Full rebuild (all packages)
#   ./build_incremental.sh rust     # Only rebuild Rust binary + image
#   ./build_incremental.sh image    # Only regenerate image from existing target
#   ./build_incremental.sh wifi     # Rebuild wpa_supplicant + image
#   ./build_incremental.sh kernel   # Rebuild kernel + image
#

set -e

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR"

MODE="${1:-rust}"

log() {
    echo ""
    echo "=== $1 ==="
    echo ""
}

build() {
    ./build_with_docker.sh make -C buildroot "$@"
}

rebuild_image() {
    log "Regenerating SD card image"
    # Delete image stamps to force regeneration
    rm -rf buildroot/output/images/sdcard.img
    rm -rf buildroot/output/images/boot.vfat
    rm -rf buildroot/output/images/rootfs.ext2
    rm -rf buildroot/output/images/rootfs.ext4
    find buildroot/output/build -name ".stamp_images_installed" -delete 2>/dev/null || true
    build
}

case "$MODE" in
    rust)
        log "Incremental build: Rust binary + image"
        build pi-headunit-dirclean
        rebuild_image
        ;;
    image)
        log "Regenerating image only (no recompilation)"
        rebuild_image
        ;;
    wifi)
        log "Rebuilding wpa_supplicant + image"
        build wpa_supplicant-dirclean
        rebuild_image
        ;;
    kernel)
        log "Rebuilding kernel + image"
        build linux-rebuild
        rebuild_image
        ;;
    full)
        log "Full rebuild"
        build
        ;;
    *)
        echo "Usage: $0 {rust|image|wifi|kernel|full}"
        echo ""
        echo "  rust    - Rebuild pi-headunit Rust binary + image (default)"
        echo "  image   - Regenerate image from existing target (overlay changes)"
        echo "  wifi    - Rebuild wpa_supplicant + image"
        echo "  kernel  - Rebuild kernel + image"
        echo "  full    - Full Buildroot rebuild"
        exit 1
        ;;
esac

SIZE=$(ls -lh buildroot/output/images/sdcard.img 2>/dev/null | awk '{print $5}')
echo ""
echo "✓ Build complete: buildroot/output/images/sdcard.img ($SIZE)"
echo ""
