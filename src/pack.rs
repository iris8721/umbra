//! Lua 5.4 string.pack/string.unpack: the full format language — fixed-width
//! and native-size integers, floats, fixed-length/length-prefixed/zero-
//! terminated strings, padding, endianness ('<', '>', '=') and alignment
//! ('!n', 'Xop'). Native sizes match Lua on a 64-bit build: int 4, long/
//! lua_Integer/size_t 8, float 4, double/lua_Number 8, native alignment 8.

// Widest integer size the format accepts ('i16', 's16', '!16').
const MAXINTSIZE: usize = 16;
// offsetof(struct { char c; union { maxalign_t } u; }, u) on x86-64.
const NATIVE_ALIGN: usize = 8;
const NATIVE_LITTLE: bool = true;

#[derive(Debug, Clone)]
pub enum PackValue {
    Int(i64),
    Float(f64),
    Str(Vec<u8>),
}

#[expect(clippy::cast_possible_truncation, reason = "float-to-int conversions run only on values already checked to be in i64 range")]
fn as_int(v: &PackValue) -> Result<i64, String> {
    match v {
        PackValue::Int(n) => Ok(*n),
        PackValue::Float(f) if f.fract() == 0.0
            && *f >= -9223372036854775808.0 && *f < 9223372036854775808.0 => Ok(*f as i64),
        PackValue::Float(_) => Err("number has no integer representation".to_string()),
        PackValue::Str(_) => Err("number expected".to_string()),
    }
}

fn as_float(v: &PackValue) -> Result<f64, String> {
    match v {
        PackValue::Int(n) => Ok(*n as f64),
        PackValue::Float(f) => Ok(*f),
        PackValue::Str(_) => Err("number expected".to_string()),
    }
}

