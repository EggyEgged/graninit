//! Raw x86_64 Linux system calls and thin typed wrappers.
//!
//! graninit links against neither libc nor libstd, so every kernel interface it
//! uses goes through this module. The `sc*` functions are the bare `syscall`
//! instruction; the typed wrappers validate their arguments, add `O_CLOEXEC`
//! wherever a descriptor must never leak into a service, and return [`Errno`]
//! instead of `-1`.

use alloc::string::String;
use alloc::vec::Vec;

use core::arch::asm;

pub type RawFd = i32;
pub type Res<T> = core::result::Result<T, Errno>;

// ---------------------------------------------------------------- syscall numbers

pub mod nr {
    pub const READ: usize = 0;
    pub const WRITE: usize = 1;
    pub const CLOSE: usize = 3;
    pub const FSTAT: usize = 5;
    pub const RT_SIGPROCMASK: usize = 14;
    pub const LSEEK: usize = 8;
    pub const MMAP: usize = 9;
    pub const MUNMAP: usize = 11;
    pub const MADVISE: usize = 28;
    pub const FSYNC: usize = 74;
    pub const UNSHARE: usize = 272;
    pub const CAPSET: usize = 126;
    pub const MOUNT_SETATTR: usize = 442;
    pub const INOTIFY_ADD_WATCH: usize = 254;
    pub const INOTIFY_INIT1: usize = 294;
    pub const IOCTL: usize = 16;
    pub const WRITEV: usize = 20;
    pub const NANOSLEEP: usize = 35;
    pub const GETPID: usize = 39;
    pub const SOCKET: usize = 41;
    pub const CONNECT: usize = 42;
    pub const SENDTO: usize = 44;
    pub const RECVFROM: usize = 45;
    pub const SENDMSG: usize = 46;
    pub const RECVMSG: usize = 47;
    pub const BIND: usize = 49;
    pub const LISTEN: usize = 50;
    pub const SETSOCKOPT: usize = 54;
    pub const GETSOCKOPT: usize = 55;
    pub const SOCKETPAIR: usize = 53;
    pub const CLONE: usize = 56;
    pub const EXECVE: usize = 59;
    pub const EXIT_GROUP: usize = 231;
    pub const WAIT4: usize = 61;
    pub const KILL: usize = 62;
    pub const FCNTL: usize = 72;
    pub const FCHMOD: usize = 91;
    pub const FCHMODAT: usize = 268;
    pub const GETDENTS64: usize = 217;
    pub const CHDIR: usize = 80;
    pub const RENAME: usize = 82;
    pub const MKDIR: usize = 83;
    pub const UMASK: usize = 95;
    pub const SETUID: usize = 105;
    pub const SETGID: usize = 106;
    pub const GETEUID: usize = 107;
    pub const SETPGID: usize = 109;
    pub const GETPPID: usize = 110;
    pub const GETPGID: usize = 121;
    pub const SETSID: usize = 112;
    pub const GETGROUPS: usize = 115;
    pub const SETGROUPS: usize = 116;
    pub const SETPRIORITY: usize = 141;
    pub const SYNC: usize = 162;
    pub const MOUNT: usize = 165;
    pub const UMOUNT2: usize = 166;
    pub const SWAPON: usize = 167;
    pub const SWAPOFF: usize = 168;
    pub const REBOOT: usize = 169;
    pub const SETHOSTNAME: usize = 170;
    pub const FUTEX: usize = 202;
    pub const CLOCK_GETTIME: usize = 228;
    pub const CLOCK_NANOSLEEP: usize = 230;
    pub const EPOLL_WAIT: usize = 232;
    pub const EPOLL_CTL: usize = 233;
    pub const OPENAT: usize = 257;
    pub const OPENAT2: usize = 437;
    pub const MKDIRAT: usize = 258;
    pub const NEWFSTATAT: usize = 262;
    pub const UNLINKAT: usize = 263;
    pub const RENAMEAT: usize = 264;
    pub const SYMLINKAT: usize = 266;
    pub const READLINKAT: usize = 267;
    pub const FCHOWNAT: usize = 260;
    pub const FCHOWN: usize = 93;
    pub const ACCEPT4: usize = 288;
    pub const SIGNALFD4: usize = 289;
    pub const EPOLL_CREATE1: usize = 291;
    pub const DUP3: usize = 292;
    pub const PIPE2: usize = 293;
    pub const PRLIMIT64: usize = 302;
    pub const SYNCFS: usize = 306;
    pub const PRCTL: usize = 157;
    pub const KCMP: usize = 312;
    pub const GETRANDOM: usize = 318;
    pub const STATFS: usize = 137;
    pub const FTRUNCATE: usize = 77;
    pub const MKNODAT: usize = 259;
    pub const FLOCK: usize = 73;
    pub const SETXATTR: usize = 188;
    pub const LSETXATTR: usize = 189;
    pub const FSETXATTR: usize = 190;
    pub const GETXATTR: usize = 191;
    pub const LGETXATTR: usize = 192;
    pub const PIDFD_OPEN: usize = 434;
}

// The `syscall` instruction, one wrapper per arity. A result in
// -4095..=-1 is the negative errno and is returned as-is; `ck` turns it into
// a `Res`. `rcx` and `r11` are clobbered by the instruction itself.

#[inline(always)]
pub unsafe fn sc0(n: usize) -> isize {
    let r: isize;
    asm!("syscall", inlateout("rax") n as isize => r, lateout("rcx") _, lateout("r11") _, options(nostack));
    r
}

