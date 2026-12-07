# graninit

An **experimental** single-process Linux init system and service supervisor written in **pure Rust** (`#![no_std]`, no libc, zero external crates) engineered for **maximum speed and minimum memory footprint**. Early boot is done natively in PID 1, `graninit import` turns the services your current init system enables into graninit units, and built-in daemons cover D-Bus activation (`dbus-bridge`), `org.freedesktop.login1` seats/sessions (`logind`), `/dev/log` + journal socket capture (`syslogd`), early-boot SELinux policy loading, and a transparent `systemctl` shim. It boots Alpine, Debian, Arch, and Fedora images built from stock packages in QEMU (see the [Tested matrix](#tested-matrix)), and is ready for non-destructive desktop trial boots on Fedora 45 (KDE Plasma Wayland / `plasmalogin`) and Arch Linux.

- **838 KiB** (`857,800` B) static freestanding `x86_64` ELF binary (PID 1 + CLI client + `graninit import` + `dbus-bridge` + `logind` + `syslogd` + `systemctl` shim + `poweroff`/`reboot`/`halt`/`shutdown` in one binary); PID 1 maps its **321 KiB** (`328,425` B) hot `.text` plus **104 KiB** of read-only data (`~425 KiB` total); the **411 KiB** (`421,320` B) of cold client/helper/daemon code sits in a `.text.cold` segment of its own ([link/cold.ld](link/cold.ld))
- **428–516 KiB** PID 1 RSS (even supervising 50 services with per-service timestamped log pipes enabled)
- **1.35 ms** boot to 10 running services; **5.30–6.04 ms** boot to 50 running services (64-way zero-COW multi-core `CLONE_VM` parallel spawning)
- **0.000 ms/s** idle CPU and **0 runtime heap allocations** in steady-state supervision
- **23 ms** full orderly shutdown (50 services)

---

## Benchmark Summary (50 Supervised Services, Median)

Measured from `CLOCK_BOOTTIME` immediately before `execv("/sbin/init")` to all 50 identical daemons running in isolated Linux namespaces. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for the full 10-service & 50-service tables and methodology.

| Init System | Boot (50 svcs) | PID 1 RSS | Tree PSS | Procs | Idle CPU | Respawn | Teardown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **graninit (default, logging ON)** | **5.30 ms** | **516 KiB** | **2,177 KiB** | **51** | **0.000 ms/s** | **0.88 ms** | **23.0 ms** |
| **graninit (`output=null`)** | **6.04 ms** | **516 KiB** | **2,201 KiB** | **51** | **0.000 ms/s** | **1.01 ms** | **23.1 ms** |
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

# Boot Alpine, Debian, Arch and Fedora in QEMU under graninit (no root needed; see "Tested matrix")
python3 -I tests/vm/run_vm_tests.py

# Run full PID 1 namespace integration tests (requires root)
doas env GRANINIT_TEST_BUSYBOX=/path/to/busybox.static python3 -I tests/integration.py

# Install next to your current init (with desktop units, BLS boot entry, upgrade hooks, and systemctl shim)
doas sh scripts/install.sh --desktop --add-boot-entry --systemctl-shim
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
| **Arch Linux** | `archlinux-bootstrap` + `pacman -S linux systemd dbus util-linux iproute2 kmod` | 7.3.6-arch1-1 (mkinitcpio, systemd hook) | systemd: `systemd-udevd`, `dbus-daemon`, `agetty`, `dbus-bridge`, `logind`, `syslogd`, `systemctl` shim checks | all checks pass |
| **Fedora** | `dnf --installroot` + `kernel-core systemd systemd-udev dbus-broker NetworkManager zram-generator selinux-policy-targeted` | Fedora kernel + `dracut` (Btrfs `subvol=root` + `subvol=home`, SELinux permissive `enforcing=0`) | `systemd-udevd`, `dbus-broker`, `dbus-bridge`, `logind`, `syslogd`, `zram`, `NetworkManager`, `agetty`, `systemctl` shim checks | all checks pass |

Caveats of these runs:

- VM images test headless multi-user + D-Bus + `logind` + `NetworkManager` + `systemctl` shim; full graphical desktop login on real hardware (GPU/Wayland compositor under `plasmalogin`) is ready for trial boot via `scripts/install.sh --desktop --add-boot-entry --systemctl-shim` but not yet hardware-verified here.
- `graninit syslogd` captures `/dev/log`, `/run/systemd/journal/syslog`, and `/run/systemd/journal/socket` into `/var/log/graninit/syslog.log` (plain text, not binary `journalctl` format).
- Booted with QEMU's `-kernel`/`-initrd` and the root device on the command line, not through a boot loader.
- Debian and Arch/Fedora were built with the rootless bootstraps (`tests/vm/{debian,arch,fedora}/bootstrap.sh`). The `mkosi.conf` builds have **not** been run yet (no mkosi on the test host).

Bugs these boots found, all fixed: OpenRC scripts started their whole dependency tree behind graninit's back (a second `mdev`, `localmount`, `hwclock` ...; now run with `--nodeps`); daemons forked by oneshot scripts (OpenRC, SysV, systemd `Type=forking`) were sent `SIGTERM` at the start of shutdown, before their `exec_stop` could stop them in order; OpenRC's `/etc/conf.d/consolefont` and `keymaps` were applied with the service disabled; `setfont` failed without a controlling terminal; sysctl.d globs (`net.ipv4.conf.*.rp_filter`) and `-key` exclusions from systemd's `50-default.conf` were rejected; common `OnCalendar=` forms such as `*-*-* 6,18:00` and `Sun *-*-* 03:10:00` were not converted; a cron day-of-week range ending in `7` dropped Sunday.

Run it yourself (no root needed; uses KVM when `/dev/kvm` is accessible, else TCG):

```sh
cargo build --release
python3 -I tests/vm/run_vm_tests.py --distros alpine,debian,arch   # --verbose: every unit's log
```

Images are cached in `~/.cache/graninit-vm/` and reassembled (graninit + `import` + `mke2fs -d`) when the binary changes; serial logs go to `tests/vm/logs/<distro>.log`. The rootless builders need `curl`, `tar`, `zstd` (Arch), `mke2fs` ≥ 1.43, util-linux ≥ 2.38 `unshare --map-auto`, `newuidmap`/`newgidmap` and an `/etc/subuid` + `/etc/subgid` range for your user; with `mkosi` installed, Debian and Arch are built from `tests/vm/<distro>/mkosi.conf` instead (`--builder mkosi|rootless` to choose). A target whose builder cannot run is skipped with the missing dependency named.

### Untested / experimental

Not booted by `tests/vm`; `import` and the early-boot builtins know their layouts (unit tests with mocked trees only):

- **Ubuntu**, **Gentoo** (OpenRC or systemd), **Void** (runit, eudev, elogind), **Devuan** (SysV rc links);
- graphical desktop login on real hardware (GNOME, KDE Plasma Wayland through `logind` or `seatd`), UEFI boot through a boot loader entry written by `scripts/install.sh --add-boot-entry`;
- root on dm-crypt, LVM, mdadm, or ZFS (Fedora Btrfs `subvol=root` + `subvol=home`, zram swap, and `UUID=`/`LABEL=`/`PARTUUID=` second disks are booted in QEMU).

## Distribution compatibility

The binary needs only a Linux kernel: no libc and no distribution files beyond the ones every distribution uses (`/etc/fstab`, `/etc/hostname`, `sysctl.d`, `modules-load.d`, `vconsole.conf`, `/etc/passwd`/`/etc/group`) plus `/etc/graninit`. Where distributions differ, graninit reads the older spellings too (`/etc/modules`, Void's `/etc/rc.conf`, OpenRC's `/etc/conf.d/{hostname,keymaps,consolefont}`, `/lib/sysctl.d` on split-usr systems).

| | Arch | Debian / Ubuntu | Fedora | Alpine | Gentoo | Void |
| --- | --- | --- | --- | --- | --- | --- |
| Layout | usr-merged | usr-merged (12+) or split | usr-merged | split, BusyBox | split or merged | usr-merged |
| `import` reads | systemd units | systemd units (SysV rc links on Devuan) | systemd units | OpenRC runlevels | OpenRC runlevels (or systemd) | runit `/var/service` |
| Device manager | `systemd-udevd` | `systemd-udevd` | `systemd-udevd` | `mdev` (or eudev) | eudev or `systemd-udevd` | eudev `udevd` |
| D-Bus unit | `dbus-daemon` | `dbus-daemon` | `dbus-broker` | `dbus-daemon` | `dbus-daemon` | `dbus-daemon` + elogind |

**Installing.** `scripts/install.sh` puts graninit in `/usr/local/sbin` and changes nothing your package manager owns, so it is safe everywhere. `--import` writes units for the machine (never overwriting existing files); `--desktop` also runs `graninit import --user --system-defaults` and installs package-manager upgrade hooks (ALPM on Arch, DNF5 `actions` on Fedora when `libdnf5-plugin-actions` is present). `--systemctl-shim` symlinks `/usr/local/bin/systemctl -> ../sbin/graninit` (falling back to `/usr/bin/systemctl` when booted without graninit). `--add-boot-entry` adds a second boot menu entry with `init=/usr/local/sbin/graninit` (and `enforcing=0` on SELinux distros unless `--selinux-enforcing` is given, stripping `rhgb` unless `plymouth-quit` exists) plus `/etc/kernel/install.d/95-graninit.install`. `--uninstall` / `--rollback` cleanly reverses everything.

**`--replace-init`** links `/sbin/init`, `poweroff`, `reboot`, `halt` and `shutdown` to graninit. It checks `/etc/os-release` (`ID`/`ID_LIKE` must name one of the distributions above, or pass `--any-distro`), detects a usr-merged `/sbin` and says where the links really go, and keeps every file it replaces as `<name>.pre-graninit` (runit's `halt` also as `halt.runit`). When the machine is booted with its previous init, `poweroff`/`reboot`/`halt`/`shutdown` hand over to those copies. It never touches `/sbin/kexec` (kexec-tools). These links replace files owned by your init package (systemd-sysv, systemd-sysvcompat, runit-void, BusyBox ...); updating that package restores them, so re-run `--replace-init` afterwards. The boot entry route has no such problem.

**What graninit does not replace.** If your machine relies on any of these, add a unit for it (or keep it in the initramfs) and try one boot with `init=/usr/local/sbin/graninit` first:

- LVM/mdadm/ZFS pool import, unless the initramfs or an imported unit does them (`graninit crypttab` unlocks non-root `/etc/crypttab` volumes);
- `UUID=`/`LABEL=` in fstab resolve through `/dev/disk/by-*`, which the device manager creates: `graninit mount-local` (the `fstab` unit `import` writes) runs after it and falls back to reading the disks; the single-pass `builtin = "fstab"` needs the links to exist already;
- `journald` binary logs (`graninit syslogd` logs `/dev/log` and journal datagrams as plain text in `/var/log/graninit/syslog.log`) and `hwclock`;
- systemd sandboxing keys not mapped by `import` (noted in each converted unit's comments).

`import` converts: `ExecStart` (with `ExecStartPre`/`ExecStartPost`/`ExecReload` and `+` root hooks, `$VAR` expansion, `%t`/`%h`/`%u`/`%U`), `ExecStop`, `Type` (`forking` with `PIDFile=`, `dbus` with `BusName=`, `notify`, `oneshot`, `simple`), `After`/`Before`/`Requires`/`Wants`, `User`/`Group`/`DynamicUser`, `Environment`/`EnvironmentFile`, `Restart`/`RestartSec`, `OOMScoreAdjust`, `Limit*`, cgroup limits & `Delegate=`, `KillMode`/`KillSignal`, `RuntimeDirectory=` (`create_dirs` with modes), `ConditionPathExists=`, `.socket` units (including abstract and netlink), and `.timer` `OnCalendar=`/`OnUnitActiveSec=`/`RandomizedDelaySec=`/`Persistent=`. runit services keep their `run` scripts (their `sv check` lines become `needs`); OpenRC and SysV services are started and stopped through their scripts (OpenRC with `--nodeps`, so `openrc-run` does not start their dependencies behind graninit's back), with `depend()`/LSB headers turned into ordering.

The benchmark setup scripts in `bench/` build Void, Alpine and Debian roots.
