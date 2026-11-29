#!/bin/sh
# Builds ~/.cache/graninit-bench/debbench: a minimal Ubuntu 24.04 rootfs
# hosting systemd and sysvinit side by side with graninit. Nothing touches the host.
set -eu

ROOT="${GRANINIT_BENCH_DEB:-$HOME/.cache/graninit-bench/debbench}"
TARBALL="ubuntu-base-24.04.4-base-amd64.tar.gz"
URL="https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/${TARBALL}"
CACHE="${GRANINIT_BENCH_CACHE:-$HOME/.cache/graninit-bench/downloads}"
HERE="$(cd "$(dirname "$0")" && pwd)"

if [ "$(id -u)" -ne 0 ]; then
    echo "setup_debbench.sh must run as root (for chroot apt-get)" >&2
    exit 2
fi

mkdir -p "$ROOT" "$CACHE"
if [ ! -f "$CACHE/$TARBALL" ]; then
    curl -fsSL "$URL" -o "$CACHE/$TARBALL"
fi

if [ ! -x "$ROOT/usr/bin/apt-get" ]; then
    tar -xzf "$CACHE/$TARBALL" -C "$ROOT"
fi

cp /etc/resolv.conf "$ROOT/etc/resolv.conf" 2>/dev/null || printf 'nameserver 1.1.1.1\n' > "$ROOT/etc/resolv.conf"

# Install systemd without starting daemons during apt-get.
mkdir -p "$ROOT/usr/sbin"
cat > "$ROOT/usr/sbin/policy-rc.d" <<'EOF'
#!/bin/sh
exit 101
EOF
chmod +x "$ROOT/usr/sbin/policy-rc.d"

DEBIAN_FRONTEND=noninteractive unshare --mount --propagation private /bin/sh -c '
    set -e
    ROOT="'"$ROOT"'"
    mkdir -p "$ROOT/proc" "$ROOT/dev" "$ROOT/tmp"
    chmod 1777 "$ROOT/tmp"
    mount -t proc proc "$ROOT/proc"
    mount --bind /dev "$ROOT/dev"
    chroot "$ROOT" /bin/sh -c "
        apt-get update -qq &&
        apt-get install -y --no-install-recommends systemd systemd-sysv dbus
    "
    mkdir -p "$ROOT/usr/libexec/granbench"
    chroot "$ROOT" /bin/sh -c "
        cd /tmp &&
        if apt-get download sysvinit-core 2>/dev/null; then
            dpkg-deb -x sysvinit-core_*.deb /tmp/sysv-extract &&
            cp /tmp/sysv-extract/sbin/init /usr/libexec/granbench/sysvinit-init &&
            cp /tmp/sysv-extract/sbin/telinit /usr/libexec/granbench/telinit &&
            rm -rf /tmp/sysv-extract /tmp/sysvinit-core_*.deb
        fi &&
        apt-get clean
    "
'
rm -f "$ROOT/usr/sbin/policy-rc.d"

# Ensure /bin/graninit and benchmark directories exist.
cp "$HERE/../target/x86_64-unknown-none/release/graninit" "$ROOT/bin/graninit"
mkdir -p "$ROOT/marks" "$ROOT/proc" "$ROOT/sys" "$ROOT/dev" "$ROOT/run" "$ROOT/tmp"
chmod 1777 "$ROOT/tmp"

echo "debbench ready: $ROOT"