#[inline(always)]
pub unsafe fn sc1(n: usize, a1: usize) -> isize {
    let r: isize;
    asm!(
        "syscall",
        inlateout("rax") n as isize => r,
        in("rdi") a1,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    r
}

#[inline(always)]
pub unsafe fn sc2(n: usize, a1: usize, a2: usize) -> isize {
    let r: isize;
    asm!(
        "syscall",
        inlateout("rax") n as isize => r,
        in("rdi") a1,
        in("rsi") a2,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    r
}

#[inline(always)]
pub unsafe fn sc3(n: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let r: isize;
    asm!(
        "syscall",
        inlateout("rax") n as isize => r,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    r
}

#[inline(always)]
pub unsafe fn sc4(n: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    let r: isize;
    asm!(
        "syscall",
        inlateout("rax") n as isize => r,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    r
}

#[inline(always)]
pub unsafe fn sc5(n: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize) -> isize {
    let r: isize;
    asm!(
        "syscall",
        inlateout("rax") n as isize => r,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        in("r8") a5,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    r
}

#[inline(always)]
pub unsafe fn sc6(n: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize, a6: usize) -> isize {
    let r: isize;
    asm!(
        "syscall",
        inlateout("rax") n as isize => r,
        in("rdi") a1,
        in("rsi") a2,
        in("rdx") a3,
        in("r10") a4,
        in("r8") a5,
        in("r9") a6,
        lateout("rcx") _,
        lateout("r11") _,
        options(nostack)
    );
    r
}

// ---------------------------------------------------------------------- errors

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(transparent)]
pub struct Errno(pub i32);

#[rustfmt::skip]
impl Errno {
    pub const PERM: Errno = Errno(1);
    pub const NOENT: Errno = Errno(2);
    pub const SRCH: Errno = Errno(3);
    pub const INTR: Errno = Errno(4);
    pub const IO: Errno = Errno(5);
    pub const NXIO: Errno = Errno(6);
    pub const BADF: Errno = Errno(9);
    pub const CHILD: Errno = Errno(10);
    pub const AGAIN: Errno = Errno(11);
    pub const NOMEM: Errno = Errno(12);
    pub const ACCES: Errno = Errno(13);
    pub const FAULT: Errno = Errno(14);
    pub const BUSY: Errno = Errno(16);
    pub const EXIST: Errno = Errno(17);
    pub const XDEV: Errno = Errno(18);
    pub const NODEV: Errno = Errno(19);
    pub const ISDIR: Errno = Errno(21);
    pub const INVAL: Errno = Errno(22);
    pub const NFILE: Errno = Errno(23);
    pub const NOTTY: Errno = Errno(25);
    pub const NOSPC: Errno = Errno(28);
    pub const ROFS: Errno = Errno(30);
    pub const PIPE: Errno = Errno(32);
    pub const RANGE: Errno = Errno(34);
    pub const NAMETOOLONG: Errno = Errno(36);
    pub const NOSYS: Errno = Errno(38);
    pub const NOTEMPTY: Errno = Errno(39);
    pub const NOTDIR: Errno = Errno(20);
    pub const LOOP: Errno = Errno(40);
    pub const OVERFLOW: Errno = Errno(75);
    pub const NOTSUP: Errno = Errno(95);
    pub const CONNREFUSED: Errno = Errno(111);
    pub const TIMEDOUT: Errno = Errno(110);

    /// Short uppercase name as used in errno(3).
    pub fn name(self) -> &'static str {
        match self {
            Errno::PERM => "EPERM",
            Errno::NOENT => "ENOENT",
            Errno::SRCH => "ESRCH",
            Errno::INTR => "EINTR",
            Errno::IO => "EIO",
            Errno::NXIO => "ENXIO",
            Errno::BADF => "EBADF",
            Errno::CHILD => "ECHILD",
            Errno::AGAIN => "EAGAIN",
            Errno::NOMEM => "ENOMEM",
            Errno::ACCES => "EACCES",
            Errno::FAULT => "EFAULT",
            Errno::BUSY => "EBUSY",
            Errno::EXIST => "EEXIST",
            Errno::ISDIR => "EISDIR",
            Errno::INVAL => "EINVAL",
            Errno::NFILE => "ENFILE",
            Errno::NOTTY => "ENOTTY",
            Errno::NOSPC => "ENOSPC",
            Errno::ROFS => "EROFS",
            Errno::PIPE => "EPIPE",
            Errno::RANGE => "ERANGE",
            Errno::NAMETOOLONG => "ENAMETOOLONG",
            Errno::XDEV => "EXDEV",
            Errno::NODEV => "ENODEV",
            Errno::NOSYS => "ENOSYS",
            Errno::NOTEMPTY => "ENOTEMPTY",
            Errno::NOTDIR => "ENOTDIR",
            Errno::LOOP => "ELOOP",
            Errno::OVERFLOW => "EOVERFLOW",
            Errno::NOTSUP => "EOPNOTSUPP",
            Errno::CONNREFUSED => "ECONNREFUSED",
            Errno::TIMEDOUT => "ETIMEDOUT",
            Errno(_) => "E?",
        }
    }
}

impl core::fmt::Display for Errno {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} ({})", self.name(), self.0)
    }
}

#[inline(always)]
pub fn ck(r: isize) -> Res<usize> {
    if (-4095..0).contains(&r) {
        Err(Errno(-(r as i32)))
    } else {
        Ok(r as usize)
    }
}

// -------------------------------------------------------------------- constants

pub mod o {
    pub const RDONLY: i32 = 0o0;
    pub const WRONLY: i32 = 0o1;
    pub const RDWR: i32 = 0o2;
    pub const CREAT: i32 = 0o100;
    pub const EXCL: i32 = 0o200;
    pub const TRUNC: i32 = 0o1000;
    pub const APPEND: i32 = 0o2000;
    pub const NONBLOCK: i32 = 0o4000;
    pub const NOCTTY: i32 = 0o400;
    pub const DIRECTORY: i32 = 0o200000;
    pub const NOFOLLOW: i32 = 0o400000;
    pub const PATH: i32 = 0o10000000;
    pub const CLOEXEC: i32 = 0o2000000;
}

pub const AT_FDCWD: RawFd = i32::MIN as RawFd;
pub const AT_SYMLINK_NOFOLLOW: i32 = 0x100;
pub const AT_REMOVEDIR: i32 = 0x200;
pub const S_IFIFO: u32 = 0o010000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFBLK: u32 = 0o060000;

pub const SIGCHLD: i32 = 17;
pub const SIGINT: i32 = 2;
pub const SIGHUP: i32 = 1;
pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;
pub const SIGSTOP: i32 = 19;
pub const SIGPWR: i32 = 30;

pub const SIG_BLOCK: i32 = 0;
pub const SIG_SETMASK: i32 = 2;

pub const EPOLIN: u32 = 0x001;
pub const EPOLLOUT: u32 = 0x004;
pub const EPOLL_CTL_ADD: i32 = 1;
pub const EPOLL_CTL_DEL: i32 = 2;
pub const EPOLL_CLOEXEC: i32 = o::CLOEXEC;

pub const AF_UNIX: i32 = 1;
pub const AF_INET: i32 = 2;
pub const AF_INET6: i32 = 10;
pub const AF_NETLINK: i32 = 16;
pub const AF_UNSPEC: i32 = 0;
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOCK_SEQPACKET: i32 = 5;
pub const SOCK_RAW: i32 = 3;
pub const SOCK_NONBLOCK: i32 = 0o4000;
pub const SOL_SOCKET: i32 = 1;
pub const SO_RCVBUF: i32 = 8;
pub const SO_REUSEADDR: i32 = 2;
pub const SOL_IPV6: i32 = 41;
pub const IPV6_V6ONLY: i32 = 26;
pub const SO_SNDBUF: i32 = 7;
pub const SO_PEERCRED: i32 = 17;
pub const SO_RCVTIMEO: i32 = 20;

pub const CLONE_VM: usize = 0x100;
/// kcmp(2) type: do two processes share one address space?
pub const KCMP_VM: usize = 1;
pub const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
pub const FUTEX_WAIT: usize = 0;

pub const MS_RDONLY: usize = 1;
pub const MS_NOSUID: usize = 2;
pub const MS_NODEV: usize = 4;
pub const MS_NOEXEC: usize = 8;
pub const MS_SYNCHRONOUS: usize = 16;
pub const MS_REMOUNT: usize = 32;
pub const MS_NOATIME: usize = 1024;
pub const MS_NODIRATIME: usize = 2048;
pub const MS_BIND: usize = 4096;
pub const MS_RELATIME: usize = 1 << 21;
pub const MS_STRICTATIME: usize = 1 << 24;
pub const MNT_DETACH: i32 = 2;

pub const RLIMIT_CORE: usize = 4;
pub const RLIMIT_NPROC: usize = 6;
pub const RLIMIT_NOFILE: usize = 7;
pub const RLIMIT_MEMLOCK: usize = 8;
pub const RLIMIT_AS: usize = 9;
pub const RLIM_INFINITY: u64 = u64::MAX;

pub const RB_AUTOBOOT: usize = 0x01234567;
pub const RB_HALT_SYSTEM: usize = 0xcdef0123;
pub const RB_POWER_OFF: usize = 0x4321fedc;
pub const RB_KEXEC: usize = 0x45584543;
/// reboot(2) command that makes Ctrl-Alt-Del send SIGINT to PID 1 instead of
/// resetting the machine on the spot (the kernel's default, `C_A_D = 1`).
pub const LINUX_REBOOT_CMD_CAD_OFF: usize = 0;
const LINUX_REBOOT_MAGIC1: usize = 0xfee1dead;
const LINUX_REBOOT_MAGIC2: usize = 672_274_793;

/// Inode number of the initial PID namespace (`PROC_PID_INIT_INO` in
/// `include/linux/proc_ns.h`): fixed by the kernel, so `/proc/self/ns/pid`
/// having it means this process lives in the root PID namespace.
pub const PROC_PID_INIT_INO: u64 = 0xEFFF_FFFC;

pub const CLOCK_MONOTONIC: i32 = 1;
pub const CLOCK_BOOTTIME: i32 = 7;
pub const CLOCK_REALTIME: i32 = 0;

pub const PROC_SUPER_MAGIC: u64 = 0x9fa0;
pub const SYSFS_MAGIC: u64 = 0x62656572;
pub const TMPFS_MAGIC: u64 = 0x0102_1994;
pub const DEVTMPFS_MAGIC: u64 = 0x9fa2;
pub const DEVPTS_SUPER_MAGIC: u64 = 0x1cd1;
pub const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;
pub const CGROUP_SUPER_MAGIC: u64 = 0x27e0eb;
pub const OVERLAYFS_SUPER_MAGIC: u64 = 0x794c_7630;
pub const SELINUX_MAGIC: u64 = 0xf97c_ff8c;

pub const TIOCSCTTY: usize = 0x540e;
pub const DRM_IOCTL_SET_MASTER: usize = 0x641e;
pub const DRM_IOCTL_DROP_MASTER: usize = 0x641f;
pub const EVIOCREVOKE: usize = 0x4004_4591;
pub const VT_OPENQRY: usize = 0x5600;
pub const VT_SETMODE: usize = 0x5602;
pub const VT_GETSTATE: usize = 0x5603;
pub const VT_RELDISP: usize = 0x5605;
pub const VT_ACTIVATE: usize = 0x5606;
pub const VT_WAITACTIVE: usize = 0x5607;
pub const VT_AUTO: u8 = 0;
pub const VT_PROCESS: u8 = 1;
pub const VT_ACKACQ: usize = 2;
pub const KDSETMODE: usize = 0x4B3A;
pub const KD_TEXT: usize = 0;
pub const KD_GRAPHICS: usize = 1;
pub const KDSKBMODE: usize = 0x4B45;
pub const SIOCGIFFLAGS: usize = 0x8913;
pub const SIOCSIFFLAGS: usize = 0x8914;
pub const IFF_UP: u16 = 0x1;

// rtnetlink & uevent netlink (linux/netlink.h, linux/rtnetlink.h, linux/if_link.h)
pub const NETLINK_ROUTE: i32 = 0;
pub const NETLINK_KOBJECT_UEVENT: i32 = 15;
pub const RTM_SETLINK: u16 = 19;
pub const NLMSG_ERROR: u16 = 2;
pub const NLM_F_REQUEST: u16 = 1;
pub const NLM_F_ACK: u16 = 4;
pub const IFLA_IFNAME: u16 = 3;
pub const SIZEOF_NLMSGHDR: usize = 16;
pub const SIZEOF_IFINFOMSG: usize = 16;
pub const SIZEOF_NLMSGERR: usize = 20;
pub const SIZEOF_SOCKADDR_NL: usize = 12;

pub const FS_IOC_GETFLAGS: usize = 0x8008_6601;
pub const FS_IOC_SETFLAGS: usize = 0x4008_6602;
pub const RNDADDENTROPY: usize = 0x4008_5203;
pub const LOCK_EX: i32 = 2;
pub const LOCK_UN: i32 = 8;
pub const SWAP_FLAG_PREFER: i32 = 0x8000;
pub const SWAP_FLAG_PRIO_MASK: i32 = 0x7fff;
pub const SWAP_FLAG_PRIO_SHIFT: i32 = 0;

/// `statfs.f_flags` bit: mounted read-only.
pub const ST_RDONLY: u64 = 1;
pub const STATFS_OFF_FLAGS: usize = 80;

pub const PR_SET_NAME: i32 = 15;
pub const PR_SET_CHILD_SUBREAPER: i32 = 36;

pub const WNOHANG: usize = 1;
pub const __WALL: usize = 0x4000_0000;
pub const MSG_NOSIGNAL: usize = 0x4000;
pub const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;
pub const SCM_RIGHTS: i32 = 1;
pub const PROT_READ: usize = 1;
pub const PROT_WRITE: usize = 2;
pub const MAP_PRIVATE: usize = 2;
pub const MAP_ANONYMOUS: usize = 0x20;
pub const PRIO_PROCESS: usize = 0;
pub const F_GETFD: usize = 1;
pub const F_GETFL: usize = 3;
pub const F_DUPFD_CLOEXEC: usize = 1030;
pub const F_SETFL: usize = 4;
pub const SFD_NONBLOCK: i32 = o::NONBLOCK;

// Layout facts about x86_64 kernel ABIs that the code below relies on.
// tests/check_sys_numbers.py verifies every constant in this file against the
// C headers, including these sizes/offsets.
pub const PATH_MAX: usize = 4096;
pub const UNIX_PATH_MAX: usize = 108;
pub const SIZEOF_SOCKADDR_UN: usize = 110;
pub const SIZEOF_SOCKADDR_IN: usize = 16;
pub const SIZEOF_SOCKADDR_IN6: usize = 28;
pub const SIZEOF_UCRED: usize = 12;
pub const SIZEOF_EPOLL_EVENT: usize = 12;
pub const SIZEOF_IFREQ: usize = 40;
pub const SIZEOF_MSGHDR: usize = 56;
pub const SIZEOF_CMSGHDR: usize = 16;
pub const SIZEOF_STAT: usize = 144;
pub const SIZEOF_STATFS: usize = 120;
pub const SIZEOF_VT_MODE: usize = 8;
pub const SIZEOF_VT_STAT: usize = 6;
pub const IFNAMSIZ: usize = 16;
/// Byte offsets of fields in x86_64 `struct stat`.
pub const STAT_OFF_MODE: usize = 24;
pub const STAT_OFF_UID: usize = 28;
pub const STAT_OFF_GID: usize = 32;
pub const STAT_OFF_RDEV: usize = 40;
pub const STAT_OFF_SIZE: usize = 48;
/// Byte offsets of fields in `struct linux_dirent64`.
pub const DIRENT64_OFF_RECLEN: usize = 16;
pub const DIRENT64_OFF_TYPE: usize = 18;
pub const DIRENT64_OFF_NAME: usize = 19;

// ----------------------------------------------------------------- structures

/// `struct epoll_event`: packed, 12 bytes.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
}

#[repr(C)]
pub struct SockAddrUn {
    pub family: u16,
    pub path: [u8; UNIX_PATH_MAX],
}

