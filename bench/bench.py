#!/usr/bin/env python3
"""Microbenchmark harness: every init system boots the same workload.

For each init system this boots it as PID 1 of a throwaway PID/mount/UTS/IPC
namespace around a chroot, with N identical supervised daemons:
    /bin/graninit bench daemon svc-XX /marks
Each daemon records CLOCK_MONOTONIC_NS when it starts, which gives:

  boot_to_ready   launch -> last daemon running
  first_up        launch -> first daemon running
  spread          last - first (how much of the start was serialized)
  respawn         SIGKILL a daemon -> its replacement running
  memory          RSS and PSS of the whole process tree, process count
  idle_cpu        CPU time the tree burns per second with nothing happening
  status          one control-command round trip (inits that have one)
  teardown        the init's own poweroff path -> namespace gone

Everything runs as root (namespaces); nothing on the host is modified except
~/.cache/graninit-bench, and every process lives in a namespace that dies
with the benchmark.

Usage:
  python3 -I bench/bench.py --root VOIDBENCH --inits graninit,runit \
      --services 10 --repeats 7 --json bench/results/microbench.json
"""

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import configs  # noqa: E402

PAGE = os.sysconf("SC_PAGE_SIZE")
TICK = os.sysconf("SC_CLK_TCK")


class Fail(Exception):
    pass


def sh(*cmd, timeout=60, check=False):
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    if check and r.returncode != 0:
        raise Fail(f"{cmd}: {r.stderr.strip()}")
    return r


# ------------------------------------------------------------------ init specs

# /sbin/init in the chroot is a symlink set per init (the kernel convention).
# "ctl" runs inside the guest's mount namespace (where every init's control
# socket lives); "teardown_guest" does the same. "teardown_signal" is sent
# from the host to the guest's PID 1. Never put a pid number in
# teardown_guest: nsenter enters only the mount namespace, so pid 1 there is
# the host's init.
INITS = {
    "graninit": dict(
        symlink="/bin/graninit",
        argv="/bin/graninit",
        mount_run=True,
        ctl="/bin/graninit --tsv status",
        teardown_guest="/bin/graninit poweroff",
        teardown_signal=None,
    ),
    "graninit-null": dict(
        symlink="/bin/graninit",
        argv="/bin/graninit",
        mount_run=True,
        ctl="/bin/graninit --tsv status",
        teardown_guest="/bin/graninit poweroff",
        teardown_signal=None,
    ),
    "runit": dict(
        symlink="/usr/bin/runit",
        mount_run=True,
        ctl="sv status /run/service/*",
        teardown_guest="chmod 100 /run/runit/stopit",
        teardown_signal=signal.SIGCONT,
    ),
    "busybox": dict(
        symlink="/bin/busybox",
        argv="/sbin/init",
        mount_run=True,
        ctl=None,  # busybox init has no control client
        teardown_guest=None,
        teardown_signal=signal.SIGUSR2,  # poweroff
    ),
    "dinit": dict(
        symlink="/usr/bin/dinit",
        # dinit only enters system-init mode with --system; a real boot
        # passes it on the kernel command line (init=/usr/bin/dinit --system).
        argv="/usr/bin/dinit --system",
        mount_run=True,
        ctl="dinitctl list",
        teardown_guest="dinitctl shutdown",
        teardown_signal=None,
    ),
    "s6": dict(
        symlink="/etc/s6-linux-init/current/bin/init",
        mount_run=False,  # s6-linux-init mounts /run itself
        ctl="s6-svstat /run/service/svc-*",
        teardown_guest="/etc/s6-linux-init/current/bin/poweroff",
        teardown_signal=None,
    ),
    "systemd": dict(
        symlink="/lib/systemd/systemd",
        argv="/lib/systemd/systemd --unit=bench.target --log-target=null",
        mount_run=True,
        mount_sys=True,
        cgroup=True,
        ctl="systemctl is-active svc-00.service",
        teardown_guest=None,
        teardown_signal=signal.SIGRTMIN + 4,  # systemd's own poweroff signal
    ),
    "sysvinit": dict(
        symlink="/usr/libexec/granbench/sysvinit-init",  # copied by setup_debbench
        mount_run=True,
        ctl=None,
        teardown_guest="/usr/libexec/granbench/telinit 0",
        teardown_signal=None,
    ),
    "openrc": dict(
        symlink="/bin/busybox",
        argv="/sbin/init",
        check_path="/sbin/openrc",
        mount_run=True,
        ctl="/sbin/rc-status",
        teardown_guest=None,
        teardown_signal=signal.SIGUSR2,
    ),
}

