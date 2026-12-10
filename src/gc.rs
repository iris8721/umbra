//! The garbage collector: incremental tri-color mark-sweep over the VM's
//! heap objects.
//!
//! # Safety invariants
//!
//! - **\[obj\]** Every address on the heap list, the gray lists,
//!   `fin_cands` and `weak_tables` is a registered object: allocated from
//!   `pool`, `#[repr(C)]` with its `GcHeader` first, of the type its
//!   `GcHeader::kind` names, and not yet freed (the sweep unlinks an object
//!   before freeing it, and the finalizer and weak lists drop dead entries
//!   first).
//! - **\[pool\]** `pool` is the `Box` allocated in `Gc::new`, freed only when
//!   the `Gc` drops.

use crate::value::Value;
use crate::vm::FxMap;

// Incremental tri-color mark-sweep, Lua 5.1-5.3 style. A cycle is a state
// machine — Pause → Propagate → Atomic → Sweep → Pause — advanced by
// step() calls from the VM's allocation checkpoints, with work per step
// proportional to bytes allocated since the last step (stepmul, 3200%).
// Two whites distinguish "unmarked this cycle" (cur_white) from "dead,
// awaiting sweep" (dead_white): the sweep frees dead_white and flips
// survivors to cur_white, so objects allocated mid-sweep are born the
// right white and are never mistaken for garbage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcColor { WhiteA, WhiteB, Gray, Black }

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GcKind { Str, Bytes, Table, Closure, BigInt, Native, Coroutine, Cell }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcPhase { Pause, Propagate, Atomic, Sweep }

#[inline(always)]
fn is_white(c: GcColor) -> bool { matches!(c, GcColor::WhiteA | GcColor::WhiteB) }

// Every heap object starts with this header (the structs in vm.rs are
// repr(C) with `gc` first, so the object pointer IS the header pointer).
// Marking reads color/kind through the value pointer itself — no side-table
// lookup — and the sweep walks the intrusive `next` list.
#[repr(C)]
pub struct GcHeader {
    pub color: GcColor,
    pub kind: GcKind,
    pub finalized: bool,
    // Per-kind spare byte (it sits in what would be padding). Tables: the
    // number of inline hash slots allocated after the struct in the same
    // pool block (0 = none), which the sweep needs to free the block.
    pub extra: u8,
    // Index into Gc::fin_cands for tables that had a __gc metatable attached
    // (u32::MAX = not a candidate). Lets the sweep unlink a freed candidate
    // in O(1) instead of leaving a stale pointer for the next atomic.
    pub fin_idx: u32,
    pub next: *mut GcHeader,
}

impl GcHeader {
    // Black until registered: an object allocated without a Vm is never
    // linked into the list, and Black keeps is_white_value/mark_value
    // treating it as live — the same "not tracked, not collectable" the old
    // map gave.
    pub fn new(kind: GcKind) -> Self {
        GcHeader { color: GcColor::Black, kind, finalized: false, extra: 0, fin_idx: u32::MAX, next: std::ptr::null_mut() }
    }
}

// Minimum allocation between GC steps; also the unit stepmul scales. 4KB
// keeps steps small enough that the longest pause is a small fraction of a
// full cycle while amortizing the checkpoint round-trip.
const STEP_GRANULE: usize = 4096;

// Largest hash part (in slots, a power of two) a presized table keeps
// inline: 8 slots hold up to 5 keys, covering typical record/object
// constructors.
const INLINE_SLOTS: usize = 8;

