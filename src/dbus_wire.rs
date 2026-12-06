//! Pure `#![no_std]` D-Bus 1.0 binary wire codec and `AF_UNIX` SASL `EXTERNAL` transport.
//!
//! Strictly lives in `.text.cold`: used only by cold tools (`graninit dbus-bridge`)
//! and never touched by PID 1.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::sys::{self, Errno, RawFd};

/// Maximum accepted D-Bus message size (4 MiB).
pub const MAX_MSG_LEN: usize = 4 * 1024 * 1024;
/// Hard D-Bus wire frame skip cap (128 MiB D-Bus specification limit).
const MAX_SKIP_FRAME: usize = 128 * 1024 * 1024;
/// Maximum queued inbound `SCM_RIGHTS` file descriptors per `BusConn`.
const MAX_RX_FDS: usize = 64;
const MAX_NESTING: usize = 32;

/// `org.freedesktop.DBus.RequestName` flags and reply codes.
pub const NAME_FLAG_ALLOW_REPLACEMENT: u32 = 1;
pub const NAME_FLAG_REPLACE_EXISTING: u32 = 2;
pub const NAME_FLAG_DO_NOT_QUEUE: u32 = 4;

pub const REQUEST_NAME_REPLY_PRIMARY_OWNER: u32 = 1;
pub const REQUEST_NAME_REPLY_IN_QUEUE: u32 = 2;
pub const REQUEST_NAME_REPLY_EXISTS: u32 = 3;
pub const REQUEST_NAME_REPLY_ALREADY_OWNER: u32 = 4;

/// Header flag bits (D-Bus specification).
pub const FLAG_NO_REPLY_EXPECTED: u8 = 0x1;
pub const FLAG_NO_AUTO_START: u8 = 0x2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endian {
    Little,
    Big,
}

impl Endian {
    #[cold]
    pub const fn to_byte(self) -> u8 {
        match self {
            Endian::Little => b'l',
            Endian::Big => b'B',
        }
    }

    #[cold]
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            b'l' => Some(Endian::Little),
            b'B' => Some(Endian::Big),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MsgType {
    Invalid = 0,
    MethodCall = 1,
    MethodReturn = 2,
    Error = 3,
    Signal = 4,
}

impl MsgType {
    #[cold]
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(MsgType::MethodCall),
            2 => Some(MsgType::MethodReturn),
            3 => Some(MsgType::Error),
            4 => Some(MsgType::Signal),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HeaderField {
    Path = 1,
    Interface = 2,
    Member = 3,
    ErrorName = 4,
    ReplySerial = 5,
    Destination = 6,
    Sender = 7,
    Signature = 8,
    UnixFds = 9,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireErr {
    Incomplete,
    InvalidEndian,
    InvalidType,
    InvalidVersion,
    InvalidHeader,
    InvalidUtf8,
    InvalidBool,
    InvalidSignature,
    InvalidAlignment,
    LengthOverflow,
    TooManyFds,
    OversizedDropped,
    TooDeep,
    Truncated,
    MissingNul,
    ZeroSerial,
    AuthFailed,
    Sys(Errno),
}

impl fmt::Display for WireErr {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireErr::Incomplete => f.write_str("incomplete message"),
            WireErr::InvalidEndian => f.write_str("invalid endian byte"),
            WireErr::InvalidType => f.write_str("invalid message type"),
            WireErr::InvalidVersion => f.write_str("unsupported dbus version"),
            WireErr::InvalidHeader => f.write_str("invalid header field"),
            WireErr::InvalidUtf8 => f.write_str("invalid utf-8"),
            WireErr::InvalidBool => f.write_str("invalid boolean value"),
            WireErr::InvalidSignature => f.write_str("invalid signature"),
            WireErr::InvalidAlignment => f.write_str("invalid alignment"),
            WireErr::LengthOverflow => f.write_str("length exceeds maximum"),
            WireErr::TooManyFds => f.write_str("too many attached file descriptors"),
            WireErr::OversizedDropped => f.write_str("oversized message skipped"),
            WireErr::TooDeep => f.write_str("signature nesting too deep"),
            WireErr::Truncated => f.write_str("truncated payload"),
            WireErr::MissingNul => f.write_str("missing nul terminator"),
            WireErr::ZeroSerial => f.write_str("serial must be non-zero"),
            WireErr::AuthFailed => f.write_str("sasl authentication failed"),
            WireErr::Sys(e) => write!(f, "errno {}", e.0),
        }
    }
}

/// Complete decoded or outbound D-Bus 1.0 message.
#[derive(Clone, Debug)]
pub struct Message {
    pub endian: Endian,
    pub msg_type: MsgType,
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
    pub unix_fds: u32,
    pub body: Vec<u8>,
}

impl Message {
    #[cold]
    pub fn method_call(dest: &str, path: &str, iface: &str, member: &str) -> Self {
        Self {
            endian: Endian::Little,
            msg_type: MsgType::MethodCall,
            flags: 0,
            serial: 0,
            path: Some(String::from(path)),
            interface: Some(String::from(iface)),
            member: Some(String::from(member)),
            error_name: None,
            reply_serial: None,
            destination: if dest.is_empty() {
                None
            } else {
                Some(String::from(dest))
            },
            sender: None,
            signature: String::new(),
            unix_fds: 0,
            body: Vec::new(),
        }
    }

    #[cold]
    pub fn method_return(call: &Self) -> Self {
        Self {
            endian: Endian::Little,
            msg_type: MsgType::MethodReturn,
            flags: FLAG_NO_REPLY_EXPECTED,
            serial: 0,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            reply_serial: Some(call.serial),
            destination: call.sender.clone(),
            sender: None,
            signature: String::new(),
            unix_fds: 0,
            body: Vec::new(),
        }
    }

    #[cold]
    pub fn error_reply(call: &Self, error_name: &str, message: &str) -> Self {
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str(message);
        Self {
            endian: Endian::Little,
            msg_type: MsgType::Error,
            flags: FLAG_NO_REPLY_EXPECTED,
            serial: 0,
            path: None,
            interface: None,
            member: None,
            error_name: Some(String::from(error_name)),
            reply_serial: Some(call.serial),
            destination: call.sender.clone(),
            sender: None,
            signature: String::from("s"),
            unix_fds: 0,
            body: enc.into_vec(),
        }
    }

    #[cold]
    pub fn signal(path: &str, iface: &str, member: &str) -> Self {
        Self {
            endian: Endian::Little,
            msg_type: MsgType::Signal,
            flags: FLAG_NO_REPLY_EXPECTED,
            serial: 0,
            path: Some(String::from(path)),
            interface: Some(String::from(iface)),
            member: Some(String::from(member)),
            error_name: None,
            reply_serial: None,
            destination: None,
            sender: None,
            signature: String::new(),
            unix_fds: 0,
            body: Vec::new(),
        }
    }

    #[cold]
    pub fn decoder(&self) -> Decoder<'_> {
        Decoder::new(self.endian, &self.body)
    }
}

