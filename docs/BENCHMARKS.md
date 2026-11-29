# graninit Benchmarks

Head-to-head benchmarks comparing **graninit** against **BusyBox init**, **dinit**, **s6 (`s6-linux-init` + `s6-svscan`)**, **OpenRC**, **systemd**, and **runit** under identical workloads.

---

## Methodology

Every init system is launched via [bench/launch.c](../bench/launch.c) inside an isolated PID, mount, UTS, and IPC namespace (plus cgroup namespace for `systemd`), pivoted (`pivot_root`) into a clean minimal distribution rootfs with the standard post-initramfs pseudo-filesystems pre-mounted (`/proc`, `/sys`, `/sys/fs/cgroup`, `/dev`, `/dev/pts`, `/dev/shm`, and `/run` except for `s6-linux-init` which mounts `/run` itself).

- **Start clock (`t0`)**: `CLOCK_BOOTTIME` recorded in `launch.c` immediately before `execv()` hands PID 1 directly to the init binary under test (eliminating shell and mount harness noise equally for every init system).
- **Workload**: `N` identical supervised daemons running `/bin/graninit bench daemon svc-XX /marks`, which records `CLOCK_BOOTTIME` immediately upon startup and sleeps indefinitely.
- **Modes tested for `graninit`**:
  - `graninit` (default): per-service timestamped log pipes (`output = "log"`), self-logging, control socket, crash-loop supervision, and all default checks enabled.
  - `graninit-null`: identical configuration with `output = "null"`, matching `dinit`, `busybox`, `runit`, `s6`, and `openrc` which do not attach per-service log pipes in this benchmark.
- **Metrics**:
  - **Boot to Ready**: `max(daemon_start_ns) - t0`
  - **First Up**: `min(daemon_start_ns) - t0`
  - **Spread**: `max - min` (how much service launch was serialized)
  - **Procs**: total processes in the PID namespace at steady state
  - **Tree PSS**: proportional set size summed over the entire process tree (`/proc/<pid>/smaps_rollup`)
  - **PID 1 RSS**: resident set size of PID 1 (`/proc/<pid1>/statm`)
  - **Idle CPU**: CPU time consumed by the entire tree over a 2-second idle window (`/proc/<pid>/schedstat`)
  - **Respawn**: `SIGKILL` `svc-00` -> replacement daemon running
  - **Status**: median of 20 control-client round trips (`nsenter` + CLI status)
  - **Teardown**: init's own poweroff path -> PID namespace exited

### Test Environment

- **Kernel**: Linux `6.18.65_1` (`x86_64`, `PREEMPT_DYNAMIC`)
- **Binary**: `graninit v0.1.0` (`201 KiB` freestanding static ELF, `no_std`, no libc, zero dependencies)
- **Rootfses**:
  - `voidbench` (Void Linux): `graninit`, `dinit`, `s6-linux-init`/`s6-svscan`, `runit`
  - `alpinebench` (Alpine Linux 3.21): `busybox 1.37.0`, `openrc 0.55.1`
  - `debbench` (Ubuntu 24.04.4): `systemd 255.4`

---

## Results: 10 Supervised Services (5 Repeats, Median)

| Init System | Boot to Ready | First Up | Spread | Procs | Tree PSS | PID 1 RSS | Idle CPU | Respawn | Status | Teardown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **graninit (`output=null`)** | **1.99 ms** | **0.95 ms** | **1.05 ms** | **11** | **573 KiB** | **288 KiB** | **0.000 ms/s** | **0.80 ms** | **3.93 ms** | **15.2 ms** |
| **graninit (default)** | **2.20 ms** | **1.13 ms** | **1.08 ms** | **11** | **573 KiB** | **292 KiB** | **0.000 ms/s** | **1.01 ms** | **3.89 ms** | **15.5 ms** |
| busybox | 4.24 ms | 2.21 ms | 2.02 ms | 11 | 1,416 KiB | 968 KiB | 0.000 ms/s | 1001.46 ms | n/a | 2023.6 ms |
| dinit | 4.25 ms | 3.40 ms | 1.04 ms | 11 | 4,648 KiB | 4,204 KiB | 0.000 ms/s | 1.56 ms | 4.98 ms | 1028.6 ms |
| s6 (`s6-linux-init`) | 22.27 ms | 20.54 ms | 1.83 ms | 27 | 4,236 KiB | 1,780 KiB | 0.000 ms/s | 1005.12 ms | 3.90 ms | 3036.3 ms |
| openrc | 111.34 ms | 107.90 ms | 3.14 ms | 21 | 2,359 KiB | 936 KiB | 0.000 ms/s | 0.91 ms | n/a | 2075.0 ms |
| systemd (v255.4) | 182.96 ms | 177.40 ms | 5.89 ms | 12 | 17,628 KiB | 12,136 KiB | 0.076 ms/s | 19.45 ms | n/a | 113.8 ms |
| runit | 1029.34 ms | 1026.17 ms | 2.80 ms | 22 | 3,739 KiB | 652 KiB | 0.105 ms/s | 2.81 ms | 4.03 ms | 1475.8 ms |

Raw JSON: [void_10svc.json](../bench/results/void_10svc.json), [alpine_10svc.json](../bench/results/alpine_10svc.json), [deb_10svc.json](../bench/results/deb_10svc.json)

---

## Results: 50 Supervised Services (3 Repeats, Median)

