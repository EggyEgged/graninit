#!/usr/bin/env python3
"""Generates identical service sets for every init system under test.

Every init gets N supervised daemons running the exact same command:
    /bin/graninit bench daemon svc-XX /marks
which records CLOCK_MONOTONIC_NS at the moment the process starts. So the
benchmarks measure the init systems, not the services.

Nothing here is graninit-specific: the workload binary is just a small static
program that happens to ship with graninit (it also speaks `bench mark`,
`bench id` and `bench term` for the other measurements).
"""

import os

MARKS = "/marks"


def svc_names(n):
    return [f"svc-{i:02d}" for i in range(n)]


def workdir(root, init):
    """Where the generated files for `init` live inside the rootfs."""
    d = {
        "graninit": "etc/graninit",
        "graninit-null": "etc/graninit",
        "runit": "etc/sv",
        "s6": "etc/s6-services",
        "dinit": "etc/dinit.d",
        "busybox": "etc",
        "systemd": "etc/systemd/system",
        "sysvinit": "etc",
        "openrc": "etc/init.d",
    }[init]
    return os.path.join(root, d)


def write(path, text, mode=0o644):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, mode)


def clean(root, init, n):
    """Removes a previously generated set."""
    names = svc_names(n)
    if init in ("graninit", "graninit-null"):
        p = os.path.join(workdir(root, init), "services.d")
        for x in names + ["bench"]:
            try:
                os.unlink(os.path.join(p, x + ".gran"))
            except FileNotFoundError:
                pass
    elif init == "runit":
        for x in names:
            import shutil

            shutil.rmtree(os.path.join(workdir(root, init), x), ignore_errors=True)
    elif init == "s6":
        import shutil

        shutil.rmtree(workdir(root, init), ignore_errors=True)
        # Restore the maker's pristine rc.init so a re-run is from scratch.
        skel = os.path.join(root, "etc/s6-linux-init/skel/rc.init")
        dst = os.path.join(root, "etc/s6-linux-init/current/scripts/rc.init")
        if os.path.exists(skel):
            shutil.copy2(skel, dst)
    elif init == "dinit":
        for x in names + ["boot"]:
            try:
                os.unlink(os.path.join(workdir(root, init), x))
            except FileNotFoundError:
                pass
    elif init in ("busybox", "sysvinit"):
        try:
            os.unlink(os.path.join(workdir(root, init), "inittab"))
        except FileNotFoundError:
            pass
    elif init == "systemd":
        for x in names:
            try:
                os.unlink(os.path.join(workdir(root, init), x + ".service"))
            except FileNotFoundError:
                pass
            try:
                os.unlink(os.path.join(workdir(root, init), "bench.target"))
            except FileNotFoundError:
                pass
            try:
                os.unlink(os.path.join(workdir(root, init), "default.target"))
            except FileNotFoundError:
                pass
    elif init == "openrc":
        for x in names:
            try:
                os.unlink(os.path.join(workdir(root, init), x))
            except FileNotFoundError:
                pass
        try:
            os.unlink(os.path.join(root, "etc/runlevels/default"))  # a symlink
        except (FileNotFoundError, IsADirectoryError):
            pass


# ---------------------------------------------------------------- generators


def graninit(root, n, restart_ms=0):
    units = []
    for name in svc_names(n):
        units.append(
            f"[{name}]\n"
            f'exec = ["/bin/graninit", "bench", "daemon", "{name}", "{MARKS}"]\n'
        )
    # One file keeps generation cheap; graninit does not care either way.
    write(os.path.join(workdir(root, "graninit"), "services.d", "bench.gran"), "".join(units))
    write(
        os.path.join(workdir(root, "graninit"), "graninit.conf"),
        '[graninit]\nlog_dir = "/var/log/graninit"\nquiet = true\n[getty]\nttys = []\nserial = []\n',
    )