/// D-Bus binary serializer supporting Little and Big endianness.
pub struct Encoder {
    endian: Endian,
    buf: Vec<u8>,
}

impl Encoder {
    #[cold]
    pub fn new(endian: Endian) -> Self {
        Self {
            endian,
            buf: Vec::new(),
        }
    }

    #[cold]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    #[cold]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    #[cold]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[cold]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[cold]
    pub fn pad(&mut self, align: usize) {
        if align <= 1 {
            return;
        }
        let rem = self.buf.len() % align;
        if rem != 0 {
            let need = align - rem;
            self.buf.resize(self.buf.len() + need, 0);
        }
    }

    #[cold]
    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    #[cold]
    pub fn write_u16(&mut self, v: u16) {
        self.pad(2);
        let b = match self.endian {
            Endian::Little => v.to_le_bytes(),
            Endian::Big => v.to_be_bytes(),
        };
        self.buf.extend_from_slice(&b);
    }

    #[cold]
    pub fn write_i16(&mut self, v: i16) {
        self.write_u16(v as u16);
    }

    #[cold]
    pub fn write_u32(&mut self, v: u32) {
        self.pad(4);
        let b = match self.endian {
            Endian::Little => v.to_le_bytes(),
            Endian::Big => v.to_be_bytes(),
        };
        self.buf.extend_from_slice(&b);
    }

    #[cold]
    pub fn write_i32(&mut self, v: i32) {
        self.write_u32(v as u32);
    }

    #[cold]
    pub fn write_bool(&mut self, v: bool) {
        self.write_u32(u32::from(v));
    }

    #[cold]
    pub fn write_u64(&mut self, v: u64) {
        self.pad(8);
        let b = match self.endian {
            Endian::Little => v.to_le_bytes(),
            Endian::Big => v.to_be_bytes(),
        };
        self.buf.extend_from_slice(&b);
    }

    #[cold]
    pub fn write_i64(&mut self, v: i64) {
        self.write_u64(v as u64);
    }

    #[cold]
    pub fn write_str(&mut self, s: &str) {
        let len = s.len().min(u32::MAX as usize) as u32;
        self.write_u32(len);
        self.buf.extend_from_slice(&s.as_bytes()[..len as usize]);
        self.buf.push(0);
    }

    #[cold]
    pub fn write_object_path(&mut self, s: &str) {
        self.write_str(s);
    }

    #[cold]
    pub fn write_signature(&mut self, sig: &str) {
        let len = sig.len().min(255) as u8;
        self.write_u8(len);
        self.buf.extend_from_slice(&sig.as_bytes()[..len as usize]);
        self.buf.push(0);
    }

    /// Writes a D-Bus array with element alignment `elem_align` (1, 2, 4, or 8).
    #[cold]
    pub fn write_array<F>(&mut self, elem_align: usize, f: F)
    where
        F: FnOnce(&mut Self),
    {
        self.pad(4);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&[0u8; 4]);
        self.pad(elem_align);
        let start = self.buf.len();
        f(self);
        let byte_len = (self.buf.len() - start) as u32;
        let b = match self.endian {
            Endian::Little => byte_len.to_le_bytes(),
            Endian::Big => byte_len.to_be_bytes(),
        };
        if let Some(dst) = self.buf.get_mut(len_pos..len_pos + 4) {
            dst.copy_from_slice(&b);
        }
    }

    #[cold]
    pub fn write_struct<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Self),
    {
        self.pad(8);
        f(self);
    }

    #[cold]
    pub fn write_variant_str(&mut self, s: &str) {
        self.write_signature("s");
        self.write_str(s);
    }

    #[cold]
    pub fn write_variant_object_path(&mut self, s: &str) {
        self.write_signature("o");
        self.write_object_path(s);
    }

    #[cold]
    pub fn write_variant_signature(&mut self, s: &str) {
        self.write_signature("g");
        self.write_signature(s);
    }

    #[cold]
    pub fn write_variant_u32(&mut self, v: u32) {
        self.write_signature("u");
        self.write_u32(v);
    }

    #[cold]
    pub fn write_variant_u64(&mut self, v: u64) {
        self.write_signature("t");
        self.write_u64(v);
    }

    #[cold]
    pub fn write_variant_bool(&mut self, v: bool) {
        self.write_signature("b");
        self.write_bool(v);
    }

    #[cold]
    pub fn write_variant_str_array(&mut self, items: &[&str]) {
        self.write_signature("as");
        self.write_array(4, |e| {
            for &s in items {
                e.write_str(s);
            }
        });
    }

    #[cold]
    pub fn write_fd(&mut self, idx: u32) {
        self.write_u32(idx);
    }

    #[cold]
    pub fn write_variant(&mut self, sig: &str, f: impl FnOnce(&mut Self)) {
        self.write_signature(sig);
        f(self);
    }

    #[cold]
    pub fn write_variant_i32(&mut self, v: i32) {
        self.write_signature("i");
        self.write_i32(v);
    }

    #[cold]
    pub fn write_dict_entry<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Self),
    {
        self.pad(8);
        f(self);
    }

    #[cold]
    fn write_header_field(&mut self, code: HeaderField, f: impl FnOnce(&mut Self)) {
        self.write_struct(|e| {
            e.write_u8(code as u8);
            f(e);
        });
    }
}

