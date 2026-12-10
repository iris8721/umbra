//! Lua-style pattern matching (character classes, sets, quantifiers, anchors,
//! captures, %b balanced match, %f frontier, %1-%9 backreferences). Operates
//! on raw bytes, matching real Lua's own byte-oriented (not Unicode-aware)
//! semantics — %a/%d/etc. only recognize ASCII, same as upstream.

const CAP_UNFINISHED: isize = -1;
const CAP_POSITION: isize = -2;
const MAX_CAPTURES: usize = 32;
const MAX_DEPTH: u32 = 200;

pub enum Capture {
    Str(usize, usize),
    Position(usize),
}

pub struct Match {
    pub start: usize,
    pub end: usize,
    pub captures: Vec<Capture>,
}

fn match_class(c: u8, cl: u8) -> bool {
    let res = match cl.to_ascii_lowercase() {
        b'a' => c.is_ascii_alphabetic(),
        b'd' => c.is_ascii_digit(),
        b'l' => c.is_ascii_lowercase(),
        b'u' => c.is_ascii_uppercase(),
        b's' => c.is_ascii_whitespace() || c == 0x0B, // C isspace includes \v
        b'w' => c.is_ascii_alphanumeric(),
        b'c' => c.is_ascii_control(),
        b'p' => c.is_ascii_punctuation(),
        b'x' => c.is_ascii_hexdigit(),
        b'g' => c.is_ascii_graphic(),
        _ => return c == cl,
    };
    if cl.is_ascii_uppercase() { !res } else { res }
}

fn classend(pat: &[u8], p: usize) -> Result<usize, String> {
    let mut p = p;
    let c = *pat.get(p).ok_or("malformed pattern")?;
    p += 1;
    match c {
        b'%' => {
            if p >= pat.len() { return Err("malformed pattern (ends with '%')".into()); }
            Ok(p + 1)
        }
        b'[' => {
            if p < pat.len() && pat[p] == b'^' { p += 1; }
            loop {
                if p >= pat.len() { return Err("malformed pattern (missing ']')".into()); }
                let cc = pat[p]; p += 1;
                if cc == b'%' {
                    if p >= pat.len() { return Err("malformed pattern (ends with '%')".into()); }
                    p += 1;
                }
                if p < pat.len() && pat[p] == b']' { break; }
            }
            Ok(p + 1)
        }
        _ => Ok(p),
    }
}

fn match_bracket_class(c: u8, pat: &[u8], open: usize, close_excl: usize) -> bool {
    let mut i = open + 1;
    let end = close_excl - 1;
    let negate = i < end && pat[i] == b'^';
    if negate { i += 1; }
    let mut found = false;
    while i < end {
        if pat[i] == b'%' && i + 1 < end {
            i += 1;
            if match_class(c, pat[i]) { found = true; }
            i += 1;
        } else if i + 2 < end && pat[i + 1] == b'-' {
            if pat[i] <= c && c <= pat[i + 2] { found = true; }
            i += 3;
        } else {
            if pat[i] == c { found = true; }
            i += 1;
        }
    }
    if negate { !found } else { found }
}

fn single_match(subj: &[u8], s: usize, pat: &[u8], p: usize, ep: usize) -> bool {
    if s >= subj.len() { return false; }
    let c = subj[s];
    match pat[p] {
        b'.' => true,
        b'%' => match_class(c, pat[p + 1]),
        b'[' => match_bracket_class(c, pat, p, ep),
        pc => pc == c,
    }
}

struct MatchState<'a> {
    subj: &'a [u8],
    pat: &'a [u8],
    captures: Vec<(usize, isize)>,
    depth: u32,
}

