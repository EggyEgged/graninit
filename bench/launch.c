/*
 * Precision namespace launcher for cross-init benchmarks.
 *
 * Unshares PID/mount/UTS/IPC (and optionally cgroup) namespaces, sets up the
 * standard post-initramfs pseudo-filesystems, chroots into ROOT, records
 * CLOCK_BOOTTIME immediately before execv(), and hands PID 1 directly to the
 * init binary under test.
 *
 * Usage:
 *   launch [--mount-run] [--cgroup] [--t0-fd N] ROOT INIT [ARGS...]
 *
 * Writes "<host_pid1> <t_exec_ns>\n" to --t0-fd (default stdout) right before
 * execv(), then waits for PID 1 and mirrors its exit status.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static void die(const char *msg) {
    fprintf(stderr, "launch: %s: %s\n", msg, strerror(errno));
    _exit(111);
}

static void mkpath(const char *root, const char *sub, char *out, size_t cap) {
    int n = snprintf(out, cap, "%s%s", root, sub);
    if (n < 0 || (size_t)n >= cap) {
        fprintf(stderr, "launch: path too long\n");
        _exit(111);
    }
}

static void ensure_dir(const char *p, mode_t mode) {
    if (mkdir(p, mode) < 0 && errno != EEXIST) {
        die(p);
    }
}

static void touch_file(const char *p) {
    int fd = open(p, O_CREAT | O_WRONLY | O_CLOEXEC, 0666);
    if (fd < 0) die(p);
    close(fd);
}

static uint64_t boottime_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_BOOTTIME, &ts) < 0) die("clock_gettime");
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

int main(int argc, char **argv) {
    int mount_run = 0;
    int use_cgroup = 0;
    int info_fd = 1;
    int i = 1;

    while (i < argc && argv[i][0] == '-') {
        if (strcmp(argv[i], "--mount-run") == 0) {
            mount_run = 1;
            i++;
        } else if (strcmp(argv[i], "--cgroup") == 0) {
            use_cgroup = 1;
            i++;
        } else if (strcmp(argv[i], "--t0-fd") == 0 && i + 1 < argc) {
            info_fd = atoi(argv[i + 1]);
            i += 2;
        } else if (strcmp(argv[i], "--") == 0) {
            i++;
            break;
        } else {
            fprintf(stderr, "launch: unknown option %s\n", argv[i]);
            return 2;
        }
    }
    if (argc - i < 2) {
        fprintf(stderr, "usage: launch [--mount-run] [--cgroup] [--t0-fd N] ROOT INIT [ARGS...]\n");
        return 2;
    }

    const char *root = argv[i];
    char **init_argv = &argv[i + 1];

    int flags = CLONE_NEWPID | CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC;
    if (use_cgroup) flags |= CLONE_NEWCGROUP;
    if (unshare(flags) < 0) die("unshare");

    /* Pipe for child to report its exact exec timestamp back to parent. */
    int pfd[2];
    if (pipe2(pfd, O_CLOEXEC) < 0) die("pipe2");

    pid_t pid = fork();
    if (pid < 0) die("fork");

    if (pid == 0) {
        close(pfd[0]);
        /* If launcher dies (e.g. SIGKILL from harness), tear down PID 1 too. */
        prctl(PR_SET_PDEATHSIG, SIGKILL);
        if (getppid() == 1) _exit(111);

        /* Make mount propagation private so nothing leaks to host. */
        if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0) die("mount private");

        /* Bind-mount root onto itself so it is a true mountpoint for pivot_root. */
        if (mount(root, root, NULL, MS_BIND | MS_REC, NULL) < 0) die("bind root");

        char p[4096];
        mkpath(root, "/proc", p, sizeof(p));
        ensure_dir(p, 0755);
        if (mount("proc", p, "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) die("mount /proc");

        mkpath(root, "/dev", p, sizeof(p));
        ensure_dir(p, 0755);
        if (mount("tmpfs", p, "tmpfs", MS_NOSUID, "mode=0755") < 0) die("mount /dev");

        mkpath(root, "/dev/null", p, sizeof(p));
        touch_file(p);
        if (mount("/dev/null", p, NULL, MS_BIND, NULL) < 0) die("bind /dev/null");

        mkpath(root, "/dev/console", p, sizeof(p));
        touch_file(p);
        if (mount("/dev/null", p, NULL, MS_BIND, NULL) < 0) die("bind /dev/console");

        if (use_cgroup) {
            const char *devs[] = {"/dev/zero", "/dev/full", "/dev/random", "/dev/urandom"};
            for (int d = 0; d < 4; d++) {
                mkpath(root, devs[d], p, sizeof(p));
                touch_file(p);
                mount(devs[d], p, NULL, MS_BIND, NULL);
            }
        }

        mkpath(root, "/dev/pts", p, sizeof(p));
        ensure_dir(p, 0755);
        if (mount("devpts", p, "devpts", MS_NOSUID | MS_NOEXEC, "newinstance,ptmxmode=0666,mode=0620") < 0) {
            /* Fallback without newinstance options if restricted. */
            if (mount("devpts", p, "devpts", MS_NOSUID | MS_NOEXEC, NULL) < 0) die("mount /dev/pts");
        }

        mkpath(root, "/dev/shm", p, sizeof(p));
        ensure_dir(p, 01777);
        if (mount("tmpfs", p, "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777") < 0) die("mount /dev/shm");

        mkpath(root, "/sys", p, sizeof(p));
        ensure_dir(p, 0755);
        if (mount("/sys", p, NULL, MS_BIND, NULL) < 0) die("bind /sys");
        if (use_cgroup) {
            setenv("container", "granbench", 1);
            char cg[4096];
            mkpath(root, "/sys/fs/cgroup", cg, sizeof(cg));
            ensure_dir(cg, 0755);
            if (mount("cgroup2", cg, "cgroup2", MS_NOSUID | MS_NODEV | MS_NOEXEC, "nsdelegate") < 0) {
                mount("cgroup2", cg, "cgroup2", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL);
            }
        } else {
            struct stat st;
            if (stat("/sys/fs/cgroup", &st) == 0) {
                char cg[4096];
                mkpath(root, "/sys/fs/cgroup", cg, sizeof(cg));
                mount("/sys/fs/cgroup", cg, NULL, MS_BIND, NULL);
            }
        }

        if (mount_run) {
            mkpath(root, "/run", p, sizeof(p));
            ensure_dir(p, 0755);
            if (mount("tmpfs", p, "tmpfs", MS_NOSUID | MS_NODEV, "mode=0755") < 0) die("mount /run");
        }

        if (chdir(root) < 0) die("chdir root");
        if (syscall(SYS_pivot_root, ".", ".") < 0) die("pivot_root");
        if (umount2(".", MNT_DETACH) < 0) die("umount old root");
        if (chdir("/") < 0) die("chdir /");

        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 1);
            if (devnull > 2) close(devnull);
        }

        uint64_t t_exec = boottime_ns();
        if (write(pfd[1], &t_exec, sizeof(t_exec)) != (ssize_t)sizeof(t_exec)) {
            die("write t_exec");
        }
        /* pfd[1] has O_CLOEXEC and closes atomically on execv. */
        execv(init_argv[0], init_argv);
        die("execv");
    }

    close(pfd[1]);
    uint64_t t_exec = 0;
    ssize_t got = read(pfd[0], &t_exec, sizeof(t_exec));
    close(pfd[0]);
    if (got == (ssize_t)sizeof(t_exec)) {
        dprintf(info_fd, "%d %llu\n", (int)pid, (unsigned long long)t_exec);
    }

    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) break;
    }
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return 1;
}
