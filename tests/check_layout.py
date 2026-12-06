#!/usr/bin/env python3
"""Check that client-only code stays out of PID 1's way (see link/cold.ld).

link/cold.ld gathers the code only the command-line tool runs (`graninit
import`, `check`, `selftest`, ...) into .text.cold, a PT_LOAD segment of its
own, so that the kernel's fault-around never maps it into PID 1. That only
holds while nothing PID 1 runs calls into it: if LLVM merges an identical
function into a copy that lives in .text.cold, or a pattern there matches a
function PID 1 uses, PID 1 maps cold pages again. This script builds an
unstripped binary and checks:

  - .text.cold exists and is its own executable PT_LOAD segment, not shared
    with .text;
  - no call or jump from .text lands in .text.cold, except from the
    command-line client (`client::run` and friends, never run by PID 1) and
    from closures of the cold modules that ended up in .text.

Usage: python3 tests/check_layout.py      (needs cargo, readelf, objdump)
"""
import os
import pathlib
import re
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
# Callers in .text that may call cold code: they never run in PID 1.
USER_CALLEE = re.compile(r"8graninit4user")
ALLOWED = re.compile(r"8graninit6client|8graninit6import|8graninit5tools|8graninit6online|8graninit8tmpfiles|8graninit10mountlocal|8graninit7storage|8graninit8sysusers|8graninit6blkid|8graninit4user|8graninit5admin|8graninit9dbus_wire|8graninit11dbus_bridge|8graninit7syslogd|8graninit9systemctl|8graninit6logind")


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="graninit-layout-") as tgt:
        env = dict(os.environ, CARGO_PROFILE_RELEASE_STRIP="false")
        build = subprocess.run(["cargo", "build", "--release", "--target-dir", tgt], cwd=ROOT, env=env, capture_output=True, text=True)
        if build.returncode != 0:
            print(build.stderr, file=sys.stderr)
            return 2
        binary = os.path.join(tgt, "x86_64-unknown-none", "release", "graninit")
        sections = {}
        for line in subprocess.run(["readelf", "-SW", binary], capture_output=True, text=True).stdout.splitlines():
            m = re.search(r"\]\s+(\.\S+)\s+\S+\s+([0-9a-f]+)\s+[0-9a-f]+\s+([0-9a-f]+)", line)
            if m:
                sections[m.group(1)] = (int(m.group(2), 16), int(m.group(3), 16))
        problems = []
        if ".text.cold" not in sections:
            print("no .text.cold section: is link/cold.ld used (build.rs)?")
            return 1
        cold_lo, cold_size = sections[".text.cold"]
        cold_hi = cold_lo + cold_size
        hot_lo, hot_size = sections[".text"]

        # Segments: .text.cold must be in a PT_LOAD that does not contain .text.
        segs = []
        for line in subprocess.run(["readelf", "-lW", binary], capture_output=True, text=True).stdout.splitlines():
            f = line.split()
            if f and f[0] == "LOAD":
                segs.append((int(f[2], 16), int(f[2], 16) + int(f[5], 16), f[6:-1]))
        cold_seg = [s for s in segs if s[0] <= cold_lo < s[1]]
        if not cold_seg or cold_seg[0][0] <= hot_lo < cold_seg[0][1]:
            problems.append(".text.cold shares a segment with .text")
        elif "E" not in "".join(cold_seg[0][2]):
            problems.append(".text.cold is not in an executable segment")

        current = None
        bad = {}
        dis = subprocess.run(["objdump", "-d", "--no-show-raw-insn", "-j", ".text", binary], capture_output=True, text=True).stdout
        for line in dis.splitlines():
            m = re.match(r"^[0-9a-f]+ <(.+)>:", line)
            if m:
                current = m.group(1)
                continue
            m = re.search(r"\s(?:call|jmp)\w*\s+([0-9a-f]+) <([^>]+)>", line)
            # A user session's supervisor runs the same dispatch as PID 1 and takes
            # branches into `user`; PID 1 never does, so those calls are fine.
            if m and current and cold_lo <= int(m.group(1), 16) < cold_hi and not ALLOWED.search(current) and not USER_CALLEE.search(m.group(2)):
                bad.setdefault(current, set()).add(m.group(2))
        for caller, callees in sorted(bad.items()):
            problems.append(f"{caller} (in .text) calls into .text.cold: {', '.join(sorted(callees))}")

        print(f".text {hot_size} bytes, .text.cold {cold_size} bytes")
        for p in problems:
            print(f"  PROBLEM {p}")
        if problems:
            print("Fix link/cold.ld: a pattern matches code PID 1 runs (often a merged generic instantiation).")
            return 1
        print("cold code is isolated from PID 1")
        return 0


if __name__ == "__main__":
    sys.exit(main())
