# Daily-Driving graninit on Linux

`graninit` is designed to be safe to adopt incrementally — you can test it on a single boot without replacing your existing `/sbin/init`, verify every unit offline with `graninit check`, and fall back to your distro's init at any time.

---

## 1. Build & Verify

```sh
cargo build --release
./target/x86_64-unknown-none/release/graninit selftest
```

Every check in `selftest` exercises the raw x86_64 Linux syscall wrappers (`clone_vfork`, `epoll`, `signalfd`, `SOCK_SEQPACKET`, `SO_PEERCRED`, `statfs`, `getdents64`, etc.) on your running kernel.

## 2. Install and Generate Units (Non-Destructive)

```sh
doas sh scripts/install.sh --import
```

This installs `/usr/local/sbin/graninit` (and `graninitctl`) **without touching `/sbin/init`** or anything else your package manager owns, then runs `graninit import`, which writes units for this machine into `/etc/graninit/services.d/` (only files that do not exist yet):

- `00-early.gran`: fstab (with `fsck` by pass number), hostname, sysctl, `lo`, kernel modules and the console keymap/font
- `10-devices.gran`: `systemd-udevd`, eudev's `udevd` or BusyBox `mdev`, plus coldplug
- `20-system.gran`: the system D-Bus (and elogind where installed); units that need it start once it accepts connections
- `50-<name>.gran`: each service your current init enables (systemd units, runit services, OpenRC or SysV scripts)
- `30-network-online.gran`, when one of those services orders itself after `network-online.target`: a oneshot that ends once there is a default route (`graninit wait-online`, or `nm-online` with NetworkManager), or after 30 s
- `graninit.conf`, with the getty program filled in

Every program path in them is absolute and was found on this system, so boot never searches `$PATH`. Run `graninit import --dry-run` to see what it would write first; the comments in each file say what could not be translated.

## 3. Review & Validate

Read the generated units (especially the `NOTE:` comments), adjust what you need, then:

```sh
graninit check
```

Fix anything it reports until it prints `OK: ... units, ... started at boot`. The hand-written templates in `examples/services.d/` show more options.

## 4. Safe Single-Boot Trial

`install.sh --add-boot-entry` adds a permanent second menu entry for this (a copy of your systemd-boot / BLS entry, or a GRUB script that repeats your Linux entries). Otherwise, at your bootloader menu (GRUB / systemd-boot / Limine / rEFInd), edit the kernel command line for **one boot** and append:

```text
init=/usr/local/sbin/graninit
```

Once booted:

```sh
graninit status
graninit analyze
graninit logs dbus -n 30
graninit stats
```

To edit or add services on the fly without rebooting:

```sh
# After editing /etc/graninit/services.d/*.gran
doas graninit daemon-reload
doas graninit start my-new-service
```

To shut down or reboot cleanly:

```sh
doas graninit poweroff
doas graninit reboot
```

## 5. Rescue Mode & Safety Nets

- **Rescue boot**: append `graninit.rescue` (or `single`) to the kernel command line to start only `rescue = true` units and a rescue shell on `/dev/console`.
- **Empty/broken config**: if no units can start, `graninit` automatically launches `rescue-sh` on `/dev/console`.
- **Panic isolation**: PID 1's panic handler logs to `/dev/console` and `/dev/kmsg` and drops into an orphan-reaping loop instead of causing a kernel panic.
- **Zero runtime allocations**: PID 1 seals its heap immediately after boot (`graninit stats` reports `runtime_allocs=0`), so steady-state supervision cannot fail with OOM.

## 6. Making graninit Your Default `/sbin/init`

The boot menu entry from `--add-boot-entry` is the safest way to boot graninit every day: package updates never undo it and your distribution's entry stays one menu choice away. To replace `/sbin/init` itself once you are happy with your trial boots:

```sh
doas sh scripts/install.sh --replace-init
```

This installs `/sbin/graninit` and points `/sbin/init`, `/sbin/poweroff`, `/sbin/reboot`, `/sbin/halt`, and `/sbin/shutdown` at it, keeping each previous file as `<name>.pre-graninit` (on usr-merged systems `/sbin` is `/usr/bin`, and the installer says so). Booted with the previous init, `poweroff` and friends hand over to those copies. It does not touch `/sbin/kexec` (kexec-tools): to kexec, load a kernel with `kexec -l` and run `reboot --kexec`.

It refuses on a distribution it does not know (see `/etc/os-release`) unless given `--any-distro`, and your init package (systemd-sysv, runit-void, BusyBox ...) restores its files when it is updated, after which you re-run it. Read [Distribution compatibility](../README.md#distribution-compatibility) for what graninit does not replace.
