# graninit

A daily-drivable, single-process Linux init system and service supervisor written in **pure Rust** (`#![no_std]`, no libc, zero external crates) engineered for **maximum speed and minimum memory footprint**.

- **238 KiB** static freestanding `x86_64` ELF binary (PID 1 + CLI client + `poweroff`/`reboot`/`halt`/`kexec` in one binary)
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
- **Zero-fork early boot builtins**: `builtin = "fstab"` (remount `/` rw, mount `/etc/fstab` including `UUID=`/`LABEL=`, `swapon`), `builtin = "hostname"`, `builtin = "sysctl"` (with standard `sysctl.d(5)` precedence), and `builtin = "linkup"` (`lo` / NICs).
- **Readiness notification**: `ready = "notify"` supports both fd 3 and systemd-style `NOTIFY_SOCKET` datagrams with configurable fallback timeout.
- **Process supervision & crash-loop protection**: `always`, `on-failure`, and `never` policies with configurable settle time, burst tolerance, and bounded exponential backoff.
- **Per-service credentials, cgroup v2 & resource controls**: `user`, `group` (with supplementary groups), `chdir`, `umask`, `env_file`, `nice`, `oom_score_adj`, `limit_*`, plus opt-in per-unit cgroup v2 limits (`memory_max`, `memory_high`, `cpu_quota`, `cpu_weight`, `pids_max`, `cgroup_delegate`) and `kill_mode` (`group`, `process`, `cgroup`, `mixed`).
- **Native cron & periodic scheduling**: `cron` (5-field UTC + `@hourly`/`@daily`/`@weekly`/`@monthly`) and `every` interval timers run in PID 1's existing `epoll_wait` loop with non-overlapping guards — zero extra cron daemons needed.
- **Built-in timestamped logging**: ISO-8601 UTC millisecond timestamps per line, size-based rotation (`<name>.log` -> `<name>.log.1`), `reopen-logs`, and `graninit logs NAME [-n N]`.
- **Live configuration & migration**: `graninit daemon-reload` reloads `graninit.conf` and `services.d/*.gran` with zero downtime for running services, and `graninit convert-systemd` translates `.service`/`.timer` files to `.gran` (see [examples/services.d/40-docker-host.gran](examples/services.d/40-docker-host.gran)).
- **Boot & graph inspection**: `graninit analyze` (microsecond per-unit boot timeline), `graninit deps`, `graninit status`, `graninit stats`, `graninit check`, and `graninit selftest`.
- **Orderly shutdown & safety**: Reverse-order service stop with per-unit `stop_signal` and `stop_timeout_ms`, oneshot `exec_stop` commands, `/etc/graninit/shutdown.d` hooks, `SIGINT` (Ctrl-Alt-Del) & `SIGPWR` handling, filesystem unmount, `sync`, read-only root remount, rescue mode (`graninit.rescue` / `single`), and PID 1 panic isolation.

---

## Quick Start

```sh
# Build the freestanding x86_64 binary
cargo build --release

# Run unit tests, syscall ABI verification, and kernel selftest
cargo test --lib --target x86_64-unknown-linux-gnu
python3 tests/check_sys_numbers.py
./target/x86_64-unknown-none/release/graninit selftest

# Run full PID 1 namespace integration tests (requires root)
doas env GRANINIT_TEST_BUSYBOX=/path/to/busybox.static python3 -I tests/integration.py
```

See [docs/DAILY_DRIVE.md](docs/DAILY_DRIVE.md) for safe single-boot installation (`init=/usr/local/sbin/graninit`) and [docs/CONFIGURATION.md](docs/CONFIGURATION.md) for the complete config & CLI reference.
