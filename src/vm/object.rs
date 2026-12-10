//! Heap object layouts: strings, byte buffers, tables and closures.

use super::*;

// Multiply-rotate hasher for the VM's internal maps; SipHash's DoS resistance
// buys nothing for script tables and intern caches, and it dominated the
// profile on global/table lookups.
#[derive(Default, Clone, Copy)]
pub struct FxHasher { hash: u64 }

impl FxHasher {
    #[inline(always)]
    pub(crate) fn add(&mut self, w: u64) {
        self.hash = (self.hash.rotate_left(5) ^ w).wrapping_mul(0x517cc1b727220a95);
    }
}

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for c in chunks { self.add(u64::from_ne_bytes(*c)); }
        if !rem.is_empty() {
            let mut w = [0u8; 8];
            w[..rem.len()].copy_from_slice(rem);
            self.add(u64::from_ne_bytes(w));
        }
    }
    #[inline(always)] fn write_u8(&mut self, n: u8)       { self.add(u64::from(n)); }
    #[inline(always)] fn write_u32(&mut self, n: u32)     { self.add(u64::from(n)); }
    #[inline(always)] fn write_u64(&mut self, n: u64)     { self.add(n); }
    #[inline(always)] fn write_i64(&mut self, n: i64)     { self.add(n.cast_unsigned()); }
    #[inline(always)] fn write_usize(&mut self, n: usize) { self.add(n as u64); }
    #[inline(always)] fn finish(&self) -> u64 { self.hash }
}

#[derive(Default, Clone, Copy)]
pub struct FxBuild;

impl std::hash::BuildHasher for FxBuild {
    type Hasher = FxHasher;
    #[inline(always)]
    fn build_hasher(&self) -> FxHasher { FxHasher::default() }
}

pub type FxMap<K, V> = HashMap<K, V, FxBuild>;

// Never 0: a zero `RtString::hash` means "not computed yet".
pub(crate) fn fx_str_hash_bytes(b: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    std::hash::Hasher::write(&mut h, b);
    std::hash::Hasher::finish(&h).max(1)
}

// Strings up to this length are hashed when created; longer ones (Lua's
// LUAI_MAXSHORTLEN rule) only when first used as a table key, so building
// long strings by concatenation never pays for hashing them.
const EAGER_HASH_LEN: usize = 40;

// One allocation per string: the header is followed inline by `len` bytes
// of valid UTF-8 and a NUL. The NUL makes as_c_ptr() safe to hand to a C
// host expecting a NUL-terminated string. `hash` is the FxHash of the
// bytes (0 until first needed for long strings), so table-key hashing is
// O(1) after the first use.
#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct RtString {
    pub gc: crate::gc::GcHeader,
    pub len: usize,
    hash: Cell<u64>,
}

impl RtString {
    #[inline(always)]
    pub fn as_c_ptr(&self) -> *const u8 {
        // The bytes follow the header in the same allocation (new_string_in).
        std::ptr::from_ref::<Self>(self).cast::<u8>().wrapping_add(std::mem::size_of::<Self>())
    }
    #[inline(always)]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: new_string_in allocated and filled `len` bytes after the header.
        unsafe { std::slice::from_raw_parts(self.as_c_ptr(), self.len) }
    }
    #[inline(always)]
    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: strings are built only from valid UTF-8 (new_string_in's contract).
        unsafe { std::str::from_utf8_unchecked(self.as_bytes()) }
    }
    #[inline(always)]
    pub fn hash(&self) -> u64 {
        let h = self.hash.get();
        if h != 0 { return h; }
        let h = fx_str_hash_bytes(self.as_bytes());
        self.hash.set(h);
        h
    }

    // The hash if it was already computed (no call on this path).
    #[inline(always)]
    pub(crate) fn cached_hash(&self) -> Option<u64> {
        let h = self.hash.get();
        (h != 0).then_some(h)
    }
}

// Bytes a string of `len` bytes occupies: header, payload, NUL.
#[inline(always)]
pub(crate) fn string_alloc_size(len: usize) -> usize {
    std::mem::size_of::<RtString>() + len + 1
}

