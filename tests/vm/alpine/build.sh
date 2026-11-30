#!/bin/sh
# Builds the Alpine Linux test image without root, mounts or a VM:
#
#   alpine-minirootfs (latest-stable, sha256 from latest-releases.yaml)
#   + apk add alpine-base openrc linux-virt ... inside a user-namespace chroot
#   + the runlevels setup-alpine enables on a VM install
#   -> cached base tree, then (every graninit change) graninit + `graninit
#   import` against the real /etc/init.d and /etc/runlevels -> ext4 via
#   `mke2fs -d`.
#
# usage: build.sh GRANINIT_BINARY [--rebuild-base]
# Output: $VM_CACHE/alpine/{vmlinuz,initrd,root.img,cmdline,release}

DISTRO=alpine
. "$(dirname -- "$0")/../lib/common.sh"

bin=$(realpath "$1")
out="$VM_CACHE/alpine"
mirror=${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
branch=${ALPINE_BRANCH:-latest-stable}
root="$out/tree"
uuid=6a1b0c3e-2a4f-4e0b-9a7e-a1913e000001
mkdir -p "$out"

[ "${2:-}" = --rebuild-base ] && rm_tree "$root"

if [ ! -f "$root/.base-done" ]; then
    rm_tree "$root"
    yaml="$out/latest-releases.yaml"
    rm -f "$yaml"
    fetch "$mirror/$branch/releases/x86_64/latest-releases.yaml" "$yaml"
    # The minirootfs entry: its file name and sha256.
    set -- $(awk '
        /flavor:/ { f = $2 }
        f == "alpine-minirootfs" && /file:/ { file = $2 }
        f == "alpine-minirootfs" && /sha256:/ { sum = $2 }
        f == "alpine-minirootfs" && /version:/ { ver = $2 }
        END { print file, sum, ver }' "$yaml")
    [ $# -eq 3 ] || die "no alpine-minirootfs entry in latest-releases.yaml"
    file=$1 sum=$2 ver=$3
    fetch "$mirror/$branch/releases/x86_64/$file" "$out/$file" "$sum"
    log "extracting $file"
    mkdir -p "$root"
    uns tar -xpzf "$out/$file" -C "$root" --numeric-owner
    log "installing packages with the image's own apk"
    # A VM install as setup-alpine leaves it: OpenRC, the virt kernel and its
    # initramfs, e2fsprogs for the fsck pass in fstab, syslog/cron from
    # BusyBox, and D-Bus. mdev is Alpine's default device manager.
    uchroot "$root" /sbin/apk add --no-progress \
        alpine-base openrc busybox-openrc busybox-mdev-openrc linux-virt mkinitfs \
        e2fsprogs dbus dbus-openrc
    log "enabling the runlevels of a setup-alpine VM install"
    uchroot "$root" /bin/sh -eu -c '
        for s in devfs dmesg mdev hwdrivers; do rc-update add $s sysinit; done
        for s in modules sysctl hostname bootmisc syslog networking seedrng; do rc-update add $s boot; done
        for s in mount-ro killprocs savecache; do rc-update add $s shutdown; done
        for s in crond dbus; do rc-update add $s default; done
        printf "auto lo\niface lo inet loopback\n" > /etc/network/interfaces
    '
    # mkinitfs ran as the kernel package trigger; make sure of it.
    if [ ! -s "$root/boot/initramfs-virt" ]; then
        kver=$(ls "$root/lib/modules" | head -n1)
        uchroot "$root" mkinitfs -o /boot/initramfs-virt "$kver"
    fi
    printf '%s\n' "$ver" > "$out/release"
    uns touch "$root/.base-done"
fi

assemble "$root" "$out/root.img" "$uuid" graninit-alpine "$bin"
cp "$root/boot/vmlinuz-virt" "$out/vmlinuz"
cp "$root/boot/initramfs-virt" "$out/initrd"
# Alpine's initramfs mounts root read-only unless told otherwise; fstab's
# builtin then remounts it read-write, which the probe checks.
echo "root=/dev/vda rootfstype=ext4 modules=ext4 ro" > "$out/cmdline"
log "image ready: $out"
