#!/bin/sh
# Installer for graninit, safe on every distribution.
#
# Default: installs the binary to /usr/local/sbin/graninit (PREFIX), runs the
# kernel selftest and prints a boot menu entry that boots it once with
# init=/usr/local/sbin/graninit. Nothing your package manager owns is touched
# (/sbin/init stays as it is), so apt/pacman/dnf/xbps/apk never conflict.
#
#   --import          write units for this system with `graninit import`
#                     (early boot, devices, D-Bus and your enabled services);
#                     existing files are never overwritten
#   --add-boot-entry  also write the secondary boot entry (GRUB or a Boot
#                     Loader Specification entry for systemd-boot / GRUB-BLS)
#   --replace-init    make graninit /sbin/init and the power commands
#
# --replace-init keeps the previous init and power commands as
# <name>.pre-graninit (and runit's halt as halt.runit), so `poweroff` etc.
# still work when the old init is booted from the fallback entry. It never
# touches /sbin/kexec: that is kexec-tools, which loads the kernel
# `reboot --kexec` boots.
#
# For tests, GRANINIT_ROOT points every system path (/etc, /boot, /sbin, ...)
# into a scratch tree; SBINDIR, PREFIX, OS_RELEASE and KERNEL_RELEASE can be
# set individually.
set -eu

HERE="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${GRANINIT_BIN:-$HERE/target/x86_64-unknown-none/release/graninit}"
ROOT="${GRANINIT_ROOT:-}"
ROOT="${ROOT%/}"
PREFIX="${PREFIX:-$ROOT/usr/local}"
SBIN="${SBINDIR:-$ROOT/sbin}"
OS_RELEASE="${OS_RELEASE:-$ROOT/etc/os-release}"
KERNEL_RELEASE="${KERNEL_RELEASE:-$(uname -r)}"
# What the kernel command line names: the path as seen on the target system.
INIT_PATH="${PREFIX#"$ROOT"}/sbin/graninit"
DO_IMPORT=0
ADD_BOOT_ENTRY=0
REPLACE_INIT=0
ANY_DISTRO=0
POWER_CMDS="poweroff reboot halt shutdown"
# Distributions whose layout install.sh knows (ID or ID_LIKE).
KNOWN_IDS="void granola arch artix debian ubuntu devuan fedora rhel centos alpine gentoo"

usage() {
    cat <<EOF
usage: $0 [--import] [--add-boot-entry] [--replace-init [--any-distro]]
  --import          write units for this system (graninit import; never overwrites)
  --examples        same as --import (older name)
  --add-boot-entry  write a secondary boot entry with init=$INIT_PATH
  --replace-init    point $SBIN/init and $SBIN/{$(echo $POWER_CMDS | tr ' ' ,)} at graninit,
                    keeping the old ones as <name>.pre-graninit
  --any-distro      allow --replace-init on a distribution install.sh does not know
EOF
}

for arg in "$@"; do
    case "$arg" in
        --import|--examples) DO_IMPORT=1 ;;
        --add-boot-entry) ADD_BOOT_ENTRY=1 ;;
        --replace-init) REPLACE_INIT=1 ;;
        --any-distro) ANY_DISTRO=1 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $arg" >&2; usage >&2; exit 2 ;;
    esac
done

# Prints the os-release IDs (ID and ID_LIKE), lower case.
os_ids() {
    [ -r "$OS_RELEASE" ] || return 0
    (
        ID="" ID_LIKE=""
        # shellcheck disable=SC1090
        . "$OS_RELEASE"
        echo "$ID $ID_LIKE" | tr 'A-Z' 'a-z'
    )
}

has_id() {
    for id in $(os_ids); do
        for want in "$@"; do
            [ "$id" = "$want" ] && return 0
        done
    done
    return 1
}

# shellcheck disable=SC2086
if [ "$REPLACE_INIT" -eq 1 ] && [ "$ANY_DISTRO" -eq 0 ] && ! has_id $KNOWN_IDS; then
    echo "refusing --replace-init: $OS_RELEASE names no distribution install.sh knows" >&2
    echo "(known: $KNOWN_IDS)." >&2
    echo "Boot it once with init=$INIT_PATH first; re-run with --any-distro once that works." >&2
    exit 1
fi

if [ ! -x "$BIN" ]; then
    echo "missing binary: $BIN (build with: cargo build --release)" >&2
    exit 1
fi

install -Dm755 "$BIN" "$PREFIX/sbin/graninit"
ln -sf graninit "$PREFIX/sbin/graninitctl"
echo "installed $PREFIX/sbin/graninit"