const _: () = assert!(core::mem::size_of::<SockAddrUn>() == SIZEOF_SOCKADDR_UN);
const _: () = assert!(core::mem::size_of::<SockAddrNl>() == SIZEOF_SOCKADDR_NL);
const _: () = assert!(core::mem::size_of::<Ucred>() == SIZEOF_UCRED);
const _: () = assert!(core::mem::size_of::<SockAddrIn>() == SIZEOF_SOCKADDR_IN);
const _: () = assert!(core::mem::size_of::<SockAddrIn6>() == SIZEOF_SOCKADDR_IN6);
const _: () = assert!(core::mem::size_of::<EpollEvent>() == SIZEOF_EPOLL_EVENT);
const _: () = assert!(core::mem::size_of::<IfReq>() == SIZEOF_IFREQ);
const _: () = assert!(core::mem::size_of::<Timespec>() == 16);
const _: () = assert!(core::mem::size_of::<MsgHdr>() == SIZEOF_MSGHDR);
const _: () = assert!(core::mem::size_of::<CMsgHdr>() == SIZEOF_CMSGHDR);
const _: () = assert!(core::mem::size_of::<VtMode>() == SIZEOF_VT_MODE);
const _: () = assert!(core::mem::size_of::<VtStat>() == SIZEOF_VT_STAT);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VtMode {
    pub mode: u8,
    pub waitv: u8,
    pub relsig: i16,
    pub acqsig: i16,
    pub frsig: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VtStat {
    pub v_active: u16,
    pub v_signal: u16,
    pub v_state: u16,
}

#[repr(C)]
pub struct MsgHdr {
    pub msg_name: usize,
    pub msg_namelen: u32,
    pub pad0: u32,
    pub msg_iov: usize,
    pub msg_iovlen: usize,
    pub msg_control: usize,
    pub msg_controllen: usize,
    pub msg_flags: i32,
    pub pad1: u32,
}

#[repr(C)]
pub struct CMsgHdr {
    pub cmsg_len: usize,
    pub cmsg_level: i32,
    pub cmsg_type: i32,
}

impl SockAddrUn {
    /// Fails if the path does not fit or contains a NUL byte.
    pub fn new(path: &[u8]) -> Res<Self> {
        if path.is_empty() || path.len() >= UNIX_PATH_MAX || path.contains(&0) {
            return Err(Errno::INVAL);
        }
        let mut sa = SockAddrUn { family: AF_UNIX as u16, path: [0; UNIX_PATH_MAX] };
        sa.path[..path.len()].copy_from_slice(path);
        Ok(sa)
    }
    /// Abstract Unix socket address (`\0` + name).
    pub fn abstract_addr(name: &[u8]) -> Res<(Self, u32)> {
        if name.is_empty() || name.len() >= UNIX_PATH_MAX || name.contains(&0) {
            return Err(Errno::INVAL);
        }
        let mut sa = SockAddrUn { family: AF_UNIX as u16, path: [0; UNIX_PATH_MAX] };
        sa.path[0] = 0;
        sa.path[1..1 + name.len()].copy_from_slice(name);
        Ok((sa, (2 + 1 + name.len()) as u32))
    }
    pub fn len(&self) -> u32 {
        (2 + UNIX_PATH_MAX) as u32
    }
}

/// `struct sockaddr_nl` for AF_NETLINK sockets.
#[repr(C)]
pub struct SockAddrNl {
    pub family: u16,
    pub pad: u16,
    pub pid: u32,
    pub groups: u32,
}

/// `struct sockaddr_in`; `port` is in network byte order.
#[repr(C)]
pub struct SockAddrIn {
    pub family: u16,
    pub port: u16,
    pub addr: [u8; 4],
    pub zero: [u8; 8],
}

/// `struct sockaddr_in6`; `port` is in network byte order.
#[repr(C)]
pub struct SockAddrIn6 {
    pub family: u16,
    pub port: u16,
    pub flowinfo: u32,
    pub addr: [u8; 16],
    pub scope_id: u32,
}

#[repr(C)]
pub struct Ucred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct IoVec {
    pub base: usize,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Timespec {
    pub sec: i64,
    pub nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RLimit {
    pub cur: u64,
    pub max: u64,
}

/// `struct ifreq` (name + flags union) as used with SIOCGIFFLAGS/SIOCSIFFLAGS.
#[repr(C)]
pub struct IfReq {
    pub name: [u8; IFNAMSIZ],
    pub flags: u16,
    pub pad: [u8; 22],
}

// --------------------------------------------------------------- file system

/// NUL-terminates `path` on the stack and hands the pointer to `f`, which
/// must make the syscall and return its result. Uses a small uninitialized
/// stack buffer for the common case (< 256 bytes) to avoid zeroing 4 KiB per
/// syscall.
#[inline]
pub fn with_path<T>(path: &[u8], f: impl FnOnce(*const u8) -> Res<T>) -> Res<T> {
    if path.len() > PATH_MAX {
        return Err(Errno::NAMETOOLONG);
    }
    if path.contains(&0) {
        return Err(Errno::INVAL);
    }
    if path.len() < 256 {
        let mut buf = core::mem::MaybeUninit::<[u8; 256]>::uninit();
        let ptr = buf.as_mut_ptr() as *mut u8;
        unsafe {
            core::ptr::copy_nonoverlapping(path.as_ptr(), ptr, path.len());
            *ptr.add(path.len()) = 0;
        }
        return f(ptr as *const u8);
    }
    let mut buf = core::mem::MaybeUninit::<[u8; PATH_MAX + 1]>::uninit();
    let ptr = buf.as_mut_ptr() as *mut u8;
    unsafe {
        core::ptr::copy_nonoverlapping(path.as_ptr(), ptr, path.len());
        *ptr.add(path.len()) = 0;
    }
    f(ptr as *const u8)
}

#[inline]
pub fn open(path: &[u8], flags: i32, mode: u32) -> Res<RawFd> {
    with_path(path, |p| unsafe {
        ck(sc4(nr::OPENAT, AT_FDCWD as usize, p as usize, (flags | o::CLOEXEC) as usize, mode as usize))
    })
    .map(|fd| fd as RawFd)
}

#[inline]
pub fn read(fd: RawFd, buf: &mut [u8]) -> Res<usize> {
    unsafe { ck(sc3(nr::READ, fd as usize, buf.as_mut_ptr() as usize, buf.len())) }
}

#[inline]
pub fn write(fd: RawFd, buf: &[u8]) -> Res<usize> {
    unsafe { ck(sc3(nr::WRITE, fd as usize, buf.as_ptr() as usize, buf.len())) }
}

/// Writes everything, retrying on short writes and EINTR.
pub fn write_all(fd: RawFd, mut buf: &[u8]) -> Res<()> {
    while !buf.is_empty() {
        match write(fd, buf) {
            Ok(0) => return Err(Errno::IO),
            Ok(n) => buf = &buf[n..],
            Err(Errno::INTR) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn writev_all(fd: RawFd, iovs: &mut [IoVec]) -> Res<()> {
    let mut done = 0usize;
    while done < iovs.len() {
        let n = match unsafe { ck(sc3(nr::WRITEV, fd as usize, iovs[done..].as_ptr() as usize, iovs.len() - done)) } {
            Ok(0) => return Err(Errno::IO),
            Ok(n) => n,
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e),
        };
        let mut left = n;
        while done < iovs.len() {
            if left >= iovs[done].len {
                left -= iovs[done].len;
                done += 1;
            } else {
                iovs[done].base += left;
                iovs[done].len -= left;
                break;
            }
        }
    }
    Ok(())
}

/// Moves `fd`'s file offset to `off` from the start.
pub fn seek_to(fd: RawFd, off: u64) -> Res<()> {
    unsafe { ck(sc3(nr::LSEEK, fd as usize, off as usize, 0 /* SEEK_SET */)) }.map(|_| ())
}

pub fn close(fd: RawFd) -> Res<()> {
    unsafe { ck(sc1(nr::CLOSE, fd as usize)) }.map(|_| ())
}

/// Closes and forgets a descriptor, ignoring errors (best-effort cleanup paths).
pub fn close_quiet(fd: RawFd) {
    let _ = close(fd);
}

pub fn dup3(old: RawFd, new: RawFd) -> Res<()> {
    unsafe { ck(sc3(nr::DUP3, old as usize, new as usize, 0)) }.map(|_| ())
}

pub fn fcntl_dupfd_cloexec(fd: RawFd, min_fd: i32) -> Res<RawFd> {
    unsafe { ck(sc3(nr::FCNTL, fd as usize, F_DUPFD_CLOEXEC, min_fd as usize)) }.map(|v| v as RawFd)
}

pub fn pipe2() -> Res<[RawFd; 2]> {
    let mut fds = [0i32; 2];
    unsafe { ck(sc2(nr::PIPE2, fds.as_mut_ptr() as usize, (o::CLOEXEC | o::NONBLOCK) as usize))? };
    Ok(fds)
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Stat {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub ino: u64,
    pub dev: u64,
    pub rdev: u64,
}

impl Stat {
    pub const DIR: u32 = 0o040000;
    pub const CHR: u32 = 0o020000;
    pub const FIFO: u32 = 0o010000;
    pub const LNK: u32 = 0o120000;
    pub const REG: u32 = 0o100000;
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == Self::DIR
    }
    pub fn is_char(&self) -> bool {
        self.mode & 0o170000 == Self::CHR
    }
    pub fn is_symlink(&self) -> bool {
        self.mode & 0o170000 == Self::LNK
    }
    pub fn is_regular(&self) -> bool {
        self.mode & 0o170000 == Self::REG
    }
    pub fn executable(&self) -> bool {
        self.is_regular() && self.mode & 0o111 != 0
    }
}

fn fstatat(path: &[u8], flags: i32) -> Res<Stat> {
    fstatat_in(AT_FDCWD, path, flags)
}

pub fn fstatat_in(dirfd: RawFd, path: &[u8], flags: i32) -> Res<Stat> {
    let mut b = [0u64; SIZEOF_STAT / 8];
    with_path(path, |p| unsafe {
        ck(sc4(nr::NEWFSTATAT, dirfd as usize, p as usize, b.as_mut_ptr() as usize, flags as usize))
    })?;
    let u32_at = |off: usize| {
        let w = b[off / 8];
        if off % 8 == 0 { w as u32 } else { (w >> 32) as u32 }
    };
    let u64_at = |off: usize| b[off / 8];
    Ok(Stat {
        mode: u32_at(STAT_OFF_MODE),
        uid: u32_at(STAT_OFF_UID),
        gid: u32_at(STAT_OFF_GID),
        size: u64_at(STAT_OFF_SIZE),
        ino: b[1],
        dev: b[0],
        rdev: u64_at(STAT_OFF_RDEV),
    })
}

pub fn stat(path: &[u8]) -> Res<Stat> {
    fstatat(path, 0)
}

pub fn lstat(path: &[u8]) -> Res<Stat> {
    fstatat(path, AT_SYMLINK_NOFOLLOW)
}

pub fn exists(path: &[u8]) -> bool {
    stat(path).is_ok()
}

pub fn fs_type(path: &[u8]) -> Res<u64> {
    // `struct statfs64`: f_type is the first long.
    let mut b = [0u64; SIZEOF_STATFS / 8];
    with_path(path, |p| unsafe { ck(sc2(nr::STATFS, p as usize, b.as_mut_ptr() as usize)) })?;
    Ok(b[0])
}

/// `statfs(2)` mount flags (`ST_*`) of the filesystem holding `path`.
pub fn fs_flags(path: &[u8]) -> Res<u64> {
    let mut b = [0u64; SIZEOF_STATFS / 8];
    with_path(path, |p| unsafe { ck(sc2(nr::STATFS, p as usize, b.as_mut_ptr() as usize)) })?;
    Ok(b[STATFS_OFF_FLAGS / 8])
}

/// `fstat(2)` of an open descriptor.
pub fn fstat(fd: RawFd) -> Res<Stat> {
    let mut b = [0u64; SIZEOF_STAT / 8];
    unsafe { ck(sc2(nr::FSTAT, fd as usize, b.as_mut_ptr() as usize))? };
    Ok(Stat {
        mode: b[3] as u32,
        uid: (b[3] >> 32) as u32,
        gid: b[4] as u32,
        size: b[6],
        ino: b[1],
        dev: b[0],
        rdev: b[STAT_OFF_RDEV / 8],
    })
}

pub struct DirEnt {
    pub name: String,
    pub dtype: u8,
}

pub const DT_UNKNOWN: u8 = 0;
pub const DT_DIR: u8 = 4;
pub const DT_REG: u8 = 8;
pub const DT_LNK: u8 = 10;

/// Visits every entry (except `.` and `..`) in `path` without heap allocation.
pub fn read_dir_each(path: &[u8], f: impl FnMut(&[u8], u8) -> bool) -> Res<()> {
    let fd = open(path, o::RDONLY | o::DIRECTORY, 0)?;
    let res = read_dir_each_fd(fd, f);
    close_quiet(fd);
    res
}

/// [`read_dir_each`] on a directory that is already open (left open).
pub fn read_dir_each_fd(fd: RawFd, mut f: impl FnMut(&[u8], u8) -> bool) -> Res<()> {
    let mut raw = core::mem::MaybeUninit::<[u8; 8192]>::uninit();
    let buf_ptr = raw.as_mut_ptr() as *mut u8;
    let res = loop {
        let n = match unsafe { ck(sc3(nr::GETDENTS64, fd as usize, buf_ptr as usize, 8192)) } {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) => break Err(e),
        };
        let buf = unsafe { core::slice::from_raw_parts(buf_ptr, n) };
        let mut off = 0;
        while off + DIRENT64_OFF_NAME <= n {
            let reclen = u16::from_ne_bytes([buf[off + DIRENT64_OFF_RECLEN], buf[off + DIRENT64_OFF_RECLEN + 1]]) as usize;
            if reclen < DIRENT64_OFF_NAME + 1 || off + reclen > n {
                return Err(Errno::IO);
            }
            let name = &buf[off + DIRENT64_OFF_NAME..off + reclen];
            let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            let name = &name[..end];
            if name != b"." && name != b".." {
                if !f(name, buf[off + DIRENT64_OFF_TYPE]) {
                    return Ok(());
                }
            }
            off += reclen;
        }
    };
    res
}

/// Lists a directory in kernel order (callers sort).
pub fn read_dir(path: &[u8]) -> Res<Vec<DirEnt>> {
    let fd = open(path, o::RDONLY | o::DIRECTORY, 0)?;
    let res = read_dir_fd(fd);
    close_quiet(fd);
    res
}

fn read_dir_fd(fd: RawFd) -> Res<Vec<DirEnt>> {
    let mut out = Vec::new();
    let mut raw = core::mem::MaybeUninit::<[u8; 8192]>::uninit();
    let buf_ptr = raw.as_mut_ptr() as *mut u8;
    loop {
        let n = unsafe { ck(sc3(nr::GETDENTS64, fd as usize, buf_ptr as usize, 8192))? };
        if n == 0 {
            return Ok(out);
        }
        let buf = unsafe { core::slice::from_raw_parts(buf_ptr, n) };
        let mut off = 0;
        while off + DIRENT64_OFF_NAME <= n {
            // linux_dirent64: ino(8) off(8) reclen(2) d_type(1) name[]
            let reclen = u16::from_ne_bytes([buf[off + DIRENT64_OFF_RECLEN], buf[off + DIRENT64_OFF_RECLEN + 1]]) as usize;
            if reclen < DIRENT64_OFF_NAME + 1 || off + reclen > n {
                return Err(Errno::IO);
            }
            let name = &buf[off + DIRENT64_OFF_NAME..off + reclen];
            let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            let name = &name[..end];
            if name == b"." || name == b".." {
                off += reclen;
                continue;
            }
            out.push(DirEnt { name: String::from_utf8_lossy(name).into_owned(), dtype: buf[off + DIRENT64_OFF_TYPE] });
            off += reclen;
        }
    }
}

pub fn read_link(path: &[u8]) -> Res<Option<Vec<u8>>> {
    let mut buf = [0u8; PATH_MAX];
    let r = with_path(path, |p| unsafe { ck(sc4(nr::READLINKAT, AT_FDCWD as usize, p as usize, buf.as_mut_ptr() as usize, buf.len())) });
    match r {
        Ok(n) => Ok(Some(buf[..n].to_vec())),
        // EINVAL: `path` is not a symlink.
        Err(Errno::INVAL) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Resolves a path that may end in a chain of symlinks, returning the final
/// target path (absolute or relative to the link's directory, not normalized).
pub fn resolve_link(path: &[u8], max_depth: usize) -> Vec<u8> {
    let mut cur = path.to_vec();
    for _ in 0..max_depth {
        match read_link(&cur) {
            Ok(Some(target)) => {
                if target.first() == Some(&b'/') {
                    cur = target;
                } else {
                    let slash = cur.iter().rposition(|&b| b == b'/').unwrap_or(0);
                    let mut joined = cur[..slash + 1].to_vec();
                    joined.extend_from_slice(&target);
                    cur = joined;
                }
            }
            _ => return cur,
        }
    }
    cur
}

pub fn read_file(path: &[u8], limit: usize) -> Res<Vec<u8>> {
    let fd = open(path, o::RDONLY, 0)?;
    let res = read_fd_all(fd, limit);
    close_quiet(fd);
    res
}

pub fn read_fd_all(fd: RawFd, limit: usize) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    let mut raw = core::mem::MaybeUninit::<[u8; 4096]>::uninit();
    let ptr = raw.as_mut_ptr() as *mut u8;
    loop {
        let n = unsafe { ck(sc3(nr::READ, fd as usize, ptr as usize, 4096))? };
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > limit {
            return Err(Errno::INVAL);
        }
        out.extend_from_slice(unsafe { core::slice::from_raw_parts(ptr, n) });
    }
}

/// Reads at most `buf.len()` bytes from an already-open descriptor into `buf`
/// without allocating. Returns the number of bytes read.
pub fn read_into_fd(fd: RawFd, buf: &mut [u8]) -> Res<usize> {
    let mut total = 0;
    while total < buf.len() {
        match read(fd, &mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// Reads at most `buf.len()` bytes of a file relative to `dirfd` into `buf`
/// without allocating. Returns the number of bytes read.
pub fn read_into_at(dirfd: RawFd, path: &[u8], buf: &mut [u8]) -> Res<usize> {
    let fd = openat(dirfd, path, o::RDONLY, 0)?;
    let res = read_into_fd(fd, buf);
    close_quiet(fd);
    res
}

/// Reads at most `buf.len()` bytes of a small file (a `/proc` or `/sys`
/// attribute) into `buf` without allocating. Returns the number of bytes read.
pub fn read_into(path: &[u8], buf: &mut [u8]) -> Res<usize> {
    read_into_at(AT_FDCWD, path, buf)
}

/// Writes `data` to an existing kernel attribute file (never creates or
/// truncates). Safe to call from a `CLONE_VM` child: it does not allocate.
pub fn write_attr(path: &[u8], data: &[u8]) -> Res<()> {
    let fd = open(path, o::WRONLY, 0)?;
    let res = write_all(fd, data);
    close_quiet(fd);
    res
}

pub fn write_file(path: &[u8], data: &[u8], mode: u32) -> Res<()> {
    let fd = open(path, o::WRONLY | o::CREAT | o::TRUNC, mode)?;
    let res = write_all(fd, data);
    close_quiet(fd);
    res
}

pub fn mkdir(path: &[u8], mode: u32) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc3(nr::MKDIRAT, AT_FDCWD as usize, p as usize, mode as usize)) }).map(|_| ())
}

/// Creates every missing component of a directory path; an existing directory is fine.
pub fn mkdirs(path: &[u8], mode: u32) -> Res<()> {
    if path.is_empty() || path[0] != b'/' {
        return Err(Errno::INVAL);
    }
    for i in 1..=path.len() {
        if i == path.len() || path[i] == b'/' {
            match mkdir(&path[..i], mode) {
                Ok(()) => {}
                Err(Errno::EXIST) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

pub fn unlink(path: &[u8]) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc3(nr::UNLINKAT, AT_FDCWD as usize, p as usize, 0)) }).map(|_| ())
}

pub fn rename(from: &[u8], to: &[u8]) -> Res<()> {
    with_path(from, |a| {
        with_path(to, |b| unsafe {
            ck(sc5(nr::RENAMEAT, AT_FDCWD as usize, a as usize, AT_FDCWD as usize, b as usize, 0))
        })
    })
    .map(|_| ())
}

pub fn symlink(target: &[u8], linkpath: &[u8]) -> Res<()> {
    with_path(target, |a| {
        with_path(linkpath, |l| unsafe {
            ck(sc3(nr::SYMLINKAT, a as usize, AT_FDCWD as usize, l as usize))
        })
    })
    .map(|_| ())
}

/// Changes a path's owner (follows symlinks).
pub fn chown(path: &[u8], uid: u32, gid: u32) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc5(nr::FCHOWNAT, AT_FDCWD as usize, p as usize, uid as usize, gid as usize, 0)) }).map(|_| ())
}

