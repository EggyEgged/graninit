//! Raw x86_64 Linux system calls and thin typed wrappers.
//!
//! graninit links against neither libc nor libstd, so every kernel interface it
//! uses goes through this module.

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
    pub const LSEEK: usize = 8;
    pub const MMAP: usize = 9;
    pub const MUNMAP: usize = 11;
    pub const RT_SIGPROCMASK: usize = 14;
    pub const IOCTL: usize = 16;
    pub const MADVISE: usize = 28;
    pub const GETPID: usize = 39;
    pub const SOCKET: usize = 41;
    pub const CONNECT: usize = 42;
    pub const SENDTO: usize = 44;
    pub const RECVFROM: usize = 45;
    pub const SENDMSG: usize = 46;
    pub const RECVMSG: usize = 47;
    pub const BIND: usize = 49;
    pub const LISTEN: usize = 50;
    pub const SOCKETPAIR: usize = 53;
    pub const SETSOCKOPT: usize = 54;
    pub const GETSOCKOPT: usize = 55;
    pub const CLONE: usize = 56;
    pub const EXECVE: usize = 59;
    pub const WAIT4: usize = 61;
    pub const KILL: usize = 62;
    pub const FCNTL: usize = 72;
    pub const FDATASYNC: usize = 75;
    pub const CHDIR: usize = 80;
    pub const FCHMOD: usize = 91;
    pub const FCHOWN: usize = 93;
    pub const UMASK: usize = 95;
    pub const SETUID: usize = 105;
    pub const SETGID: usize = 106;
    pub const GETEUID: usize = 107;
    pub const GETPPID: usize = 110;
    pub const SETSID: usize = 112;
    pub const GETGROUPS: usize = 115;
    pub const SETGROUPS: usize = 116;
    pub const GETPGID: usize = 121;
    pub const CAPGET: usize = 125;
    pub const CAPSET: usize = 126;
    pub const STATFS: usize = 137;
    pub const SETPRIORITY: usize = 141;
    pub const PRCTL: usize = 157;
    pub const SYNC: usize = 162;
    pub const MOUNT: usize = 165;
    pub const UMOUNT2: usize = 166;
    pub const SWAPON: usize = 167;
    pub const SWAPOFF: usize = 168;
    pub const REBOOT: usize = 169;
    pub const SETHOSTNAME: usize = 170;
    pub const SETXATTR: usize = 188;
    pub const REMOVEXATTR: usize = 197;
    pub const FUTEX: usize = 202;
    pub const GETDENTS64: usize = 217;
    pub const CLOCK_GETTIME: usize = 228;
    pub const CLOCK_NANOSLEEP: usize = 230;
    pub const EXIT_GROUP: usize = 231;
    pub const EPOLL_WAIT: usize = 232;
    pub const EPOLL_CTL: usize = 233;
    pub const INOTIFY_ADD_WATCH: usize = 254;
    pub const OPENAT: usize = 257;
    pub const MKDIRAT: usize = 258;
    pub const MKNODAT: usize = 259;
    pub const FCHOWNAT: usize = 260;
    pub const NEWFSTATAT: usize = 262;
    pub const UNLINKAT: usize = 263;
    pub const RENAMEAT: usize = 264;
    pub const SYMLINKAT: usize = 266;
    pub const READLINKAT: usize = 267;
    pub const FCHMODAT: usize = 268;
    pub const ACCEPT4: usize = 288;
    pub const SIGNALFD4: usize = 289;
    pub const EPOLL_CREATE1: usize = 291;
    pub const DUP3: usize = 292;
    pub const PIPE2: usize = 293;
    pub const INOTIFY_INIT1: usize = 294;
    pub const PRLIMIT64: usize = 302;
    pub const KCMP: usize = 312;
    pub const PIDFD_OPEN: usize = 434;
}

// Raw `syscall` wrappers; -4095..=-1 is negative errno (`ck` converts to `Res`).
macro_rules! sc {
    ($name:ident ( $($arg:ident : $reg:tt),* )) => {
        #[inline(always)]
        pub unsafe fn $name(n: usize $(, $arg: usize)*) -> isize {
            let r: isize;
            asm!(
                "syscall",
                inlateout("rax") n as isize => r,
                $(in($reg) $arg,)*
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack)
            );
            r
        }
    };
}

sc!(sc0());
sc!(sc1(a1: "rdi"));
sc!(sc2(a1: "rdi", a2: "rsi"));
sc!(sc3(a1: "rdi", a2: "rsi", a3: "rdx"));
sc!(sc4(a1: "rdi", a2: "rsi", a3: "rdx", a4: "r10"));
sc!(sc5(a1: "rdi", a2: "rsi", a3: "rdx", a4: "r10", a5: "r8"));
sc!(sc6(a1: "rdi", a2: "rsi", a3: "rdx", a4: "r10", a5: "r8", a6: "r9"));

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
    pub const NOTDIR: Errno = Errno(20);
    pub const ISDIR: Errno = Errno(21);
    pub const INVAL: Errno = Errno(22);
    pub const NFILE: Errno = Errno(23);
    pub const NOTTY: Errno = Errno(25);
    pub const NOSPC: Errno = Errno(28);
    pub const PIPE: Errno = Errno(32);
    pub const RANGE: Errno = Errno(34);
    pub const NAMETOOLONG: Errno = Errno(36);
    pub const NOSYS: Errno = Errno(38);
    pub const NOTEMPTY: Errno = Errno(39);
    pub const LOOP: Errno = Errno(40);
    pub const OVERFLOW: Errno = Errno(75);
    pub const NOTSUP: Errno = Errno(95);
    pub const TIMEDOUT: Errno = Errno(110);
    pub const CONNREFUSED: Errno = Errno(111);

    /// Short uppercase name as used in errno(3).
    pub fn name(self) -> &'static str {
        match self {
            Errno::PERM => "EPERM", Errno::NOENT => "ENOENT", Errno::SRCH => "ESRCH",
            Errno::INTR => "EINTR", Errno::IO => "EIO", Errno::NXIO => "ENXIO",
            Errno::BADF => "EBADF", Errno::CHILD => "ECHILD", Errno::AGAIN => "EAGAIN",
            Errno::NOMEM => "ENOMEM", Errno::ACCES => "EACCES", Errno::FAULT => "EFAULT",
            Errno::BUSY => "EBUSY", Errno::EXIST => "EEXIST", Errno::XDEV => "EXDEV",
            Errno::NOTDIR => "ENOTDIR", Errno::ISDIR => "EISDIR", Errno::INVAL => "EINVAL",
            Errno::NFILE => "ENFILE", Errno::NOTTY => "ENOTTY", Errno::NOSPC => "ENOSPC",
            Errno::PIPE => "EPIPE", Errno::RANGE => "ERANGE", Errno::NAMETOOLONG => "ENAMETOOLONG",
            Errno::NOSYS => "ENOSYS", Errno::NOTEMPTY => "ENOTEMPTY", Errno::LOOP => "ELOOP",
            Errno::OVERFLOW => "EOVERFLOW", Errno::NOTSUP => "EOPNOTSUPP",
            Errno::TIMEDOUT => "ETIMEDOUT", Errno::CONNREFUSED => "ECONNREFUSED",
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
    if (-4095..0).contains(&r) { Err(Errno(-(r as i32))) } else { Ok(r as usize) }
}

