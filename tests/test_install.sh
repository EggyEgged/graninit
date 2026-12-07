#!/bin/sh
# Checks what `scripts/install.sh` does to scratch root filesystems, both
# usr-merged (/sbin -> usr/bin: Arch, Fedora, Void, Debian 12+) and split-usr
# (a real /sbin: Devuan, Gentoo, Alpine). Needs no root: GRANINIT_ROOT points
# the installer at a temporary tree.
#
# Usage: sh tests/test_install.sh [PATH_TO_GRANINIT]
set -eu

HERE="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-$HERE/target/x86_64-unknown-none/release/graninit}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/graninit-install-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
FAILS=0
R="$WORK/root"

fail() { echo "FAIL: $*" >&2; FAILS=$((FAILS + 1)); }
pass() { echo "ok    $*"; }
check() { # check DESCRIPTION COMMAND...
    what="$1"; shift
    if "$@"; then pass "$what"; else fail "$what"; fi
}

# setup LAYOUT ID [INIT_TARGET]: a root with kexec-tools' kexec, an init
# link and power commands. LAYOUT is "merged" or "split".
setup() {
    rm -rf "$R"
    mkdir -p "$R/usr/bin" "$R/usr/local" "$R/etc"
    if [ "$1" = merged ]; then
        ln -s usr/bin "$R/sbin"
        ln -s usr/bin "$R/bin"
    else
        mkdir -p "$R/sbin" "$R/bin"
    fi
    S="$R/sbin"
    printf '#!/bin/sh\necho kexec-tools\n' > "$S/kexec"
    chmod 755 "$S/kexec"
    printf 'NAME="%s"\nID=%s\n' "$2" "$2" > "$R/etc/os-release"
    case "${3:-runit-init}" in
        runit-init)
            printf '#!/bin/sh\necho runit halt\n' > "$S/halt"
            chmod 755 "$S/halt"
            ln -s runit-init "$S/init"
            ln -s halt "$S/poweroff"
            ln -s halt "$S/reboot"
            ;;
        *)
            ln -s "$3" "$S/init"
            for c in halt poweroff reboot shutdown; do ln -s "$3" "$S/$c"; done
            ;;
    esac
}

run_install() {
    GRANINIT_BIN="$BIN" GRANINIT_ROOT="$R" KERNEL_RELEASE=6.6.6-test \
        sh "$HERE/scripts/install.sh" "$@" > "$WORK/log" 2>&1
}

nothing_replaced() {
    [ "$(readlink "$R/sbin/init")" = "$1" ] && [ ! -e "$R/sbin/graninit" ] && [ ! -e "$R/sbin/init.pre-graninit" ]
}

kexec_intact() {
    [ -f "$R/sbin/kexec" ] && [ ! -L "$R/sbin/kexec" ] && [ "$(cat "$R/sbin/kexec")" = "$(printf '#!/bin/sh\necho kexec-tools')" ]
}

replaced() {
    for cmd in init poweroff reboot halt shutdown; do
        [ "$(readlink "$R/sbin/$cmd")" = graninit ] || { echo "  /sbin/$cmd is $(ls -l "$R/sbin/$cmd")" >&2; return 1; }
    done
    # The link resolves to the installed binary.
    cmp -s "$R/sbin/init" "$BIN"
}