echo "running kernel selftest..."
"$PREFIX/sbin/graninit" selftest

if [ "$DO_IMPORT" -eq 1 ]; then
    if [ -n "$ROOT" ]; then
        "$PREFIX/sbin/graninit" import --root "$ROOT"
    else
        "$PREFIX/sbin/graninit" import
    fi
fi

# `graninit check` reads the live /etc/graninit only.
if [ -z "$ROOT" ] && [ -d /etc/graninit ]; then
    echo "validating /etc/graninit..."
    "$PREFIX/sbin/graninit" check || true
fi

# ------------------------------------------------------------ boot entries

# A Boot Loader Specification directory (systemd-boot, or GRUB with BLS as on
# Fedora), if there is one with entries in it.
bls_dir() {
    for d in "$ROOT/boot/loader/entries" "$ROOT/efi/loader/entries" "$ROOT/boot/efi/loader/entries"; do
        if [ -d "$d" ] && ls "$d"/*.conf >/dev/null 2>&1; then
            echo "$d"
            return 0
        fi
    done
    return 1
}

# The BLS entry of the running kernel (else the newest), not one of ours.
bls_template() {
    dir="$1"
    best=""
    for f in "$dir"/*.conf; do
        case "$f" in *-graninit.conf) continue ;; esac
        if grep -q "$KERNEL_RELEASE" "$f" 2>/dev/null || case "$f" in *"$KERNEL_RELEASE"*) true ;; *) false ;; esac; then
            echo "$f"
            return 0
        fi
        best="$f"
    done
    [ -n "$best" ] && echo "$best"
}

add_bls_entry() {
    dir="$1"
    tpl="$(bls_template "$dir")" || true
    if [ -z "$tpl" ]; then
        echo "no boot entry to copy in $dir" >&2
        return 1
    fi
    if ! grep -q '^options' "$tpl"; then
        echo "$tpl has no 'options' line to add init= to; add an entry by hand" >&2
        return 1
    fi
    new="${tpl%.conf}-graninit.conf"
    if [ -e "$new" ]; then
        echo "boot entry already there: $new"
        return 0
    fi
    sed -e 's/^title[[:space:]]\{1,\}\(.*\)$/title \1 (graninit)/' \
        -e "s|^options[[:space:]]\\{1,\\}\\(.*\\)\$|options \\1 init=$INIT_PATH|" \
        "$tpl" > "$new"
    echo "wrote boot entry $new (copy of $(basename "$tpl") with init=$INIT_PATH)"
}

GRUB_SCRIPT="$ROOT/etc/grub.d/42_graninit"

add_grub_entry() {
    if [ -e "$GRUB_SCRIPT" ]; then
        echo "GRUB script already there: $GRUB_SCRIPT"
    else
        cat > "$GRUB_SCRIPT" <<EOF
#!/bin/sh
# Written by graninit's install.sh: a second set of Linux menu entries that
# boot with init=$INIT_PATH. Delete this file and regenerate grub.cfg to
# remove them.
set -e
[ -x /etc/grub.d/10_linux ] || exit 0
GRUB_CMDLINE_LINUX="\${GRUB_CMDLINE_LINUX:-} init=$INIT_PATH"
GRUB_DISABLE_RECOVERY=true
export GRUB_CMDLINE_LINUX GRUB_DISABLE_RECOVERY
/etc/grub.d/10_linux | sed -E \\
    -e "s/^([[:space:]]*(menuentry|submenu) '[^']*)'/\\\\1 (graninit)'/" \\
    -e "s/'(gnulinux-[^']*)'/'\\\\1-graninit'/g"
EOF
        chmod 755 "$GRUB_SCRIPT"
        echo "wrote $GRUB_SCRIPT"
    fi
    if command -v grub2-mkconfig >/dev/null 2>&1; then
        echo "now run: grub2-mkconfig -o /boot/grub2/grub.cfg"
    elif command -v update-grub >/dev/null 2>&1; then
        echo "now run: update-grub"
    else
        echo "now run: grub-mkconfig -o /boot/grub/grub.cfg"
    fi
}

boot_entry() {
    if dir="$(bls_dir)"; then
        if [ "$ADD_BOOT_ENTRY" -eq 1 ]; then
            add_bls_entry "$dir"
        else
            echo "Boot loader: Boot Loader Specification entries in $dir"
            echo "  '$0 --add-boot-entry' writes a copy of the current entry with init=$INIT_PATH."
        fi
    elif [ -d "$ROOT/etc/grub.d" ]; then
        if [ "$ADD_BOOT_ENTRY" -eq 1 ]; then
            add_grub_entry
        else
            echo "Boot loader: GRUB"
            echo "  '$0 --add-boot-entry' adds 'graninit' menu entries (init=$INIT_PATH)."
        fi
    else
        [ "$ADD_BOOT_ENTRY" -eq 1 ] && echo "no GRUB or Boot Loader Specification entries found; add init=$INIT_PATH by hand" >&2
        echo "Boot loader: not recognised."
    fi
    echo "  For a one-off trial, edit the kernel command line at the boot menu and append:"
    echo "    init=$INIT_PATH"
    echo "  If anything goes wrong, boot the normal entry, or add 'graninit.rescue'."
}

# ------------------------------------------------------------ replace init

# `/sbin` is a symlink into /usr on usr-merged systems (Arch, Fedora, Void,
# Debian 12+): the links below then land in /usr/bin, next to files the
# package manager owns.
usr_merged() {
    [ -L "$SBIN" ]
}

# Keeps the current $SBIN/$1 as $1.pre-graninit (a symlink stays a symlink),
# unless it already is graninit or a backup exists.
backup() {
    cur="$SBIN/$1"
    [ -e "$cur" ] || [ -L "$cur" ] || return 0
    case "$(readlink "$cur" 2>/dev/null || true)" in graninit|*/graninit) return 0 ;; esac
    [ -e "$SBIN/$1.pre-graninit" ] || [ -L "$SBIN/$1.pre-graninit" ] && return 0
    cp -P -p "$cur" "$SBIN/$1.pre-graninit"
    echo "kept the previous $1 as $SBIN/$1.pre-graninit"
}

