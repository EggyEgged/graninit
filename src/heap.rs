//! A small first-fit heap allocator.
//!
//! PID 1 is single-threaded and allocates only while it reads its
//! configuration, so the allocator favours being tiny and easy to audit over
//! throughput: an address-ordered free list with boundary-tag coalescing.
//! Memory comes straight from `mmap` and is only committed when touched.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::NonNull;

use crate::sys;

const HEADER: usize = 16;
const FOOTER: usize = 8;
/// Smallest block that can hold a header, a `next` link and a footer. Every
/// block, allocated or free, is at least this large: a freed block needs all
/// three, so smaller allocations are simply given a block of this size.
const MIN_BLOCK: usize = HEADER + 8 + FOOTER;
const ALIGN: usize = 16;
/// Bit in `Header::word`: the block is allocated.
const USED: usize = 1;
/// Bit in `Header::word`: the physically preceding block is free.
const PREV_FREE: usize = 2;
const SIZE_MASK: usize = !7;
/// mmap granularity. Keep the initial chunk modest (64 KiB) so small boots
/// commit only a few pages instead of touching a distant epilogue.
const CHUNK: usize = 64 << 10;

/// Demand-paged anonymous mapping. Pages are zero-filled by the kernel on
/// first touch, so unused capacity costs zero RSS and zero page faults at boot.
pub struct MmapBuf {
    ptr: *mut u8,
    len: usize,
    mapped: usize,
}

impl MmapBuf {
    pub fn empty() -> Self {
        MmapBuf { ptr: core::ptr::NonNull::dangling().as_ptr(), len: 0, mapped: 0 }
    }

    pub fn new(len: usize) -> sys::Res<Self> {
        if len == 0 {
            return Ok(Self::empty());
        }
        let mapped = (len + 4095) & !4095;
        let addr = sys::mmap_anon(mapped)?;
        Ok(MmapBuf { ptr: addr as *mut u8, len, mapped })
    }

    /// Non-owning sub-region view into this mapping (`off + len <= self.len`).
    #[inline]
    pub fn region(&self, off: usize, len: usize) -> MmapRegion {
        debug_assert!(off + len <= self.len);
        MmapRegion { ptr: unsafe { self.ptr.add(off) }, len }
    }

    #[inline]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }
}