for layout in merged split; do
    echo "--- $layout /usr"

    # Default mode: /usr/local/sbin only, /sbin untouched, on any distro.
    setup "$layout" debian /lib/systemd/systemd
    check "$layout: default install succeeds on Debian" run_install
    check "$layout: binary in /usr/local/sbin" test -x "$R/usr/local/sbin/graninit"
    check "$layout: graninitctl link" test "$(readlink "$R/usr/local/sbin/graninitctl")" = graninit
    check "$layout: default install leaves /sbin alone" nothing_replaced /lib/systemd/systemd
    check "$layout: no boot entry written by default" test ! -e "$R/etc/grub.d/42_graninit"
    check "$layout: trial boot line printed" grep -q "init=/usr/local/sbin/graninit" "$WORK/log"

    # --replace-init on runit: links, halt.runit, backups; kexec never touched.
    setup "$layout" void
    check "$layout: --replace-init on Void" run_install --replace-init
    check "$layout: init and power commands -> graninit" replaced
    check "$layout: /sbin/kexec untouched" kexec_intact
    check "$layout: runit's halt kept as halt.runit" grep -q "runit halt" "$R/sbin/halt.runit"
    check "$layout: previous init kept" test "$(readlink "$R/sbin/init.pre-graninit")" = runit-init
    check "$layout: previous halt kept" grep -q "runit halt" "$R/sbin/halt.pre-graninit"
    check "$layout: previous poweroff link kept" test "$(readlink "$R/sbin/poweroff.pre-graninit")" = halt
    check "$layout: no kexec warning without a stale link" sh -c "! grep -q kexec '$WORK/log'"
    if [ "$layout" = merged ]; then
        check "merged: binary landed in usr/bin" test -x "$R/usr/bin/graninit"
        check "merged: usr-merge reported" grep -q "usr-merged layout" "$WORK/log"
    else
        check "split: binary in a real /sbin" test -f "$R/sbin/graninit" -a ! -e "$R/usr/bin/graninit"
        check "split: no usr-merge report" sh -c "! grep -q 'usr-merged' '$WORK/log'"
    fi

    # Re-running keeps the first backups (the original init, not graninit).
    check "$layout: --replace-init twice" run_install --replace-init
    check "$layout: backup still the original init" test "$(readlink "$R/sbin/init.pre-graninit")" = runit-init
    check "$layout: no backup of graninit itself" sh -c "! grep -q 'kept the previous' '$WORK/log'"
    check "$layout: no systemd warning on runit" sh -c "! grep -q 'systemd was the init' '$WORK/log'"

    # systemd distributions: accepted, backed up, owner named.
    setup "$layout" arch /usr/lib/systemd/systemd
    check "$layout: --replace-init on Arch" run_install --replace-init
    check "$layout: Arch links replaced" replaced
    check "$layout: systemd's init kept" test "$(readlink "$R/sbin/init.pre-graninit")" = /usr/lib/systemd/systemd
    check "$layout: systemd's shutdown kept" test "$(readlink "$R/sbin/shutdown.pre-graninit")" = /usr/lib/systemd/systemd
    check "$layout: no halt.runit outside runit" test ! -e "$R/sbin/halt.runit"
    check "$layout: package owner named" grep -q "owned by systemd" "$WORK/log"
    check "$layout: systemd upgrade warning points at the boot entry" grep -q "WARNING: systemd was the init.*" "$WORK/log"
    check "$layout: warning names --add-boot-entry" grep -q "add-boot-entry" "$WORK/log"
    check "$layout: Arch kexec untouched" kexec_intact
done

echo "--- guardrails"
# Unknown distribution: refused without --any-distro, nothing changed.
setup split plan9 /sbin/other-init
if run_install --replace-init; then fail "--replace-init ran on an unknown distribution"; else pass "--replace-init refused on an unknown distribution"; fi
check "refusal changed nothing" nothing_replaced /sbin/other-init
check "--any-distro overrides" run_install --replace-init --any-distro
check "kexec untouched with --any-distro" kexec_intact
# ID_LIKE counts: Linux Mint is built on Ubuntu/Debian.
setup split linuxmint /lib/systemd/systemd
printf 'ID=linuxmint\nID_LIKE="ubuntu debian"\n' > "$R/etc/os-release"
check "accepted ID_LIKE=ubuntu debian" run_install --replace-init
for id in alpine gentoo fedora devuan; do
    setup split "$id" /sbin/openrc-init
    check "accepted $id" run_install --replace-init
done

# An older install's kexec -> graninit link is reported, not changed.
setup merged void
rm "$R/sbin/kexec"
ln -s graninit "$R/sbin/kexec"
check "install with a stale kexec link" run_install --replace-init
check "stale kexec link left alone" test "$(readlink "$R/sbin/kexec")" = graninit
check "stale kexec link reported" grep -q "kexec-tools" "$WORK/log"

