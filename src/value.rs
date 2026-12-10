//! `Value`, the NaN-boxed 64-bit representation of every script value.

/// NaN-boxed 64-bit value.
///
/// Layout when in NaN space (bits 62..51 all set — the sign bit is NOT part
/// of the signature, so both NaN halves are tag space):
///
///   [63]      ┐
///   [50..48]  ┘ type tag        (4 bits: sign bit + low 3)
///   [62..51]  1111_1111_1111    NaN signature  (12 bits)
///   [47..0]                     payload         (48 bits)
///
/// Floats that are not NaN pass through bit-for-bit unchanged (infinities
/// have bit 51 clear, so they never enter tag space). Every NaN is
/// canonicalized to CANON_NAN, a signaling-NaN pattern (bit 51 clear,
/// mantissa 1) that lies outside tag space: no float bit pattern can ever
/// be mistaken for a tagged value, and NaN stays a real float (is_float,
/// type "number", all comparisons false). It prints as "nan" whatever the
/// sign of the NaN that produced it. Heap pointers are
/// assumed to fit in 48 bits (a 4-level paging user-space address; bit 47
/// is used to tag native functions, see Vm::make_cfn_val). Integers outside
/// INLINE_INT_MIN..=INLINE_INT_MAX don't fit the 48-bit payload; those are
/// heap-boxed as a plain i64 under TAG_BIGINT instead (see Vm::make_int),
/// so the full i64 range round-trips correctly.

#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Value(u64);

const NAN_MASK:     u64 = 0x7FF8_0000_0000_0000;
const NAN_BITS:     u64 = 0xFFF8_0000_0000_0000;
const TAG_SHIFT:    u32 = 48;
const PAYLOAD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// The one bit pattern every NaN float is stored as (see the layout notes).
pub const CANON_NAN: u64 = 0x7FF0_0000_0000_0001;
const QUIET_NAN: u64 = 0x7FF8_0000_0000_0000;

// The tag is 4 bits: the sign bit (63) sits above the low 3 bits at 50..48.
// Sign-set tags (8..15) are the original kinds; sign-clear tags (0..7) are
// positive-NaN-space kinds: Bytes, and Cell — the heap cell holding a local
// captured by a closure. A cell only ever sits in the captured local's
// register or a closure's upvalue list, never in a script-visible value.
const TAG_BYTES:     u64 = 0;
const TAG_CELL:      u64 = 1;
const TAG_INT:       u64 = 8;
const TAG_MISC:      u64 = 9;
const TAG_TABLE:     u64 = 10;
const TAG_STRING:    u64 = 11;
const TAG_USERDATA:  u64 = 12;
const TAG_COROUTINE: u64 = 13;
const TAG_CLOSURE:   u64 = 14;
const TAG_BIGINT:    u64 = 15;

// The 48-bit payload can't hold every i64: values outside this range are
// heap-boxed as a plain `Box<i64>` (see Value::bigint) instead of truncated.
pub const INLINE_INT_MIN: i64 = -(1i64 << 47);
pub const INLINE_INT_MAX: i64 = (1i64 << 47) - 1;

const MISC_NIL:   u64 = 0;
const MISC_FALSE: u64 = 1;
const MISC_TRUE:  u64 = 2;

impl Value {
    #[inline(always)]
    fn tagged(tag: u64, payload: u64) -> Self {
        Self(NAN_BITS | ((tag & 0x7) << TAG_SHIFT) | (payload & PAYLOAD_MASK))
    }

    #[inline(always)]
    pub fn nil() -> Self { Self::tagged(TAG_MISC, MISC_NIL) }

    #[inline(always)]
    pub fn bool(b: bool) -> Self {
        Self::tagged(TAG_MISC, if b { MISC_TRUE } else { MISC_FALSE })
    }

    /// Inline integer: only valid for INLINE_INT_MIN..=INLINE_INT_MAX (the
    /// 48-bit payload). Crate-internal on purpose: an arbitrary i64 must go
    /// through Vm::make_int (or make_int_via_current_vm), which heap-boxes
    /// values outside the inline range instead of truncating them.
    #[inline(always)]
    pub(crate) fn int(n: i64) -> Self {
        debug_assert!((INLINE_INT_MIN..=INLINE_INT_MAX).contains(&n), "Value::int({n}) out of inline range");
        Self::tagged(TAG_INT, n.cast_unsigned())
    }

