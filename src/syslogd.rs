//! Cold socket-activated `/dev/log`, `/run/systemd/journal/syslog`, and
//! `/run/systemd/journal/socket` receiver (`graninit syslogd`).
//!
//! Strictly compiled into `.text.cold`: never executed by PID 1.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::dbus_bridge::{read_env_var, sd_notify_ready};
use crate::sys::{self, Errno, RawFd};

const DEFAULT_LOG_DIR: &str = "/var/log/graninit";
const LOG_FILENAME: &str = "syslog.log";
const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_KEEP: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    pub priority: Option<u8>,
    pub tag: Option<String>,
    pub message: String,
}

#[cold]
fn parse_u64_dec(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parses either RFC3164/RFC5424 syslog datagrams or systemd-journal native
/// datagrams (`KEY=VALUE\n` plus binary `KEY\n<u64-le-len><bytes>\n`).
#[cold]
pub fn parse_datagram(raw: &[u8]) -> Vec<LogRecord> {
    if raw.is_empty() {
        return Vec::new();
    }
    if raw[0] == b'<' {
        if let Some(gt) = raw[1..].iter().position(|&b| b == b'>') {
            if let Ok(pri_str) = core::str::from_utf8(&raw[1..1 + gt]) {
                if let Some(pri) = parse_u64_dec(pri_str) {
                    if pri < 192 {
                        let rest = String::from_utf8_lossy(&raw[2 + gt..]);
                        let trimmed = rest.trim_end_matches(['\r', '\n', '\0']).to_string();
                        if !trimmed.is_empty() {
                            return alloc::vec![LogRecord {
                                priority: Some(pri as u8),
                                tag: None,
                                message: trimmed,
                            }];
                        }
                        return Vec::new();
                    }
                }
            }
        }
    }

    // systemd-journal native protocol if it looks like KEY=VALUE or KEY\n<len>
    if let Some(rec) = parse_journal_datagram(raw) {
        return alloc::vec![rec];
    }

    let line = String::from_utf8_lossy(raw)
        .trim_end_matches(['\r', '\n', '\0'])
        .to_string();
    if line.is_empty() {
        Vec::new()
    } else {
        alloc::vec![LogRecord {
            priority: None,
            tag: None,
            message: line
        }]
    }
}

#[cold]
fn is_journal_key(k: &[u8]) -> bool {
    !k.is_empty()
        && k.len() <= 64
        && (k[0].is_ascii_uppercase() || k[0] == b'_')
        && k.iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

#[cold]
fn parse_journal_datagram(raw: &[u8]) -> Option<LogRecord> {
    let mut pos = 0usize;
    let mut priority: Option<u8> = None;
    let mut tag: Option<String> = None;
    let mut message: Option<String> = None;
    let mut saw_field = false;

    while pos < raw.len() {
        while pos < raw.len() && raw[pos] == b'\n' {
            pos += 1;
        }
        if pos >= raw.len() {
            break;
        }
        let rest = &raw[pos..];
        let nl = rest.iter().position(|&b| b == b'\n');
        let eq = rest.iter().position(|&b| b == b'=');
        let (key, val_bytes, next_pos) = match (eq, nl) {
            (Some(e), _) if nl.is_none_or(|n| e < n) => {
                let k = &rest[..e];
                if !is_journal_key(k) {
                    return None;
                }
                let val_end = nl.unwrap_or(rest.len());
                (
                    k,
                    &rest[e + 1..val_end],
                    pos + val_end + usize::from(nl.is_some()),
                )
            }
            (_, Some(n)) => {
                let k = &rest[..n];
                if !is_journal_key(k) {
                    return None;
                }
                let len_off = n + 1;
                if rest.len() < len_off + 8 {
                    return None;
                }
                let vlen = u64::from_le_bytes([
                    rest[len_off],
                    rest[len_off + 1],
                    rest[len_off + 2],
                    rest[len_off + 3],
                    rest[len_off + 4],
                    rest[len_off + 5],
                    rest[len_off + 6],
                    rest[len_off + 7],
                ]) as usize;
                let data_start = len_off + 8;
                let data_end = data_start.checked_add(vlen)?;
                if data_end > rest.len() {
                    return None;
                }
                let next = pos + data_end + usize::from(rest.get(data_end) == Some(&b'\n'));
                (k, &rest[data_start..data_end], next)
            }
            _ => return None,
        };

        saw_field = true;
        pos = next_pos;
        match key {
            b"MESSAGE" => {
                message = Some(
                    String::from_utf8_lossy(val_bytes)
                        .trim_end_matches(['\r', '\n', '\0'])
                        .to_string(),
                );
            }
            b"SYSLOG_IDENTIFIER" => {
                let s = String::from_utf8_lossy(val_bytes).trim().to_string();
                if !s.is_empty() {
                    tag = Some(s);
                }
            }
            b"PRIORITY" => {
                if let Ok(s) = core::str::from_utf8(val_bytes) {
                    if let Some(p) = parse_u64_dec(s.trim()) {
                        if p <= 7 {
                            priority = Some(p as u8);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !saw_field {
        return None;
    }
    let msg = message?;
    if msg.is_empty() {
        return None;
    }
    Some(LogRecord {
        priority,
        tag,
        message: msg,
    })
}

#[cold]
fn push_sanitized(dst: &mut String, s: &str) {
    for ch in s.chars() {
        if ch == '\n' || ch == '\r' || ch == '\0' {
            dst.push(' ');
        } else {
            dst.push(ch);
        }
    }
}

#[cold]
pub fn format_log_line(rec: &LogRecord) -> String {
    let mut line = String::new();
    if let Some(pri) = rec.priority {
        line.push('<');
        line.push_str(&format!("{pri}"));
        line.push_str("> ");
    }
    if let Some(ref tag) = rec.tag {
        push_sanitized(&mut line, tag);
        line.push_str(": ");
    }
    push_sanitized(&mut line, &rec.message);
    line.push('\n');
    line
}

/// Append writer for `/var/log/graninit/syslog.log` with bounded size rotation.
pub struct RotatingLog {
    dir: String,
    fd: RawFd,
    size: u64,
    max_bytes: u64,
    keep: usize,
}

impl Drop for RotatingLog {
    #[cold]
    fn drop(&mut self) {
        if self.fd >= 0 {
            sys::close_quiet(self.fd);
            self.fd = -1;
        }
    }
}

impl RotatingLog {
    #[cold]
    fn open_active(dir: &str) -> Result<(RawFd, u64), Errno> {
        let path = format!("{dir}/{LOG_FILENAME}");
        let fd = sys::open(
            path.as_bytes(),
            sys::o::WRONLY | sys::o::CREAT | sys::o::APPEND | sys::o::NOFOLLOW | sys::o::CLOEXEC,
            0o640,
        )?;
        let size = sys::fstat(fd).map(|s| s.size).unwrap_or(0);
        Ok((fd, size))
    }

    #[cold]
    pub fn open(dir: &str, max_bytes: u64, keep: usize) -> Result<Self, Errno> {
        sys::mkdirs_nofollow(dir.as_bytes(), 0o755, None)?;
        let (fd, size) = Self::open_active(dir)?;
        Ok(Self {
            dir: dir.to_string(),
            fd,
            size,
            max_bytes: max_bytes.max(1024),
            keep: keep.max(1),
        })
    }

    #[cold]
    fn rotate(&mut self) -> Result<(), Errno> {
        let active = format!("{}/{LOG_FILENAME}", self.dir);
        let first = format!("{}/{LOG_FILENAME}.1", self.dir);
        if sys::exists(active.as_bytes()) {
            let oldest = format!("{}/{LOG_FILENAME}.{}", self.dir, self.keep);
            let _ = sys::unlink(oldest.as_bytes());
            for i in (1..self.keep).rev() {
                let src = format!("{}/{LOG_FILENAME}.{i}", self.dir);
                let dst = format!("{}/{LOG_FILENAME}.{}", self.dir, i + 1);
                let _ = sys::rename(src.as_bytes(), dst.as_bytes());
            }
            sys::rename(active.as_bytes(), first.as_bytes())?;
        }
        let old_fd = self.fd;
        if old_fd >= 0 {
            sys::close_quiet(old_fd);
            self.fd = -1;
        }
        let (new_fd, new_size) = Self::open_active(&self.dir)?;
        self.fd = new_fd;
        self.size = new_size;
        Ok(())
    }

    #[cold]
    pub fn write_record(&mut self, rec: &LogRecord) -> Result<(), Errno> {
        let line = format_log_line(rec);
        if self.fd < 0 {
            let (fd, sz) = Self::open_active(&self.dir)?;
            self.fd = fd;
            self.size = sz;
        }
        if self.size.saturating_add(line.len() as u64) >= self.max_bytes && self.size > 0 {
            self.rotate()?;
        }
        sys::write_all(self.fd, line.as_bytes())?;
        self.size = self.size.saturating_add(line.len() as u64);
        Ok(())
    }
}

const MAX_DRAIN_PER_TICK: usize = 64;

#[cold]
fn drain_socket(sock_fd: RawFd, log: &mut RotatingLog, buf: &mut [u8]) {
    for _ in 0..MAX_DRAIN_PER_TICK {
        match sys::recv(sock_fd, buf) {
            Ok(0) => {
                // Datagram sockets can deliver zero-length messages, or treat EOF/AGAIN safely.
                break;
            }
            Ok(n) => {
                for rec in parse_datagram(&buf[..n]) {
                    let _ = log.write_record(&rec);
                }
            }
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) | Err(Errno::BADF) => break,
            Err(_) => break,
        }
    }
}

/// Entrypoint for `graninit syslogd [--log-dir DIR] [--max-bytes N] [--keep K]`.
#[cold]
#[inline(never)]
pub fn run(args: &[&str]) -> i32 {
    let mut log_dir = DEFAULT_LOG_DIR;
    let mut max_bytes = DEFAULT_MAX_BYTES;
    let mut keep = DEFAULT_KEEP;

    let mut i = 0usize;
    while i < args.len() {
        match args[i] {
            "--log-dir" if i + 1 < args.len() => {
                i += 1;
                log_dir = args[i];
            }
            "--max-bytes" if i + 1 < args.len() => {
                i += 1;
                if let Some(v) = parse_u64_dec(args[i]) {
                    max_bytes = v;
                }
            }
            "--keep" if i + 1 < args.len() => {
                i += 1;
                if let Some(v) = parse_u64_dec(args[i]) {
                    keep = (v as usize).min(32);
                }
            }
            _ => {}
        }
        i += 1;
    }

    let nfds = read_env_var("LISTEN_FDS")
        .and_then(|s| parse_u64_dec(s.trim()))
        .unwrap_or(1)
        .clamp(1, 16) as i32;

    let Ok(mut log) = RotatingLog::open(log_dir, max_bytes, keep) else {
        return 1;
    };

    let mask = sys::sigbit(sys::SIGTERM) | sys::sigbit(sys::SIGINT);
    let _ = sys::sigprocmask(sys::SIG_BLOCK, mask);
    let Ok(sigfd) = sys::signalfd(mask) else {
        return 1;
    };
    let Ok(epfd) = sys::epoll_create() else {
        sys::close_quiet(sigfd);
        return 1;
    };
    let _ = sys::epoll_ctl(
        epfd,
        sys::EPOLL_CTL_ADD,
        sigfd,
        sys::EpollEvent {
            events: sys::EPOLIN,
            data: u64::MAX,
        },
    );

    let mut listen_fds = Vec::new();
    for offset in 0..nfds {
        let fd: RawFd = 3 + offset;
        if sys::fstat(fd).is_ok() {
            let _ = sys::set_nonblocking(fd, true);
            let _ = sys::epoll_ctl(
                epfd,
                sys::EPOLL_CTL_ADD,
                fd,
                sys::EpollEvent {
                    events: sys::EPOLIN,
                    data: fd as u64,
                },
            );
            listen_fds.push(fd);
        }
    }

    if listen_fds.is_empty() {
        sys::close_quiet(epfd);
        sys::close_quiet(sigfd);
        return 1;
    }

    let notify_sock = read_env_var("NOTIFY_SOCKET");
    sd_notify_ready(notify_sock.as_deref());

    let mut events = [sys::EpollEvent { events: 0, data: 0 }; 16];
    let mut buf = [0u8; 65536];
    let mut sigbuf = [0u8; 128];

    loop {
        let n = match sys::epoll_wait(epfd, &mut events, -1) {
            Ok(n) => n,
            Err(Errno::INTR) => continue,
            Err(_) => break,
        };
        let mut quit = false;
        for ev in &events[..n] {
            if ev.data == u64::MAX {
                let _ = sys::read(sigfd, &mut sigbuf);
                quit = true;
            } else {
                drain_socket(ev.data as RawFd, &mut log, &mut buf);
            }
        }
        if quit {
            for &fd in &listen_fds {
                drain_socket(fd, &mut log, &mut buf);
            }
            break;
        }
    }

    sys::close_quiet(epfd);
    sys::close_quiet(sigfd);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rfc_and_journal_records() {
        let rfc = parse_datagram(b"<30>May  1 12:00:00 host app[7]: started cleanly\n");
        assert_eq!(rfc.len(), 1);
        assert_eq!(rfc[0].priority, Some(30));
        assert!(rfc[0].message.contains("app[7]: started cleanly"));

        let j_text = b"PRIORITY=4\nSYSLOG_IDENTIFIER=kernel\nMESSAGE=usb ready\n";
        let jr = parse_datagram(j_text);
        assert_eq!(jr.len(), 1);
        assert_eq!(jr[0].priority, Some(4));
        assert_eq!(jr[0].tag.as_deref(), Some("kernel"));
        assert_eq!(jr[0].message, "usb ready");

        let mut j_bin = Vec::new();
        j_bin.extend_from_slice(b"SYSLOG_IDENTIFIER=udevd\nMESSAGE\n");
        j_bin.extend_from_slice(&(11u64).to_le_bytes());
        j_bin.extend_from_slice(b"multi\nline!\nPRIORITY=6\n");
        let jb = parse_datagram(&j_bin);
        assert_eq!(jb.len(), 1);
        assert_eq!(jb[0].priority, Some(6));
        assert_eq!(jb[0].tag.as_deref(), Some("udevd"));
        assert_eq!(jb[0].message, "multi\nline!");
    }

    #[test]
    fn rotating_log_rolls_files_when_full() {
        let tree = crate::paths::tests::Tree::new("syslog-rot");
        let log_dir = format!("{}/var/log/graninit", tree.root);
        let mut rl = RotatingLog::open(&log_dir, 1024, 2).unwrap();
        let long_msg = "x".repeat(450);
        for _ in 0..5 {
            rl.write_record(&LogRecord {
                priority: Some(30),
                tag: Some(String::from("tag")),
                message: long_msg.clone(),
            })
            .unwrap();
        }
        let rot1 = format!("{log_dir}/syslog.log.1");
        assert!(sys::stat(rot1.as_bytes()).is_ok());

        // H16: simulate failed reopen leaving fd = -1 and verify subsequent write recovers.
        sys::close_quiet(rl.fd);
        rl.fd = -1;
        rl.write_record(&LogRecord {
            priority: Some(6),
            tag: Some(String::from("tag\r\ninj")),
            message: String::from("héllo\nworld"),
        })
        .unwrap();
        let active = std::fs::read_to_string(format!("{log_dir}/syslog.log")).unwrap();
        assert!(active.contains("<6> tag  inj: héllo world\n"), "{active}");
    }
}
