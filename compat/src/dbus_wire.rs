//! Pure-Rust D-Bus binary wire protocol (`EXTERNAL` SASL + `UNIX_FDS` SCM_RIGHTS).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use graninit::sys::{self, Errno, RawFd, SockAddrUn};

pub const MSG_METHOD_CALL: u8 = 1;
pub const MSG_METHOD_RETURN: u8 = 2;
pub const MSG_ERROR: u8 = 3;
pub const MSG_SIGNAL: u8 = 4;

pub const HDR_PATH: u8 = 1;
pub const HDR_INTERFACE: u8 = 2;
pub const HDR_MEMBER: u8 = 3;
pub const HDR_ERROR_NAME: u8 = 4;
pub const HDR_REPLY_SERIAL: u8 = 5;
pub const HDR_DESTINATION: u8 = 6;
pub const HDR_SENDER: u8 = 7;
pub const HDR_SIGNATURE: u8 = 8;
pub const HDR_UNIX_FDS: u8 = 9;

pub const NAME_FLAG_REPLACE_EXISTING: u32 = 0x2;

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub msg_type: u8,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub signature: String,
    pub body: Vec<u8>,
    pub fds: Vec<RawFd>,
}

pub struct Encoder {
    pub buf: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn align(&mut self, n: usize) {
        let rem = self.buf.len() % n;
        if rem != 0 {
            self.buf.resize(self.buf.len() + (n - rem), 0);
        }
    }

    pub fn push_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn push_bool(&mut self, v: bool) {
        self.push_u32(if v { 1 } else { 0 });
    }