echo "--- boot entries"
# GRUB: a 42_graninit script that wraps 10_linux.
setup merged debian /lib/systemd/systemd
mkdir -p "$R/etc/grub.d"
check "GRUB detected" run_install
check "GRUB: nothing written without --add-boot-entry" test ! -e "$R/etc/grub.d/42_graninit"
check "GRUB: --add-boot-entry offered" grep -q "add-boot-entry" "$WORK/log"
check "GRUB: --add-boot-entry" run_install --add-boot-entry
G="$R/etc/grub.d/42_graninit"
check "GRUB: script is executable" test -x "$G"
check "GRUB: /sbin untouched by --add-boot-entry" nothing_replaced /lib/systemd/systemd
# Run the generated script against a stand-in for 10_linux.
cat > "$WORK/10_linux" <<'EOF'
#!/bin/sh
echo "menuentry 'Debian GNU/Linux' --class debian \$menuentry_id_option 'gnulinux-simple-1234' {"
echo "	linux /vmlinuz root=UUID=1234 ro $GRUB_CMDLINE_LINUX"
echo "}"
echo "submenu 'Advanced options for Debian GNU/Linux' \$menuentry_id_option 'gnulinux-advanced-1234' {"
EOF
chmod 755 "$WORK/10_linux"
sed "s|/etc/grub.d/10_linux|$WORK/10_linux|g" "$G" > "$WORK/42_test"
GRUB_CMDLINE_LINUX="quiet" sh "$WORK/42_test" > "$WORK/grub.out"
check "GRUB: entry renamed" grep -q "^menuentry 'Debian GNU/Linux (graninit)'" "$WORK/grub.out"
check "GRUB: submenu renamed" grep -q "^submenu 'Advanced options for Debian GNU/Linux (graninit)'" "$WORK/grub.out"
check "GRUB: ids made unique" grep -q "'gnulinux-simple-1234-graninit'" "$WORK/grub.out"
check "GRUB: init= appended" grep -q "root=UUID=1234 ro quiet init=/usr/local/sbin/graninit" "$WORK/grub.out"
check "GRUB: second run keeps the script" run_install --add-boot-entry
check "GRUB: second run says so" grep -q "already there" "$WORK/log"

# Boot Loader Specification (systemd-boot; GRUB with BLS on Fedora).
setup merged fedora /usr/lib/systemd/systemd
mkdir -p "$R/etc/grub.d" "$R/boot/loader/entries"
E="$R/boot/loader/entries"
printf 'title Fedora Linux (6.5.0)\nversion 6.5.0\nlinux /vmlinuz-6.5.0\noptions root=UUID=abcd ro\n' > "$E/0123-6.5.0.conf"
printf 'title Fedora Linux (6.6.6-test)\nversion 6.6.6-test\nlinux /vmlinuz-6.6.6-test\ninitrd /initramfs-6.6.6-test.img\noptions root=UUID=abcd ro rhgb quiet\n' > "$E/0123-6.6.6-test.conf"
check "BLS: --add-boot-entry" run_install --add-boot-entry
N="$E/0123-6.6.6-test-graninit.conf"
check "BLS: entry for the running kernel" test -f "$N"
check "BLS: title marked" grep -q "^title Fedora Linux (6.6.6-test) (graninit)$" "$N"
check "BLS: init= appended and rhgb stripped" grep -q "^options root=UUID=abcd ro quiet init=/usr/local/sbin/graninit$" "$N"
check "BLS: kernel and initrd kept" grep -q "^initrd /initramfs-6.6.6-test.img$" "$N"
check "BLS preferred over grub.d" test ! -e "$R/etc/grub.d/42_graninit"
check "BLS: original entries unchanged" sh -c "! grep -q graninit '$E/0123-6.6.6-test.conf' '$E/0123-6.5.0.conf'"
check "BLS: second run" run_install --add-boot-entry
check "BLS: no second copy" test "$(ls "$E" | wc -l)" -eq 3

# No boot loader found: instructions only.
setup split alpine /bin/busybox
check "no boot loader: still installs" run_install --add-boot-entry
check "no boot loader: says so" grep -q "not recognised" "$WORK/log"

