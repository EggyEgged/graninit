#!/bin/sh
# Zero-touch dual-boot installer for graninit + graninit-compat.
#
# Default (no arguments):
#   1. Installs /usr/local/sbin/graninit, /usr/local/sbin/graninitctl, and
#      /usr/local/libexec/graninit-compat without touching package-owned files.
#   2. Installs smart dual-boot wrappers in /usr/local/bin/{systemctl,journalctl,loginctl}
#      (transparently execs /usr/bin/* under systemd; translates under graninit).
#   3. Imports host systemd system + user units into /etc/graninit/ (non-destructive).
#   4. Validates /etc/graninit with `graninit check`.
#   5. Adds a `(graninit)` bootloader entry (Solus clr-boot-manager, Fedora GRUB2-BLS,
#      Arch systemd-boot/GRUB/Limine, Debian/Ubuntu GRUB) and installs kernel/package
#      upgrade sync hooks.
#
# Use --uninstall (or --rollback) to cleanly remove everything.
# For tests, GRANINIT_ROOT points every system path into a scratch tree.
set -eu

HERE="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${GRANINIT_BIN:-$HERE/target/x86_64-unknown-none/release/graninit}"
COMPAT_BIN="${GRANINIT_COMPAT_BIN:-$HERE/target/x86_64-unknown-none/release/graninit-compat}"
ROOT="${GRANINIT_ROOT:-}"
ROOT="${ROOT%/}"
PREFIX="${PREFIX:-$ROOT/usr/local}"
SBIN="${SBINDIR:-$ROOT/sbin}"
OS_RELEASE="${OS_RELEASE:-$ROOT/etc/os-release}"
KERNEL_RELEASE="${KERNEL_RELEASE:-$(uname -r)}"
INIT_PATH="${PREFIX#"$ROOT"}/sbin/graninit"

DO_IMPORT=1
ADD_BOOT_ENTRY=1
DO_SHIMS=1
DO_HOOKS=1
REPLACE_INIT=0
ANY_DISTRO=0
DO_UNINSTALL=0
PURGE_CONFIG=0
POWER_CMDS="poweroff reboot halt shutdown"
KNOWN_IDS="solus fedora rhel centos arch artix debian ubuntu devuan alpine gentoo void"

usage() {
    cat <<EOF
usage: $0 [OPTIONS]
  (default)          install graninit + graninit-compat, import units, add boot entry,
                     install smart CLI wrappers and kernel/package upgrade hooks
  --add-boot-entry   (enabled by default) add secondary bootloader entry with init=$INIT_PATH
  --no-boot-entry    skip bootloader entry generation
  --no-import        skip importing host units into $ROOT/etc/graninit
  --no-shims         skip /usr/local/bin/{systemctl,journalctl,loginctl} wrappers
  --no-hooks         skip kernel/package upgrade sync hooks
  --replace-init     point $SBIN/init and $SBIN/{$(echo $POWER_CMDS | tr ' ' ,)} at graninit
  --any-distro       allow --replace-init on an unknown distribution
  --uninstall        cleanly remove graninit, boot entries, hooks, and wrappers
  --rollback         alias for --uninstall
  --purge-config     with --uninstall, also remove $ROOT/etc/graninit
EOF
}

for arg in "$@"; do
    case "$arg" in
        --add-boot-entry) ADD_BOOT_ENTRY=1 ;;
        --no-boot-entry) ADD_BOOT_ENTRY=0 ;;
        --import|--desktop) DO_IMPORT=1 ;;
        --no-import) DO_IMPORT=0 ;;
        --no-shims) DO_SHIMS=0 ;;
        --no-hooks) DO_HOOKS=0 ;;
        --replace-init) REPLACE_INIT=1 ;;
        --any-distro) ANY_DISTRO=1 ;;
        --uninstall|--rollback) DO_UNINSTALL=1 ;;
        --purge-config) PURGE_CONFIG=1 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $arg" >&2; usage >&2; exit 2 ;;
    esac
done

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

regen_grub() {
    [ -n "$ROOT" ] && return 0
    if command -v update-grub >/dev/null 2>&1; then
        update-grub
    elif command -v grub2-mkconfig >/dev/null 2>&1 && [ -d /boot/grub2 ]; then
        grub2-mkconfig -o /boot/grub2/grub.cfg
    elif command -v grub-mkconfig >/dev/null 2>&1 && [ -d /boot/grub ]; then
        grub-mkconfig -o /boot/grub/grub.cfg
    fi
}

