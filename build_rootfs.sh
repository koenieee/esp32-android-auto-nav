#!/bin/bash
set -e

echo "🚀 Rebuilding rootfs only..."
# Force rebuild of rootfs to pick up overlay changes
./build_with_docker.sh make rootfs-ext2
./build_with_docker.sh make
