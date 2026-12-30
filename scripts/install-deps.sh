#!/bin/bash
# Installs what it takes to build and run ShareThing on Fedora, including Fedora Asahi Remix.
set -euo pipefail
sudo=()
[ "$(id -u)" = 0 ] || sudo=(sudo)
"${sudo[@]}" dnf install -y rust cargo gcc pkgconf-pkg-config gtk4-devel fontconfig-devel \
  rpm-build avahi poppler-utils /usr/bin/ffmpeg
