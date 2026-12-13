//! A small first-fit heap allocator.
//!
//! PID 1 is single-threaded and allocates only while reading configuration:
//! doubly-linked free list with boundary-tag coalescing over demand-paged `mmap`.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

use crate::sys;

const HEADER: usize = 16;
const FOOTER: usize = 8;
/// Minimum block size: `Header` (16) + `prev` link (8) + `footer` (8).
const MIN_BLOCK: usize = HEADER + 8 + FOOTER;
const ALIGN: usize = 16;
const USED: usize = 1;
const PREV_FREE: usize = 2;
const SIZE_MASK: usize = !7;
/// Initial mmap chunk (64 KiB) so small boots commit only a few pages.
const CHUNK: usize = 64 << 10;

/// Demand-paged anonymous mapping (zero RSS for untouched pages).
pub struct MmapBuf {
    ptr: *mut u8,
    len: usize,
    mapped: usize,
}

impl MmapBuf {
    pub fn empty() -> Self { MmapBuf { ptr: NonNull::dangling().as_ptr(), len: 0, mapped: 0 } }

    pub fn new(len: usize) -> sys::Res<Self> {
        if len == 0 {
            return Ok(Self::empty());
        }
        let mapped = (len + 4095) & !4095;
        Ok(MmapBuf { ptr: sys::mmap_anon(mapped)? as *mut u8, len, mapped })
    }

    /// Non-owning sub-region view into this mapping (`off + len <= self.len`).
    #[inline]
    pub fn region(&self, off: usize, len: usize) -> MmapRegion {
        debug_assert!(off + len <= self.len);
        MmapRegion { ptr: unsafe { self.ptr.add(off) }, len }
    }
}

impl Deref for MmapBuf {
    type Target = [u8];
    #[inline] fn deref(&self) -> &[u8] { unsafe { core::slice::from_raw_parts(self.ptr, self.len) } }
}

impl DerefMut for MmapBuf {
    #[inline] fn deref_mut(&mut self) -> &mut [u8] { unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) } }
}

impl Drop for MmapBuf {
    fn drop(&mut self) { if self.mapped != 0 { let _ = sys::munmap(self.ptr as usize, self.mapped); } }
}

/// Non-owning byte-slice view into a parent [`MmapBuf`] arena.
pub struct MmapRegion {
    ptr: *mut u8,
    len: usize,
}

impl MmapRegion {
    pub fn empty() -> Self { MmapRegion { ptr: NonNull::dangling().as_ptr(), len: 0 } }
}

impl Deref for MmapRegion {
    type Target = [u8];
    #[inline] fn deref(&self) -> &[u8] { unsafe { core::slice::from_raw_parts(self.ptr, self.len) } }
}

impl DerefMut for MmapRegion {
    #[inline] fn deref_mut(&mut self) -> &mut [u8] { unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) } }
}

#[repr(C)]
struct Header {
    /// Block size in bytes (including header) ORed with `USED | PREV_FREE`.
    word: usize,
    /// Next free block; meaningful only while free.
    next: Option<NonNull<Header>>,
}

const _: () = assert!(core::mem::size_of::<Header>() == HEADER);

#[inline(always)]
unsafe fn size_of_block(h: *mut Header) -> usize { (*h).word & SIZE_MASK }

#[inline(always)]
unsafe fn next_phys(h: *mut Header) -> *mut Header { (h as usize + size_of_block(h)) as *mut Header }

#[inline(always)]
unsafe fn footer_mut(h: *mut Header) -> *mut usize { (h as usize + size_of_block(h) - FOOTER) as *mut usize }

/// `prev` link stored at the start of a free block's payload.
#[inline(always)]
unsafe fn prev_link_mut(h: *mut Header) -> *mut Option<NonNull<Header>> {
    (h as usize + HEADER) as *mut Option<NonNull<Header>>
}

fn block_need(layout: Layout) -> Option<usize> {
    let n = layout.size().checked_add(ALIGN - 1)? & !(ALIGN - 1);
    Some(n.checked_add(HEADER)?.max(MIN_BLOCK))
}

