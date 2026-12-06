#!/usr/bin/env python3
"""Check every kernel ABI constant in src/sys.rs against the C headers.

graninit has no libc, so its syscall numbers, flag values and struct layouts
are written out by hand in src/sys.rs. This script compiles a tiny C program
against the system kernel headers and compares each Rust constant with the
matching macro, sizeof() or offsetof().

Usage: python3 tests/check_sys_numbers.py        (needs a C compiler)
Exit status is non-zero if anything is missing or differs.
"""
import pathlib
import re
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
SRC = ROOT / "src" / "sys.rs"

# Rust constant -> C expression (default: same name as a macro).
C_EXPR = {
    "RB_AUTOBOOT": "LINUX_REBOOT_CMD_RESTART",
    "RB_HALT_SYSTEM": "LINUX_REBOOT_CMD_HALT",
    "RB_POWER_OFF": "LINUX_REBOOT_CMD_POWER_OFF",
    "RB_KEXEC": "LINUX_REBOOT_CMD_KEXEC",
    "EPOLIN": "EPOLLIN",
    "EPOLLOUT": "EPOLLOUT",
    "UNIX_PATH_MAX": "sizeof(((struct sockaddr_un*)0)->sun_path)",
    "SIZEOF_SOCKADDR_UN": "sizeof(struct sockaddr_un)",
    "SIZEOF_UCRED": "sizeof(struct ucred)",
    "LINUX_CAPABILITY_VERSION_3": "_LINUX_CAPABILITY_VERSION_3",
    "SIZEOF_SOCKADDR_IN": "sizeof(struct sockaddr_in)",
    "SIZEOF_SOCKADDR_IN6": "sizeof(struct sockaddr_in6)",
    "IPV6_V6ONLY": "IPV6_V6ONLY",
    "SOL_IPV6": "SOL_IPV6",
    "SIZEOF_EPOLL_EVENT": "sizeof(struct epoll_event)",
    "SIZEOF_IFREQ": "sizeof(struct ifreq)",
    "SIZEOF_MSGHDR": "sizeof(struct msghdr)",
    "SIZEOF_CMSGHDR": "sizeof(struct cmsghdr)",
    "SIZEOF_STAT": "sizeof(struct stat)",
    "SIZEOF_STATFS": "sizeof(struct statfs)",
    "SIZEOF_VT_MODE": "sizeof(struct vt_mode)",
    "SIZEOF_VT_STAT": "sizeof(struct vt_stat)",
    "STAT_OFF_MODE": "offsetof(struct stat, st_mode)",
    "STAT_OFF_UID": "offsetof(struct stat, st_uid)",
    "STAT_OFF_GID": "offsetof(struct stat, st_gid)",
    "STAT_OFF_RDEV": "offsetof(struct stat, st_rdev)",
    "STAT_OFF_SIZE": "offsetof(struct stat, st_size)",
    "IFLA_IFNAME": "(int)IFLA_IFNAME",  # an enum, not a macro
    "KCMP_VM": "(int)KCMP_VM",  # an enum too
    "SIZEOF_OPEN_HOW": "sizeof(struct open_how)",
    "SIZEOF_NLMSGHDR": "sizeof(struct nlmsghdr)",
    "SIZEOF_IFINFOMSG": "sizeof(struct ifinfomsg)",
    "SIZEOF_NLMSGERR": "sizeof(struct nlmsgerr)",
    "SIZEOF_SOCKADDR_NL": "sizeof(struct sockaddr_nl)",
    "STATFS_OFF_FLAGS": "offsetof(struct statfs, f_flags)",
    "DIRENT64_OFF_RECLEN": "offsetof(struct linux_dirent64, d_reclen)",
    "DIRENT64_OFF_TYPE": "offsetof(struct linux_dirent64, d_type)",
    "DIRENT64_OFF_NAME": "offsetof(struct linux_dirent64, d_name)",
}
# Filesystem magic numbers are additionally compared with what the running
# kernel reports through statfs() for these paths (headers can lag behind).
LIVE_FS = {
    "PROC_SUPER_MAGIC": "/proc",
    "SYSFS_MAGIC": "/sys",
    "TMPFS_MAGIC": "/dev/shm",
    "DEVPTS_SUPER_MAGIC": "/dev/pts",
    "CGROUP2_SUPER_MAGIC": "/sys/fs/cgroup",
}
# Values the checker cannot confirm on some systems (header too old, device not
# present); they come straight from the cited kernel source and are exercised
# by the integration tests. Every entry must name its kernel source.
UNVERIFIED = {
    # linux/include/uapi/linux/mount.h, include/uapi/linux/fcntl.h (kernel 5.12):
    # newer than the headers of many build machines.
    "MOUNT_ATTR_RDONLY": (0x1,),
    "AT_RECURSIVE": (0x8000,),
    "SIZEOF_MOUNT_ATTR": (32,),
    # linux/include/uapi/linux/openat2.h, arch syscall tables (kernel 5.6).
    "nr::OPENAT2": (437,),
    "RESOLVE_NO_XDEV": (0x1,),
    "RESOLVE_NO_MAGICLINKS": (0x2,),
    "RESOLVE_NO_SYMLINKS": (0x4,),
    "SIZEOF_OPEN_HOW": (24,),
    # linux/include/linux/magic.h
    "DEVTMPFS_MAGIC": (0x9FA2,),
    # linux/include/linux/proc_ns.h (also visible as `readlink /proc/1/ns/pid`
    # on the host: pid:[4026531836])
    "PROC_PID_INIT_INO": (0xEFFFFFFC,),
    # drm/drm.h (fallback when libdrm/kernel drm headers are absent)
    "DRM_IOCTL_SET_MASTER": (0x641e,),
    "DRM_IOCTL_DROP_MASTER": (0x641f,),
}