// -------------------------------------------------------------------- constants

pub mod o {
    pub const RDONLY: i32 = 0o0;
    pub const WRONLY: i32 = 0o1;
    pub const RDWR: i32 = 0o2;
    pub const CREAT: i32 = 0o100;
    pub const NOCTTY: i32 = 0o400;
    pub const TRUNC: i32 = 0o1000;
    pub const APPEND: i32 = 0o2000;
    pub const NONBLOCK: i32 = 0o4000;
    pub const DIRECTORY: i32 = 0o200000;
    pub const NOFOLLOW: i32 = 0o400000;
    pub const CLOEXEC: i32 = 0o2000000;
    pub const PATH: i32 = 0o10000000;
}

pub const AT_FDCWD: RawFd = i32::MIN as RawFd;
pub const AT_SYMLINK_NOFOLLOW: i32 = 0x100;
pub const S_IFIFO: u32 = 0o010000;

pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;
pub const SIGCHLD: i32 = 17;
pub const SIGSTOP: i32 = 19;
pub const SIGPWR: i32 = 30;
pub const SIG_BLOCK: i32 = 0;
pub const SIG_SETMASK: i32 = 2;

pub const EPOLIN: u32 = 0x001;
pub const EPOLLPRI: u32 = 0x002;
pub const EPOLL_CTL_ADD: i32 = 1;
pub const EPOLL_CTL_DEL: i32 = 2;
pub const EPOLL_CLOEXEC: i32 = o::CLOEXEC;

pub const AF_UNSPEC: i32 = 0;
pub const AF_UNIX: i32 = 1;
pub const AF_INET: i32 = 2;
pub const AF_INET6: i32 = 10;
pub const AF_NETLINK: i32 = 16;
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOCK_RAW: i32 = 3;
pub const SOCK_SEQPACKET: i32 = 5;
pub const SOCK_NONBLOCK: i32 = 0o4000;
pub const SOL_SOCKET: i32 = 1;
pub const SO_REUSEADDR: i32 = 2;
pub const SO_SNDBUF: i32 = 7;
pub const SO_RCVBUF: i32 = 8;
pub const SO_PEERCRED: i32 = 17;
pub const SO_RCVTIMEO: i32 = 20;
pub const SOL_IPV6: i32 = 41;
pub const IPV6_V6ONLY: i32 = 26;

pub const CLONE_VM: usize = 0x100;
pub const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
pub const KCMP_VM: usize = 1;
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
pub const LINUX_REBOOT_CMD_CAD_OFF: usize = 0;
const LINUX_REBOOT_MAGIC1: usize = 0xfee1dead;
const LINUX_REBOOT_MAGIC2: usize = 672_274_793;

pub const PROC_PID_INIT_INO: u64 = 0xEFFF_FFFC;

pub const CLOCK_REALTIME: i32 = 0;
pub const CLOCK_MONOTONIC: i32 = 1;
pub const CLOCK_BOOTTIME: i32 = 7;

pub const PROC_SUPER_MAGIC: u64 = 0x9fa0;
pub const SYSFS_MAGIC: u64 = 0x62656572;
pub const TMPFS_MAGIC: u64 = 0x0102_1994;
pub const DEVTMPFS_MAGIC: u64 = 0x9fa2;
pub const DEVPTS_SUPER_MAGIC: u64 = 0x1cd1;
pub const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;
pub const CGROUP_SUPER_MAGIC: u64 = 0x27e0eb;

pub const TIOCSCTTY: usize = 0x540e;
pub const TIOCNOTTY: usize = 0x5422;
pub const SIOCGIFFLAGS: usize = 0x8913;
pub const SIOCSIFFLAGS: usize = 0x8914;
pub const IFF_UP: u16 = 0x1;
pub const WDIOC_KEEPALIVE: usize = 0x8004_5705;
pub const WDIOC_SETTIMEOUT: usize = 0xc004_5706;

pub const RTM_SETLINK: u16 = 19;
pub const NLMSG_ERROR: u16 = 2;
pub const NLM_F_REQUEST: u16 = 1;
pub const NLM_F_ACK: u16 = 4;
pub const IFLA_IFNAME: u16 = 3;
pub const SIZEOF_NLMSGHDR: usize = 16;
pub const SIZEOF_IFINFOMSG: usize = 16;

pub const ST_RDONLY: u64 = 1;
pub const STATFS_OFF_FLAGS: usize = 80;

pub const PR_SET_NAME: i32 = 15;
pub const PR_SET_CHILD_SUBREAPER: i32 = 36;

pub const WNOHANG: usize = 1;
pub const __WALL: usize = 0x4000_0000;
pub const MSG_NOSIGNAL: usize = 0x4000;
pub const PROT_READ: usize = 1;
pub const PROT_WRITE: usize = 2;
pub const MAP_PRIVATE: usize = 2;
pub const MAP_ANONYMOUS: usize = 0x20;
pub const MADV_DONTNEED: usize = 4;
pub const PRIO_PROCESS: usize = 0;
pub const F_GETFD: usize = 1;
pub const F_SETFD: usize = 2;
pub const F_GETFL: usize = 3;
pub const F_SETFL: usize = 4;
pub const F_DUPFD_CLOEXEC: usize = 1030;
pub const FD_CLOEXEC: usize = 1;
pub const SFD_NONBLOCK: i32 = o::NONBLOCK;

pub const IN_MODIFY: u32 = 0x2;
pub const IN_MOVED_TO: u32 = 0x80;
pub const IN_CREATE: u32 = 0x100;
pub const IN_DELETE_SELF: u32 = 0x400;
pub const IN_MOVE_SELF: u32 = 0x800;

