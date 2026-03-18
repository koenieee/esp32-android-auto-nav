#!/bin/bash
set -e

IMAGE_PATH="buildroot/output/images/rootfs.ext2"
MOUNT_POINT="/mnt/pi-root"

# Check if image exists
if [ ! -f "$IMAGE_PATH" ]; then
    echo "❌ Image not found at $IMAGE_PATH"
    echo "   Wait for the build to complete first."
    exit 1
fi

# Ensure mount point exists
if [ ! -d "$MOUNT_POINT" ]; then
    sudo mkdir -p "$MOUNT_POINT"
fi

# Cleanup on exit
function cleanup {
    echo "🧹 Unmounting..."
    sudo umount "$MOUNT_POINT" || true
}
trap cleanup EXIT

echo "📂 Mounting image..."
sudo mount -o loop "$IMAGE_PATH" "$MOUNT_POINT"

# Copy QEMU static binary so we can run ARM binaries
if [ -f /usr/bin/qemu-aarch64-static ]; then
    echo "🔧 Copying QEMU static binary..."
    sudo cp /usr/bin/qemu-aarch64-static "$MOUNT_POINT/usr/bin/"
else
    echo "⚠️  qemu-aarch64-static not found on host. Installing..."
    sudo apt-get update && sudo apt-get install -y qemu-user-static
    sudo cp /usr/bin/qemu-aarch64-static "$MOUNT_POINT/usr/bin/"
fi

echo "🚀 Entering Pi environment..."
echo "   (Type 'exit' to return to host)"
echo "---------------------------------------------------"

# Chroot into the image
sudo chroot "$MOUNT_POINT" /bin/sh

echo "---------------------------------------------------"
echo "✅ Session ended."