CTL_TIMEOUT = 10


# ------------------------------------------------------------------- namespace


LAUNCH_BIN = os.path.join(HERE, "launch")


class Machine:
    """One init system running as PID 1 of its own namespaces."""

    def __init__(self, root, init):
        spec = INITS[init]
        self.root = root
        self.init = init
        self.pid1 = None
        self.t0 = None

        cmd = [LAUNCH_BIN]
        if spec.get("mount_run"):
            cmd.append("--mount-run")
        if spec.get("cgroup"):
            cmd.append("--cgroup")
        cmd.append(root)
        cmd.extend(spec.get("argv", "/sbin/init").split())

        self.cmd = cmd
        self.p = subprocess.Popen(self.cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        line = self.p.stdout.readline().decode(errors="replace").strip()
        if not line:
            raise Fail(f"{init}: PID 1 never started: {self.collect_stderr()}")
        parts = line.split()
        if len(parts) != 2:
            raise Fail(f"{init}: bad launch line {line!r}: {self.collect_stderr()}")
        self.pid1 = int(parts[0])
        self.t0 = int(parts[1])

    def dead(self):
        return self.p.poll() is not None

    def collect_stderr(self):
        if self.dead():
            try:
                return self.p.stderr.read().decode(errors="replace")
            except Exception:
                return ""
        return ""

    def stop(self):
        if self.p.poll() is None:
            self.p.send_signal(signal.SIGKILL)
            try:
                self.p.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass

    # -- guest processes -----------------------------------------------------

    def tree(self):
        """Host-side (pid, ppid, rss_bytes, cpu_ns, cmdline) for every process
        in the namespace, found by matching PID namespaces."""
        ns = os.readlink(f"/proc/{self.pid1}/ns/pid")
        out = []
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            pid = int(entry)
            if pid == self.pid1:
                pass
            else:
                try:
                    if os.readlink(f"/proc/{pid}/ns/pid") != ns:
                        continue
                except OSError:
                    continue
            try:
                with open(f"/proc/{pid}/statm") as f:
                    rss = int(f.read().split()[1]) * PAGE
                with open(f"/proc/{pid}/schedstat") as f:
                    cpu = int(f.read().split()[0])
                out.append((pid, rss, cpu))
            except OSError:
                continue
        return out

    def pid_of(self, name):
        """The pid running a benchmark daemon, found via its cmdline."""
        # /proc/<pid>/cmdline separates arguments with NUL bytes.
        want = f"daemon\0{name}".encode()
        ns = os.readlink(f"/proc/{self.pid1}/ns/pid")
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            pid = int(entry)
            try:
                if pid != self.pid1 and os.readlink(f"/proc/{pid}/ns/pid") != ns:
                    continue
                with open(f"/proc/{pid}/cmdline", "rb") as f:
                    cmd = f.read()
                    if cmd.startswith(b"/bin/graninit\0") and want in cmd:
                        return pid
            except OSError:
                continue
        return None

    # -- commands inside the guest -------------------------------------------

    def guest(self, cmdline, timeout=CTL_TIMEOUT, enter_pid=False):
        """Runs a shell command inside the guest's mount namespace and root."""
        cmd = ["nsenter", "--target", str(self.pid1), "--mount", "--root"]
        if enter_pid:
            cmd += ["--pid", "--fork"]
            if INITS[self.init].get("cgroup"):
                cmd.append("--cgroup")
        cmd += [
            "--", "/bin/sh", "-c",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; export PATH; " + cmdline,
        ]
        return sh(*cmd, timeout=timeout)

    def teardown(self):
        spec = INITS[self.init]
        if spec["teardown_guest"]:
            self.guest(spec["teardown_guest"], timeout=30)
        if spec["teardown_signal"] is not None:
            os.kill(self.pid1, spec["teardown_signal"])


# ----------------------------------------------------------------- measurement


def marks(root, names):
    out = {}
    for name in names:
        p = os.path.join(root, "marks", name)
        try:
            with open(p) as f:
                out[name] = int(f.read().strip())
        except (OSError, ValueError):
            return None
    return out


def wait_marks(m, root, names, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        got = marks(root, names)
        if got is not None:
            return got
        if m.dead():
            raise Fail(f"{m.init}: PID 1 died during boot: {m.collect_stderr()}")
        time.sleep(0.0005)
    raise Fail(f"{m.init}: services never came up")


def pss_sum(pids):
    total = 0
    for pid in pids:
        try:
            with open(f"/proc/{pid}/smaps_rollup") as f:
                for line in f:
                    if line.startswith("Pss:"):
                        total += int(line.split()[1]) * 1024
                        break
        except OSError:
            continue
    return total


def prepare_s6(root):
    """(Re)generates the s6-linux-init 'current' tree inside the chroot.

    The maker's shim gets -c pointing at `current` (the maker bakes in the
    skel source directory instead, which is not what s6-linux-init reads).
    """
    base = os.path.join(root, "etc/s6-linux-init")
    skel_bridge = os.path.join(root, "usr/etc/s6-linux-init/skel")
    os.makedirs(os.path.dirname(skel_bridge), exist_ok=True)
    if not os.path.lexists(skel_bridge):
        os.symlink("/etc/s6-linux-init/skel", skel_bridge)
    if not os.path.exists(os.path.join(base, "current")):
        r = sh("unshare", "--mount", "--", "sh", "-c",
               f"mkdir -p {base} && chroot {root} /usr/bin/s6-linux-init-maker"
               f" -c /etc/s6-linux-init/current -f /etc/s6-linux-init/skel /etc/s6-linux-init/current",
               timeout=60)
        if r.returncode != 0:
            raise Fail(f"s6-linux-init-maker: {r.stderr.strip()}")
    # The maker bakes its own -c argument (the skel source) into the shim;
    # s6-linux-init needs the compiled directory instead. Idempotent.
    shim = os.path.join(base, "current/bin/init")
    text = open(shim).read()
    patched = text.replace('-c "/etc/s6-linux-init"', '-c "/etc/s6-linux-init/current"')
    if patched != text:
        open(shim, "w").write(patched)


def prepare(root, init):
    if init == "s6":
        prepare_s6(root)


def measure_boot(root, init, names, respawn=True, status=True, teardown=True):
    """One boot of `init` with all measurements; returns a result dict."""
    prepare(root, init)
    configs.clean(root, init, len(names))
    configs.GENERATORS[init](root, len(names))
    link = os.path.join(root, "sbin/init")
    os.makedirs(os.path.dirname(link), exist_ok=True)
    if os.path.lexists(link):
        os.unlink(link)
    os.symlink(INITS[init]["symlink"], link)
    for f in os.listdir(os.path.join(root, "marks")):
        os.unlink(os.path.join(root, "marks", f))

    m = Machine(root, init)
    t0 = m.t0
    try:
        ts = wait_marks(m, root, names, timeout=25)
        up = max(ts.values())
        first = min(ts.values())
        result = {
            "init": init,
            "services": len(names),
            "boot_to_ready_ns": str(up - t0),
            "first_up_ns": str(first - t0),
            "spread_ns": str(up - first),
        }

        time.sleep(0.2)  # let every init settle its bookkeeping
        tree = m.tree()
        result["processes"] = len(tree)
        result["rss_bytes"] = sum(r for _, r, _ in tree)
        result["pss_bytes"] = str(pss_sum(p for p, _, _ in tree))
        result["pid1_rss_bytes"] = next(r for p, r, _ in tree if p == m.pid1)

        # Idle CPU: nothing is happening, so nothing should be scheduled.
        cpu0 = sum(c for _, _, c in tree)
        time.sleep(2.0)
        tree = m.tree()
        cpu1 = sum(c for _, _, c in tree)
        result["idle_cpu_ms_per_s"] = str(round((cpu1 - cpu0) / 1e6 / 2.0, 3))

        # Respawn: kill one daemon, wait for its replacement's mark.
        if respawn:
            victim = names[0]
            pid = m.pid_of(victim)
            if pid is None:
                raise Fail(f"{init}: no pid for {victim}")
            before = marks(root, names)[victim]
            tk = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
            os.kill(pid, signal.SIGKILL)
            deadline = tk + 10_000_000_000
            respawn_ns = None
            while time.clock_gettime_ns(time.CLOCK_BOOTTIME) < deadline:
                got = marks(root, [victim])
                if got and got[victim] > before:
                    respawn_ns = got[victim] - tk
                    break
                time.sleep(0.0002)
            result["respawn_ns"] = str(respawn_ns) if respawn_ns else "n/a"

        # One control round trip, 20 times.
        if status and INITS[init].get("ctl"):
            timings = []
            for _ in range(20):
                t = time.monotonic_ns()
                r = m.guest(INITS[init]["ctl"], timeout=15, enter_pid=init in ("systemd", "openrc"))
                timings.append((time.monotonic_ns() - t, r.returncode))
            ok = [t for t, rc in timings if rc == 0]
            result["status_ns"] = str(sorted(ok)[len(ok) // 2]) if ok else "n/a"
            result["status_fails"] = sum(1 for _, rc in timings if rc != 0)
        else:
            result["status_ns"] = "n/a"

        # Teardown through the init's own poweroff path.
        if teardown:
            t = time.monotonic_ns()
            m.teardown()
            try:
                m.p.wait(timeout=30)
                result["teardown_ns"] = str(time.monotonic_ns() - t)
            except subprocess.TimeoutExpired:
                result["teardown_ns"] = "n/a"
                raise Fail(f"{init}: teardown never finished")
        return result
    finally:
        m.stop()


def run_matrix(roots, inits, services, repeats, json_path=None):
    names = configs.svc_names(services)
    all_results = []
    for root in roots:
        for init in inits:
            if init not in configs.GENERATORS:
                continue
            need_path = INITS[init].get("check_path", INITS[init]["symlink"])
            if not os.path.exists(os.path.join(root, need_path.lstrip("/"))):
                print(f"skip    {init:<10} (no {need_path} in {root})")
                continue
            samples = []
            for rep in range(repeats):
                try:
                    samples.append(measure_boot(root, init, names, respawn=rep == 0, status=rep == 0, teardown=True))
                except Fail as e:
                    print(f"FAIL    {init:<10} rep {rep}: {e}")
                    samples = []
                    break
                keep = dict(samples[-1])
                all_results.append(dict(keep, root=os.path.basename(root), rep=rep))
            if not samples:
                continue
            # Medians across repeats for the printed summary.
            def med(key, cast=float):
                vals = [cast(s[key]) for s in samples if key in s and s[key] != "n/a"]
                if not vals:
                    return None
                vals.sort()
                return vals[len(vals) // 2]

            print(
                f"{init:<13} boot {med('boot_to_ready_ns', float) / 1e6:8.2f} ms"
                f"  first {med('first_up_ns', float) / 1e6:7.2f} ms"
                f"  spread {med('spread_ns', float) / 1e6:6.2f} ms"
                f"  procs {med('processes', int):4}"
                f"  pss {med('pss_bytes', float) / 1024:8.0f} KiB"
                f"  pid1 {med('pid1_rss_bytes', float) / 1024:5.0f} KiB"
                f"  idle {med('idle_cpu_ms_per_s', float):6.3f} ms/s"
                f"  respawn {med('respawn_ns', float) / 1e6 if samples[0].get('respawn_ns', 'n/a') != 'n/a' else float('nan'):7.2f} ms"
                f"  status {med('status_ns', float) / 1e6 if samples[0].get('status_ns', 'n/a') != 'n/a' else float('nan'):7.2f} ms"
                f"  teardown {med('teardown_ns', float) / 1e6:7.1f} ms"
            )
    if json_path:
        os.makedirs(os.path.dirname(json_path), exist_ok=True)
        with open(json_path, "w") as f:
            json.dump(all_results, f, indent=1)
        print(f"raw results: {json_path}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", action="append", required=True, help="chroot to boot (repeatable)")
    ap.add_argument("--inits", default="graninit,runit,s6,dinit,busybox")
    ap.add_argument("--services", type=int, default=10)
    ap.add_argument("--repeats", type=int, default=5)
    ap.add_argument("--json", default=None)
    ap.add_argument("--skip-teardown", action="store_true")
    args = ap.parse_args()

    if os.geteuid() != 0:
        print("must run as root (namespaces)", file=sys.stderr)
        return 2

    inits = args.inits.split(",")
    run_matrix([os.path.abspath(r) for r in args.root], inits, args.services, args.repeats, args.json)
    return 0


if __name__ == "__main__":
    sys.exit(main())