pub const PATH_MAX: usize = 4096;
pub const UNIX_PATH_MAX: usize = 108;
pub const SIZEOF_SOCKADDR_UN: usize = 110;
pub const SIZEOF_SOCKADDR_IN: usize = 16;
pub const SIZEOF_SOCKADDR_IN6: usize = 28;
pub const SIZEOF_UCRED: usize = 12;
pub const SIZEOF_EPOLL_EVENT: usize = 12;
pub const SIZEOF_IFREQ: usize = 40;
pub const SIZEOF_STAT: usize = 144;
pub const SIZEOF_STATFS: usize = 120;
pub const IFNAMSIZ: usize = 16;
pub const STAT_OFF_MODE: usize = 24;
pub const STAT_OFF_UID: usize = 28;
pub const STAT_OFF_GID: usize = 32;
pub const STAT_OFF_SIZE: usize = 48;
pub const DIRENT64_OFF_RECLEN: usize = 16;
pub const DIRENT64_OFF_TYPE: usize = 18;
pub const DIRENT64_OFF_NAME: usize = 19;

pub const DT_UNKNOWN: u8 = 0;
pub const DT_DIR: u8 = 4;
pub const DT_LNK: u8 = 10;

// ----------------------------------------------------------------- structures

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

impl SockAddrUn {
    pub fn new(path: &[u8]) -> Res<Self> {
        if path.is_empty() || path.len() >= UNIX_PATH_MAX || path.contains(&0) {
            return Err(Errno::INVAL);
        }
        let mut sa = SockAddrUn { family: AF_UNIX as u16, path: [0; UNIX_PATH_MAX] };
        sa.path[..path.len()].copy_from_slice(path);
        Ok(sa)
    }
    pub fn len(&self) -> u32 { (2 + UNIX_PATH_MAX) as u32 }
}

#[repr(C)]
pub struct SockAddrIn {
    pub family: u16,
    pub port: u16,
    pub addr: [u8; 4],
    pub zero: [u8; 8],
}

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

#[repr(C)]
pub struct IfReq {
    pub name: [u8; IFNAMSIZ],
    pub flags: u16,
    pub pad: [u8; 22],
}

const _: () = assert!(core::mem::size_of::<SockAddrUn>() == SIZEOF_SOCKADDR_UN);
const _: () = assert!(core::mem::size_of::<Ucred>() == SIZEOF_UCRED);
const _: () = assert!(core::mem::size_of::<SockAddrIn>() == SIZEOF_SOCKADDR_IN);
const _: () = assert!(core::mem::size_of::<SockAddrIn6>() == SIZEOF_SOCKADDR_IN6);
const _: () = assert!(core::mem::size_of::<EpollEvent>() == SIZEOF_EPOLL_EVENT);
const _: () = assert!(core::mem::size_of::<IfReq>() == SIZEOF_IFREQ);
const _: () = assert!(core::mem::size_of::<Timespec>() == 16);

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
    pub const LNK: u32 = 0o120000;
    pub const REG: u32 = 0o100000;
    pub fn is_dir(&self) -> bool { self.mode & 0o170000 == Self::DIR }
    pub fn is_char(&self) -> bool { self.mode & 0o170000 == Self::CHR }
    pub fn is_symlink(&self) -> bool { self.mode & 0o170000 == Self::LNK }
    pub fn is_regular(&self) -> bool { self.mode & 0o170000 == Self::REG }
    pub fn executable(&self) -> bool { self.is_regular() && self.mode & 0o111 != 0 }
}

pub struct DirEnt {
    pub name: String,
    pub dtype: u8,
}

// -------------------------------------------------------------- wrapper macro