echo "--- --import"
setup merged void
mkdir -p "$R/usr/lib/systemd" "$R/etc/sv/sshd" "$R/var/service"
printf '#!/bin/sh\n' > "$R/usr/bin/sh"; chmod 755 "$R/usr/bin/sh"
printf '#!/bin/sh\n' > "$R/usr/bin/udevd"; chmod 755 "$R/usr/bin/udevd"
printf '#!/bin/sh\nexec sshd -D\n' > "$R/etc/sv/sshd/run"; chmod 755 "$R/etc/sv/sshd/run"
ln -s /etc/sv/sshd "$R/var/service/sshd"
check "--import" run_install --import
check "--import: early boot units" grep -q 'builtin = "fstab-root"' "$R/etc/graninit/services.d/00-early.gran"
check "--import: mounts and tmpfiles units" grep -q '"mount-local"' "$R/etc/graninit/services.d/15-mounts.gran"
# /sbin is searched before /usr/bin; on this usr-merged tree both lead to it.
check "--import: device manager" grep -Eq '"/(sbin|usr/bin)/udevd"' "$R/etc/graninit/services.d/10-devices.gran"
check "--import: runit service" grep -q '"/etc/sv/sshd/run"' "$R/etc/graninit/services.d/50-sshd.gran"
check "--import: graninit.conf" test -f "$R/etc/graninit/graninit.conf"
echo "# mine" >> "$R/etc/graninit/services.d/50-sshd.gran"
check "--import again" run_install --import
check "--import never overwrites" grep -q "# mine" "$R/etc/graninit/services.d/50-sshd.gran"
check "--import leaves /sbin alone" test "$(readlink "$R/sbin/init")" = runit-init

echo "--- Fedora desktop, SELinux, kernel-install & DNF5 hooks"
setup merged fedora /usr/lib/systemd/systemd
mkdir -p "$R/boot/loader/entries" "$R/etc/selinux" "$R/etc/kernel/install.d" "$R/etc/dnf/libdnf5-plugins" \
    "$R/usr/lib/systemd/system" "$R/usr/lib/systemd/user"
printf 'SELINUX=enforcing\nSELINUXTYPE=targeted\n' > "$R/etc/selinux/config"
printf '#!/bin/sh\n' > "$R/usr/bin/sh"; chmod 755 "$R/usr/bin/sh"
printf '#!/bin/sh\n' > "$R/usr/bin/dbus-broker-launch"; chmod 755 "$R/usr/bin/dbus-broker-launch"
printf '#!/bin/sh\n' > "$R/usr/bin/agetty"; chmod 755 "$R/usr/bin/agetty"
printf '#!/bin/sh\necho real-systemctl\n' > "$R/usr/bin/systemctl"; chmod 755 "$R/usr/bin/systemctl"
printf 'title Fedora Linux (45)\nversion 6.6.6-test\nlinux /vmlinuz-6.6.6-test\ninitrd /initramfs-6.6.6-test.img\noptions root=UUID=abcd ro rootflags=subvol=root rhgb quiet\n' \
    > "$R/boot/loader/entries/0123-6.6.6-test.conf"

check "Fedora: --desktop --add-boot-entry --systemctl-shim" run_install --desktop --add-boot-entry --systemctl-shim
check "Fedora: /usr/local/bin/systemctl shim created" test -L "$R/usr/local/bin/systemctl"
check "Fedora: shim resolves to graninit" cmp -s "$R/usr/local/bin/systemctl" "$BIN"
check "Fedora: /usr/bin/systemctl untouched" grep -q "real-systemctl" "$R/usr/bin/systemctl"
check "Fedora: user defaults imported" test -f "$R/etc/graninit/user/services.d/10-dbus-session.gran"
check "Fedora: user dbus-bridge imported" test -f "$R/etc/graninit/user/services.d/15-dbus-bridge.gran"
FN="$R/boot/loader/entries/0123-6.6.6-test-graninit.conf"
check "Fedora BLS: rootflags=subvol=root kept" grep -q "rootflags=subvol=root" "$FN"
check "Fedora BLS: rhgb stripped without plymouth-quit" sh -c "! grep -qw rhgb '$FN'"
check "Fedora BLS: quiet and init= present" grep -q "quiet init=/usr/local/sbin/graninit" "$FN"
check "Fedora BLS: enforcing=0 appended by default" grep -qw "enforcing=0" "$FN"
check "Fedora BLS: selinux=0 never emitted" sh -c "! grep -qw 'selinux=0' '$FN'"
check "Fedora: boot-entry.conf created" test -f "$R/etc/graninit/boot-entry.conf"
check "Fedora: 95-graninit.install executable" test -x "$R/etc/kernel/install.d/95-graninit.install"
check "Fedora: DNF5 hook skipped cleanly without plugin" grep -q "libdnf5-plugin-actions is not installed" "$WORK/log"
check "Fedora: DNF5 actions.d not created when absent" test ! -e "$R/etc/dnf/libdnf5-plugins/actions.d/90-graninit.actions"