pub struct Gc {
    head:        *mut GcHeader,
    count:       usize,
    gray_list:   Vec<usize>,
    // Allocations since the last cycle started; a cycle is due once this
    // reaches threshold or 2x the live count at the end of the previous
    // cycle (Lua's default 200% pause). 1.5x measured slower on
    // allocation-heavy loops for a modest peak-heap saving.
    alloc_count: usize,
    live_after_collect: usize,
    // Same pacing in bytes: a few huge allocations (multi-KB strings, wide
    // table arrays) must not wait for the object-count threshold while dead
    // memory piles up — Lua paces its collector by bytes for the same reason.
    alloc_bytes: usize,
    live_bytes_after_collect: usize,
    // Bytes allocated since the last step; each step's work budget is this
    // times stepmul/100. Reset per step and at cycle start, so the first
    // propagate step doesn't inherit a whole Pause's worth of debt.
    bytes_since_step: usize,
    // Work per allocated byte, percent (Lua's stepmul). 3200 keeps a cycle's
    // span well under the 2x-live trigger gap, so in-flight garbage stays
    // bounded; each step is still only ~granule*32 of work against cycles
    // that run to megabytes.
    pub stepmul: u32,
    phase:       GcPhase,
    cur_white:   GcColor,
    dead_white:  GcColor,
    // Incremental sweep cursor: the last object kept so far (null = the next
    // candidate is head). Newborns prepend at head and are simply visited
    // like any other survivor — no self-pointer into `head` to maintain.
    sweep_prev:  *mut GcHeader,
    // Live bytes accumulated by the in-progress sweep; becomes
    // live_bytes_after_collect when the sweep finishes.
    live_bytes:  usize,
    // Weak tables marked this cycle, with the (weak keys, weak values) mode
    // they were traversed under; their entry cleanup is deferred to the
    // atomic step (Lua's grayagain) since liveness isn't final until then.
    // The mode is snapshotted at traversal: __mode can change before the
    // atomic step, and cleaning under the new mode would keep entries that
    // were never marked.
    weak_tables: Vec<(usize, bool, bool)>,
    // Coroutines traversed during propagation. Their stacks change without
    // a write barrier (resume swaps registers in and out), so the atomic
    // step traverses them again, like Lua's grayagain list for threads.
    grayagain:   Vec<usize>,
    // Tables that had a __gc metatable attached; the atomic step resurrects
    // whichever are still white. Entries are removed by the sweep via
    // header.fin_idx, so the list never holds a dangling pointer.
    fin_cands:   Vec<usize>,
    pub threshold: usize,
    // Byte-side pacing floor; twice the live-byte count at the end of the
    // previous cycle raises it the same way live_after_collect raises
    // `threshold` (Lua's default pause is 200%).
    pub byte_threshold: usize,
    // Host-only hard ceiling on live objects (0 = unlimited); unlike threshold
    // (which just triggers a collection attempt), exceeding this after a
    // collection is a real error — the script genuinely needs more than allowed.
    pub max_objects: usize,
    // (table, __gc fn) pairs found unreachable by the last collect, waiting
    // for the VM to run them. Both stay rooted (see Vm::gc_roots) until the
    // finalizer has returned, since running one can trigger a nested cycle.
    pub pending_finalizers: Vec<(usize, Value)>,
    pub running_finalizers: Vec<(usize, Value)>,
    // Work accounting for the pause-bound test: the largest single
    // non-forced step and the total work of the last completed cycle.
    max_step_work: usize,
    cycle_work: usize,
    last_cycle_work: usize,
    // Step count at which the dispatch loop's next checkpoint must return
    // to its head: 0 once a GC step is due (set by allocation or a step),
    // else the host's step budget (u64::MAX when unlimited). The loop head
    // re-derives it, so a checkpoint is one increment and one compare.
    pub check_at: u64,
    // This VM's allocator for GC objects (see pool.rs). Boxed and held as a
    // raw pointer so its address is stable while the VM moves: tables keep
    // it for their slot arrays.
    pool: *mut crate::pool::Pool,
}

impl Drop for Gc {
    fn drop(&mut self) {
        self.free_all();
        // SAFETY: [pool] the pool Box is freed only here, after every object went back to it.
        drop(unsafe { Box::from_raw(self.pool) });
    }
}

impl Gc {
    pub fn new() -> Self {
        Gc {
            head:        std::ptr::null_mut(),
            count:       0,
            gray_list:   Vec::new(),
            alloc_count: 0,
            live_after_collect: 0,
            alloc_bytes: 0,
            live_bytes_after_collect: 0,
            bytes_since_step: 0,
            stepmul:     3200,
            phase:       GcPhase::Pause,
            cur_white:   GcColor::WhiteA,
            dead_white:  GcColor::WhiteB,
            sweep_prev:  std::ptr::null_mut(),
            live_bytes:  0,
            weak_tables: Vec::new(),
            grayagain:   Vec::new(),
            fin_cands:   Vec::new(),
            threshold:   1024,
            byte_threshold: 1 << 20,
            max_objects: 0,
            pending_finalizers: Vec::new(),
            running_finalizers: Vec::new(),
            max_step_work: 0,
            cycle_work: 0,
            last_cycle_work: 0,
            check_at: 0,
            pool: Box::into_raw(Box::new(crate::pool::Pool::new())),
        }
    }

    // Allocates `obj` (a GC object struct with its GcHeader first) from the
    // pool and registers it.
    #[inline(always)]
    pub(crate) fn new_obj<T>(&mut self, obj: T) -> *mut u8 {
        // SAFETY: [pool] the pool is live while the Gc is.
        let p = unsafe { (*self.pool).alloc(std::mem::size_of::<T>()) }.cast::<T>();
        // SAFETY: `p` is a fresh pool block of size_of::<T>() bytes, 16-byte aligned.
        unsafe { p.write(obj); }
        self.register(p.cast::<u8>());
        p.cast::<u8>()
    }

    #[inline(always)]
    pub(crate) fn new_table(&mut self) -> *mut u8 {
        self.new_table_sized(0, 0)
    }

