# What the Linux player is built in: old enough (glibc 2.35) for its AppImage
# to run on distributions from 2022 on, new enough for WebKitGTK 4.1.
FROM ubuntu:22.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates cmake curl desktop-file-utils file git libasound2-dev \
    libgtk-3-dev librsvg2-dev libssl-dev libudev-dev libwebkit2gtk-4.1-dev libxkbcommon-x11-0 \
    patchelf pkg-config squashfs-tools wget xdg-utils zsync \
    gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rust CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable && chmod -R a+rwX /opt/rust /opt/cargo