# Test 95-graninit.install add and remove on kernel upgrade
printf 'title Fedora Linux (6.7.0)\nversion 6.7.0-fc45\nlinux /vmlinuz-6.7.0-fc45\noptions root=UUID=abcd ro rootflags=subvol=root rhgb quiet\n' \
    > "$R/boot/loader/entries/0123-6.7.0-fc45.conf"
check "kernel-install add creates -graninit.conf" env GRANINIT_ROOT="$R" KERNEL_INSTALL_BOOT_ROOT=/boot KERNEL_INSTALL_ENTRY_NAME=0123-6.7.0-fc45 \
    sh "$R/etc/kernel/install.d/95-graninit.install" add 6.7.0-fc45 /boot/x /boot/vmlinuz-6.7.0-fc45
check "kernel-install add entry exists" test -f "$R/boot/loader/entries/0123-6.7.0-fc45-graninit.conf"
check "kernel-install add keeps enforcing=0 and strips rhgb" grep -q "rootflags=subvol=root quiet init=/usr/local/sbin/graninit enforcing=0" "$R/boot/loader/entries/0123-6.7.0-fc45-graninit.conf"
check "kernel-install remove cleans -graninit.conf" env GRANINIT_ROOT="$R" KERNEL_INSTALL_BOOT_ROOT=/boot KERNEL_INSTALL_ENTRY_NAME=0123-6.7.0-fc45 \
    sh "$R/etc/kernel/install.d/95-graninit.install" remove 6.7.0-fc45 /boot/x
check "kernel-install remove deleted entry" test ! -e "$R/boot/loader/entries/0123-6.7.0-fc45-graninit.conf"
check "kernel-install remove kept stock entry" test -f "$R/boot/loader/entries/0123-6.7.0-fc45.conf"

# Test --selinux-enforcing and plymouth-quit rhgb preservation, plus DNF5 actions plugin present
rm -f "$FN"
printf '[plymouth-quit]\ntype = "oneshot"\nexec = ["/bin/true"]\n' > "$R/etc/graninit/services.d/50-plymouth.gran"
mkdir -p "$R/usr/lib64/libdnf5/plugins"
: > "$R/usr/lib64/libdnf5/plugins/actions.so"
check "Fedora: --add-boot-entry --selinux-enforcing --hooks" run_install --add-boot-entry --selinux-enforcing --hooks
check "Fedora enforcing: enforcing=0 omitted" sh -c "! grep -qw 'enforcing=0' '$FN'"
check "Fedora enforcing: selinux=0 never emitted" sh -c "! grep -qw 'selinux=0' '$FN'"
check "Fedora plymouth-quit: rhgb preserved" grep -qw "rhgb" "$FN"
check "Fedora DNF5: 90-graninit.actions installed" test -f "$R/etc/dnf/libdnf5-plugins/actions.d/90-graninit.actions"

echo "--- Arch systemd-boot, ALPM hook, and --uninstall rollback"
setup merged arch /usr/lib/systemd/systemd
mkdir -p "$R/efi/loader/entries" "$R/etc/pacman.d" "$R/usr/lib/systemd/system" "$R/usr/lib/systemd/user"
printf '#!/bin/sh\n' > "$R/usr/bin/sh"; chmod 755 "$R/usr/bin/sh"
printf '#!/bin/sh\n' > "$R/usr/bin/dbus-daemon"; chmod 755 "$R/usr/bin/dbus-daemon"
printf '#!/bin/sh\n' > "$R/usr/bin/agetty"; chmod 755 "$R/usr/bin/agetty"
printf 'title Arch Linux\nlinux /vmlinuz-linux\ninitrd /initramfs-linux.img\noptions root=UUID=5678 rw\n' \
    > "$R/efi/loader/entries/arch-linux.conf"