// Builds an unregistered string of `len` bytes in `pool` (null: the global
// allocator), with `fill` writing the payload — callers that assemble a
// string (concat, rep, interpolation) write straight into it. The caller
// guarantees the bytes are valid UTF-8.
pub(crate) fn new_string_in(pool: *mut crate::pool::Pool, len: usize, fill: impl FnOnce(&mut [u8])) -> *mut u8 {
    let p = crate::pool::alloc_in(pool, string_alloc_size(len));
    // SAFETY: `p` is a fresh block of string_alloc_size(len) bytes; the payload follows the header.
    unsafe {
        p.cast::<RtString>().write(RtString {
            gc: crate::gc::GcHeader::new(crate::gc::GcKind::Str), len, hash: Cell::new(0),
        });
        let data = p.add(std::mem::size_of::<RtString>());
        let bytes = std::slice::from_raw_parts_mut(data, len);
        fill(bytes);
        *data.add(len) = 0;
        if len <= EAGER_HASH_LEN {
            (*p.cast::<RtString>()).hash.set(fx_str_hash_bytes(bytes));
        }
    }
    p
}

// Mutable byte buffer: the binary-data counterpart of RtString. Not interned
// (contents change under b[i] = v), no trailing NUL, no cached hash — it is
// never a table key. Indexed 1-based like strings.
#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct RtBytes {
    pub gc: crate::gc::GcHeader,
    pub len: usize,
    pub data: Box<[u8]>,
}

// Heap cell for a local captured by a closure: the local's register and
// every capturing closure's upvalue slot hold the same cell, so writes from
// any of them are shared.
#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct UpCell {
    pub gc: crate::gc::GcHeader,
    pub v: Value,
}

// Boxed i64 for values that don't fit the inline int range; the gc header
// keeps it on the same heap list as every other object.
#[repr(C)]
pub struct GcBigInt {
    pub gc: crate::gc::GcHeader,
    pub n: i64,
}

#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct Table {
    pub gc: crate::gc::GcHeader,
    pub array: Vec<Value>,
    pub hash: KeyMap,
    pub metatable: Option<*mut Table>,
}

// Str carries the interned string's pointer, not an owned String: lookups
// hash the precomputed RtString::hash and compare contents only on a probe
// hit, so a string-keyed raw_get no longer allocates or rehashes bytes.
// Keys keep their strings alive via propagate_table marking.
#[derive(Debug, Clone)]
pub enum TableKey {
    Int(i64),
    Str(*mut u8),
    Bool(bool),
    Ptr(u64),
}

impl PartialEq for TableKey {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (TableKey::Int(a), TableKey::Int(b))   => a == b,
            (TableKey::Str(a), TableKey::Str(b))   =>
                a == b || key_str(*a).as_str() == key_str(*b).as_str(),
            (TableKey::Bool(a), TableKey::Bool(b)) => a == b,
            (TableKey::Ptr(a), TableKey::Ptr(b))   => a == b,
            _ => false,
        }
    }
}

impl Eq for TableKey {}

impl std::hash::Hash for TableKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            TableKey::Int(n)  => { state.write_u8(0); state.write_i64(*n); }
            TableKey::Str(p)  => { state.write_u8(1); state.write_u64(key_str(*p).hash()); }
            TableKey::Bool(b) => { state.write_u8(2); state.write_u8(u8::from(*b)); }
            TableKey::Ptr(p)  => { state.write_u8(3); state.write_u64(*p); }
        }
    }
}

// The interned string a `TableKey::Str` points at. Key pointers come only
// from string values, and a table traces its string keys, so the string is
// live while the key is in a live table or a lookup holds it.
#[inline(always)]
fn key_str<'a>(p: *mut u8) -> &'a RtString {
    // SAFETY: as stated above, `p` is a live RtString.
    unsafe { &*p.cast::<RtString>() }
}