/// `fchownat(2)` relative to `dirfd`.
pub fn fchownat(dirfd: RawFd, name: &[u8], uid: u32, gid: u32, flags: i32) -> Res<()> {
    with_path(name, |p| unsafe { ck(sc5(nr::FCHOWNAT, dirfd as usize, p as usize, uid as usize, gid as usize, flags as usize)) }).map(|_| ())
}

/// `fchmodat(2)` relative to `dirfd`.
pub fn fchmodat_in(dirfd: RawFd, name: &[u8], mode: u32) -> Res<()> {
    with_path(name, |p| unsafe { ck(sc4(nr::FCHMODAT, dirfd as usize, p as usize, mode as usize, 0)) }).map(|_| ())
}

/// Encodes `(major, minor)` into a Linux `dev_t` (`gnu_dev_makedev`).
#[inline]
pub const fn makedev(major: u32, minor: u32) -> u64 {
    ((minor as u64) & 0xff)
        | (((major as u64) & 0xfff) << 8)
        | (((minor as u64) & !0xff) << 12)
        | (((major as u64) & !0xfff) << 32)
}

#[inline]
pub const fn major(dev: u64) -> u32 {
    (((dev & 0x0000_0000_000f_ff00) >> 8) | ((dev & 0xffff_f000_0000_0000) >> 32)) as u32
}

#[inline]
pub const fn minor(dev: u64) -> u32 {
    ((dev & 0x0000_0000_0000_00ff) | ((dev & 0x0000_0fff_fff0_0000) >> 12)) as u32
}

/// `mknodat(2)` for character or block device nodes (`mode_type` includes `S_IFCHR`/`S_IFBLK`).
pub fn mknodat_dev(dirfd: RawFd, name: &[u8], mode_type: u32, dev: u64) -> Res<()> {
    with_path(name, |p| unsafe { ck(sc4(nr::MKNODAT, dirfd as usize, p as usize, mode_type as usize, dev as usize)) }).map(|_| ())
}

/// `flock(2)` on an open file descriptor.
pub fn flock(fd: RawFd, op: i32) -> Res<()> {
    unsafe { ck(sc2(nr::FLOCK, fd as usize, op as usize)) }.map(|_| ())
}

/// `fsetxattr(2)` on an open file descriptor.
pub fn fsetxattr(fd: RawFd, name: &[u8], value: &[u8], flags: i32) -> Res<()> {
    with_path(name, |n| unsafe {
        ck(sc5(nr::FSETXATTR, fd as usize, n as usize, value.as_ptr() as usize, value.len(), flags as usize))
    })
    .map(|_| ())
}

/// `lsetxattr(2)` on a path without following symlinks.
pub fn lsetxattr(path: &[u8], name: &[u8], value: &[u8], flags: i32) -> Res<()> {
    with_path(path, |p| {
        with_path(name, |n| unsafe {
            ck(sc5(nr::LSETXATTR, p as usize, n as usize, value.as_ptr() as usize, value.len(), flags as usize))
        })
    })
    .map(|_| ())
}

/// `lgetxattr(2)` on a path without following symlinks.
pub fn lgetxattr(path: &[u8], name: &[u8], buf: &mut [u8]) -> Res<usize> {
    with_path(path, |p| {
        with_path(name, |n| unsafe {
            ck(sc4(nr::LGETXATTR, p as usize, n as usize, buf.as_mut_ptr() as usize, buf.len()))
        })
    })
}

/// `openat(2)` relative to `dirfd`; `O_CLOEXEC` is always added.
pub fn openat(dirfd: RawFd, name: &[u8], flags: i32, mode: u32) -> Res<RawFd> {
    with_path(name, |p| unsafe {
        ck(sc4(nr::OPENAT, dirfd as usize, p as usize, (flags | o::CLOEXEC) as usize, mode as usize))
    })
    .map(|fd| fd as RawFd)
}

pub fn mkdirat(dirfd: RawFd, name: &[u8], mode: u32) -> Res<()> {
    with_path(name, |p| unsafe { ck(sc3(nr::MKDIRAT, dirfd as usize, p as usize, mode as usize)) }).map(|_| ())
}

