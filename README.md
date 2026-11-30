# graninit

A daily-drivable, single-process Linux init system and service supervisor written in **pure Rust** (`#![no_std]`, no libc, zero external crates) engineered for **maximum speed and minimum memory footprint**. It boots Arch, Debian/Ubuntu, Fedora, Alpine, Gentoo, Void and Granola Linux: early boot is done natively in PID 1, and `graninit import` turns the services your current init system enables into graninit units.

- **321 KiB** static freestanding `x86_64` ELF binary (PID 1 + CLI client + `graninit import` + `poweroff`/`reboot`/`halt`/`shutdown` in one binary); PID 1 maps only its own ~245 KiB of it, the client-only code sits in a segment of its own ([link/cold.ld](link/cold.ld))
- **292–420 KiB** PID 1 RSS (even supervising 50 services with per-service timestamped log pipes enabled)
- **1.39–1.52 ms** boot to 10 running services; **2.80–3.53 ms** boot to 50 running services (32-way zero-COW multi-core `CLONE_VM` parallel spawning)
- **0.000 ms/s** idle CPU and **0 runtime heap allocations** in steady-state supervision
- **14–15 ms** full orderly shutdown

---

## Benchmark Summary (50 Supervised Services, Median)

Measured from `CLOCK_BOOTTIME` immediately before `execv("/sbin/init")` to all 50 identical daemons running in isolated Linux namespaces. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for the full 10-service & 50-service tables and methodology.

| Init System | Boot (50 svcs) | PID 1 RSS | Tree PSS | Procs | Idle CPU | Respawn | Teardown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **graninit (`output=null`)** | **2.80 ms** | **432 KiB** | **1,777 KiB** | **51** | **0.000 ms/s** | **0.66 ms** | **13.9 ms** |
| **graninit (default, logging ON)** | **3.53 ms** | **420 KiB** | **1,761 KiB** | **51** | **0.000 ms/s** | **0.85 ms** | **14.1 ms** |
| busybox | 9.68 ms | 976 KiB | 2,506 KiB | 51 | 0.000 ms/s | 1001.39 ms | 2019.7 ms |
| dinit | 10.92 ms | 4,252 KiB | 5,802 KiB | 51 | 0.000 ms/s | 0.95 ms | 1078.0 ms |
| s6 (`s6-linux-init`) | 79.60 ms | 1,752 KiB | 9,293 KiB | 107 | 0.000 ms/s | 1004.55 ms | 3079.0 ms |
| systemd (v255.4) | 220.33 ms | 12,272 KiB | 18,994 KiB | 52 | 0.000 ms/s | 11.46 ms | 113.9 ms |
| openrc | 245.55 ms | 952 KiB | 6,971 KiB | 101 | 0.000 ms/s | 0.93 ms | 2118.8 ms |
| runit | 1103.83 ms | 652 KiB | 8,516 KiB | 102 | 0.194 ms/s | 1.83 ms | 1473.7 ms |

---

## Daily-Driver Features

