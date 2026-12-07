#!/usr/bin/env python3
"""Boot graninit as PID 1 in throwaway namespaces and exercise it.

Each scenario builds a small root filesystem, runs graninit as PID 1 of a new
PID + mount + UTS + network namespace (so nothing it does reaches the host),
talks to it over its control socket with nsenter(1), and checks the outcome.

Usage (needs root for namespaces):
    python3 -I tests/integration.py [PATH_TO_GRANINIT] [--only NAME] [--keep]

The root filesystem holds graninit itself, BusyBox (for shell scripts) and a
configuration; services are `graninit bench ...` workloads that record what
happened to them under /marks, which the harness reads from the host side.
"""

import os
import re
import shutil
import socket
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
argv = [a for a in sys.argv[1:] if not a.startswith("--")]
OPTIONS = {a.split("=")[0] for a in sys.argv[1:] if a.startswith("--")}
BIN = os.path.abspath(argv[0]) if argv else os.path.join(ROOT, "target/x86_64-unknown-none/release/graninit")
ONLY = next((a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--only=")), None)
BUSYBOX = os.environ.get("GRANINIT_TEST_BUSYBOX", os.path.expanduser("~/.cache/graninit-bench/trial-root/usr/bin/busybox.static"))
WORK = f"/tmp/graninit-itest-{os.getpid()}"

PASSWD = "root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/var/empty:/bin/false\nsvc:x:991:991:svc user:/:/bin/false\n"
GROUP = "root:x:0:\nnobody:x:65534:\nsvc:x:991:\nusers:x:100:nobody\n"

MACHINES = []


def real_root():
    """Whether this is root of the initial user namespace (setuid to other users works).
    Inside `unshare -Urm` most scenarios run, but the ones that switch users cannot."""
    try:
        with open("/proc/self/uid_map") as f:
            return f.read().split()[:3] == ["0", "0", "4294967295"]
    except OSError:
        return True


class Fail(Exception):
    pass


def check(cond, what):
    if not cond:
        raise Fail(what)


def write(path, text, mode=0o644):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, mode)


class Rootfs:
    """A directory that becomes a chroot for PID 1."""

    def __init__(self, name, conf, units):
        self.dir = os.path.join(WORK, name)
        for d in ["bin", "sbin", "etc/graninit/services.d", "proc", "sys", "dev", "run", "tmp", "var/log", "marks", "root"]:
            os.makedirs(os.path.join(self.dir, d), exist_ok=True)
        os.chmod(os.path.join(self.dir, "marks"), 0o777)
        os.chmod(os.path.join(self.dir, "tmp"), 0o1777)
        shutil.copy2(BIN, os.path.join(self.dir, "bin/graninit"))
        os.symlink("../bin/graninit", os.path.join(self.dir, "sbin/init"))
        if os.path.exists(BUSYBOX):
            shutil.copy2(BUSYBOX, os.path.join(self.dir, "bin/busybox"))
            os.symlink("busybox", os.path.join(self.dir, "bin/sh"))
        write(os.path.join(self.dir, "etc/graninit/graninit.conf"), conf)
        for fname, text in units.items():
            write(os.path.join(self.dir, "etc/graninit/services.d", fname), text)
        write(os.path.join(self.dir, "etc/passwd"), PASSWD)
        write(os.path.join(self.dir, "etc/group"), GROUP)
        write(os.path.join(self.dir, "etc/hostname"), "graninit-test\n")

    def path(self, rel):
        return os.path.join(self.dir, rel)

    def mark(self, name):
        return self.path(os.path.join("marks", name))

    def marks(self, names, timeout=5.0):
        """Waits until every named mark file exists."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if all(os.path.exists(self.mark(n)) for n in names):
                return time.monotonic()
            if self.machine and self.machine.dead():
                break
            time.sleep(0.002)
        missing = [n for n in names if not os.path.exists(self.mark(n))]
        raise Fail(f"marks never appeared: {missing}")

    def mark_ns(self, name):
        """The boot-clock timestamp a workload recorded."""
        with open(self.mark(name)) as f:
            return int(f.read().strip())

    def mark_text(self, name):
        with open(self.mark(name)) as f:
            return f.read()

    machine = None


class Machine:
    """graninit running as PID 1 of its own namespaces."""

    def __init__(self, rfs, close_stdin=False, init_args="", cgroup=False, close_stdout=False):
        self.rfs = rfs
        self.cg_host_dir = None
        d = rfs.dir
        # A private tmpfs on /dev keeps graninit away from the host console;
        # /dev/null and /dev/console are bind mounts of the host's /dev/null.
        setup = (
            # The root is a mount's root, as PID 1's is on a real machine.
            f"mount --bind {d} {d} && "
            f"mount -t tmpfs tmpfs {d}/dev && "
            f": > {d}/dev/null && mount --bind /dev/null {d}/dev/null && "
            f": > {d}/dev/console && mount --bind /dev/null {d}/dev/console && "
        )
        stdin = ("exec 0<&-; " if close_stdin else "") + ("exec 1>&-; " if close_stdout else "")
        pre_unshare = ""
        cg = []
        wait_go = ""
        if cgroup:
            # Place ONLY the new namespace root in a delegated child cgroup, and
            # wait for Python to move the `unshare --fork` waiter back to `/`
            # before execing init so cgroup2's no-internal-processes rule allows
            # init to enable controllers on `cgroup.subtree_control`.
            for ctrl in ("cpu", "memory", "pids", "io"):
                try:
                    with open("/sys/fs/cgroup/cgroup.subtree_control", "w") as f:
                        f.write(f"+{ctrl}\n")
                except OSError:
                    pass
            cg_dir = f"/sys/fs/cgroup/graninit-itest-{os.getpid()}-{len(MACHINES)}"
            os.makedirs(cg_dir, exist_ok=True)
            self.cg_host_dir = cg_dir
            pre_unshare = f"echo $$ > {cg_dir}/cgroup.procs && "
            cg = ["--cgroup"]
            wait_go = f"while [ ! -f {d}/run/.go ]; do {d}/bin/busybox sleep 0.002; done; {d}/bin/busybox rm -f {d}/run/.go; "
        self.cmd = [
            "/bin/sh",
            "-c",
            f"{pre_unshare}exec unshare --mount --pid --fork --kill-child --uts --net --ipc {' '.join(cg)} --propagation private -- "
            f"/bin/sh -c 'set -e; {setup}{stdin}{wait_go}exec chroot {d} /sbin/init {init_args}'",
        ]
        self.p = subprocess.Popen(self.cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        self.stderr = b""
        MACHINES.append(self)
        rfs.machine = self
        self.pid1 = None
        deadline = time.monotonic() + 5
        kids = f"/proc/{self.p.pid}/task/{self.p.pid}/children"
        while time.monotonic() < deadline:
            try:
                with open(kids) as f:
                    found = f.read().split()
                if found:
                    self.pid1 = int(found[0])
                    if self.cg_host_dir:
                        with open("/sys/fs/cgroup/cgroup.procs", "w") as cf:
                            cf.write(f"{self.p.pid}\n")
                        open(f"{d}/run/.go", "w").close()
                    return
            except OSError:
                pass
            time.sleep(0.005)
        raise Fail(f"PID 1 never appeared: {self.collect_stderr()}")

    def dead(self):
        return self.p.poll() is not None

    def collect_stderr(self):
        if self.p.poll() is not None and self.p.stderr:
            self.stderr = self.p.stderr.read()
        return self.stderr.decode(errors="replace")

    def ctl(self, *args, timeout=10, as_user=None):
        cmd = ["nsenter", "--target", str(self.pid1), "--mount", f"--root={self.rfs.dir}", "--"]
        if as_user is not None:
            cmd += ["setpriv", f"--reuid={as_user}", f"--regid={as_user}", "--clear-groups"]
        cmd += ["/bin/graninit", "--tsv", *args]
        try:
            return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            raise Fail(f"control command {args} timed out")


    def status(self, name):
        r = self.ctl("status", name)
        rows = [l.split("\t") for l in r.stdout.splitlines() if "\t" in l]
        check(r.returncode == 0 or r.returncode in (3, 4), f"status {name}: rc={r.returncode} {r.stdout} {r.stderr}")
        check(rows and rows[0][0] == name, f"status {name}: unexpected output {r.stdout!r}")
        # name, state, kind, pid, started, restarts, last, want
        return {"state": rows[0][1], "kind": rows[0][2], "pid": int(rows[0][3]), "restarts": int(rows[0][5]), "last": rows[0][6], "want": rows[0][7]}

    def stats(self):
        r = self.ctl("stats")
        check(r.returncode == 0, f"stats failed: {r.stderr}")
        return dict(l.split("=", 1) for l in r.stdout.splitlines() if "=" in l)

    def wait_state(self, name, states, timeout=5.0):
        deadline = time.monotonic() + timeout
        last = None
        while time.monotonic() < deadline:
            last = self.status(name)
            if last["state"] in states:
                return last
            time.sleep(0.01)
        raise Fail(f"{name} never reached {states}: {last}")

    def wait_exit(self, timeout=10):
        """Waits for the namespace to end and returns how PID 1 ended.

        In a real boot reboot(2) never returns. In a child PID namespace the
        kernel turns it into a namespace-local "fake reboot" that signals the
        namespace's processes (SIGHUP for reboot, SIGINT for poweroff, SIGQUIT
        for halt) and makes init exit; hence 0 or -signal are both success.
        """
        try:
            self.p.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            raise Fail("PID 1 did not exit")
        return self.p.returncode

    def wait_gone(self, timeout=10):
        rc = self.wait_exit(timeout)
        check(rc in (0, -1, -2, -3), f"PID 1 ended with status {rc}")
        check(not os.path.exists(f"/proc/{self.pid1}"), "PID 1 still exists")
        return rc

    def stop(self):
        if self.p.poll() is None:
            try:
                self.p.send_signal(9)  # --kill-child takes PID 1 with it
            except OSError:
                pass
            try:
                self.p.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        if self.cg_host_dir:
            for root, dirs, _ in os.walk(self.cg_host_dir, topdown=False):
                for sub in dirs:
                    try:
                        os.rmdir(os.path.join(root, sub))
                    except OSError:
                        pass
            try:
                os.rmdir(self.cg_host_dir)
            except OSError:
                pass
            self.cg_host_dir = None


def unit(name, body):
    return f"#{name}\n[{name}]\n{body}\n"


def probe(rfs, name, script, after=(), user=None):
    """A oneshot that runs a shell script *inside the guest* and so reports
    what services really see. Results go to /marks/<name>-output.

    Looking in from the host with nsenter does not show the filesystems PID 1
    mounted for its services, so every check about the guest's /proc, /sys,
    /run ... has to come from a process that lives there."""
    path = os.path.join(rfs.dir, name + ".sh")
    write(path, "#!/bin/sh\n" + script.strip("\n") + "\n", 0o755)
    body = 'exec = ["/bin/sh", "/%s.sh"]\ntype = "oneshot"' % name
    if after:
        body += "\nafter = " + repr(list(after)).replace("'", '"')
    if user:
        body += '\nuser = "%s"' % user
    return unit(name, body)


def daemon(name, extra=""):
    return unit(name, f'exec = ["/bin/graninit", "bench", "daemon", "{name}", "/marks"]\n{extra}')


def oneshot(name, extra=""):
    return unit(name, f'exec = ["/bin/graninit", "bench", "oneshot", "{name}", "/marks"]\ntype = "oneshot"\n{extra}')


CONF = """
[graninit]
log_dir = "/var/log/graninit"
debug = true
[getty]
ttys = []
serial = []
"""

# ----------------------------------------------------------------- scenarios


def boot_and_supervise(t):
    units = {f"{n}.gran": daemon(n) for n in [f"svc-{i:02d}" for i in range(10)]}
    units["pre-1.gran"] = oneshot("pre-1")
    units["pre-2.gran"] = oneshot("pre-2", 'after = ["pre-1"]')
    units["late.gran"] = daemon("late", 'after = ["pre-2"]')
    units["talker.gran"] = unit("talker", 'exec = ["/bin/graninit", "bench", "print", "50"]\ntype = "oneshot"')
    units["host.gran"] = unit("host", 'builtin = "hostname"\ntype = "oneshot"')
    units["lo.gran"] = unit("lo", 'builtin = "linkup"\ndevice = "lo"\ntype = "oneshot"')
    rfs = Rootfs("boot", CONF, units)
    # Runs last and records what a service sees of the system.
    write(rfs.path("etc/graninit/services.d/asuser.gran"), probe(rfs, "asuser", """
        /bin/graninit --tsv status svc-00 > /marks/asuser-status 2>&1; echo "rc=$?" >> /marks/asuser-status
        /bin/graninit --tsv stop svc-07 > /marks/asuser-stop 2>&1; echo "rc=$?" >> /marks/asuser-stop
        /bin/busybox id -u > /marks/asuser-uid
    """, after=("svc-00", "svc-07"), user="nobody"))
    write(rfs.path("etc/graninit/services.d/look.gran"), probe(rfs, "look", """
        /bin/busybox cat /proc/sys/kernel/hostname > /marks/hostname
        /bin/busybox cat /sys/class/net/lo/flags > /marks/lo-flags
        /bin/busybox cat /proc/1/cmdline > /marks/init-cmdline
        echo probe-ok > /run/graninit/probe && /bin/busybox ls /run/graninit > /marks/run-ls
        /bin/busybox ls /proc/1/fd > /marks/init-fds
    """, after=("host", "lo")))
    m = Machine(rfs)
    names = [f"svc-{i:02d}" for i in range(10)] + ["pre-1", "pre-2", "late"]
    t0 = time.monotonic()
    rfs.marks(names)
    boot_s = time.monotonic() - t0
    time.sleep(0.3)  # let output drain and oneshots finish
    try:
        status = open(f"/proc/{m.pid1}/status").read()
        rss = {k: int(v.split()[0]) for k, v in (l.split(":", 1) for l in status.splitlines() if l.startswith(("VmRSS", "RssAnon", "RssFile")))}
        t.info(f"PID 1 memory (kB): {rss}")
    except OSError:
        pass

    for n in names:
        check(m.status(n)["state"] == ("done" if n.startswith("pre") else "running"), f"{n} not up: {m.status(n)}")
    for n in ["talker", "host", "lo"]:
        check(m.status(n)["state"] == "done", f"{n} not done: {m.status(n)}")

    # Ordering: pre-1 ran before pre-2, which ran before late started.
    check(rfs.mark_ns("pre-1") <= rfs.mark_ns("pre-2") <= rfs.mark_ns("late"), "ordering violated")

    # What the services themselves see (reported by a process in the guest).
    m.wait_state("look", {"done"}, timeout=5)
    check(m.status("look")["state"] == "done" and m.status("look")["last"] == "exit 0", f"probe failed: {m.status('look')}")
    check(rfs.mark_text("hostname") == "graninit-test\n", f"hostname is {rfs.mark_text('hostname')!r}")
    check(rfs.mark_text("lo-flags").strip() == "0x9", f"lo flags {rfs.mark_text('lo-flags')!r} (expected IFF_UP|IFF_LOOPBACK = 0x9)")
    check(rfs.mark_text("init-cmdline") == "/sbin/init\0", f"PID 1 is {rfs.mark_text('init-cmdline')!r}")
    check(sorted(rfs.mark_text("run-ls").split()) == ["control", "notify", "probe"], f"/run/graninit holds {rfs.mark_text('run-ls')!r}")
    # PID 1's own descriptors: console x3, epoll, signalfd, /dev/null, the
    # control socket, its log; plus one pipe and one log file per service.
    nfds_boot = len(rfs.mark_text("init-fds").split())
    logged = sum(1 for u in units.values() if "output" not in u and "builtin" not in u)
    check(8 <= nfds_boot <= 8 + 2 * logged + 2, f"PID 1 holds {nfds_boot} descriptors for {logged} services")

    # Service output is logged with timestamps.
    log = rfs.path("var/log/graninit/talker.log")
    with open(log) as f:
        lines = f.read().splitlines()
    check(len(lines) == 50, f"talker.log has {len(lines)} lines")
    check(all(re.match(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z line \d+$", l) for l in lines), f"bad log lines: {lines[:2]}")
    check([int(l.split()[-1]) for l in lines] == list(range(50)), "log lines out of order")

    s = m.stats()
    check(s["live"] == "11", f"live={s['live']}")
    check(int(s["boot_ns"]) < 60_000_000, f"boot took {int(s['boot_ns']) / 1e6:.1f} ms")
    check(s["starting"] == "0", f"starting={s['starting']}")
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated after boot: {s}")
    check(m.status("host")["state"] == "done", "hostname unit")

    # Default table: only boot units, nothing else.
    table = m.ctl("status")
    check(table.returncode == 0 and "rescue-sh" not in table.stdout, f"status table: {table.stdout}")
    check(table.stdout.count("\n") == 18, f"expected 18 rows, got {table.stdout.count(chr(10))}")

    # Commands mutate state.
    first_pid = m.status("svc-03")["pid"]
    check(first_pid != 0, "svc-03 is not running")
    t2 = time.monotonic()
    r = m.ctl("signal", "svc-03", "KILL")
    check(r.returncode == 0, f"signal: {r.returncode} {r.stderr}")
    new = m.wait_state("svc-03", {"running"})
    time.sleep(0.05)
    new = m.status("svc-03")
    check(new["pid"] != first_pid and new["pid"] != 0, f"svc-03 not restarted: {new}")
    check(new["restarts"] == 1, f"restarts={new}")
    t.restart_s = time.monotonic() - t2

    r = m.ctl("stop", "svc-04")
    check(r.returncode == 0, f"stop: {r.stderr}")
    st = m.wait_state("svc-04", {"stopped"})
    check(st["pid"] == 0 and st["want"] == "0", f"stopped unit: {st}")
    check(m.ctl("status", "svc-04").returncode == 3, "status of a stopped unit must exit 3")
    r = m.ctl("start", "svc-04")
    check(r.returncode == 0, f"start: {r.stderr}")
    m.wait_state("svc-04", {"running"})
    r = m.ctl("restart", "svc-05")
    check(r.returncode == 0, f"restart: {r.stderr}")
    m.wait_state("svc-05", {"running"})
    r = m.ctl("reload", "svc-06")
    check(r.returncode == 0, f"reload: {r.stderr}")
    r = m.ctl("reload", "pre-1")
    check(r.returncode == 3 and "not running" in r.stderr, f"reload of a oneshot: {r.returncode} {r.stderr}")
    r = m.ctl("signal", "svc-06", "NOPE")
    check(r.returncode == 1 and "unknown signal" in r.stderr, f"bad signal: {r.stderr}")
    r = m.ctl("start", "does-not-exist")
    check(r.returncode == 1 and "no such unit" in r.stderr, f"unknown unit: {r.stderr}")

    # Anyone may read; only root may change. Exercised by a service running as
    # an unprivileged user, through the same socket anyone else would use.
    check(m.ctl("restart", "asuser").returncode == 0, "running the unprivileged client")
    m.wait_state("asuser", {"done"})
    check(rfs.mark_text("asuser-status").endswith("rc=0\n") and "svc-00\trunning" in rfs.mark_text("asuser-status"), f"non-root status: {rfs.mark_text('asuser-status')!r}")
    denied = rfs.mark_text("asuser-stop")
    check(denied.endswith("rc=1\n") and "permission denied" in denied, f"non-root stop: {denied!r}")
    check(m.status("svc-07")["state"] == "running", "non-root stop had an effect")
    check(m.status("asuser")["last"] == "exit 0", f"unprivileged client failed to run: {m.status('asuser')}")

    s2 = m.stats()
    check(s2["runtime_allocs"] == "0" and s2["runtime_frees"] == "0", f"PID 1 allocated during runtime: {s2}")
    # 50 logged lines, a dozen process exits and all the control traffic
    # above must have cost a few dozen wakeups, not thousands.
    check(int(s2["wakeups"]) < 200, f"wakeups={s2['wakeups']}")

    # Nothing to do means nothing to do: no wakeups while idle. Each stats
    # call itself costs two wakeups (one for the accept, one for the request),
    # so subtract the second call's own cost from the measurement.
    before = int(m.stats()["wakeups"])
    time.sleep(1.0)
    after = int(m.stats()["wakeups"])
    idle = after - before - 2
    check(idle <= 1, f"PID 1 woke {idle} times on its own in 1 s")

    # Nothing leaked through all of the above: same descriptor count as at boot
    # (the same services are running, the probe's own pipe is gone again).
    check(m.ctl("restart", "look").returncode == 0, "re-running the probe")
    m.wait_state("look", {"done"})
    time.sleep(0.1)
    check(m.status("look")["last"] == "exit 0", f"second probe run failed: {m.status('look')}")
    nfds_now = len(rfs.mark_text("init-fds").split())
    check(nfds_now == nfds_boot, f"PID 1's descriptors changed from {nfds_boot} to {nfds_now} across restarts and start/stop")
    check(m.collect_stderr() == "", f"PID 1 wrote to stderr: {m.collect_stderr()!r}")
    t.info(f"boot to all 13 marks: {boot_s * 1000:.1f} ms; kill to respawn observed: {t.restart_s * 1000:.1f} ms")


def failures_are_reported(t):
    units = {
        "nope.gran": unit("nope", 'exec = ["/nonexistent/binary"]'),
        "dep.gran": daemon("dep", 'needs = ["nope"]'),
        "after-dep.gran": daemon("after-dep", 'after = ["nope"]'),
        "bad.gran": unit("bad", 'exec = ["/bin/graninit", "bench", "oneshot", "bad", "/marks", "3"]\ntype = "oneshot"'),
        "cycle-a.gran": unit("cycle-a", 'exec = ["/bin/graninit", "bench", "daemon", "cycle-a", "/marks"]\nneeds = ["cycle-b"]'),
        "cycle-b.gran": unit("cycle-b", 'exec = ["/bin/graninit", "bench", "daemon", "cycle-b", "/marks"]\nneeds = ["cycle-a"]'),
        "typo.gran": unit("typo", 'exec = ["/bin/graninit", "bench", "daemon", "typo", "/marks"]\nrestartt = "never"'),
        "badkey.gran": "[badkey]\nexec = [\"/bin/true\"]\nenv = 5\n",
        "ok.gran": daemon("ok"),
    }
    rfs = Rootfs("failures", CONF, units)
    m = Machine(rfs)
    rfs.marks(["ok"])
    time.sleep(0.3)
    st = m.status("nope")
    check(st["state"] == "failed" and "cannot execute /nonexistent/binary: ENOENT" in st["last"], f"nope: {st}")
    st = m.status("dep")
    check(st["state"] == "failed" and st["last"] == "dependency 'nope' failed", f"dep: {st}")
    check(m.status("after-dep")["state"] == "running", "after-only ordering must not fail with its dependency")
    st = m.status("bad")
    check(st["state"] == "failed" and st["last"] == "exit 3", f"bad oneshot: {st}")
    for c in ["cycle-a", "cycle-b"]:
        check(m.status(c)["state"] == "failed" and m.status(c)["last"] == "dependency cycle", f"{c}: {m.status(c)}")
    check(m.ctl("status", "nope").returncode == 4, "status of a failed unit must exit 4")
    for gone in ["typo", "badkey"]:
        r = m.ctl("status", gone)
        check(r.returncode == 1 and "no such unit" in r.stderr, f"invalid unit {gone} must be dropped: {r.stdout}")
    # A failed start can be retried once the cause is fixed.
    check(m.ctl("start", "dep").returncode == 4, "starting a unit whose dependency failed must fail")
    r = m.ctl("restart", "ok")
    check(r.returncode == 0, f"restart ok: {r.stderr}")
    # PID 1's own messages go to the console and to graninit.log.
    m.stop()
    errors = rfs.path("var/log/graninit/graninit.log")
    errors = open(errors).read() if os.path.exists(errors) else ""
    for needle in ["[typo]: unknown key 'restartt'", "[badkey]: 'env' must be an inline table", "dependency cycle involving: cycle-a, cycle-b"]:
        check(needle in errors, f"missing from console output: {needle!r}\n{errors}")
    t.info("config errors reported:\n" + "\n".join("      " + l for l in errors.splitlines() if "typo" in l or "badkey" in l))


def crash_loop_backoff(t):
    units = {
        "crasher.gran": unit("crasher", 'exec = ["/bin/graninit", "bench", "daemon", "crasher", "/marks", "1", "1"]'),
        "clean.gran": unit("clean", 'exec = ["/bin/graninit", "bench", "daemon", "clean", "/marks", "1", "0"]\nrestart = "on-failure"'),
        "never.gran": unit("never", 'exec = ["/bin/graninit", "bench", "daemon", "never", "/marks", "1", "7"]\nrestart = "never"'),
    }
    rfs = Rootfs("backoff", CONF, units)
    m = Machine(rfs)
    time.sleep(3.0)
    st = m.status("crasher")
    check(3 <= st["restarts"] <= 10, f"crasher restarted {st['restarts']} times in 3s (expected a slow backoff)")
    time.sleep(1.0)
    st2 = m.status("crasher")
    check(st2["restarts"] - st["restarts"] <= 2, f"backoff did not settle: {st['restarts']} -> {st2['restarts']}")
    raw = m.ctl("status", "clean", "crasher").stdout
    st = m.status("clean")
    check(st["state"] == "stopped", f"clean exit under on-failure: {st}")
    check(st["restarts"] == 0, f"clean exit must not count as a restart: {raw!r}")
    st = m.status("never")
    check(st["state"] == "failed" and st["last"] == "exit 7", f"never: {st}")
    t.info(f"crash loop: {m.status('crasher')['restarts']} restarts in 4s, then bounded")


def readiness(t):
    units = {
        "slow.gran": unit("slow", 'exec = ["/bin/graninit", "bench", "notify", "slow", "/marks"]\nready = "notify"'),
        "after-slow.gran": daemon("after-slow", 'after = ["slow"]'),
        "needs-slow.gran": daemon("needs-slow", 'needs = ["slow"]'),
        "mute.gran": unit("mute", 'exec = ["/bin/graninit", "bench", "daemon", "mute", "/marks"]\nready = "notify"\nready_timeout_ms = 300'),
        # Closes its notification channel without a word, by exiting at once.
        "gone.gran": unit("gone", 'exec = ["/bin/graninit", "bench", "oneshot", "gone", "/marks"]\nready = "notify"\nrestart = "never"'),
        "after-mute.gran": daemon("after-mute", 'after = ["mute"]'),
    }
    rfs = Rootfs("readiness", CONF, units)
    m = Machine(rfs)
    rfs.marks(["slow", "after-slow", "needs-slow", "mute", "after-mute", "gone"])
    check(m.status("slow")["state"] == "running", "notify service should be up after notifying")
    # The mute service never notifies: after the timeout it counts as up.
    m.wait_state("after-mute", {"running"})
    check(m.status("mute")["state"] == "running", "mute should be treated as up after ready_timeout_ms")
    # A notification socket closed without a notification must not keep PID 1
    # awake: it used to spin at end-of-file.
    m.wait_state("gone", {"stopped", "failed"})
    before = int(m.stats()["wakeups"])
    time.sleep(0.5)
    after = int(m.stats()["wakeups"])
    check(after - before <= 2, f"PID 1 woke {after - before} times in 0.5 s after a service closed its notification socket")
    time.sleep(0.2)
    err = selflog(rfs)
    check("mute: not ready after 300 ms; treating it as up" in err, f"missing ready-timeout warning: {err!r}")
    t.info("notification-gated start and ready timeout behave")


def sh_unit(rfs, name, script, body):
    """A unit whose main process is a BusyBox shell script."""
    path = os.path.join(rfs.dir, name + ".sh")
    write(path, "#!/bin/sh\n" + script.strip("\n") + "\n", 0o755)
    return unit(name, f'exec = ["/bin/sh", "/{name}.sh"]\n{body}')


def notify_protocols(t):
    """sd_notify: only READY=1 counts. fd 3: a byte counts, closing it does not."""
    units = {
        "needs-chatty.gran": daemon("needs-chatty", 'needs = ["chatty"]'),
        "needs-closer.gran": daemon("needs-closer", 'needs = ["closer"]'),
        "needs-addr.gran": daemon("needs-addr", 'needs = ["addr"]'),
    }
    rfs = Rootfs("notify-protocols", CONF, units)
    extra = {
        # Status messages first, READY=1 (in a multi-line datagram) on a go file.
        "chatty": ("""
/bin/graninit bench sdnotify "$NOTIFY_SOCKET" 'STATUS=starting' 'MAINPID=1\\nSTATUS=loading' 'WATCHDOG=1' || : > /marks/chatty-sendfail
: > /marks/chatty-said
while [ ! -e /marks/chatty-go ]; do /bin/busybox sleep 0.02; done
/bin/graninit bench sdnotify "$NOTIFY_SOCKET" 'STATUS=up\\nREADY=1'
exec /bin/busybox sleep 1000
""", 'ready = "notify"\nready_timeout_ms = 30000'),
        # What a daemon that closes every inherited descriptor does.
        "closer": ("""