/// Changes the owner of an open file. The descriptor must not be `O_PATH`
/// (the kernel answers EBADF for those).
pub fn fchown(fd: RawFd, uid: u32, gid: u32) -> Res<()> {
    unsafe { ck(sc3(nr::FCHOWN, fd as usize, uid as usize, gid as usize)) }.map(|_| ())
}

/// Opens directory `name` inside `dirfd` without following a symlink there.
/// A symlink is reported as `ELOOP` whatever the open mode: with `O_PATH`
/// the kernel says `ENOTDIR` for it, which also covers plain files.
pub fn open_dir_nofollow(dirfd: RawFd, name: &[u8], flags: i32) -> Res<RawFd> {
    match openat(dirfd, name, flags | o::DIRECTORY | o::NOFOLLOW, 0) {
        Err(Errno::NOTDIR) | Err(Errno::LOOP) => match fstatat_in(dirfd, name, AT_SYMLINK_NOFOLLOW) {
            Ok(st) if st.is_symlink() => Err(Errno::LOOP),
            _ => Err(Errno::NOTDIR),
        },
        r => r,
    }
}

/// Like [`mkdirs`], but safe on paths that other users can write to: every
/// component is opened relative to its parent's descriptor and never through
/// a symlink, so nobody can redirect it elsewhere between two steps. Missing
/// directories are created with `mode`; the last one is then given to
/// `owner` through its own descriptor (`fchown`, never a path).
///
/// Fails with `ELOOP` if any component is a symlink (even one that exists
/// legitimately, such as `/var/run`: the real path must be used) and
/// `ENOTDIR` if one is not a directory; nothing is created beyond that point
/// and nothing is chowned. Allocation-free: it runs on every service start.
pub fn mkdirs_nofollow(path: &[u8], mode: u32, owner: Option<(u32, u32)>) -> Res<()> {
    if path.first() != Some(&b'/') {
        return Err(Errno::INVAL);
    }
    let mut dir = open(b"/", o::PATH | o::DIRECTORY, 0)?;
    let mut comps = path.split(|&b| b == b'/').filter(|c| !c.is_empty() && *c != b".").peekable();
    // Stays EINVAL for a path without components ("/").
    let mut res = Err(Errno::INVAL);
    while let Some(comp) = comps.next() {
        if comp == b".." {
            res = Err(Errno::INVAL);
            break;
        }
        let last = comps.peek().is_none();
        // The last directory is opened readable: fchown() needs a real
        // descriptor, not an O_PATH one.
        let flags = if last { o::RDONLY } else { o::PATH };
        let next = match open_dir_nofollow(dir, comp, flags) {
            Err(Errno::NOENT) => match mkdirat(dir, comp, mode) {
                // Created by someone else meanwhile: still checked below.
                Ok(()) | Err(Errno::EXIST) => open_dir_nofollow(dir, comp, flags),
                Err(e) => Err(e),
            },
            r => r,
        };
        match next {
            Ok(fd) => {
                close_quiet(dir);
                dir = fd;
            }
            Err(e) => {
                res = Err(e);
                break;
            }
        }
        if last {
            res = match owner {
                Some((uid, gid)) => fchown(dir, uid, gid),
                None => Ok(()),
            };
        }
    }
    close_quiet(dir);
    res
}

/// `unlinkat(2)`: removes `name` inside `dirfd` (`AT_REMOVEDIR` for a directory).
pub fn unlinkat(dirfd: RawFd, name: &[u8], flags: i32) -> Res<()> {
    with_path(name, |p| unsafe { ck(sc3(nr::UNLINKAT, dirfd as usize, p as usize, flags as usize)) }).map(|_| ())
}

/// `symlinkat(2)`: creates `name` inside `dirfd` pointing at `target`.
pub fn symlinkat(target: &[u8], dirfd: RawFd, name: &[u8]) -> Res<()> {
    with_path(target, |a| with_path(name, |l| unsafe { ck(sc3(nr::SYMLINKAT, a as usize, dirfd as usize, l as usize)) })).map(|_| ())
}

/// `readlinkat(2)`; `Ok(None)` if `name` is not a symlink.
pub fn readlinkat(dirfd: RawFd, name: &[u8]) -> Res<Option<Vec<u8>>> {
    let mut buf = [0u8; PATH_MAX];
    let r = with_path(name, |p| unsafe { ck(sc4(nr::READLINKAT, dirfd as usize, p as usize, buf.as_mut_ptr() as usize, buf.len())) });
    match r {
        Ok(n) => Ok(Some(buf[..n].to_vec())),
        Err(Errno::INVAL) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `mknodat(2)` of a FIFO (`mode` carries only permission bits).
pub fn mkfifoat(dirfd: RawFd, name: &[u8], mode: u32) -> Res<()> {
    with_path(name, |p| unsafe { ck(sc4(nr::MKNODAT, dirfd as usize, p as usize, (S_IFIFO | mode) as usize, 0)) }).map(|_| ())
}

pub fn ftruncate(fd: RawFd, len: u64) -> Res<()> {
    unsafe { ck(sc2(nr::FTRUNCATE, fd as usize, len as usize)) }.map(|_| ())
}

/// Reads exactly `buf.len()` bytes at `off` (a block device or image).
pub fn read_exact_at(fd: RawFd, off: u64, buf: &mut [u8]) -> bool {
    if seek_to(fd, off).is_err() {
        return false;
    }
    let mut done = 0;
    while done < buf.len() {
        match read(fd, &mut buf[done..]) {
            Ok(0) => return false,
            Ok(n) => done += n,
            Err(Errno::INTR) => {}
            Err(_) => return false,
        }
    }
    true
}

pub fn rmdir(path: &[u8]) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc3(nr::UNLINKAT, AT_FDCWD as usize, p as usize, AT_REMOVEDIR as usize)) }).map(|_| ())
}

/// Changes a file's permission bits by path. (`fchmod` on a socket
/// descriptor does not touch the socket's inode; this does.)
pub fn chmod_path(path: &[u8], mode: u32) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc4(nr::FCHMODAT, AT_FDCWD as usize, p as usize, mode as usize, 0)) }).map(|_| ())
}

pub fn chdir(path: &[u8]) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc1(nr::CHDIR, p as usize)) }).map(|_| ())
}

pub fn chmod(fd: RawFd, mode: u32) -> Res<()> {
    unsafe { ck(sc2(nr::FCHMOD, fd as usize, mode as usize)) }.map(|_| ())
}

pub fn fcntl(fd: RawFd, cmd: usize) -> Res<usize> {
    unsafe { ck(sc2(nr::FCNTL, fd as usize, cmd)) }
}

/// `fcntl(2)` with an integer argument.
pub fn fcntl_arg(fd: RawFd, cmd: usize, arg: usize) -> Res<usize> {
    unsafe { ck(sc3(nr::FCNTL, fd as usize, cmd, arg)) }
}

pub const F_SETFD: usize = 2;
pub const FD_CLOEXEC: usize = 1;

pub fn set_nonblocking(fd: RawFd, on: bool) -> Res<()> {
    let mut flags = fcntl(fd, F_GETFL)?;
    let want = if on { flags | o::NONBLOCK as usize } else { flags & !(o::NONBLOCK as usize) };
    if want != flags {
        flags = want;
        unsafe { ck(sc3(nr::FCNTL, fd as usize, F_SETFL, flags))? };
    }
    Ok(())
}

// --------------------------------------------------------------------- memory

pub fn mmap_anon(len: usize) -> Res<usize> {
    // PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS
    unsafe { ck(sc6(nr::MMAP, 0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, usize::MAX, 0)) }
}

/// Read-only private file mapping for loading large read-only blobs (such as SELinux policy).
pub fn mmap_file_ro(fd: RawFd, len: usize) -> Res<usize> {
    unsafe { ck(sc6(nr::MMAP, 0, len, PROT_READ, MAP_PRIVATE, fd as usize, 0)) }
}

pub const MADV_DONTNEED: usize = 4;

pub const CLONE_NEWNS: usize = 0x20000;
pub const MS_REC: usize = 0x4000;
pub const MS_PRIVATE: usize = 0x40000;
pub const MS_SLAVE: usize = 0x80000;
pub const PR_SET_KEEPCAPS: i32 = 8;
pub const PR_CAPBSET_DROP: i32 = 24;
pub const PR_SET_NO_NEW_PRIVS: i32 = 38;
pub const PR_CAP_AMBIENT: i32 = 47;
pub const PR_CAP_AMBIENT_RAISE: usize = 2;
pub const PR_CAP_AMBIENT_CLEAR_ALL: usize = 4;
pub const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
/// `mount_setattr(2)`: apply to the whole mount tree below the path.
pub const AT_RECURSIVE: usize = 0x8000;
pub const MOUNT_ATTR_RDONLY: u64 = 0x1;
pub const SIZEOF_MOUNT_ATTR: usize = 32;
/// `ioctl` requests of the watchdog drivers (`linux/watchdog.h`).
pub const WDIOC_KEEPALIVE: usize = 0x8004_5705;
pub const WDIOC_SETTIMEOUT: usize = 0xc004_5706;

/// `struct mount_attr` of mount_setattr(2).
#[repr(C)]
pub struct MountAttr {
    pub attr_set: u64,
    pub attr_clr: u64,
    pub propagation: u64,
    pub userns_fd: u64,
}

