//! Reading file-system and partition identifiers straight from block devices:
//! what `UUID=`, `LABEL=`, `PARTUUID=` and `PARTLABEL=` in `/etc/fstab` need
//! when no device manager has made the `/dev/disk/by-*` links (BusyBox mdev,
//! or udev not done yet).
//!
//! Only `graninit mount-local` uses this (it runs as a short-lived process,
//! never in PID 1), so link/cold.ld keeps the module in the client-only
//! segment. The parsers work on a reader callback, not on a device, so the
//! tests can feed them synthetic images.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::sys::{self, RawFd};

/// Reads `buf.len()` bytes at the given byte offset; false past the end.
pub type Reader<'a> = &'a mut dyn FnMut(u64, &mut [u8]) -> bool;

/// What is on a device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ident {
    pub fstype: &'static str,
    pub uuid: String,
    pub label: String,
}

/// What the partition table says about a partition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartId {
    pub uuid: String,
    pub label: String,
}

/// A block device with whatever could be read from it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// `/dev/<name>`
    pub dev: String,
    pub ident: Option<Ident>,
    pub part: Option<PartId>,
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(char::from_digit((x >> 4) as u32, 16).unwrap_or('0'));
        s.push(char::from_digit((x & 15) as u32, 16).unwrap_or('0'));
    }
    s
}

/// `8-4-4-4-12`, the byte order of ext4, XFS, btrfs and swap.
fn uuid_be(b: &[u8]) -> String {
    format!("{}-{}-{}-{}-{}", hex(&b[0..4]), hex(&b[4..6]), hex(&b[6..8]), hex(&b[8..10]), hex(&b[10..16]))
}

/// A GPT GUID: the first three fields are stored little-endian.
fn guid_gpt(b: &[u8]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{}-{}",
        b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6],
        hex(&b[8..10]),
        hex(&b[10..16])
    )
}

fn all_zero(b: &[u8]) -> bool {
    b.iter().all(|&x| x == 0)
}

