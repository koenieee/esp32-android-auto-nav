#!/bin/bash
# Wrapper to run the build inside Docker

IMAGE_NAME="pi-headunit-builder"

# Build the builder image
echo "🐳 Building Docker image..."
DOCKER_BUILDKIT=0 docker build -t $IMAGE_NAME .

# Run the build
# We mount the current directory to /build so artifacts are saved to host
echo "🚀 Starting build in container..."

if [ $# -eq 0 ]; then
    CMD="./build_image.sh"
else
    CMD="$@"
fi

docker run --rm \
    -v "$(pwd):/build" \
    -u $(id -u):$(id -g) \
    $IMAGE_NAME $CMD
