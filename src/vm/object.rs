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
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks { self.add(u64::from_ne_bytes(c.try_into().unwrap())); }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut w = [0u8; 8];
            w[..rem.len()].copy_from_slice(rem);
            self.add(u64::from_ne_bytes(w));
        }
    }
    #[inline(always)] fn write_u8(&mut self, n: u8)       { self.add(n as u64); }
    #[inline(always)] fn write_u32(&mut self, n: u32)     { self.add(n as u64); }
    #[inline(always)] fn write_u64(&mut self, n: u64)     { self.add(n); }
    #[inline(always)] fn write_i64(&mut self, n: i64)     { self.add(n as u64); }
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

pub(crate) fn fx_str_hash_bytes(b: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    std::hash::Hasher::write(&mut h, b);
    std::hash::Hasher::finish(&h)
}


// bytes[..len] is valid UTF-8; bytes[len] == 0. The trailing NUL makes
// as_c_ptr() safe to hand to a C host expecting a NUL-terminated string
// (a plain Rust String's buffer has no such guarantee). `hash` is the
// FxHash of the bytes, precomputed so table-key hashing is O(1).
#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct RtString {
    pub gc: crate::gc::GcHeader,
    pub len: usize,
    pub hash: u64,
    pub(crate) bytes: Box<[u8]>,
}

impl RtString {
    pub fn as_c_ptr(&self) -> *const u8 { self.bytes.as_ptr() }
    pub(crate) fn as_str(&self) -> &str {
        unsafe { std::str::from_utf8_unchecked(&self.bytes[..self.len]) }
    }
}

pub(crate) fn alloc_string_raw(s: &str) -> *mut u8 {
    alloc_string_bytes(s.as_bytes())
}

// Builds an RtString from bytes the caller already owns (or can write
// directly), avoiding the extra copy alloc_string_raw would make. The
// caller guarantees the bytes are valid UTF-8; a trailing NUL is appended.
pub(crate) fn alloc_string_bytes(bytes: &[u8]) -> *mut u8 {
    let mut buf = Vec::with_capacity(bytes.len() + 1);
    buf.extend_from_slice(bytes);
    buf.push(0);
    let rt = RtString { gc: crate::gc::GcHeader::new(crate::gc::GcKind::Str), len: bytes.len(), hash: fx_str_hash_bytes(bytes), bytes: buf.into_boxed_slice() };
    Box::into_raw(Box::new(rt)) as *mut u8
}

// Same as alloc_string_bytes but takes ownership of a buffer that already
// has spare capacity for the NUL — the concat fast path writes into one
// of these directly so a `t .. x` chain is a single memcpy per operand.
pub(crate) fn alloc_string_owned(mut buf: Vec<u8>, len: usize) -> *mut u8 {
    buf.truncate(len);
    buf.push(0);
    let rt = RtString { gc: crate::gc::GcHeader::new(crate::gc::GcKind::Str), len, hash: fx_str_hash_bytes(&buf[..len]), bytes: buf.into_boxed_slice() };
    Box::into_raw(Box::new(rt)) as *mut u8
}

