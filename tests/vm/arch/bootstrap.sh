#!/bin/sh
# Rootless Arch Linux image for hosts without mkosi (see mkosi.conf for the
# mkosi build of the same package set):
#
#   the official archlinux-bootstrap tarball (sha256 from the release's
#   sha256sums.txt)
#   + pacman -S linux systemd udev dbus util-linux iproute2 kmod, inside a
#     user-namespace chroot, with the archlinux keyring
#   + an initramfs without mkinitcpio's autodetect (the chroot would detect
#     the build host's hardware, not QEMU's)
#   -> cached base tree, then (every graninit change) graninit + `graninit
#   import` against the real /usr/lib/systemd/system -> ext4 via `mke2fs -d`.
#
# usage: bootstrap.sh GRANINIT_BINARY [--rebuild-base]
# Output: $VM_CACHE/arch/{vmlinuz,initrd,root.img,cmdline,release}

DISTRO=arch
. "$(dirname -- "$0")/../lib/common.sh"

bin=$(realpath "$1")
out="$VM_CACHE/arch"
mirror=${ARCH_MIRROR:-https://geo.mirror.pkgbuild.com}
root="$out/tree"
uuid=6a1b0c3e-2a4f-4e0b-9a7e-a1913e000003
mkdir -p "$out"

[ "${2:-}" = --rebuild-base ] && rm_tree "$root"

if [ ! -f "$root/.base-done" ]; then
    rm_tree "$root"
    rm -f "$out/sha256sums.txt"
    fetch "$mirror/iso/latest/sha256sums.txt" "$out/sha256sums.txt"
    sum=$(awk '$2 == "archlinux-bootstrap-x86_64.tar.zst" { print $1 }' "$out/sha256sums.txt")
    [ -n "$sum" ] || die "no archlinux-bootstrap-x86_64.tar.zst in sha256sums.txt"
    fetch "$mirror/iso/latest/archlinux-bootstrap-x86_64.tar.zst" "$out/bootstrap-$sum.tar.zst" "$sum"
    log "extracting the bootstrap tarball"
    stage="$out/stage"
    rm_tree "$stage"
    mkdir -p "$stage"
    uns tar --zstd -xpf "$out/bootstrap-$sum.tar.zst" -C "$stage" --numeric-owner
    uns mv "$stage/root.x86_64" "$root"
    rm_tree "$stage"
    log "installing packages with the image's own pacman"
    printf 'Server = %s/$repo/os/$arch\n' "$mirror" | uns tee "$root/etc/pacman.d/mirrorlist" >/dev/null
    uchroot "$root" /bin/sh -eu -c '
        # pacman cannot work out free space inside the namespace; its
        # Landlock download sandbox is not available in every kernel.
        sed -i -e "s/^CheckSpace/#CheckSpace/" -e "s/^#\?DisableSandbox.*/DisableSandbox/" /etc/pacman.conf
        grep -q "^DisableSandbox" /etc/pacman.conf || sed -i "/^\[options\]/a DisableSandbox" /etc/pacman.conf
        pacman-key --init
        pacman-key --populate archlinux
        pacman -Syu --noconfirm --needed linux systemd udev dbus util-linux iproute2 kmod e2fsprogs mkinitcpio
        kver=$(ls /usr/lib/modules | sort -V | tail -n1)
        mkinitcpio -k "$kver" -S autodetect -g /boot/initramfs-vm.img
        pacman -Scc --noconfirm >/dev/null
        sed -i -e "s/^#CheckSpace/CheckSpace/" /etc/pacman.conf
    '
    sed -n 's/^PRETTY_NAME=//p' "$root/etc/os-release" | tr -d '"' > "$out/release"
    uns touch "$root/.base-done"
fi

assemble "$root" "$out/root.img" "$uuid" graninit-arch "$bin"
cp "$root/boot/vmlinuz-linux" "$out/vmlinuz"
cp "$root/boot/initramfs-vm.img" "$out/initrd"
# Arch's boot loader entries use "rw"; use "ro" so the fstab builtin's
# remount is exercised as on Debian and Alpine.
echo "root=UUID=$uuid ro" > "$out/cmdline"
log "image ready: $out"
