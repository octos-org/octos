# Enterprise multi-tenant OctoSpace / Octos sandbox image.
# Compatible with Kiri (`kiri build -f deploy/sandbox.Dockerfile -t octos-sandbox:latest .`),
# Docker Engine, containerd, Kata Containers, and gVisor.
#
# Security design:
# - Non-root user (`octos:1000`) with read-only rootfs compatibility (`HOME=/tmp`, `TMPDIR=/tmp`).
# - No credentials, SSH keys, Docker CLI, or sudo installed.
# - Includes Python data/Office stack, LibreOffice headless + CJK/Latin fonts, Poppler, Node, git, ripgrep.

FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive \
    LANG=C.UTF-8 \
    LC_ALL=C.UTF-8 \
    PYTHONDONTWRITEBYTECODE=1 \
    PIP_NO_CACHE_DIR=1

RUN apt-get update && apt-get install -y --no-install-recommends \
      bash \
      ca-certificates \
      curl \
      fonts-inter \
      fonts-noto-cjk \
      git \
      jq \
      libreoffice-calc \
      libreoffice-impress \
      libreoffice-writer \
      nodejs \
      npm \
      pandoc \
      poppler-utils \
      python3 \
      python3-matplotlib \
      python3-numpy \
      python3-openpyxl \
      python3-pandas \
      python3-pil \
      python3-pip \
      python3-venv \
      ripgrep \
    && pip3 install --break-system-packages \
      python-docx \
      python-pptx \
      pypdf \
    && fc-cache -f \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* /tmp/* /var/tmp/*

RUN groupadd -g 1000 octos \
    && useradd -m -u 1000 -g 1000 -s /bin/bash octos \
    && mkdir -p /workspace \
    && chown 1000:1000 /workspace

USER 1000:1000
WORKDIR /workspace