exec 3>&-
: > /marks/closer-closed
exec /bin/busybox sleep 1000
""", 'ready = "notify"\nready_timeout_ms = 1500'),
        # dbus-daemon --print-address=3: the address once it listens.
        "addr": ("""
: > /marks/addr-started
while [ ! -e /marks/addr-go ]; do /bin/busybox sleep 0.02; done
printf 'unix:path=/run/fake_bus_socket,guid=0123456789abcdef\\n' >&3
exec /bin/busybox sleep 1000
""", 'ready = "notify"\nready_timeout_ms = 30000'),
    }
    for name, (script, body) in extra.items():
        write(rfs.path(f"etc/graninit/services.d/{name}.gran"), sh_unit(rfs, name, script, body))
    m = Machine(rfs)
    rfs.marks(["chatty-said", "closer-closed", "addr-started"])
    check(not os.path.exists(rfs.mark("chatty-sendfail")), "bench sdnotify could not reach NOTIFY_SOCKET")
    time.sleep(0.6)
    for name in ["chatty", "closer", "addr"]:
        st = m.status(name)
        check(st["state"] == "starting", f"{name} counted as ready without a readiness notification: {st}")
        check(not os.path.exists(rfs.mark(f"needs-{name}")), f"needs-{name} started before {name} was ready")
    err = selflog(rfs)
    check("closer: closed fd 3 without notifying" in err, f"no warning about fd 3 closed without a word: {err!r}")

    open(rfs.mark("chatty-go"), "w").close()
    rfs.marks(["needs-chatty"])
    check(m.status("chatty")["state"] == "running", f"chatty after READY=1: {m.status('chatty')}")
    open(rfs.mark("addr-go"), "w").close()
    rfs.marks(["needs-addr"])
    check(m.status("addr")["state"] == "running", f"addr after its address: {m.status('addr')}")
    check(not os.path.exists(rfs.mark("needs-closer")), "needs-closer started before closer's ready timeout")
    # closer only counts as up once ready_timeout_ms (1.5 s) has passed.
    m.wait_state("needs-closer", {"running"}, timeout=5)
    check("closer: not ready after 1500 ms; treating it as up" in selflog(rfs), "closer was not released by its ready timeout")
    # fd 3 at end-of-file is closed, not left to wake PID 1.
    before = int(m.stats()["wakeups"])
    time.sleep(0.5)
    after = int(m.stats()["wakeups"])
    check(after - before <= 2, f"PID 1 woke {after - before} times in 0.5 s with closer's fd 3 at end-of-file")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated handling notifications: {s}")
    t.info("STATUS= ignored, READY=1 and an fd-3 address release dependents, a closed fd 3 waits for the timeout")


def wait_online(t):
    """graninit wait-online: bounded without a default route, woken by one."""
    units = {
        "offline.gran": unit("offline", 'exec = ["/bin/graninit", "wait-online", "--timeout", "1"]\ntype = "oneshot"\nrestart = "never"'),
        "after-offline.gran": daemon("after-offline", 'after = ["offline"]'),
        "online.gran": unit("online", 'exec = ["/bin/graninit", "wait-online", "--timeout", "30"]\ntype = "oneshot"\nrestart = "never"'),
        "after-online.gran": daemon("after-online", 'after = ["online"]'),
    }
    rfs = Rootfs("wait-online", CONF, units)
    m = Machine(rfs)
    started = time.monotonic()
    # The namespace has only lo: no default route, so the 1 s wait times out
    # (and the unit ordered after it starts anyway).
    rfs.marks(["after-offline"], timeout=5)
    waited = time.monotonic() - started
    check(waited >= 0.9, f"after-offline started {waited:.2f} s in, before wait-online's timeout")
    st = m.status("offline")
    check(st["state"] == "failed" and st["last"] == "exit 1", f"offline: {st}")
    check("no default route after 1 s" in open(rfs.path("var/log/graninit/offline.log")).read(), "no timeout message in offline's log")
    check(m.status("online")["state"] == "starting" and not os.path.exists(rfs.mark("after-online")), "online did not wait")
    # A default route appears (as DHCP would add it): rtnetlink wakes it.
    net = ["nsenter", "--target", str(m.pid1), "--net", "--"]
    for cmd in (["ip", "link", "add", "gi0", "type", "dummy"], ["ip", "link", "set", "gi0", "up"], ["ip", "route", "add", "default", "dev", "gi0"]):
        r = subprocess.run(net + cmd, capture_output=True, text=True)
        check(r.returncode == 0, f"{' '.join(cmd)}: {r.stderr.strip()}")
    added = time.monotonic()
    rfs.marks(["after-online"], timeout=5)
    woke = time.monotonic() - added
    st = m.status("online")
    check(st["state"] == "done" and st["last"] == "exit 0", f"online: {st}")
    check(woke < 1.0, f"wait-online took {woke:.2f} s to notice the default route")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated after boot: {s}")
    t.info(f"times out after 1 s offline; noticed a new default route in {woke * 1000:.0f} ms")


def selflog(rfs):
    path = rfs.path("var/log/graninit/graninit.log")
    return open(path).read() if os.path.exists(path) else ""


def credentials(t):
    units = {
        "as-nobody.gran": unit("as-nobody", 'exec = ["/bin/graninit", "bench", "id", "as-nobody", "/marks"]\nuser = "nobody"\ntype = "oneshot"'),
        "as-svc.gran": unit("as-svc", 'exec = ["/bin/graninit", "bench", "id", "as-svc", "/marks"]\nuser = "svc"\ngroup = "users"\ntype = "oneshot"'),
        "no-user.gran": unit("no-user", 'exec = ["/bin/graninit", "bench", "id", "no-user", "/marks"]\nuser = "ghost"\ntype = "oneshot"'),
        "cwd.gran": unit("cwd", 'exec = ["/bin/busybox", "sh", "-c", "pwd > /marks/cwd"]\nchdir = "/tmp"\ntype = "oneshot"'),
    }
    rfs = Rootfs("creds", CONF, units)
    m = Machine(rfs)
    rfs.marks(["as-nobody", "as-svc", "cwd"])
    time.sleep(0.2)
    check(rfs.mark_text("as-nobody") == "65534 1\n", f"nobody creds: {rfs.mark_text('as-nobody')!r}")
    check(rfs.mark_text("as-svc") == "991 0\n", f"svc creds: {rfs.mark_text('as-svc')!r}")
    r = m.ctl("status", "no-user")
    check(r.returncode == 4 and "invalid configuration" in r.stdout, f"unknown user must make the unit invalid: {r.returncode} {r.stdout!r}")
    check(rfs.mark_text("cwd") == "/tmp\n", f"chdir: {rfs.mark_text('cwd')!r}")
    t.info("user/group switching and chdir work")


def orderly_shutdown(t):
    units = {
        "victim.gran": unit("victim", 'exec = ["/bin/graninit", "bench", "term", "victim", "/marks"]'),
        "plain.gran": daemon("plain"),
        "setup.gran": oneshot("setup", 'exec_stop = ["/bin/graninit", "bench", "mark", "stopped", "/marks"]'),
        "late-stop.gran": oneshot("late-stop", 'after = ["setup"]\nexec_stop = ["/bin/graninit", "bench", "mark", "stopped-late", "/marks"]'),
    }
    rfs = Rootfs("shutdown", CONF, units)
    # Hooks are the executables of /etc/graninit/shutdown.d, in name order.
    write(
        rfs.path("etc/graninit/shutdown.d/50-hook"),
        '#!/bin/sh\nexec /bin/graninit bench mark hook /marks\n',
        0o755,
    )
    write(rfs.path("etc/graninit/shutdown.d/00-not-executable"), "#!/bin/sh\n/bin/graninit bench mark skipped /marks\n")
    m = Machine(rfs)
    rfs.marks(["victim", "plain", "setup", "late-stop"])
    m.wait_state("setup", {"done"})
    m.wait_state("late-stop", {"done"})
    t0 = time.monotonic()
    r = m.ctl("poweroff")
    check(r.returncode == 0, f"poweroff: {r.stderr}")
    m.wait_gone()
    took = time.monotonic() - t0
    check(rfs.mark_text("victim.term") == "terminated\n", "service did not receive SIGTERM")
    for n in ["stopped", "stopped-late", "hook"]:
        check(os.path.exists(rfs.mark(n)), f"{n} did not run")
    check(not os.path.exists(rfs.mark("skipped")), "non-executable hook ran")
    check(rfs.mark_ns("stopped-late") <= rfs.mark_ns("stopped"), "exec_stop must run in reverse start order")
    check(rfs.mark_ns("stopped") <= rfs.mark_ns("hook"), "hooks run after exec_stop")
    check(took < 3.0, f"shutdown took {took:.2f}s")
    t.info(f"poweroff: TERM -> exec_stop x2 -> hook -> exit in {took * 1000:.0f} ms")


def STUBBORN(mark):
    """A unit command for BusyBox sh that ignores SIGTERM and records `mark`.

    The quotes matter: `trap '' TERM` (an empty action) is what makes the
    shell ignore the signal."""
    script = "trap '' TERM; /bin/graninit bench mark " + mark + " /marks; while :; do /bin/busybox sleep 1; done"
    return 'exec = ["/bin/sh", "-c", "%s"]' % script


def stubborn_service_is_killed(t):
    units = {
        # Ignores SIGTERM: only the SIGKILL after stop_timeout_ms ends it.
        "stubborn.gran": unit("stubborn", STUBBORN("stubborn-ready") + "\nstop_timeout_ms = 400"),
        "quick.gran": daemon("quick"),
    }
    rfs = Rootfs("stubborn", CONF, units)
    m = Machine(rfs)
    rfs.marks(["stubborn-ready", "quick"])
    t0 = time.monotonic()
    r = m.ctl("poweroff")
    m.wait_gone()
    took = time.monotonic() - t0
    check(0.3 <= took < 6.0, f"stubborn service: shutdown took {took:.2f}s (should be ~stop_timeout + grace); poweroff rc={r.returncode} {r.stderr.strip()}; log: {selflog(rfs)!r}")
    t.info(f"stubborn service: poweroff completed in {took * 1000:.0f} ms (stop_timeout_ms = 400)")


def ctrl_alt_del(t):
    rfs = Rootfs("cad", CONF, {"svc.gran": daemon("svc")})
    m = Machine(rfs)
    rfs.marks(["svc"])
    os.kill(m.pid1, 2)  # SIGINT: what the kernel sends for ctrl-alt-del
    rc = m.wait_gone()
    check(rc == -1, f"ctrl-alt-del must reboot: PID 1 ended with {rc}, expected the kernel's namespace SIGHUP")
    t.info("SIGINT (ctrl-alt-del) shuts down")


def orphans_are_reaped(t):
    units = {
        "spawner.gran": unit(
            "spawner",
            'exec = ["/bin/sh", "-c", "for i in 1 2 3 4 5; do ( /bin/busybox sleep 0.2 & ); done; /bin/graninit bench daemon spawner /marks"]',
        ),
    }
    rfs = Rootfs("orphans", CONF, units)
    write(rfs.path("etc/graninit/services.d/count.gran"), probe(rfs, "count", """
        /bin/busybox sleep 0.6
        n=0; z=0
        for d in /proc/[0-9]*; do
            n=$((n+1))
            s=$(/bin/busybox cut -d' ' -f3 $d/stat 2>/dev/null)
            [ "$s" = Z ] && z=$((z+1))
        done
        echo "$n $z" > /marks/procs-zombies
    """, after=("spawner",)))
    m = Machine(rfs)
    rfs.marks(["spawner", "procs-zombies"])
    procs, zombies = rfs.mark_text("procs-zombies").split()
    # Left alive: init, the spawner shell, and the counting script itself.
    check(int(procs) == 3, f"{procs} processes left in the guest (expected init, spawner, counter)")
    check(zombies == "0", f"{zombies} zombies left")
    check(int(m.stats()["orphans_reaped"]) >= 5, f"orphans reaped: {m.stats()}")
    t.info("orphaned grandchildren reaped, no zombies")


def without_stdin(t):
    rfs = Rootfs("nostdin", CONF, {"svc.gran": daemon("svc"), "oneshot.gran": oneshot("oneshot")})
    m = Machine(rfs, close_stdin=True)
    rfs.marks(["svc", "oneshot"])
    check(m.status("svc")["state"] == "running", "service")
    check(m.status("oneshot")["state"] == "done", "oneshot")
    r = m.ctl("poweroff")
    check(r.returncode == 0, f"poweroff: {r.stderr}")
    rc = m.wait_gone()
    check(rc == -2, f"poweroff must end with the kernel's namespace SIGINT, got {rc}")
    t.info("boots and shuts down with descriptor 0 closed")


def nothing_configured(t):
    rfs = Rootfs("empty", CONF, {})
    m = Machine(rfs)
    time.sleep(0.5)
    # /dev/console is /dev/null in these tests, so the shell hits EOF and exits
    # at once; the point is that it exists, is wanted and keeps coming back.
    time.sleep(0.3)
    st = m.status("rescue-sh")
    check(st["want"] == "1" and st["state"] in ("running", "starting", "waiting") and st["restarts"] >= 1, f"rescue shell not started: {st}")
    # The shell has /dev/console (here: /dev/null) and exits at once on EOF;
    # it must come back rather than take the system down.
    t0 = time.monotonic()
    m.ctl("poweroff")
    m.wait_gone()
    took = time.monotonic() - t0
    # Regression: with nothing left to stop, the shutdown used to sit out its
    # whole 5 s kill timeout before finishing.
    check(took < 1.5, f"shutdown with nothing to stop took {took:.2f}s")
    t.info(f"no units configured: rescue shell started instead of idling; poweroff in {took * 1000:.0f} ms")


def double_poweroff(t):
    units = {
        "stubborn.gran": unit("stubborn", STUBBORN("ready") + "\nstop_timeout_ms = 1500"),
    }
    rfs = Rootfs("twice", CONF, units)
    m = Machine(rfs)
    rfs.marks(["ready"])
    time.sleep(0.2)
    check(m.ctl("reboot").returncode == 0, "reboot")
    r = m.ctl("poweroff")
    check(r.returncode == 1 and "already in progress" in r.stderr, f"second shutdown request: {r.returncode} {r.stderr}")
    rc = m.wait_gone()
    check(rc == -1, f"the first request (reboot) must win: PID 1 ended with {rc}")
    t.info("a second shutdown request is refused; the first one wins")


def daily_driver_features(t):
    units = {
        "base.gran": daemon("base"),
        "app.gran": daemon("app", 'needs = ["base"]'),
        "talker.gran": unit("talker", 'exec = ["/bin/graninit", "bench", "print", "10"]\ntype = "oneshot"'),
    }
    rfs = Rootfs("daily", CONF, units)
    write(
        rfs.path("etc/graninit/services.d/limits.gran"),
        probe(
            rfs,
            "limits",
            """
            umask > /marks/umask
            ulimit -n > /marks/nofile
            """,
        )
        + 'umask = "0077"\nlimit_nofile = 2048\n',
    )
    m = Machine(rfs)
    rfs.marks(["base", "app", "umask", "nofile"])
    m.wait_state("talker", {"done"})
    m.wait_state("limits", {"done"})

    # umask and rlimits applied to child process.
    check(rfs.mark_text("umask").strip() in ("0077", "077"), f"umask: {rfs.mark_text('umask')!r}")
    check(rfs.mark_text("nofile").strip() == "2048", f"limit_nofile: {rfs.mark_text('nofile')!r}")

    # analyze and deps work.
    an = m.ctl("analyze")
    check(an.returncode == 0 and "boot\t" in an.stdout and "app\t" in an.stdout, f"analyze: {an.stdout!r}")
    dp = m.ctl("deps", "app")
    check(dp.returncode == 0 and "app\tbase\t" in dp.stdout, f"deps: {dp.stdout!r}")

    # logs client reads the last N lines of a unit log.
    lg = m.ctl("logs", "talker", "-n", "3")
    check(lg.returncode == 0 and len(lg.stdout.splitlines()) == 3 and "line 9" in lg.stdout, f"logs: {lg.stdout!r} {lg.stderr!r}")

    # Transitive `needs` start: stop both app and base, then `start app` pulls in base.
    check(m.ctl("stop", "app", "base").returncode == 0, "stop app base")
    m.wait_state("app", {"stopped"})
    m.wait_state("base", {"stopped"})
    check(m.ctl("start", "app").returncode == 0, "transitive start app")
    m.wait_state("base", {"running"})
    m.wait_state("app", {"running"})

    # Live daemon-reload: preserves running PIDs and picks up new units on disk.
    base_pid = m.status("base")["pid"]
    write(rfs.path("etc/graninit/services.d/added.gran"), daemon("added", "boot = false"))
    rel = m.ctl("daemon-reload")
    check(rel.returncode == 0 and "added=1" in rel.stdout, f"daemon-reload: {rel.returncode} {rel.stdout!r} {rel.stderr!r}")
    check(m.status("base")["pid"] == base_pid, "daemon-reload disturbed running service pid")
    check(m.ctl("start", "added").returncode == 0, "start newly loaded unit")
    rfs.marks(["added"])
    check(m.status("added")["state"] == "running", "added unit running")

    # Heap stays sealed after reload: subsequent traffic allocates zero times.
    s1 = m.stats()
    m.ctl("status")
    s2 = m.stats()
    check(s2["runtime_allocs"] == s1["runtime_allocs"], f"heap not resealed after reload: {s1} -> {s2}")

    # SIGPWR powers off cleanly.
    os.kill(m.pid1, 30)  # SIGPWR
    rc = m.wait_gone()
    check(rc == -2, f"SIGPWR must poweroff (SIGINT in namespace), got {rc}")
    t.info("umask, rlimits, analyze, deps, logs, transitive start, daemon-reload, SIGPWR all work")


def periodic_and_env_file(t):
    """Scheduled `every` / `cron` timers and `env_file` merging under PID 1."""
    rfs = Rootfs(
        "periodic",
        CONF,
        {
            "tick.gran": (
                '[tick]\n'
                'exec = ["/bin/sh", "-c", "printf x >> /marks/ticks"]\n'
                'every = "150ms"\n'
                'on_boot = true\n'
            ),
            "nightly.gran": (
                '[nightly]\n'
                'exec = ["/bin/sh", "-c", ": > /marks/nightly"]\n'
                'cron = "0 4 * * *"\n'
                'on_boot = false\n'
            ),
            "envtest.gran": (
                '[envtest]\n'
                'type = "oneshot"\n'
                'env_file = ["-/etc/missing.env", "/etc/agent.env"]\n'
                'env = { OVERRIDE = "inline", FROM_FILE = "inline_won" }\n'
                'exec = ["/bin/sh", "-c", "printf \'%s|%s|%s\\n\' \\"$KEEP\\" \\"$FROM_FILE\\" \\"$OVERRIDE\\" > /marks/env"]\n'
            ),
        },
    )
    write(rfs.path("etc/agent.env"), '# sample env_file\nKEEP="from_file"\nFROM_FILE="lose"\n')
    write(
        rfs.path("etc/sample.service"),
        "[Unit]\nDescription=Agent\nRequires=dbus.service\n[Service]\nType=notify\nExecStart=/bin/sh -c 'sleep 10'\nKillMode=cgroup\nMemoryMax=128M\nTasksMax=64\n",
    )
    m = Machine(rfs)
    rfs.marks(["env", "ticks"])
    m.wait_state("envtest", {"done"})
    env_out = rfs.mark_text("env").strip()
    check(env_out == "from_file|inline_won|inline", f"env_file output: {env_out!r}")

    # Wait for at least 3 periodic runs without overlapping.
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        if len(rfs.mark_text("ticks")) >= 3:
            break
        time.sleep(0.05)
    nticks = len(rfs.mark_text("ticks"))
    check(nticks >= 3, f"expected >= 3 periodic ticks, got {nticks}")

    # cron unit with on_boot = false did not run at boot and sits in `scheduled`.
    check(not os.path.exists(rfs.mark("nightly")), "nightly cron ran unexpectedly at boot")
    check(m.status("nightly")["state"] == "scheduled", f"nightly state: {m.status('nightly')}")
    st = m.ctl("status")
    check(st.returncode == 0, f"healthy scheduled jobs must exit 0 on status: {st.returncode} {st.stdout!r}")

    # Manual `start` triggers the cron unit immediately, then re-arms `scheduled`.
    check(m.ctl("start", "nightly").returncode == 0, "manual start nightly")
    rfs.marks(["nightly"])
    m.wait_state("nightly", {"scheduled"})

    # Stopping `tick` disarms further periodic triggers.
    check(m.ctl("stop", "tick").returncode == 0, "stop tick")
    m.wait_state("tick", {"stopped"})

    # convert-systemd generates valid .gran output accepted by `graninit check`.
    conv = m.ctl("convert-systemd", "/etc/sample.service")
    check(conv.returncode == 0 and "[sample]" in conv.stdout and 'kill_mode = "cgroup"' in conv.stdout, f"convert-systemd: {conv.stdout!r} {conv.stderr!r}")

    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone()
    t.info(f"every ran {nticks}x, cron deferred until manual start, env_file & convert-systemd work")


def cgroup_limits_and_kill_mode(t):
    """Per-unit cgroup v2 resource limits, delegation, and kill_mode behavior."""
    rfs = Rootfs(
        "cgroup2",
        CONF,
        {
            "worker.gran": (
                '[worker]\n'
                'exec = ["/bin/sh", "-c", "/bin/busybox setsid /bin/sh -c \'echo $$ > /marks/grandchild; /bin/busybox sleep 30\' & echo $$ > /marks/main; wait"]\n'
                'memory_max = "256M"\n'
                'cpu_quota = "150%"\n'
                'pids_max = 64\n'
                'kill_mode = "cgroup"\n'
            ),
            "dockerlike.gran": (
                '[dockerlike]\n'
                'exec = ["/bin/sh", "-c", "/bin/busybox setsid /bin/sh -c \'/bin/busybox sleep 30\' & echo $$ > /marks/dk_parent; /bin/busybox sleep 30"]\n'
                'cgroup_delegate = true\n'
                'pids_max = 128\n'
                'kill_mode = "process"\n'
            ),
        },
    )
    m = Machine(rfs, cgroup=True)
    rfs.marks(["main", "grandchild", "dk_parent"])
    m.wait_state("worker", {"running"})
    m.wait_state("dockerlike", {"running"})

    # Check cgroup v2 files inside the guest mount namespace (`--root` inherits PID 1's chroot).
    chk = subprocess.run(
        [
            "nsenter", "--target", str(m.pid1), "--mount", "--root", "--",
            "/bin/sh", "-c",
            "/bin/busybox cat /sys/fs/cgroup/graninit.slice/worker/memory.max /sys/fs/cgroup/graninit.slice/worker/cpu.max /sys/fs/cgroup/graninit.slice/worker/pids.max /sys/fs/cgroup/graninit.slice/dockerlike/pids.max && /bin/busybox test -d /sys/fs/cgroup/graninit.slice/dockerlike/service",
        ],
        capture_output=True,
        text=True,
    )
    check(chk.returncode == 0, f"cgroup files check failed: {chk.stderr!r} {chk.stdout!r}")
    lines = [l.strip() for l in chk.stdout.splitlines()]
    check(lines[0] == str(256 * 1024 * 1024), f"memory.max={lines[0]!r}")
    check(lines[1] == "150000 100000", f"cpu.max={lines[1]!r}")
    check(lines[2] == "64", f"worker pids.max={lines[2]!r}")
    check(lines[3] == "128", f"dockerlike pids.max={lines[3]!r}")

    # `kill_mode = "cgroup"` kills even a `setsid` grandchild on stop!
    gc_pid = int(rfs.mark_text("grandchild").strip())
    check(m.ctl("stop", "worker").returncode == 0, "stop worker")
    m.wait_state("worker", {"stopped"})
    still_there = subprocess.run(
        ["nsenter", "--target", str(m.pid1), "--pid", "--mount", "--root", "--", "/bin/sh", "-c", f"kill -0 {gc_pid} 2>/dev/null"],
        capture_output=True,
    )
    check(still_there.returncode != 0, f"kill_mode=cgroup left grandchild pid {gc_pid} alive")

    # `kill_mode = "process"` stops main PID while leaving detached child alive (live-restore semantics).
    check(m.ctl("stop", "dockerlike").returncode == 0, "stop dockerlike")
    m.wait_state("dockerlike", {"stopped"})
    rem = subprocess.run(
        ["nsenter", "--target", str(m.pid1), "--mount", "--root", "--", "/bin/sh", "-c", "/bin/busybox wc -l < /sys/fs/cgroup/graninit.slice/dockerlike/service/cgroup.procs"],
        capture_output=True,
        text=True,
    )
    check(rem.returncode == 0 and int(rem.stdout.strip()) >= 1, f"kill_mode=process wiped child procs: {rem.stdout!r}")

    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone()
    t.info("cgroup2 memory.max/cpu.max/pids.max, delegate, and kill_mode=cgroup/process verified")


def early_boot_universal(t):
    """The distro-agnostic early boot: fstab with passno-driven fsck and
    nested parallel mounts, sysctl.d, modules-load.d batched into one
    background modprobe, vconsole helpers, create_dirs and bare program names.
    Helpers are BusyBox scripts that record how they were called."""
    early = """