/// A NUL- or space-padded on-disk label as text.
fn label(b: &[u8]) -> String {
    let end = b.iter().position(|&x| x == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim_end_matches(' ').to_string()
}

/// Identifies the file system (or swap area) starting at the beginning of
/// the device.
pub fn probe_fs(rd: Reader) -> Option<Ident> {
    // Linux swap: "SWAPSPACE2" in the last 10 bytes of the first page, whose
    // size is the kernel's: try the common ones.
    for page in [4096u64, 16384, 65536, 8192] {
        let mut sig = [0u8; 10];
        if rd(page - 10, &mut sig) && &sig == b"SWAPSPACE2" {
            let mut h = [0u8; 0x42c];
            if rd(0, &mut h) {
                let uuid = if all_zero(&h[0x40c..0x41c]) { String::new() } else { uuid_be(&h[0x40c..0x41c]) };
                return Some(Ident { fstype: "swap", uuid, label: label(&h[0x41c..0x42c]) });
            }
        }
    }
    // ext2/3/4: superblock at 1 KiB.
    let mut sb = [0u8; 0x88];
    if rd(0x400, &mut sb) && sb[0x38] == 0x53 && sb[0x39] == 0xef {
        let incompat = u32::from_le_bytes([sb[0x60], sb[0x61], sb[0x62], sb[0x63]]);
        let compat = u32::from_le_bytes([sb[0x5c], sb[0x5d], sb[0x5e], sb[0x5f]]);
        // has_journal -> ext3 or ext4; extents/64bit/flex_bg and the like -> ext4.
        let fstype = if incompat & 0x3c0 != 0 || incompat & 0x2000 != 0 {
            "ext4"
        } else if compat & 0x4 != 0 {
            "ext3"
        } else {
            "ext2"
        };
        return Some(Ident { fstype, uuid: uuid_be(&sb[0x68..0x78]), label: label(&sb[0x78..0x88]) });
    }
    // XFS: superblock at 0.
    let mut x = [0u8; 0x78];
    if rd(0, &mut x) && &x[0..4] == b"XFSB" {
        return Some(Ident { fstype: "xfs", uuid: uuid_be(&x[0x20..0x30]), label: label(&x[0x6c..0x78]) });
    }
    // btrfs: superblock at 64 KiB.
    let mut b = [0u8; 0x12b + 256];
    if rd(0x10000, &mut b) && &b[0x40..0x48] == b"_BHRfS_M" {
        return Some(Ident { fstype: "btrfs", uuid: uuid_be(&b[0x20..0x30]), label: label(&b[0x12b..0x12b + 256]) });
    }
    // FAT: the boot sector, with its 0x55 0xAA signature.
    let mut f = [0u8; 512];
    if rd(0, &mut f) && f[510] == 0x55 && f[511] == 0xaa {
        let (id_at, label_at) = if &f[0x52..0x5a] == b"FAT32   " {
            (0x43, 0x47)
        } else if &f[0x36..0x39] == b"FAT" {
            (0x27, 0x2b)
        } else {
            return None;
        };
        let id = u32::from_le_bytes([f[id_at], f[id_at + 1], f[id_at + 2], f[id_at + 3]]);
        let mut l = label(&f[label_at..label_at + 11]);
        if l == "NO NAME" {
            l.clear();
        }
        return Some(Ident { fstype: "vfat", uuid: format!("{:04X}-{:04X}", id >> 16, id & 0xffff), label: l });
    }
    None
}

/// The `number`th (1-based) entry of the GUID partition table of a disk.
pub fn gpt_partition(rd: Reader, number: u32) -> Option<PartId> {
    if number == 0 {
        return None;
    }
    // 512-byte sectors; the header is in LBA 1.
    let mut h = [0u8; 92];
    if !rd(512, &mut h) || &h[0..8] != b"EFI PART" {
        return None;
    }
    let entries_lba = u64::from_le_bytes([h[72], h[73], h[74], h[75], h[76], h[77], h[78], h[79]]);
    let count = u32::from_le_bytes([h[80], h[81], h[82], h[83]]);
    let size = u32::from_le_bytes([h[84], h[85], h[86], h[87]]) as usize;
    if number > count || !(128..=4096).contains(&size) {
        return None;
    }
    let mut e = vec![0u8; size];
    if !rd(entries_lba * 512 + (number as u64 - 1) * size as u64, &mut e) || all_zero(&e[0..16]) {
        return None;
    }
    // UTF-16LE name, 36 units, NUL-terminated.
    let units: Vec<u16> = e[56..128]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    let label: String = char::decode_utf16(units).map(|c| c.unwrap_or('?')).collect();
    Some(PartId { uuid: guid_gpt(&e[16..32]), label })
}

/// `PARTUUID` of partition `number` of an MBR disk: `<signature>-<number>`.
pub fn mbr_partuuid(rd: Reader, number: u32) -> Option<String> {
    let mut s = [0u8; 512];
    if !rd(0, &mut s) || s[510] != 0x55 || s[511] != 0xaa {
        return None;
    }
    let sig = u32::from_le_bytes([s[0x1b8], s[0x1b9], s[0x1ba], s[0x1bb]]);
    if sig == 0 {
        return None;
    }
    Some(format!("{sig:08x}-{number:02x}"))
}

fn open_reader(dev: &str) -> Option<RawFd> {
    sys::open(dev.as_bytes(), sys::o::RDONLY | sys::o::CLOEXEC, 0).ok()
}

/// Reads the number in a sysfs attribute.
fn sysfs_num(path: &str) -> Option<u64> {
    let t = sys::read_file(path.as_bytes(), 64).ok()?;
    core::str::from_utf8(&t).ok()?.trim().parse().ok()
}

/// Every block device with a size, probed.
pub fn scan() -> Vec<Found> {
    let Ok(entries) = sys::read_dir(b"/sys/class/block") else { return Vec::new() };
    let mut names: Vec<String> = entries.into_iter().map(|e| e.name).filter(|n| !n.starts_with("ram") && !n.starts_with("zram")).collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let base = format!("/sys/class/block/{name}");
        if sysfs_num(&format!("{base}/size")).unwrap_or(0) == 0 {
            continue;
        }
        let dev = format!("/dev/{name}");
        let Some(fd) = open_reader(&dev) else { continue };
        let mut rd = |off: u64, buf: &mut [u8]| sys::read_exact_at(fd, off, buf);
        let ident = probe_fs(&mut rd);
        let mut part = None;
        if let Some(number) = sysfs_num(&format!("{base}/partition")) {
            // The partition's entry lives in its disk's table.
            let parent = sys::read_link(base.as_bytes())
                .ok()
                .flatten()
                .and_then(|l| String::from_utf8(l).ok())
                .and_then(|l| l.rsplit('/').nth(1).map(|s| s.to_string()));
            if let Some(disk) = parent {
                if let Some(dfd) = open_reader(&format!("/dev/{disk}")) {
                    let mut drd = |off: u64, buf: &mut [u8]| sys::read_exact_at(dfd, off, buf);
                    part = gpt_partition(&mut drd, number as u32);
                    if part.is_none() {
                        part = mbr_partuuid(&mut drd, number as u32).map(|uuid| PartId { uuid, label: String::new() });
                    }
                    sys::close_quiet(dfd);
                }
            }
        }
        sys::close_quiet(fd);
        out.push(Found { dev, ident, part });
    }
    out
}

