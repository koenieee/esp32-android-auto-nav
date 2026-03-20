FROM debian:bookworm

ENV DEBIAN_FRONTEND=noninteractive

# Install Buildroot dependencies
# Based on Buildroot manual requirements
RUN apt-get update && apt-get install -y \
    build-essential \
    bash \
    bc \
    binutils \
    build-essential \
    bzip2 \
    clang \
    libclang-dev \
    cpio \
    g++ \
    gcc \
    git \
    gzip \
    kmod \
    locales \
    make \
    ncurses-dev \
    perl \
    patch \
    python3 \
    python3-dev \
    rsync \
    sed \
    tar \
    unzip \
    wget \
    file \
    gawk \
    golang \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

# Set locale
RUN sed -i -e 's/# en_US.UTF-8 UTF-8/en_US.UTF-8 UTF-8/' /etc/locale.gen && \
    locale-gen
ENV LANG=en_US.UTF-8
ENV LANGUAGE=en_US:en
ENV LC_ALL=en_US.UTF-8

# Create working directory
WORKDIR /build

# Default command
CMD ["./build_image.sh"]
