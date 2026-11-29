#!/bin/sh
# Builds ~/.cache/graninit-bench/alpinebench: a minimal Alpine Linux rootfs
# hosting OpenRC (openrc-init + supervise-daemon) and BusyBox init side by
# side with graninit. Nothing touches the host.
set -eu

ROOT="${GRANINIT_BENCH_ALPINE:-$HOME/.cache/graninit-bench/alpinebench}"
ALPINE_VER="${ALPINE_VER:-3.21.3}"
ALPINE_BRANCH="v${ALPINE_VER%.*}"
TARBALL="alpine-minirootfs-${ALPINE_VER}-x86_64.tar.gz"
URL="https://dl-cdn.alpinelinux.org/alpine/${ALPINE_BRANCH}/releases/x86_64/${TARBALL}"
CACHE="${GRANINIT_BENCH_CACHE:-$HOME/.cache/graninit-bench/downloads}"
HERE="$(cd "$(dirname "$0")" && pwd)"

mkdir -p "$ROOT" "$CACHE"
if [ ! -f "$CACHE/$TARBALL" ]; then
    curl -fsSL "$URL" -o "$CACHE/$TARBALL"
fi

tar -xzf "$CACHE/$TARBALL" -C "$ROOT"
cp /etc/resolv.conf "$ROOT/etc/resolv.conf" 2>/dev/null || printf 'nameserver 1.1.1.1\n' > "$ROOT/etc/resolv.conf"

# Install OpenRC inside the rootfs via apk-static or chroot apk.
if [ "$(id -u)" -eq 0 ]; then
    chroot "$ROOT" /sbin/apk add --no-cache openrc
else
    echo "NOTE: run 'doas chroot $ROOT /sbin/apk add --no-cache openrc' to install openrc" >&2
fi

cp "$HERE/../target/x86_64-unknown-none/release/graninit" "$ROOT/bin/graninit"
mkdir -p "$ROOT/marks" "$ROOT/proc" "$ROOT/sys" "$ROOT/dev" "$ROOT/run" "$ROOT/tmp" "$ROOT/etc/runlevels/default"
chmod 1777 "$ROOT/tmp"

echo "alpinebench ready: $ROOT"