    pub fn push_u32(&mut self, v: u32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn push_u64(&mut self, v: u64) {
        self.align(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn push_str(&mut self, s: &str) {
        self.push_u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    pub fn push_sig(&mut self, s: &str) {
        self.buf.push(s.len() as u8);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    pub fn push_variant_str(&mut self, s: &str) {
        self.push_sig("s");
        self.push_str(s);
    }

    pub fn push_variant_u32(&mut self, v: u32) {
        self.push_sig("u");
        self.push_u32(v);
    }

    pub fn push_variant_bool(&mut self, v: bool) {
        self.push_sig("b");
        self.push_bool(v);
    }

    pub fn push_variant_obj(&mut self, p: &str) {
        self.push_sig("o");
        self.push_str(p);
    }

    pub fn push_variant_struct_so(&mut self, a: &str, b: &str) {
        self.push_sig("(so)");
        self.push_struct(|e| {
            e.push_str(a);
            e.push_str(b);
        });
    }

    pub fn push_variant_struct_uo(&mut self, a: u32, b: &str) {
        self.push_sig("(uo)");
        self.push_struct(|e| {
            e.push_u32(a);
            e.push_str(b);
        });
    }

    pub fn push_variant_str_array(&mut self, items: &[&str]) {
        self.push_sig("as");
        self.push_str_array(items);
    }

    pub fn push_struct(&mut self, f: impl FnOnce(&mut Self)) {
        self.align(8);
        f(self);
    }

    pub fn push_array(&mut self, elem_align: usize, f: impl FnOnce(&mut Self)) {
        self.align(4);
        let len_pos = self.buf.len();
        self.push_u32(0);
        self.align(elem_align);
        let start = self.buf.len();
        f(self);
        let bytes = (self.buf.len() - start) as u32;
        self.buf[len_pos..len_pos + 4].copy_from_slice(&bytes.to_le_bytes());
    }

    pub fn push_dict_entry(&mut self, key: &str, f: impl FnOnce(&mut Self)) {
        self.align(8);
        self.push_str(key);
        f(self);
    }

    pub fn push_str_array(&mut self, items: &[&str]) {
        self.align(4);
        let len_pos = self.buf.len();
        self.push_u32(0);
        let start = self.buf.len();
        for s in items {
            self.push_str(s);
        }
        let bytes = (self.buf.len() - start) as u32;
        self.buf[len_pos..len_pos + 4].copy_from_slice(&bytes.to_le_bytes());
    }
}

pub struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
    le: bool,
}

impl<'a> Decoder<'a> {
    pub fn new(buf: &'a [u8], le: bool) -> Self {
        Self { buf, pos: 0, le }
    }

    pub fn align(&mut self, n: usize) -> Option<()> {
        let rem = self.pos % n;
        if rem != 0 {
            self.pos = self.pos.checked_add(n - rem)?;
        }
        (self.pos <= self.buf.len()).then_some(())
    }

    pub fn u8(&mut self) -> Option<u8> {
        let b = *self.buf.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.align(4)?;
        let s: [u8; 4] = self.buf.get(self.pos..self.pos + 4)?.try_into().ok()?;
        self.pos += 4;
        Some(if self.le { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) })
    }

    pub fn bool(&mut self) -> Option<bool> {
        Some(self.u32()? != 0)
    }

    pub fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let s = core::str::from_utf8(self.buf.get(self.pos..end)?).ok()?.to_string();
        if *self.buf.get(end)? != 0 {
            return None;
        }
        self.pos = end + 1;
        Some(s)
    }

    pub fn sig(&mut self) -> Option<String> {
        let len = self.u8()? as usize;
        let end = self.pos.checked_add(len)?;
        let s = core::str::from_utf8(self.buf.get(self.pos..end)?).ok()?.to_string();
        if *self.buf.get(end)? != 0 {
            return None;
        }
        self.pos = end + 1;
        Some(s)
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn set_pos(&mut self, p: usize) {
        self.pos = p.min(self.buf.len());
    }

    pub fn u16(&mut self) -> Option<u16> {
        self.align(2)?;
        let s: [u8; 2] = self.buf.get(self.pos..self.pos + 2)?.try_into().ok()?;
        self.pos += 2;
        Some(if self.le { u16::from_le_bytes(s) } else { u16::from_be_bytes(s) })
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.align(8)?;
        let s: [u8; 8] = self.buf.get(self.pos..self.pos + 8)?.try_into().ok()?;
        self.pos += 8;
        Some(if self.le { u64::from_le_bytes(s) } else { u64::from_be_bytes(s) })
    }

    /// Skips a single complete D-Bus value described by `sig`.
    pub fn skip_value(&mut self, sig: &str) -> Option<()> {
        let b = sig.as_bytes();
        let first = *b.first()?;
        match first {
            b'y' => { self.u8()?; }
            b'n' | b'q' => { self.u16()?; }
            b'b' | b'i' | b'u' | b'h' => { self.u32()?; }
            b'x' | b't' | b'd' => { self.u64()?; }
            b's' | b'o' => { self.str()?; }
            b'g' => { self.sig()?; }
            b'v' => {
                let inner = self.sig()?;
                self.skip_value(&inner)?;
            }
            b'a' => {
                let elem = *b.get(1)?;
                let elem_align = match elem {
                    b'(' | b'{' | b'x' | b't' | b'd' => 8,
                    b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => 4,
                    b'n' | b'q' => 2,
                    _ => 1,
                };
                let byte_len = self.u32()? as usize;
                self.align(elem_align)?;
                let end = self.pos.checked_add(byte_len)?;
                if end > self.buf.len() {
                    return None;
                }
                self.pos = end;
            }
            b'(' | b'{' => {
                self.align(8)?;
                let mut rest = &sig[1..sig.len().saturating_sub(1)];
                while !rest.is_empty() {
                    let len = single_type_len(rest)?;
                    self.skip_value(&rest[..len])?;
                    rest = &rest[len..];
                }
            }
            _ => return None,
        }
        Some(())
    }

    pub fn str_array(&mut self) -> Option<Vec<String>> {
        let byte_len = self.u32()? as usize;
        let end = self.pos.checked_add(byte_len)?;
        if end > self.buf.len() {
            return None;
        }
        let mut out = Vec::new();
        while self.pos < end {
            out.push(self.str()?);
        }
        Some(out)
    }
}

fn single_type_len(sig: &str) -> Option<usize> {
    let b = sig.as_bytes();
    let first = *b.first()?;
    match first {
        b'a' => Some(1 + single_type_len(&sig[1..])?),
        b'(' | b'{' => {
            let close = if first == b'(' { b')' } else { b'}' };
            let mut depth = 0usize;
            for (i, &c) in b.iter().enumerate() {
                if c == first { depth += 1; }
                else if c == close {
                    depth -= 1;
                    if depth == 0 { return Some(i + 1); }
                }
            }
            None
        }
        _ => Some(1),
    }
}

pub fn encode_message(msg: &Message) -> Vec<u8> {
    let mut hdrs = Encoder::new();
    let push_hdr_str = |e: &mut Encoder, code: u8, sig: &str, val: &str| {
        e.align(8);
        e.push_u8(code);
        e.push_sig(sig);
        e.push_str(val);
    };
    if let Some(p) = &msg.path { push_hdr_str(&mut hdrs, HDR_PATH, "o", p); }
    if let Some(i) = &msg.interface { push_hdr_str(&mut hdrs, HDR_INTERFACE, "s", i); }
    if let Some(m) = &msg.member { push_hdr_str(&mut hdrs, HDR_MEMBER, "s", m); }
    if let Some(e) = &msg.error_name { push_hdr_str(&mut hdrs, HDR_ERROR_NAME, "s", e); }
    if let Some(r) = msg.reply_serial {
        hdrs.align(8);
        hdrs.push_u8(HDR_REPLY_SERIAL);
        hdrs.push_sig("u");
        hdrs.push_u32(r);
    }
    if let Some(d) = &msg.destination { push_hdr_str(&mut hdrs, HDR_DESTINATION, "s", d); }
    if !msg.signature.is_empty() {
        hdrs.align(8);
        hdrs.push_u8(HDR_SIGNATURE);
        hdrs.push_sig("g");
        hdrs.push_sig(&msg.signature);
    }
    if !msg.fds.is_empty() {
        hdrs.align(8);
        hdrs.push_u8(HDR_UNIX_FDS);
        hdrs.push_sig("u");
        hdrs.push_u32(msg.fds.len() as u32);
    }

    let mut out = Encoder::new();
    out.push_u8(b'l');
    out.push_u8(msg.msg_type);
    out.push_u8(msg.flags);
    out.push_u8(1); // protocol version
    out.push_u32(msg.body.len() as u32);
    out.push_u32(msg.serial);
    out.push_u32(hdrs.buf.len() as u32);
    out.buf.extend_from_slice(&hdrs.buf);
    out.align(8);
    out.buf.extend_from_slice(&msg.body);
    out.buf
}

pub fn decode_message(buf: &[u8], fds: &mut Vec<RawFd>) -> Option<(Message, usize)> {
    if buf.len() < 16 {
        return None;
    }
    let le = match buf[0] {
        b'l' => true,
        b'B' => false,
        _ => return None,
    };
    let mut d = Decoder::new(buf, le);
    let _endian = d.u8()?;
    let msg_type = d.u8()?;
    let flags = d.u8()?;
    let _ver = d.u8()?;
    let body_len = d.u32()? as usize;
    let serial = d.u32()?;
    let hdr_len = d.u32()? as usize;
    if body_len > 4 * 1024 * 1024 || hdr_len > 256 * 1024 {
        return None;
    }
    let hdr_end = 16usize.checked_add(hdr_len)?;
    let body_start = (hdr_end + 7) & !7;
    let total = body_start.checked_add(body_len)?;
    if buf.len() < total {
        return None;
    }

    let mut msg = Message { msg_type, flags, serial, ..Default::default() };
    let mut unix_fds = 0usize;
    while d.pos < hdr_end {
        d.align(8)?;
        if d.pos >= hdr_end { break; }
        let code = d.u8()?;
        let sig = d.sig()?;
        match (code, sig.as_str()) {
            (HDR_PATH, "o") => msg.path = Some(d.str()?),
            (HDR_INTERFACE, "s") => msg.interface = Some(d.str()?),
            (HDR_MEMBER, "s") => msg.member = Some(d.str()?),
            (HDR_ERROR_NAME, "s") => msg.error_name = Some(d.str()?),
            (HDR_REPLY_SERIAL, "u") => msg.reply_serial = Some(d.u32()?),
            (HDR_DESTINATION, "s") => msg.destination = Some(d.str()?),
            (HDR_SENDER, "s") => msg.sender = Some(d.str()?),
            (HDR_SIGNATURE, "g") => msg.signature = d.sig()?,
            (HDR_UNIX_FDS, "u") => unix_fds = d.u32()? as usize,
            (_, "s" | "o") => { let _ = d.str()?; }
            (_, "u" | "i" | "b") => { let _ = d.u32()?; }
            (_, "g") => { let _ = d.sig()?; }
            _ => return None,
        }
    }
    msg.body = buf[body_start..total].to_vec();
    let take = unix_fds.min(fds.len());
    msg.fds = fds.drain(..take).collect();
    Some((msg, total))
}

pub struct BusConn {
    pub fd: RawFd,
    next_serial: u32,
    rx: Vec<u8>,
    rx_fds: Vec<RawFd>,
}

impl BusConn {
    pub fn connect(path: &str) -> Result<Self, Errno> {
        let sock_path = path.strip_prefix("unix:path=").unwrap_or(path);
        let fd = sys::socket_raw(sys::AF_UNIX, sys::SOCK_STREAM)?;
        let sa = SockAddrUn::new(sock_path.as_bytes())?;
        if let Err(e) = sys::connect(fd, &sa) {
            sys::close_quiet(fd);
            return Err(e);
        }
        // SASL EXTERNAL auth + UNIX_FD negotiation
        let uid = sys::geteuid();
        let uid_str = format!("{uid}");
        let mut hex = String::with_capacity(uid_str.len() * 2);
        for b in uid_str.bytes() {
            hex.push_str(&format!("{b:02x}"));
        }
        let auth = format!("\0AUTH EXTERNAL {hex}\r\n");
        sys::write_all(fd, auth.as_bytes())?;
        let mut line = [0u8; 256];
        let n = sys::read(fd, &mut line)?;
        if !line[..n].starts_with(b"OK ") {
            sys::close_quiet(fd);
            return Err(Errno::ACCES);
        }
        let _ = sys::write_all(fd, b"NEGOTIATE_UNIX_FD\r\n");
        let _ = sys::read(fd, &mut line);
        sys::write_all(fd, b"BEGIN\r\n")?;

        let mut conn = Self { fd, next_serial: 1, rx: Vec::new(), rx_fds: Vec::new() };
        conn.hello()?;
        Ok(conn)
    }

    pub fn next_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        s
    }

    pub fn send(&mut self, msg: &mut Message) -> Result<(), Errno> {
        if msg.serial == 0 {
            msg.serial = self.next_serial();
        }
        let wire = encode_message(msg);
        let mut off = 0;
        let mut first = true;
        while off < wire.len() {
            let fds = if first { &msg.fds[..] } else { &[] };
            let n = sys::sendmsg_fds(self.fd, &wire[off..], fds)?;
            if n == 0 {
                return Err(Errno::PIPE);
            }
            off += n;
            first = false;
        }
        Ok(())
    }

    pub fn pop_buffered(&mut self) -> Option<Message> {
        let (msg, consumed) = decode_message(&self.rx, &mut self.rx_fds)?;
        self.rx.drain(..consumed);
        Some(msg)
    }

    pub fn recv_one(&mut self) -> Result<Option<Message>, Errno> {
        if let Some(msg) = self.pop_buffered() {
            return Ok(Some(msg));
        }
        let mut tmp = [0u8; 8192];
        let n = sys::recvmsg_fds(self.fd, &mut tmp, &mut self.rx_fds)?;
        if n == 0 {
            return Err(Errno::PIPE);
        }
        self.rx.extend_from_slice(&tmp[..n]);
        Ok(self.pop_buffered())
    }

    fn hello(&mut self) -> Result<(), Errno> {
        let mut msg = Message {
            msg_type: MSG_METHOD_CALL,
            path: Some("/org/freedesktop/DBus".into()),
            interface: Some("org.freedesktop.DBus".into()),
            member: Some("Hello".into()),
            destination: Some("org.freedesktop.DBus".into()),
            ..Default::default()
        };
        self.send(&mut msg)
    }

    pub fn request_name(&mut self, name: &str) -> Result<(), Errno> {
        let mut enc = Encoder::new();
        enc.push_str(name);
        enc.push_u32(NAME_FLAG_REPLACE_EXISTING);
        let mut msg = Message {
            msg_type: MSG_METHOD_CALL,
            path: Some("/org/freedesktop/DBus".into()),
            interface: Some("org.freedesktop.DBus".into()),
            member: Some("RequestName".into()),
            destination: Some("org.freedesktop.DBus".into()),
            signature: "su".into(),
            body: enc.buf,
            ..Default::default()
        };
        self.send(&mut msg)
    }

    pub fn add_match(&mut self, rule: &str) -> Result<(), Errno> {
        let mut enc = Encoder::new();
        enc.push_str(rule);
        let mut msg = Message {
            msg_type: MSG_METHOD_CALL,
            path: Some("/org/freedesktop/DBus".into()),
            interface: Some("org.freedesktop.DBus".into()),
            member: Some("AddMatch".into()),
            destination: Some("org.freedesktop.DBus".into()),
            signature: "s".into(),
            body: enc.buf,
            ..Default::default()
        };
        self.send(&mut msg)
    }

    pub fn emit_signal(&mut self, path: &str, iface: &str, member: &str, sig: &str, body: Vec<u8>, fds: Vec<RawFd>) -> Result<(), Errno> {
        let mut msg = Message {
            msg_type: MSG_SIGNAL,
            path: Some(path.into()),
            interface: Some(iface.into()),
            member: Some(member.into()),
            signature: sig.into(),
            body,
            fds,
            ..Default::default()
        };
        self.send(&mut msg)
    }

    pub fn update_activation_env(&mut self, vars: &[(String, String)]) -> Result<(), Errno> {
        let mut enc = Encoder::new();
        enc.push_array(8, |e| {
            for (k, v) in vars {
                e.push_dict_entry(k, |e2| e2.push_str(v));
            }
        });
        let mut msg = Message {
            msg_type: MSG_METHOD_CALL,
            path: Some("/org/freedesktop/DBus".into()),
            interface: Some("org.freedesktop.DBus".into()),
            member: Some("UpdateActivationEnvironment".into()),
            destination: Some("org.freedesktop.DBus".into()),
            signature: "a{ss}".into(),
            body: enc.buf,
            ..Default::default()
        };
        self.send(&mut msg)
    }
}

impl Drop for BusConn {
    fn drop(&mut self) {
        sys::close_quiet(self.fd);
        for &f in &self.rx_fds {
            sys::close_quiet(f);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_method_call() {
        let mut enc = Encoder::new();
        enc.push_str("dbus.service");
        enc.push_str("replace");
        let msg = Message {
            msg_type: MSG_METHOD_CALL,
            serial: 7,
            path: Some("/org/freedesktop/systemd1".into()),
            interface: Some("org.freedesktop.systemd1.Manager".into()),
            member: Some("StartUnit".into()),
            destination: Some("org.freedesktop.systemd1".into()),
            signature: "ss".into(),
            body: enc.buf,
            ..Default::default()
        };
        let wire = encode_message(&msg);
        let mut fds = Vec::new();
        let (dec, consumed) = decode_message(&wire, &mut fds).unwrap();
        assert_eq!(consumed, wire.len());
        assert_eq!(dec.serial, 7);
        assert_eq!(dec.member.as_deref(), Some("StartUnit"));
        let mut bd = Decoder::new(&dec.body, true);
        assert_eq!(bd.str().as_deref(), Some("dbus.service"));
        assert_eq!(bd.str().as_deref(), Some("replace"));
    }
}
