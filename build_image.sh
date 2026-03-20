#!/bin/bash
set -e

# Sanitize PATH to remove spaces (Buildroot fails with spaces in PATH)
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# Configuration
BUILDROOT_VERSION="2024.02"
BUILDROOT_DIR="buildroot"
EXTERNAL_TREE="$(pwd)/buildroot-external"
DEFCONFIG="pi_headunit_defconfig"

# Check for disk space (Buildroot needs ~5-10GB)
AVAILABLE_SPACE_KB=$(df -k . | awk 'NR==2 {print $4}')
REQUIRED_SPACE_KB=5242880 # 5GB

# Skip space check if SKIP_SPACE_CHECK is set
if [ -z "$SKIP_SPACE_CHECK" ]; then
    if [ "$AVAILABLE_SPACE_KB" -lt "$REQUIRED_SPACE_KB" ]; then
        echo "❌ Error: Not enough disk space."
        echo "   Available: $(($AVAILABLE_SPACE_KB / 1024)) MB"
        echo "   Required:  $(($REQUIRED_SPACE_KB / 1024)) MB"
        echo "   Buildroot builds are large. Please free up space or run this on a larger host."
        exit 1
    fi
fi

echo "=== Pi Head Unit Build Script ==="
echo "Buildroot Version: $BUILDROOT_VERSION"
echo "External Tree:     $EXTERNAL_TREE"

# 1. Clone Buildroot if missing
if [ ! -d "$BUILDROOT_DIR" ]; then
    echo "⬇️  Cloning Buildroot..."
    git clone -c core.autocrlf=false -c core.eol=lf --depth 1 --branch $BUILDROOT_VERSION https://git.buildroot.net/buildroot $BUILDROOT_DIR
else
    echo "✅ Buildroot directory exists."
    
    # Check for CRLF line endings in a known script
    if grep -q $'\r' "$BUILDROOT_DIR/support/scripts/setlocalversion" 2>/dev/null; then
        echo "❌ Error: CRLF line endings detected in buildroot."
        echo "   This usually happens when cloning on Windows without proper settings."
        echo "   Please delete the '$BUILDROOT_DIR' directory and run this script again."
        exit 1
    fi
fi

cd $BUILDROOT_DIR

# 2. Configure
echo "⚙️  Configuring..."
rm -f .config
make BR2_EXTERNAL="$EXTERNAL_TREE" $DEFCONFIG

# 3. Build
echo "🏗️  Building (this will take a long time)..."
echo "   Logs are being written to build.log"
# We run make but don't fail immediately if it takes too long, 
# though in this script we just run it blocking.
export FORCE_UNSAFE_CONFIGURE=1
# Stop on error
set -e
set -o pipefail
make 2>&1 | tee -a build.log

echo "✅ Build complete!"
echo "   Image: output/images/sdcard.img"