uninstall_all() {
    if [ -x "$PREFIX/libexec/graninit-compat" ]; then
        if [ -n "$ROOT" ]; then
            "$PREFIX/libexec/graninit-compat" boot-sync --root "$ROOT" --uninstall || true
        else
            "$PREFIX/libexec/graninit-compat" boot-sync --uninstall || true
        fi
    fi
    if [ -e "$ROOT/etc/grub.d/42_graninit" ]; then
        rm -f "$ROOT/etc/grub.d/42_graninit"
        regen_grub || true
    fi
    for lim in "$ROOT/boot/limine.conf" "$ROOT/efi/limine.conf" "$ROOT/boot/limine/limine.conf"; do
        if [ -f "$lim" ] && grep -q '# BEGIN GRANINIT' "$lim"; then
            sed -i '/# BEGIN GRANINIT/,/# END GRANINIT/d' "$lim"
        fi
    done
    rm -f \
        "$ROOT/etc/kernel/install.d/95-graninit.install" \
        "$ROOT/etc/pacman.d/hooks/95-graninit.hook" \
        "$ROOT/etc/dnf/libdnf5-plugins/actions.d/graninit.actions" \
        "$ROOT/etc/kernel/postinst.d/zz-graninit" \
        "$ROOT/etc/kernel/postrm.d/zz-graninit" \
        "$ROOT/etc/apt/apt.conf.d/95graninit" \
        "$ROOT/etc/systemd/system/graninit-sync.path" \
        "$ROOT/etc/systemd/system/graninit-sync.service" \
        "$ROOT/etc/systemd/system/multi-user.target.wants/graninit-sync.path" \
        "$PREFIX/bin/systemctl" \
        "$PREFIX/bin/journalctl" \
        "$PREFIX/bin/loginctl" \
        "$PREFIX/sbin/graninitctl" \
        "$PREFIX/sbin/graninit" \
        "$PREFIX/libexec/graninit-compat"
    if [ "$PURGE_CONFIG" -eq 1 ]; then
        rm -rf "$ROOT/etc/graninit"
    fi
    echo "uninstalled graninit cleanly"
    exit 0
}

[ "$DO_UNINSTALL" -eq 1 ] && uninstall_all

# shellcheck disable=SC2086
if [ "$REPLACE_INIT" -eq 1 ] && [ "$ANY_DISTRO" -eq 0 ] && ! has_id $KNOWN_IDS; then
    echo "refusing --replace-init: $OS_RELEASE names no distribution install.sh knows" >&2
    exit 1
fi

if [ ! -x "$BIN" ]; then
    echo "missing binary: $BIN (build with: cargo build --release)" >&2
    exit 1
fi

install -Dm755 "$BIN" "$PREFIX/sbin/graninit"
ln -sf graninit "$PREFIX/sbin/graninitctl"
echo "installed $PREFIX/sbin/graninit"

if [ -x "$COMPAT_BIN" ]; then
    install -Dm755 "$COMPAT_BIN" "$PREFIX/libexec/graninit-compat"
    echo "installed $PREFIX/libexec/graninit-compat"
fi

# SELinux labeling on Fedora/RHEL so PID 1 transitions from kernel_t to init_t.
if [ -z "$ROOT" ] && command -v chcon >/dev/null 2>&1 && [ -e /sys/fs/selinux/enforce ]; then
    chcon -t init_exec_t "$PREFIX/sbin/graninit" 2>/dev/null || true
    chcon -t bin_t "$PREFIX/libexec/graninit-compat" 2>/dev/null || true
fi

"$PREFIX/sbin/graninit" --version

if [ "$DO_SHIMS" -eq 1 ] && [ -x "$PREFIX/libexec/graninit-compat" ]; then
    mkdir -p "$PREFIX/bin"
    for tool in systemctl journalctl loginctl; do
        ln -sf ../libexec/graninit-compat "$PREFIX/bin/$tool"
    done
    echo "installed dual-boot CLI wrappers in $PREFIX/bin/{systemctl,journalctl,loginctl}"
fi

if [ "$DO_IMPORT" -eq 1 ] && [ -x "$PREFIX/libexec/graninit-compat" ]; then
    if [ -n "$ROOT" ]; then
        "$PREFIX/libexec/graninit-compat" import --root "$ROOT" --desktop --refresh
    else
        "$PREFIX/libexec/graninit-compat" import --desktop --refresh
    fi
    echo "imported system and user units into $ROOT/etc/graninit"
fi

if [ -z "$ROOT" ] && [ -d /etc/graninit ]; then
    echo "validating /etc/graninit..."
    "$PREFIX/sbin/graninit" check || true
fi

add_grub_entry() {
    GRUB_SCRIPT="$ROOT/etc/grub.d/42_graninit"
    cat > "$GRUB_SCRIPT" <<EOF
#!/bin/sh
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
    # Ensure GRUB menu is visible (Fedora hides it via menu_auto_hide, Ubuntu via GRUB_TIMEOUT_STYLE=hidden).
    if [ -z "$ROOT" ] && command -v grub2-editenv >/dev/null 2>&1; then
        grub2-editenv - unset menu_auto_hide 2>/dev/null || true
    fi
    if [ -f "$ROOT/etc/default/grub" ]; then
        sed -i -e 's/^GRUB_TIMEOUT_STYLE=hidden/GRUB_TIMEOUT_STYLE=menu/' \
               -e 's/^GRUB_TIMEOUT=0$/GRUB_TIMEOUT=5/' "$ROOT/etc/default/grub"
    fi
    regen_grub || true
}