replace_init() {
    if usr_merged; then
        echo "usr-merged layout: $SBIN -> $(readlink "$SBIN"); links go into $(cd "$SBIN" && pwd -P)"
    fi
    previous="$(readlink "$SBIN/init" 2>/dev/null || true)"
    install -Dm755 "$BIN" "$SBIN/graninit"
    # runit's own halt also stays available as halt.runit, the name older
    # graninit releases used.
    case "$previous" in
        *runit*)
            if [ -f "$SBIN/halt" ] && [ ! -L "$SBIN/halt" ] && [ ! -e "$SBIN/halt.runit" ]; then
                cp -p "$SBIN/halt" "$SBIN/halt.runit"
                echo "kept the previous $SBIN/halt as $SBIN/halt.runit"
            fi
            ;;
    esac
    for cmd in init $POWER_CMDS; do
        backup "$cmd"
        # Relative: right in both layouts and inside a scratch root.
        ln -sfn graninit "$SBIN/$cmd"
    done
    echo "updated $SBIN/init -> graninit (and $POWER_CMDS)"
    case "$(readlink "$SBIN/kexec" 2>/dev/null || true)" in
    graninit|*/graninit)
        echo "" >&2
        echo "WARNING: $SBIN/kexec is a link to graninit left by an older install.sh," >&2
        echo "  which replaced kexec-tools. Reinstall your distribution's kexec-tools package." >&2
        echo "  To kexec: 'kexec -l <kernel> ...' then 'reboot --kexec'." >&2
        ;;
    esac
    owner=""
    case "$previous" in
        *systemd*) owner="systemd (systemd-sysv / systemd-sysvcompat)" ;;
        *runit*) owner="runit (runit-void)" ;;
        *busybox*) owner="BusyBox" ;;
        *) [ -n "$previous" ] && owner="the package that installed $previous" ;;
    esac
    echo ""
    echo "Note: these links replace files owned by ${owner:-your init package}; updating"
    echo "it puts them back. Re-run '$0 --replace-init' after such an update."
    case "$previous" in
    *systemd*)
        echo "" >&2
        echo "WARNING: systemd was the init. Every systemd package upgrade (pacman, apt, dnf)" >&2
        echo "  restores $SBIN/init and the power commands, silently switching back to systemd." >&2
        echo "  On systemd distributions prefer the secondary boot entry, which no upgrade" >&2
        echo "  touches: undo with the .pre-graninit copies, then run '$0 --add-boot-entry'." >&2
        ;;
    esac
    case "$previous" in
        "") ;;
        # BusyBox picks the applet by name: it must be started as `init`.
        *busybox*) echo "To boot BusyBox init again, point $SBIN/init back at $previous." ;;
        /*) echo "To boot the previous init once, add init=$previous to the kernel command line." ;;
        *) echo "To boot the previous init once, add init=${SBIN#"$ROOT"}/$previous to the kernel command line." ;;
    esac
}

echo ""
if [ "$REPLACE_INIT" -eq 1 ]; then
    replace_init
else
    boot_entry
fi