impl TableKey {
    pub(crate) fn from_value(v: Value) -> Option<Self> {
        if v.is_nil() { return None; }
        if v.is_int_like() { return Some(TableKey::Int(v.as_int().unwrap())); }
        if v.is_float() {
            let f = v.as_float().unwrap();
            if let Some(i) = float_key_int(f) { return Some(TableKey::Int(i)); }
            // NaN is never a key: reads miss, raw writes are dropped
            // (Table::try_set reports them; script stores raise an error).
            if f.is_nan() { return None; }
            return Some(TableKey::Ptr(f.to_bits()));
        }
        if v.is_bool() { return Some(TableKey::Bool(v.as_bool().unwrap())); }
        if v.is_string() {
            return Some(TableKey::Str(v.as_string().unwrap()));
        }
        Some(TableKey::Ptr(v.raw_bits()))
    }
}

// The integer an integral float key stands for (t[1.0] is t[1]); None for
// fractional, infinite, NaN or out-of-i64-range floats.
#[inline]
#[expect(clippy::cast_possible_truncation, reason = "float-to-int conversions run only on values already checked to be in i64 range")]
pub(crate) fn float_key_int(f: f64) -> Option<i64> {
    if f.fract() == 0.0 && (-9223372036854775808.0..9223372036854775808.0).contains(&f) {
        Some(f as i64)
    } else {
        None
    }
}

// Open-addressed map for the non-array part of a Table. std HashMap::get
// never inlines, and every GetGlobal/GetTable pays that call plus a probe —
// this keeps the whole lookup in the dispatch loop. Slot tags: 0 = empty,
// 1 = tombstone, otherwise (hash | 2) so a hit compares one u64 before the key.
pub struct KeyMap {
    pub(crate) slots: SlotBuf,
    pub(crate) len: usize,
    pub(crate) used: usize,
}

pub(crate) type Slot = (u64, TableKey, Value);

// The slot array, allocated from the owning VM's pool (null: the global
// allocator — the globals table and tables built outside a VM), or inline:
// a small presized table's slots live in the same pool block as the Table
// itself (see Gc::new_table_sized), are freed with it, and are simply
// abandoned if the map outgrows them. Derefs to a slice of all `cap` slots.
pub(crate) struct SlotBuf {
    ptr: *mut Slot,
    cap: usize,
    pool: *mut crate::pool::Pool,
    inline: bool,
}

impl SlotBuf {
    fn empty(pool: *mut crate::pool::Pool) -> Self {
        SlotBuf { ptr: std::ptr::NonNull::dangling().as_ptr(), cap: 0, pool, inline: false }
    }

    fn with_cap(pool: *mut crate::pool::Pool, cap: usize) -> Self {
        let ptr = crate::pool::alloc_in(pool, cap * std::mem::size_of::<Slot>()).cast::<Slot>();
        Self::init(ptr, cap);
        SlotBuf { ptr, cap, pool, inline: false }
    }

    #[inline(always)]
    fn init(ptr: *mut Slot, cap: usize) {
        for i in 0..cap {
            // SAFETY: `ptr` is valid for `cap` slots (with_cap allocated them; inline_at's contract).
            unsafe { ptr.add(i).write((0u64, TableKey::Bool(false), Value::nil())); }
        }
    }
}

impl std::ops::Deref for SlotBuf {
    type Target = [Slot];
    #[inline(always)]
    fn deref(&self) -> &[Slot] {
        // SAFETY: `ptr` holds `cap` initialized slots (init), owned by this buffer.
        unsafe { std::slice::from_raw_parts(self.ptr, self.cap) }
    }
}

impl std::ops::DerefMut for SlotBuf {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [Slot] {
        // SAFETY: `ptr` holds `cap` initialized slots (init), owned by this buffer.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.cap) }
    }
}

impl Drop for SlotBuf {
    fn drop(&mut self) {
        if self.cap > 0 && !self.inline {
            // SAFETY: a non-inline buffer was allocated by with_cap with this pool and size.
            unsafe { crate::pool::free_in(self.pool, self.ptr.cast::<u8>(), self.cap * std::mem::size_of::<Slot>()); }
        }
    }
}

impl KeyMap {
    pub(crate) fn new_in(pool: *mut crate::pool::Pool) -> Self { KeyMap { slots: SlotBuf::empty(pool), len: 0, used: 0 } }

    // Slot capacity that fits `n` keys without a grow (load factor below 3/4).
    #[inline(always)]
    pub(crate) fn cap_for_keys(n: usize) -> usize {
        (n * 4 / 3 + 1).next_power_of_two().max(4)
    }