add_limine_entry() {
    for lim in "$ROOT/boot/limine.conf" "$ROOT/efi/limine.conf" "$ROOT/boot/limine/limine.conf"; do
        [ -f "$lim" ] || continue
        if ! grep -q '# BEGIN GRANINIT' "$lim"; then
            cat >> "$lim" <<EOF

# BEGIN GRANINIT
/Linux (graninit)
    protocol: linux
    kernel_path: boot():/vmlinuz-linux
    cmdline: init=$INIT_PATH
    module_path: boot():/initramfs-linux.img
# END GRANINIT
EOF
            echo "added graninit entry to $lim"
        fi
        return 0
    done
    return 1
}

if [ "$ADD_BOOT_ENTRY" -eq 1 ]; then
    if [ -x "$PREFIX/libexec/graninit-compat" ]; then
        if [ -n "$ROOT" ]; then
            "$PREFIX/libexec/graninit-compat" boot-sync --root "$ROOT" --init "$INIT_PATH" || true
        else
            "$PREFIX/libexec/graninit-compat" boot-sync --init "$INIT_PATH" || true
        fi
    fi
    if [ -d "$ROOT/etc/grub.d" ]; then
        add_grub_entry
    fi
    add_limine_entry || true
fi

if [ "$DO_HOOKS" -eq 1 ]; then
    COMPAT_TARGET="${PREFIX#"$ROOT"}/libexec/graninit-compat"
    # Fedora / systemd kernel-install hook
    if [ -d "$ROOT/etc/kernel" ] || [ -d "$ROOT/usr/lib/kernel/install.d" ]; then
        mkdir -p "$ROOT/etc/kernel/install.d"
        cat > "$ROOT/etc/kernel/install.d/95-graninit.install" <<EOF
#!/bin/sh
[ -x "$COMPAT_TARGET" ] && "$COMPAT_TARGET" boot-sync --init "$INIT_PATH" || true
EOF
        chmod 755 "$ROOT/etc/kernel/install.d/95-graninit.install"
    fi
    # Arch pacman hook
    if [ -d "$ROOT/etc/pacman.d" ]; then
        mkdir -p "$ROOT/etc/pacman.d/hooks"
        cat > "$ROOT/etc/pacman.d/hooks/95-graninit.hook" <<EOF
[Trigger]
Operation = Install
Operation = Upgrade
Operation = Remove
Type = Path
Target = usr/lib/modules/*/vmlinuz
Target = usr/lib/systemd/system/*.service

[Action]
Description = Syncing graninit boot entries and units...
When = PostTransaction
Exec = /bin/sh -c '$COMPAT_TARGET import --desktop --refresh && $COMPAT_TARGET boot-sync --init $INIT_PATH'
EOF
    fi
    # Debian / Ubuntu kernel hooks
    if [ -d "$ROOT/etc/kernel/postinst.d" ]; then
        cat > "$ROOT/etc/kernel/postinst.d/zz-graninit" <<EOF
#!/bin/sh
[ -x "$COMPAT_TARGET" ] && "$COMPAT_TARGET" boot-sync --init "$INIT_PATH" || true
EOF
        chmod 755 "$ROOT/etc/kernel/postinst.d/zz-graninit"
    fi
    # Universal systemd-booted catch-all (covers Solus eopkg/usysconf, Fedora, Arch, Debian)
    if [ -d "$ROOT/etc/systemd/system" ]; then
        mkdir -p "$ROOT/etc/systemd/system/multi-user.target.wants"
        cat > "$ROOT/etc/systemd/system/graninit-sync.path" <<EOF
[Unit]
Description=Watch kernel and systemd units for graninit sync

[Path]
PathChanged=/usr/lib/kernel
PathChanged=/usr/lib/modules
PathChanged=/usr/lib/systemd/system

[Install]
WantedBy=multi-user.target
EOF
        cat > "$ROOT/etc/systemd/system/graninit-sync.service" <<EOF
[Unit]
Description=Sync graninit units and bootloader entries

[Service]
Type=oneshot
ExecStart=$COMPAT_TARGET import --desktop --refresh
ExecStart=$COMPAT_TARGET boot-sync --init $INIT_PATH
EOF
        ln -sf ../graninit-sync.path "$ROOT/etc/systemd/system/multi-user.target.wants/graninit-sync.path"
    fi
    echo "installed kernel and package sync hooks"
fi

if [ "$REPLACE_INIT" -eq 1 ]; then
    install -Dm755 "$BIN" "$SBIN/graninit"
    for cmd in init $POWER_CMDS; do
        cur="$SBIN/$cmd"
        if [ -e "$cur" ] || [ -L "$cur" ]; then
            if [ ! -e "$SBIN/$cmd.pre-graninit" ] && [ ! -L "$SBIN/$cmd.pre-graninit" ]; then
                cp -P -p "$cur" "$SBIN/$cmd.pre-graninit"
            fi
        fi
        ln -sfn graninit "$SBIN/$cmd"
    done
    echo "updated $SBIN/init -> graninit (and $POWER_CMDS)"
fi