fn align_front(addr: usize, align: usize) -> usize {
    if align <= ALIGN {
        return 0;
    }
    let payload = addr + HEADER;
    let front = ((payload + align - 1) & !(align - 1)) - payload;
    if front > 0 && front < MIN_BLOCK { front + align } else { front }
}

#[derive(Default)]
pub struct Stats {
    pub allocs: u64,
    pub frees: u64,
    pub live_bytes: usize,
    pub peak_bytes: usize,
    /// Allocations/frees counted after [`Heap::seal`]; should stay zero.
    pub runtime_allocs: u64,
    pub runtime_frees: u64,
}

pub struct Heap {
    head: Option<NonNull<Header>>,
    /// Lazy virgin bump frontier: pages beyond `bump_cur` are untouched (0 RSS).
    bump_cur: usize,
    bump_end: usize,
    stats: Stats,
    sealed: bool,
}

impl Heap {
    pub const fn new() -> Self {
        let stats = Stats { allocs: 0, frees: 0, live_bytes: 0, peak_bytes: 0, runtime_allocs: 0, runtime_frees: 0 };
        Heap { head: None, bump_cur: 0, bump_end: 0, stats, sealed: false }
    }

    pub fn stats(&self) -> &Stats { &self.stats }
    pub fn unseal(&mut self) { self.sealed = false; }

    pub fn seal(&mut self) {
        self.sealed = true;
        self.trim();
    }

    /// Return whole interior pages of free blocks to the kernel via `MADV_DONTNEED`,
    /// preserving the start page (header/links) and end page (footer).
    pub fn trim(&mut self) {
        let mut cur = self.head;
        while let Some(node) = cur {
            let h = node.as_ptr();
            unsafe {
                let begin = (h as usize + HEADER + 8 + 4095) & !4095;
                let end = (h as usize + size_of_block(h) - FOOTER) & !4095;
                if end > begin {
                    let _ = sys::madvise(begin, end - begin, sys::MADV_DONTNEED);
                }
                cur = (*h).next;
            }
        }
    }

    #[inline(always)]
    unsafe fn list_push(&mut self, h: *mut Header) {
        let old = self.head;
        (*h).next = old;
        *prev_link_mut(h) = None;
        if let Some(first) = old {
            *prev_link_mut(first.as_ptr()) = Some(NonNull::new_unchecked(h));
        }
        self.head = Some(NonNull::new_unchecked(h));
    }

    #[inline(always)]
    unsafe fn list_remove(&mut self, h: *mut Header) {
        let prev = *prev_link_mut(h);
        let next = (*h).next;
        match prev {
            Some(p) => (*p.as_ptr()).next = next,
            None => self.head = next,
        }
        if let Some(n) = next {
            *prev_link_mut(n.as_ptr()) = prev;
        }
    }

    /// Split off an optional leading alignment remainder at `h`, mark the
    /// allocated block at `h + front` as `USED`, and update stats.
    #[inline(always)]
    unsafe fn claim_block(&mut self, h: *mut Header, front: usize, b_size: usize) -> *mut Header {
        let prev_free = (*h).word & PREV_FREE;
        let b = (h as usize + front) as *mut Header;
        if front > 0 {
            (*h).word = front | prev_free;
            *footer_mut(h) = front;
            self.list_push(h);
        }
        (*b).word = b_size | USED | if front > 0 { PREV_FREE } else { prev_free };
        self.note_alloc(b_size - HEADER);
        b
    }

    fn add_chunk(&mut self, min: usize) -> bool {
        let Some(size) = min.checked_add(HEADER + 4095).map(|s| s.max(CHUNK) & !4095) else {
            return false;
        };
        let Ok(base) = sys::mmap_anon(size) else { return false };
        unsafe {
            // Epilogue at offset 0 (page 0): tail of the chunk stays untouched.
            (*(base as *mut Header)).word = HEADER | USED;
        }
        self.bump_cur = base;
        self.bump_end = base + size - HEADER;
        true
    }