    pub(crate) fn with_keys_in(pool: *mut crate::pool::Pool, n: usize) -> Self {
        if n == 0 { return Self::new_in(pool); }
        KeyMap { slots: SlotBuf::with_cap(pool, Self::cap_for_keys(n)), len: 0, used: 0 }
    }

    // A map over `cap` (a power of two) slots at `ptr`, owned by the
    // enclosing allocation: never freed by the map itself.
    /// # Safety
    /// `ptr` must be valid for writes of `cap` slots, suitably aligned, and
    /// outlive the returned map.
    #[inline(always)]
    pub(crate) unsafe fn inline_at(pool: *mut crate::pool::Pool, ptr: *mut Slot, cap: usize) -> Self {
        SlotBuf::init(ptr, cap);
        KeyMap { slots: SlotBuf { ptr, cap, pool, inline: true }, len: 0, used: 0 }
    }

    // Heap bytes held by a separately allocated slot array, for the GC's
    // byte-paced trigger (inline slots are counted with their table).
    pub fn capacity_bytes(&self) -> usize {
        if self.slots.inline { 0 } else { self.slots.len() * std::mem::size_of::<Slot>() }
    }

    // Probes index on the LOW bits of a key hash, but multiplication only
    // spreads entropy upward: float/pointer keys (mantissa low bits are
    // zero) would otherwise all land in the same few slots. Fold the
    // product's high bits back down so every key type scatters.
    #[inline(always)]
    fn mix(h: u64) -> u64 {
        let h = h.wrapping_mul(0x9E3779B97F4A7C15);
        (h ^ (h >> 32)) | 2
    }

    #[inline(always)]
    pub(crate) fn key_hash(k: &TableKey) -> u64 {
        let mix = Self::mix;
        match k {
            TableKey::Int(n)  => mix((*n).cast_unsigned()),
            TableKey::Str(p)  => mix(key_str(*p).hash()),
            TableKey::Bool(b) => mix(u64::from(*b)),
            TableKey::Ptr(p)  => mix(*p),
        }
    }

    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub fn get(&self, k: &TableKey) -> Option<&Value> {
        if self.slots.is_empty() { return None; }
        let mask = self.slots.len() - 1;
        let h = Self::key_hash(k);
        let mut i = (h as usize >> 2) & mask;
        loop {
            // SAFETY: `i` is masked with cap - 1 and the map is non-empty, so it is in bounds.
            let (tag, sk, v) = unsafe { self.slots.get_unchecked(i) };
            if *tag == 0 { return None; }
            if *tag == h && sk == k { return Some(v); }
            i = (i + 1) & mask;
        }
    }

    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub fn get_mut(&mut self, k: &TableKey) -> Option<&mut Value> {
        if self.slots.is_empty() { return None; }
        let mask = self.slots.len() - 1;
        let h = Self::key_hash(k);
        let mut i = (h as usize >> 2) & mask;
        let base = self.slots.as_mut_ptr();
        loop {
            // SAFETY: `i` is masked with cap - 1 and the map is non-empty, so it is in bounds.
            let (tag, sk, v) = unsafe { &mut *base.add(i) };
            if *tag == 0 { return None; }
            if *tag == h && sk == k { return Some(v); }
            i = (i + 1) & mask;
        }
    }

    // The hinted slot alone, no probe: its index when it holds string key
    // `k`. (The threaded handlers stop here so their fast paths make no
    // calls; the probe continues in a separate cold function.)
    #[inline(always)]
    fn str_at_hint(&self, k: *mut u8, hint: &Cell<u32>) -> Option<usize> {
        let i = hint.get() as usize;
        match self.slots.get(i) {
            Some((tag, TableKey::Str(p), _)) if *tag > 1 && *p == k => Some(i),
            _ => None,
        }
    }

    #[inline(always)]
    pub(crate) fn get_str_at_hint(&self, k: *mut u8, hint: &Cell<u32>) -> Option<Value> {
        match self.slots.get(hint.get() as usize) {
            Some((tag, TableKey::Str(p), v)) if *tag > 1 && *p == k => Some(*v),
            _ => None,
        }
    }

