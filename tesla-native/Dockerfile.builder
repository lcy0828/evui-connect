# Ubuntu 24.04 (Noble) matches Tesla INFOZ 2026.26.300.12 SONAMEs:
# - libavcodec.so.60 (FFmpeg 6.1)
# - libavutil.so.58
# - libva.so.2 / libva-x11.so.2
# - libX11.so.6
# - glibc 2.39 (<= Tesla's glibc 2.41)
FROM --platform=linux/amd64 ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    cmake \
    ninja-build \
    pkg-config \
    musl-tools \
    binutils \
    file \
    libavcodec-dev \
    libavutil-dev \
    libswresample-dev \
    libasound2-dev \
    libopus-dev \
    libva-dev \
    libx11-dev \
    libxext-dev \
    libxi-dev \
    && rm -rf /var/lib/apt/lists/*
