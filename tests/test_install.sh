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
# ID_LIKE counts: Granola is built on Void, Linux Mint on Ubuntu/Debian.
setup merged granola-desktop
printf 'ID=granola-desktop\nID_LIKE="granola void"\n' > "$R/etc/os-release"
check "accepted ID_LIKE=granola" run_install --replace-init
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
check "BLS: init= appended" grep -q "^options root=UUID=abcd ro rhgb quiet init=/usr/local/sbin/graninit$" "$N"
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

if [ "$FAILS" -ne 0 ]; then
    echo "$FAILS check(s) failed" >&2
    exit 1
fi
echo "all install checks passed"