// GC-registered but not interned/deduplicated by content like Vm::intern —
// computed/throwaway strings shouldn't pay a cache lookup+clone every call.
pub(crate) fn alloc_string_val(s: &str) -> Value {
    CURRENT_VM.with(|c| {
        let ptr = c.get();
        if ptr.is_null() { return Value::string(alloc_string_raw(s)); }
        let vm = unsafe { &mut *ptr };
        let raw = alloc_string_raw(s);
        vm.gc.register(raw);
        Value::string(raw)
    })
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

pub(crate) fn alloc_bytes_raw(len: usize) -> *mut u8 {
    let rt = RtBytes { gc: crate::gc::GcHeader::new(crate::gc::GcKind::Bytes), len, data: vec![0u8; len].into_boxed_slice() };
    Box::into_raw(Box::new(rt)) as *mut u8
}

pub(crate) fn alloc_bytes_val(bytes: &[u8]) -> Value {
    CURRENT_VM.with(|c| {
        let ptr = c.get();
        let raw = alloc_bytes_raw(bytes.len());
        unsafe { (*(raw as *mut RtBytes)).data.copy_from_slice(bytes); }
        if !ptr.is_null() { unsafe { &mut *ptr }.gc.register(raw); }
        Value::bytes(raw)
    })
}

pub(crate) fn alloc_bytes_new(len: usize) -> Value {
    CURRENT_VM.with(|c| {
        let ptr = c.get();
        let raw = alloc_bytes_raw(len);
        if !ptr.is_null() { unsafe { &mut *ptr }.gc.register(raw); }
        Value::bytes(raw)
    })
}

pub(crate) unsafe fn bytes_ref<'a>(v: Value) -> &'a mut RtBytes {
    unsafe { &mut *(v.as_bytes_ptr().unwrap() as *mut RtBytes) }
}

// Boxed i64 for values that don't fit the inline int range; the gc header
// keeps it on the same heap list as every other object.
#[repr(C)]
pub struct GcBigInt {
    pub gc: crate::gc::GcHeader,
    pub n: i64,
}

pub(crate) fn alloc_bigint_raw(n: i64) -> *mut u8 {
    Box::into_raw(Box::new(GcBigInt { gc: crate::gc::GcHeader::new(crate::gc::GcKind::BigInt), n })) as *mut u8
}

pub(crate) unsafe fn string_ref<'a>(v: Value) -> &'a str {
    let ptr = v.as_string().unwrap() as *mut RtString;
    unsafe {
        let rt = &*ptr;
        std::str::from_utf8_unchecked(&rt.bytes[..rt.len])
    }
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
                a == b || unsafe { (*a as *const RtString).as_ref().unwrap().as_str()
                    == (*b as *const RtString).as_ref().unwrap().as_str() },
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
            TableKey::Str(p)  => { state.write_u8(1); state.write_u64(unsafe { (*(*p as *const RtString)).hash }); }
            TableKey::Bool(b) => { state.write_u8(2); state.write_u8(*b as u8); }
            TableKey::Ptr(p)  => { state.write_u8(3); state.write_u64(*p); }
        }
    }
}