check "Arch: --desktop --add-boot-entry --systemctl-shim" run_install --desktop --add-boot-entry --systemctl-shim
AN="$R/efi/loader/entries/arch-linux-graninit.conf"
check "Arch BLS: entry in /efi/loader/entries" test -f "$AN"
check "Arch BLS: no enforcing=0 without SELinux" sh -c "! grep -qw 'enforcing=0' '$AN'"
check "Arch ALPM: 90-graninit.hook created" test -f "$R/etc/pacman.d/hooks/90-graninit.hook"
check "Arch ALPM: triggers on systemd system and user dirs" grep -q "usr/lib/systemd/user/\*" "$R/etc/pacman.d/hooks/90-graninit.hook"

# Test --replace-init + --uninstall rollback + idempotency + --purge-config
check "Arch: --replace-init before rollback" run_install --replace-init
check "uninstall removes entries, hooks, shim, and restores /sbin" run_install --uninstall
check "uninstall: BLS entry removed" test ! -e "$AN"
check "uninstall: stock BLS entry preserved" test -f "$R/efi/loader/entries/arch-linux.conf"
check "uninstall: ALPM hook removed" test ! -e "$R/etc/pacman.d/hooks/90-graninit.hook"
check "uninstall: 95-graninit.install removed" test ! -e "$R/etc/kernel/install.d/95-graninit.install"
check "uninstall: systemctl shim removed" test ! -e "$R/usr/local/bin/systemctl"
check "uninstall: /usr/local/sbin/graninit removed" test ! -e "$R/usr/local/sbin/graninit"
check "uninstall: /usr/local/sbin/graninitctl removed" test ! -e "$R/usr/local/sbin/graninitctl"
check "uninstall: /sbin/init restored" test "$(readlink "$R/sbin/init")" = /usr/lib/systemd/systemd
check "uninstall: /sbin/poweroff restored" test "$(readlink "$R/sbin/poweroff")" = /usr/lib/systemd/systemd
check "uninstall: /sbin/graninit removed" test ! -e "$R/sbin/graninit"
check "uninstall: /etc/graninit preserved by default" test -d "$R/etc/graninit/services.d"
check "uninstall: second run is idempotent" run_install --uninstall
check "uninstall: zero broken symlinks" sh -c 'for l in $(find "'"$R"'" -type l); do [ -e "$l" ] || [ "$(readlink "$l")" = /usr/lib/systemd/systemd ] || exit 1; done'
check "uninstall --purge-config removes /etc/graninit" run_install --uninstall --purge-config
check "uninstall --purge-config: /etc/graninit gone" test ! -e "$R/etc/graninit"

# Non-graninit /usr/local/bin/systemctl must NOT be deleted by --uninstall
setup merged debian /lib/systemd/systemd
mkdir -p "$R/usr/local/bin"
printf '#!/bin/sh\necho custom\n' > "$R/usr/local/bin/systemctl"; chmod 755 "$R/usr/local/bin/systemctl"
check "uninstall preserves non-graninit systemctl" run_install --uninstall
check "custom systemctl still present" grep -q "custom" "$R/usr/local/bin/systemctl"

echo "--- Batch 3 security checks: hooks, awk escapes, SELinux config, upgrade backup guard"
setup merged fedora /usr/lib/systemd/systemd
mkdir -p "$R/boot/loader/entries" "$R/etc/selinux" "$R/usr/lib64/libdnf5/plugins" "$R/etc/pacman.d"
: > "$R/usr/lib64/libdnf5/plugins/actions.so"
printf '#!/bin/sh\n' > "$R/usr/bin/sh"; chmod 755 "$R/usr/bin/sh"
printf '#!/bin/sh\n' > "$R/usr/bin/dbus-daemon"; chmod 755 "$R/usr/bin/dbus-daemon"
printf '#!/bin/sh\n' > "$R/usr/bin/agetty"; chmod 755 "$R/usr/bin/agetty"

# Malformed/empty /etc/selinux/config must NOT be treated as SELinux enabled (M11)
printf 'SELINUX=garbage\n' > "$R/etc/selinux/config"
printf 'title Fedora BS\nversion 6.7.0-fc45\nlinux /vmlinuz-6.7.0-fc45\noptions root=LABEL=Fedora\\040Root ro quiet\n' \
    > "$R/boot/loader/entries/0123-6.7.0-fc45.conf"