/// Bounds-checked D-Bus binary decoder supporting Little and Big endianness.
pub struct Decoder<'a> {
    endian: Endian,
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    #[cold]
    pub fn new(endian: Endian, buf: &'a [u8]) -> Self {
        Self {
            endian,
            buf,
            pos: 0,
        }
    }

    #[cold]
    pub fn pos(&self) -> usize {
        self.pos
    }

    #[cold]
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[cold]
    pub fn align(&mut self, align: usize) -> Result<(), WireErr> {
        if align <= 1 {
            return Ok(());
        }
        let rem = self.pos % align;
        if rem != 0 {
            let need = align - rem;
            let end = self.pos.checked_add(need).ok_or(WireErr::LengthOverflow)?;
            if end > self.buf.len() {
                return Err(WireErr::Truncated);
            }
            self.pos = end;
        }
        Ok(())
    }

    #[cold]
    fn take(&mut self, n: usize) -> Result<&'a [u8], WireErr> {
        let end = self.pos.checked_add(n).ok_or(WireErr::LengthOverflow)?;
        let s = self.buf.get(self.pos..end).ok_or(WireErr::Truncated)?;
        self.pos = end;
        Ok(s)
    }

    #[cold]
    pub fn read_u8(&mut self) -> Result<u8, WireErr> {
        let s = self.take(1)?;
        Ok(s[0])
    }

    #[cold]
    pub fn read_u16(&mut self) -> Result<u16, WireErr> {
        self.align(2)?;
        let s = self.take(2)?;
        let b = [s[0], s[1]];
        Ok(match self.endian {
            Endian::Little => u16::from_le_bytes(b),
            Endian::Big => u16::from_be_bytes(b),
        })
    }

    #[cold]
    pub fn read_i16(&mut self) -> Result<i16, WireErr> {
        Ok(self.read_u16()? as i16)
    }

    #[cold]
    pub fn read_u32(&mut self) -> Result<u32, WireErr> {
        self.align(4)?;
        let s = self.take(4)?;
        let b = [s[0], s[1], s[2], s[3]];
        Ok(match self.endian {
            Endian::Little => u32::from_le_bytes(b),
            Endian::Big => u32::from_be_bytes(b),
        })
    }

    #[cold]
    pub fn read_i32(&mut self) -> Result<i32, WireErr> {
        Ok(self.read_u32()? as i32)
    }

    #[cold]
    pub fn read_bool(&mut self) -> Result<bool, WireErr> {
        match self.read_u32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(WireErr::InvalidBool),
        }
    }

    #[cold]
    pub fn read_u64(&mut self) -> Result<u64, WireErr> {
        self.align(8)?;
        let s = self.take(8)?;
        let b = [s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]];
        Ok(match self.endian {
            Endian::Little => u64::from_le_bytes(b),
            Endian::Big => u64::from_be_bytes(b),
        })
    }

    #[cold]
    pub fn read_i64(&mut self) -> Result<i64, WireErr> {
        Ok(self.read_u64()? as i64)
    }

    #[cold]
    pub fn read_fd(&mut self) -> Result<u32, WireErr> {
        self.read_u32()
    }

    #[cold]
    pub fn read_struct_align(&mut self) -> Result<(), WireErr> {
        self.align(8)
    }

    #[cold]
    pub fn read_str(&mut self) -> Result<&'a str, WireErr> {
        let len = self.read_u32()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        if nul != 0 {
            return Err(WireErr::MissingNul);
        }
        core::str::from_utf8(bytes).map_err(|_| WireErr::InvalidUtf8)
    }

    #[cold]
    pub fn read_object_path(&mut self) -> Result<&'a str, WireErr> {
        self.read_str()
    }

    #[cold]
    pub fn read_signature(&mut self) -> Result<&'a str, WireErr> {
        let len = self.read_u8()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        if nul != 0 {
            return Err(WireErr::MissingNul);
        }
        core::str::from_utf8(bytes).map_err(|_| WireErr::InvalidUtf8)
    }

    /// Reads an array's raw slice (aligned to `elem_align`) and returns a sub-decoder scoped to its bytes.
    #[cold]
    pub fn read_array(&mut self, elem_align: usize) -> Result<Decoder<'a>, WireErr> {
        let len = self.read_u32()? as usize;
        self.align(elem_align)?;
        let bytes = self.take(len)?;
        Ok(Decoder::new(self.endian, bytes))
    }

    /// Reads a string array (`as`) into newly owned strings.
    #[cold]
    pub fn read_str_array(&mut self) -> Result<Vec<String>, WireErr> {
        let mut sub = self.read_array(4)?;
        let mut out = Vec::new();
        while sub.remaining() > 0 {
            out.push(String::from(sub.read_str()?));
        }
        Ok(out)
    }

    /// Skips a single complete D-Bus type parsed from `sig`, returning the remaining signature bytes.
    #[cold]
    pub fn skip_type<'s>(&mut self, sig: &'s [u8], depth: usize) -> Result<&'s [u8], WireErr> {
        if depth > MAX_NESTING {
            return Err(WireErr::TooDeep);
        }
        let (&first, rest) = sig.split_first().ok_or(WireErr::InvalidSignature)?;
        match first {
            b'y' => {
                let _ = self.read_u8()?;
                Ok(rest)
            }
            b'b' => {
                let _ = self.read_bool()?;
                Ok(rest)
            }
            b'n' | b'q' => {
                let _ = self.read_u16()?;
                Ok(rest)
            }
            b'i' | b'u' | b'h' => {
                let _ = self.read_u32()?;
                Ok(rest)
            }
            b'x' | b't' | b'd' => {
                let _ = self.read_u64()?;
                Ok(rest)
            }
            b's' | b'o' => {
                let _ = self.read_str()?;
                Ok(rest)
            }
            b'g' => {
                let _ = self.read_signature()?;
                Ok(rest)
            }
            b'v' => {
                let inner_sig = self.read_signature()?;
                let left = self.skip_type(inner_sig.as_bytes(), depth + 1)?;
                if !left.is_empty() {
                    return Err(WireErr::InvalidSignature);
                }
                Ok(rest)
            }
            b'a' => {
                let elem_align = type_alignment(rest)?;
                let elem_sig = slice_single_type(rest, depth + 1)?;
                let mut sub = self.read_array(elem_align)?;
                while sub.remaining() > 0 {
                    let tail = sub.skip_type(elem_sig, depth + 1)?;
                    if !tail.is_empty() {
                        return Err(WireErr::InvalidSignature);
                    }
                }
                Ok(&rest[elem_sig.len()..])
            }
            b'(' | b'{' => {
                let close = if first == b'(' { b')' } else { b'}' };
                self.align(8)?;
                let mut cur = rest;
                if cur.first() == Some(&close) {
                    return Err(WireErr::InvalidSignature);
                }
                while let Some(&b) = cur.first() {
                    if b == close {
                        return Ok(&cur[1..]);
                    }
                    cur = self.skip_type(cur, depth + 1)?;
                }
                Err(WireErr::InvalidSignature)
            }
            _ => Err(WireErr::InvalidSignature),
        }
    }
}

#[cold]
fn type_alignment(sig: &[u8]) -> Result<usize, WireErr> {
    match sig.first().copied().ok_or(WireErr::InvalidSignature)? {
        b'y' | b'g' | b'v' => Ok(1),
        b'n' | b'q' => Ok(2),
        b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => Ok(4),
        b'x' | b't' | b'd' | b'(' | b'{' => Ok(8),
        _ => Err(WireErr::InvalidSignature),
    }
}

#[cold]
fn slice_single_type(sig: &[u8], depth: usize) -> Result<&[u8], WireErr> {
    if depth > MAX_NESTING {
        return Err(WireErr::TooDeep);
    }
    let (&first, rest) = sig.split_first().ok_or(WireErr::InvalidSignature)?;
    match first {
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
        | b'v' | b'h' => Ok(&sig[..1]),
        b'a' => {
            let elem = slice_single_type(rest, depth + 1)?;
            Ok(&sig[..1 + elem.len()])
        }
        b'(' | b'{' => {
            let close = if first == b'(' { b')' } else { b'}' };
            let mut idx = 1usize;
            while idx < sig.len() {
                if sig[idx] == close {
                    if idx == 1 {
                        return Err(WireErr::InvalidSignature);
                    }
                    return Ok(&sig[..idx + 1]);
                }
                let inner = slice_single_type(&sig[idx..], depth + 1)?;
                idx += inner.len();
            }
            Err(WireErr::InvalidSignature)
        }
        _ => Err(WireErr::InvalidSignature),
    }
}

