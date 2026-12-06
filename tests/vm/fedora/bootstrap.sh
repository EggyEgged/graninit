#!/bin/sh
# Rootless Fedora image builder for QEMU VM verification.
#
# Uses dnf --installroot + dracut inside unshare --map-auto --map-root-user,
# then packs a Btrfs image with subvol=root and subvol=home (when mkfs.btrfs
# is installed) or ext4 via mke2fs -d.
#
# usage: bootstrap.sh GRANINIT_BINARY [--rebuild-base]
# Output: $VM_CACHE/fedora/{vmlinuz,initrd,root.img,cmdline,release}

DISTRO=fedora
. "$(dirname -- "$0")/../lib/common.sh"

bin=$(realpath "$1")
out="$VM_CACHE/fedora"
rel=${FEDORA_REL:-$(sed -n 's/^VERSION_ID=//p' /etc/os-release 2>/dev/null | head -n1)}
rel=${rel:-42}
tree_dir="$out/tree"
uuid=6a1b0c3e-2a4f-4e0b-9a7e-a1913e000004
mkdir -p "$out"

[ "${2:-}" = --rebuild-base ] && rm_tree "$tree_dir"

if [ ! -f "$tree_dir/.base-done" ]; then
    rm_tree "$tree_dir"
    mkdir -p "$tree_dir"
    log "installing Fedora $rel packages into $tree_dir with dnf"
    uns dnf -y \
        --installroot="$tree_dir" \
        --releasever="$rel" \
        --use-host-config \
        --setopt=cachedir="$out/dnf-cache" \
        --setopt=system_cachedir="$out/dnf-cache" \
        --setopt=persistdir="$tree_dir/var/lib/dnf" \
        --setopt=system_state_dir="$tree_dir/usr/lib/sysimage/libdnf5" \
        --setopt=transaction_history_dir="$tree_dir/usr/lib/sysimage/libdnf5" \
        --setopt=logdir="$out/dnf-log" \
        --setopt=install_weak_deps=False \
        --nogpgcheck \
        install \
        filesystem setup bash coreutils grep gawk sed \
        kernel-core systemd systemd-udev dbus-broker util-linux iproute kmod \
        e2fsprogs btrfs-progs zram-generator zram-generator-defaults \
        NetworkManager selinux-policy-targeted policycoreutils dracut
    log "building initramfs with dracut"
    uchroot "$tree_dir" /bin/sh -eu -c '
        kver=$(ls /usr/lib/modules | sort -V | tail -n1)
        [ -n "$kver" ] || exit 1
        mkdir -p /boot
        dracut --no-hostonly --force --kver "$kver" \
            --add-drivers "btrfs zram virtio_blk virtio_net i6300esb" \
            "/boot/initramfs-vm.img"
        cp "/usr/lib/modules/$kver/vmlinuz" /boot/vmlinuz-vm
    '
    uns dnf -y --installroot="$tree_dir" --releasever="$rel" clean all >/dev/null 2>&1 || true
    sed -n 's/^PRETTY_NAME=//p' "$tree_dir/etc/os-release" | tr -d '"' > "$out/release"
    uns touch "$tree_dir/.base-done"
fi

# Install graninit, probe, watchdog module, and import units on an isolated copy
# when building a Btrfs image so tree stays clean and caches fast.
stage="$out/stage"
rm_tree "$stage"
uns cp -a "$tree_dir" "$stage"
probe="$VM_DIR/probe/graninit-vm-probe"

if command -v mkfs.btrfs >/dev/null 2>&1; then
    uns sh -eu -c '
        r=$1 bin=$2 probe=$3 uuid=$4 extra=$5
        rm -rf "$r/etc/graninit" "$r/usr/local/sbin/graninit" "$r/usr/local/bin/systemctl" "$r/usr/local/libexec/graninit-vm-probe"
        mkdir -p "$r/usr/local/sbin" "$r/usr/local/bin" "$r/usr/local/libexec"
        install -m 0755 "$bin" "$r/usr/local/sbin/graninit"
        ln -sfn ../sbin/graninit "$r/usr/local/bin/systemctl"
        install -m 0755 "$probe" "$r/usr/local/libexec/graninit-vm-probe"
        printf "graninit-fedora\n" > "$r/etc/hostname"
        {
            printf "# Written by tests/vm (Fedora Btrfs subvolumes)\n"
            printf "UUID=%s / btrfs rw,subvol=root,compress=zstd:1 0 0\n" "$uuid"
            printf "UUID=%s /home btrfs rw,subvol=home,compress=zstd:1 0 0\n" "$uuid"
            printf "%s\n" "$extra"
        } > "$r/etc/fstab"
    ' fstab "$stage" "$bin" "$probe" "$uuid" "$(data_fstab)"
    uchroot "$stage" /usr/local/sbin/graninit import --from systemd
    uchroot "$stage" /usr/local/libexec/graninit-vm-probe install
    uns sh -eu -c '
        r=$1
        mkdir -p "$r/etc/modules-load.d"
        printf "i6300esb\n" > "$r/etc/modules-load.d/graninit-vm-watchdog.conf"
        if grep -q "^\[graninit\]" "$r/etc/graninit/graninit.conf"; then
            sed -i "s/^\[graninit\]\$/[graninit]\nwatchdog_sec = 6/" "$r/etc/graninit/graninit.conf"
        else
            printf "\n[graninit]\nwatchdog_sec = 6\n" >> "$r/etc/graninit/graninit.conf"
        fi
    ' watchdog "$stage"

    btrfs_fs="$out/btrfs-root"
    rm_tree "$btrfs_fs"
    uns sh -eu -c '
        st=$1 bfs=$2
        mkdir -p "$bfs"
        mv "$st" "$bfs/root"
        mkdir -p "$bfs/home" "$bfs/root/home"
        if [ -d "$bfs/root/home" ]; then :; fi
    ' layout "$stage" "$btrfs_fs"
    used=$(uns du -sxm "$btrfs_fs" | cut -f1)
    size=$(( used + used / 2 + 512 ))
    log "building ${size}M btrfs image (subvol=root, subvol=home) from ${used}M tree"
    rm -f "$out/root.img.part"
    truncate -s "${size}M" "$out/root.img.part"
    uns mkfs.btrfs -q -L fedora -U "$uuid" -r "$btrfs_fs" -u rw:root -u rw:home "$out/root.img.part"
    mv "$out/root.img.part" "$out/root.img"
    rm_tree "$btrfs_fs"
    echo "root=UUID=$uuid rootflags=subvol=root ro enforcing=0" > "$out/cmdline"
else
    assemble "$stage" "$out/root.img" "$uuid" graninit-fedora "$bin"
    rm_tree "$stage"
    echo "root=UUID=$uuid ro enforcing=0" > "$out/cmdline"
fi

cp "$tree_dir/boot/vmlinuz-vm" "$out/vmlinuz"
cp "$tree_dir/boot/initramfs-vm.img" "$out/initrd"
log "image ready: $out"