impl core::ops::Deref for MmapBuf {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl core::ops::DerefMut for MmapBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl Drop for MmapBuf {
    fn drop(&mut self) {
        if self.mapped != 0 {
            let _ = sys::munmap(self.ptr as usize, self.mapped);
        }
    }
}

/// Non-owning byte-slice view into a parent [`MmapBuf`] arena, allowing
/// multiple scratch buffers to share a single kernel VMA while remaining
/// independently borrowable via `core::mem::replace`.
pub struct MmapRegion {
    ptr: *mut u8,
    len: usize,
}

impl MmapRegion {
    pub fn empty() -> Self {
        MmapRegion { ptr: core::ptr::NonNull::dangling().as_ptr(), len: 0 }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }
}

impl core::ops::Deref for MmapRegion {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl core::ops::DerefMut for MmapRegion {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

#[repr(C)]
struct Header {
    /// Block size in bytes (including this header) ORed with `USED | PREV_FREE`.
    word: usize,
    /// Next free block in address order; meaningful only while the block is free.
    next: Option<NonNull<Header>>,
}

const _: () = assert!(core::mem::size_of::<Header>() == HEADER);

#[inline(always)]
unsafe fn size_of_block(h: *mut Header) -> usize {
    (*h).word & SIZE_MASK
}

#[inline(always)]
unsafe fn next_phys(h: *mut Header) -> *mut Header {
    (h as usize + size_of_block(h)) as *mut Header
}

#[inline(always)]
unsafe fn footer_mut(h: *mut Header) -> *mut usize {
    (h as usize + size_of_block(h) - FOOTER) as *mut usize
}

#[derive(Default)]
pub struct Stats {
    pub allocs: u64,
    pub frees: u64,
    pub live_bytes: usize,
    /// Most `live_bytes` ever was: what the boot needed at its busiest, and so
    /// the memory PID 1 keeps resident even after most of it is freed.
    pub peak_bytes: usize,
    /// Counterparts of the above counted after [`Heap::seal`] was called. PID 1
    /// seals its heap once boot is over; these should stay at zero.
    pub runtime_allocs: u64,
    pub runtime_frees: u64,
}

pub struct Heap {
    head: Option<NonNull<Header>>,
    stats: Stats,
    sealed: bool,
}

impl Heap {
    pub const fn new() -> Self {
        Heap { head: None, stats: Stats { allocs: 0, frees: 0, live_bytes: 0, peak_bytes: 0, runtime_allocs: 0, runtime_frees: 0 }, sealed: false }
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub fn seal(&mut self) {
        self.sealed = true;
        self.trim();
    }

    /// Hands the kernel the whole pages inside free blocks.
    ///
    /// Boot allocates and frees a lot (configuration text, tables, the
    /// copies units are made from): the resident part of the heap is its
    /// high-water mark, not what is live, and where that mark lands depends
    /// on how a few kilobytes happen to be laid out. Dropping the free pages
    /// makes the resident size what is in use. A free block keeps the page
    /// that holds its header and link at the start and the one with its
    /// footer at the end; everything between is zero-filled again on the
    /// next touch, which is fine: nothing reads a free block's payload.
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

    pub fn unseal(&mut self) {
        self.sealed = false;
    }

    fn add_chunk(&mut self, min: usize) -> bool {
        // Round up so that the first block's size is a multiple of ALIGN.
        let size = match min.checked_add(HEADER + ALIGN - 1) {
            Some(s) => s.max(CHUNK) & !(ALIGN - 1),
            None => return false,
        };
        let Ok(base) = sys::mmap_anon(size) else { return false };
        unsafe {
            let first = base as *mut Header;
            (*first).word = size - HEADER;
            *footer_mut(first) = size - HEADER;
            // Epilogue: an allocated zero-payload block that stops forward
            // coalescing and remembers whether the last real block is free.
            (*next_phys(first)).word = HEADER | USED | PREV_FREE;
            // The free list is kept in address order, so the new chunk's block
            // goes wherever its address says (mmap does not guarantee it is
            // higher than the previous chunks).
            let mut link: *mut Option<NonNull<Header>> = &mut self.head;
            while let Some(node) = *link {
                if (node.as_ptr() as usize) > base {
                    break;
                }
                link = &mut (*node.as_ptr()).next;
            }
            (*first).next = *link;
            *link = Some(NonNull::new_unchecked(first));
        }
        true
    }

    fn alloc(&mut self, layout: Layout) -> *mut u8 {
        if let Some(p) = self.alloc_in_chunk(layout) {
            return p;
        }
        if !self.add_chunk(layout.size() + layout.align() + HEADER + MIN_BLOCK) {
            return core::ptr::null_mut();
        }
        self.alloc_in_chunk(layout).unwrap_or(core::ptr::null_mut())
    }

    /// First fit over the address-ordered free list, splitting off leading
    /// (alignment) and trailing remainders as new free blocks.
    fn alloc_in_chunk(&mut self, layout: Layout) -> Option<*mut u8> {
        // Payload rounded up so that every block size is a multiple of ALIGN.
        let need = layout.size().checked_add(ALIGN - 1)? & !(ALIGN - 1);
        let need = need.checked_add(HEADER)?.max(MIN_BLOCK);
        let align = layout.align();

        let mut link: *mut Option<NonNull<Header>> = &mut self.head;
        unsafe {
            while let Some(node) = *link {
                let h = node.as_ptr();
                let hsize = size_of_block(h);
                if hsize >= need {
                    // Bytes to leave free in front so the payload is aligned.
                    let mut front = 0;
                    if align > ALIGN {
                        let payload = h as usize + HEADER;
                        front = ((payload + align - 1) & !(align - 1)) - payload;
                        if front > 0 && front < MIN_BLOCK {
                            front += align;
                        }
                    }
                    if hsize >= front + need {
                        let rest = hsize - front - need;
                        let split_tail = rest >= MIN_BLOCK;
                        // A remainder too small to be a block of its own is
                        // handed to the allocation.
                        let b_size = if split_tail { need } else { need + rest };
                        let succ = (*h).next;
                        let prev_free = (*h).word & PREV_FREE;
                        let b = (h as usize + front) as *mut Header;

                        // Leading remainder keeps this place in the free list.
                        if front > 0 {
                            (*h).word = front | prev_free;
                            *footer_mut(h) = front;
                        }
                        (*b).word = b_size | USED | if front > 0 { PREV_FREE } else { prev_free };

                        let after = (b as usize + b_size) as *mut Header;
                        if split_tail {
                            let k = after;
                            (*k).word = rest;
                            *footer_mut(k) = rest;
                            (*k).next = succ;
                            (*next_phys(k)).word |= PREV_FREE;
                        } else {
                            (*after).word &= !PREV_FREE;
                        }
                        // Relink: [h ->] b [-> k] replaces h in the list.
                        *link = if front > 0 {
                            (*h).next = if split_tail { NonNull::new(after) } else { succ };
                            Some(node)
                        } else if split_tail {
                            NonNull::new(after)
                        } else {
                            succ
                        };

                        self.note_alloc(b_size - HEADER);
                        return Some((b as usize + HEADER) as *mut u8);
                    }
                }
                link = &mut (*h).next;
            }
        }
        None
    }

    fn note_alloc(&mut self, bytes: usize) {
        self.stats.live_bytes += bytes;
        if self.stats.live_bytes > self.stats.peak_bytes {
            self.stats.peak_bytes = self.stats.live_bytes;
        }
        if self.sealed {
            self.stats.runtime_allocs += 1;
        } else {
            self.stats.allocs += 1;
        }
    }

    fn note_free(&mut self, bytes: usize) {
        self.stats.live_bytes = self.stats.live_bytes.saturating_sub(bytes);
        if self.sealed {
            self.stats.runtime_frees += 1;
        } else {
            self.stats.frees += 1;
        }
    }

    fn free(&mut self, p: *mut u8) {
        if p.is_null() {
            return;
        }
        let b = unsafe { (p as *mut u8).sub(HEADER) } as *mut Header;
        unsafe {
            let freed_size = size_of_block(b);
            self.note_free(freed_size - HEADER);
            let next = next_phys(b);
            let merge_next = (*next).word & USED == 0; // the epilogue is USED, so this stops there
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
            }
            if merge_prev {
                total += size_of_block(begin);
            }

            (*begin).word = total | ((*begin).word & PREV_FREE);
            *footer_mut(begin) = total;
            (*next_phys(begin)).word |= PREV_FREE;

            self.replace(b, next, merge_next, merge_prev);
        }
    }

