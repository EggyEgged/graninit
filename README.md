# graninit

A daily-drivable, single-process Linux init system and service supervisor written in **pure Rust** (`#![no_std]`, no libc, zero external crates) engineered for **maximum speed and minimum memory footprint**.

- **201 KiB** static freestanding `x86_64` ELF binary (PID 1 + CLI client + `poweroff`/`reboot`/`halt`/`kexec` in one binary)
- **288–380 KiB** PID 1 RSS (even supervising 50 services with per-service timestamped log pipes enabled)
- **1.99–2.20 ms** boot to 10 running services; **5.36–5.73 ms** boot to 50 running services
- **0.000 ms/s** idle CPU and **0 runtime heap allocations** in steady-state supervision
- **13–15 ms** full orderly shutdown

---

## Benchmark Summary (50 Supervised Services, Median of 3 Boots)

Measured from `CLOCK_BOOTTIME` immediately before `execv("/sbin/init")` to all 50 identical daemons running in isolated Linux namespaces. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for the full 10-service & 50-service tables and methodology.

| Init System | Boot (50 svcs) | PID 1 RSS | Tree PSS | Procs | Idle CPU | Respawn | Teardown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **graninit (`output=null`)** | **5.36 ms** | **380 KiB** | **1,797 KiB** | **51** | **0.000 ms/s** | **0.58 ms** | **14.2 ms** |
| **graninit (default, logging ON)** | **5.73 ms** | **380 KiB** | **1,793 KiB** | **51** | **0.000 ms/s** | **0.62 ms** | **13.3 ms** |
| busybox | 8.96 ms | 988 KiB | 2,594 KiB | 51 | 0.000 ms/s | 1001.37 ms | 2022.0 ms |
| dinit | 10.38 ms | 4,252 KiB | 5,882 KiB | 51 | 0.000 ms/s | 0.97 ms | 1027.1 ms |
| s6 (`s6-linux-init`) | 75.88 ms | 1,756 KiB | 9,405 KiB | 107 | 0.000 ms/s | 1004.47 ms | 3083.7 ms |
| openrc | 209.65 ms | 948 KiB | 7,054 KiB | 101 | 0.000 ms/s | 1.37 ms | 2122.1 ms |
| systemd (v255.4) | 233.63 ms | 12,392 KiB | 19,086 KiB | 52 | 0.085 ms/s | 20.23 ms | 114.0 ms |
| runit | 1094.66 ms | 652 KiB | 8,604 KiB | 102 | 0.191 ms/s | 2.61 ms | 1476.6 ms |

---

## Daily-Driver Features

- **Dependency-ordered parallel boot**: DAG topological ordering with `needs` (hard dependencies), `after` / `before` (soft ordering), automatic cycle isolation, and transitive `needs` startup on `graninit start`.
- **Zero-fork early boot builtins**: `builtin = "fstab"` (remount `/` rw, mount `/etc/fstab` including `UUID=`/`LABEL=`, `swapon`), `builtin = "hostname"`, `builtin = "sysctl"` (with standard `sysctl.d(5)` precedence), and `builtin = "linkup"` (`lo` / NICs).
- **Readiness notification**: `ready = "notify"` supports both fd 3 and systemd-style `NOTIFY_SOCKET` datagrams with configurable fallback timeout.
- **Process supervision & crash-loop protection**: `always`, `on-failure`, and `never` policies with configurable settle time, burst tolerance, and bounded exponential backoff.
- **Per-service credentials & resource controls**: `user`, `group` (with supplementary groups), `chdir`, `umask`, `nice`, `oom_score_adj`, and `limit_nofile` / `limit_nproc` / `limit_memlock` / `limit_core` / `limit_as`.
- **Built-in timestamped logging**: ISO-8601 UTC millisecond timestamps per line, size-based rotation (`<name>.log` -> `<name>.log.1`), `reopen-logs`, and `graninit logs NAME [-n N]`.
- **Live configuration reload**: `graninit daemon-reload` reloads `graninit.conf` and `services.d/*.gran` with zero downtime for running services.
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
