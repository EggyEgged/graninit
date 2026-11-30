# Daily-Driving graninit on Linux

`graninit` is designed to be safe to adopt incrementally — you can test it on a single boot without replacing your existing `/sbin/init`, verify every unit offline with `graninit check`, and fall back to your distro's init at any time.

---

## 1. Build & Verify

```sh
cargo build --release
./target/x86_64-unknown-none/release/graninit selftest
```

Every check in `selftest` exercises the raw x86_64 Linux syscall wrappers (`clone_vfork`, `epoll`, `signalfd`, `SOCK_SEQPACKET`, `SO_PEERCRED`, `statfs`, `getdents64`, etc.) on your running kernel.

## 2. Install Binary & Example Units (Non-Destructive)

```sh
doas sh scripts/install.sh --examples
```

This installs `/usr/local/sbin/graninit` (and `graninitctl`) and copies starter templates to `/etc/graninit/` **without touching `/sbin/init`**.

## 3. Tailor `/etc/graninit/services.d/` to Your Machine

Inspect the starter units in `/etc/graninit/services.d/`:
- `00-early.gran`: zero-fork builtins (`fstab`, `hostname`, `sysctl`, `lo`)
- `10-udev.gran`: `udevd` + `udev-trigger`
- `20-system.gran`: `dbus`, `elogind`, `sshd`, `chronyd`
- `30-desktop.gran`: `NetworkManager`, `dhcpcd`, `sddm`

Check your installed binary paths and validate everything offline before booting:

```sh
graninit check
```

Fix any missing binary paths or dependency typos reported by `graninit check` until it prints `OK: ... units, ... started at boot`.

## 4. Safe Single-Boot Trial

At your bootloader menu (GRUB / systemd-boot / Limine / rEFInd), edit the kernel command line for **one boot** and append:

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

Once you are happy with your trial boots:

```sh
doas sh scripts/install.sh --replace-init
```

This installs `/sbin/graninit` and symlinks `/sbin/init`, `/sbin/poweroff`, `/sbin/reboot`, `/sbin/halt`, and `/sbin/shutdown` to it. It does not touch `/sbin/kexec` (kexec-tools): to kexec, load a kernel with `kexec -l` and run `reboot --kexec`.

`--replace-init` targets Void Linux and Granola Linux and refuses elsewhere unless given `--any-distro`. Read [Distribution compatibility](../README.md#distribution-compatibility) for what it replaces, which runit boot steps graninit does not perform, and why a runit-void package update undoes the switch.