/// `struct __user_cap_header_struct` and `__user_cap_data_struct`.
#[repr(C)]
pub struct CapHeader {
    pub version: u32,
    pub pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CapData {
    pub effective: u32,
    pub permitted: u32,
    pub inheritable: u32,
}

/// `prctl(2)` with all four arguments.
pub fn prctl4(option: i32, a2: usize, a3: usize, a4: usize, a5: usize) -> Res<usize> {
    unsafe { ck(sc5(nr::PRCTL, option as usize, a2, a3, a4, a5)) }
}

pub fn unshare(flags: usize) -> Res<()> {
    unsafe { ck(sc1(nr::UNSHARE, flags)) }.map(|_| ())
}

/// `capset(2)` for the calling thread, version 3: `data[0]` holds capabilities
/// 0-31, `data[1]` 32-63.
pub fn capset(data: &[CapData; 2]) -> Res<()> {
    let hdr = CapHeader { version: LINUX_CAPABILITY_VERSION_3, pid: 0 };
    unsafe { ck(sc2(nr::CAPSET, &hdr as *const CapHeader as usize, data.as_ptr() as usize)) }.map(|_| ())
}

/// `mount(2)` on NUL-terminated strings the caller holds (a null pointer
/// for "none"). No stack buffers and no allocation: for the child between
/// `clone` and `execve`, whose stack is a few KiB.
///
/// # Safety
/// Every non-null pointer must point at a NUL-terminated string.
pub unsafe fn mount_c(src: *const u8, target: *const u8, fstype: *const u8, flags: usize, data: *const u8) -> Res<()> {
    unsafe { ck(sc6(nr::MOUNT, src as usize, target as usize, fstype as usize, flags, data as usize, 0)) }.map(|_| ())
}

/// `mount_setattr(2)` on `path` (NUL-terminated).
///
/// # Safety
/// `path` must point at a NUL-terminated string.
pub unsafe fn mount_setattr_c(dirfd: RawFd, path: *const u8, flags: usize, attr: &MountAttr) -> Res<()> {
    unsafe { ck(sc5(nr::MOUNT_SETATTR, dirfd as usize, path as usize, flags, attr as *const MountAttr as usize, SIZEOF_MOUNT_ATTR)) }.map(|_| ())
}

/// `openat(2)` on a NUL-terminated path, no stack buffer.
///
/// # Safety
/// `path` must point at a NUL-terminated string.
pub unsafe fn openat_c(dirfd: RawFd, path: *const u8, flags: i32) -> Res<RawFd> {
    unsafe { ck(sc4(nr::OPENAT, dirfd as usize, path as usize, flags as usize, 0)) }.map(|fd| fd as RawFd)
}

/// `openat2(2)` `resolve` bits (`linux/openat2.h`).
pub const RESOLVE_NO_XDEV: u64 = 0x01;
pub const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
pub const RESOLVE_NO_SYMLINKS: u64 = 0x04;
pub const SIZEOF_OPEN_HOW: usize = 24;
/// `AT_EMPTY_PATH`: the descriptor itself is the file.
pub const AT_EMPTY_PATH: usize = 0x1000;

/// `struct open_how` of openat2(2).
#[repr(C)]
pub struct OpenHow {
    pub flags: u64,
    pub mode: u64,
    pub resolve: u64,
}

/// `openat2(2)` on a NUL-terminated path, no stack buffer. `ENOSYS` before
/// Linux 5.6.
///
/// # Safety
/// `path` must point at a NUL-terminated string.
pub unsafe fn openat2_c(dirfd: RawFd, path: *const u8, how: &OpenHow) -> Res<RawFd> {
    unsafe { ck(sc4(nr::OPENAT2, dirfd as usize, path as usize, how as *const OpenHow as usize, SIZEOF_OPEN_HOW)) }.map(|fd| fd as RawFd)
}

/// Opens `name` inside `dirfd` (an `O_CLOEXEC` descriptor) with the `RESOLVE_*`
/// restrictions `resolve`; `None` where the kernel has no `openat2`.
pub fn openat2(dirfd: RawFd, name: &[u8], flags: i32, resolve: u64) -> Option<Res<RawFd>> {
    let how = OpenHow { flags: (flags | o::CLOEXEC) as u64, mode: 0, resolve };
    match with_path(name, |p| unsafe { openat2_c(dirfd, p, &how) }) {
        Err(Errno::NOSYS) => None,
        r => Some(r),
    }
}

/// Opens directory `name` inside `dirfd` the way [`open_dir_nofollow`] does,
/// and also refuses to enter another mount, bind mounts of the same file
/// system included (`EXDEV`). Kernels without `openat2` cannot tell a bind
/// mount apart, so there only the callers' own device check applies.
pub fn open_dir_noxdev(dirfd: RawFd, name: &[u8], flags: i32) -> Res<RawFd> {
    match openat2(dirfd, name, flags | o::DIRECTORY, RESOLVE_NO_XDEV | RESOLVE_NO_SYMLINKS) {
        Some(Err(Errno::LOOP)) => Err(Errno::LOOP),
        Some(r) => r,
        None => open_dir_nofollow(dirfd, name, flags),
    }
}

/// Whether the `O_PATH` descriptor `fd` is a symbolic link (`readlinkat` of
/// the empty name, which the kernel answers with `ENOENT` for anything else;
/// nothing is stored beyond one byte).
pub fn fd_is_symlink(fd: RawFd) -> Res<bool> {
    let mut b = 0u8;
    match unsafe { ck(sc4(nr::READLINKAT, fd as usize, b"\0".as_ptr() as usize, &mut b as *mut u8 as usize, 1)) } {
        Ok(_) => Ok(true),
        Err(Errno::INVAL) | Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `readlink(2)` of a NUL-terminated path into `buf`; the length, or
/// `ENAMETOOLONG` when it did not fit whole.
///
/// # Safety
/// `path` must point at a NUL-terminated string.
pub unsafe fn readlink_c(path: *const u8, buf: &mut [u8]) -> Res<usize> {
    let n = unsafe { ck(sc4(nr::READLINKAT, AT_FDCWD as usize, path as usize, buf.as_mut_ptr() as usize, buf.len()))? };
    if n >= buf.len() {
        return Err(Errno::NAMETOOLONG);
    }
    Ok(n)
}

/// `/proc/self/fd/<fd>` and a NUL in `buf`: a path that names what the
/// descriptor holds, for `mount(2)` and friends (which have no `*at` form).
pub fn fd_path(fd: RawFd, buf: &mut [u8; 32]) -> *const u8 {
    const PREFIX: &[u8] = b"/proc/self/fd/";
    buf[..PREFIX.len()].copy_from_slice(PREFIX);
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut v = fd as u32;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut at = PREFIX.len();
    while n > 0 {
        n -= 1;
        buf[at] = digits[n];
        at += 1;
    }
    buf[at] = 0;
    buf.as_ptr()
}

/// `renameat(2)`.
pub fn renameat(olddir: RawFd, old: &[u8], newdir: RawFd, new: &[u8]) -> Res<()> {
    with_path(old, |a| with_path(new, |b| unsafe { ck(sc4(nr::RENAMEAT, olddir as usize, a as usize, newdir as usize, b as usize)) })).map(|_| ())
}

pub const IN_MODIFY: u32 = 0x2;
pub const IN_MOVED_TO: u32 = 0x80;
pub const IN_CREATE: u32 = 0x100;
pub const IN_DELETE_SELF: u32 = 0x400;
pub const IN_MOVE_SELF: u32 = 0x800;

/// `inotify_init1(2)`, always close-on-exec and non-blocking.
pub fn inotify_init() -> Res<RawFd> {
    unsafe { ck(sc1(nr::INOTIFY_INIT1, (o::CLOEXEC | o::NONBLOCK) as usize)) }.map(|fd| fd as RawFd)
}

/// `inotify_add_watch(2)`: the watch descriptor.
pub fn inotify_add_watch(fd: RawFd, path: &[u8], mask: u32) -> Res<i32> {
    with_path(path, |p| unsafe { ck(sc3(nr::INOTIFY_ADD_WATCH, fd as usize, p as usize, mask as usize)) }).map(|w| w as i32)
}

pub fn fsync(fd: RawFd) -> Res<()> {
    unsafe { ck(sc1(nr::FSYNC, fd as usize)) }.map(|_| ())
}

/// `madvise(2)`. With `MADV_DONTNEED` on private anonymous memory the pages
/// are dropped at once and read back as zeros.
pub fn madvise(addr: usize, len: usize, advice: usize) -> Res<()> {
    unsafe { ck(sc3(nr::MADVISE, addr, len, advice)) }.map(|_| ())
}

pub fn munmap(addr: usize, len: usize) -> Res<()> {
    unsafe { ck(sc2(nr::MUNMAP, addr, len)) }.map(|_| ())
}

// -------------------------------------------------------------------- process

#[inline]
pub fn getpid() -> i32 {
    unsafe { sc0(nr::GETPID) as i32 }
}

#[inline]
pub fn getppid() -> i32 {
    unsafe { sc0(nr::GETPPID) as i32 }
}

#[inline]
pub fn geteuid() -> u32 {
    unsafe { sc0(nr::GETEUID) as u32 }
}

pub fn exit_group(code: i32) -> ! {
    unsafe { sc1(nr::EXIT_GROUP, code as usize) };
    unreachable!()
}

/// Reaps one child without blocking. `Ok(0)` means nothing left to reap right now.
pub fn wait_any_nohang() -> Res<(i32, i32)> {
    let mut status: i32 = 0;
    let r = unsafe { ck(sc4(nr::WAIT4, usize::MAX, &mut status as *mut i32 as usize, WNOHANG | __WALL, 0))? };
    Ok((r as i32, status))
}

/// Blocks until `pid` exits; returns its raw wait status.
pub fn wait_pid(pid: i32) -> Res<(i32, i32)> {
    let mut status: i32 = 0;
    let r = unsafe { ck(sc4(nr::WAIT4, pid as usize, &mut status as *mut i32 as usize, __WALL, 0))? };
    Ok((r as i32, status))
}

pub fn getpgid(pid: i32) -> Res<i32> {
    unsafe { ck(sc1(nr::GETPGID, pid as usize)) }.map(|v| v as i32)
}

/// `execve(argv[0], argv, envp)` over NUL-terminated pointer arrays.
///
/// # Safety
/// `argv` and `envp` must point to NUL-terminated arrays of pointers to
/// NUL-terminated strings that stay valid for the call.
pub unsafe fn execve(argv: *const *const u8, envp: *const *const u8) -> Res<()> {
    let path = unsafe { *argv };
    ck(sc3(nr::EXECVE, path as usize, argv as usize, envp as usize)).map(|_| ())
}

pub fn kill(pid: i32, sig: i32) -> Res<()> {
    unsafe { ck(sc2(nr::KILL, pid as usize, sig as usize)) }.map(|_| ())
}

/// Signals a whole process group; negative `pgid` also accepts the process-group id 0.
pub fn kill_group(pgid: i32, sig: i32) -> Res<()> {
    kill(-pgid, sig)
}

pub fn setsid() -> Res<i32> {
    unsafe { ck(sc0(nr::SETSID)) }.map(|v| v as i32)
}

pub fn setpgid(pid: i32, pgid: i32) -> Res<()> {
    unsafe { ck(sc2(nr::SETPGID, pid as usize, pgid as usize)) }.map(|_| ())
}

pub fn getgroups(gids: &mut [u32]) -> Res<usize> {
    unsafe { ck(sc3(nr::GETGROUPS, gids.len(), gids.as_mut_ptr() as usize, 0)) }
}

pub fn setgroups(gids: &[u32]) -> Res<()> {
    unsafe { ck(sc3(nr::SETGROUPS, gids.len(), gids.as_ptr() as usize, 0)) }.map(|_| ())
}

pub fn setgid(gid: u32) -> Res<()> {
    unsafe { ck(sc1(nr::SETGID, gid as usize)) }.map(|_| ())
}

pub fn setuid(uid: u32) -> Res<()> {
    unsafe { ck(sc1(nr::SETUID, uid as usize)) }.map(|_| ())
}

pub fn setpriority(nice: i32) -> Res<()> {
    unsafe { ck(sc3(nr::SETPRIORITY, PRIO_PROCESS, 0, nice as usize)) }.map(|_| ())
}

pub fn umask(mask: u32) -> u32 {
    unsafe { sc1(nr::UMASK, mask as usize) as u32 }
}

pub fn setrlimit(resource: usize, cur: u64, max: u64) -> Res<()> {
    let lim = RLimit { cur, max };
    unsafe { ck(sc4(nr::PRLIMIT64, 0, resource, &lim as *const RLimit as usize, 0)) }.map(|_| ())
}

pub fn prctl(option: i32, arg: usize) -> Res<usize> {
    unsafe { ck(sc5(nr::PRCTL, option as usize, arg, 0, 0, 0)) }
}

pub fn sethostname(name: &[u8]) -> Res<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(Errno::INVAL);
    }
    unsafe { ck(sc2(nr::SETHOSTNAME, name.as_ptr() as usize, name.len())) }.map(|_| ())
}

/// Replaces the signal mask (kernel `sigset_t` is one `u64` on x86_64) and returns the old one.
pub fn sigprocmask(how: i32, set: u64) -> Res<u64> {
    let mut old: u64 = 0;
    unsafe { ck(sc4(nr::RT_SIGPROCMASK, how as usize, &set as *const u64 as usize, &mut old as *mut u64 as usize, 8))? };
    Ok(old)
}

/// A pipe whose read end is non-blocking (for PID 1's event loop) while the
/// write end blocks normally, so a service never sees EAGAIN on stdout.
pub fn pipe_for_output() -> Res<[RawFd; 2]> {
    let mut fds = [0i32; 2];
    unsafe { ck(sc2(nr::PIPE2, fds.as_mut_ptr() as usize, o::CLOEXEC as usize))? };
    // A freshly created pipe's read end has only O_RDONLY; setting O_NONBLOCK
    // directly avoids an extra F_GETFL syscall on every service spawn.
    if let Err(e) = unsafe { ck(sc3(nr::FCNTL, fds[0] as usize, F_SETFL, o::NONBLOCK as usize)) } {
        close_quiet(fds[0]);
        close_quiet(fds[1]);
        return Err(e);
    }
    Ok(fds)
}

/// Creates a non-blocking, close-on-exec signalfd for the given signal set.
pub fn signalfd(set: u64) -> Res<RawFd> {
    unsafe { ck(sc4(nr::SIGNALFD4, usize::MAX, &set as *const u64 as usize, 8, (SFD_NONBLOCK | o::CLOEXEC) as usize)) }
        .map(|fd| fd as RawFd)
}

#[inline(always)]
pub const fn sigbit(sig: i32) -> u64 {
    1u64 << (sig - 1)
}

pub fn clock_gettime_ns(clk: i32) -> Res<i64> {
    let mut ts = Timespec::default();
    unsafe { ck(sc2(nr::CLOCK_GETTIME, clk as usize, &mut ts as *mut Timespec as usize))? };
    Ok(ts.sec * 1_000_000_000 + ts.nsec)
}

pub fn clock_nanosleep(clk: i32, ns: u64) {
    let req = Timespec { sec: (ns / 1_000_000_000) as i64, nsec: (ns % 1_000_000_000) as i64 };
    unsafe { sc4(nr::CLOCK_NANOSLEEP, clk as usize, 0, &req as *const Timespec as usize, 0) };
}

// ----------------------------------------------------------------- spawning

/// Spawns a child sharing VM (`CLONE_VM | CLONE_CHILD_CLEARTID | SIGCHLD`) on
/// `stack_top` WITHOUT `CLONE_VFORK`, so the parent returns immediately (~5 us)
/// with zero page-table duplication and zero COW faults.
///
/// The kernel atomically writes `0` to `*ctid` and wakes a non-private `FUTEX_WAIT`
/// waiter as soon as the child enters `execve` (`mm_release`) or exits.
///
/// # Safety
/// `stack_top`, `ctx`, and `ctid` must remain valid until `*ctid` becomes `0`.
/// Classic `fork(2)` via `clone(SIGCHLD, 0)`. Caller must only invoke
/// async-signal-safe syscalls in the child before `execve` / `exit_group`.
///
/// # Safety
/// Safe only in single-threaded or async-signal-safe child paths before `execve`.
pub unsafe fn fork() -> Res<i32> {
    ck(sc5(nr::CLONE, SIGCHLD as usize, 0, 0, 0, 0)).map(|v| v as i32)
}

#[inline(never)]
pub unsafe fn clone_vm_async(
    stack_top: *mut u8,
    child: unsafe extern "C" fn(*mut core::ffi::c_void) -> !,
    ctx: *mut core::ffi::c_void,
    ctid: *mut u32,
) -> Res<i32> {
    let flags = CLONE_VM | CLONE_CHILD_CLEARTID | SIGCHLD as usize;
    let sp = (stack_top as usize & !15) - 16;
    *(sp as *mut usize) = ctx as usize;
    *((sp + 8) as *mut usize) = child as usize;
    let r: isize;
    asm!(
        "syscall",
        "test rax, rax",
        "jnz 2f",
        "pop rdi",
        "pop rsi",
        "call rsi",
        "ud2",
        "2:",
        inlateout("rax") nr::CLONE as isize => r,
        in("rdi") flags,
        in("rsi") sp,
        in("rdx") 0usize,
        in("r10") ctid as usize,
        in("r8") 0usize,
        lateout("rcx") _,
        lateout("r11") _,
    );
    ck(r).map(|p| p as i32)
}

/// Fills `buf` from the kernel's random pool (getrandom(2)).
pub fn getrandom(buf: &mut [u8]) -> Res<usize> {
    unsafe { ck(sc3(nr::GETRANDOM, buf.as_mut_ptr() as usize, buf.len(), 0)) }
}

/// Whether processes `a` and `b` share an address space (kcmp(2)); `Err` if
/// the kernel cannot tell us (no CONFIG_KCMP, no ptrace access).
pub fn same_vm(a: i32, b: i32) -> Res<bool> {
    unsafe { ck(sc5(nr::KCMP, a as usize, b as usize, KCMP_VM, 0, 0)) }.map(|r| r == 0)
}

/// Sleeps until `*addr != expected` (woken by kernel `CLONE_CHILD_CLEARTID`)
/// or `ns` nanoseconds have passed, whichever comes first (spurious wakeups
/// are possible: callers check `*addr` again).
#[inline]
pub fn futex_wait_timeout(addr: *const u32, expected: u32, ns: u64) {
    let ts = Timespec { sec: (ns / 1_000_000_000) as i64, nsec: (ns % 1_000_000_000) as i64 };
    // Must use non-private FUTEX_WAIT to match kernel `mm_release`'s FUTEX_WAKE.
    let _ = unsafe { sc6(nr::FUTEX, addr as usize, FUTEX_WAIT, expected as usize, &ts as *const Timespec as usize, 0, 0) };
}

// --------------------------------------------------------------------- epoll

pub fn epoll_create() -> Res<RawFd> {
    unsafe { ck(sc1(nr::EPOLL_CREATE1, EPOLL_CLOEXEC as usize)) }.map(|fd| fd as RawFd)
}

pub fn epoll_ctl(epfd: RawFd, op: i32, fd: RawFd, event: EpollEvent) -> Res<()> {
    let ev = event;
    unsafe { ck(sc4(nr::EPOLL_CTL, epfd as usize, op as usize, fd as usize, &ev as *const EpollEvent as usize)) }.map(|_| ())
}

/// Returns how many events were placed in `events`.
pub fn epoll_wait(epfd: RawFd, events: &mut [EpollEvent], timeout_ms: i32) -> Res<usize> {
    unsafe { ck(sc4(nr::EPOLL_WAIT, epfd as usize, events.as_mut_ptr() as usize, events.len(), timeout_ms as usize)) }
}

// -------------------------------------------------------------------- sockets

pub fn socket(ty: i32) -> Res<RawFd> {
    unsafe { ck(sc3(nr::SOCKET, AF_UNIX as usize, (ty | SOCK_NONBLOCK | o::CLOEXEC) as usize, 0)) }.map(|fd| fd as RawFd)
}

pub fn socket_raw(family: i32, ty: i32) -> Res<RawFd> {
    unsafe { ck(sc3(nr::SOCKET, family as usize, (ty | o::CLOEXEC) as usize, 0)) }.map(|fd| fd as RawFd)
}

pub fn socket_proto(family: i32, ty: i32, proto: i32) -> Res<RawFd> {
    unsafe { ck(sc3(nr::SOCKET, family as usize, (ty | o::CLOEXEC) as usize, proto as usize)) }.map(|fd| fd as RawFd)
}

pub fn socketpair(ty: i32) -> Res<[RawFd; 2]> {
    let mut fds = [0i32; 2];
    unsafe { ck(sc4(nr::SOCKETPAIR, AF_UNIX as usize, (ty | o::CLOEXEC) as usize, 0, fds.as_mut_ptr() as usize))? };
    Ok(fds)
}

pub fn bind(fd: RawFd, sa: &SockAddrUn) -> Res<()> {
    unsafe { ck(sc3(nr::BIND, fd as usize, sa as *const SockAddrUn as usize, sa.len() as usize)) }.map(|_| ())
}

pub fn bind_len(fd: RawFd, sa: &SockAddrUn, len: u32) -> Res<()> {
    unsafe { ck(sc3(nr::BIND, fd as usize, sa as *const SockAddrUn as usize, len as usize)) }.map(|_| ())
}

pub fn bind_nl(fd: RawFd, pid: u32, groups: u32) -> Res<()> {
    let sa = SockAddrNl { family: AF_NETLINK as u16, pad: 0, pid, groups };
    unsafe { ck(sc3(nr::BIND, fd as usize, &sa as *const SockAddrNl as usize, SIZEOF_SOCKADDR_NL)) }.map(|_| ())
}

pub fn connect_len(fd: RawFd, sa: &SockAddrUn, len: u32) -> Res<()> {
    unsafe { ck(sc3(nr::CONNECT, fd as usize, sa as *const SockAddrUn as usize, len as usize)) }.map(|_| ())
}

pub fn bind_in(fd: RawFd, addr: [u8; 4], port: u16) -> Res<()> {
    let sa = SockAddrIn { family: AF_INET as u16, port: port.to_be(), addr, zero: [0; 8] };
    unsafe { ck(sc3(nr::BIND, fd as usize, &sa as *const SockAddrIn as usize, SIZEOF_SOCKADDR_IN)) }.map(|_| ())
}

pub fn bind_in6(fd: RawFd, addr: [u8; 16], port: u16) -> Res<()> {
    let sa = SockAddrIn6 { family: AF_INET6 as u16, port: port.to_be(), flowinfo: 0, addr, scope_id: 0 };
    unsafe { ck(sc3(nr::BIND, fd as usize, &sa as *const SockAddrIn6 as usize, SIZEOF_SOCKADDR_IN6)) }.map(|_| ())
}

pub fn listen(fd: RawFd, backlog: i32) -> Res<()> {
    unsafe { ck(sc2(nr::LISTEN, fd as usize, backlog as usize)) }.map(|_| ())
}

pub fn connect(fd: RawFd, sa: &SockAddrUn) -> Res<()> {
    unsafe { ck(sc3(nr::CONNECT, fd as usize, sa as *const SockAddrUn as usize, sa.len() as usize)) }.map(|_| ())
}

pub fn accept4(fd: RawFd) -> Res<RawFd> {
    unsafe { ck(sc4(nr::ACCEPT4, fd as usize, 0, 0, (SOCK_NONBLOCK | o::CLOEXEC) as usize)) }.map(|fd| fd as RawFd)
}

pub fn send(fd: RawFd, buf: &[u8]) -> Res<usize> {
    unsafe { ck(sc6(nr::SENDTO, fd as usize, buf.as_ptr() as usize, buf.len(), MSG_NOSIGNAL, 0, 0)) }
}

pub fn recv(fd: RawFd, buf: &mut [u8]) -> Res<usize> {
    unsafe { ck(sc6(nr::RECVFROM, fd as usize, buf.as_mut_ptr() as usize, buf.len(), 0, 0, 0)) }
}

/// Sends `buf` together with up to 16 `SCM_RIGHTS` file descriptors over a Unix socket.
pub fn sendmsg_fds(fd: RawFd, buf: &[u8], fds: &[RawFd]) -> Res<usize> {
    const MAX_FDS: usize = 16;
    if fds.len() > MAX_FDS {
        return Err(Errno::INVAL);
    }
    let mut iov = IoVec { base: buf.as_ptr() as usize, len: buf.len() };
    let mut cbuf = [0usize; 2 + MAX_FDS / 2];
    let (ctrl_ptr, ctrl_len) = if fds.is_empty() {
        (0usize, 0usize)
    } else {
        let payload = fds.len() * 4;
        let len = SIZEOF_CMSGHDR + payload;
        let aligned = (len + 7) & !7;
        let hdr = CMsgHdr { cmsg_len: len, cmsg_level: SOL_SOCKET, cmsg_type: SCM_RIGHTS };
        unsafe {
            core::ptr::write(cbuf.as_mut_ptr() as *mut CMsgHdr, hdr);
            core::ptr::copy_nonoverlapping(
                fds.as_ptr() as *const u8,
                (cbuf.as_mut_ptr() as *mut u8).add(SIZEOF_CMSGHDR),
                payload,
            );
        }
        (cbuf.as_ptr() as usize, aligned)
    };
    let msg = MsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        pad0: 0,
        msg_iov: &mut iov as *mut IoVec as usize,
        msg_iovlen: 1,
        msg_control: ctrl_ptr,
        msg_controllen: ctrl_len,
        msg_flags: 0,
        pad1: 0,
    };
    unsafe { ck(sc3(nr::SENDMSG, fd as usize, &msg as *const MsgHdr as usize, MSG_NOSIGNAL)) }
}

