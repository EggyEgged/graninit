#!/bin/sh
# Checks what `scripts/install.sh --replace-init` does to a scratch /sbin.
# Needs no root: SBINDIR, PREFIX and OS_RELEASE point it at a temporary tree.
#
# Usage: sh tests/test_install.sh [PATH_TO_GRANINIT]
set -eu

HERE="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-$HERE/target/x86_64-unknown-none/release/graninit}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/graninit-install-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
FAILS=0

fail() { echo "FAIL: $*" >&2; FAILS=$((FAILS + 1)); }
pass() { echo "ok    $*"; }

# A Void-like /sbin: runit-void's halt is a regular file, kexec-tools' kexec too.
setup() {
    rm -rf "$WORK/root"
    mkdir -p "$WORK/root/sbin" "$WORK/root/usr/local"
    printf '#!/bin/sh\necho kexec-tools\n' > "$WORK/root/sbin/kexec"
    printf '#!/bin/sh\necho runit halt\n' > "$WORK/root/sbin/halt"
    chmod 755 "$WORK/root/sbin/kexec" "$WORK/root/sbin/halt"
    ln -s runit-init "$WORK/root/sbin/init"
    printf 'NAME="%s"\nID=%s\n' "$1" "$2" > "$WORK/os-release"
}

run_install() {
    GRANINIT_BIN="$BIN" PREFIX="$WORK/root/usr/local" SBINDIR="$WORK/root/sbin" OS_RELEASE="$WORK/os-release" \
        sh "$HERE/scripts/install.sh" "$@" > "$WORK/log" 2>&1
}

S="$WORK/root/sbin"

# --- Void: replaces init and the power commands, never kexec.
setup "Void" void
before="$(cat "$S/kexec")"
if run_install --replace-init; then pass "install.sh --replace-init on Void"; else fail "install.sh failed: $(cat "$WORK/log")"; fi
[ -f "$S/kexec" ] && [ ! -L "$S/kexec" ] && [ "$(cat "$S/kexec")" = "$before" ] \
    && pass "/sbin/kexec untouched" || fail "/sbin/kexec was modified: $(ls -l "$S/kexec")"
for cmd in init poweroff reboot halt shutdown; do
    [ "$(readlink "$S/$cmd")" = "$S/graninit" ] && pass "/sbin/$cmd -> graninit" || fail "/sbin/$cmd is $(ls -l "$S/$cmd")"
done
[ -f "$S/halt.runit" ] && grep -q "runit halt" "$S/halt.runit" \
    && pass "runit's halt kept as halt.runit" || fail "halt.runit missing"
grep -q kexec "$WORK/log" && fail "install.sh mentions kexec without a stale link: $(cat "$WORK/log")" || pass "no kexec warning"

# --- An older install's kexec -> graninit link is reported, not changed.
setup "Void" void
rm "$S/kexec"
ln -s "$S/graninit" "$S/kexec"
run_install --replace-init || fail "install.sh failed with a stale kexec link"
[ "$(readlink "$S/kexec")" = "$S/graninit" ] && pass "stale kexec link left alone" || fail "stale kexec link changed"
grep -q "kexec-tools" "$WORK/log" && pass "stale kexec link reported" || fail "stale kexec link not reported"

# --- Granola via ID_LIKE.
setup "Granola" granola
printf 'ID=granola-desktop\nID_LIKE="granola void"\n' > "$WORK/os-release"
run_install --replace-init && pass "accepted ID_LIKE=granola" || fail "refused Granola: $(cat "$WORK/log")"

# --- Elsewhere: refused unless explicitly overridden, and nothing touched.
setup "Debian GNU/Linux" debian
if run_install --replace-init; then fail "--replace-init ran on Debian"; else pass "--replace-init refused on Debian"; fi
[ "$(readlink "$S/init")" = runit-init ] && [ ! -e "$S/graninit" ] && pass "nothing replaced on refusal" || fail "refusal still changed /sbin"
run_install --replace-init --any-distro && pass "--any-distro overrides" || fail "--any-distro failed: $(cat "$WORK/log")"
[ "$(cat "$S/kexec")" = "$before" ] && pass "/sbin/kexec untouched with --any-distro" || fail "/sbin/kexec modified"

# --- Without --replace-init nothing in /sbin changes.
setup "Void" void
run_install || fail "plain install failed"
[ "$(readlink "$S/init")" = runit-init ] && [ ! -e "$S/graninit" ] && pass "plain install leaves /sbin alone" || fail "plain install touched /sbin"

if [ "$FAILS" -ne 0 ]; then
    echo "$FAILS check(s) failed" >&2
    exit 1
fi
echo "all install checks passed"
