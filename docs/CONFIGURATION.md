# graninit Configuration Reference

`graninit` reads `/etc/graninit/graninit.conf` for global settings and every `*.gran` file in its `services_dir` directories (default `/etc/graninit/services.d`) in lexicographical order.

The syntax is a strict subset of TOML (`[section]`, `key = value`, basic/literal strings, integers, booleans, arrays, inline tables, and `#` comments). **Unknown keys are rejected** so typos cannot silently disable a setting.

---

## Global Configuration (`/etc/graninit/graninit.conf`)

### `[graninit]`

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `log_dir` | string | `"/var/log/graninit"` | Directory for `graninit.log` and per-unit `<name>.log` files |
| `log_max_bytes` | int | `8388608` (8 MiB) | Maximum size of a log file (units' and `graninit.log`) before it is rotated. At least 4096 |
| `log_keep` | int | `1` | Rotated archives kept per log: `<name>.log.1` (newest) ... `<name>.log.N`, `0`..`32`. `0` keeps none: the full log is dropped. Both settings can also be given per unit |
| `ctrl_alt_del` | string | `"reboot"` | Action on `SIGINT` (Ctrl-Alt-Del): `"reboot"`, `"poweroff"`, or `"ignore"`. PID 1 turns off the kernel's own immediate reset at boot, so the key always comes here (an orderly shutdown) |
| `shutdown_timeout_ms` | int | `5000` | Grace period after `SIGTERM` before `SIGKILL` during shutdown |
| `final_timeout_ms` | int | `1000` | After the ordered steps (services, `exec_stop`, hooks): how long the processes left get after `SIGTERM`, and then after the final `kill(-1, SIGKILL)` |
| `hook_timeout_ms` | int | `15000` | Per-hook timeout for executables in `/etc/graninit/shutdown.d` |
| `mounts` | bool | `true` | Mount `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/run` if absent |
| `cgroup2` | bool | `true` | Mount unified cgroup v2 on `/sys/fs/cgroup` if absent |
| `services_dir` | string \| array | `["/etc/graninit/services.d"]` | Directories containing `*.gran` unit files |
| `quiet` | bool | `false` | Suppress routine boot/shutdown progress on `/dev/console` |
| `watchdog_sec` | int | `0` (off) | Keep the hardware watchdog `watchdog_device` (default `/dev/watchdog`) armed with this timeout and pet it every half of it. A driver that loads after boot is waited for a minute. Disarmed (the magic close) at an orderly shutdown; not in a `--user` session |
| `sandbox_mount_setattr` | bool | `true` | Make mount trees read-only with `mount_setattr(2)` (Linux 5.12); `false` (or an older kernel) uses `/proc/self/mountinfo`, mount by mount |
| `sandbox_openat2` | bool | `true` | Open sandbox paths with `openat2(2)` and `RESOLVE_NO_SYMLINKS` (Linux 5.6); `false` (or an older kernel) walks them component by component. Either way a path with a symlink in it is refused | 
| `default_target` | string | — | A [target](#targets-hooks-conditions-and-sockets) started at boot, with what it needs and wants, in addition to the units marked `boot` (not in rescue mode). `graninit.unit=NAME` on the kernel command line overrides it |
| `debug` | bool | `false` | Record every spawn, exit, timer, and shutdown transition in `graninit.log` |

### `[getty]`

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `ttys` | array | `["tty1", ..., "tty6"]` | Virtual consoles managed by `graninit` |
| `serial` | array | `[]` | Serial console specs (`"ttyS0"`, `"ttyS0,115200"`, `"ttyS0,115200,vt100"`) |
| `program` | string | *(searched at boot)* | Absolute path of the getty. Unset, PID 1 looks for `agetty`, `getty`, `fgetty`, then BusyBox in the standard directories at every boot; `graninit import` fills it in so it does not have to |
| `command` | array | *(per program)* | Custom command template with `%d` (path), `%n` (name), `%b` (baud), `%T` (term). Default: `agetty --noclear tty1 38400 linux`, `getty 38400 tty1 linux` (BusyBox order, which agetty also accepts), `fgetty tty1` |

### `[env]`

Key-value pairs inherited by all spawned services (`PATH` defaults to `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin` if omitted).

---

## Unit Files (`/etc/graninit/services.d/*.gran`)

One or more `[unit-name]` sections per file. Unit names may contain ASCII alphanumerics and `@ . _ - +` (max 64 bytes, cannot start with `.`).

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `type` | string | `"daemon"` | `"daemon"` (long-running supervised process), `"oneshot"` (runs to exit 0) or `"target"` (a milestone, no process: see below) |
| `exec` | array | — | Command and arguments (direct `execve`, no shell). A program without `/` is looked up once when the configuration loads, in the unit's `PATH` then `/usr/lib/systemd` and `/lib/systemd`; absolute paths (what `graninit import` writes) skip that |
| `exec_stop` | array | — | Optional teardown command run in reverse start order during shutdown |
| `log_max_bytes`, `log_keep` | int | *(global)* | This unit's own rotation settings (see `[graninit]`) |
| `builtin` | string | — | Work done by PID 1 itself: `"remount-rw"`, `"fstab"`, `"fstab-root"`, `"hostname"`, `"sysctl"`, `"linkup"`; or with a background helper: `"modules"`, `"vconsole-keymap"`, `"vconsole-font"` (see [Early boot](#early-boot-builtins)) |
| `program` | string | *(searched)* | Helper of a `modules` / `vconsole-*` builtin (`modprobe`, `loadkeys`, `setfont`). Unset, it is searched for only when there is something to do |
| `device` | string | — | Network interface name (required when `builtin = "linkup"`) |
| `env` | inline table | `{}` | Per-unit environment variables (override `[env]` and `env_file`) |
| `env_file` | string \| array | `[]` | Environment file(s) (`KEY=VALUE`); prefix `-` to ignore missing files |
| `chdir` | string | — | Working directory for the service. Entered after the sandbox's mounts, so a relative path cannot write through a read-only tree |
| `create_dirs` | string \| array | `[]` | Absolute directories created (mode `0755`, or `{ path = "...", mode = "0750" }`, owned by `user`) before every start, like systemd's `RuntimeDirectory=`. Entries under `/var/run` and `/var/lock` are made in `/run` and `/run/lock` when those are the usual symlinks. No other component may be a symlink: a path through one is refused and logged, so a service user cannot redirect the ownership change |
| `user` | string | — | Run as user from `/etc/passwd` (also loads supplementary groups from `/etc/group`) |
| `group` | string | — | Override primary group from `/etc/group` |
| `dynamic_user` | bool | `false` | Allocate an ephemeral unprivileged UID/GID for the service (and own `create_dirs` by it) instead of a static `/etc/passwd` account |
| `umask` | string | — | Octal file mode creation mask, e.g. `"0022"` or `"0077"` |
| `limit_nofile` | int \| `"unlimited"` | — | `RLIMIT_NOFILE` (open files) |
| `limit_nproc` | int \| `"unlimited"` | — | `RLIMIT_NPROC` (processes) |
| `limit_memlock` | int \| `"unlimited"` | — | `RLIMIT_MEMLOCK` (locked memory bytes) |
| `limit_core` | int \| `"unlimited"` | — | `RLIMIT_CORE` (core dump size) |
| `limit_as` | int \| `"unlimited"` | — | `RLIMIT_AS` (virtual address space) |
| `nice` | int | — | Scheduling priority (`-20..=19`) |
| `oom_score_adj` | int | `0` | OOM killer score adjustment (`-1000..=1000`). PID 1 runs at `-1000` and the kernel passes that on to children, so every process graninit starts writes this value (default `0`) before dropping privileges. A failed write is logged; the service still starts. |
| `needs` | string \| array | `[]` | Hard dependencies: must be active first; failed dep fails this unit |
| `wants` | string \| array | `[]` | Pulled in when this unit starts, but a failure (or absence) of one does not fail it. On a target they are also waited for |
| `wanted_by` | string \| array | `[]` | Targets that pull this unit in (it should have `boot = false`) |
| `binds_to` | string \| array | `[]` | Like `needs`, and this unit is stopped when one of them stops or fails |
| `conflicts` | string \| array | `[]` | Units that cannot run together with this one: starting either stops the other (it waits for them to be down) |
| `exec_pre` | array of commands | `[]` | Run one after the other before `exec`: `[["/usr/sbin/nginx", "-t"]]`. A failure fails the unit; prefix `-` ignores failure (`"-/bin/x"`), `+` runs the hook as root without dropping to `user` or entering the service sandbox (`"+/bin/x"`), and both can be combined |
| `exec_post` | array of commands | `[]` | Run once the unit is ready, before what waits for it is released. A failure stops the unit; supports `-` and `+` prefixes |
| `exec_reload` | array | — | What `graninit reload` runs instead of sending `SIGHUP`; supports `-` and `+` prefixes |
| `condition_path_exists` | string \| array | `[]` | Every path must exist (`"!/path"`: must not), or the unit is *skipped*: stopped, not failed, and what needs it still starts |
| `condition_virtualization` | string | — | `"true"` (any VM or container), `"false"` (real hardware), `"vm"` or `"container"`; otherwise skipped |
| `sockets` | array of tables | `[]` | Sockets PID 1 binds and passes to the unit (see below) |
| `on_demand` | bool | `true` | With `sockets`: start the unit when something connects, not at boot |
| `no_new_privs` | bool | on with any key below | `PR_SET_NO_NEW_PRIVS`: the process and its children can never gain privileges (setuid files, file capabilities) |
| `cap_bounding` | array | — | Capabilities (`"CAP_NET_BIND_SERVICE"`) the process and its children can ever have; `[]` drops all. Unset: unchanged |
| `cap_ambient` | array | `[]` | Capabilities kept across the switch to `user` (a service that is not root and binds port 443); must be in `cap_bounding` |
| `private_tmp` | bool | `false` | A private `tmpfs` on `/tmp` (and `/var/tmp`, if that is a directory) |
| `protect_system` | bool \| string | `false` | `true`: `/usr`, `/boot`, `/efi` read-only; `"full"`: also `/etc`; `"strict"`: everything except `/dev`, `/proc`, `/sys`, `/run`, `create_dirs`, `read_write_paths` (and `/tmp` with `private_tmp`) |
| `read_only_paths`, `read_write_paths` | array | `[]` | Read-only trees, and writable ones inside what `protect_system` made read-only (a mount that was read-only before the sandbox stays so, inside the hole too). A path that does not exist is skipped; one with a symbolic link anywhere in it (the last component too) fails the unit |
| `watchdog_ms` | int | — | The service must send `WATCHDOG=1` to `$NOTIFY_SOCKET` at least this often (100 ms or more); it gets `WATCHDOG_USEC` and `WATCHDOG_PID`. Silence, or `WATCHDOG=trigger`, stops it and, unless `restart = "never"`, starts it again |
| `persistent` | bool | `false` | With `cron`: a run missed while the machine was off happens at boot (the time of the last run is kept in `/var/lib/graninit/timers/NAME`, or `$XDG_STATE_HOME/graninit/timers/` in a user session). Not on a clock that was never set (before 2020-09-13), and not for a unit with no stamp yet |
| `timezone` | string | `"local"` | `cron` is read in the time of `/etc/localtime` (TZif v1-v3 with the POSIX rule for later years; UTC if there is none) or, with `"utc"`, UTC. A time the clocks skip is not run that day; one they repeat runs once, the first time |
| `after` | string \| array | `[]` | Soft ordering: wait until listed units settle (active, stopped, or failed) |
| `before` | string \| array | `[]` | Inverse of `after` |
| `restart` | string | `"always"` | `"always"`, `"on-failure"`, or `"never"` |
| `restart_delay_ms` | int | `0` | Base delay before restarting a daemon |
| `settle_ms` | int | `1000` | Exits sooner than this count toward crash-loop backoff |
| `burst` | int | `2` | Rapid exits tolerated before exponential backoff engages |
| `backoff_ms` | int | `50` | Initial exponential backoff delay |
| `max_backoff_ms` | int | `1000` | Maximum exponential backoff delay |
| `stop_signal` | string | `"TERM"` | Stop signal (`HUP`, `INT`, `QUIT`, `USR1`, `USR2`, `TERM`) |
| `stop_timeout_ms` | int | `5000` | Time after `stop_signal` before escalating to `SIGKILL` |
| `kill_mode` | string | `"group"` | `"group"` (`-pgid`; members of the group that outlive the main process get until `stop_timeout_ms`, then `SIGKILL`), `"process"` (main PID only), `"cgroup"` (whole subtree, nested cgroups included; `SIGKILL` through `cgroup.kill`, other signals with the cgroup briefly frozen so no PID can be reused in between), or `"mixed"` |
| `cgroup` | bool | *(auto)* | Isolate unit in `/sys/fs/cgroup/graninit.slice/<unit>` (auto-enabled when limits/cgroup kill are set) |
| `cgroup_delegate` | bool | `false` | Enables available controllers on `/sys/fs/cgroup/graninit.slice/<unit>/cgroup.subtree_control` and places the service inside a `<unit>/service` leaf cgroup (e.g. for `dockerd`/`containerd`). Cgroup setup is fail-open: errors are logged and the unit runs without a cgroup |
| `memory_max` | int \| string | — | Cgroup v2 hard memory cap (e.g. `"512M"`, `"4G"`, `"max"`) |
| `memory_high` | int \| string | — | Cgroup v2 soft memory throttle threshold |
| `cpu_quota` | string | — | Cgroup v2 `cpu.max` quota percentage (e.g. `"50%"`, `"200%"`, `"max"`) |
| `cpu_weight` | int | — | Cgroup v2 `cpu.weight` share (`1..=10000`) |
| `pids_max` | int \| `"max"` | — | Cgroup v2 max tasks/processes in the unit |
| `every` | string | — | Run periodically on a monotonic interval (e.g. `"30s"`, `"5m"`, `"1h"`); non-overlapping |
| `cron` | string | — | Run on a 5-field cron schedule or `@hourly`/`@daily`/`@weekly`/`@monthly` |
| `jitter_ms` | int \| string | `0` | Random delay (0 up to `jitter_ms` ms) added to `cron` or `every` schedules (`RandomizedDelaySec=`) |
| `on_boot` | bool | *(true for `every`, false for `cron`)* | Also run immediately during boot for scheduled units |
| `ready` | string | `"spawn"` | `"spawn"` (ready on spawn), `"notify"` (fd 3 pipe or `NOTIFY_SOCKET` `READY=1` datagram; `NOTIFY_SOCKET` belongs to the service user, mode `0600`), `"dbus"` (ready once `bus_name` is acquired via `dbus-bridge`), or `"forking"` (waits for launcher exit 0, then adopts `MAINPID`, `pid_file`, or the sole PID in its cgroup; requires cgroups) |
| `pid_file` | string | — | Absolute path to the main PID file when `ready = "forking"` |
| `bus_name` | string | — | D-Bus well-known name waited on when `ready = "dbus"` (required for `"dbus"`) |
| `ready_timeout_ms` | int | `10000` | Fallback timeout for `ready = "notify"`: after it, the unit is logged as not ready and treated as up |
| `hook_timeout_ms` | int | `30000` | How long an `exec_pre`, `exec_post` or `exec_reload` command may run (`0`: for ever). After it the command's process group is killed and the command counts as failed (as done, if its program has a `-` before it) |
| `output` | string | `"log"` | `"log"` (timestamped file), `"console"`, `"null"`, or `"inherit"` |
| `tty` | string | — | Controlling terminal (e.g. `"tty1"` or `"/dev/console"`) |
| `boot` | bool | `true` | Start automatically during normal boot |
| `rescue` | bool | `false` | Start automatically in rescue mode (`single` / `graninit.rescue`) |

---

## Targets, hooks, conditions and sockets

**Targets.** `type = "target"` is a milestone with no process and no descriptors. It is active when what it `needs` is active and what it `wants` and is ordered `after` has settled; a failed `wants` does not fail it. `graninit start multi-user.target` brings up everything it pulls in (transitively), and stopping it stops nothing else. `graninit import` writes `01-targets.gran` with `local-fs.target`, `basic.target`, `network-online.target`, `multi-user.target` (wanting every imported service) and `graphical.target`, all with `boot = false`; set `default_target = "multi-user.target"` or boot with `graninit.unit=multi-user.target` to start one. A section name may contain dots (`[multi-user.target]`).

**Helper commands.** `exec_pre` run before the process (a failure fails the unit, so `nginx -t` keeps a broken configuration from replacing a working server), `exec_post` after it is ready, `exec_reload` for `graninit reload`. They run as the unit's user, with its environment, limits and directory, and write to its log (without timestamps). Stopping the unit abandons a helper in progress. `binds_to` stops a unit when what it is bound to stops or fails; `graninit restart` of that unit restarts the bound ones with it (they wait for it to be up). Helper commands are not handed the sockets, so they get no `LISTEN_*` variables.

**Conditions.** A unit whose condition does not hold is shown as `stopped (skipped: condition not met)`. It is no failure: dependents that `need` it start. `condition_virtualization` looks at the machine once, at boot.

**Socket activation** (`sd_listen_fds(3)`):

```toml
[cupsd]
exec = ["/usr/sbin/cupsd", "-f"]
sockets = [
  { listen = "unix:/run/cups/cups.sock", mode = "0666", name = "cups" },
  { listen = "tcp:127.0.0.1:631" },
  { listen = "tcp6:[::1]:631", ipv6_only = true },
  { listen = "fifo:/run/cups/cmd", mode = "0600" },
]
```

`listen` is `unix:`, `unixgram:`, `unixseq:` plus an absolute path or `@abstract` name (e.g. `unix:@/tmp/.X11-unix/X0`), `fifo:` plus an absolute path, `tcp:`/`udp:` plus `a.b.c.d:port`, `tcp6:`/`udp6:` plus `[addr]:port`, or `netlink:<proto>:<groups>` (e.g. `netlink:kobject-uevent:1`); `mode` (octal string, default `"0666"`) and optional `user`/`group` apply to socket and FIFO files; `name` (default: the unit name) is what `LISTEN_FDNAMES` says. At most 13 per unit. PID 1 creates them (and the directories, never through a symlink) at boot, shows the unit as `listening`, and starts it when something connects or writes. The process gets them as fds 3, 4, ... with `LISTEN_PID`, `LISTEN_FDS` and `LISTEN_FDNAMES` set. PID 1 keeps the sockets while the service is down or restarting, so clients queue instead of being refused. A unit that stops listens again (`mask` it to keep it down); one that ends within `settle_ms` of starting (without having taken what woke it, say) is not listened for at once: after `burst` such ends the wait doubles from `backoff_ms` up to `max_backoff_ms`, as for a crashing service. With `on_demand = false` the unit starts at boot as usual and only the sockets outlive it. `ready = "notify"` together with `sockets` uses `NOTIFY_SOCKET` only: fd 3 is the first socket, not the readiness pipe. A socket that cannot be bound (the address is in use, a file is in the way) fails the unit; a reload tries again. One process per connection (`socket_accept = true`) is not supported. `graninit import` converts enabled systemd `.socket` units into `sockets = [...]` on the matching service.

In `--user` sessions, unit paths and values (`exec`, `exec_stop`, `exec_pre`, `exec_post`, `exec_reload`, `chdir`, `env`, `create_dirs`, `pid_file`, `condition_path_exists`, and `unix:`/`unix:@` socket addresses) expand `%t` (`$XDG_RUNTIME_DIR`), `%h` (`$HOME`), `%u` (user name), `%U` (numeric UID), and `%%`.

---

## Sandboxing, watchdogs and timers

A unit with `no_new_privs`, capabilities, `private_tmp`, `protect_system` or `read_only_paths` is started in a mount namespace of its own, made a slave of the host's before anything is mounted, outside the boot pool. `protect_system = "strict"` makes the whole tree read-only with `mount_setattr(2)` and `AT_RECURSIVE` (a bind mount remounted read-only would leave submounts writable), then binds the writable holes over themselves. It needs PID 1's privileges: a `--user` supervisor cannot start such a unit, and the unit fails with "cannot set up its sandbox". `/` must be a mount's root, as it is for PID 1; in a chroot the unit refuses to start rather than risk mounting through a shared parent.

`graninit import` maps `NoNewPrivileges=`, `CapabilityBoundingSet=` (including `~`), `AmbientCapabilities=`, `PrivateTmp=`, `ProtectSystem=`, `ReadOnlyPaths=`, `ReadWritePaths=`, `WatchdogSec=` and, for timers, `Persistent=` and local time (`OnCalendar=... UTC` becomes `timezone = "utc"`). Services whose unit files had `ProtectSystem=strict` really are strict now: what they write must be in `StateDirectory=`/`RuntimeDirectory=`/`ReadWritePaths=`.

---

## Drop-ins and masks

A unit file is never edited to change a setting: layers are applied over it, key by key, in this order (later wins):

1. the unit in `<services_dir>/*.gran`;
2. `<services_dir>/<unit>.d/*.conf`, by file name;
3. `/etc/graninit/overrides.d/<unit>.d/*.conf`, by file name (the administrator's layer).

A drop-in holds either `[<unit>]` and its keys or the keys alone. A scalar or array **replaces** the earlier value, `key = []` clears a list, an inline table (`env = { B = "2" }`) is merged entry by entry and `env = {}` clears it. A drop-in with an error is reported and skipped; the unit stays as the layers before it made it. They are read at boot and by `graninit daemon-reload`.

A unit is **masked** by `/etc/graninit/overrides.d/<unit>.mask` (a link to `/dev/null`, or an empty file) or by `graninit.mask=` on the kernel command line: it is never started, `graninit status` shows `failed (masked)`, and what `needs` it fails.

---

## Early boot builtins

These read the files every distribution uses and fall back to the older per-distribution ones. Missing configuration costs one failed `open()` and no process.

| Builtin | What it does |
| --- | --- |
| `fstab-root` | Only the `/` line of `/etc/fstab`: remount (and `fsck`, as below), what must happen before the device manager runs. The other file systems are `graninit mount-local`'s (below), run as the unit `fstab` once devices exist |
| `fstab` | Remounts `/` with its fstab options (read-write unless `ro`). Runs `fsck -a` for entries whose sixth field (pass) is non-zero and that are not mounted yet, by pass number, each pass in parallel; `/` is checked only while it is still read-only. Pass `0` or a missing field means never checked (btrfs, XFS, ZFS, GRANFS ...). A failed check (exit 4 or more) leaves that filesystem unmounted (`/` read-only) and is logged. Then mounts local filesystems level by level, each level in parallel: `/home/user/data` waits for `/home`, a bind mount for its source. Skips `noauto`, `_netdev`, network and FUSE filesystems, then enables swap. `UUID=`/`LABEL=`/`PARTUUID=`/`PARTLABEL=` resolve through `/dev/disk/by-*` (spaces and other special characters in labels are written `\x20` there, as udev does), which only exist once the device manager has run: use `fstab-root` plus `graninit mount-local` rather than this single-pass builtin when a disk other than `/` is named that way; `\040` escapes are honoured |
| `hostname` | First line of `/etc/hostname`; without that file, `hostname=` in `/etc/conf.d/hostname` (OpenRC); with neither, the kernel's name is kept |
| `sysctl` | `*.conf` in `/etc/sysctl.d`, `/run/sysctl.d`, `/usr/local/lib/sysctl.d`, `/usr/lib/sysctl.d`, `/lib/sysctl.d` (a file overrides same-named ones in later directories; applied in file-name order), then `/etc/sysctl.conf`, written directly to `/proc/sys`. A key set again in a later file replaces the earlier setting. A key prefixed with `-` may fail silently. Globs (`net.ipv4.conf.*.rp_filter = 2`) set every matching key that has no setting of its own, and a value-less `-key` line excludes that key from globs, as systemd-sysctl does |
| `linkup` | Sets `IFF_UP` on `device` with one rtnetlink request (`SIOCSIFFLAGS` on kernels without netlink sockets) |
| `modules` | Modules in `modules-load.d(5)` (`/etc`, `/run`, `/usr/local/lib`, `/usr/lib`, `/lib`) and `/etc/modules`, loaded by a single `modprobe -a -b ...` started alongside services; nothing waits for it unless a unit says `after = ["modules"]` |
| `vconsole-keymap` | `loadkeys -q -u KEYMAP [KEYMAP_TOGGLE]` from `/etc/vconsole.conf`; without it, Void's `/etc/rc.conf` or OpenRC's `/etc/conf.d/keymaps` (only when the `keymaps` service is in the sysinit, boot or default runlevel, as OpenRC itself does). Runs in the background |
| `vconsole-font` | `setfont -C /dev/tty1 [-m FONT_MAP] [-u FONT_UNIMAP] FONT` from the same files (OpenRC: `/etc/conf.d/consolefont`, only when the `consolefont` service is in a runlevel). Runs in the background |

---

## CLI Reference

When invoked with PID != 1 (or via `graninitctl`, `poweroff`, `reboot`, `halt`, `shutdown` symlinks):

| Command | Description |
| --- | --- |
| `graninit status [NAME...]` | Show unit states, PIDs, uptimes, restarts, and last status (exit `0`=up, `3`=down, `4`=failed) |
| `graninit start NAME...` | Start units (automatically starts stopped `needs` dependencies) |
| `graninit stop NAME...` | Stop units |
| `graninit restart NAME...` | Restart units |
| `graninit reload NAME...` | Run the unit's `exec_reload`, or send `SIGHUP` if it has none |
| `graninit signal NAME SIG` | Send signal (`HUP`, `INT`, `QUIT`, `USR1`, `USR2`, `TERM`, `KILL`) |
| `graninit daemon-reload` | Reload `graninit.conf` and `services.d/*.gran` live without disturbing running services |
| `graninit analyze` | Print boot duration and per-unit start/ready timeline |
| `graninit deps [NAME...]` | Show `needs` and `after` dependency edges |
| `graninit logs NAME [-n N] [-f]` | Show the last `N` lines (default 50; `0` = all) of a unit's log (after a rotation, from `NAME.log.1` too). `-f` keeps printing what is appended, across rotations and truncation, without losing or repeating a line |
| `graninit enable\|disable [--now] NAME...` | Start the unit at boot (or not): writes `overrides.d/NAME.d/10-enable.conf` (`boot = true\|false`), tells the supervisor to reload; `--now` also starts or stops it. A masked unit is not enabled |
| `graninit mask [--now] NAME...` / `unmask NAME...` | Never start the unit, even when asked (`overrides.d/NAME.mask`, a link to `/dev/null`); `unmask` refuses to remove anything that is not such a mask |
| `graninit edit NAME` | Edit `overrides.d/NAME.d/override.conf` with `$VISUAL`, `$EDITOR` or `vi`. The result is loaded with the unit's other drop-ins, as the supervisor would, before it replaces the file (all or nothing: a crash never leaves half of one); an error is shown, and you can edit again or abandon the change |
| `graninit tree [--ascii] [NAME...]` | What depends on what: `[needs]`, `[binds]`, `[wants]` (also from `wanted_by`) and `[after]`, with live states when the supervisor runs; `(*)` marks what was shown above, `(cycle)` a loop. Without names, the top of the graph |
| `graninit cat NAME...` | The unit's section of its file, each drop-in with its path, whether it is masked, and the settings that result |
| `graninit --user [VERB ...]` | The supervisor of a user's session (no verb) or its client: every command above works on the user's own units and files; also `exit`, `import-env KEY[=VALUE]...`, `unset-env KEY...`, and `show-env`. See docs/DAILY_DRIVE.md |
| `systemctl [OPTIONS...] VERB [NAME...]` | Cold compatibility shim when invoked via symlink (`scripts/install.sh --systemctl-shim`): translates systemd flags, verbs, `.service`/`.socket`/`.timer`/`.target` names, and exit codes to `graninit` (or `graninit --user`), and transparently falls back to `/usr/bin/systemctl` when `graninit`'s control socket is absent |
| `graninit logind` | Built-in `org.freedesktop.login1` seat, session, `/run/user/<UID>`, `Inhibit`, and DRM/evdev `TakeDevice` daemon |
| `graninit dbus-bridge [--user]` | Built-in `org.freedesktop.systemd1` D-Bus activation and `ready = "dbus"` name-ownership bridge |
| `graninit syslogd` | Built-in socket-activated `/dev/log` and `/run/systemd/journal/{syslog,socket}` collector writing `/var/log/graninit/syslog.log` |
| `graninit reopen-logs` | Close open log FDs for external log rotation |
| `graninit poweroff \| reboot \| halt` | Orderly system shutdown |
| `graninit kexec` (or `reboot --kexec`) | Orderly shutdown, then boot the kernel loaded with `kexec -l` (kexec-tools). Refused, with nothing stopped, if `/sys/kernel/kexec_loaded` is not `1`; if the kernel is unloaded during shutdown, it reboots normally instead |
| `graninit stats` | Internal PID 1 counters (boot time, wakeups, heap stats, event counts) |
| `graninit check` | Validate config and unit files offline before rebooting |
| `graninit convert-systemd FILE [TIMER]` | Convert a systemd `.service` (and `.timer`) into `.gran` TOML |
| `graninit import [--root DIR] [--out DIR] [--from auto\|systemd\|runit\|openrc\|sysv\|none] [--user] [--system-defaults] [--dry-run] [--force]` | Write units for the system under `--root` (default `/`) into `--out` (default `/etc/graninit/services.d`, or `/etc/graninit/user/services.d` with `--user --system-defaults`): `00-early.gran`, `10-devices.gran` (`systemd-udevd`, eudev or mdev), `20-system.gran` (`syslogd`, D-Bus, `dbus-bridge`, and `elogind` or `logind`), `50-<name>.gran` per enabled service (plus D-Bus-activated services with `boot = false`, `.socket`, and `.timer` units), `30-network-online.gran`, and `graninit.conf`. Never overwrites existing files (unless `--force`) |
| `graninit wait-online [--timeout SECONDS]` | Wait until there is a default route (IPv4 or IPv6) on an interface other than `lo`; exit `0` then, or `1` after `SECONDS` (default 30). Woken by rtnetlink route changes, no polling loop. It is what the `network-online` oneshot written by `import` runs unless NetworkManager is imported (then it runs `nm-online -q -t 30`); units are ordered `after` it, so an offline machine still boots |
| `graninit mount-local [--timeout SECONDS]` | Mount the local file systems of `/etc/fstab` other than `/` and enable swap, once devices exist (the unit `fstab` that `import` writes runs it after `udev-trigger`). `UUID=`/`LABEL=`/`PARTUUID=`/`PARTLABEL=` devices are waited for in `/dev/disk/by-*` up to `SECONDS` (default 5), then looked for by reading superblocks (ext2/3/4, XFS, btrfs, FAT, swap) and GPT/MBR partition tables, so it also works with BusyBox `mdev`, which makes no such links. An identifier found on more than one device (a cloned disk, two sticks with the same label) is not guessed at: a warning names the devices and the entry is left as it is, so it fails to mount. Exits `1` if something not marked `nofail` failed |
| `graninit tmpfiles [--create] [--remove] [--boot] [--root DIR] [--prefix PATH]... [FILE...]` | Apply `tmpfiles.d(5)` from `/etc`, `/run`, `/usr/local/lib`, `/usr/lib` and `/lib` `tmpfiles.d/*.conf` (a file name in an earlier directory hides the same name in a later one; an empty file or a link to `/dev/null` masks): types `d D q Q e f p L w z Z r R`, modifiers `+ ! - =`, specifiers `%t %T %V %S %C %L %u %U %g %G %h %H %m %b %v`, globs in `w z Z r R`. `--create` makes and adjusts, `--remove` removes (`r`, `R`, the contents of `D`), `--boot` also applies `!` lines. Never follows a symlink that is not owned by root (so a user cannot redirect a `/tmp` entry), stays on one file system when it recurses and never enters another mount, a bind mount of the same file system included (`openat2(2)` with `RESOLVE_NO_XDEV`, Linux 5.6; before it only a different file system is told apart). `r`/`R`/`D` removal reads a directory a batch at a time and has no depth limit; `Z` goes at most 128 levels deep (a deeper tree is an error), and a glob has at most 32 components after its first wildcard. Ages are ignored: nothing is cleaned by age. Types needing more (`C`, `c`, `b`, `a`, `h`...) are counted and skipped. The `tmpfiles` unit that `import` writes runs it with `--create --remove --boot` |
| `graninit selftest` | Exercise every Linux kernel interface `graninit` depends on |

Pass `--tsv` to any command for script-friendly tab-separated output.

---

## Kernel Command Line Flags

- `single`, `rescue`, `graninit.rescue`, `graninit-rescue`: boot only units with `rescue = true` plus `rescue-sh` on `/dev/console`.
- `quiet`, `graninit.quiet`, `graninit-quiet`: suppress routine boot progress on `/dev/console`.
- `graninit.debug`, `graninit.debug=1|true`: debug logging, as `debug = true` (`graninit.debug=0` leaves it to the configuration).
- `graninit.mask=NAME[,NAME...]` (repeatable, up to 8 names of 48 characters): units that are never started, whatever the configuration, so a crashing unit cannot keep the machine from booting. `graninit status NAME` shows them as failed (`masked`) and what needs them fails with a reason.
- `graninit.unit=rescue`: same as `rescue`. Any other name is a target (or unit) started at boot besides the units marked `boot`, replacing `default_target`.
