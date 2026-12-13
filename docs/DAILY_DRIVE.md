# Daily-Driving graninit on Linux

`graninit` is designed to be safe to adopt incrementally — you can test it on a single boot without replacing your existing `/sbin/init`, verify every unit offline with `graninit check`, and fall back to your distro's init at any time.

---

## 1. Build & Verify

```sh
cargo build --release
cargo test --workspace --lib --target x86_64-unknown-linux-gnu
./target/x86_64-unknown-none/release/graninit --version
./target/x86_64-unknown-none/release/graninit-compat --version
```

## 2. Zero-Touch Dual-Boot Install (Non-Destructive)

```sh
sudo sh scripts/install.sh
```

This installs `/usr/local/sbin/graninit`, `/usr/local/libexec/graninit-compat`, and dual-boot `/usr/local/bin/{systemctl,journalctl,loginctl}` wrappers (which pass through to `/usr/bin/*` under `systemd`), imports your system and user units into `/etc/graninit/`, and adds a visible `(graninit)` bootloader entry **without touching `/sbin/init`** or any package-owned file. Run `sudo sh scripts/install.sh --uninstall` at any time to roll back completely.

## 3. Review & Validate

```sh
graninit check
```

Fix anything it reports until it prints `OK: ... units, ... started at boot`.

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

It refuses on a distribution it does not know (see `/etc/os-release`) unless given `--any-distro`, and your init package (systemd-sysv, runit-void, BusyBox ...) restores its files when it is updated, after which you re-run it.