/// Serializes `msg` into a single D-Bus 1.0 binary wire frame.
#[cold]
pub fn marshal(msg: &Message) -> Result<Vec<u8>, WireErr> {
    if msg.serial == 0 {
        return Err(WireErr::ZeroSerial);
    }
    if msg.msg_type == MsgType::Invalid {
        return Err(WireErr::InvalidType);
    }
    let mut enc = Encoder::new(msg.endian);
    enc.write_u8(msg.endian.to_byte());
    enc.write_u8(msg.msg_type as u8);
    enc.write_u8(msg.flags);
    enc.write_u8(1); // protocol version
    let body_len = u32::try_from(msg.body.len()).map_err(|_| WireErr::LengthOverflow)?;
    enc.write_u32(body_len);
    enc.write_u32(msg.serial);

    enc.write_array(8, |h| {
        if let Some(ref p) = msg.path {
            h.write_header_field(HeaderField::Path, |e| e.write_variant_object_path(p));
        }
        if let Some(ref i) = msg.interface {
            h.write_header_field(HeaderField::Interface, |e| e.write_variant_str(i));
        }
        if let Some(ref m) = msg.member {
            h.write_header_field(HeaderField::Member, |e| e.write_variant_str(m));
        }
        if let Some(ref err) = msg.error_name {
            h.write_header_field(HeaderField::ErrorName, |e| e.write_variant_str(err));
        }
        if let Some(rs) = msg.reply_serial {
            h.write_header_field(HeaderField::ReplySerial, |e| e.write_variant_u32(rs));
        }
        if let Some(ref d) = msg.destination {
            h.write_header_field(HeaderField::Destination, |e| e.write_variant_str(d));
        }
        if let Some(ref s) = msg.sender {
            h.write_header_field(HeaderField::Sender, |e| e.write_variant_str(s));
        }
        if !msg.signature.is_empty() {
            h.write_header_field(HeaderField::Signature, |e| {
                e.write_variant_signature(&msg.signature)
            });
        }
        if msg.unix_fds > 0 {
            h.write_header_field(HeaderField::UnixFds, |e| e.write_variant_u32(msg.unix_fds));
        }
    });
    enc.pad(8);
    if enc.len().saturating_add(msg.body.len()) > MAX_MSG_LEN {
        return Err(WireErr::LengthOverflow);
    }
    let mut out = enc.into_vec();
    out.extend_from_slice(&msg.body);
    Ok(out)
}

#[cold]
fn decode_u32_raw(endian: Endian, bytes: &[u8]) -> u32 {
    let b = [bytes[0], bytes[1], bytes[2], bytes[3]];
    match endian {
        Endian::Little => u32::from_le_bytes(b),
        Endian::Big => u32::from_be_bytes(b),
    }
}

/// Parses one complete D-Bus message from the start of `buf`.
/// Returns `(message, bytes_consumed)` or `Err(WireErr::Incomplete)` if more data is needed.
#[cold]
pub fn parse_message(buf: &[u8]) -> Result<(Message, usize), WireErr> {
    if buf.len() < 16 {
        return Err(WireErr::Incomplete);
    }
    let endian = Endian::from_byte(buf[0]).ok_or(WireErr::InvalidEndian)?;
    let msg_type = MsgType::from_byte(buf[1]).ok_or(WireErr::InvalidType)?;
    let flags = buf[2];
    if buf[3] != 1 {
        return Err(WireErr::InvalidVersion);
    }
    let body_len = decode_u32_raw(endian, &buf[4..8]) as usize;
    let serial = decode_u32_raw(endian, &buf[8..12]);
    if serial == 0 {
        return Err(WireErr::ZeroSerial);
    }
    let fields_len = decode_u32_raw(endian, &buf[12..16]) as usize;
    let fields_end = 16usize
        .checked_add(fields_len)
        .ok_or(WireErr::LengthOverflow)?;
    let header_end = (fields_end.checked_add(7).ok_or(WireErr::LengthOverflow)?) & !7;
    let total_len = header_end
        .checked_add(body_len)
        .ok_or(WireErr::LengthOverflow)?;
    if total_len > MAX_MSG_LEN {
        return Err(WireErr::LengthOverflow);
    }
    if buf.len() < total_len {
        return Err(WireErr::Incomplete);
    }

    let mut msg = Message {
        endian,
        msg_type,
        flags,
        serial,
        path: None,
        interface: None,
        member: None,
        error_name: None,
        reply_serial: None,
        destination: None,
        sender: None,
        signature: String::new(),
        unix_fds: 0,
        body: buf[header_end..total_len].to_vec(),
    };

    let mut hdr = Decoder::new(endian, &buf[16..fields_end]);
    while hdr.remaining() > 0 {
        hdr.align(8)?;
        if hdr.remaining() == 0 {
            break;
        }
        let code = hdr.read_u8()?;
        let vsig = hdr.read_signature()?;
        match code {
            1 => {
                if vsig != "o" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.path = Some(String::from(hdr.read_object_path()?));
            }
            2 => {
                if vsig != "s" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.interface = Some(String::from(hdr.read_str()?));
            }
            3 => {
                if vsig != "s" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.member = Some(String::from(hdr.read_str()?));
            }
            4 => {
                if vsig != "s" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.error_name = Some(String::from(hdr.read_str()?));
            }
            5 => {
                if vsig != "u" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.reply_serial = Some(hdr.read_u32()?);
            }
            6 => {
                if vsig != "s" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.destination = Some(String::from(hdr.read_str()?));
            }
            7 => {
                if vsig != "s" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.sender = Some(String::from(hdr.read_str()?));
            }
            8 => {
                if vsig != "g" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.signature = String::from(hdr.read_signature()?);
            }
            9 => {
                if vsig != "u" {
                    return Err(WireErr::InvalidHeader);
                }
                msg.unix_fds = hdr.read_u32()?;
            }
            _ => {
                // Unknown header field code: skip unknown variant per spec.
                let left = hdr.skip_type(vsig.as_bytes(), 0)?;
                if !left.is_empty() {
                    return Err(WireErr::InvalidHeader);
                }
            }
        }
    }

    Ok((msg, total_len))
}

/// Writes `uid` as lowercase hex of its ASCII decimal string (SASL EXTERNAL identity).
#[cold]
pub fn format_sasl_uid_hex(uid: u32) -> String {
    let dec = format!("{uid}");
    let mut hex = String::with_capacity(dec.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in dec.as_bytes() {
        hex.push(HEX[(b >> 4) as usize] as char);
        hex.push(HEX[(b & 0xf) as usize] as char);
    }
    hex
}

/// Parses a `DBUS_SESSION_BUS_ADDRESS` or bus address entry like
/// `unix:path=/run/user/1000/bus` or `unix:abstract=/tmp/dbus-xxxx,guid=...`.
#[cold]
pub fn parse_unix_bus_address(addr: &str) -> Option<(&str, bool)> {
    // Support `;` separated transports; take the first usable `unix:` entry.
    for entry in addr.split(';') {
        let Some(rest) = entry.strip_prefix("unix:") else {
            continue;
        };
        for kv in rest.split(',') {
            if let Some(p) = kv.strip_prefix("path=") {
                if !p.is_empty() {
                    return Some((p, false));
                }
            } else if let Some(a) = kv.strip_prefix("abstract=") {
                if !a.is_empty() {
                    return Some((a, true));
                }
            }
        }
    }
    if addr.starts_with('/') {
        return Some((addr, false));
    }
    None
}

/// Extracts total wire length from a valid 16-byte D-Bus header even if > `MAX_MSG_LEN`.
#[cold]
fn inspect_frame_total_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < 16 {
        return None;
    }
    let endian = Endian::from_byte(buf[0])?;
    let _msg_type = MsgType::from_byte(buf[1])?;
    if buf[3] != 1 {
        return None;
    }
    let body_len = decode_u32_raw(endian, &buf[4..8]) as usize;
    let serial = decode_u32_raw(endian, &buf[8..12]);
    if serial == 0 {
        return None;
    }
    let fields_len = decode_u32_raw(endian, &buf[12..16]) as usize;
    let fields_end = 16usize.checked_add(fields_len)?;
    let header_end = fields_end.checked_add(7)? & !7;
    header_end.checked_add(body_len)
}