    /// Sum of two inline ints whose result is known to fit inline: the
    /// 48-bit two's-complement payloads add modulo 2^48, so a raw add plus
    /// re-tag is exact.
    #[inline(always)]
    pub(crate) fn int_add_inline(a: Value, b: Value) -> Self {
        debug_assert!(a.is_int() && b.is_int());
        Self((a.0.wrapping_add(b.0) & PAYLOAD_MASK) | (a.0 & !PAYLOAD_MASK))
    }

    #[inline(always)]
    pub fn bigint(ptr: *mut u8) -> Self {
        Self::tagged(TAG_BIGINT, ptr as u64)
    }

    #[inline(always)]
    pub fn float(f: f64) -> Self {
        let bits = f.to_bits();
        // A quiet NaN's bit pattern would collide with the tagged-value space.
        if f.is_nan() { Self(CANON_NAN) } else { Self(bits) }
    }

    #[inline(always)]
    pub fn is_nan(self) -> bool { self.0 == CANON_NAN }

    #[inline(always)]
    pub fn table(ptr: *mut u8) -> Self {
        Self::tagged(TAG_TABLE, ptr as u64)
    }

    #[inline(always)]
    pub fn string(ptr: *mut u8) -> Self {
        Self::tagged(TAG_STRING, ptr as u64)
    }

    #[inline(always)]
    pub fn userdata(ptr: *mut u8) -> Self {
        Self::tagged(TAG_USERDATA, ptr as u64)
    }

    #[inline(always)]
    pub fn coroutine(ptr: *mut u8) -> Self {
        Self::tagged(TAG_COROUTINE, ptr as u64)
    }

    #[inline(always)]
    pub fn closure(ptr: *mut u8) -> Self {
        Self::tagged(TAG_CLOSURE, ptr as u64)
    }

    #[inline(always)]
    pub fn bytes(ptr: *mut u8) -> Self {
        Self(NAN_MASK | ((ptr as u64) & PAYLOAD_MASK))
    }

    #[inline(always)]
    pub fn cell(ptr: *mut u8) -> Self {
        Self(NAN_MASK | (TAG_CELL << TAG_SHIFT) | ((ptr as u64) & PAYLOAD_MASK))
    }
    #[inline(always)]
    pub fn is_cell(self) -> bool { self.hi16() == Self::hi(TAG_CELL) }
    #[inline(always)]
    pub fn as_cell(self) -> Option<*mut u8> {
        if !self.is_cell() { return None; }
        Some((self.0 & PAYLOAD_MASK) as *mut u8)
    }

    #[inline(always)]
    fn is_nan_boxed(self) -> bool {
        (self.0 & NAN_MASK) == NAN_MASK
    }

    #[inline(always)]
    fn tag(self) -> u64 {
        ((self.0 >> TAG_SHIFT) & 0x7) | ((self.0 >> 60) & 0x8)
    }

    // Top 16 bits of a boxed value with `tag` (sign, NaN exponent, quiet
    // bit, low tag bits): each type test is one shift and one compare
    // instead of re-deriving the 4-bit tag.
    #[inline(always)]
    const fn hi(tag: u64) -> u64 { if tag & 8 != 0 { 0xFFF8 | (tag & 7) } else { 0x7FF8 | tag } }
    #[inline(always)]
    fn hi16(self) -> u64 { self.0 >> 48 }
    const NIL_BITS: u64 = (Self::hi(TAG_MISC) << 48) | MISC_NIL;
    const FALSE_BITS: u64 = (Self::hi(TAG_MISC) << 48) | MISC_FALSE;