- **Dependency-ordered parallel boot**: DAG topological ordering with `needs` (hard dependencies), `after` / `before` (soft ordering), automatic cycle isolation, and transitive `needs` startup on `graninit start`.
- **Distribution-agnostic early boot, inside PID 1**: kernel filesystems (`/proc`, `/sys`, `devtmpfs`, `/dev/pts`, `/dev/shm`, `/run`, `cgroup2`, skipping what the initramfs mounted), `builtin = "fstab"` (remount `/` rw, `fsck` only where the pass field is non-zero and the filesystem is not mounted yet, nested mounts level by level with each level mounted in parallel, `UUID=`/`LABEL=`, `swapon`), `builtin = "hostname"` (`/etc/hostname` or OpenRC's `conf.d`), `builtin = "sysctl"` (`sysctl.d(5)` order, written straight to `/proc/sys`) and `builtin = "linkup"` (rtnetlink). Absent configuration costs a failed `open()`, never a process.
- **Background helpers that never hold up boot**: `builtin = "modules"` batches `modules-load.d(5)` and `/etc/modules` into one `modprobe -a`, and `builtin = "vconsole-keymap"` / `"vconsole-font"` run `loadkeys` / `setfont` for `vconsole.conf(5)` (or Void's `rc.conf`, OpenRC's `conf.d`). They start from the parallel boot pool alongside services and nothing waits for them.
- **`graninit import`**: offline and non-destructive. It finds the system's device manager (`systemd-udevd`, eudev, `mdev`), getty (`agetty`, `getty`, `fgetty`, BusyBox), D-Bus (`dbus-daemon`, `dbus-broker`), elogind, `modprobe`/`loadkeys`/`setfont` on usr-merged and split-usr layouts, bakes their absolute paths into units, and converts enabled systemd `.service`/`.timer` units (with drop-ins, templates, `Wants=`/`Requires=` closure), runit services and OpenRC/SysV scripts. A normal boot never searches `$PATH`.
- **Readiness notification**: `ready = "notify"` supports both fd 3 and systemd-style `NOTIFY_SOCKET` datagrams with configurable fallback timeout.
- **Process supervision & crash-loop protection**: `always`, `on-failure`, and `never` policies with configurable settle time, burst tolerance, and bounded exponential backoff.
- **Per-service credentials, cgroup v2 & resource controls**: `user`, `group` (with supplementary groups), `chdir`, `umask`, `env_file`, `create_dirs` (like `RuntimeDirectory=`), `nice`, `oom_score_adj` (PID 1 itself runs at `-1000`; every service is reset to `0` or its configured value), `limit_*`, plus opt-in per-unit cgroup v2 limits (`memory_max`, `memory_high`, `cpu_quota`, `cpu_weight`, `pids_max`, `cgroup_delegate`) and `kill_mode` (`group`, `process`, `cgroup`, `mixed`).
- **Native cron & periodic scheduling**: `cron` (5-field UTC + `@hourly`/`@daily`/`@weekly`/`@monthly`) and `every` interval timers run in PID 1's existing `epoll_wait` loop with non-overlapping guards — zero extra cron daemons needed.
- **Built-in timestamped logging**: ISO-8601 UTC millisecond timestamps per line, size-based rotation (`<name>.log` -> `<name>.log.1`), `reopen-logs`, and `graninit logs NAME [-n N]`.
- **Live configuration & migration**: `graninit daemon-reload` reloads `graninit.conf` and `services.d/*.gran` with zero downtime for running services, and `graninit convert-systemd` translates `.service`/`.timer` files to `.gran` (see [examples/services.d/40-docker-host.gran](examples/services.d/40-docker-host.gran)).
- **Boot & graph inspection**: `graninit analyze` (microsecond per-unit boot timeline), `graninit deps`, `graninit status`, `graninit stats`, `graninit check`, and `graninit selftest`.
- **OOM safety**: PID 1 runs at `oom_score_adj = -1000` and keeps it through the parallel boot pool and every later respawn, restart and timer start (each a `vfork` child, which the kernel exempts from `oom_score_adj` propagation; covered by unit and integration tests). `graninit stats` reports PID 1's current value.
- **Orderly shutdown & safety**: Reverse-order service stop with per-unit `stop_signal` and `stop_timeout_ms`, oneshot `exec_stop` commands, `/etc/graninit/shutdown.d` hooks, `SIGINT` (Ctrl-Alt-Del) & `SIGPWR` handling, filesystem unmount, `sync`, read-only root remount, rescue mode (`graninit.rescue` / `single`), and PID 1 panic isolation. If `reboot(2)` fails, PID 1 falls back to restart/halt and otherwise stays up rather than exiting (which would panic the kernel).
- **kexec**: `kexec -l <kernel> ...` (kexec-tools) then `reboot --kexec` (or `graninit kexec`). Refused up front if `/sys/kernel/kexec_loaded` is not `1`.

---

## Quick Start

```sh
# Build the freestanding x86_64 binary
cargo build --release

# Run unit tests, syscall ABI verification, binary layout check, and kernel selftest
cargo test --lib --target x86_64-unknown-linux-gnu
python3 tests/check_sys_numbers.py
python3 tests/check_layout.py   # client-only code stays out of PID 1's pages
./target/x86_64-unknown-none/release/graninit selftest
sh tests/test_install.sh        # install.sh on usr-merged and split-usr scratch roots (no root needed)

# Run full PID 1 namespace integration tests (requires root)
doas env GRANINIT_TEST_BUSYBOX=/path/to/busybox.static python3 -I tests/integration.py

# Install next to your current init, write units for this system, add a boot entry
doas sh scripts/install.sh --import --add-boot-entry
```

See [docs/DAILY_DRIVE.md](docs/DAILY_DRIVE.md) for safe single-boot installation (`init=/usr/local/sbin/graninit`) and [docs/CONFIGURATION.md](docs/CONFIGURATION.md) for the complete config & CLI reference.

---

## Distribution compatibility

The binary needs only a Linux kernel: no libc and no distribution files beyond the ones every distribution uses (`/etc/fstab`, `/etc/hostname`, `sysctl.d`, `modules-load.d`, `vconsole.conf`, `/etc/passwd`/`/etc/group`) plus `/etc/graninit`. Where distributions differ, graninit reads the older spellings too (`/etc/modules`, Void's `/etc/rc.conf`, OpenRC's `/etc/conf.d/{hostname,keymaps,consolefont}`, `/lib/sysctl.d` on split-usr systems).

| | Arch | Debian / Ubuntu | Fedora | Alpine | Gentoo | Void / Granola |
| --- | --- | --- | --- | --- | --- | --- |
| Layout | usr-merged | usr-merged (12+) or split | usr-merged | split, BusyBox | split or merged | usr-merged |
| `import` reads | systemd units | systemd units (SysV rc links on Devuan) | systemd units | OpenRC runlevels | OpenRC runlevels (or systemd) | runit `/var/service` |
| Device manager | `systemd-udevd` | `systemd-udevd` | `systemd-udevd` | `mdev` (or eudev) | eudev or `systemd-udevd` | eudev `udevd` |
| D-Bus unit | `dbus-daemon` | `dbus-daemon` | `dbus-broker` | `dbus-daemon` | `dbus-daemon` | `dbus-daemon` + elogind |

**Installing.** `scripts/install.sh` puts graninit in `/usr/local/sbin` and changes nothing your package manager owns, so it is safe everywhere. `--import` writes units for the machine (only files that do not exist yet). `--add-boot-entry` adds a second boot menu entry with `init=/usr/local/sbin/graninit`: a copy of the running kernel's Boot Loader Specification entry (systemd-boot, or GRUB with BLS as on Fedora), or a GRUB `/etc/grub.d/42_graninit` script that repeats the `10_linux` entries. Without it, the installer prints what to do.

**`--replace-init`** links `/sbin/init`, `poweroff`, `reboot`, `halt` and `shutdown` to graninit. It checks `/etc/os-release` (`ID`/`ID_LIKE` must name one of the distributions above, or pass `--any-distro`), detects a usr-merged `/sbin` and says where the links really go, and keeps every file it replaces as `<name>.pre-graninit` (runit's `halt` also as `halt.runit`). When the machine is booted with its previous init, `poweroff`/`reboot`/`halt`/`shutdown` hand over to those copies. It never touches `/sbin/kexec` (kexec-tools). These links replace files owned by your init package (systemd-sysv, systemd-sysvcompat, runit-void, BusyBox ...); updating that package restores them, so re-run `--replace-init` afterwards. The boot entry route has no such problem.

**What graninit does not replace.** If your machine relies on any of these, add a unit for it (or keep it in the initramfs) and try one boot with `init=/usr/local/sbin/graninit` first:

- dm-crypt (`/etc/crypttab`), LVM, mdadm, ZFS pool import, unless the initramfs does them;
- `UUID=`/`LABEL=` in fstab resolve through `/dev/disk/by-*`, which udev (normally the initramfs's) creates;
- `systemd-tmpfiles`, `systemd-logind` (use elogind or seatd), socket activation (`.socket` units are reported and skipped by `import`; enable the `.service`), `hwclock`, random-seed saving;
- systemd sandboxing and `ExecStartPost=`/`ExecReload=` (`import` lists what it did not apply in each unit's comments).

`import` converts: `ExecStart` (with `ExecStartPre`, `$VAR` expansion and several commands joined in one `sh -c`), `ExecStop`, `Type` (`forking` runs as a oneshot), `After`/`Before`/`Requires`/`Wants`, `User`/`Group` (units whose user does not exist, and `DynamicUser=`, are written with `boot = false`), `Environment`/`EnvironmentFile`, `Restart`/`RestartSec`, `OOMScoreAdjust`, `Limit*`, cgroup limits, `KillMode`/`KillSignal`, `RuntimeDirectory=` and friends (`create_dirs`), `ConditionPathExists=`, and `.timer` `OnCalendar=`/`OnUnitActiveSec=`. runit services keep their `run` scripts (their `sv check` lines become `needs`); OpenRC and SysV services are started and stopped through their scripts, with `depend()`/LSB headers turned into ordering.

The benchmark setup scripts in `bench/` build Void, Alpine and Debian roots.