/// Receives data into `buf` and any attached `SCM_RIGHTS` file descriptors (closed on exec) into `fds_out`.
/// Returns `(bytes_read, n_fds_written)`.
pub fn recvmsg_fds(fd: RawFd, buf: &mut [u8], fds_out: &mut [RawFd]) -> Res<(usize, usize)> {
    const MAX_FDS: usize = 32;
    let mut iov = IoVec { base: buf.as_mut_ptr() as usize, len: buf.len() };
    let mut cbuf = [0usize; 2 + MAX_FDS / 2];
    let mut msg = MsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        pad0: 0,
        msg_iov: &mut iov as *mut IoVec as usize,
        msg_iovlen: 1,
        msg_control: cbuf.as_mut_ptr() as usize,
        msg_controllen: core::mem::size_of_val(&cbuf),
        msg_flags: 0,
        pad1: 0,
    };
    let n = unsafe { ck(sc3(nr::RECVMSG, fd as usize, &mut msg as *mut MsgHdr as usize, MSG_CMSG_CLOEXEC)) }?;
    let mut got_fds = 0usize;
    let cptr = cbuf.as_ptr() as *const u8;
    let clen = msg.msg_controllen.min(core::mem::size_of_val(&cbuf));
    let mut off = 0usize;
    while off + SIZEOF_CMSGHDR <= clen {
        let ch = unsafe { core::ptr::read(cptr.add(off) as *const CMsgHdr) };
        if ch.cmsg_len < SIZEOF_CMSGHDR || off + ch.cmsg_len > clen {
            break;
        }
        if ch.cmsg_level == SOL_SOCKET && ch.cmsg_type == SCM_RIGHTS {
            let mut p = SIZEOF_CMSGHDR;
            while p + 4 <= ch.cmsg_len {
                let rfd = unsafe { core::ptr::read_unaligned(cptr.add(off + p) as *const RawFd) };
                if got_fds < fds_out.len() {
                    fds_out[got_fds] = rfd;
                    got_fds += 1;
                } else {
                    close_quiet(rfd);
                }
                p += 4;
            }
        }
        off += (ch.cmsg_len + 7) & !7;
    }
    Ok((n, got_fds))
}