/// Authenticated `AF_UNIX` D-Bus connection with buffered reads and `SCM_RIGHTS` FD queue.
pub struct BusConn {
    fd: RawFd,
    next_serial: u32,
    pub unix_fds_enabled: bool,
    pub unique_name: String,
    rx_buf: Vec<u8>,
    rx_fds: Vec<RawFd>,
    skip_bytes: usize,
}

impl Drop for BusConn {
    #[cold]
    fn drop(&mut self) {
        if self.fd >= 0 {
            sys::close_quiet(self.fd);
            self.fd = -1;
        }
        self.close_all_rx_fds();
    }
}

impl BusConn {
    #[cold]
    fn close_all_rx_fds(&mut self) {
        for fd in self.rx_fds.drain(..) {
            if fd >= 0 {
                sys::close_quiet(fd);
            }
        }
    }

    #[cold]
    fn close_fd_slice(fds: &[RawFd]) {
        for &fd in fds {
            if fd >= 0 {
                sys::close_quiet(fd);
            }
        }
    }
    /// Connects to a filesystem or abstract Unix socket and runs `SASL EXTERNAL` + `Hello`.
    #[cold]
    pub fn connect_and_hello(addr: &str) -> Result<Self, WireErr> {
        let mut conn = Self::connect_raw(addr)?;
        conn.authenticate(sys::geteuid())?;
        let name = conn.hello()?;
        conn.unique_name = name;
        Ok(conn)
    }

    #[cold]
    pub fn connect_raw(addr: &str) -> Result<Self, WireErr> {
        let (target, is_abstract) = parse_unix_bus_address(addr).ok_or(WireErr::InvalidHeader)?;
        let fd = sys::socket_raw(sys::AF_UNIX, sys::SOCK_STREAM).map_err(WireErr::Sys)?;
        let res = if is_abstract {
            let (sa, len) =
                sys::SockAddrUn::abstract_addr(target.as_bytes()).map_err(WireErr::Sys)?;
            sys::connect_len(fd, &sa, len)
        } else {
            let sa = sys::SockAddrUn::new(target.as_bytes()).map_err(WireErr::Sys)?;
            sys::connect(fd, &sa)
        };
        if let Err(e) = res {
            sys::close_quiet(fd);
            return Err(WireErr::Sys(e));
        }
        Ok(Self {
            fd,
            next_serial: 1,
            unix_fds_enabled: false,
            unique_name: String::new(),
            rx_buf: Vec::with_capacity(4096),
            rx_fds: Vec::new(),
            skip_bytes: 0,
        })
    }

    /// Wraps an already-connected socketpair fd (for unit testing or direct peers).
    #[cold]
    pub fn from_fd(fd: RawFd) -> Self {
        Self {
            fd,
            next_serial: 1,
            unix_fds_enabled: true,
            unique_name: String::new(),
            rx_buf: Vec::with_capacity(4096),
            rx_fds: Vec::new(),
            skip_bytes: 0,
        }
    }

