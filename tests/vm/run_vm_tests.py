#!/usr/bin/env python3
"""Boots real distributions under graninit in QEMU and checks them from inside.

    python3 -I tests/vm/run_vm_tests.py --distros alpine,debian,arch

For every distribution it builds (or reuses) a cached image under
~/.cache/graninit-vm/<distro>/, boots it with

    qemu-system-x86_64 -nographic -no-reboot -m 512M -snapshot ...
        console=ttyS0 init=/usr/local/sbin/graninit panic=-1

and reads the serial console. The image carries a oneshot unit
(99-vm-probe.gran, see tests/vm/probe/graninit-vm-probe) that runs after
every other unit, prints its findings between GRANINIT_VM_PROBE_BEGIN and
GRANINIT_VM_PROBE_END and then runs `graninit poweroff`. The runner adds what
only the outside can see: QEMU's exit status, the kernel's "Power down", and
the absence of panics. Serial logs go to tests/vm/logs/<distro>.log.

Checks are "core" (graninit's own job: PID 1, OOM, Ctrl-Alt-Del trapped,
mounts, lo, hostname, status, a read-only root at poweroff) or "compat" (whether the distribution's own services ran
under graninit). A core failure fails the run; compat failures are listed as
compatibility gaps and fail it only with --strict.

Builders: Alpine is always built rootless (tests/vm/alpine/build.sh).
Debian and Arch use mkosi (tests/vm/<distro>/mkosi.conf) when it is
installed, otherwise the rootless bootstrap (tests/vm/<distro>/bootstrap.sh),
which installs the same package list with the distribution's own package
manager inside a user namespace. --builder picks one explicitly; a target
whose builder cannot run is skipped with the missing dependency named.
"""

import argparse
import hashlib
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
LOGS = HERE / "logs"
CACHE = Path(os.environ.get("GRANINIT_VM_CACHE") or Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "graninit-vm")
DEFAULT_BIN = REPO / "target" / "x86_64-unknown-none" / "release" / "graninit"
DISTROS = ("alpine", "debian", "arch", "fedora")
BASE_CMDLINE = "console=ttyS0 init=/usr/local/sbin/graninit panic=-1"
PANIC_RE = re.compile(r"Kernel panic|Attempted to kill init|graninit: panic in pid 1\b")
LINE_RE = re.compile(r"@@ (CHECK|UNIT|FAILED|LOG|INFO) (.*)")


def say(msg):
    print(msg, flush=True)


def rootless_missing(distro):
    extra = {"arch": ["zstd"], "debian": [], "alpine": [], "fedora": ["dnf"]}[distro]
    script = f'. "{HERE}/lib/common.sh"; missing_deps {" ".join(extra)}'
    r = subprocess.run(["sh", "-c", script, str(HERE / distro / "x")], capture_output=True, text=True)
    return r.stdout.split()


def pick_builder(distro, wanted):
    """Returns (builder, None) or (None, reason it cannot be built here)."""
    if distro == "alpine":
        if wanted == "mkosi":
            return None, "no mkosi configuration for Alpine (it is built rootless)"
        miss = rootless_missing(distro)
        return ("rootless", None) if not miss else (None, "missing host dependency: " + ", ".join(miss))
    have_mkosi = shutil.which("mkosi") is not None
    if wanted in ("auto", "mkosi") and have_mkosi:
        return "mkosi", None
    if wanted == "mkosi":
        return None, "missing host dependency: mkosi (not on PATH; https://github.com/systemd/mkosi)"
    miss = rootless_missing(distro)
    if miss:
        return None, "missing host dependency: " + ", ".join(miss) + ("" if have_mkosi else " (and mkosi is not installed)")
    if wanted == "auto":
        say(f"[{distro}] mkosi is not installed (not on PATH); using the rootless bootstrap builder")
    return "rootless", None


def file_hash(paths):
    h = hashlib.sha256()
    for p in paths:
        h.update(Path(p).read_bytes())
    return h.hexdigest()