def graninit_null(root, n, restart_ms=0):
    units = []
    for name in svc_names(n):
        units.append(
            f"[{name}]\n"
            f'exec = ["/bin/graninit", "bench", "daemon", "{name}", "{MARKS}"]\n'
            'output = "null"\n'
        )
    write(os.path.join(workdir(root, "graninit-null"), "services.d", "bench.gran"), "".join(units))
    write(
        os.path.join(workdir(root, "graninit-null"), "graninit.conf"),
        '[graninit]\nlog_dir = "/var/log/graninit"\nquiet = true\n[getty]\nttys = []\nserial = []\n',
    )


def runit(root, n, restart_ms=0):
    for name in svc_names(n):
        d = os.path.join(workdir(root, "runit"), name)
        write(
            os.path.join(d, "run"),
            "#!/bin/sh\nexec /bin/graninit bench daemon %s %s\n" % (name, MARKS),
            0o755,
        )
    # Void's runit checks /etc/runit/stopit -> /run/runit/stopit on SIGCONT.
    stopit = os.path.join(root, "etc/runit/stopit")
    if os.path.lexists(stopit):
        os.unlink(stopit)
    os.symlink("/run/runit/stopit", stopit)
    reboot = os.path.join(root, "etc/runit/reboot")
    if os.path.lexists(reboot):
        os.unlink(reboot)
    os.symlink("/run/runit/reboot", reboot)
    # Stage 1 links the service dirs into the scan directory, like Void does.
    links = "".join(f"ln -sfn /etc/sv/{x} /run/service/{x}\n" for x in svc_names(n))
    write(
        os.path.join(root, "etc/runit/1"),
        "#!/bin/sh\nmkdir -p /run/runit /run/service\n: > /run/runit/stopit\nchmod 0 /run/runit/stopit\n" + links,
        0o755,
    )
    write(
        os.path.join(root, "etc/runit/3"),
        "#!/bin/sh\nsv -w 2 force-stop /run/service/* >/dev/null 2>&1 || true\n",
        0o755,
    )


def s6(root, n, restart_ms=0):
    """s6-linux-init + s6-svscan over plain supervision directories.

    /sbin/init runs s6-linux-init, which mounts /run, copies its run-image,
    execs s6-svscan /run/service as PID 1, and spawns rc.init as stage 2.
    rc.init links the service directories into /run/service and notifies
    PID 1's s6-svscan via s6-svscanctl -a.
    """
    d = workdir(root, "s6")
    for name in svc_names(n):
        # execline, not a shell: this is how s6 service scripts are written.
        write(
            os.path.join(d, name, "run"),
            "#!/usr/bin/execlineb\n/bin/graninit bench daemon %s %s\n" % (name, MARKS),
            0o755,
        )
    write(
        os.path.join(root, "etc/s6-linux-init/current/scripts/rc.init"),
        "#!/bin/sh -e\n"
        + "".join(f"ln -sfn /etc/s6-services/{x} /run/service/{x}\n" for x in svc_names(n))
        + "exec /usr/bin/s6-svscanctl -a /run/service\n",
        0o755,
    )


def dinit(root, n, restart_ms=0):
    deps = []
    for name in svc_names(n):
        write(
            os.path.join(workdir(root, "dinit"), name),
            "type = process\n"
            f"command = /bin/graninit bench daemon {name} {MARKS}\n"
            "restart = yes\n"
            "restart-delay = %d\n" % max(restart_ms, 0),
        )
        deps.append(name)
    # The `boot` service is what dinit as init starts; it only waits for the rest.
    write(
        os.path.join(workdir(root, "dinit"), "boot"),
        "type = scripted\n"
        "command = /bin/true\n"
        + "".join(f"waits-for = {x}\n" for x in deps),
    )


def busybox(root, n, restart_ms=0):
    lines = ["::sysinit:/bin/mkdir -p /run /run/service", "::sysinit:/bin/true"]
    for name in svc_names(n):
        # In BusyBox inittab, field 1 is the tty device; empty means no tty.
        lines.append(f"::respawn:/bin/graninit bench daemon {name} {MARKS}")
    lines.append("::ctrlaltdel:/bin/true")
    write(os.path.join(workdir(root, "busybox"), "inittab"), "\n".join(lines) + "\n")


