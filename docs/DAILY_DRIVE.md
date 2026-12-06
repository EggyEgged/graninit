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

---

## 7. Desktop session and seat handoff

A desktop needs three things from the init system: a *seat manager* (a compositor gets its GPU and input devices from it), a *session* (a runtime directory `/run/user/UID`, a user bus), and the user's own services (PipeWire, portals). graninit provides the supervisor for the third (`graninit --user`) and starts the daemons for the first two; the login manager and PAM glue are the distribution's.

### Seat manager: seatd or elogind (one of them)

`graninit import` writes a `seatd` unit when `seatd` is installed (with `-g seat`, `_seatd` or `video`, whichever group exists: users must be members), and starts it at boot unless elogind is installed too, in which case it is left for you to choose (`boot = false`). With elogind (`20-system.gran`) there is nothing to add; use a display manager (`sddm`, `gdm`) or a greeter that talks to logind. `greetd` and `turnstile` are written, but not started at boot, when installed. Examples for both stacks: `examples/services.d/30-desktop.gran`.

### The user's supervisor: `graninit --user`

```sh
graninit --user                      # the supervisor (one per user; refuses root)
graninit --user status               # any command, talking to it
graninit --user import-env WAYLAND_DISPLAY XDG_CURRENT_DESKTOP DBUS_SESSION_BUS_ADDRESS
graninit --user start xdg-desktop-portal
graninit --user logs pipewire
graninit --user exit                 # stop the session's services and end
```

* Files: `$XDG_CONFIG_HOME/graninit/{graninit.conf,services.d,overrides.d}` (default `~/.config/...`) and `/etc/graninit/user/services.d`; logs in `$XDG_STATE_HOME/graninit/logs`; control socket `$XDG_RUNTIME_DIR/graninit/control` (the directory is `0700`, the socket `0600`, and the client refuses an answer from anyone but the user).
* It is a supervisor like PID 1's, without PID 1's duties: no mounts, no reboot, no gettys or rescue shell. It adopts orphans of its services (subreaper). When it ends (`exit`, `SIGTERM`, `SIGHUP`) it stops its services in reverse order and signals **only its own children**: nothing else of the user's is ever touched.
* Units inherit `HOME USER LOGNAME SHELL LANG PATH XDG_* WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS` and the like from what started it, nothing else. `import-env KEY=VALUE` (or a bare `KEY`, taken from the client's environment) adds variables for the units started from then on; at most 64, values up to 4 KiB.
* Unit files are the same `.gran` files. `examples/user/services.d/` has the session bus, PipeWire with WirePlumber and PipeWire-Pulse, and the desktop portals; each is skipped (not failed) where its program is not installed.

### Who starts `graninit --user`

Whatever starts your session, once `$XDG_RUNTIME_DIR` exists:

* **elogind** makes the directory (`pam_elogind.so`); start `graninit --user` from the session's startup (a compositor wrapper, `~/.profile`, or a `.desktop` session file: `exec graninit --user` in the background, then the compositor).
* **turnstile** (`pam_turnstile.so`) makes the directory and runs a per-user service manager at login; its `none` backend can run a script that does `graninit --user &`. Check turnstile's documentation for your version: graninit only needs the supervisor to be started once per session with `XDG_RUNTIME_DIR` set.
* A second `graninit --user` for the same user is refused ("already running"), so starting it from several places is harmless.

Not yet tested on real hardware — ready for trial boot on Fedora 45 (KDE Plasma Wayland / `plasmalogin`) and Arch Linux. What is tested in QEMU and namespaces is the user supervisor (`graninit --user`, permissions, `import-env`, `%t` sockets, ending a session without touching other processes), `graninit logind` (`org.freedesktop.login1`), `graninit dbus-bridge` (`org.freedesktop.systemd1`), `graninit syslogd`, `systemctl` shim, and unit import.

### Fedora & Arch Drop-In Desktop Quickstart

1. **Install side-by-side (non-destructive)** — builds units for both PID 1 and `--user` sessions, adds a secondary BLS boot entry, installs upgrade hooks, and places the `systemctl` compatibility shim in `/usr/local/bin/systemctl` without touching `/sbin/init` or `/usr/bin/systemctl`:

```sh
cargo build --release
sudo sh scripts/install.sh --desktop --add-boot-entry --systemctl-shim
```

What this installs:
- `/usr/local/sbin/graninit` (and `graninitctl`) + `/usr/local/bin/systemctl -> ../sbin/graninit`
- `/etc/graninit/services.d/` (`graninit import`) and `/etc/graninit/user/services.d/` (`graninit import --user --system-defaults` for `dbus-session`, `dbus-bridge`, PipeWire, WirePlumber, portals, and desktop user units), including `graninit logind`, `graninit dbus-bridge`, and `graninit syslogd`
- A secondary Boot Loader Specification entry (`*-graninit.conf`) with `rhgb` stripped unless a `plymouth-quit` unit is present
- `/etc/kernel/install.d/95-graninit.install` (using `/etc/graninit/boot-entry.conf`) to maintain the `*-graninit.conf` entry across kernel updates, plus `/etc/pacman.d/hooks/90-graninit.hook` on Arch or `/etc/dnf/libdnf5-plugins/actions.d/90-graninit.actions` on Fedora (when `libdnf5-plugin-actions` is installed)

2. **First boot on Fedora (SELinux permissive mode)**:
   When `/etc/selinux/config` is present, `install.sh` labels `/usr/local/sbin/graninit` as `init_exec_t` (via `chcon` and `semanage fcontext` when available) and appends `enforcing=0` (never `selinux=0`) to the secondary BLS entry so the targeted policy loads and files stay labeled while running in permissive mode.
   After booting the `(graninit)` menu entry, inspect any AVC denials before tightening policy:

```sh
dmesg | grep -i avc
ausearch -m avc -ts boot
```

   Once clean, graduate to enforcing mode by regenerating the entry with `--selinux-enforcing` (or removing `enforcing=0` from `/boot/loader/entries/*-graninit.conf` after removing the old `-graninit.conf` entry):

```sh
sudo rm -f /boot/loader/entries/*-graninit.conf
sudo sh scripts/install.sh --add-boot-entry --selinux-enforcing
```

3. **`systemctl` shim behavior**:
   `/usr/local/bin/systemctl` talks to `graninit` (or `graninit --user` when `--user` is passed) whenever its control socket exists (`/run/graninit/control` or `$XDG_RUNTIME_DIR/graninit/control`). When booted under systemd (no `graninit` control socket), it transparently `execve`s `/usr/bin/systemctl` (falling back to `/bin/systemctl`) after verifying `(st_dev, st_ino)` differs from `/proc/self/exe` so self-exec loops cannot happen.

4. **Instant rollback**:
   Pick the stock distribution entry in the boot menu at any time, or remove `graninit`, the shim, hooks, and secondary boot entries cleanly (preserving `/etc/graninit` unless `--purge-config` is added):

```sh
sudo sh scripts/install.sh --uninstall
```

### `.socket` units

`graninit import` turns an enabled systemd `.socket` unit into `sockets = [...]` on its service (`ListenStream`, `ListenDatagram`, `ListenSequentialPacket`, `ListenFIFO`, `ListenNetlink`, `SocketMode`, `SocketUser`, `SocketGroup`, `FileDescriptorName`, and abstract `unix:@...` sockets), so socket-activated services such as CUPS and `systemd-udevd` keep starting on demand. `Accept=yes` and listening on a hostname are skipped with a note.