    #[cfg(umbra_threaded)]
    #[inline(always)]
    pub(crate) fn get_str_at_hint_mut(&mut self, k: *mut u8, hint: &Cell<u32>) -> Option<&mut Value> {
        match self.slots.get_mut(hint.get() as usize) {
            Some((tag, TableKey::Str(p), v)) if *tag > 1 && *p == k => Some(v),
            _ => None,
        }
    }

    // Inline-cache lookup for a string key: try the slot this instruction
    // hit last time (same key pointer), else probe and remember the slot.
    // Hints are only ever hints — a stale one just costs the full probe.
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub fn get_str_hinted(&self, k: *mut u8, hint: &Cell<u32>) -> Option<Value> {
        if let Some(v) = self.get_str_at_hint(k, hint) { return Some(v); }
        let idx = self.probe_slot(&TableKey::Str(k))?;
        let s = &self.slots[idx];
        if s.0 > 1 { hint.set(idx as u32); Some(s.2) } else { None }
    }

    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub fn get_str_hinted_mut(&mut self, k: *mut u8, hint: &Cell<u32>) -> Option<&mut Value> {
        if let Some(i) = self.str_at_hint(k, hint) {
            return Some(&mut self.slots[i].2);
        }
        let idx = self.probe_slot(&TableKey::Str(k))?;
        let s = &mut self.slots[idx];
        if s.0 > 1 { hint.set(idx as u32); Some(&mut s.2) } else { None }
    }

    // Slot index where the probe for `k` stops: the key's own slot on a hit,
    // the tombstone it left if it was removed, or the first empty slot on a
    // miss. next() uses it to resume iteration without rescanning the whole
    // map; stopping at the tombstone is what lets a traversal continue past
    // a field cleared under it.
    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub(crate) fn probe_slot(&self, k: &TableKey) -> Option<usize> {
        if self.slots.is_empty() { return None; }
        let mask = self.slots.len() - 1;
        let h = Self::key_hash(k);
        let mut i = (h as usize >> 2) & mask;
        loop {
            // SAFETY: `i` is masked with cap - 1 and the map is non-empty, so it is in bounds.
            let (tag, sk, _) = unsafe { self.slots.get_unchecked(i) };
            if *tag == 0 || (*tag == h && sk == k) { return Some(i); }
            // A tombstone keeps its dead key. Compare by identity only: a
            // dead string key may already be freed, so it must not be read.
            if *tag == 1 {
                let same = match (sk, k) {
                    (TableKey::Int(a), TableKey::Int(b)) => a == b,
                    (TableKey::Str(a), TableKey::Str(b)) => a == b,
                    (TableKey::Bool(a), TableKey::Bool(b)) => a == b,
                    (TableKey::Ptr(a), TableKey::Ptr(b)) => a == b,
                    _ => false,
                };
                if same { return Some(i); }
            }
            i = (i + 1) & mask;
        }
    }

    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub(crate) fn grow(&mut self) {
        let cap = (self.slots.len() * 2).max(8);
        let fresh = SlotBuf::with_cap(self.slots.pool, cap);
        let old = std::mem::replace(&mut self.slots, fresh);
        self.used = 0;
        let mask = cap - 1;
        for (tag, k, v) in old.iter() {
            if *tag > 1 {
                let mut i = (*tag as usize >> 2) & mask;
                while self.slots[i].0 != 0 { i = (i + 1) & mask; }
                self.slots[i] = (*tag, k.clone(), *v);
                self.used += 1;
            }
        }
    }

