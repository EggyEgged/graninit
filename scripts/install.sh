#!/bin/sh
# Safe installer for graninit.
#
# Installs the binary to /usr/local/sbin/graninit (or PREFIX) and optionally
# populates /etc/graninit from examples/, then runs `graninit check`.
# Does NOT overwrite /sbin/init unless --replace-init is explicitly passed.
set -eu

HERE="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${GRANINIT_BIN:-$HERE/target/x86_64-unknown-none/release/graninit}"
PREFIX="${PREFIX:-/usr/local}"
INSTALL_EXAMPLES=0
REPLACE_INIT=0

for arg in "$@"; do
    case "$arg" in
        --examples) INSTALL_EXAMPLES=1 ;;
        --replace-init) REPLACE_INIT=1 ;;
        -h|--help)
            echo "usage: $0 [--examples] [--replace-init]"
            echo "  --examples      copy example config to /etc/graninit if absent"
            echo "  --replace-init  point /sbin/init and poweroff/reboot/halt symlinks at graninit"
            exit 0
            ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

if [ ! -x "$BIN" ]; then
    echo "missing binary: $BIN (build with: cargo build --release)" >&2
    exit 1
fi

install -Dm755 "$BIN" "$PREFIX/sbin/graninit"
ln -sf graninit "$PREFIX/sbin/graninitctl"
echo "installed $PREFIX/sbin/graninit"

if [ "$INSTALL_EXAMPLES" -eq 1 ]; then
    mkdir -p /etc/graninit/services.d /etc/graninit/shutdown.d /var/log/graninit
    if [ ! -f /etc/graninit/graninit.conf ]; then
        install -m644 "$HERE/examples/graninit.conf" /etc/graninit/graninit.conf
        echo "installed /etc/graninit/graninit.conf"
    fi
    for f in "$HERE"/examples/services.d/*.gran; do
        base="$(basename "$f")"
        if [ ! -f "/etc/graninit/services.d/$base" ]; then
            install -m644 "$f" "/etc/graninit/services.d/$base"
            echo "installed /etc/graninit/services.d/$base"
        fi
    done
fi

echo "running kernel selftest..."
"$PREFIX/sbin/graninit" selftest

if [ -d /etc/graninit ]; then
    echo "validating /etc/graninit..."
    "$PREFIX/sbin/graninit" check || true
fi

if [ "$REPLACE_INIT" -eq 1 ]; then
    install -Dm755 "$BIN" /sbin/graninit
    ln -sfn /sbin/graninit /sbin/init
    for cmd in poweroff reboot halt kexec; do
        ln -sfn /sbin/graninit "/sbin/$cmd"
    done
    echo "updated /sbin/init -> /sbin/graninit"
else
    echo ""
    echo "Safe trial boot (recommended first):"
    echo "  Add 'init=$PREFIX/sbin/graninit' to your bootloader kernel cmdline for one boot."
    echo "  If anything goes wrong, reboot normally or pass 'init=$PREFIX/sbin/graninit graninit.rescue'."
fi