| Init System | Boot to Ready | First Up | Spread | Procs | Tree PSS | PID 1 RSS | Idle CPU | Respawn | Status | Teardown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **graninit (`output=null`)** | **5.36 ms** | **1.27 ms** | **4.09 ms** | **51** | **1,797 KiB** | **380 KiB** | **0.000 ms/s** | **0.58 ms** | **3.70 ms** | **14.2 ms** |
| **graninit (default)** | **5.73 ms** | **1.24 ms** | **4.49 ms** | **51** | **1,793 KiB** | **380 KiB** | **0.000 ms/s** | **0.62 ms** | **3.87 ms** | **13.3 ms** |
| busybox | 8.96 ms | 2.01 ms | 6.95 ms | 51 | 2,594 KiB | 988 KiB | 0.000 ms/s | 1001.37 ms | n/a | 2022.0 ms |
| dinit | 10.38 ms | 3.57 ms | 6.82 ms | 51 | 5,882 KiB | 4,252 KiB | 0.000 ms/s | 0.97 ms | 5.08 ms | 1027.1 ms |
| s6 (`s6-linux-init`) | 75.88 ms | 55.00 ms | 17.10 ms | 107 | 9,405 KiB | 1,756 KiB | 0.000 ms/s | 1004.47 ms | 3.86 ms | 3083.7 ms |
| openrc | 209.65 ms | 160.74 ms | 37.74 ms | 101 | 7,054 KiB | 948 KiB | 0.000 ms/s | 1.37 ms | n/a | 2122.1 ms |
| systemd (v255.4) | 233.63 ms | 188.98 ms | 43.09 ms | 52 | 19,086 KiB | 12,392 KiB | 0.085 ms/s | 20.23 ms | n/a | 114.0 ms |
| runit | 1094.66 ms | 1063.20 ms | 30.82 ms | 102 | 8,604 KiB | 652 KiB | 0.191 ms/s | 2.61 ms | 4.54 ms | 1476.6 ms |

Raw JSON: [void_50svc.json](../bench/results/void_50svc.json), [alpine_50svc.json](../bench/results/alpine_50svc.json), [deb_50svc.json](../bench/results/deb_50svc.json)

---

## Speedup & Memory Advantage (50 Services, `graninit` default vs others)

| Competitor | Boot Speedup | PID 1 RSS Reduction | Tree PSS Reduction | Teardown Speedup |
| --- | ---: | ---: | ---: | ---: |
| vs **busybox** | **1.6x faster** | **2.6x lighter** | **1.4x lighter** | **152x faster** |
| vs **dinit** | **1.8x faster** | **11.2x lighter** | **3.3x lighter** | **77x faster** |
| vs **s6** | **13.2x faster** | **4.6x lighter** | **5.2x lighter** | **232x faster** |
| vs **openrc** | **36.6x faster** | **2.5x lighter** | **3.9x lighter** | **160x faster** |
| vs **systemd** | **40.8x faster** | **32.6x lighter** | **10.6x lighter** | **8.6x faster** |
| vs **runit** | **191x faster** | **1.7x lighter** | **4.8x lighter** | **111x faster** |

*(With `output = "null"`, `graninit` boots 50 services in **5.36 ms** — **1.67x** faster than BusyBox, **1.94x** faster than dinit, **14.2x** faster than s6, **39.1x** faster than OpenRC, **43.6x** faster than systemd, and **204x** faster than runit.)*

---

## Why graninit Is So Fast and Light

1. **Zero runtime linkage (`no_std`, no libc, zero crates)**: A single 201 KiB static x86_64 binary with direct `syscall` instructions — no dynamic linker (`ld.so`), no glibc/libstdc++ startup cost, no shared library page faults.
2. **Zero-pipe `clone(CLONE_VM | CLONE_VFORK | SIGCHLD)` spawning**: Services are spawned on a dedicated 8 KiB child stack with shared-memory error reporting, avoiding both page-table duplication (`fork`) and the 4 syscalls (`pipe2`/`close`/`read`/`close`) of a traditional exec-error pipe.
3. **Demand-paged anonymous scratch buffers (`MmapBuf`)**: The FD table, log buffers, control reply buffer, and per-unit partial-line slab are backed by lazy kernel zero pages — untouched pages consume 0 bytes of RSS and trigger 0 page faults at boot.
4. **Zero-allocation steady state**: After boot completes, PID 1 seals its heap (`runtime_allocs = 0`). All supervision, logging, timers, signal handling, and control replies operate in preallocated buffers.
5. **Single-process architecture**: One PID 1 supervises every service directly (51 total processes for 50 services, compared to 101–107 for `openrc`/`runit`/`s6`).
6. **Zero-fork builtins**: Early boot tasks (`fstab`, `hostname`, `sysctl`, `linkup`) execute directly in PID 1 via raw syscalls instead of spawning shells.

---

## Reproducing the Benchmarks

```sh
cargo build --release
cc -O2 -Wall -Wextra -o bench/launch bench/launch.c
sh bench/setup_voidbench.sh
doas sh bench/setup_alpinebench.sh
doas sh bench/setup_debbench.sh

doas python3 -I bench/bench.py --root ~/.cache/graninit-bench/voidbench --inits graninit-null,graninit,dinit,s6,runit --services 50 --repeats 3
doas python3 -I bench/bench.py --root ~/.cache/graninit-bench/alpinebench --inits busybox,openrc --services 50 --repeats 3
doas python3 -I bench/bench.py --root ~/.cache/graninit-bench/debbench --inits systemd --services 50 --repeats 3
```