    // Inserts or overwrites; returns the key's slot index.
    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub fn insert(&mut self, k: TableKey, v: Value) -> usize {
        if self.slots.is_empty() { self.grow(); }
        let h = Self::key_hash(&k);
        'probe: loop {
            let mask = self.slots.len() - 1;
            let mut i = (h as usize >> 2) & mask;
            let mut tomb = usize::MAX;
            loop {
                // SAFETY: `i` is masked with cap - 1 and the map is non-empty, so it is in bounds.
                let slot = unsafe { self.slots.get_unchecked_mut(i) };
                if slot.0 == 0 {
                    // Only a new key that takes an empty slot may grow (and
                    // so reorder) the map: overwriting an existing field is
                    // allowed during a traversal and must keep next()'s place.
                    if tomb == usize::MAX && (self.used + 1) * 4 >= self.slots.len() * 3 {
                        self.grow();
                        continue 'probe;
                    }
                    let at = if tomb != usize::MAX { tomb } else { i };
                    self.slots[at] = (h, k, v);
                    self.len += 1;
                    if tomb == usize::MAX { self.used += 1; }
                    return at;
                }
                if slot.0 == h && slot.1 == k {
                    slot.2 = v;
                    return i;
                }
                if slot.0 == 1 && tomb == usize::MAX { tomb = i; }
                i = (i + 1) & mask;
            }
        }
    }

    // Store of a non-nil value under a string key with an inline-cache
    // hint: overwrite the hinted slot when it holds the key, else one
    // insert probe (which also finds an existing key) and remember its slot.
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub(crate) fn set_str_hinted(&mut self, k: *mut u8, v: Value, hint: &Cell<u32>) {
        if self.set_str_at_hint(k, v, hint) { return; }
        let at = self.insert(TableKey::Str(k), v);
        hint.set(at as u32);
    }

    // set_str_hinted's no-probe half: true when the store landed in the
    // hinted slot.
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub(crate) fn set_str_at_hint(&mut self, k: *mut u8, v: Value, hint: &Cell<u32>) -> bool {
        let i = hint.get() as usize;
        let cap = self.slots.len();
        if i < cap {
            let fits = (self.used + 1) * 4 < cap * 3;
            let slot = &mut self.slots[i];
            if slot.0 > 1 {
                if let TableKey::Str(p) = slot.1 && p == k { slot.2 = v; return true; }
            } else if slot.0 == 0 && fits {
                // A fresh table filled like the last one this instruction
                // saw: an empty hinted slot that is the key's home slot
                // means the key is absent and lands right there. (Only with
                // the key's hash cached: computing it is a call.)
                let Some(sh) = key_str(k).cached_hash() else { return false };
                let h = Self::mix(sh);
                if (h as usize >> 2) & (cap - 1) == i {
                    *slot = (h, TableKey::Str(k), v);
                    self.len += 1;
                    self.used += 1;
                    return true;
                }
            }
        }
        false
    }

    #[expect(clippy::cast_possible_truncation, reason = "slot indices and hints are masked to the table capacity, which fits in u32")]
    pub fn remove(&mut self, k: &TableKey) {
        if self.slots.is_empty() { return; }
        let mask = self.slots.len() - 1;
        let h = Self::key_hash(k);
        let mut i = (h as usize >> 2) & mask;
        loop {
            // SAFETY: `i` is masked with cap - 1 and the map is non-empty, so it is in bounds.
            let slot = unsafe { self.slots.get_unchecked_mut(i) };
            if slot.0 == 0 { return; }
            if slot.0 == h && slot.1 == *k {
                slot.0 = 1;
                self.len -= 1;
                return;
            }
            i = (i + 1) & mask;
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&TableKey, &Value)> {
        self.slots.iter().filter(|s| s.0 > 1).map(|s| (&s.1, &s.2))
    }

    pub fn retain(&mut self, mut f: impl FnMut(&TableKey, &mut Value) -> bool) {
        for s in self.slots.iter_mut() {
            if s.0 > 1 && !f(&s.1, &mut s.2) {
                s.0 = 1;
                self.len -= 1;
            }
        }
    }
}

impl Table {
    // A table whose slot array lives outside any VM pool (the globals
    // table, host-built tables).
    pub fn new() -> Self { Self::new_in(std::ptr::null_mut()) }

