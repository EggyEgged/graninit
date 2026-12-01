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

- **CPU**: Intel Core i5-13420H (8 cores / 12 threads)
- **Kernel**: Linux `6.18.65_1` (`x86_64`, `PREEMPT_DYNAMIC`)
- **Binary**: `graninit v0.1.0` (`209 KiB` freestanding static ELF, `no_std`, no libc, zero dependencies)
- **Rootfses**:
  - `voidbench` (Void Linux): `graninit`, `dinit`, `s6-linux-init`/`s6-svscan`, `runit`
  - `alpinebench` (Alpine Linux 3.21): `busybox 1.37.0`, `openrc 0.55.1`
  - `debbench` (Ubuntu 24.04.4): `systemd 255.4`

---

## Results: 10 Supervised Services (5 Repeats, Median)

| Init System | Boot to Ready | First Up | Spread | Procs | Tree PSS | PID 1 RSS | Idle CPU | Respawn | Status | Teardown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **graninit (default)**¹ | **1.77 ms** | **1.34 ms** | **0.44 ms** | **11** | **619 KiB** | **344 KiB** | **0.000 ms/s** | **0.98 ms** | **2.73 ms** | **12.4 ms** |
| **graninit (`output=null`)** | **1.52 ms** | **1.23 ms** | **0.30 ms** | **11** | **557 KiB** | **292 KiB** | **0.000 ms/s** | **0.67 ms** | **4.50 ms** | **15.1 ms** |
| busybox | 3.79 ms | 2.43 ms | 1.47 ms | 11 | 1,350 KiB | 912 KiB | 0.000 ms/s | 1001.02 ms | n/a | 2020.9 ms |
| dinit | 4.90 ms | 3.70 ms | 1.17 ms | 11 | 4,590 KiB | 4,152 KiB | 0.000 ms/s | 1.28 ms | 6.15 ms | 1074.0 ms |
| s6 (`s6-linux-init`) | 24.55 ms | 22.18 ms | 2.37 ms | 27 | 4,212 KiB | 1,708 KiB | 0.000 ms/s | 1003.99 ms | 4.93 ms | 3076.8 ms |
| openrc | 149.54 ms | 147.27 ms | 3.90 ms | 21 | 2,370 KiB | 968 KiB | 0.000 ms/s | 1.20 ms | n/a | 2119.7 ms |
| systemd (v255.4) | 195.40 ms | 188.67 ms | 7.83 ms | 12 | 17,610 KiB | 12,128 KiB | 0.056 ms/s | 11.58 ms | n/a | 113.8 ms |
| runit¹ | 1036.97 ms | 1032.93 ms | 3.52 ms | 22 | 3,773 KiB | 652 KiB | 0.090 ms/s | 2.34 ms | 3.21 ms | 1473.5 ms |

¹ Re-measured on the Void image with the audit-fix build (7 repeats, median; `graninit` and `runit` only): [microbench.json](../bench/results/microbench.json). The other rows are from the 5-repeat run of an earlier build.

Raw JSON: [void_10svc.json](../bench/results/void_10svc.json), [alpine_10svc.json](../bench/results/alpine_10svc.json), [deb_10svc.json](../bench/results/deb_10svc.json)

---

## Results: 50 Supervised Services (Median: 5 Repeats Void / 3 Repeats Alpine & Debian)

| Init System | Boot to Ready | First Up | Spread | Procs | Tree PSS | PID 1 RSS | Idle CPU | Respawn | Status | Teardown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **graninit (`output=null`)** | **2.80 ms** | **1.39 ms** | **1.40 ms** | **51** | **1,777 KiB** | **432 KiB** | **0.000 ms/s** | **0.66 ms** | **4.18 ms** | **13.9 ms** |
| **graninit (default)** | **3.53 ms** | **1.22 ms** | **2.36 ms** | **51** | **1,761 KiB** | **420 KiB** | **0.000 ms/s** | **0.85 ms** | **3.89 ms** | **14.1 ms** |
| busybox | 9.68 ms | 2.56 ms | 6.94 ms | 51 | 2,506 KiB | 976 KiB | 0.000 ms/s | 1001.39 ms | n/a | 2019.7 ms |
| dinit | 10.92 ms | 4.22 ms | 6.41 ms | 51 | 5,802 KiB | 4,252 KiB | 0.000 ms/s | 0.95 ms | 9.18 ms | 1078.0 ms |
| s6 (`s6-linux-init`) | 79.60 ms | 59.73 ms | 19.03 ms | 107 | 9,293 KiB | 1,752 KiB | 0.000 ms/s | 1004.55 ms | 4.21 ms | 3079.0 ms |
| systemd (v255.4) | 220.33 ms | 176.18 ms | 52.21 ms | 52 | 18,994 KiB | 12,272 KiB | 0.000 ms/s | 11.46 ms | n/a | 113.9 ms |
| openrc | 245.55 ms | 187.97 ms | 57.36 ms | 101 | 6,971 KiB | 952 KiB | 0.000 ms/s | 0.93 ms | n/a | 2118.8 ms |
| runit | 1103.83 ms | 1067.62 ms | 37.43 ms | 102 | 8,516 KiB | 652 KiB | 0.194 ms/s | 1.83 ms | 4.76 ms | 1473.7 ms |