    fn alloc(&mut self, layout: Layout) -> *mut u8 {
        if let Some(p) = self.alloc_in_free_list(layout).or_else(|| self.alloc_from_bump(layout)) {
            return p;
        }
        if !self.add_chunk(layout.size() + layout.align() + HEADER + MIN_BLOCK) {
            return core::ptr::null_mut();
        }
        self.alloc_from_bump(layout).unwrap_or(core::ptr::null_mut())
    }

    /// O(1) allocation from the virgin bump frontier of the active chunk.
    fn alloc_from_bump(&mut self, layout: Layout) -> Option<*mut u8> {
        let need = block_need(layout)?;
        let cur = self.bump_cur;
        let front = align_front(cur, layout.align());
        let next_cur = cur.checked_add(front)?.checked_add(need)?;
        if next_cur > self.bump_end {
            return None;
        }
        unsafe {
            let b = self.claim_block(cur as *mut Header, front, need);
            (*(next_cur as *mut Header)).word = HEADER | USED;
            self.bump_cur = next_cur;
            Some((b as usize + HEADER) as *mut u8)
        }
    }

    /// First fit over the doubly-linked free list, splitting leading/trailing remainders.
    fn alloc_in_free_list(&mut self, layout: Layout) -> Option<*mut u8> {
        let need = block_need(layout)?;
        let align = layout.align();
        let mut cur = self.head;
        unsafe {
            while let Some(node) = cur {
                let h = node.as_ptr();
                let hsize = size_of_block(h);
                if hsize >= need {
                    let front = align_front(h as usize, align);
                    if hsize >= front + need {
                        let rest = hsize - front - need;
                        let split_tail = rest >= MIN_BLOCK;
                        let b_size = if split_tail { need } else { need + rest };
                        self.list_remove(h);
                        let b = self.claim_block(h, front, b_size);
                        let after = (b as usize + b_size) as *mut Header;
                        if split_tail {
                            (*after).word = rest;
                            *footer_mut(after) = rest;
                            (*next_phys(after)).word |= PREV_FREE;
                            self.list_push(after);
                        } else {
                            (*after).word &= !PREV_FREE;
                        }
                        return Some((b as usize + HEADER) as *mut u8);
                    }
                }
                cur = (*h).next;
            }
        }
        None
    }

    fn note_alloc(&mut self, bytes: usize) {
        self.stats.live_bytes += bytes;
        self.stats.peak_bytes = self.stats.peak_bytes.max(self.stats.live_bytes);
        if self.sealed { self.stats.runtime_allocs += 1; } else { self.stats.allocs += 1; }
    }

    fn note_free(&mut self, bytes: usize) {
        self.stats.live_bytes = self.stats.live_bytes.saturating_sub(bytes);
        if self.sealed { self.stats.runtime_frees += 1; } else { self.stats.frees += 1; }
    }

    fn free(&mut self, p: *mut u8) {
        if p.is_null() {
            return;
        }
        unsafe {
            let b = p.sub(HEADER) as *mut Header;
            let freed_size = size_of_block(b);
            self.note_free(freed_size - HEADER);
            let next = next_phys(b);
            let merge_next = (*next).word & USED == 0; // epilogue is USED
            let merge_prev = (*b).word & PREV_FREE != 0;

            let begin = if merge_prev {
                let prev_size = *((b as usize - FOOTER) as *const usize);
                (b as usize - prev_size) as *mut Header
            } else {
                b
            };
            let mut total = freed_size;
            if merge_next {
                total += size_of_block(next);
                self.list_remove(next);
            }
            if merge_prev {
                total += size_of_block(begin);
                self.list_remove(begin);
            }

            (*begin).word = total | ((*begin).word & PREV_FREE);
            *footer_mut(begin) = total;
            (*next_phys(begin)).word |= PREV_FREE;
            self.list_push(begin);
        }
    }
}

/// Single-threaded global allocator (graninit never spawns threads).
pub struct Alloc;

struct SyncCell<T>(UnsafeCell<T>);
unsafe impl<T> Sync for SyncCell<T> {}