fn as_bytes(v: &PackValue) -> Result<&[u8], String> {
    match v {
        PackValue::Str(s) => Ok(s),
        _ => Err("string expected".to_string()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Opt {
    Int,      // b h l j i[n]
    Uint,     // B H L J T I[n]
    F32,      // f
    F64,      // d n
    Chars,    // c[n]
    LenStr,   // s[n]
    ZStr,     // z
    Pad,      // x
    PadAlign, // X<op>
    Nop,      // space, < > = !
}

struct Header {
    little: bool,
    maxalign: usize,
}

// getnum: digits or the default; saturates so an overflowing numeral fails
// the caller's range check instead of wrapping.
fn read_num(fmt: &[u8], i: &mut usize, default: usize) -> usize {
    let start = *i;
    let mut n: usize = 0;
    while *i < fmt.len() && fmt[*i].is_ascii_digit() {
        n = n.saturating_mul(10).saturating_add((fmt[*i] - b'0') as usize);
        *i += 1;
    }
    if *i == start { default } else { n }
}

// getnumlimit: sizes for i/I/s/! must be in 1..=MAXINTSIZE.
fn read_num_limit(fmt: &[u8], i: &mut usize, default: usize, who: &str) -> Result<usize, String> {
    let n = read_num(fmt, i, default);
    if n == 0 || n > MAXINTSIZE {
        return Err(format!("{who}: integral size ({n}) out of limits [1,{MAXINTSIZE}]"));
    }
    Ok(n)
}

fn getoption(h: &mut Header, fmt: &[u8], i: &mut usize, who: &str) -> Result<(Opt, usize), String> {
    let c = fmt[*i];
    *i += 1;
    let (opt, size) = match c {
        b'b' => (Opt::Int, 1),
        b'B' => (Opt::Uint, 1),
        b'h' => (Opt::Int, 2),
        b'H' => (Opt::Uint, 2),
        b'l' => (Opt::Int, 8),
        b'L' => (Opt::Uint, 8),
        b'j' => (Opt::Int, 8),
        b'J' => (Opt::Uint, 8),
        b'T' => (Opt::Uint, 8),
        b'f' => (Opt::F32, 4),
        b'n' | b'd' => (Opt::F64, 8),
        b'i' => (Opt::Int, read_num_limit(fmt, i, 4, who)?),
        b'I' => (Opt::Uint, read_num_limit(fmt, i, 4, who)?),
        b's' => (Opt::LenStr, read_num_limit(fmt, i, 8, who)?),
        b'c' => {
            let start = *i;
            let n = read_num(fmt, i, 0);
            if *i == start {
                return Err(format!("{who}: missing size for format option 'c'"));
            }
            (Opt::Chars, n)
        }
        b'z' => (Opt::ZStr, 0),
        b'x' => (Opt::Pad, 1),
        b'X' => (Opt::PadAlign, 0),
        b' ' => (Opt::Nop, 0),
        b'<' => { h.little = true; (Opt::Nop, 0) }
        b'>' => { h.little = false; (Opt::Nop, 0) }
        b'=' => { h.little = NATIVE_LITTLE; (Opt::Nop, 0) }
        b'!' => { h.maxalign = read_num_limit(fmt, i, NATIVE_ALIGN, who)?; (Opt::Nop, 0) }
        _ => return Err(format!("{who}: invalid format option '{}'", c as char)),
    };
    Ok((opt, size))
}

// getdetails: the option, its size, and the padding needed to align it.
// Alignment follows size, capped at maxalign; 'X' takes its alignment from
// the option that follows it (which is consumed but packs/skips nothing).
fn getdetails(h: &mut Header, fmt: &[u8], i: &mut usize, totalsize: usize, who: &str)
    -> Result<(Opt, usize, usize), String>
{
    let (opt, size) = getoption(h, fmt, i, who)?;
    let mut align = size;
    if opt == Opt::PadAlign {
        if *i >= fmt.len() {
            return Err(format!("{who}: invalid next option for option 'X'"));
        }
        let (next, next_size) = getoption(h, fmt, i, who)?;
        if next == Opt::Chars || next_size == 0 {
            return Err(format!("{who}: invalid next option for option 'X'"));
        }
        align = next_size;
    }
    let ntoalign = if align <= 1 || opt == Opt::Chars {
        0
    } else {
        if align > h.maxalign { align = h.maxalign; }
        if align & (align - 1) != 0 {
            return Err(format!("{who}: format asks for alignment not power of 2"));
        }
        (align - (totalsize & (align - 1))) & (align - 1)
    };
    Ok((opt, size, ntoalign))
}

// packint: low 8 bytes of n in the chosen endianness; bytes past 8 are the
// sign extension for negative signed values, zero otherwise.
fn push_int(out: &mut Vec<u8>, n: i64, size: usize, little: bool, neg: bool) {
    let b = n.to_le_bytes();
    let at = |k: usize| if k < 8 { b[k] } else if neg { 0xFF } else { 0 };
    if little {
        for k in 0..size { out.push(at(k)); }
    } else {
        for k in (0..size).rev() { out.push(at(k)); }
    }
}

#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, reason = "string.pack semantics: sizes are 1..=16 and values are range-checked against the size before narrowing")]
pub fn pack(fmt: &str, args: &[PackValue]) -> Result<Vec<u8>, String> {
    const WHO: &str = "string.pack";
    let f = fmt.as_bytes();
    let mut h = Header { little: NATIVE_LITTLE, maxalign: 1 };
    let mut i = 0;
    let mut arg_i = 0;
    let mut out = Vec::new();

    macro_rules! next_arg {
        () => {{
            let v = args.get(arg_i).ok_or_else(|| format!("{WHO}: too few arguments"))?;
            arg_i += 1;
            v
        }};
    }

    while i < f.len() {
        let (opt, size, ntoalign) = getdetails(&mut h, f, &mut i, out.len(), WHO)?;
        if ntoalign.checked_add(size).and_then(|n| n.checked_add(out.len()))
            .is_none_or(|total| total > crate::vm::MAX_ALLOC_LEN)
        {
            return Err(format!("{WHO}: result too large"));
        }
        out.resize(out.len() + ntoalign, 0);
        match opt {
            Opt::Int => {
                let n = as_int(next_arg!()).map_err(|e| format!("{WHO}: {e}"))?;
                if size < 8 {
                    let lim = 1i64 << (size * 8 - 1);
                    if n < -lim || n >= lim {
                        return Err(format!("{WHO}: integer overflow"));
                    }
                }
                push_int(&mut out, n, size, h.little, n < 0);
            }
            Opt::Uint => {
                let n = as_int(next_arg!()).map_err(|e| format!("{WHO}: {e}"))?;
                if size < 8 && n.cast_unsigned() >= (1u64 << (size * 8)) {
                    return Err(format!("{WHO}: unsigned overflow"));
                }
                push_int(&mut out, n, size, h.little, false);
            }
            Opt::F32 => {
                let v = as_float(next_arg!()).map_err(|e| format!("{WHO}: {e}"))? as f32;
                out.extend_from_slice(&if h.little { v.to_le_bytes() } else { v.to_be_bytes() });
            }
            Opt::F64 => {
                let v = as_float(next_arg!()).map_err(|e| format!("{WHO}: {e}"))?;
                out.extend_from_slice(&if h.little { v.to_le_bytes() } else { v.to_be_bytes() });
            }
            Opt::Chars => {
                if size > crate::vm::MAX_ALLOC_LEN {
                    return Err(format!("{WHO}: 'c{size}' too large"));
                }
                let s = as_bytes(next_arg!()).map_err(|e| format!("{WHO}: {e}"))?;
                if s.len() > size {
                    return Err(format!("{WHO}: string longer than given size"));
                }
                out.extend_from_slice(s);
                out.resize(out.len() + (size - s.len()), 0);
            }
            Opt::LenStr => {
                let s = as_bytes(next_arg!()).map_err(|e| format!("{WHO}: {e}"))?;
                if size < 8 && s.len() as u64 >= (1u64 << (size * 8)) {
                    return Err(format!("{WHO}: string length does not fit in given size"));
                }
                push_int(&mut out, s.len() as i64, size, h.little, false);
                out.extend_from_slice(s);
            }
            Opt::ZStr => {
                let s = as_bytes(next_arg!()).map_err(|e| format!("{WHO}: {e}"))?;
                if s.contains(&0) {
                    return Err(format!("{WHO}: string contains zeros"));
                }
                out.extend_from_slice(s);
                out.push(0);
            }
            Opt::Pad => out.push(0),
            Opt::PadAlign | Opt::Nop => {}
        }
    }
    Ok(out)
}

// unpackint: low min(size,8) bytes become the value; a signed value under 8
// bytes sign-extends, and bytes past 8 must all match the sign extension.
fn read_int(data: &[u8], pos: usize, size: usize, signed: bool, little: bool) -> Result<i64, String> {
    let bs = &data[pos..pos + size];
    let limit = size.min(8);
    let mut res: u64 = 0;
    for k in (0..limit).rev() {
        res <<= 8;
        res |= u64::from(bs[if little { k } else { size - 1 - k }]);
    }
    if size < 8 {
        if signed {
            let mask = 1u64 << (size * 8 - 1);
            res = (res ^ mask).wrapping_sub(mask);
        }
    } else if size > 8 {
        let ext = if !signed || res.cast_signed() >= 0 { 0x00 } else { 0xFF };
        for k in 8..size {
            if bs[if little { k } else { size - 1 - k }] != ext {
                return Err(format!("string.unpack: {size}-byte integer does not fit into Lua Integer"));
            }
        }
    }
    Ok(res.cast_signed())
}

// posrelatI: 1-based position; 0 and positions before the start clip to 1.
#[expect(clippy::cast_possible_wrap, reason = "lengths and positions are bounded by MAX_ALLOC_LEN, so they fit in i64")]
fn pos_relat(init: i64, len: usize) -> i64 {
    if init > 0 { init }
    else if init == 0 || init.unsigned_abs() > len as u64 { 1 }
    else { len as i64 + init + 1 }
}

/// Returns the unpacked values and the byte position just past the last one
/// consumed (0-based; the caller adds 1 for the 1-based result).
#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "positions are range-checked against the data length before each conversion")]
pub fn unpack(fmt: &str, data: &[u8], start: i64) -> Result<(Vec<PackValue>, usize), String> {
    const WHO: &str = "string.unpack";
    let pos0 = pos_relat(start, data.len());
    if pos0 > data.len() as i64 + 1 {
        return Err(format!("{WHO}: initial position out of string"));
    }
    let f = fmt.as_bytes();
    let mut h = Header { little: NATIVE_LITTLE, maxalign: 1 };
    let mut i = 0;
    let mut pos = (pos0 - 1) as usize;
    let mut results = Vec::new();

    while i < f.len() {
        let (opt, size, ntoalign) = getdetails(&mut h, f, &mut i, pos, WHO)?;
        if ntoalign.checked_add(size).is_none_or(|n| n > data.len() - pos) {
            return Err(format!("{WHO}: data string too short"));
        }
        pos += ntoalign;
        match opt {
            Opt::Int => results.push(PackValue::Int(read_int(data, pos, size, true, h.little)?)),
            Opt::Uint => results.push(PackValue::Int(read_int(data, pos, size, false, h.little)?)),
            Opt::F32 => {
                let arr: [u8; 4] = data[pos..pos + 4].try_into().unwrap();
                let v = if h.little { f32::from_le_bytes(arr) } else { f32::from_be_bytes(arr) };
                results.push(PackValue::Float(f64::from(v)));
            }
            Opt::F64 => {
                let arr: [u8; 8] = data[pos..pos + 8].try_into().unwrap();
                let v = if h.little { f64::from_le_bytes(arr) } else { f64::from_be_bytes(arr) };
                results.push(PackValue::Float(v));
            }
            Opt::Chars => results.push(PackValue::Str(data[pos..pos + size].to_vec())),
            Opt::LenStr => {
                let len = read_int(data, pos, size, false, h.little)? as usize;
                if len > data.len() - pos - size {
                    return Err(format!("{WHO}: data string too short"));
                }
                results.push(PackValue::Str(data[pos + size..pos + size + len].to_vec()));
                pos += len;
            }
            Opt::ZStr => {
                let end = data[pos..].iter().position(|&b| b == 0)
                    .map(|p| pos + p)
                    .ok_or_else(|| format!("{WHO}: unfinished string for format 'z'"))?;
                results.push(PackValue::Str(data[pos..end].to_vec()));
                pos += end - pos + 1;
            }
            Opt::Pad | Opt::PadAlign | Opt::Nop => {}
        }
        pos += size;
    }
    Ok((results, pos))
}

/// string.packsize: total bytes a format packs, or an error for the
/// variable-length options ('s', 'z').
#[expect(clippy::cast_possible_truncation, reason = "sizes are 1..=16 bytes")]
pub fn packsize(fmt: &str) -> Result<usize, String> {
    const WHO: &str = "string.packsize";
    let f = fmt.as_bytes();
    let mut h = Header { little: NATIVE_LITTLE, maxalign: 1 };
    let mut i = 0;
    let mut total = 0usize;
    while i < f.len() {
        let (opt, size, ntoalign) = getdetails(&mut h, f, &mut i, total, WHO)?;
        if opt == Opt::LenStr || opt == Opt::ZStr {
            return Err(format!("{WHO}: variable-length format"));
        }
        total = ntoalign.checked_add(size).and_then(|n| total.checked_add(n))
            .filter(|&t| t <= i64::MAX as usize)
            .ok_or_else(|| format!("{WHO}: format result too large"))?;
    }
    Ok(total)
}

#[cfg(test)]
mod prop_tests {
    //! Property tests: random well-formed formats roundtrip through
    //! pack/unpack against an independent layout model, and arbitrary
    //! formats/data never panic.
    use super::*;
    use std::fmt::Write as _;
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum Item {
        Int { spec: String, size: usize, signed: bool, n: i64 },
        F32(f32),
        F64(f64),
        Chars(usize, Vec<u8>),
        LenStr(usize, Vec<u8>),
        ZStr(Vec<u8>),
        Pad,
        Endian(u8),
        MaxAlign(usize),
        AlignTo(usize),
    }

    #[expect(clippy::cast_possible_truncation, reason = "test oracle mirrors the interpreter's own guarded conversions")]
    fn int_item() -> impl Strategy<Value = Item> {
        let spec = prop_oneof![
            Just(("b".to_string(), 1, true)), Just(("B".to_string(), 1, false)),
            Just(("h".to_string(), 2, true)), Just(("H".to_string(), 2, false)),
            Just(("l".to_string(), 8, true)), Just(("L".to_string(), 8, false)),
            Just(("j".to_string(), 8, true)), Just(("J".to_string(), 8, false)),
            Just(("T".to_string(), 8, false)), Just(("i".to_string(), 4, true)),
            Just(("I".to_string(), 4, false)),
            (1usize..=16, any::<bool>()).prop_map(|(n, s)| (format!("{}{n}", if s { 'i' } else { 'I' }), n, s)),
        ];
        (spec, any::<i64>(), any::<u8>()).prop_map(|((spec, size, signed), raw, pick)| {
            // Fit the value to the size: a random in-range value, or a range edge.
            let n = if size >= 8 {
                raw
            } else {
                let bits = size as u32 * 8;
                let (lo, hi) = if signed {
                    (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1)
                } else {
                    (0, (1i64 << bits) - 1)
                };
                match pick % 4 { 0 => lo, 1 => hi, _ => lo + (raw.rem_euclid(hi - lo + 1)) }
            };
            Item::Int { spec, size, signed, n }
        })
    }

    fn bytes(max: usize, nonzero: bool) -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(if nonzero { 1u8..=255 } else { 0u8..=255 }, 0..max)
    }

    fn item() -> impl Strategy<Value = Item> {
        prop_oneof![
            4 => int_item(),
            1 => any::<f32>().prop_map(Item::F32),
            1 => any::<f64>().prop_map(Item::F64),
            1 => (0usize..12).prop_flat_map(|n| (Just(n), bytes(n + 1, false)))
                .prop_map(|(n, mut s)| { s.truncate(n); Item::Chars(n, s) }),
            1 => (1usize..=16, bytes(20, false)).prop_map(|(n, s)| Item::LenStr(n, s)),
            1 => bytes(20, true).prop_map(Item::ZStr),
            1 => Just(Item::Pad),
            1 => prop_oneof![Just(b'<'), Just(b'>'), Just(b'=')].prop_map(Item::Endian),
            1 => prop_oneof![Just(1usize), Just(2), Just(4), Just(8), Just(16)].prop_map(Item::MaxAlign),
            1 => prop_oneof![Just(1usize), Just(2), Just(4), Just(8), Just(16)].prop_map(Item::AlignTo),
        ]
    }

    fn render(items: &[Item]) -> (String, Vec<PackValue>) {
        let mut fmt = String::new();
        let mut args = Vec::new();
        for it in items {
            match it {
                Item::Int { spec, n, .. } => { fmt += spec; args.push(PackValue::Int(*n)); }
                Item::F32(v) => { fmt += "f"; args.push(PackValue::Float(f64::from(*v))); }
                Item::F64(v) => { fmt += "d"; args.push(PackValue::Float(*v)); }
                Item::Chars(n, s) => { let _ = write!(fmt, "c{n}"); args.push(PackValue::Str(s.clone())); }
                Item::LenStr(n, s) => { let _ = write!(fmt, "s{n}"); args.push(PackValue::Str(s.clone())); }
                Item::ZStr(s) => { fmt += "z"; args.push(PackValue::Str(s.clone())); }
                Item::Pad => fmt += "x",
                Item::Endian(c) => fmt.push(*c as char),
                Item::MaxAlign(n) => { let _ = write!(fmt, "!{n}"); },
                Item::AlignTo(n) => { let _ = write!(fmt, "Xi{n}"); },
            }
            fmt.push(' ');
        }
        (fmt, args)
    }

    // Independent model of the packed layout: expected bytes for every item,
    // with alignment padding computed from Lua's rules.
    // None when the format must be rejected (an alignment that is not a
    // power of two).
    fn model(items: &[Item]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut little = true;
        let mut maxalign = 1usize;
        let align = |out: &mut Vec<u8>, size: usize, maxalign: usize| -> Option<()> {
            let a = size.min(maxalign);
            if size > 1 && a > 1 {
                if !a.is_power_of_two() { return None; }
                while !out.len().is_multiple_of(a) { out.push(0); }
            }
            Some(())
        };
        let put = |out: &mut Vec<u8>, le: &[u8], little: bool| {
            if little { out.extend_from_slice(le) } else { out.extend(le.iter().rev()) }
        };
        for it in items {
            match it {
                Item::Int { size, signed, n, .. } => {
                    align(&mut out, *size, maxalign)?;
                    let wide: i128 = if *signed { i128::from(*n) } else { i128::from((*n).cast_unsigned()) };
                    put(&mut out, &wide.to_le_bytes()[..*size], little);
                }
                Item::F32(v) => { align(&mut out, 4, maxalign)?; put(&mut out, &v.to_le_bytes(), little); }
                Item::F64(v) => { align(&mut out, 8, maxalign)?; put(&mut out, &v.to_le_bytes(), little); }
                Item::Chars(n, s) => { out.extend_from_slice(s); out.resize(out.len() + n - s.len(), 0); }
                Item::LenStr(n, s) => {
                    align(&mut out, *n, maxalign)?;
                    put(&mut out, &(s.len() as u128).to_le_bytes()[..*n], little);
                    out.extend_from_slice(s);
                }
                Item::ZStr(s) => { out.extend_from_slice(s); out.push(0); }
                Item::Pad => out.push(0),
                Item::Endian(c) => little = *c != b'>',
                Item::MaxAlign(n) => maxalign = *n,
                Item::AlignTo(n) => align(&mut out, *n, maxalign)?,
            }
        }
        Some(out)
    }

    fn same(a: &PackValue, b: &PackValue) -> bool {
        match (a, b) {
            (PackValue::Int(x), PackValue::Int(y)) => x == y,
            (PackValue::Float(x), PackValue::Float(y)) => x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()),
            (PackValue::Str(x), PackValue::Str(y)) => x == y,
            _ => false,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        #[test]
        fn pack_matches_layout_model_and_roundtrips(items in prop::collection::vec(item(), 0..12)) {
            // A LenStr's length prefix must fit its size; the generator only
            // makes strings shorter than 2^8, which every size >= 1 holds.
            let (fmt, args) = render(&items);
            let Some(want) = model(&items) else {
                prop_assert!(pack(&fmt, &args).is_err(), "fmt {} should be rejected", fmt);
                prop_assert!(packsize(&fmt).is_err() || items.iter().any(|i| matches!(i, Item::LenStr(..) | Item::ZStr(_))));
                return Ok(());
            };
            let packed = pack(&fmt, &args).map_err(|e| TestCaseError::fail(format!("{fmt}: {e}")))?;
            prop_assert_eq!(&packed, &want, "fmt {}", fmt);

            let (vals, end) = unpack(&fmt, &packed, 1).map_err(|e| TestCaseError::fail(format!("{fmt}: {e}")))?;
            prop_assert_eq!(end, packed.len(), "fmt {}", fmt);
            let expected: Vec<PackValue> = args.iter().zip(items.iter().filter(|i| !matches!(i,
                Item::Pad | Item::Endian(_) | Item::MaxAlign(_) | Item::AlignTo(_))))
                .map(|(a, it)| match (a, it) {
                    (PackValue::Str(s), Item::Chars(n, _)) => {
                        let mut s = s.clone();
                        s.resize(*n, 0);
                        PackValue::Str(s)
                    }
                    _ => a.clone(),
                })
                .collect();
            prop_assert_eq!(vals.len(), expected.len());
            for (v, e) in vals.iter().zip(&expected) {
                prop_assert!(same(v, e), "fmt {}: got {:?}, want {:?}", fmt, v, e);
            }

            let variable = items.iter().any(|i| matches!(i, Item::LenStr(..) | Item::ZStr(_)));
            match packsize(&fmt) {
                Ok(n) => { prop_assert!(!variable); prop_assert_eq!(n, packed.len()); }
                Err(_) => prop_assert!(variable),
            }
        }

        #[test]
        #[expect(clippy::cast_possible_wrap, reason = "test oracle mirrors the interpreter's own guarded conversions")]
        fn unpack_at_offset_skips_prefix(items in prop::collection::vec(item(), 1..6),
                                         blocks in 0usize..3, fill: u8) {
            // Unpacking from position k+1 must not depend on the k bytes
            // before it. Alignment is relative to the start of the data
            // (Lua's str_unpack aligns on the absolute position), so the
            // prefix is a whole number of maximal-alignment blocks.
            let (fmt, args) = render(&items);
            let Ok(packed) = pack(&fmt, &args) else { return Ok(()) };
            let prefix = vec![fill; 16 * blocks];
            let mut data = prefix.clone();
            data.extend_from_slice(&packed);
            let (a, end_a) = unpack(&fmt, &packed, 1).unwrap();
            let start = prefix.len() as i64 + 1;
            // A negative start counts from the end.
            let neg = start - data.len() as i64 - 1;
            for s in [start, neg] {
                if s == 0 { continue; }
                let (b, end_b) = unpack(&fmt, &data, s).unwrap();
                prop_assert_eq!(end_b, end_a + prefix.len());
                prop_assert!(a.iter().zip(&b).all(|(x, y)| same(x, y)) && a.len() == b.len());
            }
        }

        #[test]
        #[expect(clippy::cast_possible_truncation, reason = "test oracle mirrors the interpreter's own guarded conversions")]
        fn out_of_range_ints_are_rejected(size in 1usize..8, signed: bool, n: i64) {
            let bits = size as u32 * 8;
            let fits = if signed {
                n >= -(1i64 << (bits - 1)) && n < (1i64 << (bits - 1))
            } else {
                n.cast_unsigned() < (1u64 << bits)
            };
            let fmt = format!("{}{size}", if signed { 'i' } else { 'I' });
            prop_assert_eq!(pack(&fmt, &[PackValue::Int(n)]).is_ok(), fits);
        }

        #[test]
        fn arbitrary_formats_never_panic(
            fmt in "[bBhHlLjJTiIfdnczsxX!<>= 0-9]{0,16}",
            data in bytes(40, false),
            start in -50i64..50,
            ints in prop::collection::vec(any::<i64>(), 0..6),
            strs in prop::collection::vec(bytes(6, false), 0..4),
        ) {
            let mut args: Vec<PackValue> = ints.iter().map(|&n| PackValue::Int(n)).collect();
            args.extend(strs.into_iter().map(PackValue::Str));
            args.push(PackValue::Float(1.5));
            let _ = pack(&fmt, &args);
            let _ = packsize(&fmt);
            if let Ok((_, end)) = unpack(&fmt, &data, start) {
                prop_assert!(end <= data.len());
            }
        }
    }
}