impl<'a> MatchState<'a> {
    fn do_match(&mut self, s: usize, p: usize) -> Result<Option<usize>, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return Err("pattern too complex".into());
        }
        let result = self.do_match_inner(s, p);
        self.depth -= 1;
        result
    }

    fn do_match_inner(&mut self, mut s: usize, mut p: usize) -> Result<Option<usize>, String> {
        loop {
            if p >= self.pat.len() { return Ok(Some(s)); }
            match self.pat[p] {
                b'(' => {
                    return if p + 1 < self.pat.len() && self.pat[p + 1] == b')' {
                        self.start_capture(s, p + 2, CAP_POSITION)
                    } else {
                        self.start_capture(s, p + 1, CAP_UNFINISHED)
                    };
                }
                b')' => return self.end_capture(s, p + 1),
                b'$' if p + 1 == self.pat.len() => {
                    return Ok(if s == self.subj.len() { Some(s) } else { None });
                }
                b'%' if p + 1 < self.pat.len() && self.pat[p + 1] == b'b' => {
                    match self.match_balance(s, p + 2)? {
                        Some(ns) => { s = ns; p += 4; continue; }
                        None => return Ok(None),
                    }
                }
                b'%' if p + 1 < self.pat.len() && self.pat[p + 1] == b'f' => {
                    let set_start = p + 2;
                    if set_start >= self.pat.len() || self.pat[set_start] != b'[' {
                        return Err("missing '[' after '%f' in pattern".into());
                    }
                    let ep = classend(self.pat, set_start)?;
                    let prev = if s == 0 { 0u8 } else { self.subj[s - 1] };
                    let cur = if s < self.subj.len() { self.subj[s] } else { 0u8 };
                    if !match_bracket_class(prev, self.pat, set_start, ep)
                        && match_bracket_class(cur, self.pat, set_start, ep) {
                        p = ep; continue;
                    }
                    return Ok(None);
                }
                b'%' if p + 1 < self.pat.len() && self.pat[p + 1].is_ascii_digit() => {
                    match self.match_capture(s, self.pat[p + 1])? {
                        Some(ns) => { s = ns; p += 2; continue; }
                        None => return Ok(None),
                    }
                }
                _ => {
                    let ep = classend(self.pat, p)?;
                    let m = single_match(self.subj, s, self.pat, p, ep);
                    let next = if ep < self.pat.len() { self.pat[ep] } else { 0 };
                    if !m {
                        if matches!(next, b'*' | b'?' | b'-') { p = ep + 1; continue; }
                        return Ok(None);
                    }
                    match next {
                        b'?' => {
                            if let Some(r) = self.do_match(s + 1, ep + 1)? { return Ok(Some(r)); }
                            p = ep + 1; continue;
                        }
                        b'+' => return self.max_expand(s + 1, p, ep),
                        b'*' => return self.max_expand(s, p, ep),
                        b'-' => return self.min_expand(s, p, ep),
                        _ => { s += 1; p = ep; continue; }
                    }
                }
            }
        }
    }

    fn start_capture(&mut self, s: usize, p: usize, what: isize) -> Result<Option<usize>, String> {
        if self.captures.len() >= MAX_CAPTURES { return Err("too many captures".into()); }
        self.captures.push((s, what));
        let res = self.do_match(s, p);
        if !matches!(res, Ok(Some(_))) { self.captures.pop(); }
        res
    }

    fn end_capture(&mut self, s: usize, p: usize) -> Result<Option<usize>, String> {
        let idx = self.captures.iter().rposition(|&(_, len)| len == CAP_UNFINISHED)
            .ok_or("invalid pattern capture")?;
        self.captures[idx].1 = (s - self.captures[idx].0).cast_signed();
        let res = self.do_match(s, p);
        if !matches!(res, Ok(Some(_))) { self.captures[idx].1 = CAP_UNFINISHED; }
        res
    }

    fn match_balance(&self, s: usize, p: usize) -> Result<Option<usize>, String> {
        if p + 1 >= self.pat.len() { return Err("missing arguments to '%b'".into()); }
        if s >= self.subj.len() || self.subj[s] != self.pat[p] { return Ok(None); }
        let (b, e) = (self.pat[p], self.pat[p + 1]);
        let mut cont = 1i32;
        let mut i = s + 1;
        while i < self.subj.len() {
            if self.subj[i] == e {
                cont -= 1;
                if cont == 0 { return Ok(Some(i + 1)); }
            } else if self.subj[i] == b {
                cont += 1;
            }
            i += 1;
        }
        Ok(None)
    }

    fn match_capture(&self, s: usize, digit: u8) -> Result<Option<usize>, String> {
        let idx = digit.wrapping_sub(b'1') as usize;
        let &(cs, clen) = self.captures.get(idx).ok_or("invalid capture index")?;
        if clen == CAP_UNFINISHED { return Err("unfinished capture".into()); }
        // A position capture has no text to re-match; Lua fails the match.
        if clen == CAP_POSITION { return Ok(None); }
        let clen = clen.cast_unsigned();
        if self.subj.len() >= s + clen && self.subj[cs..cs + clen] == self.subj[s..s + clen] {
            Ok(Some(s + clen))
        } else {
            Ok(None)
        }
    }

    fn max_expand(&mut self, s: usize, p: usize, ep: usize) -> Result<Option<usize>, String> {
        let mut i = 0usize;
        while single_match(self.subj, s + i, self.pat, p, ep) { i += 1; }
        loop {
            if let Some(r) = self.do_match(s + i, ep + 1)? { return Ok(Some(r)); }
            if i == 0 { return Ok(None); }
            i -= 1;
        }
    }

    fn min_expand(&mut self, mut s: usize, p: usize, ep: usize) -> Result<Option<usize>, String> {
        loop {
            if let Some(r) = self.do_match(s, ep + 1)? { return Ok(Some(r)); }
            if single_match(self.subj, s, self.pat, p, ep) { s += 1; } else { return Ok(None); }
        }
    }
}