    #[inline(always)]
    pub fn is_nil(self)       -> bool { self.0 == Self::NIL_BITS }
    #[inline(always)]
    pub fn is_bool(self)      -> bool { self.hi16() == Self::hi(TAG_MISC) && (self.0 & PAYLOAD_MASK) != MISC_NIL }
    #[inline(always)]
    pub fn is_int(self)       -> bool { self.hi16() == Self::hi(TAG_INT) }
    #[inline(always)]
    pub fn is_bigint(self)    -> bool { self.hi16() == Self::hi(TAG_BIGINT) }
    /// True for either integer representation — almost always what callers
    /// outside this module actually want ("is this logically an integer"),
    /// as opposed to is_int() which only means "uses the fast inline form".
    #[inline(always)]
    pub fn is_int_like(self)  -> bool { self.is_int() || self.is_bigint() }
    #[inline(always)]
    pub fn is_float(self)     -> bool { !self.is_nan_boxed() }
    #[inline(always)]
    pub fn is_number(self)    -> bool { self.is_float() || self.is_int_like() }
    #[inline(always)]
    pub fn is_table(self)     -> bool { self.hi16() == Self::hi(TAG_TABLE) }
    #[inline(always)]
    pub fn is_string(self)    -> bool { self.hi16() == Self::hi(TAG_STRING) }
    #[inline(always)]
    pub fn is_userdata(self)  -> bool { self.hi16() == Self::hi(TAG_USERDATA) }
    #[inline(always)]
    pub fn is_coroutine(self) -> bool { self.hi16() == Self::hi(TAG_COROUTINE) }
    #[inline(always)]
    pub fn is_closure(self)   -> bool { self.hi16() == Self::hi(TAG_CLOSURE) }
    #[inline(always)]
    pub fn is_bytes(self)     -> bool { self.hi16() == Self::hi(TAG_BYTES) }
    /// May point at a collectable object (write barriers skip the rest:
    /// floats, inline ints, nil and booleans).
    #[inline(always)]
    pub fn maybe_gc(self)     -> bool { self.is_nan_boxed() && !matches!(self.tag(), TAG_INT | TAG_MISC) }

    #[inline(always)]
    pub fn as_bool(self) -> Option<bool> {
        if self.is_nil()  { return Some(false); }
        if !self.is_bool() { return None; }
        Some((self.0 & PAYLOAD_MASK) == MISC_TRUE)
    }

    #[inline(always)]
    pub fn is_truthy(self) -> bool {
        self.0 != Self::NIL_BITS && self.0 != Self::FALSE_BITS
    }

    #[inline(always)]
    pub fn as_int(self) -> Option<i64> {
        if self.is_int() {
            let raw = (self.0 & PAYLOAD_MASK).cast_signed();
            return Some((raw << 16) >> 16);
        }
        if self.is_bigint() {
            let ptr = (self.0 & PAYLOAD_MASK) as *const crate::vm::GcBigInt;
            // SAFETY: a big-int value points at a live GcBigInt (crate::vm [live]).
            return Some(unsafe { (*ptr).n });
        }
        None
    }

    // The canonical NaN is a signaling pattern (see CANON_NAN); handing it
    // to libm as-is breaks C99 identities like pow(NaN, 0) == 1 (MSVC's pow
    // returns NaN for a signaling operand), so extraction yields a quiet NaN.
    #[inline(always)]
    fn float_bits(self) -> f64 {
        f64::from_bits(if self.0 == CANON_NAN { QUIET_NAN } else { self.0 })
    }

    #[inline(always)]
    pub fn as_float(self) -> Option<f64> {
        if !self.is_float() { return None; }
        Some(self.float_bits())
    }

    #[inline(always)]
    pub fn to_float(self) -> Option<f64> {
        if self.is_float() { return Some(self.float_bits()); }
        self.as_int().map(|n| n as f64)
    }

    #[inline(always)]
    pub fn as_bigint(self) -> Option<*mut u8> {
        if !self.is_bigint() { return None; }
        Some((self.0 & PAYLOAD_MASK) as *mut u8)
    }

    #[inline(always)]
    pub fn as_table(self) -> Option<*mut u8> {
        if !self.is_table() { return None; }
        Some((self.0 & PAYLOAD_MASK) as *mut u8)
    }

    #[inline(always)]
    pub fn as_string(self) -> Option<*mut u8> {
        if !self.is_string() { return None; }
        Some((self.0 & PAYLOAD_MASK) as *mut u8)
    }

    #[inline(always)]
    pub fn as_userdata(self) -> Option<*mut u8> {
        if !self.is_userdata() { return None; }
        Some((self.0 & PAYLOAD_MASK) as *mut u8)
    }

    #[inline(always)]
    pub fn as_coroutine(self) -> Option<*mut u8> {
        if !self.is_coroutine() { return None; }
        Some((self.0 & PAYLOAD_MASK) as *mut u8)
    }

