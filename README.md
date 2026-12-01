# graninit

An **experimental** single-process Linux init system and service supervisor written in **pure Rust** (`#![no_std]`, no libc, zero external crates) engineered for **maximum speed and minimum memory footprint**. It is built for **Granola Linux** and other minimal systems: early boot is done natively in PID 1, and `graninit import` turns the services your current init system enables into graninit units. It has booted minimal Alpine, Debian and Arch images built from their stock packages in QEMU (see the [Tested matrix](#tested-matrix)), but it is **not yet a drop-in replacement for systemd, OpenRC, runit, s6 or dinit on a desktop**: there is no logind and no journal.

- **530 KiB** static freestanding `x86_64` ELF binary (PID 1 + CLI client + `graninit import` + `poweroff`/`reboot`/`halt`/`shutdown` in one binary); PID 1 maps only its own ~365 KiB of it (297 KiB of code, 68 KiB of read-only data); the ~163 KiB of client-only code sits in a segment of its own ([link/cold.ld](link/cold.ld))
- **344–420 KiB** PID 1 RSS (even supervising 50 services with per-service timestamped log pipes enabled)
- **1.77 ms** boot to 10 running services; **2.80–3.53 ms** boot to 50 running services (32-way zero-COW multi-core `CLONE_VM` parallel spawning)
- **0.000 ms/s** idle CPU and **0 runtime heap allocations** in steady-state supervision
- **12–14 ms** full orderly shutdown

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
- **Distribution-agnostic early boot, inside PID 1**: kernel filesystems (`/proc`, `/sys`, `devtmpfs`, `/dev/pts`, `/dev/shm`, `/run`, `cgroup2`, skipping what the initramfs mounted), `builtin = "fstab"` (remount `/` rw, `fsck` only where the pass field is non-zero and the filesystem is not mounted yet, nested mounts level by level with each level mounted in parallel, `UUID=`/`LABEL=`, `swapon`; or `fstab-root` before the device manager and `graninit mount-local` after it, which also finds `UUID=`/`LABEL=` disks by reading their superblocks when no udev links exist), `graninit tmpfiles` (`tmpfiles.d(5)`, symlink-safe), `builtin = "hostname"` (`/etc/hostname` or OpenRC's `conf.d`), `builtin = "sysctl"` (`sysctl.d(5)` order, written straight to `/proc/sys`) and `builtin = "linkup"` (rtnetlink). Absent configuration costs a failed `open()`, never a process.
- **Background helpers that never hold up boot**: `builtin = "modules"` batches `modules-load.d(5)` and `/etc/modules` into one `modprobe -a`, and `builtin = "vconsole-keymap"` / `"vconsole-font"` run `loadkeys` / `setfont` for `vconsole.conf(5)` (or Void's `rc.conf`, OpenRC's `conf.d`). They start from the parallel boot pool alongside services and nothing waits for them.
- **`graninit import`**: offline and non-destructive. It finds the system's device manager (`systemd-udevd`, eudev, `mdev`), getty (`agetty`, `getty`, `fgetty`, BusyBox), D-Bus (`dbus-daemon`, `dbus-broker`), elogind, `modprobe`/`loadkeys`/`setfont` on usr-merged and split-usr layouts, bakes their absolute paths into units, and converts enabled systemd `.service`/`.timer` units (with drop-ins, templates, `Wants=`/`Requires=` closure), runit services and OpenRC/SysV scripts. A normal boot never searches `$PATH`.
- **Readiness notification**: `ready = "notify"` supports both an fd-3 pipe (s6-style: any byte; `dbus-daemon --print-address=3`) and systemd-style `NOTIFY_SOCKET` datagrams (a `READY=1` line; `STATUS=` and friends are ignored) with configurable fallback timeout. `import` makes D-Bus ready only once it accepts connections, and turns `network-online.target` into a bounded `network-online` oneshot (`graninit wait-online`, or `nm-online` with NetworkManager).
- **Process supervision & crash-loop protection**: `always`, `on-failure`, and `never` policies with configurable settle time, burst tolerance, and bounded exponential backoff.
- **Per-service credentials, cgroup v2 & resource controls**: `user`, `group` (with supplementary groups), `chdir`, `umask`, `env_file`, `create_dirs` (like `RuntimeDirectory=`), `nice`, `oom_score_adj` (PID 1 itself runs at `-1000`; every service is reset to `0` or its configured value), `limit_*`, plus opt-in per-unit cgroup v2 limits (`memory_max`, `memory_high`, `cpu_quota`, `cpu_weight`, `pids_max`, `cgroup_delegate`) and `kill_mode` (`group`, `process`, `cgroup`, `mixed`).
- **Native cron & periodic scheduling**: `cron` (5-field UTC + `@hourly`/`@daily`/`@weekly`/`@monthly`) and `every` interval timers run in PID 1's existing `epoll_wait` loop with non-overlapping guards — zero extra cron daemons needed.
- **Targets, hooks and sockets**: `type = "target"` milestones with `wants`/`wanted_by`/`default_target`, `exec_pre`/`exec_post`/`exec_reload`, `binds_to`, `conflicts`, `condition_path_exists`/`condition_virtualization`, and `sd_listen_fds` socket activation (PID 1 holds the sockets, so clients queue while a service restarts).
- **Hardening and timers**: `no_new_privs`, capability sets (`cap_bounding`, `cap_ambient`), `private_tmp`, `protect_system`, read-only/read-write paths, per-service `watchdog_ms` (`WATCHDOG=1`), a petted hardware watchdog (`watchdog_sec`), `cron` in local time (TZif) and `persistent` timers that catch up after the machine was off.
- **Administration without editing unit files**: `graninit enable|disable|mask|unmask|edit|cat|tree` write drop-ins and masks next to your units (all-or-nothing, checked before use), and `graninit --user` supervises a user's session (PipeWire, portals, the session bus) with its own control socket, config and logs.
- **Built-in timestamped logging**: ISO-8601 UTC millisecond timestamps per line, size-based rotation of every log, `graninit.log` included (`<name>.log` -> `.1` ... `.N`, `log_keep`), `reopen-logs`, and `graninit logs NAME [-n N] [-f]`.
- **Live configuration & migration**: `graninit daemon-reload` reloads `graninit.conf` and `services.d/*.gran` with zero downtime for running services, and `graninit convert-systemd` translates `.service`/`.timer` files to `.gran` (see [examples/services.d/40-docker-host.gran](examples/services.d/40-docker-host.gran)).
- **Boot & graph inspection**: `graninit analyze` (microsecond per-unit boot timeline), `graninit deps`, `graninit status`, `graninit stats`, `graninit check`, and `graninit selftest`.
- **OOM safety**: PID 1 runs at `oom_score_adj = -1000` and keeps it through the parallel boot pool and every later respawn, restart and timer start (each a `vfork` child, which the kernel exempts from `oom_score_adj` propagation; covered by unit and integration tests). `graninit stats` reports PID 1's current value.
- **Orderly shutdown & safety**: Reverse-order service stop with per-unit `stop_signal` and `stop_timeout_ms`, oneshot `exec_stop` commands, `/etc/graninit/shutdown.d` hooks, `SIGINT` (Ctrl-Alt-Del, trapped so the kernel never resets the machine on its own), every wait bounded (a service process that never reaches `execve` is killed after 5 s, a hung `exec_stop` or hook is left behind at the shutdown deadline, the control socket keeps slots for root and drops idle clients) & `SIGPWR` handling, its own log files closed and `swapoff` before filesystem unmount (busy ones remounted read-only first), `sync`, read-only root remount, rescue mode (`graninit.rescue` / `single`), and PID 1 panic isolation. If `reboot(2)` fails, PID 1 falls back to restart/halt and otherwise stays up rather than exiting (which would panic the kernel).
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

# Boot Alpine, Debian and Arch in QEMU under graninit (no root needed; see "Tested matrix")
python3 -I tests/vm/run_vm_tests.py

# Run full PID 1 namespace integration tests (requires root)
doas env GRANINIT_TEST_BUSYBOX=/path/to/busybox.static python3 -I tests/integration.py

# Install next to your current init, write units for this system, add a boot entry
doas sh scripts/install.sh --import --add-boot-entry
```

See [docs/DAILY_DRIVE.md](docs/DAILY_DRIVE.md) for safe single-boot installation (`init=/usr/local/sbin/graninit`) and [docs/CONFIGURATION.md](docs/CONFIGURATION.md) for the complete config & CLI reference.

---

## Tested matrix

**What "booted" means here.** `tests/vm/run_vm_tests.py` builds a minimal image of each distribution from its official artifacts with the distribution's own package manager, runs `graninit import` inside the image against its real init configuration, and boots it in `qemu-system-x86_64` (KVM, 512 MiB, `-snapshot`) with `init=/usr/local/sbin/graninit`. A probe unit that runs after every other unit checks the system from inside, then runs `graninit poweroff`; the runner requires QEMU to exit 0 after the kernel's `Power down` with no panic in the serial log. Checked: PID 1 is graninit; `oom_score_adj` is `-1000` for PID 1 and `0` for services; `/proc`, `/sys`, `/dev`, `/run` and `/sys/fs/cgroup` are mounted and `/` is remounted read-write (the kernel mounts it `ro`); `lo` is up with `127.0.0.1`; the hostname matches `/etc/hostname`; no unit failed; the device manager, D-Bus and the gettys are running and are still the same processes 2 s later.

### Actually booted in QEMU (2026-11-30)

| Distribution | Image | Kernel | Imported from the distribution | Result |
| --- | --- | --- | --- | --- |
| **Alpine Linux 3.24.4** | `alpine-minirootfs` + `apk add alpine-base openrc linux-virt dbus e2fsprogs`, runlevels as `setup-alpine` enables them | 6.18.65-0-virt (Alpine initramfs) | OpenRC `boot`/`default`: `bootmisc`, `syslog`, `networking`, `seedrng`, `crond` (through their scripts); `mdev`, D-Bus and BusyBox `getty` as native units | all checks pass, 22 units, ~7 s to power-off |
| **Debian 13 (trixie)** | `debian:trixie` rootfs + `apt-get install linux-image-amd64 systemd systemd-sysv udev dbus util-linux iproute2 kmod` | 6.12.118+deb13-amd64 (initramfs-tools) | systemd: `e2scrub_reap`; timers `apt-daily`, `apt-daily-upgrade`, `dpkg-db-backup`, `e2scrub_all`, `fstrim` as `cron`; `systemd-udevd`, `dbus-daemon`, `agetty` | all checks pass, 21 units |
| **Arch Linux** | `archlinux-bootstrap` + `pacman -S linux systemd dbus util-linux iproute2 kmod` | 7.3.6-arch1-1 (mkinitcpio, systemd hook) | systemd: nothing enabled beyond the base set; `systemd-udevd`, `dbus-daemon`, `agetty` | all checks pass, 17 units |

Caveats of these runs:

- Minimal images: no desktop, no display manager, no NetworkManager, no SSH. Networking is `lo` only (a virtio NIC is present, nothing configures it).
- Not run on these systems: `systemd-logind` (no elogind in these images), socket activation (tested in namespaces, not on the distributions' own sockets), `graninit --user` (tested as an ordinary user, not in a desktop login), the journal (service output goes to `/var/log/graninit`), `hwclock`, `systemd-random-seed` (Alpine's `seedrng` script does run).
- Converted timers run in UTC, systemd's in local time; `RandomizedDelaySec=`, `Persistent=` and `AccuracySec=` are not applied.
- On Alpine, OpenRC prints `WARNING: you are stopping a boot service` while graninit stops `bootmisc`, `syslog`, `networking` and `seedrng` (cosmetic).
- Booted with QEMU's `-kernel`/`-initrd` and the root device on the command line, not through a boot loader. Each image was booted once per run; this is not a soak test.
- Debian and Arch were built with the rootless bootstraps (`tests/vm/{debian,arch}/bootstrap.sh`). The `mkosi.conf` builds of the same package sets have **not** been run yet (no mkosi on the test host).

Bugs these boots found, all fixed: OpenRC scripts started their whole dependency tree behind graninit's back (a second `mdev`, `localmount`, `hwclock` ...; now run with `--nodeps`); daemons forked by oneshot scripts (OpenRC, SysV, systemd `Type=forking`) were sent `SIGTERM` at the start of shutdown, before their `exec_stop` could stop them in order; OpenRC's `/etc/conf.d/consolefont` and `keymaps` were applied with the service disabled; `setfont` failed without a controlling terminal; sysctl.d globs (`net.ipv4.conf.*.rp_filter`) and `-key` exclusions from systemd's `50-default.conf` were rejected; common `OnCalendar=` forms such as `*-*-* 6,18:00` and `Sun *-*-* 03:10:00` were not converted; a cron day-of-week range ending in `7` dropped Sunday.

Run it yourself (no root needed; uses KVM when `/dev/kvm` is accessible, else TCG):

```sh
cargo build --release
python3 -I tests/vm/run_vm_tests.py --distros alpine,debian,arch   # --verbose: every unit's log
```

Images are cached in `~/.cache/graninit-vm/` and reassembled (graninit + `import` + `mke2fs -d`) when the binary changes; serial logs go to `tests/vm/logs/<distro>.log`. The rootless builders need `curl`, `tar`, `zstd` (Arch), `mke2fs` ≥ 1.43, util-linux ≥ 2.38 `unshare --map-auto`, `newuidmap`/`newgidmap` and an `/etc/subuid` + `/etc/subgid` range for your user; with `mkosi` installed, Debian and Arch are built from `tests/vm/<distro>/mkosi.conf` instead (`--builder mkosi|rootless` to choose). A target whose builder cannot run is skipped with the missing dependency named.

### Untested / experimental

Not booted by `tests/vm`; `import` and the early-boot builtins know their layouts (unit tests with mocked trees only):

- **Fedora** (`dbus-broker`, SELinux not handled), **Ubuntu**, **Gentoo** (OpenRC or systemd), **Void** (runit, eudev, elogind), **Devuan** (SysV rc links), **Granola Linux**;
- any desktop session (GNOME, KDE, Xfce through elogind or seatd), real hardware, UEFI boot through a boot loader entry written by `scripts/install.sh --add-boot-entry`;
- root on dm-crypt, LVM, mdadm, btrfs subvolumes or ZFS; dm-crypt/LVM-backed fstab entries (`UUID=`/`LABEL=`/`PARTUUID=` entries for plain second disks are booted by `tests/vm`: ext4 by UUID, ext4 by a label with a space, swap by PARTUUID, on Alpine with mdev too).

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
- `UUID=`/`LABEL=` in fstab resolve through `/dev/disk/by-*`, which the device manager creates: `graninit mount-local` (the `fstab` unit `import` writes) runs after it and falls back to reading the disks; the single-pass `builtin = "fstab"` needs the links to exist already;
- `systemd-logind` (use elogind or seatd), `hwclock`, random-seed saving. Socket-activated services work (`import` turns `.socket` units into `sockets`, except `Accept=yes`, abstract and netlink sockets);
- systemd sandboxing and `ExecStartPost=`/`ExecReload=` (`import` lists what it did not apply in each unit's comments).

`import` converts: `ExecStart` (with `ExecStartPre`, `$VAR` expansion and several commands joined in one `sh -c`), `ExecStop`, `Type` (`forking` runs as a oneshot), `After`/`Before`/`Requires`/`Wants`, `User`/`Group` (units whose user does not exist, and `DynamicUser=`, are written with `boot = false`), `Environment`/`EnvironmentFile`, `Restart`/`RestartSec`, `OOMScoreAdjust`, `Limit*`, cgroup limits, `KillMode`/`KillSignal`, `RuntimeDirectory=` and friends (`create_dirs`), `ConditionPathExists=`, and `.timer` `OnCalendar=`/`OnUnitActiveSec=`. runit services keep their `run` scripts (their `sv check` lines become `needs`); OpenRC and SysV services are started and stopped through their scripts (OpenRC with `--nodeps`, so `openrc-run` does not start their dependencies behind graninit's back), with `depend()`/LSB headers turned into ordering.

The benchmark setup scripts in `bench/` build Void, Alpine and Debian roots.
