FROM --platform=linux/amd64 local/evui-tesla-builder:noble-2
RUN apt-get update && apt-get install -y --no-install-recommends xvfb xdotool imagemagick x11-utils x11-apps ffmpeg procps dbus && rm -rf /var/lib/apt/lists/*