[fstab]
builtin = "fstab"
[sysctl]
builtin = "sysctl"
after = ["fstab"]
[modules]
builtin = "modules"
program = "/sbin/modprobe"
[vconsole-keymap]
builtin = "vconsole-keymap"
program = "/sbin/loadkeys"
after = ["fstab"]
[vconsole-font]
builtin = "vconsole-font"
program = "/sbin/setfont"
after = ["fstab"]
"""
    units = {
        "00-early.gran": early,
        # Started by bare name: resolved through PATH when the config loads.
        "svc.gran": unit("svc", 'exec = ["busybox", "sh", "-c", "date +%s%N > /marks/svc; exec busybox sleep 1000"]'),
        "dirs.gran": unit("dirs", 'exec = ["/bin/sh", "-c", "/bin/busybox stat -c %u:%a /run/made/deep > /marks/dirs"]\ntype = "oneshot"\nuser = "nobody"\ncreate_dirs = ["/run/made/deep"]'),
    }
    rfs = Rootfs("early", CONF, units)
    # Helpers that leave a record. modprobe takes 1.5 s, which boot must not wait for.
    write(rfs.path("sbin/modprobe"), "#!/bin/sh\necho \"$@\" > /marks/modprobe-args\n/bin/busybox sleep 1.5\necho done > /marks/modprobe-done\n", 0o755)
    write(rfs.path("sbin/loadkeys"), "#!/bin/sh\necho \"$@\" > /marks/loadkeys\n", 0o755)
    write(rfs.path("sbin/setfont"), "#!/bin/sh\necho \"$@\" > /marks/setfont\n", 0o755)
    write(rfs.path("sbin/fsck"), "#!/bin/sh\necho \"$@\" >> /marks/fsck\ncase \"$2\" in /dev/broken) exit 4 ;; esac\nexit 0\n", 0o755)
    write(rfs.path("etc/modules-load.d/net.conf"), "# comment\nbr_netfilter\nvhost_net\n")
    write(rfs.path("usr/lib/modules-load.d/net.conf"), "overridden_by_etc\n")
    write(rfs.path("etc/modules"), "loop\nvhost_net\n")
    write(rfs.path("etc/vconsole.conf"), "KEYMAP=de-latin1\nFONT=ter-v16n\nFONT_MAP=8859-2\n")
    # ip_forward belongs to the network namespace (and its root, even in a
    # user namespace); '-' marks a key that may fail.
    write(rfs.path("etc/sysctl.d/10-test.conf"), "net.ipv4.ip_forward = 1\n-kernel.graninit_no_such_key = 1\n")
    write(rfs.path("etc/fstab"), "\n".join([
        "# checked: pass 2, fsck runs first",
        "/dev/checkme /mnt/checked tmpfs size=1m 0 2",
        "# never checked: pass 0 (CoW filesystems, GRANFS)",
        "/dev/nocheck /mnt/unchecked tmpfs size=1m 0 0",
        "# fsck fails: not mounted",
        "/dev/broken /mnt/broken tmpfs size=1m 0 2",
        "# nested inside a parallel mount, listed first",
        "tmpfs /mnt/checked/inner/deep tmpfs size=1m 0 0",
        "tmpfs /mnt/checked/inner tmpfs size=1m 0 0",
        "tmpfs /mnt/a tmpfs size=1m 0 0",
        "tmpfs /mnt/b tmpfs size=1m 0 0",
        "/mnt/a /mnt/bound none bind 0 0",
        "server:/x /mnt/nfs nfs defaults 0 0",
        "",
    ]))
    write(rfs.path("etc/graninit/services.d/look.gran"), probe(rfs, "look", """
        /bin/busybox cat /proc/sys/net/ipv4/ip_forward > /marks/ip_forward
        /bin/busybox awk '{print $2}' /proc/self/mounts | /bin/busybox grep '^/mnt' | /bin/busybox sort > /marks/mounts
        /bin/busybox ls -l /dev/fd > /marks/devfd 2>&1
    """, after=("fstab", "sysctl")))
    m = Machine(rfs)
    t0 = time.monotonic()
    rfs.marks(["svc", "mounts", "loadkeys", "setfont", "modprobe-args"])
    m.wait_state("look", {"done"})
    m.wait_state("svc", {"running"})
    # Boot did not wait for modprobe: it is still running while the rest is up.
    check(not os.path.exists(rfs.mark("modprobe-done")), "boot waited for modprobe")
    check(m.status("modules")["state"] == "starting", f"modules: {m.status('modules')}")
    check(time.monotonic() - t0 < 1.4, "services came up only after modprobe finished")
    check(rfs.mark_text("modprobe-args").split() == ["-a", "-b", "br_netfilter", "vhost_net", "loop"], f"modprobe {rfs.mark_text('modprobe-args')!r}")
    check(rfs.mark_text("loadkeys").split() == ["-q", "-u", "de-latin1"], f"loadkeys {rfs.mark_text('loadkeys')!r}")
    check(rfs.mark_text("setfont").split() == ["-C", "/dev/tty1", "-m", "8859-2", "ter-v16n"], f"setfont {rfs.mark_text('setfont')!r}")
    rfs.marks(["modprobe-done"], timeout=5)
    m.wait_state("modules", {"done"})

    # fstab: only pass > 0 is checked, a failed check is not mounted, nested
    # and bind mounts wait for their parents, network filesystems are skipped.
    fsck = rfs.mark_text("fsck").split("\n")
    check(sorted(l for l in fsck if l) == ["-a /dev/broken", "-a /dev/checkme"], f"fsck calls: {fsck}")
    mounts = rfs.mark_text("mounts").split()
    want = ["/mnt/a", "/mnt/b", "/mnt/bound", "/mnt/checked", "/mnt/checked/inner", "/mnt/checked/inner/deep", "/mnt/unchecked"]
    check(mounts == want, f"mounts: {mounts}")
    log = selflog(rfs)
    check("fsck /dev/broken failed (exit 4); not mounting /mnt/broken" in log, f"fsck failure not reported: {log}")
    check(m.status("fstab")["state"] == "done", f"fstab: {m.status('fstab')}")

    check(rfs.mark_text("ip_forward").strip() == "1", f"ip_forward {rfs.mark_text('ip_forward')!r}")
    check("no_such_key" not in log, "a '-' sysctl key was reported")
    check(m.status("sysctl")["state"] == "done", f"sysctl: {m.status('sysctl')}")
    check("/proc/self/fd" in rfs.mark_text("devfd"), f"/dev/fd: {rfs.mark_text('devfd')!r}")
    m.wait_state("dirs", {"done"})
    check(rfs.mark_text("dirs").strip() == "65534:755", f"create_dirs: {rfs.mark_text('dirs')!r}")

    # A daemon-reload re-reads modules-load.d without starting anything.
    check(m.ctl("daemon-reload").returncode == 0, "daemon-reload")
    check(m.status("modules")["state"] == "done", "daemon-reload re-ran modules")
    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone()
    t.info("fstab passno/fsck/levels, sysctl.d, background modprobe -a, vconsole, create_dirs, bare names")


def full_root():
    """Real root, not root of a user namespace (where CAP_SYS_RESOURCE, which
    oom_score_adj checks against the initial namespace, is missing)."""
    try:
        with open("/proc/self/uid_map") as f:
            return f.read().split() == ["0", "0", "4294967295"]
    except OSError:
        return False


def OOM_PRINT(name, extra=""):
    return 'exec = ["/bin/sh", "-c", "/bin/busybox cat /proc/self/oom_score_adj > /marks/%s%s"]' % (name, extra)


def oom_score_adj_and_kexec(t):
    # Oneshots and daemons without dependents start from the parallel boot
    # pool; `oom-custom` sets a value and so is spawned synchronously.
    units = {
        "oom-oneshot.gran": unit("oom-oneshot", OOM_PRINT("oom-oneshot") + '\ntype = "oneshot"'),
        "oom-daemon.gran": unit("oom-daemon", OOM_PRINT("oom-daemon", "; exec /bin/busybox sleep 1000")),
        "oom-custom.gran": unit("oom-custom", OOM_PRINT("oom-custom") + '\ntype = "oneshot"\noom_score_adj = 300'),
        "oom-respawn.gran": unit("oom-respawn", 'exec = ["/bin/busybox", "sleep", "1000"]\noom_score_adj = 600\nsettle_ms = 0'),
    }
    for i in range(20):
        units[f"oom-many-{i:02d}.gran"] = unit(f"oom-many-{i:02d}", OOM_PRINT(f"oom-many-{i:02d}") + '\ntype = "oneshot"')
    if full_root():
        # Reset while still root, so the floor an unprivileged service may
        # lower itself back to is 0 too, not PID 1's -1000.
        script = "/bin/busybox cat /proc/self/oom_score_adj > /marks/oom-user; " \
            "if echo -1000 > /proc/self/oom_score_adj; then echo leaked; else echo held; fi >> /marks/oom-user"
        units["oom-user.gran"] = unit("oom-user", 'exec = ["/bin/sh", "-c", "%s"]\ntype = "oneshot"\nuser = "nobody"' % script)
    rfs = Rootfs("oom", CONF, units)
    m = Machine(rfs)
    names = ["oom-oneshot", "oom-daemon", "oom-custom"] + [f"oom-many-{i:02d}" for i in range(20)]
    if full_root():
        names.append("oom-user")
    rfs.marks(names)
    m.wait_state("oom-daemon", {"running"})
    log = selflog(rfs)
    with open(f"/proc/{m.pid1}/oom_score_adj") as f:
        pid1_adj = int(f.read())
    for n in names:
        if n in ("oom-custom", "oom-user"):
            continue
        got = rfs.mark_text(n).strip()
        check(got == "0", f"{n}: oom_score_adj {got}, want 0 (inherited PID 1's value?)")
    check(rfs.mark_text("oom-custom").strip() == "300", f"oom-custom: {rfs.mark_text('oom-custom')!r}")
    if full_root():
        check(rfs.mark_text("oom-user").split() == ["0", "held"], f"oom-user: {rfs.mark_text('oom-user')!r}")
    # PID 1 of a PID namespace is not the global init, so the pool children's
    # writes reached it too; the pool must have restored it.
    check(pid1_adj == -1000 or "cannot set PID 1's oom_score_adj" in log, f"PID 1 oom_score_adj is {pid1_adj}")
    t.info(f"23 services at oom_score_adj 0 / 300 while PID 1 stays at {pid1_adj}")

    # After boot: crash-looping, restarted and manually started services with
    # their own values (all synchronous vfork spawns now) must never leak into
    # PID 1, whose mm the boot pool has marked as shared for good.
    for i in range(6):
        pid = m.status("oom-respawn")["pid"]
        check(pid != 0, f"oom-respawn not running: {m.status('oom-respawn')}")
        check(m.ctl("signal", "oom-respawn", "KILL").returncode == 0, "kill oom-respawn")
        deadline = time.monotonic() + 5
        while m.status("oom-respawn")["pid"] in (0, pid) and time.monotonic() < deadline:
            time.sleep(0.01)
        with open(f"/proc/{m.pid1}/oom_score_adj") as f:
            check(int(f.read()) == pid1_adj, f"respawn {i} changed PID 1's oom_score_adj")
    for _ in range(3):
        check(m.ctl("restart", "oom-custom").returncode == 0, "restart oom-custom")
        m.wait_state("oom-custom", {"done"})
    with open(f"/proc/{m.pid1}/oom_score_adj") as f:
        after = int(f.read())
    check(after == pid1_adj, f"PID 1 oom_score_adj {pid1_adj} -> {after} after respawns")
    check(m.stats()["oom_score_adj"] == str(pid1_adj), f"stats oom_score_adj {m.stats()['oom_score_adj']}")
    check(m.status("oom-respawn")["restarts"] >= 6, f"oom-respawn: {m.status('oom-respawn')}")
    t.info(f"6 respawns at 600 and 3 restarts at 300 after boot; PID 1 still at {after}")

    with open("/sys/kernel/kexec_loaded") as f:
        loaded = f.read().strip() == "1"
    if loaded:
        t.info("a kexec kernel is loaded on this host: skipped the refusal check")
    else:
        for args in (["kexec"], ["reboot", "--kexec"]):
            r = m.ctl(*args)
            check(r.returncode != 0 and "no kernel is loaded" in r.stdout + r.stderr, f"{args}: rc={r.returncode} {r.stdout!r} {r.stderr!r}")
        time.sleep(0.1)
        check(not m.dead(), "PID 1 exited after a refused kexec")
        check(m.status("oom-daemon")["state"] == "running", "a refused kexec stopped services")
        t.info("kexec without a loaded kernel is refused; PID 1 and services keep running")
    r = m.ctl("poweroff")
    check(r.returncode == 0, f"poweroff: {r.stderr}")
    m.wait_gone()


def create_dirs_refuse_symlinks(t):
    """H1: a service user that owns a parent of one of its create_dirs can
    swap the next component for a symlink. PID 1 (root) must neither chown
    the symlink's target nor create directories through it."""
    units = {
        "app.gran": unit("app", 'exec = ["/bin/graninit", "bench", "oneshot", "app", "/marks"]\ntype = "oneshot"\nuser = "svc"\n'
                         'create_dirs = ["/srv/app", "/srv/app/data", "/srv/app/link/sub", "/srv/app/ok/deep"]'),
    }
    rfs = Rootfs("cdirs", CONF, units)
    # State after an earlier start: svc owns /srv/app, so it could replace
    # data with a symlink to a root-owned directory, and add link -> /victim2.
    os.makedirs(rfs.path("srv/app"))
    os.chown(rfs.path("srv/app"), 991, 991)
    for v in ("victim", "victim2"):
        os.makedirs(rfs.path(v))
        os.chmod(rfs.path(v), 0o700)
    os.symlink("/victim", rfs.path("srv/app/data"))
    os.symlink("/victim2", rfs.path("srv/app/link"))
    m = Machine(rfs)
    rfs.marks(["app"])
    m.wait_state("app", {"done"})
    st = os.stat(rfs.path("victim"))
    check((st.st_uid, st.st_gid, st.st_mode & 0o777) == (0, 0, 0o700), f"create_dirs followed the symlink: /victim is now {st.st_uid}:{st.st_gid} {st.st_mode & 0o777:o}")
    check(not os.path.exists(rfs.path("victim2/sub")), "create_dirs created a directory through a symlinked parent")
    check(os.stat(rfs.path("victim2")).st_uid == 0, "the symlinked parent's target changed owner")
    ok = os.stat(rfs.path("srv/app/ok/deep"))
    check(ok.st_uid == 991, f"a normal create_dirs entry must still be made and given to the user: uid {ok.st_uid}")
    log = selflog(rfs)
    for bad in ("/srv/app/data", "/srv/app/link/sub"):
        check(f"cannot create {bad}" in log and "symlink" in log, f"no error logged for {bad}: {log!r}")
    t.info("create_dirs never follows a symlink: /victim keeps 0:0 700, nothing made through /srv/app/link")


def mountinfo_super_opts(mountpoint):
    """Superblock options of the mount at `mountpoint`, as the host sees them."""
    with open("/proc/self/mountinfo") as f:
        for line in f:
            fields = line.split()
            if fields[4] == mountpoint:
                return fields[-1].split(",")
    return []


def readonly_root_at_shutdown(t):
    """H2: PID 1's own log files kept "/" from going read-only (EBUSY).

    The root filesystem here is a tmpfs of its own, so that PID 1's final
    remount is real; the host sees the superblock's flags afterwards."""
    d = os.path.join(WORK, "rofs")
    os.makedirs(d, exist_ok=True)
    subprocess.run(["mount", "-t", "tmpfs", "-o", "size=64m,mode=0755", "graninit-itest-rofs", d], check=True)
    try:
        units = {
            "svc.gran": daemon("svc"),
            # Its log file stays open in PID 1 after it is done.
            "talker.gran": unit("talker", 'exec = ["/bin/graninit", "bench", "print", "20"]\ntype = "oneshot"'),
        }
        rfs = Rootfs("rofs", CONF, units)
        m = Machine(rfs)
        rfs.marks(["svc"])
        m.wait_state("talker", {"done"})
        check("line 19" in open(rfs.path("var/log/graninit/talker.log")).read(), "talker output not logged")
        check(os.path.exists(rfs.path("var/log/graninit/graninit.log")), "graninit.log missing (debug = true)")
        check("rw" in mountinfo_super_opts(d), "test setup: the root tmpfs is not read-write to begin with")
        check(m.ctl("poweroff").returncode == 0, "poweroff")
        m.wait_gone()
        opts = mountinfo_super_opts(d)
        check("ro" in opts, f"/ was not remounted read-only at shutdown (superblock options {opts}): a writer was still open")
        t.info("log files closed before the final remount: / ends read-only")
    finally:
        while MACHINES:
            MACHINES.pop().stop()
        subprocess.run(["umount", "-l", d], check=False)


def cgroup_kill_reaches_every_process(t):
    """H6: kill_mode = "cgroup" read only the first 4 KiB of cgroup.procs
    (about 680 five-digit PIDs) and no nested cgroups.

    Every worker runs in a session of its own (as daemons do), so the unit's
    process group does not reach it: only the cgroup does."""
    n = 1000
    many = (
        "echo 9999 > /proc/sys/kernel/ns_last_pid; i=0; "
        f"while [ $i -lt {n} ]; do /bin/busybox setsid /bin/graninit bench term w$i /marks & i=$((i+1)); done; wait"
    )
    nested = (
        "/bin/busybox setsid /bin/graninit bench term nested /marks & child=$!; "
        "/bin/busybox mkdir -p /sys/fs/cgroup/graninit.slice/nested/sub && "
        "echo $child > /sys/fs/cgroup/graninit.slice/nested/sub/cgroup.procs && /bin/graninit bench mark moved /marks; wait"
    )
    rfs = Rootfs("cgkill", CONF, {
        "many.gran": unit("many", 'exec = ["/bin/sh", "-c", "%s"]\nkill_mode = "cgroup"\nstop_timeout_ms = 20000' % many),
        "nested.gran": unit("nested", 'exec = ["/bin/sh", "-c", "%s"]\nkill_mode = "cgroup"\ncgroup_delegate = true\nstop_timeout_ms = 20000' % nested),
    })
    m = Machine(rfs, cgroup=True)
    rfs.marks([f"w{i}" for i in range(n)] + ["nested", "moved"], timeout=60)
    procs = f"{m.cg_host_dir}/graninit.slice/many/cgroup.procs"
    size = os.path.getsize(procs) or len(open(procs).read())
    check(size > 4096, f"test setup: cgroup.procs is only {size} bytes")

    check(m.ctl("stop", "many").returncode == 0, "stop many")
    missing = []
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        missing = [i for i in range(n) if not os.path.exists(rfs.mark(f"w{i}.term"))]
        if not missing:
            break
        time.sleep(0.05)
    check(not missing, f"{len(missing)} of {n} processes never got SIGTERM (cgroup.procs was {size} bytes), e.g. w{missing[:3]}")

    check(m.ctl("stop", "nested").returncode == 0, "stop nested")
    rfs.marks(["nested.term"], timeout=5)
    for unit_name in ("many", "nested"):
        with open(f"{m.cg_host_dir}/graninit.slice/{unit_name}/cgroup.freeze") as f:
            check(f.read().strip() == "0", f"{unit_name}'s cgroup was left frozen")
    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone(timeout=30)
    t.info(f"SIGTERM reached all {n} processes ({size} bytes of cgroup.procs) and one in a nested cgroup; cgroups thawed")


def reload_with_live_background_output(t):
    """H8: daemon-reload dropped the output pipe of a unit whose new config
    was broken while a background process still wrote to it; with the unit
    list shrunk, PID 1 then indexed past its end and panicked. A reload
    during a shutdown must be refused."""
    units = {f"a{i}.gran": oneshot(f"a{i}") for i in range(8)}
    units["zz-bg.gran"] = unit("zz-bg", 'exec = ["/bin/sh", "-c", "(while :; do echo tick; /bin/busybox sleep 0.05; done) & exit 0"]\ntype = "oneshot"')
    units["stubborn.gran"] = unit("stubborn", STUBBORN("stubborn-ready") + "\nstop_timeout_ms = 4000")
    rfs = Rootfs("reload-bg", CONF, units)
    m = Machine(rfs)
    rfs.marks([f"a{i}" for i in range(8)] + ["stubborn-ready"])
    m.wait_state("zz-bg", {"done"})
    log = rfs.path("var/log/graninit/zz-bg.log")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and not (os.path.exists(log) and "tick" in open(log).read()):
        time.sleep(0.02)
    check("tick" in open(log).read(), "background output never logged")

    # Shrink the unit list and break zz-bg in a way only building the unit
    # notices (it parses fine, its env_file is missing).
    for i in range(8):
        os.remove(rfs.path(f"etc/graninit/services.d/a{i}.gran"))
    write(rfs.path("etc/graninit/services.d/zz-bg.gran"), units["zz-bg.gran"] + 'env_file = ["/nonexistent.env"]\n')
    r = m.ctl("daemon-reload")
    check(r.returncode == 1 and "nonexistent.env" in r.stdout + r.stderr, f"daemon-reload should report the broken unit: rc={r.returncode} {r.stdout!r} {r.stderr!r}")
    before = os.path.getsize(log)
    time.sleep(0.6)
    check(not m.dead(), f"PID 1 died after daemon-reload: {m.collect_stderr()}")
    check(m.ctl("ping").returncode == 0, "PID 1 stopped answering after daemon-reload")
    check("panic" not in selflog(rfs), f"PID 1 panicked: {selflog(rfs)[-500:]!r}")
    check(os.path.getsize(log) > before, "background output after the reload is no longer logged to zz-bg.log")
    s = m.status("zz-bg")
    check(s["state"] == "failed" and "invalid configuration" in s["last"], f"zz-bg after reload: {s}")

    # A reload in the middle of a shutdown (stubborn holds it up for 4 s).
    check(m.ctl("poweroff").returncode == 0, "poweroff")
    r = m.ctl("daemon-reload")
    check(r.returncode == 1 and "shutdown is in progress" in r.stdout + r.stderr, f"daemon-reload during shutdown must be refused: rc={r.returncode} {r.stdout!r} {r.stderr!r}")
    m.wait_gone(timeout=15)
    t.info("live background output survives a reload that shrinks the unit list; reload refused during shutdown")


def var_run_create_dirs(t):
    """H1 follow-up: create_dirs under /var/run (a symlink to /run on every
    FHS 3 system) is made in /run, while a symlink inside it is still refused."""
    units = {
        "app.gran": unit("app", 'exec = ["/bin/sh", "-c", "/bin/busybox stat -c %u /run/app > /marks/runapp"]\ntype = "oneshot"\nuser = "svc"\ncreate_dirs = ["/var/run/app"]'),
        # The service user then swaps in a symlink to something it wants.
        "evil.gran": unit("evil", 'exec = ["/bin/sh", "-c", "/bin/busybox ln -s /victim /run/app/sub && /bin/graninit bench mark evil /marks"]\ntype = "oneshot"\nuser = "svc"\nafter = ["app"]'),
        "app2.gran": unit("app2", 'exec = ["/bin/graninit", "bench", "mark", "app2", "/marks"]\ntype = "oneshot"\nuser = "svc"\nafter = ["evil"]\ncreate_dirs = ["/var/run/app/sub"]'),
    }
    rfs = Rootfs("varrun", CONF, units)
    os.symlink("../run", rfs.path("var/run"))
    os.makedirs(rfs.path("victim"))
    os.chmod(rfs.path("victim"), 0o700)
    m = Machine(rfs)
    rfs.marks(["runapp", "evil", "app2"])
    check(rfs.mark_text("runapp").strip() == "991", f"/var/run/app was not created as /run/app for svc: {rfs.mark_text('runapp')!r} {selflog(rfs)[-400:]!r}")
    st = os.stat(rfs.path("victim"))
    check((st.st_uid, st.st_mode & 0o777) == (0, 0o700), f"create_dirs followed /run/app/sub: /victim is {st.st_uid} {st.st_mode & 0o777:o}")
    check("cannot create /run/app/sub" in selflog(rfs), f"symlinked /run/app/sub not reported: {selflog(rfs)[-400:]!r}")
    t.info("/var/run/app made as /run/app (owned by svc); a symlink planted at /run/app/sub still refused")


def output_flood_does_not_starve_pid1(t):
    """H3: a service writing as fast as it can kept PID 1 in its read loop:
    no control socket, no reaping, no restarts."""
    units = {
        "flood.gran": unit("flood", 'exec = ["/bin/busybox", "yes", "a line of output from a service that never stops writing"]'),
        "victim.gran": daemon("victim"),
    }
    rfs = Rootfs("flood", CONF, units)
    m = Machine(rfs)
    rfs.marks(["victim"])
    log = rfs.path("var/log/graninit/flood.log")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and not (os.path.exists(log) and os.path.getsize(log) > 1 << 20):
        time.sleep(0.02)
    time.sleep(0.3)
    t0 = time.monotonic()
    r = m.ctl("ping", timeout=5)
    ping_ms = (time.monotonic() - t0) * 1000
    check(r.returncode == 0, f"PID 1 does not answer while a service floods its output: {r.stderr}")
    before = m.status("victim")
    check(m.ctl("signal", "victim", "KILL", timeout=5).returncode == 0, "signal victim")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        s = m.status("victim")
        if s["state"] == "running" and s["pid"] not in (0, before["pid"]):
            break
        time.sleep(0.02)
    check(s["pid"] not in (0, before["pid"]) and s["restarts"] > before["restarts"], f"killed service never reaped and restarted under the flood: {s}")
    check(m.ctl("poweroff", timeout=5).returncode == 0, "poweroff")
    m.wait_gone(timeout=15)
    t.info(f"under a `yes` flood: ping in {ping_ms:.0f} ms, a killed service reaped and restarted")


def control_socket_lockout(t):
    """H4: 128 idle connections from one unprivileged user locked root out of
    the control socket for good."""
    rfs = Rootfs("ctl-dos", CONF, {"svc.gran": daemon("svc")})
    m = Machine(rfs)
    rfs.marks(["svc"])
    path = rfs.path("run/graninit/control")
    report_r, report_w = os.pipe()
    go_r, go_w = os.pipe()
    child = os.fork()
    if child == 0:  # an unprivileged local user, inside the guest
        try:
            import socket
            os.close(report_r)
            os.close(go_w)
            ns = os.open(f"/proc/{m.pid1}/ns/mnt", os.O_RDONLY)
            os.setns(ns, os.CLONE_NEWNS)
            os.setgroups([])
            os.setgid(65534)
            os.setuid(65534)
            socks = []
            for _ in range(128):
                s = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                try:
                    s.connect(path)
                    socks.append(s)
                except OSError:
                    s.close()

            def alive():
                n = 0
                for s in socks:
                    try:
                        if s.recv(16, socket.MSG_DONTWAIT) == b"":
                            continue
                    except BlockingIOError:
                        n += 1
                    except OSError:
                        pass
                return n

            time.sleep(0.5)
            os.write(report_w, f"{len(socks)} {alive()}\n".encode())
            os.read(go_r, 1)
            time.sleep(2.5)
            os.write(report_w, f"{alive()}\n".encode())
        finally:
            os._exit(0)
    os.close(report_w)
    os.close(go_r)
    reader = os.fdopen(report_r)
    connected, held = map(int, reader.readline().split())
    check(connected == 128, f"test setup: only {connected} connections made")
    check(held == 4, f"one unprivileged user holds {held} of 128 connections (the cap is 4)")
    t0 = time.monotonic()
    r = m.ctl("status", "svc", timeout=5)
    root_ms = (time.monotonic() - t0) * 1000
    check(r.returncode == 0 and "running" in r.stdout, f"root locked out while a user holds connections: rc={r.returncode} {r.stdout!r} {r.stderr!r}")
    os.write(go_w, b"g")
    later = int(reader.readline())
    os.waitpid(child, 0)
    check(later == 0, f"{later} idle connections still open after 2.5 s")
    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone()
    t.info(f"128 idle connections as nobody: 4 held, root answered in {root_ms:.0f} ms, idle ones closed after 2 s")


def stalled_spawn_times_out(t):
    """H5: a child that never reaches execve (here: it joins a frozen cgroup,
    as one SIGSTOPped after setuid or stuck on a hung mount would sit) froze
    PID 1 for good. Now it is killed after 5 s and reported."""
    units = {
        "stall.gran": unit("stall", 'exec = ["/bin/graninit", "bench", "daemon", "stall", "/marks"]\ncgroup = true\nboot = false\nrestart = "never"'),
        "victim.gran": daemon("victim"),
    }
    rfs = Rootfs("stall", CONF, units)
    m = Machine(rfs, cgroup=True)
    rfs.marks(["victim"])
    cg = f"{m.cg_host_dir}/graninit.slice/stall"
    with open(f"{cg}/cgroup.freeze", "w") as f:
        f.write("1\n")
    t0 = time.monotonic()
    r = m.ctl("start", "stall", timeout=20)
    took = time.monotonic() - t0
    check(r.returncode == 4 and "stuck before execve" in r.stdout + r.stderr, f"start of a stalled unit: rc={r.returncode} {r.stdout!r} {r.stderr!r}")
    check(4.5 <= took < 9, f"start took {took:.1f}s (the spawn timeout is 5 s)")
    # The stuck child was SIGKILLed (a frozen task still dies of it) and reaped.
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and open(f"{cg}/cgroup.procs").read().strip():
        time.sleep(0.05)
    check(not open(f"{cg}/cgroup.procs").read().strip(), "the timed-out child is still alive")
    with open(f"{cg}/cgroup.freeze", "w") as f:
        f.write("0\n")
    # PID 1 goes on supervising.
    before = m.status("victim")
    check(m.ctl("signal", "victim", "KILL").returncode == 0, "signal victim")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and m.status("victim")["pid"] in (0, before["pid"]):
        time.sleep(0.02)
    check(m.status("victim")["pid"] not in (0, before["pid"]), "victim not restarted after the stalled spawn")
    check(not os.path.exists(rfs.mark("stall")), "the stalled child ran after all")
    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone()
    t.info(f"spawn stuck before execve: killed and reported after {took:.1f} s; supervision continued")


def running_scheduled_job_stops(t):
    """M1, end to end: `stop` on a periodic job that is still running signals
    it. (The schedule is re-armed only when a job exits, so the old "marked
    scheduled while running" state cannot be reached from outside; the unit
    test a_running_scheduled_job_is_signalled_on_stop_even_after_its_timer_fired
    drives the state machine into it.)"""
    units = {"job.gran": unit("job", 'exec = ["/bin/graninit", "bench", "term", "job", "/marks"]\ntype = "oneshot"\nevery = "200ms"')}
    rfs = Rootfs("sched-stop", CONF, units)
    m = Machine(rfs)
    rfs.marks(["job"])
    time.sleep(0.7)  # three triggers come while the first run goes on
    s = m.status("job")
    check(s["pid"] != 0, f"job not running: {s}")
    check(m.ctl("stop", "job").returncode == 0, "stop job")
    rfs.marks(["job.term"], timeout=3)
    m.wait_state("job", {"stopped"})
    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone()
    t.info(f"a job still running at its next trigger ({s['state']}) gets SIGTERM on stop")