    /// Puts the merged block back into the free list. When only the next
    /// neighbour was merged, the freed block takes that neighbour's place;
    /// when the previous neighbour was merged it is already listed.
    unsafe fn replace(&mut self, freed: *mut Header, next: *mut Header, merge_next: bool, merge_prev: bool) {
        let mut link: *mut Option<NonNull<Header>> = &mut self.head;
        let mut placed = merge_prev;
        while let Some(node) = *link {
            let h = node.as_ptr();
            let mut removed = false;
            if !placed && (h as usize) > (freed as usize) {
                *link = Some(NonNull::new_unchecked(freed));
                (*freed).next = Some(node);
                link = &mut (*freed).next;
                placed = true;
            }
            if merge_next && h == next {
                *link = (*h).next;
                removed = true;
            }
            if !removed {
                link = &mut (*h).next;
            }
        }
        if !placed {
            *link = Some(NonNull::new_unchecked(freed));
            (*freed).next = None;
        }
    }
}

/// The global allocator. Single-threaded by construction: graninit never
/// creates threads, so no locking is needed.
pub struct Alloc;

struct SyncCell<T>(UnsafeCell<T>);
unsafe impl<T> Sync for SyncCell<T> {}

static HEAP: SyncCell<Heap> = SyncCell(UnsafeCell::new(Heap::new()));


pub fn heap_stats() -> &'static Stats {
    unsafe { &(*HEAP.0.get()).stats }
}

pub fn seal_heap() {
    unsafe { (*HEAP.0.get()).seal() }
}

pub fn unseal_heap() {
    unsafe { (*HEAP.0.get()).unseal() }
}

unsafe impl GlobalAlloc for Alloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        (*HEAP.0.get()).alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        (*HEAP.0.get()).free(ptr)
    }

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