/// Scans forward from `init` (a byte offset, clamped into range) looking for
/// the first position the pattern matches, honoring a leading '^' as an
/// anchor (only try `init` itself, don't scan further).
pub fn find_from(subj: &[u8], pat: &[u8], init: usize) -> Result<Option<Match>, String> {
    let anchored = pat.first() == Some(&b'^');
    let pat_body = if anchored { &pat[1..] } else { pat };
    let mut s = init.min(subj.len());
    loop {
        let mut ms = MatchState { subj, pat: pat_body, captures: Vec::new(), depth: 0 };
        if let Some(e) = ms.do_match(s, 0)? {
            if ms.captures.iter().any(|&(_, len)| len == CAP_UNFINISHED) {
                return Err("unfinished capture".into());
            }
            let captures = ms.captures.iter().map(|&(cs, clen)| {
                if clen == CAP_POSITION { Capture::Position(cs + 1) }
                else { Capture::Str(cs, cs + clen.max(0).cast_unsigned()) }
            }).collect();
            return Ok(Some(Match { start: s, end: e, captures }));
        }
        if anchored || s >= subj.len() { return Ok(None); }
        s += 1;
    }
}

#[cfg(test)]
mod prop_tests {
    //! Property tests: the matcher never panics on arbitrary patterns, and on
    //! the regular subset of Lua patterns (classes, sets, the four
    //! quantifiers, anchors, captures) it agrees with a backtracking regex
    //! engine, whose leftmost-first semantics are the same as Lua's.
    use super::*;
    use std::fmt::Write as _;
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum Class {
        Lit(u8),
        Any,
        Named(u8),
        Set { neg: bool, parts: Vec<SetPart> },
    }

    #[derive(Debug, Clone)]
    enum SetPart {
        Lit(u8),
        Range(u8, u8),
        Named(u8),
    }

    #[derive(Debug, Clone)]
    enum Elem {
        Single(Class, Option<u8>),
        Capture(Vec<Elem>),
        Position,
    }

    const LITS: &[u8] = b"abcxyz019 \t\n\x0b\x0c\r-.%()[]^$*+?A\x00\x80\xff";

