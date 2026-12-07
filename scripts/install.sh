#!/bin/sh
# Installer for graninit, safe on every distribution.
#
# Default: installs the binary to /usr/local/sbin/graninit (PREFIX), runs the
# kernel selftest and prints a boot menu entry that boots it once with
# init=/usr/local/sbin/graninit. Nothing your package manager owns is touched
# (/sbin/init and /usr/bin/systemctl stay as they are), so apt/pacman/dnf/xbps/apk
# never conflict.
#
#   --import            write units for this system with `graninit import`
#                       (existing files are never overwritten)
#   --desktop           implies --import; also runs `graninit import --user --system-defaults`
#                       and installs package-manager refresh hooks
#   --add-boot-entry    write the secondary boot entry (GRUB or BLS) and kernel-install hook
#   --systemctl-shim    symlink $PREFIX/bin/systemctl -> ../sbin/graninit
#   --selinux-enforcing omit enforcing=0 from generated BLS entries (graduation from permissive)
#   --hooks             install kernel-install and package-manager upgrade hooks
#   --replace-init      make graninit /sbin/init and the power commands
#   --uninstall         idempotently remove graninit, hooks, shim, and boot entries
#   --rollback          alias for --uninstall
#   --purge-config      with --uninstall, also remove /etc/graninit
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
# Reject unsafe paths so generated hooks/awk/systemd entries stay shell-safe.
valid_init_path() {
    case "$1" in
        /*) ;;
        *) return 1 ;;
    esac
    case "$1" in
        ""|*[!A-Za-z0-9._/@+-]*|*/../*|*/..) return 1 ;;
    esac
    return 0
}

if ! valid_init_path "$INIT_PATH"; then
    echo "unsafe INIT_PATH: $INIT_PATH" >&2
    exit 2
fi

DO_IMPORT=0
DO_DESKTOP=0
ADD_BOOT_ENTRY=0
SYSTEMCTL_SHIM=0
SELINUX_ENFORCING=0
DO_HOOKS=0
REPLACE_INIT=0
ANY_DISTRO=0
DO_UNINSTALL=0
PURGE_CONFIG=0
POWER_CMDS="poweroff reboot halt shutdown"
# Distributions whose layout install.sh knows (ID or ID_LIKE).
KNOWN_IDS="void arch artix debian ubuntu devuan fedora rhel centos alpine gentoo"

usage() {
    cat <<EOF
usage: $0 [OPTIONS]
  --import             write units for this system (graninit import; never overwrites)
  --examples           same as --import (older name)
  --desktop            implies --import; also import --user --system-defaults and hooks
  --add-boot-entry     write a secondary boot entry with init=$INIT_PATH and kernel hook
  --systemctl-shim     symlink $PREFIX/bin/systemctl -> ../sbin/graninit
  --selinux-enforcing  omit enforcing=0 from generated BLS entries
  --hooks              install kernel-install and package-manager hooks
  --replace-init       point $SBIN/init and $SBIN/{$(echo $POWER_CMDS | tr ' ' ,)} at graninit,
                       keeping the old ones as <name>.pre-graninit
  --any-distro         allow --replace-init on a distribution install.sh does not know
  --uninstall          remove graninit binary, shim, hooks, boot entries, restore backups
  --rollback           alias for --uninstall
  --purge-config       with --uninstall, also remove $ROOT/etc/graninit
EOF
}

for arg in "$@"; do
    case "$arg" in
        --import|--examples) DO_IMPORT=1 ;;
        --desktop) DO_DESKTOP=1; DO_IMPORT=1; DO_HOOKS=1 ;;
        --add-boot-entry) ADD_BOOT_ENTRY=1 ;;
        --systemctl-shim) SYSTEMCTL_SHIM=1 ;;
        --selinux-enforcing) SELINUX_ENFORCING=1 ;;
        --hooks) DO_HOOKS=1 ;;
        --replace-init) REPLACE_INIT=1 ;;
        --any-distro) ANY_DISTRO=1 ;;
        --uninstall|--rollback) DO_UNINSTALL=1 ;;
        --purge-config) PURGE_CONFIG=1 ;;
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