impl TableKey {
    pub(crate) fn from_value(v: Value) -> Option<Self> {
        if v.is_nil() { return None; }
        if v.is_int_like() { return Some(TableKey::Int(v.as_int().unwrap())); }
        if v.is_float() {
            let f = v.as_float().unwrap();
            if let Some(i) = float_key_int(f) { return Some(TableKey::Int(i)); }
            // NaN is never a key: reads miss, raw writes are dropped (the
            // VM raises "table index is NaN" before a script store).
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
pub(crate) fn float_key_int(f: f64) -> Option<i64> {
    if f.fract() == 0.0 && f >= -9223372036854775808.0 && f < 9223372036854775808.0 {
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
    pub(crate) slots: Vec<(u64, TableKey, Value)>,
    pub(crate) len: usize,
    pub(crate) used: usize,
}

impl KeyMap {
    pub(crate) fn new() -> Self { KeyMap { slots: Vec::new(), len: 0, used: 0 } }

    // Heap bytes held by the slot array, for the GC's byte-paced trigger.
    pub fn capacity_bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<(u64, TableKey, Value)>()
    }

    #[inline(always)]
    pub(crate) fn key_hash(k: &TableKey) -> u64 {
        // Probes index on the LOW bits of this hash, but multiplication only
        // spreads entropy upward: float/pointer keys (mantissa low bits are
        // zero) would otherwise all land in the same few slots. Fold the
        // product's high bits back down so every key type scatters.
        let mix = |h: u64| {
            let h = h.wrapping_mul(0x9E3779B97F4A7C15);
            (h ^ (h >> 32)) | 2
        };
        match k {
            TableKey::Int(n)  => mix(*n as u64),
            TableKey::Str(p)  => mix(unsafe { (*(*p as *const RtString)).hash }),
            TableKey::Bool(b) => mix(*b as u64),
            TableKey::Ptr(p)  => mix(*p),
        }
    }

    #[inline(always)]
    pub fn get(&self, k: &TableKey) -> Option<&Value> {
        if self.slots.is_empty() { return None; }
        let mask = self.slots.len() - 1;
        let h = Self::key_hash(k);
        let mut i = (h as usize >> 2) & mask;
        loop {
            let (tag, sk, v) = unsafe { self.slots.get_unchecked(i) };
            if *tag == 0 { return None; }
            if *tag == h && sk == k { return Some(v); }
            i = (i + 1) & mask;
        }
    }

    // Slot index where the probe for `k` stops: the key's own slot on a hit,
    // the tombstone it left if it was removed, or the first empty slot on a
    // miss. next() uses it to resume iteration without rescanning the whole
    // map; stopping at the tombstone is what lets a traversal continue past
    // a field cleared under it.
    pub(crate) fn probe_slot(&self, k: &TableKey) -> Option<usize> {
        if self.slots.is_empty() { return None; }
        let mask = self.slots.len() - 1;
        let h = Self::key_hash(k);
        let mut i = (h as usize >> 2) & mask;
        loop {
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

    pub(crate) fn grow(&mut self) {
        let cap = (self.slots.len() * 2).max(8);
        let mut slots = Vec::new();
        slots.resize(cap, (0u64, TableKey::Bool(false), Value::nil()));
        let old = std::mem::replace(&mut self.slots, slots);
        self.used = 0;
        for (tag, k, v) in old {
            if tag > 1 {
                let mask = self.slots.len() - 1;
                let mut i = (tag as usize >> 2) & mask;
                while self.slots[i].0 != 0 { i = (i + 1) & mask; }
                self.slots[i] = (tag, k, v);
                self.used += 1;
            }
        }
    }

    pub fn insert(&mut self, k: TableKey, v: Value) {
        if self.slots.is_empty() { self.grow(); }
        let h = Self::key_hash(&k);
        'probe: loop {
            let mask = self.slots.len() - 1;
            let mut i = (h as usize >> 2) & mask;
            let mut tomb = usize::MAX;
            loop {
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
                    return;
                }
                if slot.0 == h && slot.1 == k {
                    slot.2 = v;
                    return;
                }
                if slot.0 == 1 && tomb == usize::MAX { tomb = i; }
                i = (i + 1) & mask;
            }
        }
    }

    pub fn remove(&mut self, k: &TableKey) {
        if self.slots.is_empty() { return; }
        let mask = self.slots.len() - 1;
        let h = Self::key_hash(k);
        let mut i = (h as usize >> 2) & mask;
        loop {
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
    pub fn new() -> Self {
        Table { gc: crate::gc::GcHeader::new(crate::gc::GcKind::Table), array: Vec::new(), hash: KeyMap::new(), metatable: None }
    }
    #[inline(always)]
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
        if key.is_float() {
            if let Some(i) = float_key_int(key.as_float().unwrap()) {
                if i >= 1 && (i as usize) <= self.array.len() {
                    return self.array[(i - 1) as usize];
                }
                return self.hash.get(&TableKey::Int(i)).copied().unwrap_or(Value::nil());
            }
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
            TableKey::Str(p) if unsafe { (*(*p as *const RtString)).as_str() == name } => Some(*v),
            _ => None,
        })
    }

    #[inline(always)]
    pub fn raw_set(&mut self, key: Value, val: Value) {
        // Incremental-GC write barrier: a black table has already been
        // scanned this cycle, so storing a white key/value into it would
        // leave a live object for the sweep to free. One predictable branch
        // when idle — registered objects are white between cycles.
        if self.gc.color == GcColor::Black {
            crate::gc::GC_ACTIVE.with(|a| {
                if a.get() != 0 {
                    with_current_vm(|vm| vm.gc.barrier_store(key, val));
                }
            });
        }
        if key.is_int() && self.set_array(key.as_int().unwrap(), val) { return; }
        // Integral float keys store as the integer key (array part too;
        // from_value maps the rest to TableKey::Int as well).
        if key.is_float() {
            if let Some(i) = float_key_int(key.as_float().unwrap()) {
                if self.set_array(i, val) { return; }
            }
        }
        if let Some(k) = TableKey::from_value(key) {
            if val.is_nil() { self.hash.remove(&k); } else { self.hash.insert(k, val); }
        }
    }

    // Stores into the array part when `i` is in it or appends to it; false
    // when the key belongs in the hash part.
    #[inline(always)]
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

    pub fn length(&self) -> i64 {
        if self.array.is_empty() { return 0; }
        let mut lo = 0usize;
        let mut hi = self.array.len();
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            if self.array[mid - 1].is_nil() { hi = mid - 1; } else { lo = mid; }
        }
        lo as i64
    }
}

pub(crate) fn alloc_table_raw() -> *mut u8 {
    Box::into_raw(Box::new(Table::new())) as *mut u8
}

pub(crate) unsafe fn table_ref<'a>(v: Value) -> &'a mut Table {
    unsafe { &mut *(v.as_table().unwrap() as *mut Table) }
}

#[repr(C)] // gc must stay first: the GC reads the header through the object pointer.
pub struct LuaClosure {
    pub gc: crate::gc::GcHeader,
    pub proto: *const Proto,
    pub upvals: Vec<Value>,
}
