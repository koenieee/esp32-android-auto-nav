#!/bin/bash
# Wrapper to run the build inside Docker

IMAGE_NAME="pi-headunit-builder"

# Build the builder image
echo "🐳 Building Docker image..."
DOCKER_BUILDKIT=0 docker build -t $IMAGE_NAME .

# Run the build
# We mount the current directory to /build so artifacts are saved to host
echo "🚀 Starting build in container..."
docker run --rm -it \
    -v "$(pwd):/build" \
    -u $(id -u):$(id -g) \
    $IMAGE_NAME ./build_image.sh