    pub(crate) fn new_in(pool: *mut crate::pool::Pool) -> Self {
        Table { gc: crate::gc::GcHeader::new(crate::gc::GcKind::Table), array: Vec::new(), hash: KeyMap::new_in(pool), metatable: None }
    }
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "indices are range-checked (or clamped) before each conversion")]
    pub fn raw_get(&self, key: Value) -> Value {
        if key.is_int() {
            let i = key.as_int().unwrap();
            if i >= 1 && (i as usize) <= self.array.len() {
                return self.array[(i - 1) as usize];
            }
        }
        // String keys dominate; skip the full from_value cascade for them.
        if key.is_string() {
            return self.hash.get(&TableKey::Str(key.as_string().unwrap()))
                .copied().unwrap_or(Value::nil());
        }
        // An integral float is the same key as the integer (t[1.0] is t[1]),
        // array part included.
        if key.is_float()
            && let Some(i) = float_key_int(key.as_float().unwrap()) {
                if i >= 1 && (i as usize) <= self.array.len() {
                    return self.array[(i - 1) as usize];
                }
                return self.hash.get(&TableKey::Int(i)).copied().unwrap_or(Value::nil());
            }
        if let Some(k) = TableKey::from_value(key) {
            return self.hash.get(&k).copied().unwrap_or(Value::nil());
        }
        Value::nil()
    }

    // String lookup without a Value at hand (GC metatable checks); metatables
    // are tiny, so a linear scan beats fabricating a key.
    pub fn get_str(&self, name: &str) -> Option<Value> {
        self.hash.iter().find_map(|(k, v)| match k {
            TableKey::Str(p) if key_str(*p).as_str() == name => Some(*v),
            _ => None,
        })
    }

    // Raw store that drops nil and NaN keys (callers that must reject them
    // use try_set). `gc` is the collector owning this table (write barrier).
    #[inline(always)]
    pub fn raw_set(&mut self, key: Value, val: Value, gc: &mut Gc) {
        let _ = self.try_set(key, val, gc);
    }

    // Raw store; false (nothing stored) when the key is nil or NaN, which
    // a script-level store must report as "table index is nil/NaN".
    #[inline(always)]
    pub fn try_set(&mut self, key: Value, val: Value, gc: &mut Gc) -> bool {
        // Incremental-GC write barrier: a black table has already been
        // scanned this cycle, so storing a white key/value into it would
        // leave a live object for the sweep to free. One predictable branch
        // when idle — registered objects are white between cycles.
        if self.gc.color == GcColor::Black && (val.maybe_gc() || key.maybe_gc()) {
            gc.barrier_store(key, val);
        }
        if key.is_int() && self.set_array(key.as_int().unwrap(), val) { return true; }
        // Integral float keys store as the integer key (array part too;
        // from_value maps the rest to TableKey::Int as well).
        if key.is_float()
            && let Some(i) = float_key_int(key.as_float().unwrap())
                && self.set_array(i, val) { return true; }
        let Some(k) = TableKey::from_value(key) else { return false };
        if val.is_nil() { self.hash.remove(&k); } else { self.hash.insert(k, val); }
        true
    }

    // Stores into the array part when `i` is in it or appends to it; false
    // when the key belongs in the hash part.
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "indices are range-checked (or clamped) before each conversion")]
    fn set_array(&mut self, i: i64, val: Value) -> bool {
        if i >= 1 && i <= (self.array.len() + 1) as i64 {
            // The key may already live in the hash part (inserted before
            // the array grew this far); drop it so the key exists in
            // exactly one place and next() can't yield it twice.
            if self.hash.len > 0 { self.hash.remove(&TableKey::Int(i)); }
            let idx = (i - 1) as usize;
            if idx == self.array.len() {
                // Clearing the slot just past the end must not grow the
                // array: a traversal clearing that key (from the hash part)
                // would see the array reach it and lose its place.
                if val.is_nil() { return true; }
                self.array.push(val);
            } else {
                self.array[idx] = val;
            }
            // Integer keys stored past the end (an out-of-order fill) move
            // into the array once its last slot is filled, so `#t` stays a
            // border and every array-range key lives in the array. Plain
            // appends to a table without a hash part skip this.
            if self.hash.len > 0 && idx + 1 == self.array.len() && !val.is_nil() {
                loop {
                    let k = TableKey::Int(self.array.len() as i64 + 1);
                    let Some(&v) = self.hash.get(&k) else { break };
                    self.hash.remove(&k);
                    self.array.push(v);
                    if self.hash.len == 0 { break; }
                }
            }
            return true;
        }
        false
    }

    #[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
    pub fn length(&self) -> i64 {
        if self.array.is_empty() { return 0; }
        let mut lo = 0usize;
        let mut hi = self.array.len();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.array[mid - 1].is_nil() { hi = mid - 1; } else { lo = mid; }
        }
        lo as i64
    }
}