    #[test]
    fn sealing_returns_free_pages_and_keeps_the_heap_intact() {
        let mut h = Heap::new();
        let big = Layout::from_size_align(40 << 10, 8).unwrap();
        let small = Layout::from_size_align(100, 8).unwrap();
        let a = h.alloc(small);
        let b = h.alloc(big);
        let c = h.alloc(small);
        let d = h.alloc(big);
        for p in [a, b, c, d] {
            assert!(!p.is_null());
        }
        unsafe {
            core::ptr::write_bytes(a, 0xa1, small.size());
            core::ptr::write_bytes(b, 0xb2, big.size());
            core::ptr::write_bytes(c, 0xc3, small.size());
            core::ptr::write_bytes(d, 0xd4, big.size());
        }
        // Interior pages of both big blocks are resident now.
        let interior = |p: *mut u8| (p as usize + 8192) & !4095;
        assert!(resident(interior(b)) && resident(interior(d)));
        h.free(b);
        h.free(d);
        h.seal();
        assert!(!resident(interior(b)), "the free block's interior stayed resident");
        assert!(!resident(interior(d)));
        // What is live is untouched, and the heap still works over trimmed pages.
        unsafe {
            assert!((0..small.size()).all(|i| *a.add(i) == 0xa1) && (0..small.size()).all(|i| *c.add(i) == 0xc3));
        }
        h.unseal();
        let e = h.alloc(big);
        unsafe {
            let page = interior(b) as *const u8;
            assert!((0..4096).all(|i| *page.add(i) == 0), "a trimmed page reads back as zeros");
            core::ptr::write_bytes(e, 0xee, big.size());
        }
        h.free(e);
        h.free(a);
        h.free(c);
        assert_eq!(h.stats.live_bytes, 0);
    }

    fn heap() -> Heap {
        Heap::new()
    }

    fn check(_heap: &mut Heap, ptr: *mut u8, layout: Layout, fill: u8) {
        assert!(!ptr.is_null());
        assert_eq!(ptr as usize % layout.align(), 0, "alignment");
        unsafe {
            core::ptr::write_bytes(ptr, fill, layout.size());
            let size = size_of_block(ptr.sub(HEADER) as *mut Header) - HEADER;
            assert!(size >= layout.size(), "block too small");
            // Up to ALIGN-1 of rounding plus a trailing remainder below MIN_BLOCK.
            assert!(size - layout.size() < ALIGN + MIN_BLOCK, "block too large: {size} vs {}", layout.size());
        }
    }

    fn verify(heap: &Heap, live: &[(usize, Layout, u8)]) {
        // Every live allocation still holds its fill pattern.
        for (p, l, fill) in live {
            unsafe {
                for i in 0..l.size() {
                    assert_eq!(*((p + i) as *const u8), *fill, "corruption at offset {i}");
                }
            }
        }
        // Walk the free list: strictly ascending, every block free, footers match.
        let mut count = 0;
        let mut node = heap.head;
        let mut last = 0;
        while let Some(h) = node {
            let hp = h.as_ptr();
            unsafe {
                assert!((hp as usize) > last, "free list not ascending");
                assert_eq!((*hp).word & USED, 0, "used block in free list");
                assert_eq!(*footer_mut(hp), (*hp).word & SIZE_MASK, "footer mismatch");
                assert_eq!((*next_phys(hp)).word & PREV_FREE, PREV_FREE, "next block lacks PREV_FREE");
                assert!((*hp).word & SIZE_MASK >= MIN_BLOCK);
            }
            last = hp as usize;
            node = unsafe { (*hp).next };
            count += 1;
        }
        let _ = count;
    }