check "install succeeds with malformed selinux/config" run_install --add-boot-entry --hooks
check "SELINUX=garbage does not emit enforcing=0" sh -c "! grep -qw 'enforcing=0' '$R/boot/loader/entries/0123-6.7.0-fc45-graninit.conf'"
check "render_bls_entry preserves backslashes in options" grep -Fq 'root=LABEL=Fedora\040Root' "$R/boot/loader/entries/0123-6.7.0-fc45-graninit.conf"
check "ALPM hook quotes INIT_PATH" grep -Fq '"/usr/local/sbin/graninit"' "$R/etc/pacman.d/hooks/90-graninit.hook"
check "DNF5 actions hook quotes INIT_PATH" grep -Fq '"/usr/local/sbin/graninit"' "$R/etc/dnf/libdnf5-plugins/actions.d/90-graninit.actions"

# Valid SELINUX=permissive + kernel-install hook with backslash options + fixed-string grep (H18, M11)
printf 'SELINUX=permissive\n' > "$R/etc/selinux/config"
printf 'title Dummy\nlinux /vmlinuz-other\noptions ro version-6x8x0\n' > "$R/boot/loader/entries/0000-other.conf"
printf 'title Fedora Target\nversion 6.8.0\nlinux /vmlinuz-6.8.0\noptions root=LABEL=My\\040Disk ro quiet\n' \
    > "$R/boot/loader/entries/0123-6.8.0.conf"
check "95-graninit.install matches exact kernel version and preserves backslashes" \
    env GRANINIT_ROOT="$R" KERNEL_INSTALL_BOOT_ROOT=/boot \
    sh "$R/etc/kernel/install.d/95-graninit.install" add 6.8.0 /boot/x /boot/vmlinuz-6.8.0
check "fixed-string grep matched 6.8.0, not 6x8x0" test -f "$R/boot/loader/entries/0123-6.8.0-graninit.conf"
check "6x8x0 dummy entry left untouched" test ! -e "$R/boot/loader/entries/0000-other-graninit.conf"
check "hook preserves \\040 in NEW_OPTS" grep -Fq 'root=LABEL=My\040Disk' "$R/boot/loader/entries/0123-6.8.0-graninit.conf"
check "SELINUX=permissive adds enforcing=0 via hook" grep -qw 'enforcing=0' "$R/boot/loader/entries/0123-6.8.0-graninit.conf"

# Non-eval boot-entry.conf and non-fatal 95-graninit.install exit 0 (H18)
rm -f "$WORK/pwned"
printf 'INIT_PATH="/usr/sbin/bad $(touch %s/pwned)"\nSELINUX_ENFORCING=0\nKEEP_RHGB=0\n' "$WORK" \
    > "$R/etc/graninit/boot-entry.conf"
check "95-graninit.install exits 0 on malformed boot-entry.conf" \
    env GRANINIT_ROOT="$R" KERNEL_INSTALL_BOOT_ROOT=/boot \
    sh "$R/etc/kernel/install.d/95-graninit.install" add 6.8.0 /boot/x /boot/vmlinuz-6.8.0 2>/dev/null
check "boot-entry.conf is never shell-evaluated" test ! -e "$WORK/pwned"

# Unsafe INIT_PATH rejected cleanly by install.sh (H18)
check "unsafe PREFIX with space rejected" sh -c "! PREFIX='$R/bad path' sh '$HERE/scripts/install.sh' >/dev/null 2>&1"

# --uninstall must NOT overwrite upgraded non-graninit /sbin/init with .pre-graninit (M11)
setup merged arch /usr/lib/systemd/systemd
check "Arch: --replace-init creates .pre-graninit" run_install --replace-init
rm -f "$R/sbin/init"
printf '#!/bin/sh\necho upgraded-systemd\n' > "$R/sbin/init"; chmod 755 "$R/sbin/init"
check "uninstall succeeds after distro upgrade" run_install --uninstall
check "upgraded non-graninit /sbin/init preserved" grep -q "upgraded-systemd" "$R/sbin/init"
check "pre-graninit backup left alone rather than clobbering" test -L "$R/sbin/init.pre-graninit"

if [ "$FAILS" -ne 0 ]; then
    echo "$FAILS check(s) failed" >&2
    exit 1
fi
echo "all install checks passed"