def build(distro, builder, binary, rebuild):
    """Builds the image when it or its inputs changed. Returns the image dict."""
    out = CACHE / (distro if builder == "rootless" else f"{distro}-mkosi")
    inputs = [binary, HERE / "probe" / "graninit-vm-probe", HERE / "lib" / "common.sh", HERE / "lib" / "datadisk.conf"]
    if builder == "rootless":
        script = HERE / distro / ("build.sh" if distro == "alpine" else "bootstrap.sh")
        inputs.append(script)
    else:
        script = None
        inputs += sorted(p for p in (HERE / distro).rglob("*") if p.is_file() and "mkosi.extra" not in p.parts)
    stamp = out / "stamp"
    want = file_hash(inputs)
    have = stamp.read_text().strip() if stamp.exists() else ""
    if have == want and not rebuild:
        say(f"[{distro}] cached image is current ({out})")
    else:
        t0 = time.monotonic()
        if builder == "rootless":
            cmd = ["sh", str(script), str(binary)] + (["--rebuild-base"] if rebuild else [])
            subprocess.run(cmd, check=True)
        else:
            build_mkosi(distro, binary, out, rebuild)
        out.mkdir(parents=True, exist_ok=True)
        stamp.write_text(want + "\n")
        say(f"[{distro}] image built in {time.monotonic() - t0:.0f}s")
    if builder == "rootless":
        return {
            "kernel": out / "vmlinuz",
            "initrd": out / "initrd",
            "disk": out / "root.img",
            "cmdline": (out / "cmdline").read_text().strip(),
            "release": (out / "release").read_text().strip() if (out / "release").exists() else "",
        }
    return mkosi_artifacts(out)


def build_mkosi(distro, binary, out, rebuild):
    cfg = HERE / distro
    extra = cfg / "mkosi.extra"
    (extra / "usr/local/sbin").mkdir(parents=True, exist_ok=True)
    (extra / "usr/local/libexec").mkdir(parents=True, exist_ok=True)
    shutil.copy2(binary, extra / "usr/local/sbin/graninit")
    shutil.copy2(HERE / "probe" / "graninit-vm-probe", extra / "usr/local/libexec/graninit-vm-probe")
    out.mkdir(parents=True, exist_ok=True)
    # Always rebuild the image itself (graninit changed); -ff would also drop
    # mkosi's package cache.
    cmd = ["mkosi", "-C", str(cfg), f"--output-directory={out}", "-f"] + (["-f"] if rebuild else []) + ["build"]
    say("$ " + " ".join(cmd))
    subprocess.run(cmd, check=True)


def mkosi_artifacts(out):
    def one(*globs):
        for g in globs:
            hits = sorted(out.glob(g))
            if hits:
                return hits[0]
        raise SystemExit(f"mkosi output in {out} has no {globs}")

    return {
        "kernel": one("*.vmlinuz", "*vmlinuz*"),
        "initrd": one("*.initrd", "*initrd*"),
        "disk": one("*.raw", "image"),
        # mkosi.repart/10-root.conf labels the root partition "root".
        "cmdline": "root=PARTLABEL=root rw",
        "release": "mkosi",
    }


def read_conf(path):
    """KEY=VALUE lines (optionally quoted) of lib/datadisk.conf."""
    conf = {}
    for line in Path(path).read_text().splitlines():
        line = line.strip()
        if line and not line.startswith("#") and "=" in line:
            k, _, v = line.partition("=")
            conf[k] = v.strip().strip('"')
    return conf


def data_disk():
    """The second disk of every VM, built once into the cache without root:
    a GPT with an ext4 partition (UUID=), an ext4 partition whose label has a
    space (LABEL=) and a swap partition (PARTUUID=). lib/common.sh writes the
    matching fstab lines into the images."""
    conf_path = HERE / "lib" / "datadisk.conf"
    conf = read_conf(conf_path)
    out = CACHE / "data.img"
    stamp = CACHE / "data.stamp"
    want = file_hash([conf_path, __file__])
    if out.exists() and stamp.exists() and stamp.read_text().strip() == want:
        return out
    for tool in ("mke2fs", "mkswap", "sfdisk"):
        if not shutil.which(tool):
            say(f"data disk skipped: {tool} not found")
            return None
    MiB, sector = 1 << 20, 512
    sizes = [32 * MiB, 32 * MiB, 16 * MiB]
    start = [2048 * sector]
    for s_ in sizes[:-1]:
        start.append(start[-1] + s_)
    total = start[-1] + sizes[-1] + MiB
    CACHE.mkdir(parents=True, exist_ok=True)
    work = CACHE / "data.work"
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir()
    parts = []
    for n, (uuid, label) in enumerate([(conf["DATA_UUID"], "data"), (conf["LABEL_UUID"], conf["DATA_LABEL"])], 1):
        tree = work / f"tree{n}"
        tree.mkdir()
        (tree / "marker").write_text(f"graninit-vm-data-{n}")
        img = work / f"p{n}.img"
        with open(img, "wb") as f:
            f.truncate(sizes[n - 1])
        subprocess.run(["mke2fs", "-q", "-t", "ext4", "-F", "-L", label, "-U", uuid, "-d", str(tree), str(img)], check=True)
        parts.append(img)
    swap = work / "p3.img"
    with open(swap, "wb") as f:
        f.truncate(sizes[2])
    subprocess.run(["mkswap", "-q", "-L", "graninit-swap", "-U", conf["SWAP_UUID"], str(swap)], check=True)
    parts.append(swap)
    tmp = work / "disk.img"
    with open(tmp, "wb") as f:
        f.truncate(total)
    script = f"label: gpt\nlabel-id: {conf['DATA_DISK_GUID']}\n"
    for n, (key, kind) in enumerate([("DATA_PARTUUID", "L"), ("LABEL_PARTUUID", "L"), ("SWAP_PARTUUID", "S")]):
        script += f"start={start[n] // sector}, size={sizes[n] // sector}, type={kind}, uuid={conf[key]}\n"
    subprocess.run(["sfdisk", "--quiet", "--no-reread", "--no-tell-kernel", str(tmp)], input=script.encode(), check=True)
    with open(tmp, "r+b") as f:
        for n, img in enumerate(parts):
            f.seek(start[n])
            f.write(img.read_bytes())
    os.replace(tmp, out)
    shutil.rmtree(work, ignore_errors=True)
    stamp.write_text(want + "\n")
    say(f"data disk built ({out})")
    return out