# All BLS directories that currently have entries.
bls_dirs() {
    for d in "$ROOT/boot/loader/entries" "$ROOT/efi/loader/entries" "$ROOT/boot/efi/loader/entries"; do
        if [ -d "$d" ] && ls "$d"/*.conf >/dev/null 2>&1; then
            echo "$d"
        fi
    done
}

# First BLS directory with entries.
bls_dir() {
    for d in "$ROOT/boot/loader/entries" "$ROOT/efi/loader/entries" "$ROOT/boot/efi/loader/entries"; do
        if [ -d "$d" ] && ls "$d"/*.conf >/dev/null 2>&1; then
            echo "$d"
            return 0
        fi
    done
    return 1
}

is_graninit_link() {
    [ -L "$1" ] || return 1
    case "$(readlink "$1" 2>/dev/null || true)" in
        graninit|*/graninit) return 0 ;;
        *) return 1 ;;
    esac
}

uninstall_graninit() {
    for d in "$ROOT/boot/loader/entries" "$ROOT/efi/loader/entries" "$ROOT/boot/efi/loader/entries"; do
        [ -d "$d" ] || continue
        for f in "$d"/*-graninit.conf; do
            [ -e "$f" ] || [ -L "$f" ] || continue
            rm -f "$f"
            echo "removed boot entry $f"
        done
    done

    for f in \
        "$ROOT/etc/grub.d/42_graninit" \
        "$ROOT/etc/kernel/install.d/95-graninit.install" \
        "$ROOT/etc/pacman.d/hooks/90-graninit.hook" \
        "$ROOT/etc/dnf/libdnf5-plugins/actions.d/90-graninit.actions"
    do
        if [ -e "$f" ] || [ -L "$f" ]; then
            rm -f "$f"
            echo "removed $f"
        fi
    done

    if is_graninit_link "$PREFIX/bin/systemctl"; then
        rm -f "$PREFIX/bin/systemctl"
        echo "removed shim $PREFIX/bin/systemctl"
    fi

    for f in "$PREFIX/sbin/graninitctl" "$PREFIX/sbin/graninit"; do
        if [ -e "$f" ] || [ -L "$f" ]; then
            rm -f "$f"
            echo "removed $f"
        fi
    done

    for cmd in init $POWER_CMDS; do
        bak="$SBIN/$cmd.pre-graninit"
        cur="$SBIN/$cmd"
        if [ -e "$bak" ] || [ -L "$bak" ]; then
            if { [ ! -e "$cur" ] && [ ! -L "$cur" ]; } || is_graninit_link "$cur"; then
                mv -f "$bak" "$cur"
                echo "restored $cur from $bak"
            else
                echo "note: keeping non-graninit $cur (leaving backup $bak)"
            fi
        elif is_graninit_link "$cur"; then
            rm -f "$cur"
            echo "removed $cur"
        fi
    done
    if [ -e "$SBIN/halt.runit" ] && [ ! -e "$SBIN/halt" ] && [ ! -L "$SBIN/halt" ]; then
        mv -f "$SBIN/halt.runit" "$SBIN/halt"
        echo "restored $SBIN/halt from $SBIN/halt.runit"
    fi
    if [ -e "$SBIN/graninit" ] || [ -L "$SBIN/graninit" ]; then
        rm -f "$SBIN/graninit"
        echo "removed $SBIN/graninit"
    fi

    if [ "$PURGE_CONFIG" -eq 1 ] && [ -d "$ROOT/etc/graninit" ]; then
        rm -rf "$ROOT/etc/graninit"
        echo "purged $ROOT/etc/graninit"
    fi
    echo "uninstall complete."
    exit 0
}

if [ "$DO_UNINSTALL" -eq 1 ]; then
    uninstall_graninit
fi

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

if [ "$SYSTEMCTL_SHIM" -eq 1 ]; then
    mkdir -p "$PREFIX/bin"
    tmp_shim="$PREFIX/bin/.systemctl.tmp.$$"
    ln -sfn ../sbin/graninit "$tmp_shim"
    mv -f "$tmp_shim" "$PREFIX/bin/systemctl"
    echo "installed systemctl shim $PREFIX/bin/systemctl -> ../sbin/graninit"
fi

# Returns 0 only when SELinux is explicitly enforcing or permissive on the target root.
selinux_enabled() {
    cfg="$ROOT/etc/selinux/config"
    [ -f "$cfg" ] || return 1
    grep -Eiq '^[[:space:]]*SELINUX[[:space:]]*=[[:space:]]*(enforcing|permissive)([[:space:]]*(#.*)?)?$' "$cfg" 2>/dev/null
}

label_selinux_binary() {
    bin_path="$1"
    target_path="${bin_path#"$ROOT"}"
    selinux_enabled || return 0
    if command -v chcon >/dev/null 2>&1; then
        if [ -z "$ROOT" ] && [ -e /sys/fs/selinux/enforce ]; then
            chcon -t init_exec_t "$bin_path" || echo "warning: chcon -t init_exec_t $bin_path failed" >&2
        else
            chcon -t init_exec_t "$bin_path" >/dev/null 2>&1 || true
        fi
    fi
    if [ -z "$ROOT" ] && command -v semanage >/dev/null 2>&1; then
        semanage fcontext -a -t init_exec_t "$target_path" >/dev/null 2>&1 \
            || semanage fcontext -m -t init_exec_t "$target_path" >/dev/null 2>&1 \
            || true
    fi
}

label_selinux_binary "$PREFIX/sbin/graninit"

echo "running kernel selftest..."
"$PREFIX/sbin/graninit" selftest

if [ "$DO_IMPORT" -eq 1 ]; then
    if [ -n "$ROOT" ]; then
        "$PREFIX/sbin/graninit" import --root "$ROOT"
    else
        "$PREFIX/sbin/graninit" import
    fi
fi

if [ "$DO_DESKTOP" -eq 1 ]; then
    if [ -n "$ROOT" ]; then
        "$PREFIX/sbin/graninit" import --user --system-defaults --root "$ROOT"
    else
        "$PREFIX/sbin/graninit" import --user --system-defaults
    fi
fi

# `graninit check` reads the live /etc/graninit only.
if [ -z "$ROOT" ] && [ -d /etc/graninit ]; then
    echo "validating /etc/graninit..."
    "$PREFIX/sbin/graninit" check || true
fi

# ------------------------------------------------------------ boot entries

plymouth_unit_present() {
    [ -d "$ROOT/etc/graninit/services.d" ] || return 1
    for pf in "$ROOT/etc/graninit/services.d"/*.gran; do
        [ -f "$pf" ] || continue
        grep -q '^\[plymouth-quit\]' "$pf" 2>/dev/null && return 0
    done
    return 1
}

# The BLS entry of the running kernel (else the newest), not one of ours.
bls_template() {
    dir="$1"
    best=""
    for f in "$dir"/*.conf; do
        case "$f" in *-graninit.conf) continue ;; esac
        if grep -Fq "$KERNEL_RELEASE" "$f" 2>/dev/null || case "$f" in *"$KERNEL_RELEASE"*) true ;; *) false ;; esac; then
            echo "$f"
            return 0
        fi
        best="$f"
    done
    [ -n "$best" ] && echo "$best"
}

render_bls_entry() {
    tpl="$1"
    dest="$2"
    keep_rhgb=0
    plymouth_unit_present && keep_rhgb=1
    se_present=0
    selinux_enabled && se_present=1

    raw_opts="$(sed -n 's/^options[[:space:]]\{1,\}//p' "$tpl" | head -n 1)"
    new_opts=""
    set -f
    for tok in $raw_opts; do
        case "$tok" in
            rhgb) [ "$keep_rhgb" -eq 1 ] || continue ;;
            enforcing=0|enforcing=1|selinux=0) continue ;;
            init=*) continue ;;
        esac
        new_opts="${new_opts:+$new_opts }$tok"
    done
    set +f
    new_opts="${new_opts:+$new_opts }init=$INIT_PATH"
    if [ "$se_present" -eq 1 ] && [ "$SELINUX_ENFORCING" -eq 0 ]; then
        new_opts="$new_opts enforcing=0"
    fi

    tmp_bls="${dest}.tmp.$$"
    NEW_OPTS="$new_opts" awk '
        /^title[[:space:]]+/ {
            sub(/^title[[:space:]]+/, "")
            print "title " $0 " (graninit)"
            next
        }
        /^options[[:space:]]+/ {
            print "options " ENVIRON["NEW_OPTS"]
            next
        }
        { print }
    ' "$tpl" > "$tmp_bls"
    mv -f "$tmp_bls" "$dest"
}

add_bls_entry() {
    dir="$1"
    tpl="$(bls_template "$dir")" || true
    if [ -z "$tpl" ]; then
        echo "no boot entry to copy in $dir" >&2
        return 1
    fi
    if ! grep -q '^options[[:space:]]' "$tpl"; then
        echo "$tpl has no 'options' line to add init= to; add an entry by hand" >&2
        return 1
    fi
    new="${tpl%.conf}-graninit.conf"
    if [ -e "$new" ]; then
        echo "boot entry already there: $new"
        return 0
    fi
    render_bls_entry "$tpl" "$new"
    echo "wrote boot entry $new (copy of $(basename "$tpl") with init=$INIT_PATH)"
}

write_boot_entry_conf() {
    keep_rhgb=0
    plymouth_unit_present && keep_rhgb=1
    mkdir -p "$ROOT/etc/graninit"
    tmp_cfg="$ROOT/etc/graninit/.boot-entry.conf.tmp.$$"
    cat > "$tmp_cfg" <<EOF
# Written by graninit scripts/install.sh for 95-graninit.install
INIT_PATH="$INIT_PATH"
SELINUX_ENFORCING=$SELINUX_ENFORCING
KEEP_RHGB=$keep_rhgb
EOF
    mv -f "$tmp_cfg" "$ROOT/etc/graninit/boot-entry.conf"
}

install_kernel_hook() {
    write_boot_entry_conf
    hook_dir="$ROOT/etc/kernel/install.d"
    mkdir -p "$hook_dir"
    tmp_hook="$hook_dir/.95-graninit.install.tmp.$$"
    cat > "$tmp_hook" <<'EOF'
#!/bin/sh
# Installed by graninit scripts/install.sh: maintains the secondary *-graninit.conf
# Boot Loader Specification entry across kernel upgrades without blocking kernel-install.

find_bls_dir() {
    root="$1"
    if [ -n "${KERNEL_INSTALL_BOOT_ROOT:-}" ] && [ -d "$root${KERNEL_INSTALL_BOOT_ROOT}/loader/entries" ]; then
        echo "$root${KERNEL_INSTALL_BOOT_ROOT}/loader/entries"
        return 0
    fi
    for d in "$root/boot/loader/entries" "$root/efi/loader/entries" "$root/boot/efi/loader/entries"; do
        if [ -d "$d" ]; then
            echo "$d"
            return 0
        fi
    done
    return 1
}

graninit_hook_main() (
    set -eu
    COMMAND="${1:-}"
    KERNEL_VERSION="${2:-}"
    ROOT="${GRANINIT_ROOT:-}"
    ROOT="${ROOT%/}"

    [ -n "$COMMAND" ] && [ -n "$KERNEL_VERSION" ] || return 0
    CONF="$ROOT/etc/graninit/boot-entry.conf"
    [ -r "$CONF" ] || return 0

    INIT_PATH="/usr/local/sbin/graninit"
    SELINUX_ENFORCING=0
    KEEP_RHGB=0

    while IFS='=' read -r k v || [ -n "$k" ]; do
        case "$k" in
            ""|\#*) continue ;;
        esac
        v="${v#\"}"
        v="${v%\"}"
        case "$k" in
            INIT_PATH)
                case "$v" in
                    /*) ;;
                    *) return 1 ;;
                esac
                case "$v" in
                    ""|*[!A-Za-z0-9._/@+-]*|*/../*|*/..) return 1 ;;
                    *) INIT_PATH="$v" ;;
                esac
                ;;
            SELINUX_ENFORCING)
                case "$v" in
                    0|1) SELINUX_ENFORCING="$v" ;;
                    *) return 1 ;;
                esac
                ;;
            KEEP_RHGB)
                case "$v" in
                    0|1) KEEP_RHGB="$v" ;;
                    *) return 1 ;;
                esac
                ;;
        esac
    done < "$CONF"

    [ -x "$ROOT$INIT_PATH" ] || return 0
    BLS_DIR="$(find_bls_dir "$ROOT")" || return 0

    case "$COMMAND" in
        remove)
            for f in "$BLS_DIR"/*-"$KERNEL_VERSION"-graninit.conf "$BLS_DIR"/*-"$KERNEL_VERSION"+*-graninit.conf; do
                [ -e "$f" ] || [ -L "$f" ] || continue
                rm -f "$f"
            done
            if [ -n "${KERNEL_INSTALL_ENTRY_NAME:-}" ]; then
                rm -f "$BLS_DIR/${KERNEL_INSTALL_ENTRY_NAME}-graninit.conf" "$BLS_DIR/${KERNEL_INSTALL_ENTRY_NAME}"+*-graninit.conf
            fi
            return 0
            ;;
        add)
            ;;
        *)
            return 0
            ;;
    esac

    TPL=""
    if [ -n "${KERNEL_INSTALL_ENTRY_NAME:-}" ] && [ -f "$BLS_DIR/${KERNEL_INSTALL_ENTRY_NAME}.conf" ]; then
        TPL="$BLS_DIR/${KERNEL_INSTALL_ENTRY_NAME}.conf"
    fi
    if [ -z "$TPL" ]; then
        for f in "$BLS_DIR"/*-"$KERNEL_VERSION".conf "$BLS_DIR"/*.conf; do
            [ -f "$f" ] || continue
            case "$f" in *-graninit.conf) continue ;; esac
            if grep -Fq "$KERNEL_VERSION" "$f" 2>/dev/null || case "$f" in *"$KERNEL_VERSION"*) true ;; *) false ;; esac; then
                TPL="$f"
                break
            fi
        done
    fi
    [ -n "$TPL" ] && grep -q '^options[[:space:]]' "$TPL" || return 0

    DEST="${TPL%.conf}-graninit.conf"
    if [ "$KEEP_RHGB" -eq 0 ] && [ -d "$ROOT/etc/graninit/services.d" ]; then
        for pf in "$ROOT/etc/graninit/services.d"/*.gran; do
            [ -f "$pf" ] || continue
            if grep -q '^\[plymouth-quit\]' "$pf" 2>/dev/null; then
                KEEP_RHGB=1
                break
            fi
        done
    fi
    SE_PRESENT=0
    if [ -f "$ROOT/etc/selinux/config" ] && grep -Eiq '^[[:space:]]*SELINUX[[:space:]]*=[[:space:]]*(enforcing|permissive)([[:space:]]*(#.*)?)?$' "$ROOT/etc/selinux/config" 2>/dev/null; then
        SE_PRESENT=1
    fi

    RAW_OPTS="$(sed -n 's/^options[[:space:]]\{1,\}//p' "$TPL" | head -n 1)"
    NEW_OPTS=""
    set -f
    for tok in $RAW_OPTS; do
        case "$tok" in
            rhgb) [ "$KEEP_RHGB" -eq 1 ] || continue ;;
            enforcing=0|enforcing=1|selinux=0) continue ;;
            init=*) continue ;;
        esac
        NEW_OPTS="${NEW_OPTS:+$NEW_OPTS }$tok"
    done
    set +f
    NEW_OPTS="${NEW_OPTS:+$NEW_OPTS }init=$INIT_PATH"
    if [ "$SE_PRESENT" -eq 1 ] && [ "$SELINUX_ENFORCING" -eq 0 ]; then
        NEW_OPTS="$NEW_OPTS enforcing=0"
    fi

    TMP="${DEST}.tmp.$$"
    if ! NEW_OPTS="$NEW_OPTS" awk '
        /^title[[:space:]]+/ {
            sub(/^title[[:space:]]+/, "")
            print "title " $0 " (graninit)"
            next
        }
        /^options[[:space:]]+/ {
            print "options " ENVIRON["NEW_OPTS"]
            next
        }
        { print }
    ' "$TPL" > "$TMP" || ! mv -f "$TMP" "$DEST"; then
        rm -f "$TMP"
        return 1
    fi
    return 0
)

if ! graninit_hook_main "$@"; then
    echo "graninit: warning: 95-graninit.install failed cleanly (non-fatal)" >&2
fi
exit 0
EOF
    chmod 755 "$tmp_hook"
    mv -f "$tmp_hook" "$hook_dir/95-graninit.install"
    echo "installed kernel-install hook $hook_dir/95-graninit.install"
}

install_pkg_hooks() {
    # Arch Linux ALPM hook
    if has_id arch artix || [ -d "$ROOT/etc/pacman.d" ]; then
        ah_dir="$ROOT/etc/pacman.d/hooks"
        mkdir -p "$ah_dir"
        tmp_ah="$ah_dir/.90-graninit.hook.tmp.$$"
        cat > "$tmp_ah" <<EOF
[Trigger]
Operation = Install
Operation = Upgrade
Operation = Remove
Type = Path
Target = usr/lib/systemd/system/*
Target = usr/lib/systemd/user/*

[Action]
Description = Refreshing graninit unit definitions...
When = PostTransaction
Exec = /bin/sh -c '"$INIT_PATH" import >/dev/null 2>&1 || true; if [ -d /etc/graninit/user/services.d ]; then "$INIT_PATH" import --user --system-defaults >/dev/null 2>&1 || true; fi; if [ -S /run/graninit/control ]; then "$INIT_PATH" daemon-reload >/dev/null 2>&1 || true; fi'
EOF
        mv -f "$tmp_ah" "$ah_dir/90-graninit.hook"
        echo "installed Arch ALPM hook $ah_dir/90-graninit.hook"
    fi

    # Fedora DNF5 actions plugin hook
    if has_id fedora rhel centos || [ -d "$ROOT/etc/dnf/libdnf5-plugins" ]; then
        if [ -f "$ROOT/usr/lib64/libdnf5/plugins/actions.so" ] \
            || [ -f "$ROOT/usr/lib/libdnf5/plugins/actions.so" ] \
            || [ -d "$ROOT/etc/dnf/libdnf5-plugins/actions.d" ]; then
            dh_dir="$ROOT/etc/dnf/libdnf5-plugins/actions.d"
            mkdir -p "$dh_dir"
            tmp_dh="$dh_dir/.90-graninit.actions.tmp.$$"
            cat > "$tmp_dh" <<EOF
# Refresh graninit units after DNF5 package transactions (libdnf5-plugin-actions)
post_transaction::::/bin/sh -c '"$INIT_PATH" import >/dev/null 2>&1 || true; if [ -d /etc/graninit/user/services.d ]; then "$INIT_PATH" import --user --system-defaults >/dev/null 2>&1 || true; fi; if [ -S /run/graninit/control ]; then "$INIT_PATH" daemon-reload >/dev/null 2>&1 || true; fi'
EOF
            mv -f "$tmp_dh" "$dh_dir/90-graninit.actions"
            echo "installed DNF5 actions hook $dh_dir/90-graninit.actions"
        else
            echo "note: libdnf5-plugin-actions is not installed; skipping DNF5 hook."
            echo "  To refresh units after dnf upgrades, run manually:"
            echo "    $INIT_PATH import && $INIT_PATH import --user --system-defaults"
        fi
    fi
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
            install_kernel_hook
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
    if [ "$DO_HOOKS" -eq 1 ] && [ "$ADD_BOOT_ENTRY" -eq 0 ]; then
        if [ -d "$ROOT/etc/kernel/install.d" ] || [ -d "$ROOT/usr/lib/kernel/install.d" ]; then
            install_kernel_hook
        fi
    fi
    if [ "$DO_IMPORT" -eq 1 ] || [ "$DO_HOOKS" -eq 1 ]; then
        install_pkg_hooks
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
    label_selinux_binary "$SBIN/graninit"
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
    if [ "$DO_IMPORT" -eq 1 ] || [ "$DO_HOOKS" -eq 1 ]; then
        install_pkg_hooks
    fi
else
    boot_entry
fi
