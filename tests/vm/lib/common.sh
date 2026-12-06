# Shared helpers for the rootless VM image builders. Sourced, not executed.
#
# Everything here runs as an ordinary user. Root inside the image is the
# user's own uid seen through a user namespace (`unshare --map-auto
# --map-root-user`), with the /etc/subuid range mapped to the image's other
# uids, so package managers can chown files and `mke2fs -d` records the
# ownership the packages asked for. Nothing is ever mounted on the host.

set -eu

VM_CACHE=${GRANINIT_VM_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/graninit-vm}
VM_DIR=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
# shellcheck source=datadisk.conf
. "$VM_DIR/lib/datadisk.conf"

log() { printf '[%s] %s\n' "${DISTRO:-vm}" "$*" >&2; }
die() { log "error: $*"; exit 1; }

# Prints the missing host dependencies of the rootless builders (empty: none).
missing_deps() {
    m=""
    for t in curl tar unshare newuidmap newgidmap mke2fs sha256sum "$@"; do
        command -v "$t" >/dev/null 2>&1 || m="$m $t"
    done
    if command -v unshare >/dev/null 2>&1 && ! unshare --help 2>&1 | grep -q -- --map-auto; then
        m="$m unshare(util-linux>=2.38,--map-auto)"
    fi
    me=$(id -un)
    grep -q "^$me:" /etc/subuid 2>/dev/null || m="$m /etc/subuid-entry-for-$me"
    grep -q "^$me:" /etc/subgid 2>/dev/null || m="$m /etc/subgid-entry-for-$me"
    printf '%s' "$m"
}

# Runs a command as root of a user namespace that maps the subuid range.
uns() { unshare --map-auto --map-root-user -- "$@"; }

# Runs a command chrooted into ROOT with /dev, /proc, /sys and the host's DNS
# configuration, all in a private mount and PID namespace that vanish with it.
uchroot() {
    root=$1
    shift
    unshare --map-auto --map-root-user --mount --pid --fork --kill-child -- \
        sh -eu -c '
            r=$1; shift
            for d in dev proc sys tmp run; do mkdir -p "$r/$d"; done
            # A private /dev with only the harmless nodes, and a read-only
            # /sys: package scripts (systemd-tmpfiles) must not touch the
            # host devices, even though the namespace could not chown them.
            mount -t tmpfs -o mode=0755,nosuid tmpfs "$r/dev"
            for n in null zero full random urandom tty; do
                : > "$r/dev/$n"
                mount --bind "/dev/$n" "$r/dev/$n"
            done
            mkdir -p "$r/dev/pts" "$r/dev/shm"
            mount -t tmpfs -o mode=1777 tmpfs "$r/dev/shm"
            ln -s /proc/self/fd "$r/dev/fd"
            ln -s /proc/self/fd/0 "$r/dev/stdin"
            ln -s /proc/self/fd/1 "$r/dev/stdout"
            ln -s /proc/self/fd/2 "$r/dev/stderr"
            mount -t proc proc "$r/proc"
            mount --rbind /sys "$r/sys"
            mount -o remount,bind,ro "$r/sys"
            mount -t tmpfs -o mode=1777 tmpfs "$r/tmp"
            mount -t tmpfs -o mode=0755 tmpfs "$r/run"
            # DNS for the package manager, without touching the image file.
            saved=""
            if [ -e "$r/etc/resolv.conf" ] || [ -L "$r/etc/resolv.conf" ]; then
                saved="$r/etc/.resolv.conf.uchroot"
                mv "$r/etc/resolv.conf" "$saved"
            fi
            cat /etc/resolv.conf > "$r/etc/resolv.conf"
            set +e
            env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
                HOME=/root TERM=dumb LANG=C.UTF-8 chroot "$r" "$@"
            rc=$?
            rm -f "$r/etc/resolv.conf"
            [ -z "$saved" ] || mv "$saved" "$r/etc/resolv.conf"
            exit $rc
        ' uchroot "$root" "$@"
}

# fetch URL DEST [SHA256]: downloads once into the cache, verifying the hash.
fetch() {
    url=$1 dest=$2 sum=${3:-}
    if [ ! -s "$dest" ]; then
        log "downloading $url"
        mkdir -p "$(dirname "$dest")"
        curl -fL --retry 3 --proto '=https' -o "$dest.part" "$url"
        mv "$dest.part" "$dest"
    fi
    if [ -n "$sum" ]; then
        have=$(sha256sum "$dest" | cut -d' ' -f1)
        if [ "$have" != "$sum" ]; then
            rm -f "$dest"
            die "sha256 mismatch for $url: got $have, want $sum"
        fi
    fi
}

