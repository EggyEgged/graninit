#!/bin/sh
# Safe installer for graninit.
#
# Installs the binary to /usr/local/sbin/graninit (or PREFIX) and optionally
# populates /etc/graninit from examples/, then runs `graninit check`.
# Does NOT overwrite /sbin/init unless --replace-init is explicitly passed.
#
# --replace-init targets Void Linux (and Granola Linux, which is built on it);
# see "Distribution compatibility" in README.md for exactly what it assumes.
# It manages only /sbin/{init,poweroff,reboot,halt,shutdown}. It never touches
# /sbin/kexec: that is kexec-tools, which loads the kernel `reboot --kexec` boots.
set -eu

HERE="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${GRANINIT_BIN:-$HERE/target/x86_64-unknown-none/release/graninit}"
PREFIX="${PREFIX:-/usr/local}"
# Where the init and power-command links go. On Void /sbin is a symlink to
# /usr/bin, so these land on files owned by the runit-void package.
SBIN="${SBINDIR:-/sbin}"
OS_RELEASE="${OS_RELEASE:-/etc/os-release}"
INSTALL_EXAMPLES=0
REPLACE_INIT=0
ANY_DISTRO=0
POWER_CMDS="poweroff reboot halt shutdown"

for arg in "$@"; do
    case "$arg" in
        --examples) INSTALL_EXAMPLES=1 ;;
        --replace-init) REPLACE_INIT=1 ;;
        --any-distro) ANY_DISTRO=1 ;;
        -h|--help)
            echo "usage: $0 [--examples] [--replace-init [--any-distro]]"
            echo "  --examples      copy example config to /etc/graninit if absent"
            echo "  --replace-init  point $SBIN/init and $SBIN/{$(echo $POWER_CMDS | tr ' ' ,)} at graninit"
            echo "                  (Void/Granola Linux only; see README.md 'Distribution compatibility')"
            echo "  --any-distro    allow --replace-init on a distribution other than Void/Granola"
            exit 0
            ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

# Whether os-release names Void or Granola (as ID or in ID_LIKE).
is_void_like() {
    [ -r "$OS_RELEASE" ] || return 1
    (
        ID="" ID_LIKE=""
        # shellcheck disable=SC1090
        . "$OS_RELEASE"
        for id in $ID $ID_LIKE; do
            case "$id" in void|granola) exit 0 ;; esac
        done
        exit 1
    )
}

if [ "$REPLACE_INIT" -eq 1 ] && [ "$ANY_DISTRO" -eq 0 ] && ! is_void_like; then
    echo "refusing --replace-init: $OS_RELEASE does not name Void or Granola Linux." >&2
    echo "install.sh assumes Void's layout (see README.md 'Distribution compatibility')." >&2
    echo "Re-run with --any-distro once you have checked those assumptions hold here." >&2
    exit 1
fi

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
    install -Dm755 "$BIN" "$SBIN/graninit"
    # Keep runit's own halt as halt.runit: `poweroff`/`reboot` hand off to it
    # when the machine was booted with runit as a fallback init.
    if [ -f "$SBIN/halt" ] && [ ! -L "$SBIN/halt" ] && [ ! -e "$SBIN/halt.runit" ]; then
        cp -p "$SBIN/halt" "$SBIN/halt.runit"
        echo "kept the previous $SBIN/halt as $SBIN/halt.runit"
    fi
    ln -sfn "$SBIN/graninit" "$SBIN/init"
    for cmd in $POWER_CMDS; do
        ln -sfn "$SBIN/graninit" "$SBIN/$cmd"
    done
    echo "updated $SBIN/init -> $SBIN/graninit (and $POWER_CMDS)"
    case "$(readlink "$SBIN/kexec" 2>/dev/null || true)" in
    graninit|*/graninit)
        echo "" >&2
        echo "WARNING: $SBIN/kexec is a link to graninit left by an older install.sh," >&2
        echo "  which replaced kexec-tools. Reinstall it (on Void: xbps-install -f kexec-tools)." >&2
        echo "  To kexec: 'kexec -l <kernel> ...' then 'reboot --kexec'." >&2
        ;;
    esac
    if is_void_like; then
        echo ""
        echo "Note: these links replace files owned by the runit-void package; an update"
        echo "of runit-void restores them (and with them runit as init). Re-run"
        echo "'$0 --replace-init' after such an update."
    fi
else
    echo ""
    echo "Safe trial boot (recommended first):"
    echo "  Add 'init=$PREFIX/sbin/graninit' to your bootloader kernel cmdline for one boot."
    echo "  If anything goes wrong, reboot normally or pass 'init=$PREFIX/sbin/graninit graninit.rescue'."
fi
