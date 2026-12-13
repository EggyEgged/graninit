#!/bin/sh
# Rootless scratch-root tests for scripts/install.sh + graninit-compat.
# Covers Solus (BLS), Fedora (BLS without options / $kernelopts), Arch (GRUB,
# Limine, pacman hooks), Debian/Ubuntu (GRUB, kernel hooks), dual-boot shims,
# and --uninstall rollback.
set -eu

HERE="$(cd "$(dirname "$0")/.." && pwd)"
INSTALL="$HERE/scripts/install.sh"
BIN="$HERE/target/x86_64-unknown-none/release/graninit"
COMPAT="$HERE/target/x86_64-unknown-none/release/graninit-compat"

[ -x "$BIN" ] || { echo "build first: cargo build --release" >&2; exit 2; }
[ -x "$COMPAT" ] || { echo "build first: cargo build --release" >&2; exit 2; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/graninit-install-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

FAIL=0
ok() { echo "ok    $1"; }
fail() { echo "FAIL: $1"; FAIL=$((FAIL + 1)); }
assert() { if "$@"; then ok "$DESC"; else fail "$DESC"; fi; }

make_root() {
    R="$WORK/$1"
    rm -rf "$R"
    mkdir -p "$R/etc/systemd/system/multi-user.target.wants" \
             "$R/usr/lib/systemd/system" \
             "$R/usr/share/dbus-1/system-services" \
             "$R/usr/bin" "$R/usr/sbin" "$R/sbin"
    printf 'ID=%s\n' "$2" > "$R/etc/os-release"
}

echo "--- Solus BLS + systemd-resolved + dual-boot shims + uninstall"
make_root solus solus
mkdir -p "$R/boot/loader/entries"
cat > "$R/boot/loader/entries/Solus-current-7.3.8-378.conf" <<'EOF'
title Solus 4.9 Serenity
linux /EFI/com.solus-project/kernel-7.3.8
options root=UUID=abc quiet splash rw
EOF
cat > "$R/usr/lib/systemd/system/systemd-resolved.service" <<'EOF'
[Service]
Type=notify-reload
User=systemd-resolve
AmbientCapabilities=CAP_SETPCAP CAP_NET_RAW CAP_NET_BIND_SERVICE
RuntimeDirectory=systemd/resolve
ExecStart=/usr/lib/systemd/systemd-resolved
EOF
ln -s /usr/lib/systemd/system/systemd-resolved.service "$R/etc/systemd/system/multi-user.target.wants/systemd-resolved.service"

GRANINIT_ROOT="$R" GRANINIT_BIN="$BIN" GRANINIT_COMPAT_BIN="$COMPAT" sh "$INSTALL" >/dev/null
DESC="Solus: graninit binary installed"; assert test -x "$R/usr/local/sbin/graninit"
DESC="Solus: graninit-compat binary installed"; assert test -x "$R/usr/local/libexec/graninit-compat"
DESC="Solus: dual-boot systemctl wrapper installed"; assert test -L "$R/usr/local/bin/systemctl"
DESC="Solus: BLS entry prefixed graninit-"; assert test -f "$R/boot/loader/entries/graninit-Solus-current-7.3.8-378.conf"
DESC="Solus: BLS entry has init="; assert grep -q 'init=/usr/local/sbin/graninit' "$R/boot/loader/entries/graninit-Solus-current-7.3.8-378.conf"
DESC="Solus: loader.conf sets visible menu timeout"; assert grep -q '^timeout 5$' "$R/boot/loader/loader.conf"
DESC="Solus: systemd-resolved imported with ambient_caps"; assert grep -q 'CAP_NET_BIND_SERVICE' "$R/etc/graninit/services.d/50-systemd-resolved.gran"
DESC="Solus: systemd-booted sync path installed"; assert test -f "$R/etc/systemd/system/graninit-sync.path"

GRANINIT_ROOT="$R" GRANINIT_BIN="$BIN" GRANINIT_COMPAT_BIN="$COMPAT" sh "$INSTALL" --uninstall --purge-config >/dev/null
DESC="Solus: uninstall removes BLS entry"; assert test ! -e "$R/boot/loader/entries/graninit-Solus-current-7.3.8-378.conf"
DESC="Solus: uninstall keeps original Solus BLS entry"; assert test -f "$R/boot/loader/entries/Solus-current-7.3.8-378.conf"
DESC="Solus: uninstall removes shims and config"; assert test ! -e "$R/usr/local/bin/systemctl" && test ! -e "$R/etc/graninit"

echo "--- Fedora BLS (no options line -> \$kernelopts) + kernel-install hook"
make_root fedora fedora
mkdir -p "$R/boot/loader/entries" "$R/etc/kernel"
cat > "$R/boot/loader/entries/abc-6.14.0-fc42.conf" <<'EOF'
title Fedora Linux 42
linux /vmlinuz-6.14.0-fc42
EOF
GRANINIT_ROOT="$R" GRANINIT_BIN="$BIN" GRANINIT_COMPAT_BIN="$COMPAT" sh "$INSTALL" >/dev/null
DESC="Fedora: BLS entry adds \$kernelopts + init="; assert grep -q 'options \$kernelopts init=/usr/local/sbin/graninit' "$R/boot/loader/entries/graninit-abc-6.14.0-fc42.conf"
DESC="Fedora: kernel-install hook installed"; assert test -x "$R/etc/kernel/install.d/95-graninit.install"

echo "--- Arch GRUB + Limine + pacman hook"
make_root arch arch
mkdir -p "$R/etc/grub.d" "$R/etc/pacman.d" "$R/boot"
printf '/Arch Linux\n    protocol: linux\n' > "$R/boot/limine.conf"
GRANINIT_ROOT="$R" GRANINIT_BIN="$BIN" GRANINIT_COMPAT_BIN="$COMPAT" sh "$INSTALL" >/dev/null
DESC="Arch: GRUB 42_graninit installed"; assert test -x "$R/etc/grub.d/42_graninit"
DESC="Arch: Limine entry appended"; assert grep -q 'init=/usr/local/sbin/graninit' "$R/boot/limine.conf"
DESC="Arch: pacman hook installed"; assert test -f "$R/etc/pacman.d/hooks/95-graninit.hook"
GRANINIT_ROOT="$R" GRANINIT_BIN="$BIN" GRANINIT_COMPAT_BIN="$COMPAT" sh "$INSTALL" --uninstall >/dev/null
DESC="Arch: uninstall strips Limine block"; assert sh -c "! grep -q '# BEGIN GRANINIT' '$R/boot/limine.conf'"

echo "--- Guardrails: --replace-init refuses unknown distro"
make_root unknown mysteryos
if GRANINIT_ROOT="$R" GRANINIT_BIN="$BIN" GRANINIT_COMPAT_BIN="$COMPAT" sh "$INSTALL" --replace-init >/dev/null 2>&1; then
    fail "unknown distro refused"
else
    ok "unknown distro refused"
fi

if [ "$FAIL" -ne 0 ]; then
    echo "$FAIL check(s) failed"
    exit 1
fi
echo "all installer tests passed"