    #[inline(always)]
    pub fn as_closure(self) -> Option<*mut u8> {
        if !self.is_closure() { return None; }
        Some((self.0 & PAYLOAD_MASK) as *mut u8)
    }

    #[inline(always)]
    pub fn as_bytes_ptr(self) -> Option<*mut u8> {
        if !self.is_bytes() { return None; }
        Some((self.0 & PAYLOAD_MASK) as *mut u8)
    }

    #[inline(always)]
    pub fn raw_bits(self) -> u64 { self.0 }

    #[inline(always)]
    pub fn from_raw(bits: u64) -> Self { Self(bits) }

    pub fn type_name(self) -> &'static str {
        if self.is_nil()       { "nil" }
        else if self.is_bool() { "boolean" }
        else if self.is_int_like() { "integer" }
        else if self.is_float(){ "float" }
        else if self.is_string(){ "string" }
        else if self.is_table()  { "table" }
        else if self.is_coroutine() { "coroutine" }
        else if self.is_userdata() || self.is_closure() { "function" }
        else if self.is_bytes()  { "bytes" }
        else { "unknown" }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self.is_int_like(), other.is_int_like(), self.is_float(), other.is_float()) {
            (true, true, _, _) => self.as_int().unwrap() == other.as_int().unwrap(),
            (true, false, _, true) =>
                cmp_int_float(self.as_int().unwrap(), other.as_float().unwrap()) == Some(Ordering::Equal),
            (false, true, true, _) =>
                cmp_int_float(other.as_int().unwrap(), self.as_float().unwrap()) == Some(Ordering::Equal),
            (false, false, true, true) => self.as_float().unwrap() == other.as_float().unwrap(),
            _ => self.0 == other.0,
        }
    }
}

use std::cmp::Ordering;

// Exact ordering of an i64 against an f64, without rounding the integer
// through f64 first (which would make i64::MAX == 2^63).
#[expect(clippy::cast_possible_truncation, reason = "float-to-int conversions run only on values already checked to be in i64 range")]
pub fn cmp_int_float(i: i64, f: f64) -> Option<Ordering> {
    if f.is_nan() { return None; }
    if f >= 9223372036854775808.0 { return Some(Ordering::Less); }
    if f < -9223372036854775808.0 { return Some(Ordering::Greater); }
    let fl = f.floor() as i64;
    match i.cmp(&fl) {
        Ordering::Equal => Some(if f > fl as f64 { Ordering::Less } else { Ordering::Equal }),
        ord => Some(ord),
    }
}

/// Lua's LUAI_NUMFFORMAT "%.14g" plus the ".0" suffix Lua appends to floats
/// that print without a fraction or exponent (so tostring(3.0) == "3.0").
#[expect(clippy::cast_sign_loss, reason = "the clamped decimal count is non-negative")]
pub fn lua_float_str(f: f64) -> String {
    if f.is_infinite() { return if f > 0.0 { "inf".into() } else { "-inf".into() }; }
    if f.is_nan() { return "nan".into(); }
    if f == 0.0 { return if f.is_sign_negative() { "-0.0".into() } else { "0.0".into() }; }
    // Round to 14 significant digits, then pick fixed vs scientific the way
    // C's %g does: scientific iff the decimal exponent is < -4 or >= 14.
    let e = format!("{f:.13e}");
    let exp: i32 = e[e.rfind('e').unwrap() + 1..].parse().unwrap();
    let mut s = if (-4..14).contains(&exp) {
        let decimals = (13 - exp).max(0) as usize;
        let mut t = format!("{f:.decimals$}");
        if t.contains('.') {
            while t.ends_with('0') { t.pop(); }
            if t.ends_with('.') { t.pop(); }
        }
        t
    } else {
        let t = e;
        let epos = t.rfind('e').unwrap();
        let mut mantissa: String = t[..epos].into();
        while mantissa.ends_with('0') { mantissa.pop(); }
        if mantissa.ends_with('.') { mantissa.pop(); }
        format!("{}e{}{:02}", mantissa, if exp < 0 { "-" } else { "+" }, exp.abs())
    };
    if !s.contains(['.', 'e', 'n']) { s.push_str(".0"); }
    s
}