def sysvinit(root, n, restart_ms=0):
    # Same layout as busybox: sysvinit's inittab respawn lines. The id field
    # must be 1-4 characters, so the service name is truncated there.
    lines = ["::sysinit:/bin/mkdir -p /run", "::sysinit:/bin/true"]
    for i, name in enumerate(svc_names(n)):
        lines.append(f"s{i:03d}::respawn:/bin/graninit bench daemon {name} {MARKS}")
    lines.append("::ctrlaltdel:/bin/true")
    write(os.path.join(workdir(root, "sysvinit"), "inittab"), "\n".join(lines) + "\n")


def systemd(root, n, restart_ms=0):
    sysdir = workdir(root, "systemd")
    for name in svc_names(n):
        write(
            os.path.join(sysdir, name + ".service"),
            "[Unit]\n"
            "Description=bench\n"
            "[Service]\n"
            "Type=simple\n"
            "DefaultDependencies=no\n"
            f"ExecStart=/bin/graninit bench daemon {name} {MARKS}\n"
            "Restart=always\n"
            "RestartSec=0\n"
            "[Install]\n"
            "WantedBy=bench.target\n",
        )
    write(
        os.path.join(sysdir, "bench.target"),
        "[Unit]\nDescription=bench\nDefaultDependencies=no\n"
        + "".join(f"Wants={x}.service\n" for x in svc_names(n)),
    )
    # default.target -> bench.target, skipping the usual sysinit chain.
    os.symlink("bench.target", os.path.join(sysdir, "default.target"))


def openrc(root, n, restart_ms=0):
    for name in svc_names(n):
        write(
            os.path.join(workdir(root, "openrc"), name),
            "#!/sbin/openrc-run\n"
            "supervisor=supervise-daemon\n"
            'command="/bin/graninit"\n'
            f'command_args="bench daemon {name} {MARKS}"\n',
            0o755,
        )
    # Configure OpenRC for container/namespace execution (standard Alpine setup).
    rc_conf = os.path.join(root, "etc/rc.conf")
    write(rc_conf, 'rc_sys="docker"\nrc_parallel="YES"\nrc_logger="NO"\n')
    # Standard Alpine inittab driving OpenRC default runlevel.
    write(
        os.path.join(root, "etc/inittab"),
        "::sysinit:/sbin/openrc sysinit\n"
        "::wait:/sbin/openrc default\n"
        "::shutdown:/sbin/openrc shutdown\n",
    )
    rl = os.path.join(root, "etc/runlevels/default")
    os.makedirs(rl, exist_ok=True)
    # Remove any non-benchmark scripts from default runlevel so only svc-* run.
    for existing in os.listdir(rl):
        try:
            os.unlink(os.path.join(rl, existing))
        except OSError:
            pass
    for name in svc_names(n):
        os.symlink(f"/etc/init.d/{name}", os.path.join(rl, name))
    # Clear sysinit runlevel so we measure OpenRC + our N services fairly.
    sr = os.path.join(root, "etc/runlevels/sysinit")
    if os.path.isdir(sr):
        for existing in os.listdir(sr):
            try:
                os.unlink(os.path.join(sr, existing))
            except OSError:
                pass


GENERATORS = {
    "graninit": graninit,
    "graninit-null": graninit_null,
    "runit": runit,
    "s6": s6,
    "dinit": dinit,
    "busybox": busybox,
    "sysvinit": sysvinit,
    "systemd": systemd,
    "openrc": openrc,
}

if __name__ == "__main__":
    import sys

    root, init, n = sys.argv[1], sys.argv[2], int(sys.argv[3])
    clean(root, init, n)
    GENERATORS[init](root, n)
    print(f"generated {n} services for {init} in {root}")