def kvm_usable():
    return os.access("/dev/kvm", os.R_OK | os.W_OK)


def boot(distro, img, timeout, kvm, verbose=False):
    LOGS.mkdir(exist_ok=True)
    log_path = LOGS / f"{distro}.log"
    cmdline = f"{img['cmdline']} {BASE_CMDLINE}" + (" graninit_vm_probe.verbose" if verbose else "")
    cmd = [
        "qemu-system-x86_64", "-nographic", "-no-reboot", "-m", "512M", "-smp", "2",
        "-kernel", str(img["kernel"]), "-initrd", str(img["initrd"]), "-append", cmdline,
        "-drive", f"file={img['disk']},if=virtio,format=raw", "-snapshot",
        "-nic", "user,model=virtio-net-pci",
        # A hardware watchdog: PID 1 must keep petting it (or the VM resets,
        # which -no-reboot turns into QEMU exiting) and disarm it at poweroff.
        "-device", "i6300esb",
    ]
    if img.get("data"):
        cmd += ["-drive", f"file={img['data']},if=virtio,format=raw"]
    cmd += ["-enable-kvm", "-cpu", "host"] if kvm else ["-cpu", "max"]
    say(f"[{distro}] booting ({'KVM' if kvm else 'TCG'}, timeout {timeout}s): {cmdline}")
    t0 = time.monotonic()
    timed_out = False
    with open(log_path, "wb") as log:
        log.write(("# " + " ".join(cmd) + "\n").encode())
        log.flush()
        p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
        try:
            code = p.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            p.kill()
            code = p.wait()
    elapsed = time.monotonic() - t0
    text = log_path.read_bytes().decode("utf-8", "replace").replace("\r", "")
    return {"code": code, "timed_out": timed_out, "elapsed": elapsed, "log": text, "log_path": log_path}


def evaluate(distro, run):
    """Parses the probe block and adds the outside checks. Returns result dict."""
    text = run["log"]
    checks = []  # (name, severity, ok, detail)
    units, failed, logs, info = [], [], {}, []
    begin = "GRANINIT_VM_PROBE_BEGIN" in text
    end = "GRANINIT_VM_PROBE_END" in text
    for line in text.splitlines():
        m = LINE_RE.search(line)
        if not m:
            continue
        kind, rest = m.groups()
        if kind == "CHECK":
            parts = rest.split(" ", 3)
            if len(parts) >= 3:
                checks.append((parts[0], parts[1], parts[2] == "PASS", parts[3] if len(parts) > 3 else ""))
        elif kind == "UNIT":
            units.append(rest)
        elif kind == "FAILED":
            failed.append(rest)
        elif kind == "LOG":
            u, _, l = rest.partition(" | ")
            logs.setdefault(u, []).append(l)
        else:
            info.append(rest)
    checks.append(("probe_ran", "core", begin and end, f"begin={begin} end={end}"))
    panics = sorted({m.group(0) for m in PANIC_RE.finditer(text)})
    powered = "reboot: Power down" in text
    ok = run["code"] == 0 and not run["timed_out"] and powered and not panics
    detail = f"qemu exit={run['code']} timed_out={run['timed_out']} power_down={powered} panics={panics or 'none'} ({run['elapsed']:.1f}s)"
    checks.append(("clean_poweroff", "core", ok, detail))
    # PID 1 closes its own log files and turns swap off first; while any of
    # them stays open the kernel refuses the final remount (EBUSY) and the
    # root filesystem is left dirty for the next boot.
    ro = "graninit: / remounted read-only" in text
    refused = re.search(r"graninit: cannot remount / read-only: .*", text)
    checks.append(("root_ro_at_shutdown", "core", ro, refused.group(0) if refused else ("/ remounted read-only" if ro else "no remount report on the console")))
    return {"checks": checks, "units": units, "failed": failed, "logs": logs, "info": info}