/// The device whose `tag` (`UUID`, `LABEL`, `PARTUUID` or `PARTLABEL`) is
/// `value`. UUIDs compare without case.
///
/// `None` when more than one device matches (a disk image copied, a cloned
/// partition, a label two sticks share): which one the name meant is
/// unknowable, and mounting the first in sorted order would put the wrong
/// data at, say, `/home`. A warning goes to standard error.
pub fn lookup<'a>(found: &'a [Found], tag: &str, value: &str) -> Option<&'a str> {
    lookup_with(found, tag, value, &mut |msg| {
        let _ = sys::write_all(2, msg.as_bytes());
    })
}

/// [`lookup`] with the warning handed to `warn`.
pub fn lookup_with<'a>(found: &'a [Found], tag: &str, value: &str, warn: &mut dyn FnMut(&str)) -> Option<&'a str> {
    let mut hits = found.iter().filter(|f| match tag {
        "UUID" => f.ident.as_ref().map_or(false, |i| !i.uuid.is_empty() && i.uuid.eq_ignore_ascii_case(value)),
        "LABEL" => f.ident.as_ref().map_or(false, |i| !i.label.is_empty() && i.label == value),
        "PARTUUID" => f.part.as_ref().map_or(false, |p| p.uuid.eq_ignore_ascii_case(value)),
        "PARTLABEL" => f.part.as_ref().map_or(false, |p| !p.label.is_empty() && p.label == value),
        _ => false,
    });
    let first = hits.next()?;
    if let Some(second) = hits.next() {
        let mut msg = format!("graninit: mount-local: {tag}={value} is on more than one device ({}, {}", first.dev, second.dev);
        for more in hits {
            msg.push_str(", ");
            msg.push_str(&more.dev);
        }
        msg.push_str("); not guessing which\n");
        warn(&msg);
        return None;
    }
    Some(first.dev.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(img: &[u8]) -> impl FnMut(u64, &mut [u8]) -> bool + '_ {
        move |off, buf| {
            let o = off as usize;
            if o + buf.len() > img.len() {
                return false;
            }
            buf.copy_from_slice(&img[o..o + buf.len()]);
            true
        }
    }

    const U: [u8; 16] = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    const U_TEXT: &str = "12345678-9abc-def0-1122-334455667788";

    fn put(img: &mut [u8], at: usize, data: &[u8]) {
        img[at..at + data.len()].copy_from_slice(data);
    }

    #[test]
    fn ext4() {
        let mut img = vec![0u8; 1 << 16];
        put(&mut img, 0x400 + 0x38, &[0x53, 0xef]);
        put(&mut img, 0x400 + 0x60, &0x2c2u32.to_le_bytes());
        put(&mut img, 0x400 + 0x68, &U);
        put(&mut img, 0x400 + 0x78, b"My Data");
        let i = probe_fs(&mut reader(&img)).unwrap();
        assert_eq!((i.fstype, i.uuid.as_str(), i.label.as_str()), ("ext4", U_TEXT, "My Data"));
        // Only the journal flag: ext3.
        put(&mut img, 0x400 + 0x60, &0u32.to_le_bytes());
        put(&mut img, 0x400 + 0x5c, &4u32.to_le_bytes());
        assert_eq!(probe_fs(&mut reader(&img)).unwrap().fstype, "ext3");
    }

    #[test]
    fn xfs_and_btrfs() {
        let mut img = vec![0u8; 1 << 17];
        put(&mut img, 0, b"XFSB");
        put(&mut img, 0x20, &U);
        put(&mut img, 0x6c, b"scratch");
        let i = probe_fs(&mut reader(&img)).unwrap();
        assert_eq!((i.fstype, i.uuid.as_str(), i.label.as_str()), ("xfs", U_TEXT, "scratch"));

        let mut img = vec![0u8; 1 << 17];
        put(&mut img, 0x10000 + 0x40, b"_BHRfS_M");
        put(&mut img, 0x10000 + 0x20, &U);
        put(&mut img, 0x10000 + 0x12b, b"pool");
        let i = probe_fs(&mut reader(&img)).unwrap();
        assert_eq!((i.fstype, i.uuid.as_str(), i.label.as_str()), ("btrfs", U_TEXT, "pool"));
    }

    #[test]
    fn swap_and_fat() {
        let mut img = vec![0u8; 1 << 16];
        put(&mut img, 4096 - 10, b"SWAPSPACE2");
        put(&mut img, 0x40c, &U);
        put(&mut img, 0x41c, b"swp");
        let i = probe_fs(&mut reader(&img)).unwrap();
        assert_eq!((i.fstype, i.uuid.as_str(), i.label.as_str()), ("swap", U_TEXT, "swp"));

        let mut img = vec![0u8; 1 << 16];
        put(&mut img, 510, &[0x55, 0xaa]);
        put(&mut img, 0x52, b"FAT32   ");
        put(&mut img, 0x43, &0xabcd1234u32.to_le_bytes());
        put(&mut img, 0x47, b"EFI SYSTEM ");
        let i = probe_fs(&mut reader(&img)).unwrap();
        assert_eq!((i.fstype, i.uuid.as_str(), i.label.as_str()), ("vfat", "ABCD-1234", "EFI SYSTEM"));
        // A boot sector without a FAT name is not FAT.
        put(&mut img, 0x52, b"        ");
        assert!(probe_fs(&mut reader(&img)).is_none());
        assert!(probe_fs(&mut reader(&[0u8; 100])).is_none());
    }

    #[test]
    fn gpt() {
        let mut img = vec![0u8; 1 << 16];
        put(&mut img, 512, b"EFI PART");
        put(&mut img, 512 + 72, &2u64.to_le_bytes());
        put(&mut img, 512 + 80, &4u32.to_le_bytes());
        put(&mut img, 512 + 84, &128u32.to_le_bytes());
        // Entry 2: type GUID non-zero, unique GUID with mixed endianness.
        let e = 2 * 512 + 128;
        put(&mut img, e, &[1; 16]);
        put(&mut img, e + 16, &[0x78, 0x56, 0x34, 0x12, 0xbc, 0x9a, 0xf0, 0xde, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        for (k, c) in "Büro".encode_utf16().enumerate() {
            put(&mut img, e + 56 + 2 * k, &c.to_le_bytes());
        }
        let p = gpt_partition(&mut reader(&img), 2).unwrap();
        assert_eq!((p.uuid.as_str(), p.label.as_str()), (U_TEXT, "Büro"));
        assert!(gpt_partition(&mut reader(&img), 1).is_none(), "unused entry");
        assert!(gpt_partition(&mut reader(&img), 5).is_none(), "past the table");
        assert!(gpt_partition(&mut reader(&img), 0).is_none());
    }

    #[test]
    fn mbr_and_lookup() {
        let mut img = vec![0u8; 512];
        put(&mut img, 510, &[0x55, 0xaa]);
        assert!(mbr_partuuid(&mut reader(&img), 1).is_none(), "no disk signature");
        put(&mut img, 0x1b8, &0x0a1b2c3du32.to_le_bytes());
        assert_eq!(mbr_partuuid(&mut reader(&img), 3).as_deref(), Some("0a1b2c3d-03"));

        let found = vec![
            Found { dev: "/dev/sda1".into(), ident: Some(Ident { fstype: "ext4", uuid: U_TEXT.into(), label: "My Data".into() }), part: Some(PartId { uuid: "0a1b2c3d-01".into(), label: "data".into() }) },
            Found { dev: "/dev/sdb1".into(), ident: Some(Ident { fstype: "vfat", uuid: "ABCD-1234".into(), label: String::new() }), part: None },
        ];
        assert_eq!(lookup(&found, "UUID", "12345678-9ABC-def0-1122-334455667788"), Some("/dev/sda1"));
        assert_eq!(lookup(&found, "UUID", "abcd-1234"), Some("/dev/sdb1"));
        assert_eq!(lookup(&found, "LABEL", "My Data"), Some("/dev/sda1"));
        assert_eq!(lookup(&found, "PARTUUID", "0a1b2c3d-01"), Some("/dev/sda1"));
        assert_eq!(lookup(&found, "PARTLABEL", "data"), Some("/dev/sda1"));
        assert_eq!(lookup(&found, "LABEL", ""), None, "an empty label matches nothing");
        assert_eq!(lookup(&found, "UUID", "nope"), None);
    }

    #[test]
    fn a_name_that_two_devices_share_matches_neither() {
        let ident = |uuid: &str, label: &str| Some(Ident { fstype: "ext4", uuid: uuid.into(), label: label.into() });
        let part = |uuid: &str, label: &str| Some(PartId { uuid: uuid.into(), label: label.into() });
        let found = vec![
            Found { dev: "/dev/sda1".into(), ident: ident(U_TEXT, "backup"), part: part("0a1b2c3d-01", "data") },
            // A clone of it, and a second device that shares only the label.
            Found { dev: "/dev/sdb1".into(), ident: ident(&U_TEXT.to_uppercase(), "backup"), part: part("0a1b2c3d-01", "data") },
            Found { dev: "/dev/sdc1".into(), ident: ident("ABCD-1234", "backup"), part: None },
            Found { dev: "/dev/sdd1".into(), ident: ident("1111-2222", "other"), part: None },
        ];
        for (tag, value, devs) in [
            ("UUID", U_TEXT, "/dev/sda1, /dev/sdb1"),
            ("LABEL", "backup", "/dev/sda1, /dev/sdb1, /dev/sdc1"),
            ("PARTUUID", "0A1B2C3D-01", "/dev/sda1, /dev/sdb1"),
            ("PARTLABEL", "data", "/dev/sda1, /dev/sdb1"),
        ] {
            let mut warned = Vec::new();
            assert_eq!(lookup_with(&found, tag, value, &mut |m| warned.push(m.to_string())), None, "{tag}={value}");
            assert_eq!(warned.len(), 1, "one warning for {tag}={value}");
            assert!(warned[0].contains(&format!("{tag}={value}")) && warned[0].contains(devs), "{}", warned[0]);
        }
        // What only one device has still resolves, without a word.
        let mut warned = Vec::new();
        assert_eq!(lookup_with(&found, "UUID", "abcd-1234", &mut |m| warned.push(m.to_string())), Some("/dev/sdc1"));
        assert_eq!(lookup_with(&found, "LABEL", "other", &mut |m| warned.push(m.to_string())), Some("/dev/sdd1"));
        assert_eq!(lookup_with(&found, "LABEL", "missing", &mut |m| warned.push(m.to_string())), None);
        assert!(warned.is_empty());
    }
}