macro_rules! syscalls {
    () => {};
    ($(#[$m:meta])* $vis:vis fn $name:ident($($a:ident: $t:ty),*) -> Res<()> = $sc:ident($($e:expr),*); $($rest:tt)*) => {
        $(#[$m])* $vis fn $name($($a: $t),*) -> Res<()> { unsafe { ck($sc($($e),*)) }.map(|_| ()) }
        syscalls!($($rest)*);
    };
    ($(#[$m:meta])* $vis:vis fn $name:ident($($a:ident: $t:ty),*) -> Res<usize> = $sc:ident($($e:expr),*); $($rest:tt)*) => {
        $(#[$m])* $vis fn $name($($a: $t),*) -> Res<usize> { unsafe { ck($sc($($e),*)) } }
        syscalls!($($rest)*);
    };
    ($(#[$m:meta])* $vis:vis fn $name:ident($($a:ident: $t:ty),*) -> Res<$r:ty> = $sc:ident($($e:expr),*); $($rest:tt)*) => {
        $(#[$m])* $vis fn $name($($a: $t),*) -> Res<$r> { unsafe { ck($sc($($e),*)) }.map(|v| v as $r) }
        syscalls!($($rest)*);
    };
    ($(#[$m:meta])* $vis:vis fn $name:ident($($a:ident: $t:ty),*) -> $r:ty = $sc:ident($($e:expr),*); $($rest:tt)*) => {
        $(#[$m])* $vis fn $name($($a: $t),*) -> $r { unsafe { $sc($($e),*) as $r } }
        syscalls!($($rest)*);
    };
    ($(#[$m:meta])* $vis:vis fn $name:ident($($a:ident: $t:ty),*) -> Res<()> = path($p:expr => $ptr:ident) $sc:ident($($e:expr),*); $($rest:tt)*) => {
        $(#[$m])* $vis fn $name($($a: $t),*) -> Res<()> { with_path($p, |$ptr| unsafe { ck($sc($($e),*)) }).map(|_| ()) }
        syscalls!($($rest)*);
    };
    ($(#[$m:meta])* $vis:vis fn $name:ident($($a:ident: $t:ty),*) -> Res<$r:ty> = path($p:expr => $ptr:ident) $sc:ident($($e:expr),*); $($rest:tt)*) => {
        $(#[$m])* $vis fn $name($($a: $t),*) -> Res<$r> { with_path($p, |$ptr| unsafe { ck($sc($($e),*)) }).map(|v| v as $r) }
        syscalls!($($rest)*);
    };
}

// --------------------------------------------------------------- file system

/// NUL-terminates `path` on the stack and hands the pointer to `f`.
#[inline]
pub fn with_path<T>(path: &[u8], f: impl FnOnce(*const u8) -> Res<T>) -> Res<T> {
    if path.len() > PATH_MAX { return Err(Errno::NAMETOOLONG); }
    if path.contains(&0) { return Err(Errno::INVAL); }
    #[inline(always)]
    fn run<const N: usize, T>(path: &[u8], f: impl FnOnce(*const u8) -> Res<T>) -> Res<T> {
        let mut buf = core::mem::MaybeUninit::<[u8; N]>::uninit();
        let ptr = buf.as_mut_ptr() as *mut u8;
        unsafe {
            core::ptr::copy_nonoverlapping(path.as_ptr(), ptr, path.len());
            *ptr.add(path.len()) = 0;
        }
        f(ptr as *const u8)
    }
    if path.len() < 256 { run::<256, _>(path, f) } else { run::<{ PATH_MAX + 1 }, _>(path, f) }
}

syscalls! {
    #[inline] pub fn open(path: &[u8], flags: i32, mode: u32) -> Res<RawFd> = path(path => p) sc4(nr::OPENAT, AT_FDCWD as usize, p as usize, (flags | o::CLOEXEC) as usize, mode as usize);
    pub fn openat(dirfd: RawFd, name: &[u8], flags: i32, mode: u32) -> Res<RawFd> = path(name => p) sc4(nr::OPENAT, dirfd as usize, p as usize, (flags | o::CLOEXEC) as usize, mode as usize);
    #[inline] pub fn read(fd: RawFd, buf: &mut [u8]) -> Res<usize> = sc3(nr::READ, fd as usize, buf.as_mut_ptr() as usize, buf.len());
    #[inline] pub fn write(fd: RawFd, buf: &[u8]) -> Res<usize> = sc3(nr::WRITE, fd as usize, buf.as_ptr() as usize, buf.len());
    pub fn seek_to(fd: RawFd, off: u64) -> Res<()> = sc3(nr::LSEEK, fd as usize, off as usize, 0);
    pub fn close(fd: RawFd) -> Res<()> = sc1(nr::CLOSE, fd as usize);
    pub fn dup3(old: RawFd, new: RawFd) -> Res<()> = sc3(nr::DUP3, old as usize, new as usize, 0);
    pub fn mkdir(path: &[u8], mode: u32) -> Res<()> = path(path => p) sc3(nr::MKDIRAT, AT_FDCWD as usize, p as usize, mode as usize);
    fn mkdirat(dirfd: RawFd, name: &[u8], mode: u32) -> Res<()> = path(name => p) sc3(nr::MKDIRAT, dirfd as usize, p as usize, mode as usize);
    pub fn unlink(path: &[u8]) -> Res<()> = path(path => p) sc3(nr::UNLINKAT, AT_FDCWD as usize, p as usize, 0);
    pub fn chown(path: &[u8], uid: u32, gid: u32) -> Res<()> = path(path => p) sc5(nr::FCHOWNAT, AT_FDCWD as usize, p as usize, uid as usize, gid as usize, 0);
    fn fchown(fd: RawFd, uid: u32, gid: u32) -> Res<()> = sc3(nr::FCHOWN, fd as usize, uid as usize, gid as usize);
    pub fn mkfifoat(dirfd: RawFd, name: &[u8], mode: u32) -> Res<()> = path(name => p) sc4(nr::MKNODAT, dirfd as usize, p as usize, (S_IFIFO | mode) as usize, 0);
    pub fn chmod_path(path: &[u8], mode: u32) -> Res<()> = path(path => p) sc4(nr::FCHMODAT, AT_FDCWD as usize, p as usize, mode as usize, 0);
    pub fn chdir(path: &[u8]) -> Res<()> = path(path => p) sc1(nr::CHDIR, p as usize);
    pub fn chmod(fd: RawFd, mode: u32) -> Res<()> = sc2(nr::FCHMOD, fd as usize, mode as usize);
    pub fn fcntl(fd: RawFd, cmd: usize) -> Res<usize> = sc2(nr::FCNTL, fd as usize, cmd);
    pub fn fcntl_arg(fd: RawFd, cmd: usize, arg: usize) -> Res<usize> = sc3(nr::FCNTL, fd as usize, cmd, arg);
    pub fn mmap_anon(len: usize) -> Res<usize> = sc6(nr::MMAP, 0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, usize::MAX, 0);
    pub fn inotify_init() -> Res<RawFd> = sc1(nr::INOTIFY_INIT1, (o::CLOEXEC | o::NONBLOCK) as usize);
    pub fn inotify_add_watch(fd: RawFd, path: &[u8], mask: u32) -> Res<i32> = path(path => p) sc3(nr::INOTIFY_ADD_WATCH, fd as usize, p as usize, mask as usize);
    pub fn madvise(addr: usize, len: usize, advice: usize) -> Res<()> = sc3(nr::MADVISE, addr, len, advice);
    pub fn munmap(addr: usize, len: usize) -> Res<()> = sc2(nr::MUNMAP, addr, len);
    #[inline] pub fn getpid() -> i32 = sc0(nr::GETPID);
    #[inline] pub fn getppid() -> i32 = sc0(nr::GETPPID);
    #[inline] pub fn geteuid() -> u32 = sc0(nr::GETEUID);
    pub fn getpgid(pid: i32) -> Res<i32> = sc1(nr::GETPGID, pid as usize);
    pub fn kill(pid: i32, sig: i32) -> Res<()> = sc2(nr::KILL, pid as usize, sig as usize);
    pub fn setsid() -> Res<i32> = sc0(nr::SETSID);
    pub fn getgroups(gids: &mut [u32]) -> Res<usize> = sc3(nr::GETGROUPS, gids.len(), gids.as_mut_ptr() as usize, 0);
    pub fn setgroups(gids: &[u32]) -> Res<()> = sc3(nr::SETGROUPS, gids.len(), gids.as_ptr() as usize, 0);
    pub fn setgid(gid: u32) -> Res<()> = sc1(nr::SETGID, gid as usize);
    pub fn setuid(uid: u32) -> Res<()> = sc1(nr::SETUID, uid as usize);
    pub fn setpriority(nice: i32) -> Res<()> = sc3(nr::SETPRIORITY, PRIO_PROCESS, 0, nice as usize);
    pub fn umask(mask: u32) -> u32 = sc1(nr::UMASK, mask as usize);
    pub fn prctl(option: i32, arg: usize) -> Res<usize> = sc5(nr::PRCTL, option as usize, arg, 0, 0, 0);
    #[inline] pub fn set_pipe_nonblocking(fd: RawFd) -> Res<()> = sc3(nr::FCNTL, fd as usize, F_SETFL, o::NONBLOCK as usize);
    pub fn epoll_create() -> Res<RawFd> = sc1(nr::EPOLL_CREATE1, EPOLL_CLOEXEC as usize);
    pub fn epoll_wait(epfd: RawFd, events: &mut [EpollEvent], timeout_ms: i32) -> Res<usize> = sc4(nr::EPOLL_WAIT, epfd as usize, events.as_mut_ptr() as usize, events.len(), timeout_ms as usize);
    pub fn socket(ty: i32) -> Res<RawFd> = sc3(nr::SOCKET, AF_UNIX as usize, (ty | SOCK_NONBLOCK | o::CLOEXEC) as usize, 0);
    pub fn socket_raw(family: i32, ty: i32) -> Res<RawFd> = sc3(nr::SOCKET, family as usize, (ty | o::CLOEXEC) as usize, 0);
    pub fn bind(fd: RawFd, sa: &SockAddrUn) -> Res<()> = sc3(nr::BIND, fd as usize, sa as *const SockAddrUn as usize, sa.len() as usize);
    pub fn listen(fd: RawFd, backlog: i32) -> Res<()> = sc2(nr::LISTEN, fd as usize, backlog as usize);
    pub fn connect(fd: RawFd, sa: &SockAddrUn) -> Res<()> = sc3(nr::CONNECT, fd as usize, sa as *const SockAddrUn as usize, sa.len() as usize);
    pub fn accept4(fd: RawFd) -> Res<RawFd> = sc4(nr::ACCEPT4, fd as usize, 0, 0, (SOCK_NONBLOCK | o::CLOEXEC) as usize);
    pub fn send(fd: RawFd, buf: &[u8]) -> Res<usize> = sc6(nr::SENDTO, fd as usize, buf.as_ptr() as usize, buf.len(), MSG_NOSIGNAL, 0, 0);
    pub fn recv(fd: RawFd, buf: &mut [u8]) -> Res<usize> = sc6(nr::RECVFROM, fd as usize, buf.as_mut_ptr() as usize, buf.len(), 0, 0, 0);
    pub fn setsockopt_int(fd: RawFd, level: i32, opt: i32, value: i32) -> Res<()> = sc5(nr::SETSOCKOPT, fd as usize, level as usize, opt as usize, &value as *const i32 as usize, 4);
    pub fn swapon(path: &[u8], flags: i32) -> Res<()> = path(path => p) sc2(nr::SWAPON, p as usize, flags as usize);
    pub fn swapoff(path: &[u8]) -> Res<()> = path(path => p) sc1(nr::SWAPOFF, p as usize);
    pub fn umount2(target: &[u8], flags: i32) -> Res<()> = path(target => p) sc2(nr::UMOUNT2, p as usize, flags as usize);
    pub fn reboot(cmd: usize) -> Res<()> = sc4(nr::REBOOT, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, cmd, 0);
    pub fn ioctl_us(fd: RawFd, req: usize, arg: usize) -> Res<usize> = sc3(nr::IOCTL, fd as usize, req, arg);
}

pub fn close_quiet(fd: RawFd) { let _ = close(fd); }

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

fn pipe_flags(flags: i32) -> Res<[RawFd; 2]> {
    let mut fds = [0i32; 2];
    unsafe { ck(sc2(nr::PIPE2, fds.as_mut_ptr() as usize, flags as usize))? };
    Ok(fds)
}
pub fn pipe2() -> Res<[RawFd; 2]> { pipe_flags(o::CLOEXEC | o::NONBLOCK) }
#[inline]
pub fn pipe_cloexec() -> Res<[RawFd; 2]> { pipe_flags(o::CLOEXEC) }

pub fn pipe_for_output() -> Res<[RawFd; 2]> {
    let fds = pipe_cloexec()?;
    if let Err(e) = set_pipe_nonblocking(fds[0]) {
        close_quiet(fds[0]);
        close_quiet(fds[1]);
        return Err(e);
    }
    Ok(fds)
}

fn stat_from_buf(b: &[u64; SIZEOF_STAT / 8]) -> Stat {
    let u32_at = |off: usize| { let w = b[off / 8]; if off % 8 == 0 { w as u32 } else { (w >> 32) as u32 } };
    Stat {
        mode: u32_at(STAT_OFF_MODE),
        uid: u32_at(STAT_OFF_UID),
        gid: u32_at(STAT_OFF_GID),
        size: b[STAT_OFF_SIZE / 8],
        ino: b[1],
        dev: b[0],
        rdev: b[5],
    }
}

fn fstatat_in(dirfd: RawFd, path: &[u8], flags: i32) -> Res<Stat> {
    let mut b = [0u64; SIZEOF_STAT / 8];
    with_path(path, |p| unsafe {
        ck(sc4(nr::NEWFSTATAT, dirfd as usize, p as usize, b.as_mut_ptr() as usize, flags as usize))
    })?;
    Ok(stat_from_buf(&b))
}

pub fn stat(path: &[u8]) -> Res<Stat> { fstatat_in(AT_FDCWD, path, 0) }
pub fn lstat(path: &[u8]) -> Res<Stat> { fstatat_in(AT_FDCWD, path, AT_SYMLINK_NOFOLLOW) }
pub fn exists(path: &[u8]) -> bool { stat(path).is_ok() }

pub fn fstat(fd: RawFd) -> Res<Stat> {
    let mut b = [0u64; SIZEOF_STAT / 8];
    unsafe { ck(sc2(nr::FSTAT, fd as usize, b.as_mut_ptr() as usize))? };
    Ok(stat_from_buf(&b))
}

fn statfs_raw(path: &[u8]) -> Res<[u64; SIZEOF_STATFS / 8]> {
    let mut b = [0u64; SIZEOF_STATFS / 8];
    with_path(path, |p| unsafe { ck(sc2(nr::STATFS, p as usize, b.as_mut_ptr() as usize)) })?;
    Ok(b)
}
pub fn fs_type(path: &[u8]) -> Res<u64> { Ok(statfs_raw(path)?[0]) }
pub fn fs_flags(path: &[u8]) -> Res<u64> { Ok(statfs_raw(path)?[STATFS_OFF_FLAGS / 8]) }

pub fn read_dir_each(path: &[u8], f: impl FnMut(&[u8], u8) -> bool) -> Res<()> {
    let fd = open(path, o::RDONLY | o::DIRECTORY, 0)?;
    let res = read_dir_each_fd(fd, f);
    close_quiet(fd);
    res
}

pub fn read_dir_each_fd(fd: RawFd, mut f: impl FnMut(&[u8], u8) -> bool) -> Res<()> {
    let mut raw = core::mem::MaybeUninit::<[u8; 8192]>::uninit();
    let buf_ptr = raw.as_mut_ptr() as *mut u8;
    loop {
        let n = unsafe { ck(sc3(nr::GETDENTS64, fd as usize, buf_ptr as usize, 8192))? };
        if n == 0 { return Ok(()); }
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
            if name != b"." && name != b".." && !f(name, buf[off + DIRENT64_OFF_TYPE]) {
                return Ok(());
            }
            off += reclen;
        }
    }
}

pub fn read_dir(path: &[u8]) -> Res<Vec<DirEnt>> {
    let mut out = Vec::new();
    read_dir_each(path, |name, dtype| {
        out.push(DirEnt { name: String::from_utf8_lossy(name).into_owned(), dtype });
        true
    })?;
    Ok(out)
}

pub fn read_link(path: &[u8]) -> Res<Option<Vec<u8>>> {
    let mut buf = [0u8; PATH_MAX];
    let r = with_path(path, |p| unsafe { ck(sc4(nr::READLINKAT, AT_FDCWD as usize, p as usize, buf.as_mut_ptr() as usize, buf.len())) });
    match r {
        Ok(n) => Ok(Some(buf[..n].to_vec())),
        Err(Errno::INVAL) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn read_file(path: &[u8], limit: usize) -> Res<Vec<u8>> {
    let fd = open(path, o::RDONLY, 0)?;
    let res = read_fd_all(fd, limit);
    close_quiet(fd);
    res
}

pub fn read_fd_all(fd: RawFd, limit: usize) -> Res<Vec<u8>> {
    let mut raw = core::mem::MaybeUninit::<[u8; 16384]>::uninit();
    let ptr = raw.as_mut_ptr() as *mut u8;
    let mut out = Vec::new();
    loop {
        let n = unsafe { ck(sc3(nr::READ, fd as usize, ptr as usize, 16384))? };
        if n == 0 { return Ok(out); }
        if out.len() + n > limit { return Err(Errno::INVAL); }
        out.extend_from_slice(unsafe { core::slice::from_raw_parts(ptr, n) });
    }
}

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

pub fn read_into_at(dirfd: RawFd, path: &[u8], buf: &mut [u8]) -> Res<usize> {
    let fd = openat(dirfd, path, o::RDONLY, 0)?;
    let res = read_into_fd(fd, buf);
    close_quiet(fd);
    res
}

pub fn read_into(path: &[u8], buf: &mut [u8]) -> Res<usize> { read_into_at(AT_FDCWD, path, buf) }

fn write_path(path: &[u8], data: &[u8], flags: i32, mode: u32) -> Res<()> {
    let fd = open(path, flags, mode)?;
    let res = write_all(fd, data);
    close_quiet(fd);
    res
}
pub fn write_attr(path: &[u8], data: &[u8]) -> Res<()> { write_path(path, data, o::WRONLY, 0) }
pub fn write_file(path: &[u8], data: &[u8], mode: u32) -> Res<()> { write_path(path, data, o::WRONLY | o::CREAT | o::TRUNC, mode) }

pub fn mkdirs(path: &[u8], mode: u32) -> Res<()> {
    if path.is_empty() || path[0] != b'/' { return Err(Errno::INVAL); }
    for i in 1..=path.len() {
        if i == path.len() || path[i] == b'/' {
            match mkdir(&path[..i], mode) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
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
        with_path(linkpath, |l| unsafe { ck(sc3(nr::SYMLINKAT, a as usize, AT_FDCWD as usize, l as usize)) })
    })
    .map(|_| ())
}

fn open_dir_nofollow(dirfd: RawFd, name: &[u8], flags: i32) -> Res<RawFd> {
    match openat(dirfd, name, flags | o::DIRECTORY | o::NOFOLLOW, 0) {
        Err(Errno::NOTDIR) | Err(Errno::LOOP) => match fstatat_in(dirfd, name, AT_SYMLINK_NOFOLLOW) {
            Ok(st) if st.is_symlink() => Err(Errno::LOOP),
            _ => Err(Errno::NOTDIR),
        },
        r => r,
    }
}

/// Like [`mkdirs`], but opens every component relative to its parent without
/// following symlinks and `fchown`s the leaf through its own descriptor.
pub fn mkdirs_nofollow(path: &[u8], mode: u32, owner: Option<(u32, u32)>) -> Res<()> {
    if path.first() != Some(&b'/') { return Err(Errno::INVAL); }
    let mut dir = open(b"/", o::PATH | o::DIRECTORY, 0)?;
    let mut comps = path.split(|&b| b == b'/').filter(|c| !c.is_empty() && *c != b".").peekable();
    let mut res = Err(Errno::INVAL);
    while let Some(comp) = comps.next() {
        if comp == b".." {
            res = Err(Errno::INVAL);
            break;
        }
        let last = comps.peek().is_none();
        let flags = if last { o::RDONLY } else { o::PATH };
        let next = match open_dir_nofollow(dir, comp, flags) {
            Err(Errno::NOENT) => match mkdirat(dir, comp, mode) {
                Ok(()) | Err(Errno::EXIST) => open_dir_nofollow(dir, comp, flags),
                Err(e) => Err(e),
            },
            r => r,
        };
        match next {
            Ok(fd) => { close_quiet(dir); dir = fd; }
            Err(e) => { res = Err(e); break; }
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

pub fn set_nonblocking(fd: RawFd, on: bool) -> Res<()> {
    let flags = fcntl(fd, F_GETFL)?;
    let want = if on { flags | o::NONBLOCK as usize } else { flags & !(o::NONBLOCK as usize) };
    if want != flags {
        unsafe { ck(sc3(nr::FCNTL, fd as usize, F_SETFL, want))? };
    }
    Ok(())
}

/// `openat(2)` on a NUL-terminated path, no stack buffer.
///
/// # Safety
/// `path` must point at a NUL-terminated string.
pub unsafe fn openat_c(dirfd: RawFd, path: *const u8, flags: i32) -> Res<RawFd> {
    unsafe { ck(sc4(nr::OPENAT, dirfd as usize, path as usize, flags as usize, 0)) }.map(|fd| fd as RawFd)
}

// -------------------------------------------------------------------- process

pub fn exit_group(code: i32) -> ! {
    unsafe { sc1(nr::EXIT_GROUP, code as usize) };
    unreachable!()
}

fn wait4(pid: usize, opts: usize) -> Res<(i32, i32)> {
    let mut status: i32 = 0;
    let r = unsafe { ck(sc4(nr::WAIT4, pid, &mut status as *mut i32 as usize, opts, 0))? };
    Ok((r as i32, status))
}
pub fn wait_any_nohang() -> Res<(i32, i32)> { wait4(usize::MAX, WNOHANG | __WALL) }
pub fn wait_pid(pid: i32) -> Res<(i32, i32)> { wait4(pid as usize, __WALL) }

/// `execve(argv[0], argv, envp)` over NUL-terminated pointer arrays.
///
/// # Safety
/// `argv` and `envp` must point to NUL-terminated arrays of pointers to
/// NUL-terminated strings that stay valid for the call.
pub unsafe fn execve(argv: *const *const u8, envp: *const *const u8) -> Res<()> {
    let path = unsafe { *argv };
    ck(sc3(nr::EXECVE, path as usize, argv as usize, envp as usize)).map(|_| ())
}

pub fn kill_group(pgid: i32, sig: i32) -> Res<()> { kill(-pgid, sig) }

pub fn setrlimit(resource: usize, cur: u64, max: u64) -> Res<()> {
    let lim = RLimit { cur, max };
    unsafe { ck(sc4(nr::PRLIMIT64, 0, resource, &lim as *const RLimit as usize, 0)) }.map(|_| ())
}

pub fn sethostname(name: &[u8]) -> Res<()> {
    if name.is_empty() || name.len() > 64 { return Err(Errno::INVAL); }
    unsafe { ck(sc2(nr::SETHOSTNAME, name.as_ptr() as usize, name.len())) }.map(|_| ())
}

pub fn sigprocmask(how: i32, set: u64) -> Res<u64> {
    let mut old: u64 = 0;
    unsafe { ck(sc4(nr::RT_SIGPROCMASK, how as usize, &set as *const u64 as usize, &mut old as *mut u64 as usize, 8))? };
    Ok(old)
}

pub fn signalfd(set: u64) -> Res<RawFd> {
    unsafe { ck(sc4(nr::SIGNALFD4, usize::MAX, &set as *const u64 as usize, 8, (SFD_NONBLOCK | o::CLOEXEC) as usize)) }
        .map(|fd| fd as RawFd)
}

#[inline(always)]
pub const fn sigbit(sig: i32) -> u64 { 1u64 << (sig - 1) }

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
/// `stack_top` without `CLONE_VFORK`.
///
/// # Safety
/// `stack_top`, `ctx`, and `ctid` must remain valid until `*ctid` becomes `0`.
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

pub fn same_vm(a: i32, b: i32) -> Res<bool> {
    unsafe { ck(sc5(nr::KCMP, a as usize, b as usize, KCMP_VM, 0, 0)) }.map(|r| r == 0)
}

#[inline]
pub fn futex_wait_timeout(addr: *const u32, expected: u32, ns: u64) {
    let ts = Timespec { sec: (ns / 1_000_000_000) as i64, nsec: (ns % 1_000_000_000) as i64 };
    let _ = unsafe { sc6(nr::FUTEX, addr as usize, FUTEX_WAIT, expected as usize, &ts as *const Timespec as usize, 0, 0) };
}

// --------------------------------------------------------------------- epoll & sockets

pub fn epoll_ctl(epfd: RawFd, op: i32, fd: RawFd, event: EpollEvent) -> Res<()> {
    let ev = event;
    unsafe { ck(sc4(nr::EPOLL_CTL, epfd as usize, op as usize, fd as usize, &ev as *const EpollEvent as usize)) }.map(|_| ())
}

pub fn socketpair(ty: i32) -> Res<[RawFd; 2]> {
    let mut fds = [0i32; 2];
    unsafe { ck(sc4(nr::SOCKETPAIR, AF_UNIX as usize, (ty | o::CLOEXEC) as usize, 0, fds.as_mut_ptr() as usize))? };
    Ok(fds)
}

pub fn bind_in(fd: RawFd, addr: [u8; 4], port: u16) -> Res<()> {
    let sa = SockAddrIn { family: AF_INET as u16, port: port.to_be(), addr, zero: [0; 8] };
    unsafe { ck(sc3(nr::BIND, fd as usize, &sa as *const SockAddrIn as usize, SIZEOF_SOCKADDR_IN)) }.map(|_| ())
}

pub fn bind_in6(fd: RawFd, addr: [u8; 16], port: u16) -> Res<()> {
    let sa = SockAddrIn6 { family: AF_INET6 as u16, port: port.to_be(), flowinfo: 0, addr, scope_id: 0 };
    unsafe { ck(sc3(nr::BIND, fd as usize, &sa as *const SockAddrIn6 as usize, SIZEOF_SOCKADDR_IN6)) }.map(|_| ())
}

pub fn set_recv_timeout(fd: RawFd, ms: u64) -> Res<()> {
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
                opt(data, &mut |d| unsafe { ck(sc6(nr::MOUNT, s, t as usize, fs, flags, d, 0)) }.map(|_| ()))
            })
        })
    })
}

pub fn sync() { unsafe { sc0(nr::SYNC) }; }
pub fn fdatasync(fd: RawFd) -> Res<()> { unsafe { ck(sc1(nr::FDATASYNC, fd as usize)) }.map(|_| ()) }

// ------------------------------------------------ capabilities, pidfd, SCM_RIGHTS

pub const PR_SET_KEEPCAPS: i32 = 8;
pub const PR_CAP_AMBIENT: usize = 47;
pub const PR_CAP_AMBIENT_RAISE: usize = 2;
pub const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
pub const SCM_RIGHTS: i32 = 1;
pub const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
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

/// Raises the requested capability bitmask into inheritable + ambient sets.
/// Call after `setuid` (with `PR_SET_KEEPCAPS=1` set before `setuid`).
pub fn apply_ambient_caps(mask: u64) -> Res<()> {
    let mut hdr = CapHeader { version: LINUX_CAPABILITY_VERSION_3, pid: 0 };
    let mut data = [CapData::default(); 2];
    unsafe { ck(sc2(nr::CAPGET, &mut hdr as *mut CapHeader as usize, data.as_mut_ptr() as usize)) }?;
    let lo = mask as u32;
    let hi = (mask >> 32) as u32;
    data[0].inheritable |= lo & data[0].permitted;
    data[1].inheritable |= hi & data[1].permitted;
    unsafe { ck(sc2(nr::CAPSET, &hdr as *const CapHeader as usize, data.as_ptr() as usize)) }?;
    for bit in 0..64u32 {
        if (mask & (1u64 << bit)) != 0 {
            let _ = unsafe { ck(sc5(nr::PRCTL, PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, bit as usize, 0, 0)) };
        }
    }
    Ok(())
}

pub fn pidfd_open(pid: i32, flags: u32) -> Res<RawFd> {
    unsafe { ck(sc2(nr::PIDFD_OPEN, pid as usize, flags as usize)) }.map(|r| r as RawFd)
}

pub fn chown_path(path: &[u8], uid: u32, gid: u32) -> Res<()> {
    with_path(path, |p| unsafe { ck(sc5(nr::FCHOWNAT, AT_FDCWD as usize, p as usize, uid as usize, gid as usize, 0)) }).map(|_| ())
}

pub fn setxattr(path: &[u8], name: &[u8], value: &[u8], flags: i32) -> Res<()> {
    with_path(path, |p| {
        with_path(name, |n| unsafe {
            ck(sc5(nr::SETXATTR, p as usize, n as usize, value.as_ptr() as usize, value.len(), flags as usize))
        })
    })
    .map(|_| ())
}

pub fn removexattr(path: &[u8], name: &[u8]) -> Res<()> {
    with_path(path, |p| with_path(name, |n| unsafe { ck(sc2(nr::REMOVEXATTR, p as usize, n as usize)) })).map(|_| ())
}

#[repr(C)]
pub struct IoVec {
    pub base: *mut u8,
    pub len: usize,
}

#[repr(C)]
pub struct MsgHdr {
    pub name: *mut u8,
    pub namelen: u32,
    pub _pad0: u32,
    pub iov: *mut IoVec,
    pub iovlen: usize,
    pub control: *mut u8,
    pub controllen: usize,
    pub flags: i32,
    pub _pad1: i32,
}

#[repr(C)]
pub struct CMsgHdr {
    pub len: usize,
    pub level: i32,
    pub ty: i32,
}

const fn cmsg_align(len: usize) -> usize {
    (len + 7) & !7
}

pub fn sendmsg_fds(fd: RawFd, data: &[u8], fds: &[RawFd]) -> Res<usize> {
    let mut iov = IoVec { base: data.as_ptr() as *mut u8, len: data.len() };
    let mut cbuf = [0u8; 256];
    let mut msg = MsgHdr {
        name: core::ptr::null_mut(),
        namelen: 0,
        _pad0: 0,
        iov: &mut iov,
        iovlen: 1,
        control: core::ptr::null_mut(),
        controllen: 0,
        flags: 0,
        _pad1: 0,
    };
    if !fds.is_empty() {
        let data_len = fds.len() * 4;
        let hdr_len = cmsg_align(core::mem::size_of::<CMsgHdr>());
        if hdr_len + data_len > cbuf.len() {
            return Err(Errno::INVAL);
        }
        let chdr = CMsgHdr { len: hdr_len + data_len, level: SOL_SOCKET, ty: SCM_RIGHTS };
        unsafe {
            core::ptr::write_unaligned(cbuf.as_mut_ptr() as *mut CMsgHdr, chdr);
            for (i, &f) in fds.iter().enumerate() {
                core::ptr::write_unaligned(cbuf.as_mut_ptr().add(hdr_len + i * 4) as *mut RawFd, f);
            }
        }
        msg.control = cbuf.as_mut_ptr();
        msg.controllen = cmsg_align(hdr_len + data_len);
    }
    unsafe { ck(sc3(nr::SENDMSG, fd as usize, &msg as *const MsgHdr as usize, MSG_NOSIGNAL)) }
}

pub fn recvmsg_fds(fd: RawFd, buf: &mut [u8], out_fds: &mut Vec<RawFd>) -> Res<usize> {
    let mut iov = IoVec { base: buf.as_mut_ptr(), len: buf.len() };
    let mut cbuf = [0u8; 256];
    let mut msg = MsgHdr {
        name: core::ptr::null_mut(),
        namelen: 0,
        _pad0: 0,
        iov: &mut iov,
        iovlen: 1,
        control: cbuf.as_mut_ptr(),
        controllen: cbuf.len(),
        flags: 0,
        _pad1: 0,
    };
    let n = unsafe { ck(sc3(nr::RECVMSG, fd as usize, &mut msg as *mut MsgHdr as usize, MSG_CMSG_CLOEXEC)) }?;
    let hdr_len = cmsg_align(core::mem::size_of::<CMsgHdr>());
    let mut off = 0usize;
    while off + hdr_len <= msg.controllen {
        let chdr = unsafe { core::ptr::read_unaligned(cbuf.as_ptr().add(off) as *const CMsgHdr) };
        if chdr.len < hdr_len || off + chdr.len > msg.controllen {
            break;
        }
        if chdr.level == SOL_SOCKET && chdr.ty == SCM_RIGHTS {
            let count = (chdr.len - hdr_len) / 4;
            for i in 0..count {
                let f = unsafe { core::ptr::read_unaligned(cbuf.as_ptr().add(off + hdr_len + i * 4) as *const RawFd) };
                out_fds.push(f);
            }
        }
        let step = cmsg_align(chdr.len);
        if step == 0 { break; }
        off += step;
    }
    Ok(n)
}

#[cfg(test)]
pub(crate) fn still_open(fd: RawFd, was: &Stat) -> bool {
    matches!(fstat(fd), Ok(now) if (now.dev, now.ino) == (was.dev, was.ino))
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
        std::fs::canonicalize(&dir).unwrap().to_str().unwrap().to_string()
    }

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
        mkdirs_nofollow(path.as_bytes(), 0o755, Some((uid, want_gid))).unwrap();
        let md = std::fs::metadata(&path).unwrap();
        assert!(md.is_dir());
        assert_eq!((md.uid(), md.gid()), (uid, want_gid));
        assert_eq!(std::fs::metadata(format!("{base}/a/b")).unwrap().gid(), gid);
        mkdirs_nofollow(path.as_bytes(), 0o755, None).unwrap();
        mkdirs_nofollow(format!("{base}//a/./b/").as_bytes(), 0o755, None).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mkdirs_nofollow_refuses_a_symlinked_leaf() {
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
}