    #[cold]
    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    #[cold]
    fn write_all(&self, data: &[u8]) -> Result<(), WireErr> {
        let mut off = 0usize;
        let mut spins = 0u32;
        while off < data.len() {
            match sys::send(self.fd, &data[off..]) {
                Ok(0) => return Err(WireErr::Sys(Errno::PIPE)),
                Ok(n) => {
                    off += n;
                    spins = 0;
                }
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) => {
                    if spins >= 2000 {
                        return Err(WireErr::Sys(Errno::AGAIN));
                    }
                    spins += 1;
                    sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000);
                }
                Err(e) => return Err(WireErr::Sys(e)),
            }
        }
        Ok(())
    }

    #[cold]
    fn read_more(&mut self) -> Result<usize, WireErr> {
        let mut buf = [0u8; 4096];
        let mut fds = [-1i32; 32];
        loop {
            match sys::recvmsg_fds(self.fd, &mut buf, &mut fds) {
                Ok((0, nfds)) => {
                    Self::close_fd_slice(&fds[..nfds]);
                    self.close_all_rx_fds();
                    return Err(WireErr::Truncated);
                }
                Ok((n, nfds)) => {
                    if self.skip_bytes > 0 {
                        Self::close_fd_slice(&fds[..nfds]);
                        self.close_all_rx_fds();
                        let skip = n.min(self.skip_bytes);
                        self.skip_bytes -= skip;
                        if skip < n {
                            self.rx_buf.extend_from_slice(&buf[skip..n]);
                        }
                        return Ok(n);
                    }
                    let valid_fds = fds[..nfds].iter().filter(|&&fd| fd >= 0).count();
                    if self.rx_fds.len() + valid_fds > MAX_RX_FDS {
                        Self::close_fd_slice(&fds[..nfds]);
                        self.close_all_rx_fds();
                        self.rx_buf.clear();
                        return Err(WireErr::TooManyFds);
                    }
                    self.rx_buf.extend_from_slice(&buf[..n]);
                    for &fd in &fds[..nfds] {
                        if fd >= 0 {
                            self.rx_fds.push(fd);
                        }
                    }
                    return Ok(n);
                }
                Err(Errno::INTR) => continue,
                Err(e) => return Err(WireErr::Sys(e)),
            }
        }
    }

    #[cold]
    fn read_crlf_line(&mut self) -> Result<String, WireErr> {
        let mut spins = 0u32;
        loop {
            if let Some(pos) = self.rx_buf.windows(2).position(|w| w == b"\r\n") {
                let line =
                    core::str::from_utf8(&self.rx_buf[..pos]).map_err(|_| WireErr::InvalidUtf8)?;
                let out = String::from(line);
                self.rx_buf.drain(..pos + 2);
                return Ok(out);
            }
            if self.rx_buf.len() > 8192 {
                return Err(WireErr::AuthFailed);
            }
            match self.read_more() {
                Ok(_) => spins = 0,
                Err(WireErr::Sys(Errno::AGAIN)) if spins < 2000 => {
                    spins += 1;
                    sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Performs client-side D-Bus SASL `EXTERNAL` handshake and `BEGIN`.
    #[cold]
    pub fn authenticate(&mut self, uid: u32) -> Result<(), WireErr> {
        let uid_hex = format_sasl_uid_hex(uid);
        let auth = format!("\0AUTH EXTERNAL {uid_hex}\r\n");
        self.write_all(auth.as_bytes())?;
        let line = self.read_crlf_line()?;
        if !line.starts_with("OK ") {
            return Err(WireErr::AuthFailed);
        }
        self.write_all(b"NEGOTIATE_UNIX_FD\r\n")?;
        let fd_line = self.read_crlf_line()?;
        self.unix_fds_enabled = fd_line.starts_with("AGREE_UNIX_FD");
        self.write_all(b"BEGIN\r\n")?;
        Ok(())
    }

    #[cold]
    fn next_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        s
    }

    /// Sends `msg` (assigning a non-zero serial if `msg.serial == 0`) with optional `SCM_RIGHTS` fds.
    #[cold]
    pub fn send_msg(&mut self, msg: &mut Message, fds: &[RawFd]) -> Result<u32, WireErr> {
        if msg.serial == 0 {
            msg.serial = self.next_serial();
        }
        if !fds.is_empty() {
            if !self.unix_fds_enabled {
                return Err(WireErr::Sys(Errno::NOTSUP));
            }
            msg.unix_fds = u32::try_from(fds.len()).map_err(|_| WireErr::LengthOverflow)?;
        }
        let wire = marshal(msg)?;
        if fds.is_empty() {
            self.write_all(&wire)?;
        } else {
            let mut spins = 0u32;
            let sent = loop {
                match sys::sendmsg_fds(self.fd, &wire, fds) {
                    Ok(n) => break n,
                    Err(Errno::INTR) => continue,
                    Err(Errno::AGAIN) if spins < 2000 => {
                        spins += 1;
                        sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000);
                    }
                    Err(e) => return Err(WireErr::Sys(e)),
                }
            };
            if sent == 0 {
                return Err(WireErr::Sys(Errno::PIPE));
            }
            if sent < wire.len() {
                self.write_all(&wire[sent..])?;
            }
        }
        Ok(msg.serial)
    }

    /// Returns `true` if `rx_buf` already holds at least one unparsed byte.
    #[cold]
    pub fn has_buffered(&self) -> bool {
        !self.rx_buf.is_empty()
    }

    #[cold]
    fn pop_one_buffered(&mut self) -> Result<Option<(Message, Vec<RawFd>)>, WireErr> {
        if self.skip_bytes > 0 {
            self.close_all_rx_fds();
            let drop = self.rx_buf.len().min(self.skip_bytes);
            if drop > 0 {
                self.rx_buf.drain(..drop);
                self.skip_bytes -= drop;
            }
            if self.skip_bytes > 0 {
                return Ok(None);
            }
        }
        match parse_message(&self.rx_buf) {
            Ok((msg, consumed)) => {
                let need_fds = msg.unix_fds as usize;
                self.rx_buf.drain(..consumed);
                if (need_fds > 0 && !self.unix_fds_enabled) || need_fds > MAX_RX_FDS {
                    self.close_all_rx_fds();
                    return Err(WireErr::TooManyFds);
                }
                if self.rx_fds.len() < need_fds {
                    self.close_all_rx_fds();
                    return Err(WireErr::InvalidHeader);
                }
                let fds: Vec<RawFd> = self.rx_fds.drain(..need_fds).collect();
                if self.rx_buf.is_empty() && !self.rx_fds.is_empty() {
                    self.close_all_rx_fds();
                }
                Ok(Some((msg, fds)))
            }
            Err(WireErr::Incomplete) => Ok(None),
            Err(WireErr::LengthOverflow) => {
                self.close_all_rx_fds();
                if let Some(total_len) = inspect_frame_total_len(&self.rx_buf) {
                    if total_len <= MAX_SKIP_FRAME {
                        let have = self.rx_buf.len().min(total_len);
                        self.rx_buf.drain(..have);
                        self.skip_bytes = total_len - have;
                        return Err(WireErr::OversizedDropped);
                    }
                }
                self.rx_buf.clear();
                Err(WireErr::LengthOverflow)
            }
            Err(e) => {
                self.close_all_rx_fds();
                self.rx_buf.clear();
                Err(e)
            }
        }
    }

    /// Parses the next message already buffered in `rx_buf` without performing socket I/O.
    #[cold]
    pub fn try_pop_buffered(&mut self) -> Result<Option<(Message, Vec<RawFd>)>, WireErr> {
        self.pop_one_buffered()
    }

    /// Blocks until one complete D-Bus message (and its attached FDs) arrives.
    #[cold]
    pub fn recv_msg(&mut self) -> Result<(Message, Vec<RawFd>), WireErr> {
        loop {
            match self.pop_one_buffered()? {
                Some(item) => return Ok(item),
                None => {
                    let _ = self.read_more()?;
                }
            }
        }
    }

    /// Sends `msg` and waits for the matching reply, passing interleaved inbound messages to `on_other`.
    #[cold]
    pub fn call_wait(
        &mut self,
        msg: &mut Message,
        fds: &[RawFd],
        mut on_other: impl FnMut(&mut Self, Message, Vec<RawFd>),
    ) -> Result<(Message, Vec<RawFd>), WireErr> {
        let serial = self.send_msg(msg, fds)?;
        let mut spins = 0u32;
        loop {
            let (reply, rfds) = match self.recv_msg() {
                Ok(pair) => {
                    spins = 0;
                    pair
                }
                Err(WireErr::OversizedDropped) => continue,
                Err(WireErr::Sys(Errno::AGAIN)) if spins < 2000 => {
                    spins += 1;
                    sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let is_reply = matches!(reply.msg_type, MsgType::MethodReturn | MsgType::Error)
                && reply.reply_serial == Some(serial);
            if is_reply {
                return Ok((reply, rfds));
            }
            on_other(self, reply, rfds);
        }
    }

    #[cold]
    pub fn hello(&mut self) -> Result<String, WireErr> {
        let mut msg = Message::method_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
        );
        let (reply, fds) = self.call_wait(&mut msg, &[], |_, _, rfds| {
            for fd in rfds {
                sys::close_quiet(fd);
            }
        })?;
        for fd in fds {
            sys::close_quiet(fd);
        }
        if reply.msg_type == MsgType::Error {
            return Err(WireErr::AuthFailed);
        }
        let mut dec = reply.decoder();
        Ok(String::from(dec.read_str()?))
    }

    #[cold]
    pub fn request_name(&mut self, name: &str, flags: u32) -> Result<u32, WireErr> {
        let mut msg = Message::method_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
        );
        msg.signature = String::from("su");
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str(name);
        enc.write_u32(flags);
        msg.body = enc.into_vec();
        let (reply, fds) = self.call_wait(&mut msg, &[], |_, _, rfds| {
            for fd in rfds {
                sys::close_quiet(fd);
            }
        })?;
        for fd in fds {
            sys::close_quiet(fd);
        }
        if reply.msg_type == MsgType::Error {
            return Err(WireErr::AuthFailed);
        }
        reply.decoder().read_u32()
    }

    #[cold]
    pub fn add_match(&mut self, rule: &str) -> Result<(), WireErr> {
        let mut msg = Message::method_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "AddMatch",
        );
        msg.signature = String::from("s");
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str(rule);
        msg.body = enc.into_vec();
        let (reply, fds) = self.call_wait(&mut msg, &[], |_, _, rfds| {
            for fd in rfds {
                sys::close_quiet(fd);
            }
        })?;
        for fd in fds {
            sys::close_quiet(fd);
        }
        if reply.msg_type == MsgType::Error {
            return Err(WireErr::InvalidHeader);
        }
        Ok(())
    }

    #[cold]
    pub fn unix_fds_enabled(&self) -> bool {
        self.unix_fds_enabled
    }

    #[cold]
    fn call_dbus_u32_with(
        &mut self,
        member: &str,
        arg: &str,
        on_other: impl FnMut(&mut Self, Message, Vec<RawFd>),
    ) -> Result<u32, WireErr> {
        let mut msg = Message::method_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            member,
        );
        msg.signature = String::from("s");
        let mut enc = Encoder::new(Endian::Little);
        enc.write_str(arg);
        msg.body = enc.into_vec();
        let (reply, fds) = self.call_wait(&mut msg, &[], on_other)?;
        for fd in fds {
            sys::close_quiet(fd);
        }
        if reply.msg_type == MsgType::Error {
            return Err(WireErr::AuthFailed);
        }
        reply.decoder().read_u32()
    }

    #[cold]
    pub fn get_connection_unix_user_with(
        &mut self,
        name: &str,
        on_other: impl FnMut(&mut Self, Message, Vec<RawFd>),
    ) -> Result<u32, WireErr> {
        self.call_dbus_u32_with("GetConnectionUnixUser", name, on_other)
    }

    #[cold]
    pub fn get_connection_unix_process_id_with(
        &mut self,
        name: &str,
        on_other: impl FnMut(&mut Self, Message, Vec<RawFd>),
    ) -> Result<u32, WireErr> {
        self.call_dbus_u32_with("GetConnectionUnixProcessID", name, on_other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_and_roundtrip_little_and_big() {
        for endian in [Endian::Little, Endian::Big] {
            let mut enc = Encoder::new(endian);
            enc.write_u8(0x5a);
            enc.write_u64(0x0102_0304_0506_0708);
            enc.write_str("graninit");
            enc.write_bool(true);
            enc.write_array(8, |a| {
                a.write_struct(|s| {
                    s.write_str("alpha");
                    s.write_u32(42);
                });
                a.write_struct(|s| {
                    s.write_str("beta");
                    s.write_u32(99);
                });
            });
            // Empty struct array must still pad to 8 bytes after u32 length.
            enc.write_u8(7);
            enc.write_array(8, |_| {});
            enc.write_u32(0xdead_beef);

            let mut msg = Message::method_call(
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "StartUnit",
            );
            msg.endian = endian;
            msg.serial = 17;
            msg.signature = String::from("ytbsa(su)ya(su)u");
            msg.body = enc.into_vec();

            let wire = marshal(&msg).unwrap();
            let (parsed, consumed) = parse_message(&wire).unwrap();
            assert_eq!(consumed, wire.len());
            assert_eq!(parsed.endian, endian);
            assert_eq!(parsed.serial, 17);
            assert_eq!(
                parsed.destination.as_deref(),
                Some("org.freedesktop.systemd1")
            );
            assert_eq!(parsed.path.as_deref(), Some("/org/freedesktop/systemd1"));
            assert_eq!(parsed.member.as_deref(), Some("StartUnit"));
            assert_eq!(parsed.signature, "ytbsa(su)ya(su)u");

            let mut dec = parsed.decoder();
            assert_eq!(dec.read_u8().unwrap(), 0x5a);
            assert_eq!(dec.read_u64().unwrap(), 0x0102_0304_0506_0708);
            assert_eq!(dec.read_str().unwrap(), "graninit");
            assert!(dec.read_bool().unwrap());
            let mut arr = dec.read_array(8).unwrap();
            arr.align(8).unwrap();
            assert_eq!(arr.read_str().unwrap(), "alpha");
            assert_eq!(arr.read_u32().unwrap(), 42);
            arr.align(8).unwrap();
            assert_eq!(arr.read_str().unwrap(), "beta");
            assert_eq!(arr.read_u32().unwrap(), 99);
            assert_eq!(arr.remaining(), 0);
            assert_eq!(dec.read_u8().unwrap(), 7);
            let empty_arr = dec.read_array(8).unwrap();
            assert_eq!(empty_arr.remaining(), 0);
            assert_eq!(dec.read_u32().unwrap(), 0xdead_beef);
            assert_eq!(dec.remaining(), 0);
        }
    }

    #[test]
    fn truncated_and_malformed_rejected() {
        let mut msg = Message::signal("/a", "b.c", "D");
        msg.serial = 1;
        let wire = marshal(&msg).unwrap();
        for cut in 0..wire.len() {
            assert_eq!(
                parse_message(&wire[..cut]).unwrap_err(),
                WireErr::Incomplete
            );
        }

        let mut bad_endian = wire.clone();
        bad_endian[0] = b'X';
        assert_eq!(
            parse_message(&bad_endian).unwrap_err(),
            WireErr::InvalidEndian
        );

        let mut bad_ver = wire.clone();
        bad_ver[3] = 2;
        assert_eq!(
            parse_message(&bad_ver).unwrap_err(),
            WireErr::InvalidVersion
        );

        let mut zero_serial = wire;
        zero_serial[8..12].copy_from_slice(&[0, 0, 0, 0]);
        assert_eq!(
            parse_message(&zero_serial).unwrap_err(),
            WireErr::ZeroSerial
        );
    }

    #[test]
    fn sasl_external_and_scm_rights_over_socketpair() {
        let [c_fd, s_fd] = sys::socketpair(sys::SOCK_STREAM).unwrap();
        let uid = sys::geteuid();
        let expected_auth = format!("AUTH EXTERNAL {}", format_sasl_uid_hex(uid));

        let srv = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let n = sys::recv(s_fd, &mut buf).unwrap();
            assert_eq!(buf[0], 0);
            let line = core::str::from_utf8(&buf[1..n]).unwrap();
            assert_eq!(line.trim_end_matches("\r\n"), expected_auth);
            sys::send(s_fd, b"OK 0123456789abcdef0123456789abcdef\r\n").unwrap();

            let n2 = sys::recv(s_fd, &mut buf).unwrap();
            assert_eq!(&buf[..n2], b"NEGOTIATE_UNIX_FD\r\n");
            sys::send(s_fd, b"AGREE_UNIX_FD\r\n").unwrap();

            let n3 = sys::recv(s_fd, &mut buf).unwrap();
            assert_eq!(&buf[..n3], b"BEGIN\r\n");

            let mut peer = BusConn::from_fd(s_fd);
            let (req, rfds) = peer.recv_msg().unwrap();
            assert_eq!(req.member.as_deref(), Some("PassFd"));
            assert_eq!(rfds.len(), 1);
            let mut one = [0u8; 4];
            assert_eq!(sys::read(rfds[0], &mut one), Ok(3));
            assert_eq!(&one[..3], b"hey");
            sys::close_quiet(rfds[0]);

            let mut rep = Message::method_return(&req);
            rep.signature = String::from("s");
            let mut enc = Encoder::new(Endian::Little);
            enc.write_str("ok");
            rep.body = enc.into_vec();
            peer.send_msg(&mut rep, &[]).unwrap();
        });

        let mut client = BusConn::from_fd(c_fd);
        client.authenticate(uid).unwrap();
        assert!(client.unix_fds_enabled);

        let pipe_fds = sys::pipe_for_output().unwrap();
        assert_eq!(sys::write_all(pipe_fds[1], b"hey"), Ok(()));
        sys::close_quiet(pipe_fds[1]);

        let mut call = Message::method_call("a.b", "/a", "a.b", "PassFd");
        call.signature = String::from("h");
        let mut enc = Encoder::new(Endian::Little);
        enc.write_u32(0);
        call.body = enc.into_vec();
        let (reply, _) = client
            .call_wait(&mut call, &[pipe_fds[0]], |_, _, _| {})
            .unwrap();
        sys::close_quiet(pipe_fds[0]);
        assert_eq!(reply.decoder().read_str().unwrap(), "ok");

        srv.join().unwrap();
    }

    #[test]
    fn fd_mismatch_surplus_and_cap_enforced() {
        // 1. Header declares unix_fds=2 but peer only attaches 1 FD -> InvalidHeader and FD closed.
        let [c_fd, s_fd] = sys::socketpair(sys::SOCK_STREAM).unwrap();
        let mut client = BusConn::from_fd(c_fd);
        let [p_r, p_w] = sys::pipe_for_output().unwrap();
        let mut m = Message::method_call("a.b", "/a", "a.b", "Ping");
        m.serial = 1;
        m.unix_fds = 2;
        let wire = marshal(&m).unwrap();
        sys::sendmsg_fds(s_fd, &wire, &[p_r]).unwrap();
        sys::close_quiet(p_r);
        assert_eq!(client.recv_msg().unwrap_err(), WireErr::InvalidHeader);
        assert!(client.rx_fds.is_empty());
        sys::close_quiet(p_w);
        sys::close_quiet(s_fd);

        // 2. Clean-boundary surplus FD attached to 0-FD message is closed cleanly.
        let [c2, s2] = sys::socketpair(sys::SOCK_STREAM).unwrap();
        let mut client2 = BusConn::from_fd(c2);
        let [p2_r, p2_w] = sys::pipe_for_output().unwrap();
        let mut m2 = Message::method_call("a.b", "/a", "a.b", "Ping");
        m2.serial = 2;
        m2.unix_fds = 0;
        let wire2 = marshal(&m2).unwrap();
        sys::sendmsg_fds(s2, &wire2, &[p2_r]).unwrap();
        sys::close_quiet(p2_r);
        let (got, rfds) = client2.recv_msg().unwrap();
        assert_eq!(got.member.as_deref(), Some("Ping"));
        assert!(rfds.is_empty());
        assert!(client2.rx_fds.is_empty());
        sys::close_quiet(p2_w);
        sys::close_quiet(s2);

        // 3. Receiving > MAX_RX_FDS queued FDs returns TooManyFds and closes all received FDs.
        let [c3, s3] = sys::socketpair(sys::SOCK_STREAM).unwrap();
        let mut client3 = BusConn::from_fd(c3);
        let mut rds = Vec::new();
        let mut wrs = Vec::new();
        for _ in 0..5 {
            let [r, w] = sys::pipe_for_output().unwrap();
            rds.push(r);
            wrs.push(w);
        }
        // Pull first 16 FDs via read_more so we can verify exact in-process closure with sys::still_open.
        let mut b0 = [0i32; 16];
        for slot in &mut b0 {
            *slot = rds[0];
        }
        sys::sendmsg_fds(s3, b"l", &b0).unwrap();
        assert_eq!(client3.read_more().unwrap(), 1);
        assert_eq!(client3.rx_fds.len(), 16);
        let first_stats: Vec<(RawFd, sys::Stat)> = client3
            .rx_fds
            .iter()
            .map(|&fd| (fd, sys::fstat(fd).unwrap()))
            .collect();

        // Send 4 more batches of 16 FDs -> 16 + 64 = 80 > MAX_RX_FDS (64).
        for batch in 1..5usize {
            let mut batch_fds = [0i32; 16];
            for slot in &mut batch_fds {
                *slot = rds[batch];
            }
            sys::sendmsg_fds(s3, b"l", &batch_fds).unwrap();
        }
        for r in rds {
            sys::close_quiet(r);
        }
        assert_eq!(client3.recv_msg().unwrap_err(), WireErr::TooManyFds);
        assert!(client3.rx_fds.is_empty());
        for (fd, was) in first_stats {
            assert!(!sys::still_open(fd, &was), "rx_fd {fd} was not closed");
        }
        for w in wrs {
            sys::close_quiet(w);
        }
        sys::close_quiet(s3);
    }

    #[test]
    fn oversized_frame_drained_without_stream_desync() {
        let [c_fd, s_fd] = sys::socketpair(sys::SOCK_STREAM).unwrap();
        let body_len = MAX_MSG_LEN + 256;
        let mut ping = Message::method_call("a.b", "/a", "a.b", "AfterBig");
        ping.serial = 99;
        let ping_wire = marshal(&ping).unwrap();

        let writer = std::thread::spawn(move || {
            let mut hdr = [0u8; 16];
            hdr[0] = b'l';
            hdr[1] = 1; // MethodCall
            hdr[3] = 1; // version 1
            hdr[4..8].copy_from_slice(&(body_len as u32).to_le_bytes());
            hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
            // fields_len = 0 -> header_end = 16
            let peer = BusConn::from_fd(s_fd);
            peer.write_all(&hdr).unwrap();
            let chunk = alloc::vec![0x41u8; 65536];
            let mut left = body_len;
            while left > 0 {
                let take = left.min(chunk.len());
                peer.write_all(&chunk[..take]).unwrap();
                left -= take;
            }
            peer.write_all(&ping_wire).unwrap();
        });

        let mut client = BusConn::from_fd(c_fd);
        let mut saw_oversized = false;
        let got = loop {
            match client.recv_msg() {
                Ok((m, fds)) => {
                    assert!(fds.is_empty());
                    break m;
                }
                Err(WireErr::OversizedDropped) => {
                    saw_oversized = true;
                }
                Err(WireErr::Sys(Errno::AGAIN | Errno::INTR)) => {
                    sys::clock_nanosleep(sys::CLOCK_MONOTONIC, 1_000_000);
                }
                Err(e) => panic!("unexpected recv error: {e}"),
            }
        };
        assert!(saw_oversized);
        assert_eq!(got.member.as_deref(), Some("AfterBig"));
        assert_eq!(got.serial, 99);
        writer.join().unwrap();
    }
}
