#!/bin/sh
# Rootless Debian trixie image for hosts without mkosi (see mkosi.conf for the
# mkosi build of the same package set):
#
#   the official debuerreotype trixie rootfs (the debian:trixie container
#   image, verified against its OCI manifest digest)
#   + apt-get install linux-image-amd64 systemd systemd-sysv udev dbus
#     util-linux iproute2 kmod, inside a user-namespace chroot
#   -> cached base tree, then (every graninit change) graninit + `graninit
#   import` against the real /etc/systemd/system and /usr/lib/systemd/system
#   -> ext4 via `mke2fs -d`.
#
# usage: bootstrap.sh GRANINIT_BINARY [--rebuild-base]
# Output: $VM_CACHE/debian/{vmlinuz,initrd,root.img,cmdline,release}

DISTRO=debian
. "$(dirname -- "$0")/../lib/common.sh"

bin=$(realpath "$1")
out="$VM_CACHE/debian"
art=${DEBIAN_ARTIFACTS:-https://raw.githubusercontent.com/debuerreotype/docker-debian-artifacts/dist-amd64}
root="$out/tree"
uuid=6a1b0c3e-2a4f-4e0b-9a7e-a1913e000002
mkdir -p "$out"

[ "${2:-}" = --rebuild-base ] && rm_tree "$root"

if [ ! -f "$root/.base-done" ]; then
    rm_tree "$root"
    manifest="$out/image-manifest.json"
    rm -f "$manifest"
    fetch "$art/trixie/oci/blobs/image-manifest.json" "$manifest"
    sum=$(python3 -I -c 'import json,sys; m=json.load(open(sys.argv[1])); print(m["layers"][0]["digest"].split(":",1)[1])' "$manifest")
    fetch "$art/trixie/oci/blobs/rootfs.tar.gz" "$out/rootfs-$sum.tar.gz" "$sum"
    log "extracting the trixie rootfs"
    mkdir -p "$root"
    uns tar -xpzf "$out/rootfs-$sum.tar.gz" -C "$root" --numeric-owner
    log "installing packages with the image's own apt"
    uchroot "$root" /bin/sh -eu -c '
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -q
        apt-get install -q -y --no-install-recommends \
            linux-image-amd64 systemd systemd-sysv udev dbus util-linux iproute2 kmod \
            initramfs-tools e2fsprogs
        # Container-only tweaks of the docker image that a real install lacks.
        rm -f /usr/sbin/policy-rc.d /.dockerenv
        apt-get clean
    '
    sed -n 's/^PRETTY_NAME=//p' "$root/etc/os-release" | tr -d '"' > "$out/release"
    uns touch "$root/.base-done"
fi

assemble "$root" "$out/root.img" "$uuid" graninit-debian "$bin"
# /boot/vmlinuz and /boot/initrd.img point at the installed kernel.
kernel=$(ls "$root"/boot/vmlinuz-* | sort -V | tail -n1)
initrd=$(ls "$root"/boot/initrd.img-* | sort -V | tail -n1)
cp "$kernel" "$out/vmlinuz"
cp "$initrd" "$out/initrd"
# Debian's installer boots with "ro"; graninit's fstab builtin remounts rw.
echo "root=UUID=$uuid ro" > "$out/cmdline"
log "image ready: $out"
