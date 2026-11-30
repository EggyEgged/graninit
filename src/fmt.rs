//! Fixed-capacity text buffer.
//!
//! After boot PID 1 does not touch its heap (see `heap::seal`), so every
//! message it composes at runtime is built in a preallocated `Out`. Writes
//! past the end set a `truncated` flag instead of failing or allocating.

use core::fmt;

pub struct Out<'a> {
    buf: &'a mut [u8],
    len: usize,
    truncated: bool,
}

impl<'a> Out<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Out { buf, len: 0, truncated: false }
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.truncated = false;
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Everything pushed through `str`/number/char methods is valid UTF-8.
    pub fn as_str(&self) -> &str {
        // SAFETY: only `push_bytes` accepts arbitrary bytes and it is used
        // solely for building log lines, which are written as bytes.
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

    pub fn byte(&mut self, b: u8) {
        self.push_bytes(&[b]);
    }

    pub fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    pub fn push_char(&mut self, c: char) {
        let mut tmp = [0u8; 4];
        self.push_str(c.encode_utf8(&mut tmp));
    }

    pub fn int(&mut self, v: i64) {
        if v < 0 {
            self.byte(b'-');
        }
        self.uint(v.unsigned_abs());
    }

    pub fn uint(&mut self, mut v: u64) {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        loop {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.push_bytes(&tmp[i..]);
    }

    /// Left-pads with spaces up to `width` bytes.
    pub fn pad_to(&mut self, s: &str, width: usize) {
        self.push_str(s);
        for _ in s.len()..width {
            self.byte(b' ');
        }
    }
}

/// Writes `v` in decimal into `buf` (no heap, usable in a forked child).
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

pub fn int_bytes(buf: &mut [u8; 20], v: i64) -> &[u8] {
    let mut i = buf.len();
    let neg = v < 0;
    let mut m = v.unsigned_abs();
    loop {
        i -= 1;
        buf[i] = b'0' + (m % 10) as u8;
        m /= 10;
        if m == 0 {
            break;
        }
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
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
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push_str(s);
        Ok(())
    }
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