    // A table presized for `narr` array items and `nhash` keys (the
    // constructor's field counts), so filling it never regrows. A small
    // hash part (up to INLINE_SLOTS slots) lives inline after the Table in
    // the same pool block: one allocation, one free, one cache region.
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "cap is at most INLINE_SLOTS on this path (checked above)")]
    pub(crate) fn new_table_sized(&mut self, narr: usize, nhash: usize) -> *mut u8 {
        use crate::vm::{KeyMap, Slot, Table};
        let cap = if nhash > 0 { KeyMap::cap_for_keys(nhash) } else { 0 };
        if cap == 0 || cap > INLINE_SLOTS {
            let mut t = Table::new_in(self.pool);
            if narr > 0 { t.array.reserve_exact(narr); }
            if nhash > 0 { t.hash = KeyMap::with_keys_in(self.pool, nhash); }
            return self.new_obj(t);
        }
        let size = std::mem::size_of::<Table>() + cap * std::mem::size_of::<Slot>();
        // SAFETY: [pool] a fresh pool block sized for the Table plus `cap` inline slots.
        unsafe {
            let p = (*self.pool).alloc(size).cast::<Table>();
            let slots = p.cast::<u8>().add(std::mem::size_of::<Table>()).cast::<Slot>();
            let mut t = Table::new_in(self.pool);
            t.hash = KeyMap::inline_at(self.pool, slots, cap);
            if narr > 0 { t.array.reserve_exact(narr); }
            t.gc.extra = cap as u8;
            p.write(t);
            self.register(p.cast::<u8>());
            p.cast::<u8>()
        }
    }

    // A registered closure for `proto` with `n` nil upvalue slots inline;
    // the caller fills them before the next collection step can run.
    #[inline(always)]
    pub(crate) fn new_closure(&mut self, proto: *const crate::chunk::Proto, n: usize) -> *mut crate::vm::LuaClosure {
        use crate::vm::LuaClosure;
        // SAFETY: [pool] the pool is live while the Gc is.
        let p = unsafe { (*self.pool).alloc(crate::vm::closure_alloc_size(n)) }.cast::<LuaClosure>();
        // SAFETY: [pool] a fresh pool block of closure_alloc_size(n) bytes, filled before registering.
        unsafe {
            p.write(LuaClosure { gc: GcHeader::new(GcKind::Closure), proto, nupvals: n });
            let up = (*p).upvals_ptr();
            for i in 0..n { up.add(i).write(Value::nil()); }
        }
        self.register(p.cast::<u8>());
        p
    }

    // A registered string of `len` bytes written by `fill` (see new_string_in).
    #[inline(always)]
    pub(crate) fn new_string_with(&mut self, len: usize, fill: impl FnOnce(&mut [u8])) -> *mut u8 {
        let p = crate::vm::new_string_in(self.pool, len, fill);
        self.register(p);
        p
    }

    pub(crate) fn new_string(&mut self, bytes: &[u8]) -> *mut u8 {
        self.new_string_with(bytes.len(), |d| d.copy_from_slice(bytes))
    }

    // The allocation functions already filled in the header's kind; this
    // links the object into the heap list, whitens it for the current cycle,
    // and accounts for it. Only pool-allocated objects may be registered:
    // the sweep frees them back to the pool.
    #[inline(always)]
    pub(crate) fn register(&mut self, ptr: *mut u8) {
        // SAFETY: [obj] `ptr` is a GC object, so it starts with its GcHeader.
        let h = unsafe { &mut *ptr.cast::<GcHeader>() };
        h.color = self.cur_white;
        h.next = self.head;
        self.head = h;
        self.count += 1;
        self.alloc_count += 1;
        let bytes = object_bytes(ptr as usize, h.kind);
        self.alloc_bytes += bytes;
        self.bytes_since_step += bytes;
        if self.should_step() { self.check_at = 0; }
    }

    pub fn should_collect(&self) -> bool {
        self.alloc_count >= self.threshold.max(self.live_after_collect * 2)
            || self.alloc_bytes >= self.byte_threshold.max(self.live_bytes_after_collect * 2)
            || (self.max_objects != 0 && self.count >= self.max_objects)
    }

    // A checkpoint should hand control to the collector: either a cycle is
    // due (Pause) or one is in progress and enough was allocated to pay for
    // another step.
    #[inline(always)]
    pub fn should_step(&self) -> bool {
        if self.phase == GcPhase::Pause {
            self.should_collect()
        } else {
            self.bytes_since_step >= STEP_GRANULE
        }
    }

    // Cycle start and the atomic step both need the root set; the VM gathers
    // it only for those phases so ordinary steps don't pay for the scan.
    #[inline(always)]
    pub fn needs_roots(&self) -> bool {
        self.phase == GcPhase::Pause || self.phase == GcPhase::Atomic
    }

    pub fn phase(&self) -> GcPhase { self.phase }
    pub fn live_count(&self) -> usize { self.count }
    #[cfg(test)]
    pub fn max_step_work(&self) -> usize { self.max_step_work }
    #[cfg(test)]
    pub fn last_cycle_work(&self) -> usize { self.last_cycle_work }

    // Advance the state machine by roughly bytes_since_step * stepmul/100
    // worth of work. `forced` marks steps from an explicit full collect:
    // they run with an unbounded budget and stay out of max_step_work.
    // Returns the work done, in charged bytes.
    pub fn step(
        &mut self,
        roots: Option<Vec<Value>>,
        string_cache: &mut FxMap<String, Value>,
        forced: bool,
    ) -> usize {
        let work = if forced {
            usize::MAX / 4
        } else {
            (self.bytes_since_step * self.stepmul as usize / 100).max(1)
        };
        self.bytes_since_step = 0;
        let mut done = 0usize;
        match self.phase {
            GcPhase::Pause => {
                let Some(roots) = roots else { return 0 };
                self.start_cycle(roots);
            }
            GcPhase::Propagate => {
                done += self.propagate_step(work);
                if self.gray_list.is_empty() { self.phase = GcPhase::Atomic; }
            }
            GcPhase::Atomic => {
                done += self.atomic(roots.expect("atomic step needs roots"), string_cache);
            }
            GcPhase::Sweep => {
                done += self.sweep_step(work);
            }
        }
        self.cycle_work += done;
        if !forced { self.max_step_work = self.max_step_work.max(done); }
        if self.should_step() { self.check_at = 0; }
        done
    }

    fn start_cycle(&mut self, roots: Vec<Value>) {
        debug_assert_eq!(self.phase, GcPhase::Pause);
        // Empty between cycles (the barrier only marks while a cycle is
        // marking); cleared defensively.
        self.gray_list.clear();
        self.weak_tables.clear();
        self.grayagain.clear();
        self.cycle_work = 0;
        self.phase = GcPhase::Propagate;
        // The trigger counts allocations since the last cycle STARTED, not
        // since it ended: resetting here keeps the inter-cycle gap at the
        // same 2x-live the stop-the-world collector had, instead of adding
        // a full gap on top of whatever the in-flight cycle already spanned.
        self.alloc_count = 0;
        self.alloc_bytes = 0;
        for v in roots { self.mark_value(v); }
    }

    // Pop gray objects and mark their children until the budget is spent.
    // Always pops at least one so a tiny budget can't starve the cycle.
    fn propagate_step(&mut self, budget: usize) -> usize {
        let mut done = 0usize;
        while let Some(ptr) = self.gray_list.pop() {
            // SAFETY: [obj] gray-list entries are live registered objects.
            let kind = unsafe {
                let h = &mut *(ptr as *mut GcHeader);
                h.color = GcColor::Black;
                h.kind
            };
            done += object_bytes(ptr, kind).max(1);
            self.traverse(ptr, kind);
            if done >= budget { break; }
        }
        done
    }

    // The one uninterruptible step: re-mark roots (registers, globals and
    // parked coroutine stacks may have changed since the cycle started),
    // drain the grays the write barrier produced, resolve ephemerons,
    // resurrect finalizable objects, clear dead weak entries, prune the
    // string cache, then flip the whites and hand off to the sweep.
    fn atomic(&mut self, roots: Vec<Value>, string_cache: &mut FxMap<String, Value>) -> usize {
        debug_assert_eq!(self.phase, GcPhase::Atomic);
        let mut done = 0usize;
        for v in roots { done += self.mark_value(v); }
        done += self.propagate_step(usize::MAX / 4);
        // Coroutines traversed earlier may have run since; re-traverse
        // their current stacks (phase is Atomic, so this doesn't requeue).
        for co in std::mem::take(&mut self.grayagain) {
            self.traverse_coroutine(co);
        }
        done += self.propagate_step(usize::MAX / 4);
        self.mark_ephemerons();

        // Unreachable tables with a __gc metatable are resurrected for one
        // more cycle: marking the table reaches its metatable and the
        // finalizer through normal propagation, so __gc(table) can run after
        // this sweep. An object is finalized at most once. Must happen here,
        // before the sweep starts freeing — resurrecting an object whose
        // children were already freed would mark through dangling pointers.
        {
            use crate::vm::Table;
            let mut resurrected = false;
            for i in 0..self.fin_cands.len() {
                let ptr = self.fin_cands[i];
                // SAFETY: [obj] fin_cands holds live registered tables; a table's metatable is live.
                unsafe {
                    let h = &mut *(ptr as *mut GcHeader);
                    if !is_white(h.color) || h.finalized { continue; }
                    let t = &*(ptr as *const Table);
                    let Some(mt_ptr) = t.metatable else { continue };
                    let mt = &*mt_ptr;
                    if let Some(gc_fn) = mt.get_str("__gc") {
                        h.finalized = true;
                        done += self.mark_value(Value::table(ptr as *mut u8));
                        self.pending_finalizers.push((ptr, gc_fn));
                        resurrected = true;
                    }
                }
            }
            if resurrected {
                done += self.propagate_step(usize::MAX / 4);
                self.mark_ephemerons();
            }
        }

        // A table with __mode 'k'/'v' skipped marking those entries during
        // propagation, so drop any still-White (unreachable) entries here,
        // before the sweep frees them out from under a stale reference.
        {
            use crate::vm::{Table, TableKey};
            for i in 0..self.weak_tables.len() {
                let (ptr, weak_keys, weak_values) = self.weak_tables[i];
                // SAFETY: [obj] weak_tables holds live registered tables.
                let t = unsafe { &mut *(ptr as *mut Table) };
                if weak_values {
                    for slot in t.array.iter_mut() {
                        if self.is_white_value(*slot) { *slot = Value::nil(); }
                    }
                }
                t.hash.retain(|k, v| {
                    if weak_values && self.is_white_value(*v) { return false; }
                    if weak_keys {
                        if let TableKey::Ptr(bits) = k
                            && self.is_white_value(Value::from_raw(*bits)) { return false; }
                        if let TableKey::Str(p) = k
                            && self.is_white_value(Value::string(*p)) { return false; }
                    }
                    true
                });
            }
            done += self.weak_tables.len() + self.fin_cands.len();
        }

        // The string cache doesn't root its strings, so drop entries whose
        // string is still White — must run before the sweep re-whitens.
        done += string_cache.len();
        string_cache.retain(|_, v| !self.is_white_value(*v));

        // Flip the whites: everything still cur_white becomes dead_white and
        // is what the sweep frees; newborns from here on get the new
        // cur_white and are never mistaken for this cycle's garbage.
        std::mem::swap(&mut self.cur_white, &mut self.dead_white);
        self.sweep_prev = std::ptr::null_mut();
        self.live_bytes = 0;
        self.phase = GcPhase::Sweep;
        done
    }

    // Free dead_white objects until the budget is spent; survivors flip to
    // cur_white so the next cycle needs no reset pass. Always examines at
    // least one object. The cursor is the last kept object, so a freed head
    // just moves head forward and prepended newborns are visited in stride.
    fn sweep_step(&mut self, budget: usize) -> usize {
        let mut done = 0usize;
        // The cursor lives in a local for the batch (written back below);
        // each object's size is computed once for both the work budget and
        // the survivors' live-byte total.
        let mut prev = self.sweep_prev;
        let dead = self.dead_white;
        let white = self.cur_white;
        loop {
            // SAFETY: [obj] `prev` is null or a live object on the heap list.
            let cur = unsafe { if prev.is_null() { self.head } else { (*prev).next } };
            if cur.is_null() {
                self.sweep_prev = prev;
                self.finish_cycle();
                return done;
            }
            // SAFETY: [obj] `cur` is a live object on the heap list; it is unlinked before it is freed.
            unsafe {
                let h = &mut *cur;
                let kind = h.kind;
                let size = object_bytes(cur as usize, kind);
                done += size.max(1);
                if h.color == dead {
                    if prev.is_null() {
                        self.head = h.next;
                    } else {
                        (*prev).next = h.next;
                    }
                    // Keep fin_cands free of dangling pointers: swap-remove
                    // the freed table's slot and fix the moved entry's index.
                    let idx = h.fin_idx;
                    if idx != u32::MAX {
                        let moved = *self.fin_cands.last().unwrap();
                        self.fin_cands.swap_remove(idx as usize);
                        if moved != cur as usize {
                            (*(moved as *mut GcHeader)).fin_idx = idx;
                        }
                    }
                    self.count -= 1;
                    free_object(self.pool, cur as usize, kind);
                } else {
                    h.color = white;
                    self.live_bytes += size;
                    prev = cur;
                }
            }
            if done >= budget { break; }
        }
        self.sweep_prev = prev;
        done
    }

    fn finish_cycle(&mut self) {
        self.phase = GcPhase::Pause;
        self.live_after_collect = self.count;
        self.live_bytes_after_collect = self.live_bytes;
        self.last_cycle_work = self.cycle_work;
    }

    // Full drain, used by the atomic step and its ephemeron fixpoint.
    fn propagate(&mut self) {
        while let Some(ptr) = self.gray_list.pop() {
            // SAFETY: [obj] gray-list entries are live registered objects.
            let kind = unsafe {
                let h = &mut *(ptr as *mut GcHeader);
                h.color = GcColor::Black;
                h.kind
            };
            self.traverse(ptr, kind);
        }
    }

    #[inline(always)]
    fn traverse(&mut self, ptr: usize, kind: GcKind) {
        match kind {
            GcKind::Str | GcKind::Bytes | GcKind::BigInt => {}
            GcKind::Table     => self.propagate_table(ptr),
            GcKind::Closure   => self.propagate_closure(ptr),
            GcKind::Native    => self.propagate_native(ptr),
            GcKind::Cell      => {
                // SAFETY: [obj] `ptr` is a live cell (its header kind says so).
                let v = unsafe { (*(ptr as *const crate::vm::UpCell)).v };
                self.mark_value(v);
            }
            GcKind::Coroutine => {
                if self.phase != GcPhase::Atomic { self.grayagain.push(ptr); }
                self.traverse_coroutine(ptr);
            }
        }
    }

    pub fn free_all(&mut self) {
        let mut h = self.head;
        while !h.is_null() {
            // SAFETY: [obj] every object on the heap list is live and freed exactly once here.
            unsafe {
                let next = (*h).next;
                free_object(self.pool, h as usize, (*h).kind);
                h = next;
            }
        }
        self.head = std::ptr::null_mut();
        self.count = 0;
        self.gray_list.clear();
        self.weak_tables.clear();
        self.grayagain.clear();
        self.fin_cands.clear();
        self.pending_finalizers.clear();
        self.running_finalizers.clear();
        self.alloc_count = 0;
        self.alloc_bytes = 0;
        self.bytes_since_step = 0;
        self.live_after_collect = 0;
        self.live_bytes_after_collect = 0;
        self.phase = GcPhase::Pause;
    }

    // The GC pointer inside a value, if it has one.
    #[inline(always)]
    fn gc_ptr(v: Value) -> Option<*mut u8> {
        if v.is_string() { v.as_string() }
        else if v.is_table() { v.as_table() }
        else if v.is_closure() { v.as_closure() }
        else if v.is_bigint() { v.as_bigint() }
        else if v.is_userdata() { crate::vm::native_ptr(v).map(<*mut _>::cast::<u8>) }
        else if v.is_coroutine() { v.as_coroutine() }
        else if v.is_bytes() { v.as_bytes_ptr() }
        else if v.is_cell() { v.as_cell() }
        else { None }
    }

    // A GC-tracked value still White (either shade) hasn't been marked
    // reachable this cycle.
    #[inline(always)]
    pub(crate) fn is_white_value(&self, v: Value) -> bool {
        match Self::gc_ptr(v) {
            // SAFETY: [obj] gc_ptr only yields pointers of live heap values (crate::vm [live]).
            Some(p) => unsafe { is_white((*(p as *const GcHeader)).color) },
            None => false,
        }
    }

    // White → gray (or straight to black for leaf kinds). Returns the
    // object's charged size when it newly marked it, 0 otherwise.
    fn mark_value(&mut self, v: Value) -> usize {
        let Some(ptr) = Self::gc_ptr(v) else { return 0 };
        // SAFETY: [obj] `ptr` is a GC object, so it starts with its GcHeader.
        let h = unsafe { &mut *ptr.cast::<GcHeader>() };
        if !is_white(h.color) { return 0; }
        match h.kind {
            // Leaf kinds have no outgoing edges: straight to black, no gray
            // round-trip through propagate().
            GcKind::Str | GcKind::Bytes | GcKind::BigInt => { h.color = GcColor::Black; }
            _ => {
                h.color = GcColor::Gray;
                self.gray_list.push(ptr as usize);
            }
        }
        object_bytes(ptr as usize, h.kind)
    }

    // Forward write barrier: storing a white value where the collector may
    // already have scanned past it (a black table, a closure's upvalue
    // array, the globals table) marks the value now instead of letting the
    // sweep free a live object. Cheap when idle: callers gate this behind a
    // single color check, and it early-outs unless a cycle is
    // actually marking. During the sweep it does nothing: every value a
    // program can store then is live (a survivor or a newborn of the
    // current white), and marking would leave objects gray/black past the
    // sweep cursor — never traversed next cycle, so their children could
    // be freed under them.
    #[inline(always)]
    fn marking(&self) -> bool {
        matches!(self.phase, GcPhase::Propagate | GcPhase::Atomic)
    }

    #[inline(always)]
    pub(crate) fn barrier_val(&mut self, v: Value) {
        if self.marking() && self.is_white_value(v) {
            self.mark_value(v);
        }
    }

    // Slow path for Table::raw_set's barrier: the table is known black, so
    // both the stored value and a heap-allocated key need marking. Keys
    // matter too — a white string key in a black table would dangle after
    // the sweep just like a white value would.
    #[cold]
    #[inline(never)]
    pub(crate) fn barrier_store(&mut self, key: Value, val: Value) {
        if !self.marking() { return; }
        if self.is_white_value(key) { self.mark_value(key); }
        if self.is_white_value(val) { self.mark_value(val); }
    }

    // A table that just got a metatable with __gc becomes a finalizer
    // candidate for every future cycle until it's freed. Like Lua, __gc is
    // only noticed when the metatable is attached — adding the field to an
    // already-installed metatable doesn't make the table finalizable.
    #[expect(clippy::cast_possible_truncation, reason = "the finalizer candidate list is bounded by the object count limit, below u32::MAX")]
    pub(crate) fn add_fin_candidate(&mut self, t: *mut u8) {
        // SAFETY: [obj] `t` is a live table, so it starts with its GcHeader.
        let h = unsafe { &mut *t.cast::<GcHeader>() };
        if h.fin_idx == u32::MAX {
            h.fin_idx = self.fin_cands.len() as u32;
            self.fin_cands.push(t as usize);
        }
    }

    fn propagate_closure(&mut self, ptr: usize) {
        use crate::vm::LuaClosure;
        // SAFETY: [obj] `ptr` is a live closure (its header kind says so).
        let c = unsafe { &*(ptr as *const LuaClosure) };
        for &v in c.upvals() { self.mark_value(v); }
    }

    fn propagate_native(&mut self, ptr: usize) {
        use crate::vm::NativeFn;
        // SAFETY: [obj] `ptr` is a live native function (its header kind says so).
        let n = unsafe { &*(ptr as *const NativeFn) };
        for &v in n.upvals.iter() { self.mark_value(v); }
    }

    // A coroutine's struct holds its own stack while suspended, and the
    // resumer's parked stack while it runs; either way it's live state.
    fn traverse_coroutine(&mut self, ptr: usize) {
        use crate::vm::Coroutine;
        // SAFETY: [obj] `ptr` is a live coroutine (its header kind says so).
        let co = unsafe { &*(ptr as *const Coroutine) };
        self.mark_value(co.fn_val);
        for &v in co.regs.iter() { self.mark_value(v); }
        for f in co.frames.iter() {
            for &v in f.varargs.iter() { self.mark_value(v); }
            self.mark_value(f.callable);
        }
    }

    fn propagate_table(&mut self, ptr: usize) {
        use crate::vm::{Table, TableKey};
        // SAFETY: [obj] `ptr` is a live table (its header kind says so).
        let t = unsafe { &*(ptr as *const Table) };
        let (weak_keys, weak_values) = table_weak_mode(t);
        if weak_keys || weak_values {
            // Weak entries are resolved at atomic, when liveness is final;
            // record the table so it gets cleaned (and, for weak keys, its
            // ephemeron values marked) there.
            self.weak_tables.push((ptr, weak_keys, weak_values));
        }
        if !weak_values {
            for &v in t.array.iter() { self.mark_value(v); }
        }
        if !weak_keys {
            for (k, v) in t.hash.iter() {
                match k {
                    TableKey::Ptr(bits) => { self.mark_value(Value::from_raw(*bits)); }
                    TableKey::Str(p)    => { self.mark_value(Value::string(*p)); }
                    _ => {}
                }
                if !weak_values { self.mark_value(*v); }
            }
        }
        if let Some(mt) = t.metatable {
            self.mark_value(Value::table(mt.cast::<u8>()));
        }
    }

    // Weak-key tables defer marking a value until its key is reachable, but
    // marking that value can make further keys (and their values) reachable,
    // so this runs to a fixpoint. Called by the atomic step after each
    // drain. Only weak-key-not-weak-value tables mark here: for 'kv' tables
    // a live key must not rescue a dead value.
    fn mark_ephemerons(&mut self) {
        use crate::vm::{Table, TableKey};
        loop {
            let mut marked_any = false;
            for i in 0..self.weak_tables.len() {
                let (ptr, weak_keys, weak_values) = self.weak_tables[i];
                // SAFETY: [obj] ephemeron entries are live registered tables.
                let t = unsafe { &*(ptr as *const Table) };
                if !weak_keys || weak_values { continue; }
                let pending: Vec<Value> = t.hash.iter()
                    .filter(|(k, v)| {
                        let key_live = match k {
                            TableKey::Ptr(bits) => !self.is_white_value(Value::from_raw(*bits)),
                            TableKey::Str(p)    => !self.is_white_value(Value::string(*p)),
                            _ => true,
                        };
                        key_live && self.is_white_value(**v)
                    })
                    .map(|(_, v)| *v)
                    .collect();
                for v in pending {
                    self.mark_value(v);
                    marked_any = true;
                }
            }
            if !marked_any { break; }
            self.propagate();
        }
    }
}

