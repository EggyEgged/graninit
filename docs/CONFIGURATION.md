# graninit Configuration Reference

`graninit` reads `/etc/graninit/graninit.conf` for global settings and every `*.gran` file in its `services_dir` directories (default `/etc/graninit/services.d`) in lexicographical order.

The syntax is a strict subset of TOML (`[section]`, `key = value`, basic/literal strings, integers, booleans, arrays, inline tables, and `#` comments). **Unknown keys are rejected** so typos cannot silently disable a setting.

---

## Global Configuration (`/etc/graninit/graninit.conf`)

### `[graninit]`

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `log_dir` | string | `"/var/log/graninit"` | Directory for `graninit.log` and per-unit `<name>.log` files |
| `log_max_bytes` | int | `8388608` (8 MiB) | Maximum log file size before rotating to `<name>.log.1` |
| `ctrl_alt_del` | string | `"reboot"` | Action on `SIGINT` (Ctrl-Alt-Del): `"reboot"`, `"poweroff"`, or `"ignore"` |
| `shutdown_timeout_ms` | int | `5000` | Grace period after `SIGTERM` before `SIGKILL` during shutdown |
| `final_timeout_ms` | int | `1000` | Wait budget after final `kill(-1, SIGKILL)` |
| `hook_timeout_ms` | int | `15000` | Per-hook timeout for executables in `/etc/graninit/shutdown.d` |
| `mounts` | bool | `true` | Mount `/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/run` if absent |
| `cgroup2` | bool | `true` | Mount unified cgroup v2 on `/sys/fs/cgroup` if absent |
| `services_dir` | string \| array | `["/etc/graninit/services.d"]` | Directories containing `*.gran` unit files |
| `quiet` | bool | `false` | Suppress routine boot/shutdown progress on `/dev/console` |
| `debug` | bool | `false` | Record every spawn, exit, timer, and shutdown transition in `graninit.log` |

### `[getty]`

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `ttys` | array | `["tty1", ..., "tty6"]` | Virtual consoles managed by `graninit` |
| `serial` | array | `[]` | Serial console specs (`"ttyS0"`, `"ttyS0,115200"`, `"ttyS0,115200,vt100"`) |
| `command` | array | *(auto-detected `agetty` or `busybox`)* | Custom command template with `%d` (path), `%n` (name), `%b` (baud), `%T` (term) |

### `[env]`

Key-value pairs inherited by all spawned services (`PATH` defaults to `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin` if omitted).

---

## Unit Files (`/etc/graninit/services.d/*.gran`)