Raw JSON: [void_50svc.json](../bench/results/void_50svc.json), [alpine_50svc.json](../bench/results/alpine_50svc.json), [deb_50svc.json](../bench/results/deb_50svc.json)

---

## Speedup & Memory Advantage (50 Services, `graninit` default vs others)

| Competitor | Boot Speedup | PID 1 RSS Reduction | Tree PSS Reduction | Teardown Speedup |
| --- | ---: | ---: | ---: | ---: |
| vs **busybox** | **2.7x faster** | **2.3x lighter** | **1.4x lighter** | **143x faster** |
| vs **dinit** | **3.1x faster** | **10.1x lighter** | **3.3x lighter** | **77x faster** |
| vs **s6** | **22.5x faster** | **4.2x lighter** | **5.3x lighter** | **219x faster** |
| vs **systemd** | **62.3x faster** | **29.2x lighter** | **10.8x lighter** | **8.1x faster** |
| vs **openrc** | **69.5x faster** | **2.3x lighter** | **4.0x lighter** | **151x faster** |
| vs **runit** | **312x faster** | **1.6x lighter** | **4.8x lighter** | **105x faster** |

*(With `output = "null"`, `graninit` boots 50 services in **2.80 ms** — **3.5x** faster than BusyBox, **3.9x** faster than dinit, **28.5x** faster than s6, **78.8x** faster than systemd, **87.8x** faster than OpenRC, and **395x** faster than runit.)*

---

## Why graninit Is So Fast and Light

1. **Zero runtime linkage (`no_std`, no libc, zero crates)**: A single 209 KiB static x86_64 binary with direct `syscall` instructions — no dynamic linker (`ld.so`), no glibc/libstdc++ startup cost, no shared library page faults.
2. **Parallel zero-COW multi-core boot (`SpawnPool`)**: During boot, up to 32 services are launched concurrently across all CPU cores via `clone(CLONE_VM | CLONE_CHILD_CLEARTID | SIGCHLD)` on a temporary demand-paged stack pool (`MmapBuf`, zero heap allocations). Unlike `vfork`, PID 1 does not stall waiting for each `execve()` sequentially; unlike `fork`, it never copies page tables or triggers COW faults in PID 1. The kernel atomically clears each slot's `ctid` and wakes `futex` on `mm_release`, and the entire stack pool is `munmap`ped immediately after boot for 0 KiB steady-state RSS. Steady-state respawns use zero-pipe `clone(CLONE_VM | CLONE_VFORK | SIGCHLD)`.
3. **Single demand-paged scratch arena (`MmapBuf`)**: The FD table, log buffers, and control reply buffer share one anonymous mapping (1 `mmap` syscall, 1 VMA) backed by lazy kernel zero pages — untouched pages consume 0 bytes of RSS and trigger 0 page faults at boot.
4. **Shared environment blocks & `O(N)` unit loading**: Services inheriting the global environment share a single reference-counted `EnvBlock` (`Rc<EnvBlock>`), and dependency resolution uses an open-addressed FNV-1a `NameIndex` hash table instead of `O(N²)` scans.
5. **Zero-allocation steady state**: After boot completes, PID 1 seals its heap (`runtime_allocs = 0`). All supervision, logging, timers, signal handling, and control replies operate in preallocated buffers.
6. **Single-process architecture**: One PID 1 supervises every service directly (51 total processes for 50 services, compared to 101–107 for `openrc`/`runit`/`s6`).
7. **Zero-fork builtins**: Early boot tasks (`fstab`, `hostname`, `sysctl`, `linkup`) execute directly in PID 1 via raw syscalls instead of spawning shells.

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