# `struct linux_dirent64` is private to the kernel (fs/readdir.c, fs/libfs.c);
# the uapi headers do not export it, so the layout is spelled out here.
DIRENT64 = """
struct linux_dirent64 {
    unsigned long long d_ino;
    long long d_off;
    unsigned short d_reclen;
    unsigned char d_type;
    char d_name[];
};"""
ERRNO_NAME = {"INTR": "EINTR", "AGAIN": "EAGAIN", "NOTSUP": "EOPNOTSUPP"}

C_HEADERS = r"""
#define _GNU_SOURCE
#include <asm/unistd.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/fs.h>
#include <linux/kcmp.h>
#include <linux/futex.h>
#include <sys/statfs.h>
#include <sys/vfs.h>
#include <linux/if.h>
#include <linux/if_link.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <sys/statvfs.h>
#include <linux/magic.h>
#include <linux/reboot.h>
#include <linux/sched.h>
#include <linux/wait.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/inotify.h>
#include <linux/capability.h>
#include <linux/random.h>
#include <linux/watchdog.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/swap.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <netinet/in.h>
#include <time.h>
#if __has_include(<linux/openat2.h>)
#include <linux/openat2.h>
#endif
#include <linux/vt.h>
#include <linux/kd.h>
#include <linux/input.h>
#if __has_include(<drm/drm.h>)
#include <drm/drm.h>
#endif
"""

INT = r"(0x[0-9a-fA-F_]+|0o[0-7_]+|0b[01_]+|[0-9_]+)"


def rust_int(text: str) -> int:
    return int(text.replace("_", ""), 0)


def collect():
    src = SRC.read_text()
    out = {}

    nr_block = re.search(r"pub mod nr \{(.*?)\n\}", src, re.S).group(1)
    for name, val in re.findall(rf"pub const (\w+): usize = {INT};", nr_block):
        out[f"nr::{name}"] = (rust_int(val), f"__NR_{name.lower()}")

    o_block = re.search(r"pub mod o \{(.*?)\n\}", src, re.S).group(1)
    o_vals = {n: rust_int(v) for n, v in re.findall(rf"pub const (\w+): i32 = {INT};", o_block)}
    for n, v in o_vals.items():
        out[f"o::{n}"] = (v, "O_" + n)

    # Top-level constants start in column 0; associated consts live in `impl` blocks.
    for name, typ, val in re.findall(rf"^(?:pub )?const (\w+): (\w+) = ([^;]+);", src, re.M):
        c = C_EXPR.get(name, name)
        if re.fullmatch(INT, val):
            out[name] = (rust_int(val), c)
        else:
            m = re.fullmatch(r"o::(\w+)", val.strip())
            if m:  # alias of an `o::` constant
                out[name] = (o_vals[m.group(1)], c)

    errno_block = re.search(r"impl Errno \{(.*?)\n    /// Short", src, re.S).group(1)
    for name, val in re.findall(r"pub const (\w+): Errno = Errno\((\d+)\);", errno_block):
        out[f"Errno::{name}"] = (int(val), ERRNO_NAME.get(name, "E" + name))
    return out


def main() -> int:
    consts = collect()
    # A macro missing from the headers is simply not printed (wrapping in #ifdef
    # keeps an absent macro from being reported as 0).
    lines = []
    for n, (_, e) in consts.items():
        line = f'    printf("%s %lld\\n", "{n}", (long long)({e}));'
        if e.isidentifier():  # plain macro: skip silently if the header lacks it
            line = f"#ifdef {e}\n{line}\n#endif"
        lines.append(line)
    for n, (_, e) in consts.items():
        if e in LIVE_FS:
            path = LIVE_FS[e]
            lines.append(
                f'#ifdef {e}\n    if (statfs("{path}", &st) == 0 && st.f_type != (long long){e}) '
                f'printf("%s %lld\\n", "{n}", (long long)st.f_type);\n#endif'
            )
    prog = (
        C_HEADERS
        + DIRENT64
        + "int main(void) {\n    struct statfs st;\n"
        + "\n".join(lines)
        + "\n    return 0;\n}\n"
    )
    with tempfile.TemporaryDirectory(prefix="graninit-abi-") as tmp:
        cfile = pathlib.Path(tmp) / "abi.c"
        binfile = pathlib.Path(tmp) / "abi"
        cfile.write_text(prog)
        cc = subprocess.run(["cc", "-o", str(binfile), str(cfile)], capture_output=True, text=True)
        if cc.returncode != 0:
            print("C compile failed:\n" + cc.stderr, file=sys.stderr)
            return 2
        run = subprocess.run([str(binfile)], capture_output=True, text=True)
    # A name maps to the set of acceptable values: the header macro, plus for
    # filesystem magics the live statfs() type (header copies can be outdated).
    ok_vals = {}
    for line in run.stdout.splitlines():
        name, val = line.split()
        ok_vals.setdefault(name, set()).add(int(val))

    bad = 0
    for rust_name, (rv, c) in consts.items():
        vals = ok_vals.get(rust_name, set())
        if any(rv == v for v in vals):
            continue
        if rv in UNVERIFIED.get(rust_name, ()):
            print(f"  note   {rust_name}: {rv:#x} is not in these headers; taken from the kernel source")
            continue
        if not vals:
            print(f"  ?      {rust_name}: no value from C for {c}")
            bad += 1
            continue
        print(f"  WRONG  {rust_name}: rust={rv:#x}  C {c}={sorted(hex(v) for v in vals)}")
        bad += 1
    print(f"sys.rs constants checked against C headers: {len(consts)}, problems: {bad}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