def report(distro, res, verbose=False):
    for name, sev, ok, detail in res["checks"]:
        tag = "PASS" if ok else ("FAIL" if sev == "core" else "GAP ")
        say(f"  {tag} {name:<15} {detail}")
    for i in res["info"]:
        say(f"  info {i}")
    for f in res["failed"]:
        say(f"  failed unit: {f}")
        for l in res["logs"].get(f.split()[0], [])[-12:]:
            say(f"      | {l}")
    if verbose:
        failed = {f.split()[0] for f in res["failed"]}
        for u, lines in res["logs"].items():
            if u not in failed:
                say(f"  log of {u}:")
                for l in lines:
                    say(f"      | {l}")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--distros", default=",".join(DISTROS), help="comma-separated: alpine,debian,arch,fedora")
    ap.add_argument("--builder", choices=("auto", "mkosi", "rootless"), default="auto")
    ap.add_argument("--binary", default=str(DEFAULT_BIN), help="graninit binary to install (default: release build)")
    ap.add_argument("--rebuild", action="store_true", help="rebuild images from scratch (re-download packages)")
    ap.add_argument("--timeout", type=int, help="boot timeout in seconds (default 45 with KVM, 120 with TCG)")
    ap.add_argument("--no-kvm", action="store_true", help="force TCG emulation")
    ap.add_argument("--strict", action="store_true", help="also fail on compatibility gaps")
    ap.add_argument("--verbose", action="store_true", help="print every unit's log, not only failed units'")
    args = ap.parse_args()

    distros = [d.strip() for d in args.distros.split(",") if d.strip()]
    bad = [d for d in distros if d not in DISTROS]
    if bad:
        ap.error(f"unknown distro(s): {', '.join(bad)} (known: {', '.join(DISTROS)})")
    binary = Path(args.binary).resolve()
    if not binary.is_file():
        ap.error(f"{binary} does not exist; run `cargo build --release` first")
    if not shutil.which("qemu-system-x86_64"):
        say("SKIP all: missing host dependency: qemu-system-x86_64")
        return 77
    kvm = kvm_usable() and not args.no_kvm
    timeout = args.timeout or (45 if kvm else 120)

    data = data_disk()
    summary = []
    for distro in distros:
        builder, why = pick_builder(distro, args.builder)
        if not builder:
            say(f"SKIP {distro}: {why}")
            summary.append((distro, "SKIP", why))
            continue
        try:
            img = build(distro, builder, binary, args.rebuild)
        except subprocess.CalledProcessError as e:
            say(f"FAIL {distro}: image build failed ({e})")
            summary.append((distro, "BUILD-FAIL", str(e)))
            continue
        img["data"] = data
        run = boot(distro, img, timeout, kvm, args.verbose)
        res = evaluate(distro, run)
        say(f"[{distro}] serial log: {run['log_path']}")
        report(distro, res, args.verbose)
        core_fail = [c[0] for c in res["checks"] if not c[2] and c[1] == "core"]
        gaps = [c[0] for c in res["checks"] if not c[2] and c[1] != "core"]
        if core_fail:
            verdict = "FAIL"
        elif gaps:
            verdict = "FAIL" if args.strict else "PASS*"
        else:
            verdict = "PASS"
        note = f"builder={builder}"
        if core_fail:
            note += f" core failures: {', '.join(core_fail)}"
        if gaps:
            note += f" gaps: {', '.join(gaps)}; failed units: {len(res['failed'])}"
        summary.append((distro, verdict, note))

    say("\nsummary (PASS* = graninit's own checks pass, distribution services have gaps)")
    for d, v, n in summary:
        say(f"  {v:<10} {d:<7} {n}")
    failed = any(v in ("FAIL", "BUILD-FAIL") for _, v, _ in summary)
    ran = any(v not in ("SKIP",) for _, v, _ in summary)
    if failed:
        return 1
    return 0 if ran else 77


if __name__ == "__main__":
    sys.exit(main())