// Drops a registered object and returns its block to the pool it came from.
fn free_object(pool: *mut crate::pool::Pool, ptr: usize, kind: GcKind) {
    use crate::vm::{Coroutine, GcBigInt, LuaClosure, NativeFn, RtBytes, RtString, Table, UpCell};
    /// # Safety
    /// `ptr` must be a registered object of type `T` from `pool`, freed only here.
    unsafe fn release<T>(pool: *mut crate::pool::Pool, ptr: usize) {
        // SAFETY: this fn's contract: a registered `T` from `pool`.
        unsafe {
            std::ptr::drop_in_place(ptr as *mut T);
            (*pool).free(ptr as *mut u8, std::mem::size_of::<T>());
        }
    }
    // SAFETY: [obj] callers pass a registered object of the given kind, unlinked from every list.
    unsafe {
        match kind {
            GcKind::Str => {
                let size = crate::vm::string_alloc_size((*(ptr as *const RtString)).len);
                (*pool).free(ptr as *mut u8, size);
            }
            GcKind::Bytes   => release::<RtBytes>(pool, ptr),
            GcKind::Table   => {
                let size = table_block_size((*(ptr as *const Table)).gc.extra);
                std::ptr::drop_in_place(ptr as *mut Table);
                (*pool).free(ptr as *mut u8, size);
            }
            GcKind::Closure => (*pool).free(ptr as *mut u8, crate::vm::closure_alloc_size((*(ptr as *const LuaClosure)).nupvals)),
            GcKind::BigInt  => release::<GcBigInt>(pool, ptr),
            GcKind::Native  => release::<NativeFn>(pool, ptr),
            GcKind::Coroutine => release::<Coroutine>(pool, ptr),
            GcKind::Cell    => release::<UpCell>(pool, ptr),
        }
    }
}

