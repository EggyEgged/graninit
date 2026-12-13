//! Socket-activated `/run/systemd/journal/socket`, `/run/systemd/journal/dev-log`,
//! and `/dev/log` receiver (`graninit-compat syslogd`).
//!
//! Unblocks `dbus-broker-launch` (which connects to `/run/systemd/journal/socket`)
//! and traditional syslog clients, writing rotated timestamped logs to
//! `/var/log/graninit/syslog.log`.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use graninit::sys::{self, EpollEvent, RawFd};

const LOG_DIR: &str = "/var/log/graninit";
const LOG_PATH: &str = "/var/log/graninit/syslog.log";
const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    pub tag: String,
    pub message: String,
}

/// Parses RFC3164/5424 syslog datagrams or native systemd-journal datagrams.
pub fn parse_datagram(raw: &[u8]) -> Option<LogRecord> {
    if raw.is_empty() {
        return None;
    }
    if raw[0] == b'<' {
        if let Some(gt) = raw[1..].iter().position(|&b| b == b'>') {
            let rest = String::from_utf8_lossy(&raw[2 + gt..]);
            let trimmed = rest.trim_end_matches(['\r', '\n', '\0']);
            if !trimmed.is_empty() {
                return Some(LogRecord { tag: "syslog".into(), message: trimmed.to_string() });
            }
        }
    }
    // Native journald KEY=VALUE\n or binary KEY\n<u64-le-len><bytes>\n
    let mut tag = String::new();
    let mut msg = String::new();
    let mut i = 0;
    while i < raw.len() {
        let nl = raw[i..].iter().position(|&b| b == b'\n').map_or(raw.len(), |p| i + p);
        let line = &raw[i..nl];
        if let Some(eq) = line.iter().position(|&b| b == b'=') {
            let k = &line[..eq];
            let v = &line[eq + 1..];
            if k == b"SYSLOG_IDENTIFIER" || (tag.is_empty() && k == b"_COMM") {
                tag = String::from_utf8_lossy(v).into_owned();
            } else if k == b"MESSAGE" {
                msg = String::from_utf8_lossy(v).into_owned();
            }
            i = (nl + 1).min(raw.len());
        } else if nl + 9 <= raw.len() {
            let k = line;
            let len = u64::from_le_bytes(raw[nl + 1..nl + 9].try_into().unwrap_or([0; 8])) as usize;
            let start = nl + 9;
            let end = start.saturating_add(len).min(raw.len());
            if k == b"MESSAGE" {
                msg = String::from_utf8_lossy(&raw[start..end]).into_owned();
            } else if k == b"SYSLOG_IDENTIFIER" && tag.is_empty() {
                tag = String::from_utf8_lossy(&raw[start..end]).into_owned();
            }
            i = (end + 1).min(raw.len());
        } else {
            break;
        }
    }
    if msg.is_empty() {
        return None;
    }
    if tag.is_empty() {
        tag = "journal".into();
    }
    Some(LogRecord { tag, message: msg })
}

fn open_log() -> Option<RawFd> {
    let _ = sys::mkdirs(LOG_DIR.as_bytes(), 0o755);
    sys::open(LOG_PATH.as_bytes(), sys::o::WRONLY | sys::o::CREAT | sys::o::APPEND | sys::o::CLOEXEC, 0o640).ok()
}

pub fn run(_args: &[&str], envp: &[(String, String)]) -> i32 {
    let listen_fds: usize = envp
        .iter()
        .rev()
        .find(|(k, _)| k == "LISTEN_FDS")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut fds: Vec<RawFd> = Vec::new();
    for i in 0..listen_fds.min(8) {
        fds.push(3 + i as RawFd);
    }
    if fds.is_empty() {
        let _ = sys::mkdirs(b"/run/systemd/journal", 0o755);
        for path in [b"/run/systemd/journal/socket".as_slice(), b"/run/systemd/journal/dev-log".as_slice()] {
            let _ = sys::unlink(path);
            if let Ok(fd) = sys::socket(sys::SOCK_DGRAM) {
                if let Ok(sa) = sys::SockAddrUn::new(path) {
                    if sys::bind(fd, &sa).is_ok() {
                        let _ = sys::chmod_path(path, 0o666);
                        fds.push(fd);
                        continue;
                    }
                }
                sys::close_quiet(fd);
            }
        }
        let _ = sys::unlink(b"/dev/log");
        let _ = sys::symlink(b"/run/systemd/journal/dev-log", b"/dev/log");
    }

    let Ok(ep) = sys::epoll_create() else { return 1 };
    for &fd in &fds {
        let _ = sys::set_nonblocking(fd, true);
        let _ = sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, fd, EpollEvent { events: sys::EPOLIN, data: fd as u64 });
    }
    let mask = sys::sigbit(sys::SIGTERM) | sys::sigbit(sys::SIGINT);
    let _ = sys::sigprocmask(sys::SIG_BLOCK, mask);
    let sigfd = sys::signalfd(mask).ok();
    if let Some(sfd) = sigfd {
        let _ = sys::epoll_ctl(ep, sys::EPOLL_CTL_ADD, sfd, EpollEvent { events: sys::EPOLIN, data: 0 });
    }

    crate::sd_notify_ready(envp);

    let mut log_fd = open_log();
    let sync_writes = sys::read_file(b"/proc/cmdline", 2048)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map_or(false, |s| s.contains("graninit.debug"));
    let mut written = log_fd.and_then(|f| sys::fstat(f).ok()).map_or(0, |s| s.size);
    let mut events = [EpollEvent { events: 0, data: 0 }; 8];
    let mut buf = [0u8; 16384];

    loop {
        let Ok(n) = sys::epoll_wait(ep, &mut events, -1) else { continue };
        for ev in &events[..n] {
            if ev.data == 0 {
                return 0; // SIGTERM / SIGINT
            }
            let fd = ev.data as RawFd;
            let mut wrote_any = false;
            while let Ok(len) = sys::recv(fd, &mut buf) {
                if len == 0 { break; }
                if let Some(rec) = parse_datagram(&buf[..len]) {
                    let line = format!("[{}] {}\n", rec.tag, rec.message);
                    if written + line.len() as u64 > MAX_BYTES {
                        if let Some(f) = log_fd.take() { sys::close_quiet(f); }
                        let _ = sys::rename(LOG_PATH.as_bytes(), b"/var/log/graninit/syslog.log.1");
                        log_fd = open_log();
                        written = 0;
                    }
                    if let Some(f) = log_fd {
                        let _ = sys::write_all(f, line.as_bytes());
                        written += line.len() as u64;
                        wrote_any = true;
                    }
                }
            }
            if wrote_any && sync_writes {
                if let Some(f) = log_fd {
                    let _ = sys::fdatasync(f);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3164_and_journal_datagrams() {
        let r1 = parse_datagram(b"<30>sshd[42]: Accepted publickey\n").unwrap();
        assert_eq!(r1.tag, "syslog");
        assert_eq!(r1.message, "sshd[42]: Accepted publickey");

        let r2 = parse_datagram(b"SYSLOG_IDENTIFIER=dbus-broker\nMESSAGE=Ready\n").unwrap();
        assert_eq!(r2.tag, "dbus-broker");
        assert_eq!(r2.message, "Ready");
    }
}