def group_stragglers_are_killed(t):
    """M2: kill_mode = "group": when the main process died of the stop signal
    at once, members of its group that ignored it were left running."""
    units = {"grp.gran": unit("grp", 'exec = ["/bin/sh", "/grp-main.sh"]\nstop_timeout_ms = 600')}
    rfs = Rootfs("group-stop", CONF, units)
    write(rfs.path("grp-main.sh"), "/bin/sh /grp-child.sh &\nexec /bin/busybox sleep 1000\n", 0o755)
    write(rfs.path("grp-child.sh"), "trap '' TERM\necho $$ > /marks/grp-child\nwhile :; do /bin/busybox sleep 1; done\n", 0o755)
    m = Machine(rfs)
    rfs.marks(["grp-child"])
    child = int(rfs.mark_text("grp-child"))
    t0 = time.monotonic()
    check(m.ctl("stop", "grp").returncode == 0, "stop grp")
    m.wait_state("grp", {"stopped"}, timeout=5)
    took = time.monotonic() - t0
    alive = subprocess.run(["nsenter", "--target", str(m.pid1), "--pid", "--mount", "--root", "--", "/bin/sh", "-c", f"kill -0 {child} 2>/dev/null"]).returncode == 0
    check(not alive, f"group member {child} that ignored SIGTERM survived the stop")
    check(0.4 <= took < 3, f"stop took {took:.2f}s (stop_timeout_ms = 600)")
    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone()
    t.info(f"a group member ignoring SIGTERM is SIGKILLed at the deadline ({took * 1000:.0f} ms)")


def inherit_stdout_survives_cloexec(t):
    """M4: started without fd 1, PID 1 filled it with its own close-on-exec
    /dev/null, and an `output = "inherit"` service then had no stdout."""
    units = {"inh.gran": unit("inh", 'exec = ["/bin/sh", "-c", "[ -e /proc/self/fd/1 ] && echo open > /marks/fd1 || echo closed > /marks/fd1"]\ntype = "oneshot"\noutput = "inherit"')}
    rfs = Rootfs("inherit-fd1", CONF, units)
    m = Machine(rfs, close_stdout=True)
    rfs.marks(["fd1"])
    with open(f"/proc/{m.pid1}/fdinfo/1") as f:
        flags = int(next(l for l in f if l.startswith("flags:")).split()[1], 8)
    check(flags & 0o2000000 == 0, f"PID 1's fd 1 is close-on-exec (flags {flags:o})")
    check(rfs.mark_text("fd1").strip() == "open", f"the inherit service started without fd 1: {rfs.mark_text('fd1')!r}")
    check(m.ctl("poweroff").returncode == 0, "poweroff")
    m.wait_gone()
    t.info("PID 1 started without fd 1: its replacement is inheritable and the service has a stdout")


def tmpfiles_and_dropins(t):
    """`graninit tmpfiles` (as the imported oneshot runs it) and drop-in overrides."""
    units = {
        "05-tmpfiles.gran": unit("tmpfiles", 'exec = ["/bin/graninit", "tmpfiles", "--create", "--remove", "--boot"]\ntype = "oneshot"'),
        "envprobe.gran": unit("envprobe", 'exec = ["/bin/sh", "-c", "echo \\"$GREETING\\" > /marks/greeting"]\ntype = "oneshot"\nenv = { GREETING = "base", KEEP = "yes" }\nafter = ["tmpfiles"]'),
        "keepme.gran": daemon("keepme", 'restart = "never"'),
        "off.gran": daemon("off"),
    }
    rfs = Rootfs("tmpfiles", CONF, units)
    # The administrator's layer: a drop-in next to the unit, one in overrides.d
    # (which wins), and a mask.
    write(rfs.path("etc/graninit/services.d/envprobe.d/10-greeting.conf"), 'env = { GREETING = "from-dropin" }\n')
    write(rfs.path("etc/graninit/overrides.d/envprobe.d/20-admin.conf"), '[envprobe]\nenv = { GREETING = "from-admin" }\n')
    os.makedirs(rfs.path("etc/graninit/overrides.d"), exist_ok=True)
    os.symlink("/dev/null", rfs.path("etc/graninit/overrides.d/off.mask"))
    # What there is to do: lines in /etc and /usr/lib (the /etc file wins by name).
    for d in ("marks/tf/clean/sub", "marks/tf/gone/deep"):
        os.makedirs(rfs.path(d), exist_ok=True)
    write(rfs.path("marks/tf/clean/sub/f"), "x")
    write(rfs.path("marks/tf/gone/deep/f"), "x")
    write(rfs.path("marks/tf/old"), "x")
    write(rfs.path("marks/tf/adjust"), "x", 0o666)
    write(rfs.path("marks/tf/wfile"), "old content")
    write(rfs.path("etc/tmpfiles.d/test.conf"), """
# type path mode user group age argument
d /marks/tf/dir 0750 svc svc - -
f /marks/tf/file 0640 - - - hello\\n
f /marks/tf/file 0600 - - - ignored: the first line for a path wins
L /marks/tf/link - - - - /marks/tf/file
d! /marks/tf/bootonly 0700 - - -
d /var/run/tf-alias 0755 - - -
D /marks/tf/clean 0755 - - -
R /marks/tf/gone - - - -
r /marks/tf/old
z /marks/tf/adjust 0640 - - -
w /marks/tf/wfile - - - - \\x21
C /marks/tf/copy - - - - /etc/hostname
Y /marks/tf/skipme - - - -
d /marks/tf/ro-%H 0755 - - -
""")
    write(rfs.path("usr/lib/tmpfiles.d/test.conf"), "d /marks/tf/shadowed 0755 - - -\n")
    write(rfs.path("usr/lib/tmpfiles.d/other.conf"), "d /marks/tf/from-usr 0755 - - -\n")
    m = Machine(rfs)
    rfs.marks(["keepme"])
    m.wait_state("tmpfiles", ("done",))
    m.wait_state("envprobe", ("done",))

    def mode(rel):
        return os.stat(rfs.path(rel)).st_mode & 0o7777

    check(mode("marks/tf/dir") == 0o750, f"d: {mode('marks/tf/dir'):o}")
    st = os.stat(rfs.path("marks/tf/dir"))
    check((st.st_uid, st.st_gid) == (991, 991), f"d owner: {st.st_uid}:{st.st_gid}")
    with open(rfs.path("marks/tf/file")) as f:
        check(f.read() == "hello\n", "f wrote its argument once")
    with open(rfs.path("marks/tf/wfile")) as f:
        check(f.read() == "!", "w replaces the content")
    check(mode("marks/tf/file") == 0o640, "the first line for a path wins (f 0640)")
    check(os.readlink(rfs.path("marks/tf/link")) == "/marks/tf/file", "L")
    check(os.path.isdir(rfs.path("marks/tf/bootonly")), "d! should apply with --boot")
    check(os.path.isdir(rfs.path("marks/tf/clean")) and not os.listdir(rfs.path("marks/tf/clean")), "D --remove empties the directory")
    check(not os.path.exists(rfs.path("marks/tf/gone")), "R")
    check(not os.path.exists(rfs.path("marks/tf/old")), "r")
    check(mode("marks/tf/adjust") == 0o640, "z")
    check(os.path.isdir(rfs.path("marks/tf/from-usr")), "a file only in /usr/lib/tmpfiles.d is read")
    check(not os.path.exists(rfs.path("marks/tf/shadowed")), "/etc/tmpfiles.d/test.conf hides /usr/lib/tmpfiles.d/test.conf")
    import socket
    check(os.path.isdir(rfs.path("marks/tf/ro-" + socket.gethostname())), "%H")
    check(open(rfs.path("marks/tf/copy")).read() == "graninit-test\n", "C copies source")
    log = open(rfs.path("var/log/graninit/tmpfiles.log")).read()
    check("lines applied" in log and "not supported and skipped: Y" in log, f"summary: {log}")

    # Drop-ins: overrides.d is applied after the unit's own directory.
    check(open(rfs.path("marks/greeting")).read().strip() == "from-admin", f"drop-in: {open(rfs.path('marks/greeting')).read()!r}")
    st = m.status("off")
    check(st["state"] == "failed" and "masked" in st["last"], f"mask: {st}")
    check(not os.path.exists(rfs.mark("off")), "a masked unit was started")
    check(m.ctl("start", "off").returncode != 0 or m.status("off")["state"] == "failed", "start of a masked unit")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated after boot: {s}")

    # A drop-in edited later is picked up by daemon-reload.
    write(rfs.path("etc/graninit/overrides.d/envprobe.d/20-admin.conf"), 'env = { GREETING = "reloaded" }\n')
    r = m.ctl("daemon-reload")
    check(r.returncode == 0, f"daemon-reload: {r.stdout} {r.stderr}")
    r = m.ctl("restart", "envprobe")
    check(r.returncode == 0, f"restart: {r.stdout} {r.stderr}")
    m.wait_state("envprobe", ("done",))
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and open(rfs.path("marks/greeting")).read().strip() != "reloaded":
        time.sleep(0.02)
    check(open(rfs.path("marks/greeting")).read().strip() == "reloaded", "daemon-reload did not apply the edited drop-in")
    # A second run of tmpfiles changes nothing and fails nothing.
    m.ctl("restart", "tmpfiles")
    st = m.wait_state("tmpfiles", ("done", "failed"))
    check(st["state"] == "done", f"second tmpfiles run: {st}")


def log_rotation_multi_and_selflog(t):
    """log_keep archives, per-unit overrides, graninit.log rotation and the
    final unterminated line."""
    conf = CONF.replace('debug = true', 'debug = true\nlog_max_bytes = 4096\nlog_keep = 3')
    units = {
        "chatty.gran": unit("chatty", 'exec = ["/bin/sh", "/spam.sh"]\ntype = "oneshot"'),
        "tiny.gran": unit("tiny", 'exec = ["/bin/sh", "/spam.sh"]\ntype = "oneshot"\nlog_keep = 0'),
        "wide.gran": unit("wide", 'exec = ["/bin/sh", "/spam.sh"]\ntype = "oneshot"\nlog_keep = 6\nlog_max_bytes = 8192'),
        "partial.gran": unit("partial", 'exec = ["/bin/sh", "-c", "printf last-unterminated-line"]\ntype = "oneshot"'),
        "ping.gran": unit("ping", 'exec = ["/bin/sh", "-c", "true"]\ntype = "oneshot"'),
        "up.gran": daemon("up"),
    }
    rfs = Rootfs("logrot", conf, units)
    # ~100 KB in chunks of ~1.7 KB: rotation is decided per read, so the
    # output must not arrive in one burst.
    write(rfs.path("spam.sh"), "#!/bin/sh\ni=0\npad=$(printf '%0150d' 0)\nwhile [ $i -lt 600 ]; do echo \"$i $pad\"; i=$((i+1)); [ $((i % 10)) = 0 ] && sleep 0.01; done\nexit 0\n", 0o755)
    m = Machine(rfs)
    rfs.marks(["up"])
    for n in ("chatty", "tiny", "wide", "partial"):
        m.wait_state(n, ("done",))
    time.sleep(0.3)
    logs = rfs.path("var/log/graninit")
    have = lambda n: os.path.exists(os.path.join(logs, n))
    check(have("chatty.log.1") and have("chatty.log.2") and have("chatty.log.3"), f"log_keep = 3: {sorted(os.listdir(logs))}")
    check(not have("chatty.log.4"), "log_keep = 3 kept a fourth archive")
    check(not have("tiny.log.1"), "log_keep = 0 keeps no archive")
    check(have("wide.log.5") and not have("wide.log.7"), f"per-unit log_keep = 6: {sorted(os.listdir(logs))}")
    check(not have("chatty.log") or os.path.getsize(os.path.join(logs, "chatty.log")) < 4096 + 2000, "the live log grew past log_max_bytes")
    check("last-unterminated-line" in open(os.path.join(logs, "partial.log")).read(), "the last line without a newline was lost")

    # graninit.log is capped too (debug = true makes it talkative).
    for _ in range(80):
        m.ctl("restart", "ping")
    time.sleep(0.3)
    check(have("graninit.log.1"), f"graninit.log was never rotated: {sorted(os.listdir(logs))}")
    check(os.path.getsize(os.path.join(logs, "graninit.log")) < 4096 + 400, "graninit.log grew past log_max_bytes")
    check(not have("graninit.log.4"), "graninit.log kept more than log_keep archives")

    # reopen-logs also lets go of graninit.log.
    os.rename(os.path.join(logs, "graninit.log"), os.path.join(logs, "graninit.log.moved"))
    r = m.ctl("reopen-logs")
    check(r.returncode == 0, f"reopen-logs: {r.stdout} {r.stderr}")
    m.ctl("restart", "ping")
    time.sleep(0.2)
    check(have("graninit.log") and os.path.getsize(os.path.join(logs, "graninit.log")) > 0, "graninit.log was not reopened")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated while rotating: {s}")


def cmdline_overrides(t):
    """graninit.debug and graninit.mask= on the kernel command line."""
    conf = CONF.replace("debug = true", "debug = false")
    units = {"badsvc.gran": daemon("badsvc"), "goodsvc.gran": daemon("goodsvc"), "needy.gran": daemon("needy", 'after = ["badsvc"]')}
    rfs = Rootfs("cmdline", conf, units)
    m = Machine(rfs, init_args="graninit.debug graninit.mask=badsvc,other")
    rfs.marks(["goodsvc"])
    check(not os.path.exists(rfs.mark("badsvc")), "a masked unit was started")
    st = m.status("badsvc")
    check(st["state"] == "failed" and "masked" in st["last"], f"masked unit: {st}")
    time.sleep(0.2)
    log = open(rfs.path("var/log/graninit/graninit.log")).read()
    check("debug:" in log, "graninit.debug did not turn debug logging on")
    # Without the options the same configuration starts everything.
    m.stop()
    rfs2 = Rootfs("cmdline2", conf, units)
    m2 = Machine(rfs2)
    rfs2.marks(["goodsvc", "badsvc"])
    time.sleep(0.2)
    log2 = open(rfs2.path("var/log/graninit/graninit.log")).read()
    check("debug:" not in log2, "debug logging without being asked for")


def named_targets(t):
    """type = "target": default_target, graninit.unit=, wants, wanted_by."""
    conf = CONF.replace("[getty]", 'default_target = "goal.target"\n[getty]', 1)
    off = "boot = false"
    units = {
        "targets.gran": unit("goal.target", 'type = "target"\nneeds = ["base"]\nwants = ["flaky", "wsvc", "missing-unit"]\nboot = false')
        + unit("bad.target", 'type = "target"\nneeds = ["flaky"]\nboot = false')
        + unit("other.target", 'type = "target"\nwants = ["osvc"]\nboot = false'),
        "base.gran": daemon("base", off),
        "wsvc.gran": daemon("wsvc", off),
        "wb.gran": daemon("wb", off + '\nwanted_by = ["goal.target"]'),
        "osvc.gran": daemon("osvc", off),
        "idle.gran": daemon("idle", off),
        "flaky.gran": unit("flaky", 'exec = ["/bin/sh", "-c", "exit 1"]\ntype = "oneshot"\n' + off),
    }
    rfs = Rootfs("targets", conf, units)
    m = Machine(rfs)
    rfs.marks(["base", "wsvc", "wb"])
    st = m.wait_state("goal.target", ("active",))
    check(st["kind"] == "t" and st["pid"] == 0, f"target: {st}")
    check(m.status("flaky")["state"] == "failed", "a wanted unit that fails still ran")
    check(m.status("goal.target")["state"] == "active", "a failed wants does not fail the target")
    check(m.status("idle")["state"] == "stopped" and not os.path.exists(rfs.mark("idle")), "a unit nobody pulled in ran")
    check(not os.path.exists(rfs.mark("osvc")), "an unrelated target's wants started")
    # A target that needs a failed unit fails, with the reason.
    m.ctl("start", "bad.target")
    st = m.wait_state("bad.target", ("failed",))
    check("flaky" in st["last"], f"bad.target: {st}")
    # Starting a target by hand pulls its wants; stopping it stops nothing else.
    m.ctl("start", "other.target")
    m.wait_state("other.target", ("active",))
    rfs.marks(["osvc"])
    m.ctl("stop", "goal.target")
    m.wait_state("goal.target", ("stopped",))
    check(m.status("base")["state"] == "running", "stopping a target stopped its needs")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated for targets: {s}")
    m.stop()

    # graninit.unit= on the kernel command line, without default_target.
    rfs = Rootfs("targets2", CONF, units)
    m = Machine(rfs, init_args="graninit.unit=other.target")
    rfs.marks(["osvc"])
    m.wait_state("other.target", ("active",))
    check(not os.path.exists(rfs.mark("base")), "default_target applied without being configured")
    m.stop()

    # Rescue mode ignores both.
    rfs = Rootfs("targets3", conf, units)
    m = Machine(rfs, init_args="single")
    time.sleep(0.3)
    check(not os.path.exists(rfs.mark("base")), "rescue mode started the default target")


def hooks_and_conditions(t):
    """exec_pre/exec_post/exec_reload, binds_to, conflicts, conditions."""
    sh = lambda script: '["/bin/sh", "-c", "%s"]' % script.replace('"', '\\"')
    units = {
        "ordered.gran": unit("ordered", f"""exec = {sh("echo main >> /marks/order; exec /bin/busybox sleep 300")}
exec_pre = [{sh("echo pre1 >> /marks/order")}, {sh("echo pre2 >> /marks/order")}]
exec_post = [{sh("/bin/busybox sleep 0.2; echo post >> /marks/order")}]"""),
        "after-ordered.gran": unit("after-ordered", f"""exec = {sh("echo dep >> /marks/order")}
type = "oneshot"
needs = ["ordered"]"""),
        "prebad.gran": unit("prebad", f"""exec = {sh("echo ran > /marks/prebad-main; exec /bin/busybox sleep 300")}
exec_pre = [{sh("exit 3")}]"""),
        "preign.gran": unit("preign", f"""exec = {sh("echo ran > /marks/preign-main; exec /bin/busybox sleep 300")}
exec_pre = [["-/bin/sh", "-c", "exit 3"]]"""),
        "rel.gran": unit("rel", f"""exec = {sh("trap 'echo HUP >> /marks/rel-sig' HUP; echo up > /marks/rel-up; while :; do /bin/busybox sleep 0.05; done")}
exec_reload = {sh("echo hook >> /marks/rel-hook")}"""),
        "sig.gran": unit("sig", f"""exec = {sh("trap 'echo HUP >> /marks/sig-sig' HUP; echo up > /marks/sig-up; while :; do /bin/busybox sleep 0.05; done")}"""),
        "parent.gran": daemon("parent"),
        "child.gran": daemon("child", 'binds_to = ["parent"]'),
        "ca.gran": daemon("ca", 'conflicts = ["cb"]'),
        "cb.gran": daemon("cb", "boot = false"),
        "cond-no.gran": daemon("cond-no", 'condition_path_exists = ["/nonexistent"]'),
        "cond-neg.gran": daemon("cond-neg", 'condition_path_exists = ["!/nonexistent"]'),
        "cond-dep.gran": daemon("cond-dep", 'needs = ["cond-no"]'),
        "virt-yes.gran": daemon("virt-yes", 'condition_virtualization = "container"'),
        "virt-no.gran": daemon("virt-no", 'condition_virtualization = "false"'),
        "virt-vm.gran": daemon("virt-vm", 'condition_virtualization = "vm"'),
        "rparent.gran": daemon("rparent"),
        "rchild.gran": daemon("rchild", 'binds_to = ["rparent"]'),
        # Helper commands are not handed the sockets, so they get no LISTEN_*.
        "lsock.gran": unit("lsock", f"""exec = {sh('echo "$LISTEN_FDS|$LISTEN_FDNAMES|$LISTEN_PID" > /marks/lsock-main; exec /bin/busybox sleep 300')}
on_demand = false
sockets = [{{ listen = "unix:/marks/lsock.sock", name = "front" }}]
exec_pre = [{sh('echo "[$LISTEN_FDS|$LISTEN_FDNAMES|$LISTEN_PID]" > /marks/lsock-pre')}]
exec_post = [{sh('echo "[$LISTEN_FDS|$LISTEN_FDNAMES|$LISTEN_PID]" > /marks/lsock-post')}]
exec_reload = {sh('echo "[$LISTEN_FDS|$LISTEN_FDNAMES|$LISTEN_PID]" > /marks/lsock-reload')}"""),
    }
    rfs = Rootfs("hooks", CONF, units)
    m = Machine(rfs)
    rfs.marks(["parent", "child", "preign-main", "rel-up", "sig-up", "cond-neg", "cond-dep", "virt-yes"])
    m.wait_state("after-ordered", ("done",))
    order = open(rfs.mark("order")).read().split()
    check(order == ["pre1", "pre2", "main", "post", "dep"], f"order of hooks: {order}")
    check(m.status("ordered")["state"] == "running", "ordered not running")
    st = m.status("prebad")
    check(st["state"] == "failed" and not os.path.exists(rfs.mark("prebad-main")), f"a failed exec_pre must stop the start: {st}")
    check(m.status("preign")["state"] == "running", "a '-' exec_pre failure is ignored")

    # exec_reload replaces SIGHUP, when there is one.
    check(m.ctl("reload", "rel").returncode == 0 and m.ctl("reload", "sig").returncode == 0, "reload")
    time.sleep(0.4)
    check(os.path.exists(rfs.mark("rel-hook")) and not os.path.exists(rfs.mark("rel-sig")), "exec_reload ran instead of SIGHUP")
    check(os.path.exists(rfs.mark("sig-sig")), "without exec_reload the unit gets SIGHUP")

    # Conditions skip, they do not fail; what needs a skipped unit still starts.
    st = m.status("cond-no")
    check(st["state"] == "stopped" and "skipped" in st["last"] and not os.path.exists(rfs.mark("cond-no")), f"cond-no: {st}")
    check(m.status("cond-neg")["state"] == "running" and m.status("cond-dep")["state"] == "running", "cond-neg / cond-dep")
    check(m.status("virt-yes")["state"] == "running", "container condition in a PID namespace")
    for n in ("virt-no", "virt-vm"):
        check(m.status(n)["state"] == "stopped" and not os.path.exists(rfs.mark(n)), f"{n} should be skipped")

    # conflicts: starting either stops the other.
    check(m.status("ca")["state"] == "running", "ca")
    m.ctl("start", "cb")
    m.wait_state("cb", ("running",))
    m.wait_state("ca", ("stopped",))
    m.ctl("start", "ca")
    m.wait_state("ca", ("running",))
    m.wait_state("cb", ("stopped",))

    # Hooks: no LISTEN_*; the main process has them.
    rfs.marks(["lsock-main", "lsock-pre", "lsock-post"])
    m.ctl("reload", "lsock")
    rfs.marks(["lsock-reload"])
    for n in ("pre", "post", "reload"):
        check(open(rfs.mark("lsock-" + n)).read().strip() == "[||]", f"exec_{n} saw LISTEN_*: {open(rfs.mark('lsock-' + n)).read()!r}")
    main = open(rfs.mark("lsock-main")).read().strip().split("|")
    check(main[0] == "1" and main[1] == "front" and main[2].isdigit(), f"the main process lost LISTEN_*: {main}")

    # An explicit restart brings what is bound to the unit back with it.
    old = m.status("rchild")["pid"]
    m.ctl("restart", "rparent")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and not (m.status("rchild")["state"] == "running" and m.status("rchild")["pid"] != old):
        time.sleep(0.02)
    check(m.status("rchild")["state"] == "running" and m.status("rchild")["pid"] != old, f"rchild after restarting rparent: {m.status('rchild')}")
    check(m.status("rparent")["state"] == "running", "rparent")
    # A plain stop still takes it down for good.
    m.ctl("stop", "rparent")
    m.wait_state("rchild", ("stopped", "failed"))

    # binds_to: the child goes down with its parent.
    m.ctl("stop", "parent")
    m.wait_state("child", ("stopped", "failed"))
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated for hooks: {s}")


def hook_timeouts(t):
    """M6: exec_pre, exec_post and exec_reload that never end are killed (with their group) after hook_timeout_ms."""
    sh = lambda script: '["/bin/sh", "-c", "%s"]' % script.replace('"', '\\"')

    def stuck(name):
        # The group's other member would write its mark late if the group were not killed.
        return sh(f"echo started >> /marks/{name}-hook; (/bin/busybox sleep 1.2; echo late >> /marks/{name}-late) & exec /bin/busybox sleep 300")

    units = {
        "slowpre.gran": unit("slowpre", f"""exec = {sh("echo ran > /marks/slowpre-main; exec /bin/busybox sleep 300")}
exec_pre = [{stuck("slowpre")}]
hook_timeout_ms = 300"""),
        # `-`: a timeout is no failure.
        "slowpreign.gran": unit("slowpreign", f"""exec = {sh("echo ran > /marks/slowpreign-main; exec /bin/busybox sleep 300")}
exec_pre = [["-/bin/sh", "-c", "exec /bin/busybox sleep 300"]]
hook_timeout_ms = 300"""),
        "slowpost.gran": unit("slowpost", f"""exec = {sh("echo ran > /marks/slowpost-main; exec /bin/busybox sleep 300")}
exec_post = [{stuck("slowpost")}]
hook_timeout_ms = 300"""),
        "slowrel.gran": unit("slowrel", f"""exec = {sh("echo up > /marks/slowrel-up; exec /bin/busybox sleep 300")}
exec_reload = {stuck("slowrel")}
hook_timeout_ms = 300"""),
        # Nothing set: the default of 30 s is no limit that a quick command meets.
        "quick.gran": unit("quick", f"""exec = {sh("exec /bin/busybox sleep 300")}
exec_pre = [{sh("echo ok > /marks/quick-pre")}]"""),
    }
    rfs = Rootfs("hook-timeouts", CONF, units)
    m = Machine(rfs)
    rfs.marks(["slowpre-hook", "slowpost-main", "slowrel-up", "quick-pre", "slowpreign-main"])
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and m.status("slowpre")["state"] != "failed":
        time.sleep(0.02)
    st = m.status("slowpre")
    check(st["state"] == "failed", f"an exec_pre that never ends did not fail the unit: {st}")
    check(not os.path.exists(rfs.mark("slowpre-main")), "the unit started although its exec_pre never succeeded")
    check(m.status("slowpreign")["state"] == "running", f"a timed-out '-' exec_pre should not fail the unit: {m.status('slowpreign')}")
    check(m.status("quick")["state"] == "running", f"quick: {m.status('quick')}")
    # exec_post: the unit is not left half-way.
    m.wait_state("slowpost", ("failed", "stopped"), timeout=5)
    # exec_reload: the hook is killed, so the next reload is not refused.
    r = m.ctl("reload", "slowrel")
    check(r.returncode == 0, f"reload: {r.returncode} {r.stdout!r} {r.stderr!r}")
    time.sleep(0.8)
    r = m.ctl("reload", "slowrel")
    check(r.returncode == 0, f"a second reload, after the first hook should have been killed: {r.returncode} {r.stdout!r} {r.stderr!r}")
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and open(rfs.mark("slowrel-hook")).read().count("started") < 2:
        time.sleep(0.02)
    check(open(rfs.mark("slowrel-hook")).read().count("started") == 2, "the second exec_reload did not run")
    time.sleep(1.2)
    for n in ("slowpre", "slowpost", "slowrel"):
        check(not os.path.exists(rfs.mark(n + "-late")), f"{n}: the hook's process group was not killed")
    err = selflog(rfs)
    for n, h in (("slowpre", "exec_pre"), ("slowpost", "exec_post"), ("slowrel", "exec_reload")):
        check(f"{n}: {h} timed out after 300 ms" in err, f"no log line about {n}'s {h}: {err[-600:]!r}")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated for hook timeouts: {s}")