impl Eq for Value {}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_nil()        { write!(f, "nil") }
        else if self.is_bool()  { write!(f, "{}", (self.0 & PAYLOAD_MASK) == MISC_TRUE) }
        else if self.is_int_like() { write!(f, "{}i", self.as_int().unwrap()) }
        else if self.is_float() { write!(f, "{}f", self.as_float().unwrap()) }
        else if self.is_string()    { write!(f, "string({:x})", self.0 & PAYLOAD_MASK) }
        else if self.is_table()     { write!(f, "table({:x})", self.0 & PAYLOAD_MASK) }
        else if self.is_userdata()  { write!(f, "function({:x})", self.0 & PAYLOAD_MASK) }
        else if self.is_coroutine() { write!(f, "coroutine({:x})", self.0 & PAYLOAD_MASK) }
        else if self.is_closure()   { write!(f, "function({:x})", self.0 & PAYLOAD_MASK) }
        else if self.is_bytes()     { write!(f, "bytes({:x})", self.0 & PAYLOAD_MASK) }
        else { write!(f, "Value({:#018x})", self.0) }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_nil()        { write!(f, "nil") }
        else if self.is_bool()  { write!(f, "{}", (self.0 & PAYLOAD_MASK) == MISC_TRUE) }
        else if self.is_int_like() { write!(f, "{}", self.as_int().unwrap()) }
        else if self.is_float() { write!(f, "{}", lua_float_str(self.as_float().unwrap())) }
        else { write!(f, "{}", self.type_name()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_nil() {
        let v = Value::nil();
        assert!(v.is_nil());
        assert!(!v.is_bool());
        assert!(!v.is_int());
        assert!(!v.is_float());
        assert!(!v.is_truthy());
    }

    #[test]
    fn value_bool() {
        assert!(Value::bool(true).is_truthy());
        assert!(!Value::bool(false).is_truthy());
        assert_eq!(Value::bool(true).as_bool(), Some(true));
        assert_eq!(Value::bool(false).as_bool(), Some(false));
    }

    #[test]
    fn value_int_roundtrip() {
        for n in [0i64, 1, -1, 42, -42, i64::from(i32::MAX), i64::from(i32::MIN),
                  (1i64 << 47) - 1, -(1i64 << 47)] {
            let v = Value::int(n);
            assert!(v.is_int(), "n={n}");
            assert_eq!(v.as_int(), Some(n), "n={n}");
        }
    }

    #[test]
    fn value_float_roundtrip() {
        for f in [0.0f64, 1.0, -1.0, 2.5, f64::INFINITY, f64::NEG_INFINITY,
                  f64::MAX, f64::MIN_POSITIVE] {
            let v = Value::float(f);
            assert!(v.is_float(), "f={f}");
            assert_eq!(v.as_float().unwrap().to_bits(), f.to_bits(), "f={f}");
        }
    }

    #[test]
    fn value_nan_is_one_canonical_float() {
        for f in [f64::NAN, -f64::NAN, f64::from_bits(0x7FF8_0000_DEAD_BEEF)] {
            let v = Value::float(f);
            assert!(v.is_float() && v.is_nan() && !v.is_nil());
            assert!(v.as_float().unwrap().is_nan());
            assert_eq!(v.raw_bits(), CANON_NAN);
        }
    }

    #[test]
    fn value_int_float_equality() {
        assert_eq!(Value::int(3), Value::float(3.0));
        assert_eq!(Value::float(0.0), Value::int(0));
        assert_ne!(Value::int(3), Value::float(3.5));
    }

    #[test]
    fn value_size() {
        assert_eq!(std::mem::size_of::<Value>(), 8);
    }

    #[test]
    fn value_ptr_roundtrip() {
        let x: u64 = 0x0000_DEAD_BEEF_0010;
        let ptr = x as *mut u8;
        let v = Value::table(ptr);
        assert!(v.is_table());
        assert_eq!(v.as_table().unwrap() as u64, x);
    }

    #[test]
    fn value_type_names() {
        assert_eq!(Value::nil().type_name(),       "nil");
        assert_eq!(Value::bool(true).type_name(),  "boolean");
        assert_eq!(Value::int(0).type_name(),       "integer");
        assert_eq!(Value::float(1.0).type_name(),   "float");
    }
}