// A script closure: header, then `nupvals` upvalue slots inline in the
// same pool block (one allocation per closure).
#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct LuaClosure {
    pub gc: crate::gc::GcHeader,
    pub proto: *const Proto,
    pub nupvals: usize,
}

impl LuaClosure {
    #[inline(always)]
    pub fn upvals_ptr(&self) -> *mut Value {
        // The slots follow the header in the same allocation (closure_alloc_size).
        std::ptr::from_ref::<Self>(self).cast_mut().cast::<u8>().wrapping_add(std::mem::size_of::<Self>()).cast::<Value>()
    }
    #[inline(always)]
    pub fn upvals(&self) -> &[Value] {
        // SAFETY: new_closure initialized `nupvals` slots after the header.
        unsafe { std::slice::from_raw_parts(self.upvals_ptr(), self.nupvals) }
    }
    #[inline(always)]
    pub fn upvals_mut(&mut self) -> &mut [Value] {
        // SAFETY: as for `upvals`; `&mut self` makes the access exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.upvals_ptr(), self.nupvals) }
    }
}

// Pool bytes a closure with `n` upvalues occupies.
#[inline(always)]
pub(crate) fn closure_alloc_size(n: usize) -> usize {
    std::mem::size_of::<LuaClosure>() + n * std::mem::size_of::<Value>()
}

// ---- Heap access ------------------------------------------------------------

/// A heap object type a `Value` can point at.
pub(crate) trait HeapObj {
    /// The object address when `v` is a value of this type's kind.
    fn payload(v: Value) -> Option<*mut u8>;
}

macro_rules! heap_obj {
    ($($t:ty => $get:expr),* $(,)?) => {
        $(impl HeapObj for $t {
            #[inline(always)]
            fn payload(v: Value) -> Option<*mut u8> { $get(v) }
        })*
    };
}
heap_obj! {
    RtString => Value::as_string,
    RtBytes => Value::as_bytes_ptr,
    Table => Value::as_table,
    LuaClosure => Value::as_closure,
    UpCell => Value::as_cell,
    GcBigInt => Value::as_bigint,
    Coroutine => Value::as_coroutine,
    NativeFn => |v| native_ptr(v).map(<*mut NativeFn>::cast::<u8>),
}

// Typed views of the object a value points at; None for values of another
// kind. The references are valid while the value stays reachable and are
// used transiently (see "Heap access" in crate::vm): their lifetime is not
// tied to anything, since a Value is a plain bit pattern.
impl Value {
    #[inline(always)]
    pub(crate) fn obj<'a, T: HeapObj>(self) -> Option<&'a T> {
        // SAFETY: a value of T's kind points at a live T (heap values in crate::vm).
        T::payload(self).map(|p| unsafe { &*p.cast::<T>() })
    }

    #[inline(always)]
    pub(crate) fn obj_mut<'a, T: HeapObj>(self) -> Option<&'a mut T> {
        // SAFETY: a value of T's kind points at a live T, and callers drop the
        // reference before anything else reaches the object (heap access in crate::vm).
        T::payload(self).map(|p| unsafe { &mut *p.cast::<T>() })
    }

    #[inline(always)]
    pub(crate) fn as_str<'a>(self) -> Option<&'a str> { self.obj::<RtString>().map(RtString::as_str) }

    #[inline(always)]
    pub(crate) fn table_ref<'a>(self) -> Option<&'a Table> { self.obj() }

    #[inline(always)]
    pub(crate) fn table_mut<'a>(self) -> Option<&'a mut Table> { self.obj_mut() }
}

impl Table {
    // The metatable: a live table, since tables trace their metatable.
    #[inline(always)]
    pub(crate) fn meta<'a>(&self) -> Option<&'a Table> {
        self.metatable.and_then(|mt| Value::table(mt.cast::<u8>()).table_ref())
    }
}