def notify_socket_ownership(t):
    """M5: NOTIFY_SOCKET belongs to the unit's user, 0600: it can send READY=1, nobody else can."""
    if not real_root():
        t.info("skipped: switching users needs root of the initial user namespace")
        return
    rfs = Rootfs("notify-owner", CONF, {})

    def svc(name, script, body):
        write(rfs.path(f"etc/graninit/services.d/{name}.gran"), sh_unit(rfs, name, script, body))

    # Not root, and ready only by what it sends itself.
    svc("owned", """
/bin/graninit bench sdnotify "$NOTIFY_SOCKET" 'STATUS=up' 'READY=1'; echo $? > /marks/owned-send
exec /bin/busybox sleep 1000
""", 'user = "svc"\nready = "notify"\nready_timeout_ms = 30000')
    svc("after-owned", "echo ran > /marks/after-owned; exec /bin/busybox sleep 1000", 'needs = ["owned"]')
    # Waits for a READY=1 that only somebody else sends.
    svc("victim", """
echo up > /marks/victim-up
exec /bin/busybox sleep 1000
""", 'user = "svc"\nready = "notify"\nready_timeout_ms = 30000')
    svc("after-victim", "echo ran > /marks/after-victim; exec /bin/busybox sleep 1000", 'needs = ["victim"]')
    # Another user speaks for the victim.
    svc("intruder", """
while [ ! -S /run/graninit/notify/victim ]; do /bin/busybox sleep 0.02; done
/bin/graninit bench sdnotify /run/graninit/notify/victim 'READY=1' 2> /marks/intruder-err; echo $? > /marks/intruder-rc
exec /bin/busybox sleep 1000
""", 'user = "nobody"')
    # A watchdog service that is not root pets it.
    svc("pets", """
echo up >> /marks/pets-up
while :; do /bin/graninit bench sdnotify "$NOTIFY_SOCKET" WATCHDOG=1; /bin/busybox sleep 0.1; done
""", 'user = "svc"\nwatchdog_ms = 500\nrestart = "always"')
    m = Machine(rfs)
    rfs.marks(["owned-send", "after-owned", "victim-up", "intruder-rc", "pets-up"], timeout=8)
    # Released by what it sent, not by the 30 s fallback.
    check(open(rfs.mark("owned-send")).read().strip() == "0", f"a unit that is not root could not send to NOTIFY_SOCKET: {open(rfs.mark('owned-send')).read()!r}")
    check(m.status("owned")["state"] == "running", f"owned: {m.status('owned')}")
    st = os.stat(rfs.path("run/graninit/notify/owned"))
    check(st.st_uid == 991 and st.st_gid == 991 and (st.st_mode & 0o7777) == 0o600, f"NOTIFY_SOCKET owner/mode: {st.st_uid}:{st.st_gid} {oct(st.st_mode)}")
    ds = os.stat(rfs.path("run/graninit/notify"))
    check(ds.st_mode & 0o005 == 0o005, f"/run/graninit/notify must stay traversable: {oct(ds.st_mode)}")
    # Another user's READY=1 does not release what waits for the victim.
    check(open(rfs.mark("intruder-rc")).read().strip() != "0", "another user sent to someone else's NOTIFY_SOCKET")
    time.sleep(0.4)
    check(m.status("victim")["state"] == "starting" and not os.path.exists(rfs.mark("after-victim")), f"spoofed READY=1 released the victim's dependents: {m.status('victim')}")
    # The pets arrive: no restarts in several watchdog periods.
    time.sleep(1.2)
    check(m.status("pets")["restarts"] == 0, f"a non-root service could not pet its watchdog: {m.status('pets')}")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated for NOTIFY_SOCKET: {s}")


def socket_activation(t):
    """sockets: bound by PID 1, passed as fds 3.. with LISTEN_*, started on demand."""
    import socket as pysock
    env_script = (
        'echo "$LISTEN_PID $LISTEN_FDS $LISTEN_FDNAMES $$" > /marks/%(n)s-env; '
        '/bin/busybox ls /proc/self/fd > /marks/%(n)s-fds; echo up >> /marks/%(n)s-up; %(read)sexec /bin/busybox sleep 300'
    )
    units = {
        "sa.gran": unit("sa", 'exec = ["/bin/sh", "-c", "%s"]\nsockets = [\n { listen = "unixgram:/marks/sa.sock", mode = "0666", name = "main" },\n { listen = "fifo:/marks/sa.fifo", mode = "0600", name = "ctl" },\n]' % (env_script % {"n": "sa", "read": "/bin/busybox head -c 4 <&3 > /marks/sa-data; "}).replace('"', '\\"')),
        # Always running; the socket outlives its restarts.
        "eager.gran": unit("eager", 'exec = ["/bin/sh", "-c", "%s"]\non_demand = false\nsockets = [{ listen = "unix:/marks/eager.sock" }]' % (env_script % {"n": "eager", "read": ""}).replace('"', '\\"')),
        # ready = "notify" together with sockets: fd 3 is a socket, not the s6 pipe.
        "nsvc.gran": unit("nsvc", 'exec = ["/bin/sh", "-c", "%s; echo x"]\nready = "notify"\nsockets = [{ listen = "unix:/marks/nsvc.sock" }]' % (
            ('/bin/busybox ls /proc/self/fd > /marks/nsvc-fds; /bin/graninit bench sdnotify "$NOTIFY_SOCKET" READY=1; echo up > /marks/nsvc-up; exec /bin/busybox sleep 300')).replace('"', '\\"')),
        "after-nsvc.gran": daemon("after-nsvc", 'needs = ["nsvc"]'),
        "bad.gran": unit("bad", 'exec = ["/bin/sleep"]\nsockets = [{ listen = "unix:/marks/in-the-way" }]'),
        # H3: ends at once without reading what woke it, which is still there to wake it again.
        "spin.gran": unit("spin", 'exec = ["/bin/sh", "-c", "echo up >> /marks/spin-up"]\nrestart = "never"\nsockets = [{ listen = "unixgram:/marks/spin.sock", mode = "0666" }]'),
    }
    rfs = Rootfs("sockets", CONF, units)
    write(rfs.path("marks/in-the-way"), "a file that must stay")
    m = Machine(rfs)
    rfs.marks(["eager-up", "nsvc-up", "after-nsvc"])
    st = m.wait_state("sa", ("listening",))
    check(not os.path.exists(rfs.mark("sa-up")), "an on-demand unit started at boot")
    check(m.status("eager")["state"] == "running", "on_demand = false starts at boot")
    st = m.status("bad")
    check(st["state"] == "failed" and "cannot listen" in st["last"], f"a socket that cannot be bound: {st}")
    check(open(rfs.path("marks/in-the-way")).read() == "a file that must stay", "something in the way was removed")
    check(m.status("after-nsvc")["state"] == "running", "ready = notify with sockets never became ready")
    fds = open(rfs.mark("nsvc-fds")).read().split()
    # 0-2, its one socket on fd 3, and the directory ls itself opens (fd 4).
    check(fds == ["0", "1", "2", "3", "4"], f"nsvc fds: {fds}")

    def connect(path):
        c = pysock.socket(pysock.AF_UNIX, pysock.SOCK_STREAM)
        c.settimeout(2)
        c.connect(path)
        return c

    def ping(text=b"ping"):
        d = pysock.socket(pysock.AF_UNIX, pysock.SOCK_DGRAM)
        d.sendto(text, rfs.path("marks/sa.sock"))
        d.close()

    # The first datagram starts the unit; it has the sockets on fds 3 and 4.
    ping()
    rfs.marks(["sa-up"])
    m.wait_state("sa", ("running",))
    pid, nfds, names, shell = open(rfs.mark("sa-env")).read().split()
    check((nfds, names) == ("2", "main:ctl") and pid == shell, f"LISTEN_*: {open(rfs.mark('sa-env')).read()!r}")
    fds = open(rfs.mark("sa-fds")).read().split()
    check(fds == ["0", "1", "2", "3", "4", "5"], f"fds passed: {fds}")
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and not os.path.exists(rfs.mark("sa-data")):
        time.sleep(0.02)
    check(open(rfs.mark("sa-data")).read() == "ping", "the datagram that started it was not on its fd 3")

    # Stopped, it listens again; what is sent while it is down is queued, not lost.
    r = m.ctl("stop", "sa")
    try:
        m.wait_state("sa", ("listening",))
    except Fail as e:
        raise Fail(f"{e}; stop said rc={r.returncode} {r.stdout!r} {r.stderr!r}; log={open(rfs.path('var/log/graninit/graninit.log')).read()[-1500:]}")
    ping(b"pong")
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and open(rfs.mark("sa-up")).read().count("up") < 2:
        time.sleep(0.02)
    check(open(rfs.mark("sa-up")).read().count("up") == 2, "the second datagram did not start it again")
    time.sleep(0.2)
    check(open(rfs.mark("sa-data")).read() == "pong", "the queued datagram was lost")

    # A FIFO write wakes it too.
    m.ctl("stop", "sa")
    m.wait_state("sa", ("listening",))
    fd = os.open(rfs.path("marks/sa.fifo"), os.O_WRONLY | os.O_NONBLOCK)
    os.write(fd, b"wake\n")
    os.close(fd)
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and open(rfs.mark("sa-up")).read().count("up") < 3:
        time.sleep(0.02)
    check(open(rfs.mark("sa-up")).read().count("up") == 3, "a write to the FIFO did not start it")

    # Killing a running service: clients connecting meanwhile are not refused.
    pid = m.status("eager")["pid"]
    m.ctl("signal", "eager", "KILL")
    for _ in range(5):
        connect(rfs.path("marks/eager.sock")).close()
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and not (m.status("eager")["state"] == "running" and m.status("eager")["pid"] != pid):
        time.sleep(0.02)
    check(m.status("eager")["state"] == "running" and m.status("eager")["pid"] != pid, f"eager was not restarted: {m.status('eager')}")
    # H3: a unit that ends at once, leaving its datagram queued, is not started in a tight loop.
    d = pysock.socket(pysock.AF_UNIX, pysock.SOCK_DGRAM)
    d.sendto(b"never read", rfs.path("marks/spin.sock"))
    d.close()
    time.sleep(1.5)
    starts = open(rfs.mark("spin-up")).read().count("up")
    check(3 <= starts <= 14, f"spin was started {starts} times in 1.5 s (a backoff gives about 6, a tight loop hundreds)")
    check(m.status("spin")["state"] in ("listening", "done", "stopped", "running"), f"spin: {m.status('spin')}")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated for sockets: {s}")


def netlink_and_abstract_sockets(t):
    """netlink + abstract @ socket activation preserves PID 1 zero-alloc invariant."""
    import socket as pysock

    abs_script = (
        'printf "%s %s %s" "$LISTEN_PID" "$LISTEN_FDS" "$LISTEN_FDNAMES" > /marks/abs-env; '
        '/bin/busybox ls /proc/self/fd > /marks/abs-fds; '
        'echo ok > /marks/abs-up; exec /bin/busybox sleep 300'
    )
    nl_script = (
        'printf "%s %s %s" "$LISTEN_PID" "$LISTEN_FDS" "$LISTEN_FDNAMES" > /marks/nl-env; '
        '/bin/busybox ls /proc/self/fd > /marks/nl-fds; '
        'echo ok > /marks/nl-up; exec /bin/busybox sleep 300'
    )
    units = {
        "abs.gran": unit(
            "abs",
            'exec = ["/bin/sh", "-c", "%s"]\nsockets = [{ listen = "unix:@graninit-it-abs", name = "absmain" }]'
            % abs_script.replace('"', '\\"'),
        ),
        "nl.gran": unit(
            "nl",
            'exec = ["/bin/sh", "-c", "%s"]\non_demand = false\nsockets = [{ listen = "netlink:kobject-uevent:1", name = "udev-kernel" }]'
            % nl_script.replace('"', '\\"'),
        ),
    }
    rfs = Rootfs("nlabs", CONF, units)
    m = Machine(rfs)
    rfs.marks(["nl-up"])
    m.wait_state("nl", ("running",))
    nl_env = open(rfs.mark("nl-env")).read().split()
    check(nl_env[1] == "1" and nl_env[2] == "udev-kernel", f"netlink LISTEN_*: {nl_env}")
    nl_fds = open(rfs.mark("nl-fds")).read().split()
    check("3" in nl_fds, f"netlink fd 3 missing: {nl_fds}")

    st = m.wait_state("abs", ("listening",))
    check(st["state"] == "listening", f"abs state: {st}")
    subprocess.run(
        [
            "nsenter",
            "--target",
            str(m.pid1),
            "--net",
            "--",
            sys.executable,
            "-c",
            'import socket; c = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); c.settimeout(2); c.connect(b"\\0graninit-it-abs"); c.close()',
        ],
        check=True,
    )
    rfs.marks(["abs-up"])
    m.wait_state("abs", ("running",))
    abs_env = open(rfs.mark("abs-env")).read().split()
    check(abs_env[1] == "1" and abs_env[2] == "absmain", f"abstract LISTEN_*: {abs_env}")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated for netlink/abstract: {s}")


def user_supervisor_session(t):
    """graninit --user as an unprivileged user: paths, permissions, import-env, exit."""
    import signal as pysig
    import stat as pystat
    base = os.path.join(WORK, "usersession")
    shutil.rmtree(base, ignore_errors=True)
    runtime, conf, state, marks = (os.path.join(base, d) for d in ("run", "config", "state", "marks"))
    for d in (base, runtime, conf, state, marks):
        os.makedirs(d, exist_ok=True)
    uid = 1000
    os.chmod(base, 0o755)
    for d in (runtime, conf, state, marks):
        os.chown(d, uid, uid)
    os.chmod(runtime, 0o700)
    os.chmod(marks, 0o777)
    bin_path = os.path.join(base, "graninit")
    shutil.copy2(BIN, bin_path)
    sh = os.path.join(base, "busybox")
    shutil.copy2(BUSYBOX, sh)
    svc = os.path.join(conf, "graninit", "services.d")
    write(os.path.join(svc, "10-bus.gran"), unit("bus", f'exec = ["{bin_path}", "bench", "daemon", "bus", "{marks}"]'))
    write(os.path.join(svc, "20-app.gran"), unit("app", f'exec = ["{bin_path}", "bench", "daemon", "app", "{marks}"]\nneeds = ["bus"]'))
    write(os.path.join(svc, "30-envprobe.gran"), unit("envprobe", f'exec = ["{sh}", "sh", "-c", "echo \\"$WAYLAND_DISPLAY|$FOO|$HOME|$XDG_RUNTIME_DIR\\" > {marks}/env"]\ntype = "oneshot"\nboot = false'))
    write(os.path.join(svc, "40-chatty.gran"), unit("chatty", f'exec = ["{bin_path}", "bench", "print", "3"]\ntype = "oneshot"'))
    for d in (os.path.join(conf, "graninit"),):
        subprocess.run(["chown", "-R", f"{uid}:{uid}", d], check=True)
    env = {"HOME": base, "XDG_RUNTIME_DIR": runtime, "XDG_CONFIG_HOME": conf, "XDG_STATE_HOME": state, "PATH": "/usr/bin:/bin", "FOO": "from-client", "SECRET": "not-inherited"}

    def as_user(args, who=uid, extra_env=None, **kw):
        e = dict(env, **(extra_env or {}))
        cmd = ["setpriv", f"--reuid={who}", f"--regid={who}", "--clear-groups", "env", "-i"] + [f"{k}={v}" for k, v in e.items()] + [bin_path] + args
        return subprocess.run(cmd, capture_output=True, text=True, timeout=15, **kw)

    def spawn_supervisor():
        cmd = ["setpriv", f"--reuid={uid}", f"--regid={uid}", "--clear-groups", "env", "-i"] + [f"{k}={v}" for k, v in env.items()] + [bin_path, "--user"]
        return subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)

    # An unrelated process of the same user: a session ending must never touch it.
    bystander = subprocess.Popen(["setpriv", f"--reuid={uid}", f"--regid={uid}", "--clear-groups", sh, "sleep", "300"])
    sup = None
    try:
        sup = spawn_supervisor()
        sock = os.path.join(runtime, "graninit", "control")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not os.path.exists(sock):
            time.sleep(0.02)
        check(os.path.exists(sock), f"no control socket: {sup.poll()} {sup.stderr.read() if sup.poll() is not None else ''}")
        d = os.stat(os.path.join(runtime, "graninit"))
        so = os.stat(sock)
        check(pystat.S_IMODE(d.st_mode) == 0o700 and d.st_uid == uid, f"runtime dir: {oct(d.st_mode)} uid {d.st_uid}")
        check(pystat.S_IMODE(so.st_mode) == 0o600 and so.st_uid == uid, f"socket: {oct(so.st_mode)} uid {so.st_uid}")
        rfs_marks = lambda names: all(os.path.exists(os.path.join(marks, n)) for n in names)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not rfs_marks(["bus", "app"]):
            time.sleep(0.02)
        check(rfs_marks(["bus", "app"]), "the session's units did not start")

        r = as_user(["--user", "status", "--tsv"])
        check(r.returncode == 0 and "bus\trunning" in r.stdout and "app\trunning" in r.stdout, f"status: {r.stdout!r} {r.stderr!r}")
        check("rescue-sh" not in r.stdout and "getty" not in r.stdout, "a user session has no rescue shell or gettys")

        # import-env: for units started from now on; a bare KEY comes from the client.
        r = as_user(["--user", "import-env", "WAYLAND_DISPLAY=wayland-1", "FOO"])
        check(r.returncode == 0, f"import-env: {r.stdout!r} {r.stderr!r}")
        r = as_user(["--user", "start", "envprobe"])
        check(r.returncode == 0, f"start: {r.stdout!r} {r.stderr!r}")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not os.path.exists(os.path.join(marks, "env")):
            time.sleep(0.02)
        got = open(os.path.join(marks, "env")).read().strip()
        check(got == f"wayland-1|from-client|{base}|{runtime}", f"unit environment: {got!r}")
        r = as_user(["--user", "import-env", "BAD NAME=1"])
        check(r.returncode != 0, "a bad variable name was accepted")
        r = as_user(["--user", "import-env", "NOT_SET_ANYWHERE"])
        check(r.returncode != 0, "an unset bare KEY was accepted")
        r = as_user(["--user", "import-env", "A=" + "x" * 5000])
        check(r.returncode != 0, "an oversized value was accepted")
        # What the supervisor was not given is not passed on.
        r = as_user(["--user", "daemon-reload"])
        check(r.returncode == 0, f"daemon-reload: {r.stdout!r} {r.stderr!r}")

        # Not a system supervisor: no power commands.
        r = as_user(["--user", "poweroff"])
        check(r.returncode != 0 and bystander.poll() is None, f"poweroff in a user session: {r.stdout!r} {r.stderr!r}")

        # Logs are in the session's state directory.
        r = as_user(["--user", "logs", "chatty"])
        check(r.returncode == 0 and "line 2" in r.stdout, f"--user logs: {r.stdout!r} {r.stderr!r}")
        check(os.path.exists(os.path.join(state, "graninit", "logs", "chatty.log")), "log not in $XDG_STATE_HOME")

        # Another user cannot reach it (0700 directory), and a second supervisor is refused.
        r = as_user(["--user", "status"], who=65534)
        check(r.returncode != 0, f"another user got an answer: {r.stdout!r}")
        second = as_user(["--user"])
        check(second.returncode != 0 and "already running" in second.stderr, f"second supervisor: {second.stderr!r}")

        # exit: everything it started is stopped, the socket goes, nothing else is touched.
        r = as_user(["--user", "exit"])
        check(r.returncode == 0, f"exit: {r.stdout!r} {r.stderr!r}")
        try:
            sup.wait(timeout=8)
        except subprocess.TimeoutExpired:
            raise Fail("the supervisor did not end after exit")
        check(sup.returncode == 0, f"supervisor status {sup.returncode}")
        check(not os.path.exists(sock), "the control socket was left behind")
        check(bystander.poll() is None, "ending the session killed an unrelated process of the user")
        out = subprocess.run(["pgrep", "-f", f"{bin_path} bench daemon"], capture_output=True, text=True).stdout.split()
        check(not out, f"service processes left behind: {out}")

        # SIGTERM ends it too.
        sup = spawn_supervisor()
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not os.path.exists(sock):
            time.sleep(0.02)
        sup.send_signal(pysig.SIGTERM)
        try:
            sup.wait(timeout=8)
        except subprocess.TimeoutExpired:
            raise Fail("SIGTERM did not end the supervisor")
        check(bystander.poll() is None, "SIGTERM of the session killed an unrelated process of the user")
    finally:
        if sup is not None and sup.poll() is None:
            sup.kill()
        bystander.kill()
        subprocess.run(["pkill", "-f", f"{bin_path} bench daemon"], capture_output=True)