    // Regex set body (without brackets) for each Lua class letter, with the
    // C <ctype.h> definitions Lua uses.
    fn class_body(c: u8) -> &'static str {
        match c.to_ascii_lowercase() {
            b'a' => "A-Za-z",
            b'd' => "0-9",
            b'l' => "a-z",
            b'u' => "A-Z",
            b's' => "\\t\\n\\x0B\\x0C\\r ",
            b'w' => "0-9A-Za-z",
            b'x' => "0-9A-Fa-f",
            b'p' => "!-/:-@\\[-`{-~",
            b'c' => "\\x00-\\x1F\\x7F",
            b'g' => "!-~",
            _ => unreachable!(),
        }
    }

    fn named() -> impl Strategy<Value = u8> {
        prop::sample::select(b"adlsuwxpcgADLSUWXPCG".to_vec())
    }

    fn lit() -> impl Strategy<Value = u8> {
        prop::sample::select(LITS.to_vec())
    }

    fn class() -> impl Strategy<Value = Class> {
        let part = prop_oneof![
            lit().prop_map(SetPart::Lit),
            (prop::sample::select(b"a0x".to_vec()), 0u8..6).prop_map(|(a, d)| SetPart::Range(a, a + d)),
            named().prop_map(SetPart::Named),
        ];
        prop_oneof![
            3 => lit().prop_map(Class::Lit),
            1 => Just(Class::Any),
            2 => named().prop_map(Class::Named),
            2 => (any::<bool>(), prop::collection::vec(part, 1..4))
                .prop_map(|(neg, parts)| Class::Set { neg, parts }),
        ]
    }

    fn elems(depth: u32) -> BoxedStrategy<Vec<Elem>> {
        let single = (class(), prop::option::of(prop::sample::select(b"*+-?".to_vec())))
            .prop_map(|(c, q)| Elem::Single(c, q));
        let elem = if depth == 0 {
            prop_oneof![8 => single, 1 => Just(Elem::Position)].boxed()
        } else {
            prop_oneof![
                8 => single,
                1 => Just(Elem::Position),
                2 => elems(depth - 1).prop_map(Elem::Capture),
            ].boxed()
        };
        prop::collection::vec(elem, 0..5).boxed()
    }

    fn lua_lit(c: u8, out: &mut Vec<u8>) {
        if !c.is_ascii_alphanumeric() && c.is_ascii_punctuation() { out.push(b'%'); }
        out.push(c);
    }

    fn render_class(c: &Class, lua: &mut Vec<u8>, re: &mut String) {
        match c {
            Class::Lit(b) => { lua_lit(*b, lua); let _ = write!(re, "\\x{b:02X}"); }
            Class::Any => { lua.push(b'.'); re.push('.'); }
            Class::Named(n) => {
                lua.extend_from_slice(&[b'%', *n]);
                let neg = if n.is_ascii_uppercase() { "^" } else { "" };
                let _ = write!(re, "[{neg}{}]", class_body(*n));
            }
            Class::Set { neg, parts } => {
                lua.push(b'[');
                re.push('[');
                if *neg { lua.push(b'^'); re.push('^'); }
                for p in parts {
                    match p {
                        SetPart::Lit(b) => { lua_lit(*b, lua); let _ = write!(re, "\\x{b:02X}"); }
                        SetPart::Range(a, b) => {
                            lua.extend_from_slice(&[*a, b'-', *b]);
                            let _ = write!(re, "\\x{a:02X}-\\x{b:02X}");
                        }
                        SetPart::Named(n) => {
                            lua.extend_from_slice(&[b'%', *n]);
                            let neg = if n.is_ascii_uppercase() { "^" } else { "" };
                            let _ = write!(re, "[{neg}{}]", class_body(*n));
                        }
                    }
                }
                lua.push(b']');
                re.push(']');
            }
        }
    }

    fn render(es: &[Elem], lua: &mut Vec<u8>, re: &mut String) {
        for e in es {
            match e {
                Elem::Single(c, q) => {
                    render_class(c, lua, re);
                    if let Some(q) = q {
                        lua.push(*q);
                        if *q == b'-' { re.push_str("*?") } else { re.push(*q as char) }
                    }
                }
                Elem::Capture(inner) => {
                    lua.push(b'(');
                    re.push('(');
                    // `()` alone is a position capture in Lua; keep it a
                    // string capture by never rendering an empty body.
                    if inner.is_empty() {
                        render(&[Elem::Single(Class::Any, Some(b'?'))], lua, re);
                    } else {
                        render(inner, lua, re);
                    }
                    lua.push(b')');
                    re.push(')');
                }
                Elem::Position => { lua.extend_from_slice(b"()"); re.push_str("()"); }
            }
        }
    }

    fn subject() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(lit(), 0..14)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(3000))]

        #[test]
        fn agrees_with_backtracking_regex(es in elems(2), anchor_start: bool, anchor_end: bool,
                                          subj in subject(), init_frac in 0usize..=100) {
            let mut lua = Vec::new();
            let mut re = String::from("(?s-u)");
            if anchor_start { lua.push(b'^'); re.push('^'); }
            render(&es, &mut lua, &mut re);
            if anchor_end { lua.push(b'$'); re.push('$'); }
            let init = subj.len() * init_frac / 100;

            let rx = regex::bytes::Regex::new(&re).unwrap();
            let want = rx.captures(&subj[init..]);
            let got = find_from(&subj, &lua, init)
                .map_err(|e| TestCaseError::fail(format!("{:?}: {e}", String::from_utf8_lossy(&lua))))?;
            let shown = String::from_utf8_lossy(&lua).into_owned();
            match (got, want) {
                (None, None) => {}
                (Some(m), Some(c)) => {
                    let whole = c.get(0).unwrap();
                    prop_assert_eq!((m.start, m.end), (whole.start() + init, whole.end() + init),
                        "pattern {:?} subject {:?}", shown, subj);
                    prop_assert_eq!(m.captures.len(), c.len() - 1);
                    for (i, cap) in m.captures.iter().enumerate() {
                        let g = c.get(i + 1).unwrap();
                        match cap {
                            Capture::Str(s, e) => prop_assert_eq!((*s, *e), (g.start() + init, g.end() + init),
                                "capture {} of {:?} on {:?}", i + 1, shown, subj),
                            Capture::Position(p) => prop_assert_eq!(*p, g.start() + init + 1),
                        }
                    }
                }
                (g, w) => prop_assert!(false, "pattern {:?} on {:?} at {}: got {:?}, regex {:?}",
                    shown, subj, init, g.map(|m| (m.start, m.end)), w.map(|c| c.get(0).unwrap().range())),
            }
        }

        #[test]
        fn literal_patterns_find_the_first_occurrence(needle in subject(), hay in subject(), init_frac in 0usize..=100) {
            let mut pat = Vec::new();
            for &b in &needle { lua_lit(b, &mut pat); }
            let init = hay.len() * init_frac / 100;
            let want = (init..=hay.len()).find(|&i| hay[i..].starts_with(&needle));
            let got = find_from(&hay, &pat, init).unwrap().map(|m| (m.start, m.end));
            prop_assert_eq!(got, want.map(|i| (i, i + needle.len())));
        }

        #[test]
        fn arbitrary_patterns_never_panic(
            pat in prop::collection::vec(prop::sample::select(b"%[]^$().*+-?abfd0129A \x00\xff".to_vec()), 0..24),
            subj in subject(),
            init in 0usize..20,
        ) {
            if let Ok(Some(m)) = find_from(&subj, &pat, init) {
                prop_assert!(m.start <= m.end && m.end <= subj.len());
                for c in &m.captures {
                    match *c {
                        Capture::Str(s, e) => prop_assert!(s <= e && e <= subj.len()),
                        Capture::Position(p) => prop_assert!(p >= 1 && p <= subj.len() + 1),
                    }
                }
            }
        }
    }
}
