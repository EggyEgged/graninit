//! Fixed-capacity text buffer for zero-allocation runtime formatting.

use core::fmt;

pub struct Out<'a> {
    buf: &'a mut [u8],
    len: usize,
    truncated: bool,
}

impl<'a> Out<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self { Out { buf, len: 0, truncated: false } }
    pub fn clear(&mut self) { self.len = 0; self.truncated = false; }
    pub fn len(&self) -> usize { self.len }
    pub fn capacity(&self) -> usize { self.buf.len() }
    pub fn is_empty(&self) -> bool { self.len == 0 }
    pub fn truncated(&self) -> bool { self.truncated }
    pub fn as_bytes(&self) -> &[u8] { &self.buf[..self.len] }

    /// Everything pushed through `str`/number/char methods is valid UTF-8.
    pub fn as_str(&self) -> &str {
        // SAFETY: only `push_bytes` accepts arbitrary bytes (used only for log bytes).
        unsafe { core::str::from_utf8_unchecked(self.as_bytes()) }
    }

    pub fn push_bytes(&mut self, b: &[u8]) {
        let room = self.buf.len() - self.len;
        if b.len() > room {
            self.truncated = true;
        }
        let n = b.len().min(room);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
    }

    pub fn byte(&mut self, b: u8) { self.push_bytes(&[b]); }
    pub fn push_str(&mut self, s: &str) { self.push_bytes(s.as_bytes()); }

    pub fn push_char(&mut self, c: char) {
        let mut tmp = [0u8; 4];
        self.push_str(c.encode_utf8(&mut tmp));
    }

    pub fn int(&mut self, v: i64) {
        let mut tmp = [0u8; 20];
        self.push_bytes(int_bytes(&mut tmp, v));
    }

    pub fn uint(&mut self, v: u64) {
        let mut tmp = [0u8; 20];
        self.push_bytes(uint_bytes(&mut tmp, v));
    }

    /// Left-pads with spaces up to `width` bytes.
    pub fn pad_to(&mut self, s: &str, width: usize) {
        self.push_str(s);
        for _ in s.len()..width {
            self.byte(b' ');
        }
    }
}

/// A string constant as a byte array, for statics placed in a chosen section.
pub const fn const_bytes<const N: usize>(s: &str) -> [u8; N] {
    let b = s.as_bytes();
    let mut out = [0u8; N];
    let mut i = 0;
    while i < N {
        out[i] = b[i];
        i += 1;
    }
    out
}

pub fn uint_bytes(buf: &mut [u8; 20], mut v: u64) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            return &buf[i..];
        }
    }
}

/// Writes `v` in decimal into `buf` (no heap, usable in a forked child).
pub fn int_bytes(buf: &mut [u8; 20], v: i64) -> &[u8] {
    let start = buf.len() - uint_bytes(buf, v.unsigned_abs()).len();
    if v < 0 {
        buf[start - 1] = b'-';
        &buf[start - 1..]
    } else {
        &buf[start..]
    }
}

/// Displays raw bytes lossily (for file paths in messages).
pub struct Bytes<'a>(pub &'a [u8]);

impl fmt::Display for Bytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.0.utf8_chunks() {
            f.write_str(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                f.write_str("\u{fffd}")?;
            }
        }
        Ok(())
    }
}

impl fmt::Write for Out<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result { self.push_str(s); Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_truncation() {
        let mut buf = [0u8; 8];
        let mut o = Out::new(&mut buf);
        o.int(-42);
        o.byte(b' ');
        o.uint(u64::MAX);
        assert!(o.truncated());
        assert_eq!(o.as_bytes(), b"-42 1844");

        let mut buf = [0u8; 64];
        let mut o = Out::new(&mut buf);
        o.uint(0);
        o.int(i64::MIN);
        o.pad_to("ab", 5);
        o.push_char('é');
        assert!(!o.truncated());
        assert_eq!(o.as_str(), "0-9223372036854775808ab   é");
    }
}