def admin_cli_and_live_logs(t):
    """enable/disable/mask/unmask/edit/tree/cat, and logs -f across rotations."""
    import re as pyre
    spam = 'i=0; while :; do echo line-$i; i=$((i+1)); /bin/busybox sleep 0.02; done'
    units = {
        "web.gran": daemon("web", "boot = false"),
        "db.gran": daemon("db"),
        "app.gran": daemon("app", 'needs = ["db"]\nafter = ["web"]'),
        "chatty.gran": unit("chatty", 'exec = ["/bin/sh", "-c", "%s"]\nlog_max_bytes = 4096\nlog_keep = 2' % spam),
    }
    rfs = Rootfs("admin", CONF, units)
    write(rfs.path("ed-ok.sh"), '#!/bin/sh\nprintf \'restart = "always"\\nenv = { EDITED = "yes" }\\n\' >> "$1"\n', 0o755)
    write(rfs.path("ed-bad.sh"), '#!/bin/sh\nprintf \'restart = "sometimes"\\n\' >> "$1"\n', 0o755)
    m = Machine(rfs)
    rfs.marks(["db", "app"])
    m.wait_state("chatty", ("running",))
    drop = lambda n, f: rfs.path(f"etc/graninit/overrides.d/{n}.d/{f}")

    def guest(*args, env=(), stdin=None, timeout=15):
        cmd = ["nsenter", "--target", str(m.pid1), "--mount", f"--root={rfs.dir}", "--", "/bin/busybox", "env", *env, "/bin/graninit", *args]
        return subprocess.run(cmd, capture_output=True, text=True, input=stdin, timeout=timeout)

    # enable / disable write drop-ins, never the unit file, and tell PID 1.
    check(m.status("web")["state"] == "stopped", "web should not start at boot")
    r = guest("enable", "--now", "web")
    check(r.returncode == 0, f"enable --now: {r.stdout!r} {r.stderr!r}")
    check(open(drop("web", "10-enable.conf")).read().splitlines()[-1] == "boot = true", "enable's drop-in")
    m.wait_state("web", ("running",))
    r = guest("cat", "web")
    check(r.returncode == 0 and "10-enable.conf" in r.stdout and "boot = true" in r.stdout and "# effective" in r.stdout, f"cat: {r.stdout!r}")
    r = guest("disable", "--now", "web")
    check(r.returncode == 0, f"disable --now: {r.stderr!r}")
    m.wait_state("web", ("stopped",))
    check(open(drop("web", "10-enable.conf")).read().splitlines()[-1] == "boot = false", "disable's drop-in")

    # mask: never started, even when asked; unmask undoes it.
    r = guest("mask", "web")
    check(r.returncode == 0 and os.path.islink(rfs.path("etc/graninit/overrides.d/web.mask")), f"mask: {r.stderr!r}")
    st = m.status("web")
    check(st["state"] == "failed" and "masked" in st["last"], f"masked unit: {st}")
    m.ctl("start", "web")
    check(m.status("web")["state"] == "failed", "a masked unit was started")
    check(guest("enable", "web").returncode == 1, "enable of a masked unit")
    check(guest("unmask", "web").returncode == 0, "unmask")
    m.ctl("start", "web")
    m.wait_state("web", ("running",))
    check(guest("mask", "nonesuch").returncode == 1, "mask of an unknown unit")

    # tree: kinds and live states.
    r = guest("tree", "--ascii", "app")
    check(r.returncode == 0 and "[needs] db (running)" in r.stdout and "[after] web" in r.stdout, f"tree: {r.stdout!r}")

    # edit: the editor's result is checked; a broken one is refused, a good one put in place.
    r = guest("edit", "db", env=("EDITOR=/ed-bad.sh",), stdin="n\n")
    check(r.returncode == 1 and not os.path.exists(drop("db", "override.conf")), f"a broken edit was accepted: {r.stdout!r} {r.stderr!r}")
    check("restart" in r.stderr, f"the problem was not shown: {r.stderr!r}")
    r = guest("edit", "db", env=("EDITOR=/ed-ok.sh",), stdin="")
    check(r.returncode == 0, f"edit: {r.stdout!r} {r.stderr!r}")
    check('restart = "always"' in open(drop("db", "override.conf")).read(), "override.conf")
    check(not [f for f in os.listdir(os.path.dirname(drop("db", "x"))) if f.startswith(".")], "temporary files left behind")
    r = guest("cat", "db")
    check('EDITED = "yes"' in r.stdout, f"the edit is not in effect: {r.stdout!r}")

    # logs -f: lines before, during and after rotations, none lost or repeated.
    follower = subprocess.Popen(
        ["nsenter", "--target", str(m.pid1), "--mount", f"--root={rfs.dir}", "--", "/bin/graninit", "logs", "chatty", "-n", "0", "-f"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        time.sleep(7)  # chatty fills 4 KiB in about 2 s: several rotations
    finally:
        follower.terminate()
    out, _ = follower.communicate(timeout=5)
    nums = [int(x) for x in pyre.findall(r"line-(\d+)", out)]
    check(len(nums) > 100, f"too little output: {len(nums)} lines")
    gaps = [(a, b) for a, b in zip(nums, nums[1:]) if b != a + 1]
    check(not gaps, f"lines lost or repeated around: {gaps[:5]}")
    logs = os.listdir(rfs.path("var/log/graninit"))
    check("chatty.log.1" in logs and "chatty.log.2" in logs, f"it never rotated while followed: {sorted(logs)}")


def process_sandboxing(t):
    """no_new_privs, capabilities, private_tmp, protect_system, read_only/read_write paths."""
    def cwd_script(name, where):
        return """
{ echo x > relfile; } 2> /marks/NAME-rel-err; echo $? > /marks/NAME-rel
{ echo x > WHERE/absfile; } 2> /marks/NAME-abs-err; echo $? > /marks/NAME-abs
""".replace("NAME", name).replace("WHERE", where)

    def data_script(name):
        return """
{ echo x > /data/file; } 2> /marks/NAME-top-err; echo $? > /marks/NAME-top
{ echo x > /data/ro/file; } 2> /marks/NAME-ro-err; echo $? > /marks/NAME-ro
{ echo x > /data/ro/sub/file; } 2> /marks/NAME-sub-err; echo $? > /marks/NAME-sub
""".replace("NAME", name)

    def run(label, conf):
        scripts = []

        def probe_script(name, body, script):
            scripts.append((name, script))
            return unit(name, 'exec = ["/bin/sh", "/%s.sh"]\ntype = "oneshot"\nafter = ["prep"]\n%s' % (name, body))

        report = """
/bin/busybox grep -E 'NoNewPrivs|CapBnd|CapAmb|CapEff|CapPrm' /proc/self/status > /marks/NAME-caps
{ echo x > /tmp/private-file; } 2> /marks/NAME-tmp-err; echo $? > /marks/NAME-tmp
{ echo x > /etc/forbidden; } 2> /marks/NAME-etc-err; echo $? > /marks/NAME-etc
echo x > /marks/NAME-rw-ok; echo $? > /marks/NAME-rw
{ echo x > /sub/file; } 2> /marks/NAME-sub-err; echo $? > /marks/NAME-sub
{ echo x > /ro/file; } 2> /marks/NAME-ro-err; echo $? > /marks/NAME-ro
{ echo x > /root/file; } 2> /marks/NAME-root-err; echo $? > /marks/NAME-root
"""
        units = {
            "prep.gran": unit("prep", 'exec = ["/bin/sh", "/prep.sh"]\ntype = "oneshot"'),
            "strict.gran": probe_script("strict", 'protect_system = "strict"\nprivate_tmp = true\nread_write_paths = ["/marks"]\ncap_bounding = []\n', report.replace("NAME", "strict")),
            "holes.gran": probe_script("holes", 'protect_system = "strict"\nread_write_paths = ["/marks", "/sub"]\nread_only_paths = ["/ro"]\n', report.replace("NAME", "holes")),
            "full.gran": probe_script("full", 'protect_system = "full"\n', report.replace("NAME", "full")),
            "plain.gran": probe_script("plain", "", report.replace("NAME", "plain")),
            **({"caps.gran": probe_script("caps", 'user = "svc"\ncap_bounding = ["CAP_NET_BIND_SERVICE"]\ncap_ambient = ["CAP_NET_BIND_SERVICE"]\n', report.replace("NAME", "caps"))} if real_root() else {}),
            "nnp.gran": probe_script("nnp", "no_new_privs = true\n", report.replace("NAME", "nnp")),
            # H1: the working directory is entered after the mounts, so a relative
            # path from it meets the read-only bind mounts, not what is below them.
            "cwdfull.gran": probe_script("cwdfull", 'protect_system = "full"\nchdir = "/etc"\n', cwd_script("cwdfull", "/etc")),
            "cwdro.gran": probe_script("cwdro", 'read_only_paths = ["/ro"]\nchdir = "/ro"\n', cwd_script("cwdro", "/ro")),
            "cwdstrict.gran": probe_script("cwdstrict", 'protect_system = "strict"\nread_write_paths = ["/marks"]\nchdir = "/usr"\n', cwd_script("cwdstrict", "/usr")),
            # M3: a mount that was read-only before the sandbox stays so in a hole
            # around it, and in a hole made in it.
            "datarw.gran": probe_script("datarw", 'protect_system = "strict"\nread_write_paths = ["/marks", "/data"]\n', data_script("datarw")),
            "dataro.gran": probe_script("dataro", 'protect_system = "strict"\nread_write_paths = ["/marks", "/data/ro"]\n', data_script("dataro")),
            "datasub.gran": probe_script("datasub", 'protect_system = "strict"\nread_write_paths = ["/marks", "/data/ro/sub"]\n', data_script("datasub")),
        }
        # H2: a symbolic link anywhere in a configured path (/lnk -> etc) fails the
        # unit before it runs, instead of aiming the bind mount.
        refused = {
            "lnkrw": 'protect_system = "strict"\nread_write_paths = ["/marks", "/lnk"]\n',
            "lnkro": 'read_only_paths = ["/lnk"]\n',
            "lnkmid": 'read_only_paths = ["/lnk/inner"]\n',
            "lnkmidrw": 'protect_system = "strict"\nread_write_paths = ["/marks", "/lnk/inner"]\n',
            "lnklast": 'protect_system = "strict"\nread_write_paths = ["/marks", "/etc/lastlink"]\n',
        }
        for name, body in refused.items():
            units[name + ".gran"] = probe_script(name, body, "echo ran > /marks/%s-ran; { echo x > /etc/%s-file; } 2> /marks/%s-etc-err; echo $? > /marks/%s-etc" % (name, name, name, name))
        rfs = Rootfs("sandbox-" + label, conf, units)
        for d in ("sub", "ro", "data", "usr", "etc/inner"):
            os.makedirs(rfs.path(d), exist_ok=True)
        os.symlink("etc", rfs.path("lnk"))
        os.symlink("../ro", rfs.path("etc/lastlink"))
        write(rfs.path("prep.sh"), """#!/bin/sh
set -e
/bin/busybox mount -t tmpfs tmpfs /sub
/bin/busybox mount -t tmpfs tmpfs /data
/bin/busybox mkdir /data/ro
/bin/busybox mount -t tmpfs tmpfs /data/ro
/bin/busybox mkdir /data/ro/sub
# Read-only as a mount, not as a file system: only this flag can be undone from below.
/bin/busybox mount --bind /data/ro /data/ro
/bin/busybox mount -o remount,bind,ro /data/ro
""", 0o755)
        for name, script in scripts:
            write(rfs.path(name + ".sh"), "#!/bin/sh\n" + script.strip("\n") + "\n", 0o755)
        m = Machine(rfs)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and m.ctl("ping").returncode != 0:
            time.sleep(0.02)
        done = ["strict", "holes", "full", "plain", "nnp", "cwdfull", "cwdro", "cwdstrict", "datarw", "dataro", "datasub"] + (["caps"] if real_root() else [])
        for n in done + list(refused):
            m.wait_state(n, ("done", "failed"), timeout=10)
        for n in done:
            check(m.status(n)["state"] == "done", f"{label}: {n}: {m.status(n)}")
        text = lambda f: open(rfs.mark(f)).read()
        code = lambda f: int(text(f).strip())

        def caps(n):
            return dict((l.split(":")[0], l.split(":")[1].strip()) for l in text(n + "-caps").splitlines())

        # An unsandboxed unit is unaffected.
        c = caps("plain")
        check(c["NoNewPrivs"] == "0" and c["CapBnd"].endswith("ffffffff") and code("plain-etc") == 0 and code("plain-tmp") == 0, f"{label}: plain: {c}")
        check(os.path.exists(rfs.path("tmp/private-file")), f"{label}: plain /tmp is the real one")
        os.unlink(rfs.path("tmp/private-file"))
        check(code("plain-ro") == 0 and code("plain-sub") == 0, f"{label}: plain /ro, /sub")
        # strict + private_tmp + no capabilities.
        c = caps("strict")
        check(c["NoNewPrivs"] == "1" and c["CapBnd"] == "0000000000000000", f"{label}: strict caps {c}")
        check(code("strict-etc") != 0 and "Read-only" in text("strict-etc-err"), f"{label}: /etc writable in strict: {text('strict-etc-err')!r}")
        check(code("strict-rw") == 0, f"{label}: /marks (read_write_paths) not writable")
        check(code("strict-sub") != 0, f"{label}: a submount (/sub) stayed writable under strict")
        check(code("strict-ro") != 0 and code("strict-root") != 0, f"{label}: / writable in strict")
        check(code("strict-tmp") == 0 and not os.path.exists(rfs.path("tmp/private-file")), f"{label}: private_tmp: the file reached the real /tmp or /tmp is read-only")
        # Holes: /sub writable again, /ro read-only by itself.
        check(code("holes-sub") == 0 and code("holes-rw") == 0, f"{label}: holes: /sub {text('holes-sub')} /marks {text('holes-rw')}")
        check(code("holes-ro") != 0, f"{label}: read_only_paths")
        # protect_system = full: /etc read-only, the rest as before.
        check(code("full-etc") != 0 and code("full-root") == 0 and code("full-sub") == 0, f"{label}: full")
        # Capabilities: only CAP_NET_BIND_SERVICE (bit 10), as ambient too.
        if real_root():
            c = caps("caps")
            check(c["CapBnd"] == "0000000000000400" and c["CapAmb"] == "0000000000000400" and c["CapEff"] == "0000000000000400", f"{label}: caps {c}")
        check(caps("nnp")["NoNewPrivs"] == "1", f"{label}: no_new_privs")
        # H1: relative and absolute writes from the working directory meet the same read-only mount.
        for n in ("cwdfull", "cwdro", "cwdstrict"):
            check(code(n + "-abs") != 0, f"{label}: {n}: an absolute path is writable")
            check(code(n + "-rel") != 0, f"{label}: {n}: a path relative to the working directory wrote through the read-only mount")
        for leaked in ("etc/relfile", "ro/relfile", "usr/relfile", "etc/absfile", "ro/absfile"):
            check(not os.path.exists(rfs.path(leaked)), f"{label}: {leaked} was written")
        # H2: the unit is refused, never started, and nothing was made writable or read-only through the link.
        for n in refused:
            st = m.status(n)
            check(st["state"] == "failed" and "sandbox" in st["last"], f"{label}: {n} through a symlink: {st}")
            check(not os.path.exists(rfs.mark(n + "-ran")), f"{label}: {n} ran in a sandbox that was aimed through a symlink")
            check(not os.path.exists(rfs.path(f"etc/{n}-file")), f"{label}: {n} wrote /etc/{n}-file")
        # M3: what was read-only before stays read-only.
        check(code("datarw-top") == 0, f"{label}: /data (a hole) is not writable")
        check(code("datarw-ro") != 0, f"{label}: a read-only mount inside a hole was made writable")
        check(code("dataro-ro") != 0, f"{label}: a hole in a read-only mount made it writable")
        check(code("datasub-sub") != 0 and code("datasub-ro") != 0, f"{label}: a hole at a directory of a read-only mount made it writable (sub {text('datasub-sub')} mount {text('datasub-ro')})")
        check(not os.path.exists(rfs.path("data/file")) and not os.path.exists(rfs.path("data/ro/file")) and not os.path.exists(rfs.path("data/ro/sub/file")), f"{label}: files in /data")
        s = m.stats()
        check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"{label}: PID 1 allocated for sandboxing: {s}")
        m.stop()

    run("setattr", CONF)
    run("mountinfo", CONF.replace("debug = true", "debug = true\nsandbox_mount_setattr = false"))
    run("walk", CONF.replace("debug = true", "debug = true\nsandbox_openat2 = false"))


def watchdog_restart(t):
    """watchdog_ms: WATCHDOG_USEC/WATCHDOG_PID, WATCHDOG=1 keeps a unit, silence or =trigger restarts it."""
    notify = '/bin/graninit bench sdnotify \\"$NOTIFY_SOCKET\\"'
    units = {
        # Pets twice, then goes silent.
        "quiet.gran": unit("quiet", 'exec = ["/bin/sh", "-c", "echo \\"$WATCHDOG_USEC $WATCHDOG_PID $$\\" >> /marks/quiet-env; %s WATCHDOG=1; /bin/busybox sleep 0.15; %s WATCHDOG=1; exec /bin/busybox sleep 300"]\nwatchdog_ms = 400\nrestart = "always"' % (notify, notify)),
        # Keeps petting: never restarted.
        "pets.gran": unit("pets", 'exec = ["/bin/sh", "-c", "echo up >> /marks/pets-up; while :; do %s WATCHDOG=1; /bin/busybox sleep 0.1; done"]\nwatchdog_ms = 400\nrestart = "always"' % notify),
        # Asks for it.
        "trigger.gran": unit("trigger", 'exec = ["/bin/sh", "-c", "echo up >> /marks/trigger-up; %s WATCHDOG=trigger; exec /bin/busybox sleep 300"]\nwatchdog_ms = 60000\nrestart = "always"' % notify),
        # A watchdog on a unit that must stay down once it is stopped.
        "never.gran": unit("never", 'exec = ["/bin/sh", "-c", "echo up >> /marks/never-up; exec /bin/busybox sleep 300"]\nwatchdog_ms = 300\nrestart = "never"'),
    }
    rfs = Rootfs("watchdog", CONF, units)
    m = Machine(rfs)
    rfs.marks(["quiet-env", "pets-up", "trigger-up", "never-up"])
    deadline = time.monotonic() + 8
    count = lambda f: len(open(rfs.mark(f)).read().split("\n")) - 1 if os.path.exists(rfs.mark(f)) else 0
    while time.monotonic() < deadline and not (count("quiet-env") >= 2 and count("trigger-up") >= 2):
        time.sleep(0.05)
    env = open(rfs.mark("quiet-env")).read().splitlines()
    usec, wpid, shell = env[0].split()
    check(usec == "400000" and wpid == shell, f"WATCHDOG_USEC / WATCHDOG_PID: {env}")
    check(count("quiet-env") >= 2, "a silent unit was not restarted")
    check(m.status("quiet")["restarts"] >= 1, f"restarts not counted: {m.status('quiet')}")
    check(count("trigger-up") >= 2, "WATCHDOG=trigger did not restart")
    # pets keeps running: one start, and still up after everything above.
    check(count("pets-up") == 1 and m.status("pets")["restarts"] == 0, f"a unit that pets was restarted: {count('pets-up')} {m.status('pets')}")
    check(m.status("pets")["state"] == "running", "pets")
    # restart = "never": stopped for good, not started again.
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and m.status("never")["state"] == "running":
        time.sleep(0.05)
    time.sleep(0.5)
    check(m.status("never")["state"] in ("stopped", "failed") and count("never-up") == 1, f"never: {m.status('never')} starts={count('never-up')}")
    log = open(rfs.path("var/log/graninit/graninit.log")).read()
    check("quiet: watchdog timeout (400 ms); restarting" in log, f"no log line: {log[-600:]}")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated for the watchdog: {s}")


def tzif_and_persistent_timer(t):
    """persistent = true: missed cron runs happen at boot, stamps are atomic and symlink-safe; local time zone parses."""
    sched = lambda n, extra="": unit(n, f'exec = ["/bin/graninit", "bench", "oneshot", "{n}", "/marks"]\ntype = "oneshot"\ncron = "0 3 * * *"\n{extra}')
    units = {
        "missed.gran": sched("missed", "persistent = true"),
        "fresh.gran": sched("fresh", "persistent = true"),
        "future.gran": sched("future", "persistent = true"),
        "nostamp.gran": sched("nostamp", "persistent = true"),
        "plain.gran": sched("plain"),
        "utc.gran": sched("utc", 'timezone = "utc"'),
        "hold.gran": daemon("hold"),
    }
    rfs = Rootfs("persistent", CONF, units)
    zone = next((z for z in ("/usr/share/zoneinfo/America/New_York", "/usr/share/zoneinfo/Europe/Berlin") if os.path.exists(z)), None)
    if zone:
        shutil.copy(zone, rfs.path("etc/localtime"))
    stamps = rfs.path("var/lib/graninit/timers")
    os.makedirs(stamps)
    now = int(time.time())
    for name, value in (("missed", 1_700_000_000), ("fresh", now - 60), ("future", now + 10_000_000)):
        write(os.path.join(stamps, name), f"{value}\n")
    m = Machine(rfs)
    rfs.marks(["missed", "hold"])
    time.sleep(0.4)
    for n in ("fresh", "future", "nostamp", "plain", "utc"):
        check(not os.path.exists(rfs.mark(n)), f"{n} ran: nothing was missed")
    stamp = int(open(os.path.join(stamps, "missed")).read())
    check(abs(stamp - int(time.time())) < 30, f"the stamp of the run just made: {stamp}")
    check(int(open(os.path.join(stamps, "fresh")).read()) == now - 60, "a stamp of a job that did not run was rewritten")
    leftovers = [f for f in os.listdir(stamps) if f.startswith(".")]
    check(not leftovers and oct(os.stat(os.path.join(stamps, "missed")).st_mode & 0o777) == "0o644", f"stamp files: {os.listdir(stamps)}")
    check(m.status("missed")["state"] in ("scheduled", "done"), f"missed: {m.status('missed')}")
    log = open(rfs.path("var/log/graninit/graninit.log")).read()
    check("a scheduled run was missed" in log and "missed:" in log, f"no catch-up in the log: {log[-500:]}")
    check("cannot" not in log, f"errors at boot: {log}")
    s = m.stats()
    check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated for timers: {s}")
    m.stop()

    # The stamp says it just ran: a second boot does not run it again.
    os.unlink(rfs.mark("missed"))
    m = Machine(rfs)
    rfs.marks(["hold"])
    time.sleep(0.5)
    check(not os.path.exists(rfs.mark("missed")), "a run that was made was made again")
    m.stop()

    # A symlink where the stamp directory should be is not followed.
    victim = os.path.join(WORK, "persistent-victim")
    os.makedirs(victim, exist_ok=True)
    shutil.rmtree(stamps)
    os.symlink(victim, stamps)
    os.unlink(rfs.mark("hold"))
    m = Machine(rfs)
    rfs.marks(["hold"])
    time.sleep(0.4)
    check(os.listdir(victim) == [], f"something was written through a symlink: {os.listdir(victim)}")
    check("persistent timers" in open(rfs.path("var/log/graninit/graninit.log")).read(), "the refused directory was not reported")


def wait_ctl(m, timeout=5.0):
    deadline = time.monotonic() + timeout
    p = m.rfs.path("run/graninit/control")
    while time.monotonic() < deadline:
        if os.path.exists(p):
            return
        if m.dead():
            raise Fail(f"PID 1 exited early: {m.collect_stderr()}")
        time.sleep(0.01)
    raise Fail("control socket never appeared")


def forking_pidfile_and_spoof_guard(_t):
    """Type=forking adopts PIDFile and MAINPID inside its cgroup, and rejects spoofed PIDs outside."""
    rfs = Rootfs(
        "m2-forking",
        CONF,
        {
            "10-forking.gran": """[f1]
exec = ["/bin/fork-pidfile"]
ready = "forking"
pid_file = "/run/f1.pid"
ready_timeout_ms = 2000

[spoof]
exec = ["/bin/fork-spoof"]
ready = "forking"
pid_file = "/run/spoof.pid"
ready_timeout_ms = 300
""",
        },
    )
    write(
        rfs.path("bin/fork-pidfile"),
        "#!/bin/sh\n/bin/busybox sleep 30 &\nchild=$!\necho \"$child\" > /run/f1.pid\nexit 0\n",
        0o755,
    )
    write(
        rfs.path("bin/fork-spoof"),
        "#!/bin/sh\necho 2 > /run/spoof.pid\nexit 0\n",
        0o755,
    )
    m = Machine(rfs, cgroup=True)
    try:
        wait_ctl(m)
        st = m.wait_state("f1", ("running",), timeout=4.0)
        pidfile_val = int(open(rfs.path("run/f1.pid")).read().strip())
        check(st["pid"] > 1, f"f1 should adopt child pid, got {st}")
        sp = m.wait_state("spoof", ("failed",), timeout=3.0)
        check(sp["pid"] == 0, f"spoof must not adopt an outside-cgroup pid: {sp}")
        log = open(rfs.path("var/log/graninit/graninit.log")).read()
        check("outside unit cgroup" in log, f"expected outside-cgroup rejection in log: {log}")
        check(m.ctl("stop", "f1").returncode == 0, "stop f1 failed")
        m.wait_state("f1", ("stopped",), timeout=3.0)
        s = m.stats()
        check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"forking allocated post-boot: {s}")
        check(pidfile_val > 1, "sanity")
    finally:
        m.stop()


def dbus_ready_and_bridge_flow(_t):
    """ready = 'dbus' holds Starting until privileged bus-ready <unit>, then wakes dependents."""
    rfs = Rootfs(
        "m2-dbus-ready",
        CONF,
        {
            "10-dbus.gran": """[bussvc]
exec = ["/bin/busybox", "sleep", "30"]
ready = "dbus"
bus_name = "org.example.Svc"
ready_timeout_ms = 10000

[busdep]
needs = ["bussvc"]
exec = ["/bin/hold-dep"]
""",
        },
    )
    write(
        rfs.path("bin/hold-dep"),
        "#!/bin/sh\n: > /marks/dep_ran\nexec /bin/busybox sleep 30\n",
        0o755,
    )
    m = Machine(rfs)
    try:
        wait_ctl(m)
        st = m.wait_state("bussvc", ("starting",), timeout=3.0)
        check(st["pid"] > 1, f"bussvc not spawned: {st}")
        time.sleep(0.15)
        check(not os.path.exists(rfs.mark("dep_ran")), "dependent ran before bus-ready")
        bn = m.ctl("bus-names")
        check(bn.returncode == 0 and "bussvc\torg.example.Svc" in bn.stdout, f"unexpected bus-names: {bn.stdout!r}")
        unpriv = m.ctl("bus-ready", "bussvc", as_user=1000)
        check(unpriv.returncode != 0, "unprivileged bus-ready must be rejected")
        br = m.ctl("bus-ready", "bussvc")
        check(br.returncode == 0, f"bus-ready failed: {br.stderr}")
        m.wait_state("bussvc", ("running",), timeout=2.0)
        rfs.marks(["dep_ran"], timeout=3.0)
        s = m.stats()
        check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"bus-ready allocated post-boot: {s}")
    finally:
        m.stop()


def dynamic_user_and_plus_root_hook(_t):
    """DynamicUser allocates 61184..=65519, chowns create_dirs with custom mode, and '+' hooks run as UID 0."""
    rfs = Rootfs(
        "m2-dyn-user",
        CONF,
        {
            "10-dyn.gran": """[dynsvc]
dynamic_user = true
create_dirs = ["/run/dyn", { path = "/var/lib/dyn", mode = "0750" }]
exec_pre = [["+/bin/pre-uid"]]
exec = ["/bin/main-uid"]
""",
        },
    )
    write(rfs.path("bin/pre-uid"), "#!/bin/sh\n/bin/busybox id -u > /marks/pre_uid\n", 0o755)
    write(
        rfs.path("bin/main-uid"),
        "#!/bin/sh\n/bin/busybox id -u > /marks/main_uid\nexec /bin/busybox sleep 30\n",
        0o755,
    )
    m = Machine(rfs)
    try:
        wait_ctl(m)
        m.wait_state("dynsvc", ("running",), timeout=3.0)
        rfs.marks(["pre_uid", "main_uid"], timeout=3.0)
        pre_uid = int(rfs.mark_text("pre_uid").strip())
        main_uid = int(rfs.mark_text("main_uid").strip())
        check(pre_uid == 0, f"'+' exec_pre should run as uid 0, got {pre_uid}")
        check(61184 <= main_uid <= 65519, f"dynamic_user UID out of range: {main_uid}")
        st_var = os.stat(rfs.path("var/lib/dyn"))
        check(st_var.st_uid == main_uid, f"/var/lib/dyn uid={st_var.st_uid} want {main_uid}")
        check((st_var.st_mode & 0o777) == 0o750, f"/var/lib/dyn mode={oct(st_var.st_mode & 0o777)} want 0o750")
    finally:
        m.stop()


def syslogd_dev_log_capture(_t):
    """Cold socket-activated syslogd captures /dev/log RFC3164 datagrams with zero PID 1 allocations."""
    rfs = Rootfs(
        "m2-syslogd",
        CONF,
        {
            "10-syslog.gran": """[syslogd]
exec = ["/bin/graninit", "syslogd", "--log-dir", "/var/log/syslogtest", "--max-bytes", "8192", "--keep", "2"]
ready = "notify"
sockets = [{ listen = "unixgram:/run/test-dev-log", mode = "0666", name = "syslog" }]
""",
        },
    )
    m = Machine(rfs)
    try:
        wait_ctl(m)
        m.wait_state("syslogd", ("listening",), timeout=3.0)
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        try:
            sock.sendto(b"<30>app[9]: hello from m2 syslogd\n", rfs.path("run/test-dev-log"))
            sock.sendto(
                "PRIORITY=6\nSYSLOG_IDENTIFIER=utftag\nMESSAGE=h\u00e9llo utf8\n".encode("utf-8"),
                rfs.path("run/test-dev-log"),
            )
        finally:
            sock.close()
        m.wait_state("syslogd", ("running",), timeout=3.0)
        log_path = rfs.path("var/log/syslogtest/syslog.log")
        deadline = time.monotonic() + 3.0
        content = ""
        while time.monotonic() < deadline:
            if os.path.exists(log_path):
                content = open(log_path, encoding="utf-8").read()
                if "hello from m2 syslogd" in content and "<6> utftag: h\u00e9llo utf8" in content:
                    break
            time.sleep(0.02)
        check("hello from m2 syslogd" in content, f"syslog message missing: {content!r}")
        check("<6> utftag: h\u00e9llo utf8" in content, f"syslog utf8 failed: {content!r}")
        s = m.stats()
        check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"syslogd allocated post-boot: {s}")
    finally:
        m.stop()