static HEAP: SyncCell<Heap> = SyncCell(UnsafeCell::new(Heap::new()));

pub fn heap_stats() -> &'static Stats { unsafe { &(*HEAP.0.get()).stats } }
pub fn seal_heap() { unsafe { (*HEAP.0.get()).seal() } }
pub fn unseal_heap() { unsafe { (*HEAP.0.get()).unseal() } }

unsafe impl GlobalAlloc for Alloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 { (*HEAP.0.get()).alloc(layout) }
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) { (*HEAP.0.get()).free(ptr) }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = self.alloc(layout);
        if !p.is_null() {
            core::ptr::write_bytes(p, 0, layout.size());
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Whether the page holding `addr` is resident (pagemap bit 63).
    fn resident(addr: usize) -> bool {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open("/proc/self/pagemap").unwrap();
        f.seek(SeekFrom::Start((addr / 4096 * 8) as u64)).unwrap();
        let mut b = [0u8; 8];
        f.read_exact(&mut b).unwrap();
        u64::from_le_bytes(b) >> 63 == 1
    }

    fn assert_fill(ptr: *const u8, len: usize, fill: u8, ctx: &str) {
        unsafe {
            for i in 0..len {
                assert_eq!(*ptr.add(i), fill, "{ctx}: mismatch at offset {i}");
            }
        }
    }

    fn check(ptr: *mut u8, layout: Layout, fill: u8) {
        assert!(!ptr.is_null());
        assert_eq!(ptr as usize % layout.align(), 0, "alignment");
        unsafe {
            core::ptr::write_bytes(ptr, fill, layout.size());
            let size = size_of_block(ptr.sub(HEADER) as *mut Header) - HEADER;
            assert!(size >= layout.size(), "block too small");
            assert!(size - layout.size() < ALIGN + MIN_BLOCK, "block too large: {size} vs {}", layout.size());
        }
    }

    fn verify(heap: &Heap, live: &[(usize, Layout, u8)]) {
        for &(p, l, fill) in live {
            assert_fill(p as *const u8, l.size(), fill, "live");
        }
        let (mut count, mut node, mut prev) = (0, heap.head, None);
        while let Some(h) = node {
            let hp = h.as_ptr();
            unsafe {
                assert_eq!(*prev_link_mut(hp), prev, "free list prev mismatch");
                assert_eq!((*hp).word & USED, 0, "used block in free list");
                assert_eq!(*footer_mut(hp), (*hp).word & SIZE_MASK, "footer mismatch");
                assert_eq!((*next_phys(hp)).word & PREV_FREE, PREV_FREE, "next block lacks PREV_FREE");
                assert!((*hp).word & SIZE_MASK >= MIN_BLOCK);
                node = (*hp).next;
            }
            prev = Some(h);
            count += 1;
            assert!(count < 100_000, "free list cycle");
        }
    }

    #[test]
    fn sealing_returns_free_pages_and_keeps_the_heap_intact() {
        let mut h = Heap::new();
        let big = Layout::from_size_align(40 << 10, 8).unwrap();
        let small = Layout::from_size_align(100, 8).unwrap();
        let (a, b, c, d) = (h.alloc(small), h.alloc(big), h.alloc(small), h.alloc(big));
        for p in [a, b, c, d] {
            assert!(!p.is_null());
        }
        unsafe {
            core::ptr::write_bytes(a, 0xa1, small.size());
            core::ptr::write_bytes(b, 0xb2, big.size());
            core::ptr::write_bytes(c, 0xc3, small.size());
            core::ptr::write_bytes(d, 0xd4, big.size());
        }
        let interior = |p: *mut u8| (p as usize + 8192) & !4095;
        assert!(resident(interior(b)) && resident(interior(d)));
        h.free(b);
        h.free(d);
        h.seal();
        assert!(!resident(interior(b)), "the free block's interior stayed resident");
        assert!(!resident(interior(d)));
        assert_fill(a, small.size(), 0xa1, "live a");
        assert_fill(c, small.size(), 0xc3, "live c");
        h.unseal();
        let e = h.alloc(big);
        assert_fill(interior(b) as *const u8, 4096, 0, "trimmed page");
        unsafe { core::ptr::write_bytes(e, 0xee, big.size()) };
        for p in [e, a, c] {
            h.free(p);
        }
        assert_eq!(h.stats.live_bytes, 0);
    }

    #[test]
    fn alloc_free_basic() {
        let mut h = Heap::new();
        let l = Layout::from_size_align(100, 8).unwrap();
        let p = h.alloc(l);
        check(p, l, 0xAB);
        h.free(p);
    }

    #[test]
    fn alignment_over_16() {
        let mut h = Heap::new();
        for align in [1usize, 2, 4, 8, 16, 32, 64, 4096] {
            let l = Layout::from_size_align(77, align).unwrap();
            let p = h.alloc(l);
            check(p, l, 0x5A);
            verify(&h, &[(p as usize, l, 0x5Au8)]);
            h.free(p);
        }
    }

    #[test]
    fn coalesces_and_reuses() {
        let mut h = Heap::new();
        let l = Layout::from_size_align(48, 8).unwrap();
        let ps: Vec<*mut u8> = (0..50).map(|_| h.alloc(l)).collect();
        for (i, &p) in ps.iter().enumerate() {
            check(p, l, i as u8);
        }
        for rem in 0..3 {
            for i in (rem..50).step_by(3) {
                h.free(ps[i]);
            }
        }
        let big = Layout::from_size_align(2000, 16).unwrap();
        let p = h.alloc(big);
        check(p, big, 1);
        verify(&h, &[(p as usize, big, 1u8)]);
        h.free(p);
    }

    #[test]
    fn survives_hostile_sequences() {
        let mut rng = 0x9E37_79B97F4A7C15u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for round in 0..6 {
            let mut h = Heap::new();
            let mut live: Vec<(usize, Layout, u8)> = Vec::new();
            for step in 0..4000 {
                if !live.is_empty() && next() % 3 == 0 {
                    let i = (next() as usize) % live.len();
                    let (p, l, fill) = live.swap_remove(i);
                    assert_fill(p as *const u8, l.size(), fill, "free");
                    for &(q, ql, _) in &live {
                        assert!(!(q < p + l.size() && p < q + ql.size()), "round {round} step {step}: overlap");
                    }
                    h.free(p as *mut u8);
                } else {
                    let size = (next() % 600) as usize;
                    let align = [1usize, 8, 16, 32, 64][(next() % 5) as usize];
                    let l = Layout::from_size_align(size, align).unwrap();
                    let fill = (next() & 0xff) as u8 | 1;
                    let p = h.alloc(l);
                    check(p, l, fill);
                    live.push((p as usize, l, fill));
                }
                if step % 97 == 0 {
                    verify(&h, &live);
                }
            }
            for &(p, l, fill) in &live {
                assert_fill(p as *const u8, l.size(), fill, "drain");
                h.free(p as *mut u8);
            }
            assert_eq!(h.stats.live_bytes, 0);
            verify(&h, &[]);
        }
    }

    #[test]
    fn zero_sized_allocations_get_their_own_block() {
        let mut h = Heap::new();
        let l = Layout::from_size_align(0, 1).unwrap();
        let (a, b, c) = (h.alloc(l), h.alloc(l), h.alloc(l));
        assert!(a != b && b != c && a != c);
        for p in [b, c, a] {
            h.free(p);
        }
        verify(&h, &[]);
        assert_eq!(h.stats.live_bytes, 0);
    }

    #[test]
    fn seal_counts_runtime_traffic() {
        let mut h = Heap::new();
        let l = Layout::from_size_align(10, 1).unwrap();
        let p = h.alloc(l);
        h.seal();
        assert_eq!(h.stats.runtime_allocs, 0);
        let q = h.alloc(l);
        h.free(p);
        h.free(q);
        assert_eq!(h.stats.runtime_allocs, 1);
        assert_eq!(h.stats.runtime_frees, 2);
    }
}