# Removes a directory that may hold files owned by subordinate uids.
rm_tree() { [ ! -e "$1" ] || uns rm -rf "$1"; }

# The fstab lines of the second disk (see datadisk.conf). The space in the
# label is written \040, as fstab(5) wants.
data_fstab() {
    printf '# graninit-vm-data: second disk, tests/vm/lib/datadisk.conf\n'
    printf 'UUID=%s /data ext4 defaults,nofail 0 2\n' "$DATA_UUID"
    printf 'LABEL=%s /data2 ext4 defaults,nofail 0 0\n' "$(printf '%s' "$DATA_LABEL" | sed 's/ /\\040/g')"
    printf 'PARTUUID=%s none swap sw,nofail 0 0' "$SWAP_PARTUUID"
}

# assemble ROOT IMAGE UUID HOSTNAME GRANINIT [IMPORT_ARGS...]
#
# Turns a cached base tree into a bootable root filesystem image: installs
# graninit and the VM probe, writes the hostname and an fstab like the
# distribution installer would, runs `graninit import` inside the image
# against its real init configuration, then builds an ext4 image from the
# tree with `mke2fs -d` (no mount, no root). The graninit files of a previous
# assembly are removed first, so every image starts from the same packages.
assemble() {
    root=$1 image=$2 uuid=$3 host=$4 bin=$5
    shift 5
    probe="$VM_DIR/probe/graninit-vm-probe"
    log "installing graninit and the probe"
    uns sh -eu -c '
        r=$1 bin=$2 probe=$3 host=$4 uuid=$5 extra=$6
        rm -rf "$r/etc/graninit" "$r/usr/local/sbin/graninit" "$r/usr/local/bin/systemctl" "$r/usr/local/libexec/graninit-vm-probe"
        mkdir -p "$r/usr/local/sbin" "$r/usr/local/bin" "$r/usr/local/libexec"
        install -m 0755 "$bin" "$r/usr/local/sbin/graninit"
        ln -sfn ../sbin/graninit "$r/usr/local/bin/systemctl"
        install -m 0755 "$probe" "$r/usr/local/libexec/graninit-vm-probe"
        printf "%s\n" "$host" > "$r/etc/hostname"
        printf "# Written by tests/vm (as a distribution installer would)\nUUID=%s / ext4 rw,relatime 0 1\n" "$uuid" > "$r/etc/fstab"
        printf "%s\n" "$extra" >> "$r/etc/fstab"
    ' assemble "$root" "$bin" "$probe" "$host" "$uuid" "$(data_fstab)"
    log "running graninit import $* inside the image"
    uchroot "$root" /usr/local/sbin/graninit import "$@"
    uchroot "$root" /usr/local/libexec/graninit-vm-probe install
    # The hardware watchdog QEMU gives every VM (-device i6300esb): its driver
    # is loaded at boot and PID 1 pets /dev/watchdog (see the probe).
    uns sh -eu -c '
        r=$1
        mkdir -p "$r/etc/modules-load.d"
        printf "i6300esb\n" > "$r/etc/modules-load.d/graninit-vm-watchdog.conf"
        if grep -q "^\[graninit\]" "$r/etc/graninit/graninit.conf"; then
            sed -i "s/^\[graninit\]\$/[graninit]\nwatchdog_sec = 6/" "$r/etc/graninit/graninit.conf"
        else
            printf "\n[graninit]\nwatchdog_sec = 6\n" >> "$r/etc/graninit/graninit.conf"
        fi
    ' watchdog "$root"
    # Size: the tree plus a third, at least 256 MiB of free space.
    used=$(uns du -sxm "$root" | cut -f1)
    size=$(( used + used / 3 + 256 ))
    log "building ${size}M ext4 image from ${used}M tree"
    rm -f "$image.part"
    truncate -s "${size}M" "$image.part"
    uns mke2fs -q -F -t ext4 -L root -U "$uuid" -E root_owner=0:0 -d "$root" "$image.part"
    mv "$image.part" "$image"
}