One or more `[unit-name]` sections per file. Unit names may contain ASCII alphanumerics and `@ . _ - +` (max 64 bytes, cannot start with `.`).

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `type` | string | `"daemon"` | `"daemon"` (long-running supervised process) or `"oneshot"` (runs to exit 0) |
| `exec` | array | — | Command and arguments (direct `execve`, no shell) |
| `exec_stop` | array | — | Optional teardown command run in reverse start order during shutdown |
| `builtin` | string | — | Inline PID 1 action (zero forks): `"remount-rw"`, `"fstab"`, `"hostname"`, `"sysctl"`, `"linkup"` |
| `device` | string | — | Network interface name (required when `builtin = "linkup"`) |
| `env` | inline table | `{}` | Per-unit environment variables (override `[env]` and `env_file`) |
| `env_file` | string \| array | `[]` | Environment file(s) (`KEY=VALUE`); prefix `-` to ignore missing files |
| `chdir` | string | — | Working directory for the service |
| `user` | string | — | Run as user from `/etc/passwd` (also loads supplementary groups from `/etc/group`) |
| `group` | string | — | Override primary group from `/etc/group` |
| `umask` | string | — | Octal file mode creation mask, e.g. `"0022"` or `"0077"` |
| `limit_nofile` | int \| `"unlimited"` | — | `RLIMIT_NOFILE` (open files) |
| `limit_nproc` | int \| `"unlimited"` | — | `RLIMIT_NPROC` (processes) |
| `limit_memlock` | int \| `"unlimited"` | — | `RLIMIT_MEMLOCK` (locked memory bytes) |
| `limit_core` | int \| `"unlimited"` | — | `RLIMIT_CORE` (core dump size) |
| `limit_as` | int \| `"unlimited"` | — | `RLIMIT_AS` (virtual address space) |
| `nice` | int | — | Scheduling priority (`-20..=19`) |
| `oom_score_adj` | int | `0` | OOM killer score adjustment (`-1000..=1000`). PID 1 runs at `-1000` and the kernel passes that on to children, so every process graninit starts writes this value (default `0`) before dropping privileges. A failed write is logged; the service still starts. |
| `needs` | string \| array | `[]` | Hard dependencies: must be active first; failed dep fails this unit |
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
| `kill_mode` | string | `"group"` | `"group"` (`-pgid`), `"process"` (main PID only), `"cgroup"` (whole subtree), or `"mixed"` |
| `cgroup` | bool | *(auto)* | Isolate unit in `/sys/fs/cgroup/graninit.slice/<unit>` (auto-enabled when limits/cgroup kill are set) |
| `cgroup_delegate` | bool | `false` | Delegate subtree controllers under `<unit>` (e.g. for `dockerd`/`containerd`) |
| `memory_max` | int \| string | — | Cgroup v2 hard memory cap (e.g. `"512M"`, `"4G"`, `"max"`) |
| `memory_high` | int \| string | — | Cgroup v2 soft memory throttle threshold |
| `cpu_quota` | string | — | Cgroup v2 `cpu.max` quota percentage (e.g. `"50%"`, `"200%"`, `"max"`) |
| `cpu_weight` | int | — | Cgroup v2 `cpu.weight` share (`1..=10000`) |
| `pids_max` | int \| `"max"` | — | Cgroup v2 max tasks/processes in the unit |
| `every` | string | — | Run periodically on a monotonic interval (e.g. `"30s"`, `"5m"`, `"1h"`); non-overlapping |
| `cron` | string | — | Run on a 5-field UTC cron schedule or `@hourly`/`@daily`/`@weekly`/`@monthly` |
| `on_boot` | bool | *(true for `every`, false for `cron`)* | Also run immediately during boot for scheduled units |
| `ready` | string | `"spawn"` | `"spawn"` (ready immediately) or `"notify"` (wait for fd 3 or `NOTIFY_SOCKET`) |
| `ready_timeout_ms` | int | `10000` | Fallback timeout for `ready = "notify"` |
| `output` | string | `"log"` | `"log"` (timestamped file), `"console"`, `"null"`, or `"inherit"` |
| `tty` | string | — | Controlling terminal (e.g. `"tty1"` or `"/dev/console"`) |
| `boot` | bool | `true` | Start automatically during normal boot |
| `rescue` | bool | `false` | Start automatically in rescue mode (`single` / `graninit.rescue`) |

---

## CLI Reference

When invoked with PID != 1 (or via `graninitctl`, `poweroff`, `reboot`, `halt`, `shutdown` symlinks):

| Command | Description |
| --- | --- |
| `graninit status [NAME...]` | Show unit states, PIDs, uptimes, restarts, and last status (exit `0`=up, `3`=down, `4`=failed) |
| `graninit start NAME...` | Start units (automatically starts stopped `needs` dependencies) |
| `graninit stop NAME...` | Stop units |
| `graninit restart NAME...` | Restart units |
| `graninit reload NAME...` | Send `SIGHUP` to running units |
| `graninit signal NAME SIG` | Send signal (`HUP`, `INT`, `QUIT`, `USR1`, `USR2`, `TERM`, `KILL`) |
| `graninit daemon-reload` | Reload `graninit.conf` and `services.d/*.gran` live without disturbing running services |
| `graninit analyze` | Print boot duration and per-unit start/ready timeline |
| `graninit deps [NAME...]` | Show `needs` and `after` dependency edges |
| `graninit logs NAME [-n N]` | Show the last `N` lines (default 50; `0` = all) of a unit's log |
| `graninit reopen-logs` | Close open log FDs for external log rotation |
| `graninit poweroff \| reboot \| halt` | Orderly system shutdown |
| `graninit kexec` (or `reboot --kexec`) | Orderly shutdown, then boot the kernel loaded with `kexec -l` (kexec-tools). Refused, with nothing stopped, if `/sys/kernel/kexec_loaded` is not `1`; if the kernel is unloaded during shutdown, it reboots normally instead |
| `graninit stats` | Internal PID 1 counters (boot time, wakeups, heap stats, event counts) |
| `graninit check` | Validate config and unit files offline before rebooting |
| `graninit convert-systemd FILE [TIMER]` | Convert a systemd `.service` (and `.timer`) into `.gran` TOML |
| `graninit selftest` | Exercise every Linux kernel interface `graninit` depends on |

Pass `--tsv` to any command for script-friendly tab-separated output.

---

## Kernel Command Line Flags

- `single`, `rescue`, `graninit.rescue`, `graninit-rescue`: boot only units with `rescue = true` plus `rescue-sh` on `/dev/console`.
- `quiet`, `graninit.quiet`, `graninit-quiet`: suppress routine boot progress on `/dev/console`.