// Pool bytes of a Table's own block: the struct plus `inline` inline slots.
#[inline(always)]
fn table_block_size(inline: u8) -> usize {
    std::mem::size_of::<crate::vm::Table>() + inline as usize * std::mem::size_of::<crate::vm::Slot>()
}

// Heap bytes an object holds, for the byte-paced collection trigger: the
// owned buffers (string payload, table array + hash slots, closure upvalue
// vec) plus the struct itself. Capacities, not lengths — the pacing question
// is how much memory is outstanding, not how full each buffer is.
fn object_bytes(ptr: usize, kind: GcKind) -> usize {
    use crate::vm::{Coroutine, GcBigInt, LuaClosure, NativeFn, RtBytes, RtString, Table};
    // SAFETY: [obj] callers pass a live object of the given kind.
    unsafe {
        match kind {
            GcKind::Str => {
                let s = &*(ptr as *const RtString);
                std::mem::size_of::<RtString>() + s.len + 1
            }
            GcKind::Bytes => {
                let b = &*(ptr as *const RtBytes);
                std::mem::size_of::<RtBytes>() + b.data.len()
            }
            GcKind::Table => {
                let t = &*(ptr as *const Table);
                table_block_size(t.gc.extra)
                    + t.array.capacity() * std::mem::size_of::<Value>()
                    + t.hash.capacity_bytes()
            }
            GcKind::Closure => {
                let c = &*(ptr as *const LuaClosure);
                crate::vm::closure_alloc_size(c.nupvals)
            }
            GcKind::BigInt => std::mem::size_of::<GcBigInt>(),
            GcKind::Cell => std::mem::size_of::<crate::vm::UpCell>(),
            GcKind::Native => {
                let n = &*(ptr as *const NativeFn);
                std::mem::size_of::<NativeFn>() + n.upvals.len() * std::mem::size_of::<Value>()
            }
            GcKind::Coroutine => {
                let co = &*(ptr as *const Coroutine);
                std::mem::size_of::<Coroutine>()
                    + co.regs.capacity() * std::mem::size_of::<Value>()
                    + co.frames.capacity() * std::mem::size_of::<crate::vm::Frame>()
            }
        }
    }
}