pub fn setsockopt_int(fd: RawFd, level: i32, opt: i32, value: i32) -> Res<()> {
    unsafe { ck(sc5(nr::SETSOCKOPT, fd as usize, level as usize, opt as usize, &value as *const i32 as usize, 4)) }.map(|_| ())
}

/// How long blocking receives on `fd` wait before failing with EAGAIN.
pub fn set_recv_timeout(fd: RawFd, ms: u64) -> Res<()> {
    // A struct timeval: its second field is in microseconds (the kernel
    // refuses 1_000_000 or more with EDOM), whatever `Timespec` calls it.
    let tv = Timespec { sec: (ms / 1000) as i64, nsec: ((ms % 1000) * 1_000) as i64 };
    unsafe { ck(sc5(nr::SETSOCKOPT, fd as usize, SOL_SOCKET as usize, SO_RCVTIMEO as usize, &tv as *const Timespec as usize, 16)) }.map(|_| ())
}

pub fn peer_cred(fd: RawFd) -> Res<Ucred> {
    let mut cred = Ucred { pid: 0, uid: 0, gid: 0 };
    let mut len: u32 = SIZEOF_UCRED as u32;
    unsafe {
        ck(sc5(nr::GETSOCKOPT, fd as usize, SOL_SOCKET as usize, SO_PEERCRED as usize, &mut cred as *mut Ucred as usize, &mut len as *mut u32 as usize))?;
    }
    Ok(cred)
}

// ----------------------------------------------------------- mounts and power

pub fn mount(src: Option<&[u8]>, target: &[u8], fstype: Option<&[u8]>, flags: usize, data: Option<&[u8]>) -> Res<()> {
    let opt = |p: Option<&[u8]>, f: &mut dyn FnMut(usize) -> Res<()>| -> Res<()> {
        match p {
            Some(b) => with_path(b, |ptr| f(ptr as usize)),
            None => f(0),
        }
    };
    opt(src, &mut |s| {
        with_path(target, |t| {
            opt(fstype, &mut |fs| {
                opt(data, &mut |d| {
                    unsafe { ck(sc6(nr::MOUNT, s, t as usize, fs, flags, d, 0)) }.map(|_| ())
                })
            })
        })
    })
}

pub fn swapon(path: &[u8], flags: i32) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc2(nr::SWAPON, p as usize, flags as usize)) }).map(|_| ())
}

pub fn swapoff(path: &[u8]) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc1(nr::SWAPOFF, p as usize)) }).map(|_| ())
}

pub fn umount2(target: &[u8], flags: i32) -> Res<()> {
    with_path(target, |p| unsafe { ck(sc2(nr::UMOUNT2, p as usize, flags as usize)) }).map(|_| ())
}

pub fn sync() {
    unsafe { sc0(nr::SYNC) };
}

pub fn syncfs(fd: RawFd) -> Res<()> {
    unsafe { ck(sc1(nr::SYNCFS, fd as usize)) }.map(|_| ())
}

pub fn reboot(cmd: usize) -> Res<()> {
    unsafe { ck(sc4(nr::REBOOT, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, cmd, 0)) }.map(|_| ())
}

pub fn ioctl_us(fd: RawFd, req: usize, arg: usize) -> Res<usize> {
    unsafe { ck(sc3(nr::IOCTL, fd as usize, req, arg)) }
}

pub fn pidfd_open(pid: i32, flags: u32) -> Res<RawFd> {
    unsafe { ck(sc2(nr::PIDFD_OPEN, pid as usize, flags as usize)) }.map(|v| v as RawFd)
}

/// Tests only: whether `fd` still refers to the file `was` describes. Other
/// test threads may reuse a closed descriptor's number at once, so "closed"
/// is "EBADF, or now some other file".
#[cfg(test)]
pub(crate) fn still_open(fd: RawFd, was: &Stat) -> bool {
    matches!(fstat(fd), Ok(now) if (now.dev, now.ino) == (was.dev, was.ino))
}

/// Tests only: the calling thread gets a mount namespace of its own, with
/// nothing propagating out of it (what a test mounts goes away with the
/// thread). `false` where that is not permitted (not root, or not in a user
/// namespace): such a test then has nothing to check and returns.
#[cfg(test)]
pub(crate) fn private_mount_ns() -> bool {
    unshare(CLONE_NEWNS).is_ok() && mount(None, b"/", None, MS_REC | MS_PRIVATE, None).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt};

    fn scratch(name: &str) -> String {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("graninit-sys-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The walk refuses symlinks anywhere, so resolve the scratch path itself.
        std::fs::canonicalize(&dir).unwrap().to_str().unwrap().to_string()
    }

    /// (uid, primary gid, another group this user is in, if any): chgrp to a
    /// group of our own is the only ownership change an unprivileged test can
    /// make, and therefore observe.
    fn ids() -> (u32, u32, Option<u32>) {
        let uid = unsafe { sc0(nr::GETEUID) } as u32;
        let gid = std::fs::metadata("/proc/self").unwrap().gid();
        let mut groups = [0u32; 64];
        let n = getgroups(&mut groups).unwrap_or(0);
        (uid, gid, groups[..n].iter().copied().find(|&g| g != gid))
    }

    #[test]
    fn mkdirs_nofollow_creates_and_owns_through_the_descriptor() {
        let base = scratch("mk");
        let (uid, gid, other) = ids();
        let want_gid = other.unwrap_or(gid);
        let path = format!("{base}/a/b/c");
        // O_PATH descriptors make fchown() fail with EBADF: Ok here means the
        // leaf was opened for real.
        mkdirs_nofollow(path.as_bytes(), 0o755, Some((uid, want_gid))).unwrap();
        let md = std::fs::metadata(&path).unwrap();
        assert!(md.is_dir());
        assert_eq!((md.uid(), md.gid()), (uid, want_gid));
        // Only the last directory changes owner; an existing tree is fine.
        assert_eq!(std::fs::metadata(format!("{base}/a/b")).unwrap().gid(), gid);
        mkdirs_nofollow(path.as_bytes(), 0o755, None).unwrap();
        mkdirs_nofollow(format!("{base}//a/./b/").as_bytes(), 0o755, None).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mkdirs_nofollow_refuses_a_symlinked_leaf() {
        // The H1 attack: the service user owns /var/lib/app (its previous
        // create_dirs entry) and swaps /var/lib/app/data for a symlink to
        // something it wants PID 1 to chown to it.
        let base = scratch("leaf");
        let (uid, gid, other) = ids();
        std::fs::create_dir(format!("{base}/victim")).unwrap();
        std::fs::create_dir(format!("{base}/app")).unwrap();
        symlink(format!("{base}/victim"), format!("{base}/app/data")).unwrap();
        let before = std::fs::metadata(format!("{base}/victim")).unwrap();
        let r = mkdirs_nofollow(format!("{base}/app/data").as_bytes(), 0o755, Some((uid, other.unwrap_or(gid))));
        assert_eq!(r, Err(Errno::LOOP));
        let after = std::fs::metadata(format!("{base}/victim")).unwrap();
        assert_eq!((after.uid(), after.gid(), after.mode()), (before.uid(), before.gid(), before.mode()), "the symlink target was changed");
        // A symlink to a file is refused the same way (not as "not a directory").
        std::fs::write(format!("{base}/secret"), "x").unwrap();
        symlink(format!("{base}/secret"), format!("{base}/app/file")).unwrap();
        assert_eq!(mkdirs_nofollow(format!("{base}/app/file").as_bytes(), 0o755, Some((uid, gid))), Err(Errno::LOOP));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mkdirs_nofollow_never_creates_through_a_symlinked_parent() {
        let base = scratch("mid");
        std::fs::create_dir(format!("{base}/real")).unwrap();
        symlink("real", format!("{base}/link")).unwrap();
        let r = mkdirs_nofollow(format!("{base}/link/sub/deeper").as_bytes(), 0o755, None);
        assert_eq!(r, Err(Errno::LOOP));
        // A path-based mkdirs would have created real/sub/deeper.
        assert!(!std::path::Path::new(&format!("{base}/real/sub")).exists(), "created a directory through the symlink");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mkdirs_nofollow_rejects_odd_paths() {
        let base = scratch("odd");
        std::fs::write(format!("{base}/file"), "x").unwrap();
        assert_eq!(mkdirs_nofollow(format!("{base}/file/sub").as_bytes(), 0o755, None), Err(Errno::NOTDIR));
        assert_eq!(mkdirs_nofollow(format!("{base}/x/../y").as_bytes(), 0o755, None), Err(Errno::INVAL));
        assert!(!std::path::Path::new(&format!("{base}/y")).exists());
        assert_eq!(mkdirs_nofollow(b"relative/dir", 0o755, None), Err(Errno::INVAL));
        assert_eq!(mkdirs_nofollow(b"/", 0o755, None), Err(Errno::INVAL));
        assert_eq!(mkdirs_nofollow(b"", 0o755, None), Err(Errno::INVAL));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dev_t_major_minor_makedev_roundtrip() {
        for &(maj, min) in &[(0u32, 0u32), (1, 3), (13, 64), (13, 321), (226, 0), (0x12345, 0x6789a)] {
            let d = makedev(maj, min);
            assert_eq!(major(d), maj);
            assert_eq!(minor(d), min);
        }
    }
}