    #[test]
    fn alloc_free_basic() {
        let mut h = heap();
        let l = Layout::from_size_align(100, 8).unwrap();
        let p = h.alloc(l);
        check(&mut h, p, l, 0xAB);
        h.free(p);
    }

    #[test]
    fn alignment_over_16() {
        let mut h = heap();
        for align in [1usize, 2, 4, 8, 16, 32, 64, 4096] {
            let l = Layout::from_size_align(77, align).unwrap();
            let p = h.alloc(l);
            check(&mut h, p, l, 0x5A);
            verify(&h, &[(p as usize, l, 0x5Au8)]);
            h.free(p);
        }
    }

    #[test]
    fn coalesces_and_reuses() {
        let mut h = heap();
        let l = Layout::from_size_align(48, 8).unwrap();
        let ps: Vec<*mut u8> = (0..50).map(|_| h.alloc(l)).collect();
        for (i, p) in ps.iter().enumerate() {
            check(&mut h, *p, l, i as u8);
        }
        // Free in a scattered order, then everything must coalesce back into
        // one block big enough for a large allocation.
        for i in (0..50).step_by(3) {
            h.free(ps[i]);
        }
        for i in (1..50).step_by(3) {
            h.free(ps[i]);
        }
        for i in (2..50).step_by(3) {
            h.free(ps[i]);
        }
        let big = Layout::from_size_align(2000, 16).unwrap();
        let p = h.alloc(big);
        check(&mut h, p, big, 1);
        verify(&h, &[(p as usize, big, 1u8)]);
        h.free(p);
    }

    #[test]
    fn survives_hostile_sequences() {
        // A deterministic PRNG (xorshift) keeps the test reproducible.
        let mut rng = 0x9E37_79B97F4A7C15u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for round in 0..6 {
            let mut h = heap();
            let mut live: Vec<(usize, Layout, u8)> = Vec::new();
            for step in 0..4000 {
                if !live.is_empty() && next() % 3 == 0 {
                    let i = (next() as usize) % live.len();
                    let (p, l, fill) = live.swap_remove(i);
                    unsafe {
                        for k in 0..l.size() {
                            assert_eq!(*((p + k) as *const u8), fill, "round {round} step {step}: corruption");
                        }
                    }
                    // No live allocation may overlap the one being freed.
                    for (q, ql, _) in &live {
                        assert!(!(*q < p + l.size() && p < *q + ql.size()), "round {round} step {step}: overlap");
                    }
                    h.free(p as *mut u8);
                } else {
                    let size = (next() % 600) as usize;
                    let align = [1usize, 8, 16, 32, 64][(next() % 5) as usize];
                    let l = Layout::from_size_align(size, align).unwrap();
                    let fill = (next() & 0xff) as u8 | 1;
                    let p = h.alloc(l);
                    check(&mut h, p, l, fill);
                    live.push((p as usize, l, fill));
                }
                if step % 97 == 0 {
                    verify(&h, &live);
                }
            }
            for (p, l, fill) in &live {
                unsafe {
                    for k in 0..l.size() {
                        assert_eq!(*((*p + k) as *const u8), *fill);
                    }
                }
                h.free(*p as *mut u8);
            }
            assert_eq!(h.stats.live_bytes, 0);
            verify(&h, &[]);
        }
    }

    #[test]
    fn zero_sized_allocations_get_their_own_block() {
        // A 16-byte block cannot hold a footer next to its `next` link, so
        // freed blocks must never be that small.
        let mut h = heap();
        let l = Layout::from_size_align(0, 1).unwrap();
        let a = h.alloc(l);
        let b = h.alloc(l);
        let c = h.alloc(l);
        assert!(a != b && b != c && a != c);
        h.free(b);
        h.free(c);
        h.free(a);
        verify(&h, &[]);
        assert_eq!(h.stats.live_bytes, 0);
    }

    #[test]
    fn seal_counts_runtime_traffic() {
        let mut h = heap();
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