fn table_weak_mode(t: &crate::vm::Table) -> (bool, bool) {
    use crate::vm::string_ref;
    let Some(mt_ptr) = t.metatable else { return (false, false) };
    // SAFETY: [live] a table's metatable is a live table.
    let mt = unsafe { &*mt_ptr };
    match mt.get_str("__mode") {
        Some(v) if v.is_string() => {
            // SAFETY: `v` is a string [live].
            let s = unsafe { string_ref(v) };
            (s.contains('k'), s.contains('v'))
        }
        _ => (false, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(vm: &mut crate::vm::Vm, src: &str) {
        crate::embed::exec(vm, src, None).unwrap();
    }

    // Storing a white object into a black (already-scanned) table mid-cycle
    // must mark it through the write barrier; without it the sweep frees a
    // reachable object and t.x dangles.
    #[test]
    fn gc_write_barrier_keeps_white_stored_into_black_table() {
        let mut vm = crate::vm::Vm::new();
        run(&mut vm, "t = {}");
        let t_val = vm.globals.get_str("t").unwrap();
        let t_hdr = t_val.as_table().unwrap() as *const GcHeader;

        // Step the collector until the cycle is in flight and t is black.
        let mut guard = 0;
        loop {
            vm.gc_step();
            guard += 1;
            assert!(guard < 1_000_000, "cycle never reached a state with t black");
            if vm.gc.phase() == GcPhase::Pause { break; }
            // SAFETY: `t` stays reachable from the globals, so its header is live.
            if unsafe { (*t_hdr).color } == GcColor::Black { break; }
        }
        assert_ne!(vm.gc.phase(), GcPhase::Pause, "cycle finished before t blackened");
        // SAFETY: `t` stays reachable from the globals, so its header is live.
        assert_eq!(unsafe { (*t_hdr).color }, GcColor::Black);

        run(&mut vm, "t.x = { y = 7 }");
        vm.gc_collect();
        // Reuse the freed slot if the barrier missed the store.
        run(&mut vm, "for i = 1, 2000 { let g = { i } }");
        run(&mut vm, "assert(t.x.y == 7)");
    }

    // The incremental collector must bound each step: in a churn loop the
    // largest single step's charged work stays a small fraction of a whole
    // cycle's work (a stop-the-world collect would be nearly all of it).
    #[test]
    fn gc_incremental_steps_bound_max_pause() {
        let mut vm = crate::vm::Vm::new();
        run(&mut vm, r#"let keep = {}
for i = 1, 100000 { keep[i] = { i } }
for i = 1, 5000000 { let t = { i } }"#);
        let max_step = vm.gc.max_step_work();
        let cycle = vm.gc.last_cycle_work();
        assert!(cycle > 0, "no incremental cycle ran during churn");
        assert!(max_step * 10 <= cycle,
            "max step {max_step} exceeds 10% of cycle work {cycle}");
    }
}
