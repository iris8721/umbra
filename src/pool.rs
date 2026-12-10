//! Per-VM size-class allocator for GC objects and the buffers they own
//! (inline string bytes, table hash slots). Every VM owns one (Gc::pool);
//! nothing here is process-wide, so an embedding host keeps its own global
//! allocator for everything else.
//!
//! Blocks up to 512 bytes come from 16-byte-granular classes, 513 B..64 KB
//! from power-of-two classes; both are carved out of 256 KB chunks and
//! recycled through per-class intrusive free lists. Larger blocks go to the
//! global allocator. Freed blocks are reused for later allocations of the
//! same class; chunks are returned when the VM is dropped. A VM is
//! single-threaded, so no locking.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};

const GRAIN: usize = 16;
const FINE_MAX: usize = 512;
const FINE: usize = FINE_MAX / GRAIN;
const MAX_SMALL: usize = 64 * 1024;
const CLASSES: usize = FINE + 7; // 1K, 2K, ... 64K
const CHUNK: usize = 256 * 1024;

pub(crate) struct Pool {
    free: [*mut u8; CLASSES],
    bump: *mut u8,
    end: *mut u8,
    chunks: Vec<*mut u8>,
}

#[inline(always)]
fn class_of(size: usize) -> Option<usize> {
    if size <= FINE_MAX { return Some(size.max(1).div_ceil(GRAIN) - 1); }
    if size > MAX_SMALL { return None; }
    Some(FINE + (size.next_power_of_two().trailing_zeros() as usize - 10))
}

#[inline(always)]
fn class_size(c: usize) -> usize {
    if c < FINE { (c + 1) * GRAIN } else { 1024 << (c - FINE) }
}

#[inline(always)]
fn big_layout(size: usize) -> Layout {
    Layout::from_size_align(size, GRAIN).expect("allocation too large")
}

impl Pool {
    pub(crate) fn new() -> Self {
        Pool { free: [std::ptr::null_mut(); CLASSES], bump: std::ptr::null_mut(), end: std::ptr::null_mut(), chunks: Vec::new() }
    }

    // A block of at least `size` bytes, 16-byte aligned. Never null.
    #[inline(always)]
    pub(crate) fn alloc(&mut self, size: usize) -> *mut u8 {
        let Some(c) = class_of(size) else { return Self::alloc_big(size) };
        let head = self.free[c];
        if !head.is_null() {
            // SAFETY: a free-list block stores the next free block in its first word.
            self.free[c] = unsafe { *head.cast::<*mut u8>() };
            return head;
        }
        self.carve(c)
    }

    #[inline(never)]
    fn carve(&mut self, c: usize) -> *mut u8 {
        let sz = class_size(c);
        if (self.end as usize) - (self.bump as usize) < sz {
            let layout = Layout::from_size_align(CHUNK, GRAIN).unwrap();
            // SAFETY: CHUNK is non-zero, so the layout is valid for alloc.
            let chunk = unsafe { alloc(layout) };
            if chunk.is_null() { handle_alloc_error(layout); }
            self.chunks.push(chunk);
            self.bump = chunk;
            // SAFETY: one past the end of the CHUNK-byte allocation.
            self.end = unsafe { chunk.add(CHUNK) };
        }
        let p = self.bump;
        // SAFETY: the check above leaves at least `sz` bytes between bump and end.
        self.bump = unsafe { p.add(sz) };
        p
    }

    #[cold]
    fn alloc_big(size: usize) -> *mut u8 {
        let layout = big_layout(size);
        // SAFETY: big_layout has a non-zero size (blocks this large exceed every class).
        let p = unsafe { alloc(layout) };
        if p.is_null() { handle_alloc_error(layout); }
        p
    }

    /// Returns a block to its size class.
    ///
    /// # Safety
    /// `p` must come from `self.alloc(size)` with the same `size` and not be
    /// used or freed again afterwards.
    #[inline(always)]
    pub(crate) unsafe fn free(&mut self, p: *mut u8, size: usize) {
        match class_of(size) {
            // SAFETY: `p` is a block of class `c` from alloc (this fn's contract), now unused: it can hold the free-list link.
            Some(c) => unsafe {
                *p.cast::<*mut u8>() = self.free[c];
                self.free[c] = p;
            },
            // SAFETY: `p` came from alloc_big(size), which used this layout (contract).
            None => unsafe { dealloc(p, big_layout(size)) },
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(CHUNK, GRAIN).unwrap();
        // SAFETY: each chunk was allocated with this layout and is freed once.
        for &c in &self.chunks { unsafe { dealloc(c, layout) }; }
    }
}

// Allocation through an optional pool: objects built outside any VM (or
// the globals table, which isn't a GC object) use the global allocator
// with the same size/alignment contract, so the free side only needs to
// know which one it was.
#[inline(always)]
pub(crate) fn alloc_in(pool: *mut Pool, size: usize) -> *mut u8 {
    // SAFETY: a non-null pool pointer is a live VM pool.
    if pool.is_null() { Pool::alloc_big(size) } else { unsafe { (*pool).alloc(size) } }
}

/// Frees a block from `alloc_in(pool, size)`.
///
/// # Safety
/// `p` must come from `alloc_in` with the same `pool` and `size`, and not
/// be used or freed again afterwards.
#[inline(always)]
pub(crate) unsafe fn free_in(pool: *mut Pool, p: *mut u8, size: usize) {
    // SAFETY: `p` came from alloc_in with this pool and size (contract).
    if pool.is_null() { unsafe { dealloc(p, big_layout(size)) } } else { unsafe { (*pool).free(p, size) } }
}
