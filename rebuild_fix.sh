#!/bin/bash
set -e
echo "Cleaning bluez5_utils and pi-headunit..."
./build_with_docker.sh make -C buildroot bluez5_utils-dirclean
./build_with_docker.sh make -C buildroot pi-headunit-dirclean
./build_with_docker.sh make -C buildroot host-protobuf-dirclean
./build_with_docker.sh make -C buildroot protobuf-dirclean

echo "Rebuilding rootfs (picks up overlay changes: init scripts, firmware)..."
./build_with_docker.sh make -C buildroot rootfs-ext2-dirclean

echo "Full rebuild..."
./build_with_docker.sh make -C buildroot