def user_mode_percent_t_socket(t):
    """User mode expands %t in sockets/create_dirs and exports default DBUS_SESSION_BUS_ADDRESS."""
    import stat as pystat
    is_root = os.geteuid() == 0
    if is_root and not real_root():
        t.info("skipped: switching users needs root of the initial user namespace")
        return
    base = os.path.join(WORK, "user_pct_t")
    shutil.rmtree(base, ignore_errors=True)
    runtime, conf, state, marks = (os.path.join(base, d) for d in ("run", "config", "state", "marks"))
    uid = 1000 if is_root else os.geteuid()
    gid = 1000 if is_root else os.getegid()
    for d in (runtime, conf, state, marks, f"{conf}/graninit/services.d"):
        os.makedirs(d, exist_ok=True)
        if is_root:
            os.chown(d, uid, gid)
    os.chmod(base, 0o755)
    os.chmod(runtime, 0o700)
    if is_root:
        os.chown(f"{conf}/graninit", uid, gid)
    bb = BUSYBOX
    sh = BUSYBOX
    write(f"{conf}/graninit/graninit.conf", "[graninit]\n")
    write(
        f"{conf}/graninit/services.d/10-sock.gran",
        f'[socks]\nexec = ["{sh}", "sh", "-c", "printf \'%s\' \\"$DBUS_SESSION_BUS_ADDRESS\\" > {marks}/dbus_addr; exec {bb} sleep 30"]\n'
        'create_dirs = ["%t/appdir"]\n'
        'sockets = [{ listen = "unix:%t/app.sock", mode = "0600", name = "app" }]\n',
    )
    if is_root:
        os.chown(f"{conf}/graninit/graninit.conf", uid, gid)
        os.chown(f"{conf}/graninit/services.d/10-sock.gran", uid, gid)

    env = {
        "HOME": base,
        "USER": "u1000",
        "XDG_RUNTIME_DIR": runtime,
        "XDG_CONFIG_HOME": conf,
        "XDG_STATE_HOME": state,
        "PATH": "/bin:/usr/bin",
    }
    prefix = ["setpriv", f"--reuid={uid}", f"--regid={gid}", "--clear-groups", "env", "-i"] if is_root else ["env", "-i"]
    bin_path = BIN
    sup = subprocess.Popen(
        prefix + [f"{k}={v}" for k, v in env.items()] + [bin_path, "--user"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    try:
        sock_path = f"{runtime}/app.sock"
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not os.path.exists(sock_path):
            if sup.poll() is not None:
                raise Fail(f"user supervisor exited early: {sup.stderr.read().decode()}")
            time.sleep(0.02)
        check(os.path.exists(sock_path) and pystat.S_ISSOCK(os.lstat(sock_path).st_mode), f"missing %t socket: {sock_path}")

        c = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        c.connect(sock_path)
        c.close()

        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not os.path.exists(f"{marks}/dbus_addr"):
            time.sleep(0.02)
        check(os.path.exists(f"{marks}/dbus_addr"), "socket activation did not spawn user unit")
        check(os.path.isdir(f"{runtime}/appdir"), f"missing %t/appdir in {runtime}")
        got_dbus = open(f"{marks}/dbus_addr").read().strip()
        check(got_dbus == f"unix:path={runtime}/bus", f"unexpected DBUS_SESSION_BUS_ADDRESS: {got_dbus!r}")

        ex = subprocess.run(
            prefix + [f"{k}={v}" for k, v in env.items()] + [bin_path, "--user", "exit"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        check(ex.returncode == 0, f"user exit failed: {ex.stderr}")
        sup.wait(timeout=5)
        check(sup.returncode == 0, f"user supervisor rc={sup.returncode}")
    finally:
        if sup.poll() is None:
            sup.kill()
            sup.wait()


def logind_session_and_user_lifecycle(_t):
    """Cold graninit logind owns org.freedesktop.login1, writes /run/systemd, guards TakeDevice, and dispatches PowerOff."""
    import array
    import selectors
    import struct
    import threading

    base = os.path.join(WORK, "logind_m3")
    shutil.rmtree(base, ignore_errors=True)
    os.makedirs(base, exist_ok=True)
    bus_sock = f"{base}/system_bus.sock"
    ctl_sock = f"{base}/ctl.sock"
    state_root = f"{base}/run-systemd"
    rt_root = f"{base}/run-user"

    def align8(n):
        return (n + 7) & ~7

    def dbus_str(s):
        b = s.encode()
        return struct.pack("<I", len(b)) + b + b"\x00"

    def dbus_variant_u32(v):
        return b"\x01u\x00" + struct.pack("<I", v)

    def dbus_variant_str(s):
        return b"\x01s\x00" + dbus_str(s)

    def dbus_variant_sig(s):
        b = s.encode()
        return b"\x01g\x00" + bytes([len(b)]) + b + b"\x00"

    def encode_msg(mtype, serial, dest=None, path=None, iface=None, member=None, sender=None, reply_serial=None, sig="", body=b""):
        hdr = bytearray()
        def field(code, val):
            while len(hdr) % 8:
                hdr.append(0)
            hdr.append(code)
            hdr.extend(val)
        if path is not None:
            field(1, b"\x01o\x00" + dbus_str(path))
        if iface is not None:
            field(2, dbus_variant_str(iface))
        if member is not None:
            field(3, dbus_variant_str(member))
        if reply_serial is not None:
            field(5, dbus_variant_u32(reply_serial))
        if dest is not None:
            field(6, dbus_variant_str(dest))
        if sender is not None:
            field(7, dbus_variant_str(sender))
        if sig:
            field(8, dbus_variant_sig(sig))
        hdr_arr = struct.pack("<I", len(hdr)) + bytes(hdr)
        out = struct.pack("<BBBBII", ord("l"), mtype, 0, 1, len(body), serial) + hdr_arr
        while len(out) % 8:
            out += b"\x00"
        return out + body

    def parse_msg_hdr(raw):
        body_len, serial, arr_len = struct.unpack_from("<III", raw, 4)
        total = align8(16 + arr_len) + body_len
        if len(raw) < total:
            return None
        pkt = raw[:total]
        off = 16
        arr_end = 16 + arr_len
        fields = {}
        while off < arr_end:
            off = align8(off)
            if off >= arr_end:
                break
            code = pkt[off]
            off += 1
            slen = pkt[off]
            vsig = pkt[off + 1 : off + 1 + slen].decode()
            off += 1 + slen + 1
            if vsig in ("s", "o"):
                while off % 4:
                    off += 1
                l = struct.unpack_from("<I", pkt, off)[0]
                fields[code] = pkt[off + 4 : off + 4 + l].decode()
                off += 4 + l + 1
            elif vsig == "u":
                while off % 4:
                    off += 1
                fields[code] = struct.unpack_from("<I", pkt, off)[0]
                off += 4
            elif vsig == "g":
                l = pkt[off]
                fields[code] = pkt[off + 1 : off + 1 + l].decode()
                off += 1 + l + 1
        body = pkt[align8(arr_end) :]
        return pkt[1], serial, fields, body, total

    # Minimal D-Bus router + control socket server.
    bus_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    bus_srv.bind(bus_sock)
    bus_srv.listen(8)
    ctl_srv = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    ctl_srv.bind(ctl_sock)
    ctl_srv.listen(4)
    ctl_cmds = []
    stop_flag = threading.Event()
    owners = {}
    peers = {}
    peer_seq = [0]
    bserial = [1]

    def send_with_fds(sock, data, fds):
        cmsg = []
        if fds:
            cmsg = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))]
        sock.sendmsg([data], cmsg)

    def router_loop():
        sel = selectors.DefaultSelector()
        sel.register(bus_srv, selectors.EVENT_READ, "bus_srv")
        sel.register(ctl_srv, selectors.EVENT_READ, "ctl_srv")
        while not stop_flag.is_set():
            for key, _ in sel.select(timeout=0.05):
                if key.data == "bus_srv":
                    c, _ = bus_srv.accept()
                    peer_seq[0] += 1
                    peers[c] = {"name": f":1.{peer_seq[0]}", "authed": False, "buf": bytearray(), "fds": []}
                    sel.register(c, selectors.EVENT_READ, c)
                elif key.data == "ctl_srv":
                    c, _ = ctl_srv.accept()
                    cmd = c.recv(4096).decode(errors="ignore").strip()
                    ctl_cmds.append(cmd)
                    c.sendall(b"ok\n")
                    c.close()
                else:
                    c = key.data
                    st = peers.get(c)
                    if not st:
                        continue
                    data, ancdata, _, _ = c.recvmsg(65536, socket.CMSG_SPACE(16 * 4))
                    for c_lvl, c_typ, c_data in ancdata:
                        if c_lvl == socket.SOL_SOCKET and c_typ == socket.SCM_RIGHTS:
                            arr = array.array("i")
                            arr.frombytes(c_data[: len(c_data) - (len(c_data) % arr.itemsize)])
                            st["fds"].extend(arr)
                    if not data:
                        sel.unregister(c)
                        peers.pop(c, None)
                        c.close()
                        continue
                    st["buf"].extend(data)
                    if not st["authed"]:
                        while b"\r\n" in st["buf"]:
                            idx = st["buf"].index(b"\r\n")
                            line = bytes(st["buf"][:idx]).lstrip(b"\x00")
                            del st["buf"][: idx + 2]
                            if line.startswith(b"AUTH"):
                                c.sendall(b"OK 0123456789abcdef0123456789abcdef\r\n")
                            elif line == b"NEGOTIATE_UNIX_FD":
                                c.sendall(b"AGREE_UNIX_FD\r\n")
                            elif line == b"BEGIN":
                                st["authed"] = True
                                break
                    if st["authed"]:
                        while len(st["buf"]) >= 16:
                            parsed = parse_msg_hdr(bytes(st["buf"]))
                            if not parsed:
                                break
                            mtype, mser, fields, mbody, consumed = parsed
                            raw_pkt = bytes(st["buf"][:consumed])
                            del st["buf"][:consumed]
                            n_fds = fields.get(9, 0)
                            mfds = st["fds"][:n_fds]
                            del st["fds"][:n_fds]
                            dest = fields.get(6, "")
                            iface = fields.get(2, "")
                            member = fields.get(3, "")
                            if dest == "org.freedesktop.DBus":
                                bserial[0] += 1
                                rs = bserial[0]
                                if member == "Hello":
                                    rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser, sig="s", body=dbus_str(st["name"]))
                                elif member == "RequestName":
                                    l = struct.unpack_from("<I", mbody, 0)[0]
                                    wname = mbody[4 : 4 + l].decode()
                                    owners[wname] = c
                                    rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser, sig="u", body=struct.pack("<I", 1))
                                elif member == "GetConnectionUnixUser":
                                    rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser, sig="u", body=struct.pack("<I", 0))
                                elif member == "GetConnectionUnixProcessID":
                                    rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser, sig="u", body=struct.pack("<I", os.getpid()))
                                else:
                                    rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser)
                                c.sendall(rep)
                            else:
                                target = owners.get(dest) or next((s for s, ps in peers.items() if ps["name"] == dest), None)
                                if target:
                                    # Inject actual sender (:1.x) if absent by re-encoding header cleanly.
                                    b_msg = encode_msg(
                                        mtype,
                                        mser,
                                        dest=dest or None,
                                        path=fields.get(1),
                                        iface=iface or None,
                                        member=member or None,
                                        sender=st["name"],
                                        reply_serial=fields.get(5),
                                        sig=fields.get(8, ""),
                                        body=mbody,
                                    )
                                    # Preserve unix_fds header field when passing fds.
                                    if mfds:
                                        hdr = bytearray()
                                        def add_f(code, val):
                                            while len(hdr) % 8:
                                                hdr.append(0)
                                            hdr.append(code)
                                            hdr.extend(val)
                                        for code, vsig, val in [
                                            (1, b"\x01o\x00" + dbus_str(fields.get(1, "")), fields.get(1)),
                                            (2, dbus_variant_str(iface), iface),
                                            (3, dbus_variant_str(member), member),
                                            (5, dbus_variant_u32(fields.get(5, 0)), fields.get(5)),
                                            (6, dbus_variant_str(dest), dest),
                                            (7, dbus_variant_str(st["name"]), st["name"]),
                                            (8, dbus_variant_sig(fields.get(8, "")), fields.get(8)),
                                            (9, dbus_variant_u32(len(mfds)), len(mfds)),
                                        ]:
                                            if val is not None and val != "":
                                                add_f(code, vsig)
                                        hdr_arr = struct.pack("<I", len(hdr)) + bytes(hdr)
                                        b_msg = struct.pack("<BBBBII", ord("l"), mtype, 0, 1, len(mbody), mser) + hdr_arr
                                        while len(b_msg) % 8:
                                            b_msg += b"\x00"
                                        b_msg += mbody
                                    send_with_fds(target, b_msg, mfds)
                                    for fd in mfds:
                                        os.close(fd)
                                else:
                                    for fd in mfds:
                                        os.close(fd)
        sel.close()

    thr = threading.Thread(target=router_loop, daemon=True)
    thr.start()
    logind_proc = subprocess.Popen(
        [
            BIN,
            "logind",
            f"--bus=unix:path={bus_sock}",
            f"--ctl={ctl_sock}",
            f"--state-root={state_root}",
            f"--runtime-root={rt_root}",
            "--no-user-mgr",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not os.path.exists(f"{state_root}/seats/seat0"):
            if logind_proc.poll() is not None:
                raise Fail(f"logind exited early: {logind_proc.stderr.read().decode()}")
            time.sleep(0.02)
        check(os.path.exists(f"{state_root}/seats/seat0"), "logind did not write initial seat0 state")

        cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        cli.connect(bus_sock)
        cli.sendall(b"\x00AUTH EXTERNAL 30\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n")
        auth_buf = b""
        while auth_buf.count(b"\r\n") < 2:
            auth_buf += cli.recv(4096)
        check(b"AGREE_UNIX_FD" in auth_buf, f"unix fd neg failed: {auth_buf!r}")

        cbuf = bytearray()
        cfds = []
        cserial = [1]

        def call_dbus(dest, path, iface, member, sig="", body=b""):
            cserial[0] += 1
            ser = cserial[0]
            cli.sendall(encode_msg(1, ser, dest=dest, path=path, iface=iface, member=member, sig=sig, body=body))
            while True:
                while len(cbuf) >= 16:
                    p = parse_msg_hdr(bytes(cbuf))
                    if p:
                        mtype, _, fields, rbody, cons = p
                        del cbuf[:cons]
                        if mtype in (2, 3) and fields.get(5) == ser:
                            return mtype, fields, rbody
                    else:
                        break
                d, anc, _, _ = cli.recvmsg(65536, socket.CMSG_SPACE(16 * 4))
                for c_lvl, c_typ, c_data in anc:
                    if c_lvl == socket.SOL_SOCKET and c_typ == socket.SCM_RIGHTS:
                        arr = array.array("i")
                        arr.frombytes(c_data[: len(c_data) - (len(c_data) % arr.itemsize)])
                        cfds.extend(arr)
                if not d:
                    raise Fail("dbus connection closed")
                cbuf.extend(d)

        mtype, _, _ = call_dbus("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "Hello")
        check(mtype == 2, "client Hello failed")

        def write_body_str(buf, s):
            while len(buf) % 4:
                buf.append(0)
            buf.extend(dbus_str(s))

        # CreateSession for uid 65534
        cbody = bytearray()
        cbody.extend(struct.pack("<II", 65534, os.getpid()))
        write_body_str(cbody, "login")
        write_body_str(cbody, "wayland")
        write_body_str(cbody, "user")
        write_body_str(cbody, "KDE")
        write_body_str(cbody, "seat0")
        while len(cbody) % 4:
            cbody.append(0)
        cbody.extend(struct.pack("<I", 2))
        write_body_str(cbody, "tty2")
        write_body_str(cbody, "")
        while len(cbody) % 4:
            cbody.append(0)
        cbody.extend(struct.pack("<I", 0))
        write_body_str(cbody, "")
        write_body_str(cbody, "")
        while len(cbody) % 4:
            cbody.append(0)
        cbody.extend(struct.pack("<I", 0))
        while len(cbody) % 8:
            cbody.append(0)
        mtype, rfields, rbody = call_dbus(
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "CreateSession",
            "uusssssussbssa(sv)",
            bytes(cbody),
        )
        check(mtype == 2, f"CreateSession failed: mtype={mtype} fields={rfields} body={rbody!r}")
        sess_txt = open(f"{state_root}/sessions/s1").read()
        check("UID=65534\n" in sess_txt and "SEAT=seat0\n" in sess_txt, f"bad session state: {sess_txt!r}")
        check(os.path.isdir(f"{rt_root}/65534"), f"missing runtime dir {rt_root}/65534")

        # TakeControl + rejected non-DRM/evdev TakeDevice(1, 3)
        mtype, _, _ = call_dbus("org.freedesktop.login1", "/org/freedesktop/login1/session/s1", "org.freedesktop.login1.Session", "TakeControl", "b", struct.pack("<I", 0))
        check(mtype == 2, "TakeControl failed")
        mtype, fields, _ = call_dbus("org.freedesktop.login1", "/org/freedesktop/login1/session/s1", "org.freedesktop.login1.Session", "TakeDevice", "uu", struct.pack("<II", 1, 3))
        check(mtype == 3, f"expected TakeDevice(1,3) rejection, got {mtype}")

        # ReleaseSession + PowerOff -> ctl socket receives poweroff
        mtype, _, _ = call_dbus("org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager", "ReleaseSession", "s", dbus_str("s1"))
        check(mtype == 2 and not os.path.exists(f"{state_root}/sessions/s1"), "ReleaseSession did not clean up session")
        mtype, _, _ = call_dbus("org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager", "PowerOff", "b", struct.pack("<I", 0))
        check(mtype == 2, "PowerOff D-Bus call failed")
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and not ctl_cmds:
            time.sleep(0.02)
        check("poweroff" in ctl_cmds, f"control socket did not receive poweroff: {ctl_cmds!r}")
        for fd in cfds:
            os.close(fd)
        cli.close()
    finally:
        stop_flag.set()
        if logind_proc.poll() is None:
            logind_proc.terminate()
            logind_proc.wait(timeout=5)
        bus_srv.close()
        ctl_srv.close()


def systemctl_shim_and_fallback(t):
    """systemctl symlink against live PID 1, graninit --user, and transparent fallback exec."""
    import stat as pystat

    units = {
        "10-dbus.gran": unit("dbus", 'exec = ["/bin/graninit", "bench", "daemon", "dbus", "/marks"]'),
        "20-web.gran": unit("web", 'exec = ["/bin/graninit", "bench", "daemon", "web", "/marks"]\nboot = false'),
        "30-plasmalogin.gran": unit("plasmalogin", 'exec = ["/bin/graninit", "bench", "daemon", "plasmalogin", "/marks"]\nboot = false'),
        "40-targets.gran": "[multi-user.target]\ntype = \"target\"\nwants = [\"dbus\"]\nafter = [\"dbus\"]\nboot = true\n",
    }
    rfs = Rootfs("systemctl", CONF, units)
    os.makedirs(rfs.path("usr/local/bin"), exist_ok=True)
    os.makedirs(rfs.path("usr/bin"), exist_ok=True)
    os.makedirs(rfs.path("etc/systemd/system"), exist_ok=True)
    os.makedirs(rfs.path("usr/lib/systemd/system"), exist_ok=True)
    os.symlink("/bin/graninit", rfs.path("usr/local/bin/systemctl"))
    os.symlink("/usr/lib/systemd/system/plasmalogin.service", rfs.path("etc/systemd/system/display-manager.service"))
    write(rfs.path("usr/bin/systemctl"), "#!/bin/sh\necho \"FALLBACK_SYSTEMCTL:$*\"\n", 0o755)

    m = Machine(rfs)
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and m.ctl("ping").returncode != 0:
        time.sleep(0.02)
    rfs.marks(["dbus"])
    m.wait_state("multi-user.target", ("active",))

    def sctl(*args, user_uid=None, env=None):
        cmd = ["nsenter", "--target", str(m.pid1), "--mount", f"--root={rfs.dir}", "--"]
        if user_uid is not None:
            cmd += ["setpriv", f"--reuid={user_uid}", f"--regid={user_uid}", "--clear-groups"]
        if env:
            cmd += ["env"] + [f"{k}={v}" for k, v in env.items()]
        cmd += ["/usr/local/bin/systemctl", *args]
        return subprocess.run(cmd, capture_output=True, text=True, timeout=10)

    # System mode: status, is-active, is-system-running, aliases, exit codes
    r = sctl("is-system-running")
    check(r.returncode == 0 and r.stdout.strip() == "running", f"is-system-running: rc={r.returncode} out={r.stdout!r} err={r.stderr!r}")

    r = sctl("is-active", "dbus-broker.service")
    check(r.returncode == 0 and r.stdout.strip() == "active", f"dbus-broker alias: {r.returncode} {r.stdout!r}")

    r = sctl("is-active", "multi-user.target")
    check(r.returncode == 0 and r.stdout.strip() == "active", f"target is-active: {r.returncode} {r.stdout!r}")

    r = sctl("status", "web.service")
    check(r.returncode == 3, f"inactive status exit code: expected 3, got {r.returncode} out={r.stdout!r}")

    r = sctl("is-active", "web.service")
    check(r.returncode == 3 and r.stdout.strip() == "inactive", f"inactive is-active: {r.returncode} {r.stdout!r}")

    r = sctl("is-active", "does-not-exist.service")
    check(r.returncode == 4 and r.stdout.strip() == "unknown", f"unknown is-active: {r.returncode} {r.stdout!r}")

    r = sctl("status", "does-not-exist.service")
    check(r.returncode == 4, f"unknown status: expected 4, got {r.returncode}")

    # Start / stop + display-manager alias
    r = sctl("start", "web.service")
    check(r.returncode == 0, f"start web.service: {r.stderr!r}")
    rfs.marks(["web"])
    r = sctl("is-active", "web.service")
    check(r.returncode == 0, f"web after start: {r.returncode} {r.stdout!r}")
    r = sctl("status", "web.service")
    check(r.returncode == 0 and "active (running)" in r.stdout, f"status web: {r.returncode} {r.stdout!r}")

    r = sctl("start", "display-manager.service")
    check(r.returncode == 0, f"start display-manager.service: {r.stderr!r}")
    rfs.marks(["plasmalogin"])
    r = sctl("is-active", "display-manager.service")
    check(r.returncode == 0, f"display-manager alias is-active: {r.returncode}")

    r = sctl("stop", "web.service")
    check(r.returncode == 0, f"stop web.service: {r.stderr!r}")
    m.wait_state("web", ("stopped",))

    # enable / disable / is-enabled / daemon-reload / list-units / list-unit-files
    r = sctl("is-enabled", "web.service")
    check(r.returncode == 1 and r.stdout.strip() == "disabled", f"web initially disabled: {r.returncode} {r.stdout!r}")
    r = sctl("enable", "web.service")
    check(r.returncode == 0, f"enable web: {r.stderr!r}")
    r = sctl("is-enabled", "web.service")
    check(r.returncode == 0 and r.stdout.strip() == "enabled", f"web enabled: {r.returncode} {r.stdout!r}")
    r = sctl("disable", "web.service")
    check(r.returncode == 0, f"disable web: {r.stderr!r}")
    r = sctl("is-enabled", "web.service")
    check(r.returncode == 1 and r.stdout.strip() == "disabled", f"web disabled: {r.returncode} {r.stdout!r}")
    r = sctl("daemon-reload")
    check(r.returncode == 0, f"daemon-reload: {r.stderr!r}")
    r = sctl("list-units", "--type=service", "--no-legend")
    check(r.returncode == 0 and "dbus.service" in r.stdout, f"list-units: {r.stdout!r}")
    r = sctl("list-unit-files", "--no-legend")
    check(r.returncode == 0 and "web.service" in r.stdout and "multi-user.target" in r.stdout, f"list-unit-files: {r.stdout!r}")

    # H6: invalid/empty-after-strip unit names never match unrelated units or smuggle args
    r = sctl("is-active", ".service")
    check(r.returncode in (3, 4) and r.returncode != 0, f".service is-active: rc={r.returncode} out={r.stdout!r}")
    r = sctl("status", ".service")
    check(r.returncode in (3, 4) and r.returncode != 0, f".service status: rc={r.returncode} out={r.stdout!r}")
    r = sctl("is-active", "dbus logind")
    check(r.returncode in (3, 4) and r.returncode != 0, f"smuggled is-active: rc={r.returncode} out={r.stdout!r}")
    r = sctl("start", ".service")
    check(r.returncode != 0, f".service start succeeded unexpectedly: {r.returncode}")

    st = m.stats()
    check(st["runtime_allocs"] == "0" and st["runtime_frees"] == "0", f"PID 1 allocated during systemctl ops: {st}")
    m.stop()

    # User mode: systemctl --user against graninit --user
    ubase = os.path.join(WORK, "systemctl-user")
    shutil.rmtree(ubase, ignore_errors=True)
    runtime, conf_d, state_d, marks_d = (os.path.join(ubase, d) for d in ("run", "config", "state", "marks"))
    for d in (ubase, runtime, conf_d, state_d, marks_d):
        os.makedirs(d, exist_ok=True)
    uid = 1000
    os.chmod(ubase, 0o755)
    for d in (runtime, conf_d, state_d, marks_d):
        os.chown(d, uid, uid)
    os.chmod(runtime, 0o700)
    os.chmod(marks_d, 0o777)
    ubin = os.path.join(ubase, "graninit")
    ushim = os.path.join(ubase, "systemctl")
    ush = os.path.join(ubase, "busybox")
    shutil.copy2(BIN, ubin)
    shutil.copy2(BUSYBOX, ush)
    os.symlink("graninit", ushim)
    svc_d = os.path.join(conf_d, "graninit", "services.d")
    write(os.path.join(svc_d, "10-ubus.gran"), unit("ubus", f'exec = ["{ubin}", "bench", "daemon", "ubus", "{marks_d}"]'))
    write(os.path.join(svc_d, "20-uenv.gran"), unit("uenv", f'exec = ["{ush}", "sh", "-c", "echo \\"$MY_VAR|$DROP_VAR\\" > {marks_d}/uenv"]\ntype = "oneshot"\nboot = false'))
    subprocess.run(["chown", "-R", f"{uid}:{uid}", os.path.join(conf_d, "graninit")], check=True)
    uenv = {"HOME": ubase, "XDG_RUNTIME_DIR": runtime, "XDG_CONFIG_HOME": conf_d, "XDG_STATE_HOME": state_d, "PATH": "/usr/bin:/bin", "MY_VAR": "from-shim", "DROP_VAR": "will-unset"}

    def u_sctl(args):
        cmd = ["setpriv", f"--reuid={uid}", f"--regid={uid}", "--clear-groups", "env", "-i"] + [f"{k}={v}" for k, v in uenv.items()] + [ushim, "--user"] + args
        return subprocess.run(cmd, capture_output=True, text=True, timeout=15)

    sup = subprocess.Popen(
        ["setpriv", f"--reuid={uid}", f"--regid={uid}", "--clear-groups", "env", "-i"] + [f"{k}={v}" for k, v in uenv.items()] + [ubin, "--user"],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    try:
        usock = os.path.join(runtime, "graninit", "control")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not os.path.exists(usock):
            time.sleep(0.02)
        check(os.path.exists(usock), "user supervisor socket missing")
        r = u_sctl(["is-active", "ubus.service"])
        check(r.returncode == 0 and r.stdout.strip() == "active", f"user is-active: {r.returncode} {r.stdout!r}")
        r = u_sctl(["import-environment", "MY_VAR", "DROP_VAR"])
        check(r.returncode == 0, f"user import-environment: {r.stderr!r}")
        r = u_sctl(["show-environment"])
        check(r.returncode == 0 and "MY_VAR=from-shim" in r.stdout, f"user show-environment: {r.stdout!r}")
        r = u_sctl(["unset-environment", "DROP_VAR"])
        check(r.returncode == 0, f"user unset-environment: {r.stderr!r}")
        r = u_sctl(["start", "uenv.service"])
        check(r.returncode == 0, f"user start uenv: {r.stderr!r}")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not os.path.exists(os.path.join(marks_d, "uenv")):
            time.sleep(0.02)
        check(open(os.path.join(marks_d, "uenv")).read().strip() == "from-shim|", f"user env after import/unset: {open(os.path.join(marks_d, 'uenv')).read()!r}")

        # H17: batch >= 64 args (two packets: 63 + 1) and accept > 512 B (1 KiB) values cleanly
        big_val = "z" * 1024
        batch_args = (
            ["import-environment", "MY_VAR=from-shim"]
            + [f"B{i}=v{i}" for i in range(62)]
            + [f"BIG_VAR={big_val}"]
        )
        r = u_sctl(batch_args)
        check(r.returncode == 0, f"user 64-var + 1KiB import-environment failed: {r.stderr!r}")
        r = u_sctl(["show-environment"])
        check(
            r.returncode == 0 and "B0=v0" in r.stdout and "B61=v61" in r.stdout and f"BIG_VAR={big_val}" in r.stdout,
            f"64-var + 1KiB vars missing from show-environment: len={len(r.stdout)}",
        )
        r = u_sctl(["exit"])
        check(r.returncode == 0, f"user exit: {r.stderr!r}")
        sup.wait(timeout=5)
    finally:
        if sup.poll() is None:
            sup.kill()
            sup.wait()

    # Fallback exec when no control socket exists (clean chroot without PID 1 /run/graninit/control)
    fb_root = os.path.join(WORK, "systemctl-fallback")
    shutil.rmtree(fb_root, ignore_errors=True)
    for d in ("bin", "usr/bin", "usr/local/bin", "proc", "run"):
        os.makedirs(os.path.join(fb_root, d), exist_ok=True)
    shutil.copy2(BIN, os.path.join(fb_root, "bin/graninit"))
    shutil.copy2(BUSYBOX, os.path.join(fb_root, "bin/busybox"))
    os.symlink("busybox", os.path.join(fb_root, "bin/sh"))
    os.symlink("/bin/graninit", os.path.join(fb_root, "usr/local/bin/systemctl"))
    write(os.path.join(fb_root, "usr/bin/systemctl"), "#!/bin/sh\necho \"FALLBACK_OK:$*\"\n", 0o755)
    r = subprocess.run(
        ["unshare", "--mount", "--pid", "--fork", "--kill-child", "--", "/bin/sh", "-c", f"mount -t proc proc {fb_root}/proc && chroot {fb_root} /usr/local/bin/systemctl --some-flag foo.service; rc=$?; exit $rc"],
        capture_output=True, text=True, timeout=10,
    )
    check(r.returncode == 0 and "FALLBACK_OK:--some-flag foo.service" in r.stdout, f"fallback exec failed: rc={r.returncode} out={r.stdout!r} err={r.stderr!r}")

    # Anti-loop guard: /usr/bin/systemctl pointing to same graninit inode must NOT loop
    os.unlink(os.path.join(fb_root, "usr/bin/systemctl"))
    os.symlink("/bin/graninit", os.path.join(fb_root, "usr/bin/systemctl"))
    r = subprocess.run(
        ["unshare", "--mount", "--pid", "--fork", "--kill-child", "--", "/bin/sh", "-c", f"mount -t proc proc {fb_root}/proc && chroot {fb_root} /usr/local/bin/systemctl status; rc=$?; exit $rc"],
        capture_output=True, text=True, timeout=10,
    )
    check(r.returncode == 1 and "no fallback systemctl found" in r.stderr, f"anti-loop guard failed: rc={r.returncode} err={r.stderr!r}")


def security_batch1_regressions(_t):
    """End-to-end regressions for FIFO/symlink/non-cgroup forking, bridge authz/spoof/oversize, and logind authz."""
    import array
    import selectors
    import struct
    import threading

    # Part A: Live PID 1 with cgroup=False (FIFO pid_file, symlink pid_file, foreign PID, valid child fork)
    rfs = Rootfs(
        "sec-b1-fork",
        CONF,
        {
            "10-sec.gran": """[sibling]
exec = ["/bin/sib-proc"]

[fifo_fork]
exec = ["/bin/mk-fifo-pid"]
ready = "forking"
pid_file = "/run/fifo.pid"
ready_timeout_ms = 5000

[sym_fork]
exec = ["/bin/mk-sym-pid"]
ready = "forking"
pid_file = "/run/sym.pid"
ready_timeout_ms = 5000

[foreign_fork]
needs = ["sibling"]
exec = ["/bin/mk-foreign-pid"]
ready = "forking"
pid_file = "/run/foreign.pid"
ready_timeout_ms = 300

[real_fork]
exec = ["/bin/fork-real"]
ready = "forking"
pid_file = "/run/real.pid"
ready_timeout_ms = 3000
""",
        },
    )
    write(rfs.path("bin/sib-proc"), "#!/bin/sh\necho $$ > /run/sib.pid\nexec /bin/busybox sleep 30\n", 0o755)
    write(rfs.path("bin/mk-fifo-pid"), "#!/bin/sh\n/bin/busybox mkfifo /run/fifo.pid\nexit 0\n", 0o755)
    write(rfs.path("bin/mk-sym-pid"), "#!/bin/sh\n/bin/busybox ln -s /etc/passwd /run/sym.pid\nexit 0\n", 0o755)
    write(rfs.path("bin/mk-foreign-pid"), "#!/bin/sh\nwhile [ ! -s /run/sib.pid ]; do /bin/busybox sleep 0.01; done\ncat /run/sib.pid > /run/foreign.pid\nexit 0\n", 0o755)
    write(rfs.path("bin/fork-real"), "#!/bin/sh\n/bin/busybox sleep 30 &\necho \"$!\" > /run/real.pid\nexit 0\n", 0o755)

    m = Machine(rfs, cgroup=False)
    try:
        wait_ctl(m)
        t0 = time.monotonic()
        st_fifo = m.wait_state("fifo_fork", ("failed",), timeout=2.0)
        check(time.monotonic() - t0 < 2.0, "FIFO pid_file took too long / blocked")
        check(st_fifo["pid"] == 0, f"fifo_fork adopted PID: {st_fifo}")
        check(m.ctl("ping").returncode == 0, "PID 1 unresponsive after FIFO pid_file")

        st_sym = m.wait_state("sym_fork", ("failed",), timeout=2.0)
        check(st_sym["pid"] == 0, f"sym_fork adopted PID: {st_sym}")

        st_for = m.wait_state("foreign_fork", ("failed",), timeout=2.0)
        check(st_for["pid"] == 0, f"foreign_fork without cgroup adopted foreign PID: {st_for}")

        st_real = m.wait_state("real_fork", ("running",), timeout=4.0)
        check(st_real["pid"] > 1, f"real_fork without cgroup failed to adopt child: {st_real}")

        s = m.stats()
        check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated: {s}")
    finally:
        m.stop()

    # Part B: Multi-process D-Bus authz, spoofed NameOwnerChanged, oversized frame, and logind checks
    base = os.path.join(WORK, "sec-b1-dbus")
    shutil.rmtree(base, ignore_errors=True)
    os.makedirs(base, exist_ok=True)
    bus_sock = f"{base}/bus.sock"
    ctl_sock = f"{base}/ctl.sock"
    state_root = f"{base}/run-systemd"
    rt_root = f"{base}/run-user"

    def align8(n):
        return (n + 7) & ~7

    def dbus_str(s):
        b = s.encode()
        return struct.pack("<I", len(b)) + b + b"\x00"

    def encode_msg(mtype, serial, dest=None, path=None, iface=None, member=None, error_name=None, sender=None, reply_serial=None, sig="", body=b""):
        hdr = bytearray()
        def field(code, val):
            while len(hdr) % 8:
                hdr.append(0)
            hdr.append(code)
            hdr.extend(val)
        if path is not None:
            field(1, b"\x01o\x00" + dbus_str(path))
        if iface is not None:
            field(2, b"\x01s\x00" + dbus_str(iface))
        if member is not None:
            field(3, b"\x01s\x00" + dbus_str(member))
        if error_name is not None:
            field(4, b"\x01s\x00" + dbus_str(error_name))
        if reply_serial is not None:
            field(5, b"\x01u\x00" + struct.pack("<I", reply_serial))
        if dest is not None:
            field(6, b"\x01s\x00" + dbus_str(dest))
        if sender is not None:
            field(7, b"\x01s\x00" + dbus_str(sender))
        if sig:
            sb = sig.encode()
            field(8, b"\x01g\x00" + bytes([len(sb)]) + sb + b"\x00")
        hdr_arr = struct.pack("<I", len(hdr)) + bytes(hdr)
        out = struct.pack("<BBBBII", ord("l"), mtype, 0, 1, len(body), serial) + hdr_arr
        while len(out) % 8:
            out += b"\x00"
        return out + body

    def parse_msg_hdr(raw):
        body_len, serial, arr_len = struct.unpack_from("<III", raw, 4)
        total = align8(16 + arr_len) + body_len
        if len(raw) < total:
            return None
        pkt = raw[:total]
        off = 16
        arr_end = 16 + arr_len
        fields = {}
        while off < arr_end:
            off = align8(off)
            if off >= arr_end:
                break
            code = pkt[off]
            off += 1
            slen = pkt[off]
            vsig = pkt[off + 1 : off + 1 + slen].decode()
            off += 1 + slen + 1
            if vsig in ("s", "o"):
                while off % 4:
                    off += 1
                l = struct.unpack_from("<I", pkt, off)[0]
                fields[code] = pkt[off + 4 : off + 4 + l].decode()
                off += 4 + l + 1
            elif vsig == "u":
                while off % 4:
                    off += 1
                fields[code] = struct.unpack_from("<I", pkt, off)[0]
                off += 4
            elif vsig == "g":
                l = pkt[off]
                fields[code] = pkt[off + 1 : off + 1 + l].decode()
                off += 1 + l + 1
        return pkt[1], serial, fields, pkt[align8(arr_end):], total

    def run_router():
        bus_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        bus_srv.bind(bus_sock)
        bus_srv.listen(8)
        ctl_srv = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        ctl_srv.bind(ctl_sock)
        ctl_srv.listen(4)
        ctl_cmds = []
        stop_flag = threading.Event()
        owners = {}
        peers = {}
        seq = [0]
        bser = [1]

        def loop():
            sel = selectors.DefaultSelector()
            sel.register(bus_srv, selectors.EVENT_READ, "bus")
            sel.register(ctl_srv, selectors.EVENT_READ, "ctl")
            while not stop_flag.is_set():
                for key, _ in sel.select(timeout=0.05):
                    if key.data == "bus":
                        c, _ = bus_srv.accept()
                        seq[0] += 1
                        peers[c] = {"name": f":1.{seq[0]}", "uid": 0, "authed": False, "buf": bytearray(), "fds": []}
                        sel.register(c, selectors.EVENT_READ, c)
                    elif key.data == "ctl":
                        c, _ = ctl_srv.accept()
                        cmd = c.recv(4096).decode(errors="ignore").strip()
                        ctl_cmds.append(cmd)
                        if cmd == "bus-names":
                            c.sendall(b"ok \npolkit\torg.freedesktop.PolicyKit1\n")
                        elif cmd.startswith("status "):
                            c.sendall(b"ok \npolkit\trunning\td\t42\t1000\t0\t-\t1\n")
                        else:
                            c.sendall(b"ok \n")
                        c.close()
                    else:
                        c = key.data
                        st = peers.get(c)
                        if not st:
                            continue
                        try:
                            data, anc, _, _ = c.recvmsg(65536, socket.CMSG_SPACE(16 * 4))
                        except OSError:
                            data, anc = b"", []
                        for lvl, typ, cd in anc:
                            if lvl == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                                a = array.array("i")
                                a.frombytes(cd[: len(cd) - (len(cd) % a.itemsize)])
                                st["fds"].extend(a)
                        if not data:
                            sel.unregister(c)
                            peers.pop(c, None)
                            c.close()
                            continue
                        st["buf"].extend(data)
                        if not st["authed"]:
                            while b"\r\n" in st["buf"]:
                                idx = st["buf"].index(b"\r\n")
                                line = bytes(st["buf"][:idx]).lstrip(b"\x00").decode(errors="ignore")
                                del st["buf"][: idx + 2]
                                if line.startswith("AUTH EXTERNAL "):
                                    hex_uid = line[14:].strip()
                                    st["uid"] = int(bytes.fromhex(hex_uid).decode())
                                    c.sendall(b"OK 0123456789abcdef0123456789abcdef\r\n")
                                elif line == "NEGOTIATE_UNIX_FD":
                                    c.sendall(b"AGREE_UNIX_FD\r\n")
                                elif line == "BEGIN":
                                    st["authed"] = True
                                    break
                        if st["authed"]:
                            while len(st["buf"]) >= 16:
                                p = parse_msg_hdr(bytes(st["buf"]))
                                if not p:
                                    break
                                mtype, mser, fields, mbody, cons = p
                                del st["buf"][:cons]
                                n_fds = fields.get(9, 0)
                                mfds = st["fds"][:n_fds]
                                del st["fds"][:n_fds]
                                dest = fields.get(6, "")
                                iface = fields.get(2, "")
                                member = fields.get(3, "")
                                if dest == "org.freedesktop.DBus":
                                    for fd in mfds:
                                        os.close(fd)
                                    bser[0] += 1
                                    rs = bser[0]
                                    if member == "Hello":
                                        rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser, sig="s", body=dbus_str(st["name"]))
                                    elif member == "RequestName":
                                        l = struct.unpack_from("<I", mbody, 0)[0]
                                        owners[mbody[4 : 4 + l].decode()] = c
                                        rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser, sig="u", body=struct.pack("<I", 1))
                                    elif member == "GetConnectionUnixUser":
                                        l = struct.unpack_from("<I", mbody, 0)[0]
                                        q = mbody[4 : 4 + l].decode()
                                        quid = next((ps["uid"] for ps in peers.values() if ps["name"] == q), 0xFFFFFFFF)
                                        rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser, sig="u", body=struct.pack("<I", quid))
                                    elif member == "GetConnectionUnixProcessID":
                                        rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser, sig="u", body=struct.pack("<I", os.getpid()))
                                    else:
                                        rep = encode_msg(2, rs, dest=st["name"], sender="org.freedesktop.DBus", reply_serial=mser)
                                    c.sendall(rep)
                                else:
                                    targets = [owners.get(dest) or next((s for s, ps in peers.items() if ps["name"] == dest), None)] if dest else [s for s in peers if s is not c]
                                    valid_tgts = [tgt for tgt in targets if tgt]
                                    if valid_tgts:
                                        for tgt in valid_tgts:
                                            bmsg = encode_msg(
                                                mtype, mser, dest=dest or None, path=fields.get(1),
                                                iface=iface or None, member=member or None,
                                                error_name=fields.get(4),
                                                sender=st["name"], reply_serial=fields.get(5),
                                                sig=fields.get(8, ""), body=mbody,
                                            )
                                            if mfds and tgt is valid_tgts[0]:
                                                # Preserve unix_fds header field when forwarding FDs
                                                hdr = bytearray()
                                                def add_f(code, val):
                                                    while len(hdr) % 8:
                                                        hdr.append(0)
                                                    hdr.append(code)
                                                    hdr.extend(val)
                                                for code, vsig, val in [
                                                    (1, b"\x01o\x00" + dbus_str(fields.get(1, "")), fields.get(1)),
                                                    (2, b"\x01s\x00" + dbus_str(iface), iface or None),
                                                    (3, b"\x01s\x00" + dbus_str(member), member or None),
                                                    (4, b"\x01s\x00" + dbus_str(fields.get(4, "")), fields.get(4)),
                                                    (5, b"\x01u\x00" + struct.pack("<I", fields.get(5, 0)), fields.get(5)),
                                                    (6, b"\x01s\x00" + dbus_str(dest), dest or None),
                                                    (7, b"\x01s\x00" + dbus_str(st["name"]), st["name"]),
                                                    (8, b"\x01g\x00" + bytes([len(fields.get(8, "").encode())]) + fields.get(8, "").encode() + b"\x00", fields.get(8, "") or None),
                                                    (9, b"\x01u\x00" + struct.pack("<I", len(mfds)), len(mfds)),
                                                ]:
                                                    if val is not None:
                                                        add_f(code, vsig)
                                                hdr_arr = struct.pack("<I", len(hdr)) + bytes(hdr)
                                                fmsg = struct.pack("<BBBBII", ord("l"), mtype, 0, 1, len(mbody), mser) + hdr_arr
                                                while len(fmsg) % 8:
                                                    fmsg += b"\x00"
                                                fmsg += mbody
                                                tgt.sendmsg([fmsg], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", mfds))])
                                            else:
                                                tgt.sendall(bmsg)
                                    for fd in mfds:
                                        os.close(fd)
            sel.close()

        t = threading.Thread(target=loop, daemon=True)
        t.start()
        return bus_srv, ctl_srv, ctl_cmds, owners, stop_flag, t

    def dial(uid):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(bus_sock)
        h = str(uid).encode().hex().encode()
        s.sendall(b"\x00AUTH EXTERNAL " + h + b"\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n")
        ab = b""
        while ab.count(b"\r\n") < 2:
            ab += s.recv(4096)
        buf = bytearray()
        cfds = []
        ser = [1]

        def call(dest, path, iface, member, sig="", body=b""):
            ser[0] += 1
            my_ser = ser[0]
            s.sendall(encode_msg(1, my_ser, dest=dest, path=path, iface=iface, member=member, sig=sig, body=body))
            while True:
                while len(buf) >= 16:
                    p = parse_msg_hdr(bytes(buf))
                    if p:
                        mt, _, fl, bd, cons = p
                        del buf[:cons]
                        if mt in (2, 3) and fl.get(5) == my_ser:
                            return mt, fl, bd
                    else:
                        break
                d, anc, _, _ = s.recvmsg(65536, socket.CMSG_SPACE(16 * 4))
                for lvl, typ, cd in anc:
                    if lvl == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                        a = array.array("i")
                        a.frombytes(cd[: len(cd) - (len(cd) % a.itemsize)])
                        cfds.extend(a)
                if not d:
                    raise Fail("bus closed")
                buf.extend(d)

        mt, _, _ = call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "Hello")
        check(mt == 2, "Hello failed")
        return s, call, cfds

    # 1) dbus-bridge checks
    bus_srv, ctl_srv, ctl_cmds, owners, stop_flag, rthr = run_router()
    br = subprocess.Popen(
        [BIN, "dbus-bridge", "--bus", f"unix:path={bus_sock}", "--ctl", ctl_sock],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    try:
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and "org.freedesktop.systemd1" not in owners:
            time.sleep(0.02)
        check("org.freedesktop.systemd1" in owners, "dbus-bridge did not claim org.freedesktop.systemd1")

        c_user, call_user, cf_u = dial(1000)
        mt, fl, _ = call_user("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "StartUnit", "ss", dbus_str("polkit.service") + b"\x00\x00" + dbus_str("replace"))
        check(mt == 3 and fl.get(4) == "org.freedesktop.DBus.Error.AccessDenied", f"expected AccessDenied, got mt={mt} fl={fl}")
        check(not any(c.startswith("start ") for c in ctl_cmds), f"non-root StartUnit leaked to ctl: {ctl_cmds}")

        # Spoofed NameOwnerChanged signal from uid 1000
        spoof_sig = encode_msg(4, 99, path="/org/freedesktop/DBus", iface="org.freedesktop.DBus", member="NameOwnerChanged", sig="sss", body=dbus_str("org.freedesktop.PolicyKit1") + dbus_str("") + dbus_str(":1.9"))
        c_user.sendall(spoof_sig)
        time.sleep(0.1)
        check(not any(c.startswith("bus-ready ") for c in ctl_cmds), f"spoofed NameOwnerChanged leaked: {ctl_cmds}")

        # Oversized frame directly on bridge wire, followed by Ping
        big_len = 4 * 1024 * 1024 + 512
        big_hdr = struct.pack("<BBBBIIII", ord("l"), 1, 0, 1, big_len, 888, 0, 0)[:16]
        owners["org.freedesktop.systemd1"].sendall(big_hdr)
        chunk = b"\x00" * 65536
        left = big_len
        while left > 0:
            take = min(left, len(chunk))
            owners["org.freedesktop.systemd1"].sendall(chunk[:take])
            left -= take
        mt, _, _ = call_user("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.DBus.Peer", "Ping")
        check(mt == 2, f"bridge died or desynced after oversized frame: mt={mt}")

        c_root, call_root, cf_r = dial(0)
        mt, _, _ = call_root("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "StartUnit", "ss", dbus_str("polkit.service") + b"\x00\x00" + dbus_str("replace"))
        check(mt == 2 and "start polkit" in ctl_cmds, f"root StartUnit failed: mt={mt} cmds={ctl_cmds}")
        for fd in cf_u + cf_r:
            os.close(fd)
        c_user.close()
        c_root.close()
    finally:
        stop_flag.set()
        if br.poll() is None:
            br.terminate()
            br.wait(timeout=5)
        bus_srv.close()
        ctl_srv.close()
        rthr.join(timeout=2)

    # 2) logind multi-caller authz checks
    os.unlink(bus_sock)
    os.unlink(ctl_sock)
    bus_srv, ctl_srv, ctl_cmds, owners, stop_flag, rthr = run_router()
    lg = subprocess.Popen(
        [BIN, "logind", f"--bus=unix:path={bus_sock}", f"--ctl={ctl_sock}", f"--state-root={state_root}", f"--runtime-root={rt_root}", "--no-user-mgr"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    try:
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not os.path.exists(f"{state_root}/seats/seat0"):
            time.sleep(0.02)
        c_root, call_root, cf_r = dial(0)
        c_1000, call_1000, cf_1000 = dial(1000)
        c_1001, call_1001, cf_1001 = dial(1001)

        def wbs(b, s):
            while len(b) % 4:
                b.append(0)
            b.extend(dbus_str(s))

        cb = bytearray()
        cb.extend(struct.pack("<II", 1000, os.getpid()))
        for s in ("login", "wayland", "user", "KDE", "seat0"):
            wbs(cb, s)
        while len(cb) % 4:
            cb.append(0)
        cb.extend(struct.pack("<I", 2))
        wbs(cb, "tty2")
        wbs(cb, "")
        while len(cb) % 4:
            cb.append(0)
        cb.extend(struct.pack("<I", 0))
        wbs(cb, "")
        wbs(cb, "")
        while len(cb) % 4:
            cb.append(0)
        cb.extend(struct.pack("<I", 0))
        while len(cb) % 8:
            cb.append(0)
        mt, _, _ = call_root("org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager", "CreateSession", "uusssssussbssa(sv)", bytes(cb))
        check(mt == 2, f"CreateSession failed: {mt}")

        # uid 1001 denied PowerOff, Seat.Terminate, ReleaseSession
        mt, fl, _ = call_1001("org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager", "PowerOff", "b", struct.pack("<I", 0))
        check(mt == 3 and fl.get(4) == "org.freedesktop.DBus.Error.AccessDenied", f"uid 1001 PowerOff not denied: {mt} {fl}")
        check(not ctl_cmds, f"unpriv PowerOff reached ctl: {ctl_cmds}")
        mt, fl, _ = call_1001("org.freedesktop.login1", "/org/freedesktop/login1/seat/seat0", "org.freedesktop.login1.Seat", "Terminate")
        check(mt == 3 and fl.get(4) == "org.freedesktop.DBus.Error.AccessDenied", f"uid 1001 Seat.Terminate not denied: {fl}")
        mt, fl, _ = call_1001("org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager", "ReleaseSession", "s", dbus_str("s1"))
        check(mt == 3 and fl.get(4) == "org.freedesktop.DBus.Error.AccessDenied", f"uid 1001 ReleaseSession not denied: {fl}")

        # uid 1000 owns s1: TakeControl ok, TakeDevice(13, 63) & Seat.Terminate denied
        mt, _, _ = call_1000("org.freedesktop.login1", "/org/freedesktop/login1/session/s1", "org.freedesktop.login1.Session", "TakeControl", "b", struct.pack("<I", 0))
        check(mt == 2, f"TakeControl failed for owner: {mt}")
        mt, fl, _ = call_1000("org.freedesktop.login1", "/org/freedesktop/login1/session/s1", "org.freedesktop.login1.Session", "TakeDevice", "uu", struct.pack("<II", 13, 63))
        check(mt == 3, f"TakeDevice(13, 63) not denied: {mt} {fl}")
        mt, fl, _ = call_1000("org.freedesktop.login1", "/org/freedesktop/login1/seat/seat0", "org.freedesktop.login1.Seat", "Terminate")
        check(mt == 3 and fl.get(4) == "org.freedesktop.DBus.Error.AccessDenied", f"uid 1000 Seat.Terminate not denied: {fl}")

        for fd in cf_r + cf_1000 + cf_1001:
            os.close(fd)
        c_root.close()
        c_1000.close()
        c_1001.close()
    finally:
        stop_flag.set()
        if lg.poll() is None:
            lg.terminate()
            lg.wait(timeout=5)
        bus_srv.close()
        ctl_srv.close()
        rthr.join(timeout=2)


def security_batch2_regressions(_t):
    """End-to-end regressions for user UTF-8/%t.. traversal, foreign/symlink FIFO, reload hook/DynamicUser, and '+' hook isolation."""
    # Part A: graninit --user with '%é' UTF-8 specifier and '%t/../../tmp/evil.sock' traversal rejection
    ubase = os.path.join(WORK, "sec-b2-user")
    shutil.rmtree(ubase, ignore_errors=True)
    runtime, conf_d, state_d, marks_d = (os.path.join(ubase, d) for d in ("run", "config", "state", "marks"))
    for d in (ubase, runtime, conf_d, state_d, marks_d):
        os.makedirs(d, exist_ok=True)
    uid = 1000
    os.chmod(ubase, 0o755)
    for d in (runtime, conf_d, state_d, marks_d):
        os.chown(d, uid, uid)
    os.chmod(runtime, 0o700)
    os.chmod(marks_d, 0o777)
    ubin = os.path.join(ubase, "graninit")
    ush = os.path.join(ubase, "busybox")
    shutil.copy2(BIN, ubin)
    shutil.copy2(BUSYBOX, ush)
    svc_d = os.path.join(conf_d, "graninit", "services.d")
    write(os.path.join(svc_d, "10-utf8.gran"), unit("utf8", f'exec = ["{ush}", "sh", "-c", "printf \'%s\' \\"%é-%u\\" > {marks_d}/utf8.tmp && {ush} mv {marks_d}/utf8.tmp {marks_d}/utf8; exec {ush} sleep 30"]'))
    write(os.path.join(svc_d, "20-trav.gran"), unit("trav", f'exec = ["{ush}", "sleep", "30"]\nsockets = [{{ listen = "unix:%t/../../tmp/evil.sock" }}]'))
    subprocess.run(["chown", "-R", f"{uid}:{uid}", os.path.join(conf_d, "graninit")], check=True)
    uenv = {"HOME": ubase, "XDG_RUNTIME_DIR": runtime, "XDG_CONFIG_HOME": conf_d, "XDG_STATE_HOME": state_d, "PATH": "/usr/bin:/bin", "USER": "alice"}

    sup = subprocess.Popen(
        ["setpriv", f"--reuid={uid}", f"--regid={uid}", "--clear-groups", "env", "-i"] + [f"{k}={v}" for k, v in uenv.items()] + [ubin, "--user"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    try:
        usock = os.path.join(runtime, "graninit", "control")
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not os.path.exists(usock):
            if sup.poll() is not None:
                raise Fail(f"user supervisor exited: {sup.stderr.read().decode()}")
            time.sleep(0.02)
        check(os.path.exists(usock), "user supervisor control socket missing")
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and not os.path.exists(os.path.join(marks_d, "utf8")):
            time.sleep(0.02)
        check(open(os.path.join(marks_d, "utf8")).read() == "%é-alice", f"bad utf8 specifier output: {open(os.path.join(marks_d, 'utf8')).read()!r}")
        st_r = subprocess.run(
            ["setpriv", f"--reuid={uid}", f"--regid={uid}", "--clear-groups", "env", "-i"] + [f"{k}={v}" for k, v in uenv.items()] + [ubin, "--user", "status", "trav", "--tsv"],
            capture_output=True, text=True, timeout=10,
        )
        check(st_r.returncode != 0 and "no such unit: trav" in st_r.stderr and not os.path.exists("/tmp/evil.sock"), f"traversal unit should be rejected at load without socket: rc={st_r.returncode} out={st_r.stdout!r} err={st_r.stderr!r}")
        ex_r = subprocess.run(
            ["setpriv", f"--reuid={uid}", f"--regid={uid}", "--clear-groups", "env", "-i"] + [f"{k}={v}" for k, v in uenv.items()] + [ubin, "--user", "exit"],
            capture_output=True, text=True, timeout=10,
        )
        check(ex_r.returncode == 0, f"user exit failed: {ex_r.stderr}")
        sup.wait(timeout=5)
    finally:
        if sup.poll() is None:
            sup.kill()
            sup.wait()

    # Part B: PID 1 FIFO ownership/symlink guard, '+' root hook isolation + timeout, daemon-reload hook_deadline + DynamicUser UID collision guard
    rfs = Rootfs(
        "sec-b2-pid1",
        CONF,
        {
            "10-fifo.gran": """[foreignfifo]
exec = ["/bin/busybox", "sleep", "30"]
sockets = [{ listen = "fifo:/run/foreign.fifo", mode = "0600" }]

[symfifo]
exec = ["/bin/busybox", "sleep", "30"]
sockets = [{ listen = "fifo:/run/sym.fifo", mode = "0600" }]
""",
            "20-hooks.gran": """[plushook]
dynamic_user = true
chdir = "/var/tmp"
env_file = ["/etc/svc.env"]
exec_pre = [["+/bin/sh", "-c", "printf '%s|%s' \\"$PWD\\" \\"${PWNED_ENV:-clean}\\" > /marks/plus_hook.tmp && /bin/busybox mv /marks/plus_hook.tmp /marks/plus_hook"]]
exec = ["/bin/busybox", "sleep", "30"]

[plushook_to]
hook_timeout_ms = 300
exec_pre = [["+/bin/busybox", "sleep", "30"]]
exec = ["/bin/true"]

[slowhook]
boot = false
hook_timeout_ms = 500
exec_pre = [["/bin/busybox", "sleep", "30"]]
exec = ["/bin/busybox", "sleep", "30"]
""",
            "30-dyn.gran": """[dyn1]
dynamic_user = true
exec = ["/bin/sh", "-c", "/bin/busybox id -u > /marks/d1.tmp && /bin/busybox mv /marks/d1.tmp /marks/d1; exec /bin/busybox sleep 30"]
""",
        },
    )
    os.makedirs(rfs.path("var/tmp"), exist_ok=True)
    os.makedirs(rfs.path("run"), exist_ok=True)
    write(rfs.path("etc/svc.env"), "PWNED_ENV=1\n", 0o644)
    os.mkfifo(rfs.path("run/foreign.fifo"), 0o666)
    os.chown(rfs.path("run/foreign.fifo"), 1000, 1000)
    os.mkfifo(rfs.path("run/real.fifo"), 0o600)
    os.symlink("/run/real.fifo", rfs.path("run/sym.fifo"))

    m = Machine(rfs, cgroup=False)
    try:
        wait_ctl(m)
        rfs.marks(["plus_hook", "d1"], timeout=4.0)
        check(rfs.mark_text("plus_hook") == "/|clean", f"'+' hook leaked chdir or env_file: {rfs.mark_text('plus_hook')!r}")

        m.wait_state("foreignfifo", ("failed",), timeout=3.0)
        m.wait_state("symfifo", ("failed",), timeout=3.0)
        m.wait_state("plushook_to", ("failed",), timeout=3.0)

        # daemon-reload during active hook_deadline on slowhook must keep deadline active
        check(m.ctl("start", "slowhook").returncode == 0, "start slowhook failed")
        m.wait_state("slowhook", ("starting",), timeout=2.0)
        time.sleep(0.1)
        t_start = time.monotonic()
        check(m.ctl("daemon-reload").returncode == 0, "daemon-reload failed")
        m.wait_state("slowhook", ("failed",), timeout=2.0)
        check(time.monotonic() - t_start < 1.5, "slowhook hook_deadline lost across daemon-reload")

        # Deleted live dyn1 keeps its UID reserved across daemon-reload against new dyn2
        d1_uid = int(rfs.mark_text("d1").strip())
        os.unlink(rfs.path("etc/graninit/services.d/30-dyn.gran"))
        write(
            rfs.path("etc/graninit/services.d/31-dyn2.gran"),
            "[dyn2]\ndynamic_user = true\nexec = [\"/bin/sh\", \"-c\", \"/bin/busybox id -u > /marks/d2.tmp && /bin/busybox mv /marks/d2.tmp /marks/d2; exec /bin/busybox sleep 30\"]\n",
        )
        check(m.ctl("daemon-reload").returncode == 0, "second daemon-reload failed")
        check(m.ctl("start", "dyn2").returncode == 0, "start dyn2 failed")
        rfs.marks(["d2"], timeout=3.0)
        d2_uid = int(rfs.mark_text("d2").strip())
        check(d1_uid != d2_uid, f"DynamicUser UID collided across reload: {d1_uid} == {d2_uid}")

        s = m.stats()
        check(s["runtime_allocs"] == "0" and s["runtime_frees"] == "0", f"PID 1 allocated: {s}")
    finally:
        m.stop()


SCENARIOS = [
    boot_and_supervise,
    failures_are_reported,
    crash_loop_backoff,
    readiness,
    notify_protocols,
    wait_online,
    credentials,
    orderly_shutdown,
    stubborn_service_is_killed,
    ctrl_alt_del,
    orphans_are_reaped,
    without_stdin,
    nothing_configured,
    double_poweroff,
    daily_driver_features,
    periodic_and_env_file,
    cgroup_limits_and_kill_mode,
    oom_score_adj_and_kexec,
    early_boot_universal,
    create_dirs_refuse_symlinks,
    readonly_root_at_shutdown,
    cgroup_kill_reaches_every_process,
    reload_with_live_background_output,
    var_run_create_dirs,
    output_flood_does_not_starve_pid1,
    control_socket_lockout,
    stalled_spawn_times_out,
    running_scheduled_job_stops,
    group_stragglers_are_killed,
    inherit_stdout_survives_cloexec,
    tmpfiles_and_dropins,
    log_rotation_multi_and_selflog,
    cmdline_overrides,
    named_targets,
    hooks_and_conditions,
    hook_timeouts,
    notify_socket_ownership,
    socket_activation,
    netlink_and_abstract_sockets,
    user_supervisor_session,
    admin_cli_and_live_logs,
    process_sandboxing,
    watchdog_restart,
    tzif_and_persistent_timer,
    forking_pidfile_and_spoof_guard,
    dbus_ready_and_bridge_flow,
    dynamic_user_and_plus_root_hook,
    syslogd_dev_log_capture,
    user_mode_percent_t_socket,
    logind_session_and_user_lifecycle,
    systemctl_shim_and_fallback,
    security_batch1_regressions,
    security_batch2_regressions,
]


class T:
    def __init__(self, name):
        self.name = name
        self.notes = []

    def info(self, msg):
        self.notes.append(msg)


def main():
    if os.geteuid() != 0:
        print("must run as root (namespaces)", file=sys.stderr)
        return 2
    if not os.path.exists(BIN):
        print(f"no binary at {BIN}; run `cargo build --release`", file=sys.stderr)
        return 2
    if not os.path.exists(BUSYBOX):
        print(f"no BusyBox at {BUSYBOX}; see the doc comment", file=sys.stderr)
        return 2
    os.makedirs(WORK, exist_ok=True)
    failed = 0
    for scen in SCENARIOS:
        if ONLY and ONLY not in scen.__name__:
            continue
        t = T(scen.__name__)
        started = time.monotonic()
        try:
            scen(t)
            print(f"ok    {t.name:<28} {(time.monotonic() - started) * 1000:6.0f} ms")
        except Fail as e:
            failed += 1
            print(f"FAIL  {t.name:<28} {e}")
        except Exception as e:  # noqa: BLE001
            failed += 1
            print(f"ERROR {t.name:<28} {type(e).__name__}: {e}")
        finally:
            # Tear down whatever the scenario left running (--kill-child then
            # takes every process in its PID namespace with it).
            while MACHINES:
                MACHINES.pop().stop()
        for note in t.notes:
            print(f"      {note}")
    if "--keep" in OPTIONS:
        print(f"kept {WORK}")
    else:
        shutil.rmtree(WORK, ignore_errors=True)
    print(f"{len([s for s in SCENARIOS if not ONLY or ONLY in s.__name__]) - failed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
