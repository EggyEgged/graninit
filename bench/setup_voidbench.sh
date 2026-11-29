#!/bin/sh
# Builds ~/.cache/graninit-bench/voidbench: a minimal Void userland that hosts
# several init systems side by side (runit, s6-linux-init, dinit, busybox init)
# for benchmarking. Runs as a normal user; nothing touches the host.
set -eu

ROOT="${GRANINIT_BENCH_ROOT:-$HOME/.cache/graninit-bench/voidbench}"
REPO="${GRANINIT_BENCH_REPO:-https://repo-default.voidlinux.org/current}"
CACHE="${GRANINIT_BENCH_CACHE:-$HOME/.cache/graninit-bench/xbps-cache}"
HERE="$(cd "$(dirname "$0")" && pwd)"

mkdir -p "$ROOT/var/db/xbps/keys" "$CACHE"
cp /var/db/xbps/keys/* "$ROOT/var/db/xbps/keys/"

xbps-install -r "$ROOT" -R "$REPO" -c "$CACHE" -S -y \
    base-files busybox-static runit dinit \
    s6 s6-rc s6-linux-init execline skalibs \
    glibc

# One static shell for scripts, plus the usual applet names.
cp "$ROOT/usr/bin/busybox.static" "$ROOT/bin/busybox"
for applet in sh cat ls ln sleep ps env true false mkdir rmdir rm cp mv touch sync mount umount grep cut chmod dirname basename readlink; do
    ln -sf busybox "$ROOT/bin/$applet"
done

# The benchmark workload and the init under test are the same binary.
cp "$HERE/../target/x86_64-unknown-none/release/graninit" "$ROOT/bin/graninit"
mkdir -p "$ROOT/marks" "$ROOT/proc" "$ROOT/sys" "$ROOT/dev" "$ROOT/run" "$ROOT/tmp"
chmod 1777 "$ROOT/tmp"

# runit needs its stage scripts (a trimmed copy of Void's own).
mkdir -p "$ROOT/etc/runit/runsvdir/default"
cat > "$ROOT/etc/runit/1" <<'EOF'
#!/bin/sh
exec >/dev/console 2>&1
mkdir -p /run/runit /run/service
EOF
cat > "$ROOT/etc/runit/2" <<'EOF'
#!/bin/sh
exec >/dev/console 2>&1
exec runsvdir -P /run/service
EOF
cat > "$ROOT/etc/runit/3" <<'EOF'
#!/bin/sh
exec >/dev/console 2>&1
EOF
chmod +x "$ROOT/etc/runit/1" "$ROOT/etc/runit/2" "$ROOT/etc/runit/3"

echo "voidbench ready: $ROOT"
