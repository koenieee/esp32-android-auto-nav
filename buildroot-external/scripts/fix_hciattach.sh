#!/bin/sh
set -e

# This script is called as a post-build script by Buildroot
# Arg 1 is TARGET_DIR

TARGET_DIR=$1
BUILD_DIR="$(dirname $(dirname $TARGET_DIR))/build"

echo "🛠️  Running fix_hciattach.sh for target: $TARGET_DIR"

if [ ! -f "$TARGET_DIR/usr/bin/hciattach" ]; then
    echo "⚠️  hciattach missing in target, searching in $BUILD_DIR..."
    
    # find hciattach in the build output directory
    HOST_HCIATTACH=$(find $BUILD_DIR -name "hciattach" -type f -executable 2>/dev/null | grep "/tools/hciattach" | head -n 1)
    
    if [ -n "$HOST_HCIATTACH" ]; then
        # Copy to target/usr/bin
        cp "$HOST_HCIATTACH" "$TARGET_DIR/usr/bin/hciattach"
        chmod +x "$TARGET_DIR/usr/bin/hciattach"
        echo "✅ Copied $HOST_HCIATTACH to $TARGET_DIR/usr/bin/hciattach"
    else
        echo "❌ Could not find compiled hciattach binary. BlueZ build might have failed or skipped tools."
    fi
else
    echo "✅ hciattach already exists in target"
fi
