//! Shared pieces of the umbra fuzzing harness: a random program generator
//! that renders every program both as umbra and as Lua 5.4 source, and a
//! sandboxed runner.
//!
//! The generator is driven by a [`Rng`]: [`XorShift`] for seeded runs (the
//! differential tester) or [`ByteRng`] over libFuzzer's input, so coverage
//! feedback steers program structure. An exhausted `ByteRng` keeps answering
//! 0, and choice 0 is always the simplest option, so generation terminates.
//!
//! In the common subset ([`Config::lua_subset`]) the two renderings are
//! meant to print identical output (after the normalizing prelude), with
//! these known, intended differences filtered by construction:
//! - error messages differ: every statement runs under `pcall` and a
//!   failure prints only `ERR`;
//! - Lua coerces strings in arithmetic, umbra refuses: the Lua prelude
//!   removes the string metatable's arithmetic metamethods;
//! - NaN prints as `nan`/`-nan`/`-nan(ind)` in Lua (by platform), always
//!   `nan` in umbra: the printer maps every NaN to `nan`;
//! - strings are UTF-8 in umbra, bytes in Lua: generated strings are ASCII;
//! - `pairs` order and `#t` on tables with holes are unspecified: tables
//!   are only summarized order-independently, and `#`/insert/remove are only
//!   used on hole-free lists;
//! - `nil`/`none`, `~=`/`!=`, `--`/`@`, blocks, and `coroutine.yield`/
//!   `yield` are translated by the renderer.

use std::fmt::Write as _;

pub trait Rng {
    /// A choice in `0..n` (n >= 1).
    fn below(&mut self, n: u32) -> u32;

    fn chance(&mut self, percent: u32) -> bool {
        self.below(100) < percent
    }
}

/// Seeded PRNG for reproducible standalone runs.
pub struct XorShift(pub u64);

impl Rng for XorShift {
    fn below(&mut self, n: u32) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        ((x >> 32) % n as u64) as u32
    }
}

/// Choices read from fuzzer input; 0 once exhausted.
pub struct ByteRng<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteRng<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        ByteRng { data, pos: 0 }
    }

    pub fn exhausted(&self) -> bool {
        self.pos >= self.data.len()
    }
}

impl Rng for ByteRng<'_> {
    fn below(&mut self, n: u32) -> u32 {
        if n <= 1 {
            return 0;
        }
        let mut v: u32 = 0;
        let mut span: u32 = 1;
        while span < n {
            let b = self.data.get(self.pos).copied().unwrap_or(0);
            self.pos += 1;
            v = (v << 8) | b as u32;
            span = span.saturating_mul(256);
        }
        v % n
    }
}

#[derive(Clone)]
pub struct Config {
    /// Only constructs whose umbra and Lua renderings must agree.
    pub lua_subset: bool,
    /// Top-level statement budget.
    pub max_stmts: usize,
    /// Number of helper functions.
    pub max_fns: usize,
    /// Route constructs that hit open umbra bugs through prelude helpers
    /// with Lua semantics, so the tester reports new bugs only: float `%`
    /// (MOD), `^` with NaN (POW), `math.type()` without a value (MT),
    /// `string.sub` without a start index (SUB), stores
    /// under a nil key (checked explicitly), and float-step `for` loops
    /// (given a float start). Turn off to re-check those bugs.
    pub avoid_known: bool,
}

impl Config {
    pub fn differential() -> Self {
        Config { lua_subset: true, max_stmts: 40, max_fns: 4, avoid_known: true }
    }

    pub fn crash() -> Self {
        Config { lua_subset: false, max_stmts: 30, max_fns: 4, avoid_known: false }
    }
}

pub struct Program {
    pub umbra: String,
    pub lua: String,
}

/// An expression rendered in both languages.
#[derive(Clone)]
struct E {
    u: String,
    l: String,
}

impl E {
    fn same(s: impl Into<String>) -> E {
        let s = s.into();
        E { u: s.clone(), l: s }
    }

    fn two(u: impl Into<String>, l: impl Into<String>) -> E {
        E { u: u.into(), l: l.into() }
    }

    fn map(&self, f: impl Fn(&str) -> String) -> E {
        E { u: f(&self.u), l: f(&self.l) }
    }
}

fn bin(a: &E, op: &str, b: &E) -> E {
    E::two(format!("({} {op} {})", a.u, b.u), format!("({} {op} {})", a.l, b.l))
}

fn call(f: &str, args: &[E]) -> E {
    let us: Vec<&str> = args.iter().map(|a| a.u.as_str()).collect();
    let ls: Vec<&str> = args.iter().map(|a| a.l.as_str()).collect();
    E::two(format!("{f}({})", us.join(", ")), format!("{f}({})", ls.join(", ")))
}

const LUA_PRELUDE: &str = r##"do
  local smt = getmetatable("")
  for _, k in ipairs({"__add", "__sub", "__mul", "__div", "__mod", "__pow", "__unm", "__idiv"}) do smt[k] = nil end
end
local function fmt(v)
  local ty = type(v)
  if ty == "number" then
    if v ~= v then return "nan" end
    return tostring(v)
  elseif ty == "string" then return "'" .. v .. "'"
  elseif ty == "boolean" or ty == "nil" then return tostring(v)
  else return "obj" end
end
local function show(ok, ...)
  if not ok then print("ERR") return end
  local parts = {}
  for i = 1, select("#", ...) do parts[i] = fmt((select(i, ...))) end
  print("=" .. table.concat(parts, " "))
end
local function S(f) if not pcall(f) then print("ERR") end end
local function T(f)
  local ok, v = pcall(f)
  if not ok then print("ERR") return false end
  return v
end
local function tsum(t)
  local n, isum, nf, ns = 0, 0, 0, 0
  for _, v in pairs(t) do
    n = n + 1
    if math.type(v) == "integer" then isum = isum + v
    elseif type(v) == "number" then nf = nf + 1
    elseif type(v) == "string" then ns = ns + #v end
  end
  return n, isum, nf, ns
end
local V = {}
V.__index = V
local function vx(a) if type(a) == "table" then return a.x end return a end
local function newV(x) return setmetatable({x = x}, V) end
V.__add = function(a, b) return newV(vx(a) + vx(b)) end
V.__eq = function(a, b) return a.x == b.x end
V.__lt = function(a, b) return a.x < b.x end
V.__le = function(a, b) return a.x <= b.x end
V.__len = function(a) return a.x end
V.__call = function(self, y) return self.x * 2 + y end
V.__concat = function(a, b) return "V" .. tostring(vx(a)) .. tostring(vx(b)) end
function V.get(self) return self.x end
local function MOD(a, b)
  if math.type(a) == "integer" and math.type(b) == "integer" then return a % b end
  a, b = a + 0.0, b + 0.0
  local m = math.fmod(a, b)
  if m > 0 then if b < 0 then m = m + b end elseif m < 0 and b ~= m then m = m + b end
  return m
end
local function POW(a, b)
  if type(a) == "number" and type(b) == "number" and (b == 0 or a == 1) then return 1.0 end
  return a ^ b
end
local function MT(x) return math.type(x) end
local function TS(x) if x ~= x then return "nan" end return tostring(x) end
local function NN(x) if x ~= x then return 0 end return x end
local function SUB(s, i, j) if i == nil then error("nil index") end return string.sub(s, i, j) end
"##;

const UMBRA_PRELUDE: &str = r##"fn fmt(v) {
  let ty = type(v)
  if ty == "number" {
    if v != v { return "nan" }
    return tostring(v)
  } else if ty == "string" { return "'" .. v .. "'"
  } else if ty == "boolean" or ty == "nil" { return tostring(v)
  } else { return "obj" }
}
fn show(ok, ...) {
  if not ok { print("ERR") return }
  let parts = {}
  for i = 1, select("#", ...) { parts[i] = fmt(select(i, ...)) }
  print("=" .. table.concat(parts, " "))
}
fn S(f) { if not pcall(f) { print("ERR") } }
fn T(f) {
  let ok, v = pcall(f)
  if not ok { print("ERR") return false }
  return v
}
fn tsum(t) {
  var n, isum, nf, ns = 0, 0, 0, 0
  for _, v in pairs(t) {
    n = n + 1
    if math.type(v) == "integer" { isum = isum + v
    } else if type(v) == "number" { nf = nf + 1
    } else if type(v) == "string" { ns = ns + #v }
  }
  return n, isum, nf, ns
}
let V = {}
V.__index = V
fn vx(a) { if type(a) == "table" { return a.x } return a }
fn newV(x) { return setmetatable({x = x}, V) }
V.__add = fn(a, b) { return newV(vx(a) + vx(b)) }
V.__eq = fn(a, b) { return a.x == b.x }
V.__lt = fn(a, b) { return a.x < b.x }
V.__le = fn(a, b) { return a.x <= b.x }
V.__len = fn(a) { return a.x }
V.__call = fn(self, y) { return self.x * 2 + y }
V.__concat = fn(a, b) { return "V" .. tostring(vx(a)) .. tostring(vx(b)) }
fn V.get(self) { return self.x }
fn MOD(a, b) {
  if math.type(a) == "integer" and math.type(b) == "integer" { return a % b }
  a, b = a + 0.0, b + 0.0
  var m = math.fmod(a, b)
  if m > 0 { if b < 0 { m = m + b } } else if m < 0 and b != m { m = m + b }
  return m
}
fn POW(a, b) {
  if type(a) == "number" and type(b) == "number" and (b == 0 or a == 1) { return 1.0 }
  return a ^ b
}
fn MT(x) { return math.type(x) }
fn TS(x) { if x != x { return "nan" } return tostring(x) }
fn NN(x) { if x != x { return 0 } return x }
fn SUB(s, i, j) { if i == none { error("nil index") } return string.sub(s, i, j) }
"##;

struct G<'r, R: Rng> {
    rng: &'r mut R,
    cfg: Config,
    u: String,
    l: String,
    indent: usize,
    nums: Vec<String>,
    strs: Vec<String>,
    tabs: Vec<String>,
    lists: Vec<String>,
    vobjs: Vec<String>,
    fns: Vec<(String, usize)>,
    cos: Vec<String>,
    loop_depth: usize,
    fresh: usize,
    budget: usize,
}

impl<'r, R: Rng> G<'r, R> {
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.rng.below(xs.len() as u32) as usize]
    }

    fn line(&mut self, u: &str, l: &str) {
        for _ in 0..self.indent {
            self.u.push_str("  ");
            self.l.push_str("  ");
        }
        self.u.push_str(u);
        self.u.push('\n');
        self.l.push_str(l);
        self.l.push('\n');
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.fresh += 1;
        format!("{prefix}{}", self.fresh)
    }

    // ---- literals ----

    fn int_lit(&mut self) -> E {
        let n: i64 = match self.rng.below(10) {
            0..=3 => self.rng.below(21) as i64 - 10,
            4 => *self.pick(&[i64::MAX, i64::MIN, i64::MAX - 1, i64::MIN + 1]),
            5 => *self.pick(&[(1 << 47) - 1, 1 << 47, -(1 << 47), -(1 << 47) - 1, 1 << 53, 1 << 62]),
            6 => self.rng.below(1000) as i64,
            7 => *self.pick(&[64, 63, -64, 255, 256, 65536]),
            _ => self.rng.below(5) as i64 + 1,
        };
        E::same(match n {
            i64::MIN => "math.mininteger".to_string(),
            n if n < 0 => format!("(-{})", -(n as i128)),
            n => n.to_string(),
        })
    }

    fn float_lit(&mut self) -> E {
        let f: f64 = match self.rng.below(8) {
            0..=2 => (self.rng.below(41) as f64 - 20.0) / 4.0,
            3 => *self.pick(&[0.1, 1e15, 1e16, 1e100, 1e-7, 2.5e-310, 9007199254740993.0, 1e308]),
            4 => *self.pick(&[9.2233720368547758e18, -9.2233720368547758e18, 1.8446744073709552e19]),
            5 => return E::same(*self.pick(&["math.huge", "(-math.huge)", "(0/0)", "math.pi", "(-0.0)"])),
            _ => self.rng.below(100) as f64 + 0.5,
        };
        let s = format!("{:?}", f.abs());
        let s = if s.contains(['.', 'e']) { s } else { format!("{s}.0") };
        E::same(if f.is_sign_negative() { format!("(-{s})") } else { s })
    }

    fn str_lit(&mut self) -> E {
        let len = self.rng.below(6);
        let mut s = String::from("\"");
        for _ in 0..len {
            match self.rng.below(12) {
                0 => s.push_str("\\n"),
                1 => s.push_str("\\\""),
                2 => s.push(' '),
                3 => s.push(char::from(b'0' + self.rng.below(10) as u8)),
                4 => s.push(*self.pick(&['%', '.', '-', '(', ')', '[', ']', '*', '+'])),
                _ => s.push(char::from(b'a' + self.rng.below(6) as u8)),
            }
        }
        s.push('"');
        E::same(s)
    }

    // ---- expressions ----

    fn num(&mut self, d: u32) -> E {
        let leaf = d == 0 || self.rng.chance(30);
        if leaf {
            return match self.rng.below(6) {
                0 | 1 => self.int_lit(),
                2 => self.float_lit(),
                _ if !self.nums.is_empty() => {
                    let v = self.pick(&self.nums.clone()).clone();
                    E::same(v)
                }
                _ => self.int_lit(),
            };
        }
        let d = d - 1;
        match self.rng.below(18) {
            0..=5 => {
                let op = *self.pick(&["+", "-", "*", "/", "//", "%", "^", "+", "-", "*"]);
                let (a, b) = (self.num(d), self.num(d));
                match op {
                    "%" if self.cfg.avoid_known => call("MOD", &[a, b]),
                    "^" if self.cfg.avoid_known => call("POW", &[a, b]),
                    _ => bin(&a, op, &b),
                }
            }
            6 | 7 => {
                let op = *self.pick(&["&", "|", "~", "<<", ">>"]);
                let (a, b) = (self.num(d), self.num(d));
                bin(&a, op, &b)
            }
            8 => self.num(d).map(|x| format!("(-{x})")),
            9 => self.num(d).map(|x| format!("(~{x})")),
            10 => {
                let f = *self.pick(&["math.floor", "math.ceil", "math.abs", "math.tointeger", "math.sqrt", "math.exp", "math.log"]);
                call(f, &[self.num(d)])
            }
            11 => {
                let f = *self.pick(&["math.max", "math.min", "math.fmod", "math.ult"]);
                let (a, b) = (self.num(d), self.num(d));
                if self.cfg.avoid_known && f.ends_with("ax") || self.cfg.avoid_known && f.ends_with("in") {
                    // umbra coerces strings here; Lua compares them with `<`.
                    call(f, &[a.map(|x| format!("({x} + 0)")), b.map(|x| format!("({x} + 0)"))])
                } else {
                    call(f, &[a, b])
                }
            }
            12 => {
                let s = self.str(d);
                if self.rng.chance(50) { s.map(|x| format!("#{x}")) } else { call("tonumber", &[s]) }
            }
            13 if !self.fns.is_empty() => self.fn_call(d),
            14 => {
                let s = self.str(d);
                let i = self.num(d);
                call("string.byte", &[s, i])
            }
            15 if !self.lists.is_empty() => {
                let l = self.pick(&self.lists.clone()).clone();
                E::same(format!("#{l}"))
            }
            16 if !self.vobjs.is_empty() => {
                let v = self.pick(&self.vobjs.clone()).clone();
                match self.rng.below(4) {
                    0 => E::same(format!("{v}:get()")),
                    1 => E::same(format!("#{v}")),
                    2 => self.num(d).map(|x| format!("{v}({x})")),
                    _ => self.num(d).map(|x| format!("({v} + {x}).x")),
                }
            }
            17 if !self.cfg.lua_subset => {
                let (c, a, b) = (self.cond(d), self.num(d), self.num(d));
                E::two(format!("({} ? {} : {})", c.u, a.u, b.u), "nil")
            }
            _ => {
                let (a, b) = (self.num(d), self.num(d));
                bin(&a, "+", &b)
            }
        }
    }

    // Lua spells NaN by platform ("-nan(ind)" on MSVC) wherever a number
    // becomes text; in the common subset, text conversions go through TS.
    fn ts(&self, e: E) -> E {
        if self.cfg.lua_subset { call("TS", &[e]) } else { e }
    }

    fn fn_call(&mut self, d: u32) -> E {
        let (f, arity) = self.pick(&self.fns.clone()).clone();
        let args: Vec<E> = (0..arity).map(|_| self.any(d)).collect();
        call(&f, &args)
    }

    fn str(&mut self, d: u32) -> E {
        if d == 0 || self.rng.chance(35) {
            return if !self.strs.is_empty() && self.rng.chance(50) {
                E::same(self.pick(&self.strs.clone()).clone())
            } else {
                self.str_lit()
            };
        }
        let d = d - 1;
        match self.rng.below(12) {
            0 | 1 => {
                let a = self.str(d);
                let b = if self.rng.chance(50) { self.str(d) } else { let n = self.num(d); self.ts(n) };
                bin(&a, "..", &b)
            }
            2 => {
                let n = self.num(d);
                if self.cfg.lua_subset { call("TS", &[n]) } else { call("tostring", &[n]) }
            }
            3 => {
                let s = self.str(d);
                let n = E::same(self.rng.below(4).to_string());
                call("string.rep", &[s, n])
            }
            4 => {
                let (s, i, j) = (self.str(d), self.num(d), self.num(d));
                call(if self.cfg.avoid_known { "SUB" } else { "string.sub" }, &[s, i, j])
            }
            5 => {
                let f = *self.pick(&["string.upper", "string.lower", "string.reverse"]);
                call(f, &[self.str(d)])
            }
            6 => {
                let f = *self.pick(&["\"%d\"", "\"%5.2f\"", "\"%x\"", "\"%g\"", "\"%s|%s\"", "\"%-5d|\"", "\"%.3f\"", "\"%i\"", "\"%o\"", "\"%e\""]);
                let args = if f.contains("%s|%s") {
                    let (a, b) = (self.any(d), self.any(d));
                    vec![self.ts(a), self.ts(b)]
                } else {
                    let n = self.num(d);
                    vec![if self.cfg.lua_subset { call("NN", &[n]) } else { n }]
                };
                let mut all = vec![E::same(f)];
                all.extend(args);
                call("string.format", &all)
            }
            7 => {
                let pat = *self.pick(&["\"%a+\"", "\"%d\"", "\"(%a)(%d*)\"", "\"[abc]+\"", "\"^a\"", "\".-\"", "\"%s\"", "\"(.)%1\"", "\"[^%a]\"", "\"%f[%a]%a\"", "\"%bab\""]);
                let s = self.str(d);
                if self.rng.chance(50) {
                    let s2 = self.str_lit();
                    call("select", &[E::same("1"), call("string.gsub", &[s, E::same(pat), s2])])
                } else {
                    call("tostring", &[call("string.match", &[s, E::same(pat)])])
                }
            }
            8 => {
                let n = E::same((65 + self.rng.below(26)).to_string());
                call("string.char", &[n])
            }
            9 if !self.lists.is_empty() => {
                let l = self.pick(&self.lists.clone()).clone();
                E::same(format!("table.concat({l}, \",\")"))
            }
            10 if !self.cfg.lua_subset => {
                let e = self.any(d);
                E::two(format!("\"<${{{}}}>\"", e.u), "nil")
            }
            _ => {
                let s = self.str(d);
                s.map(|x| format!("({x}):upper()"))
            }
        }
    }

    fn cond(&mut self, d: u32) -> E {
        if d == 0 || self.rng.chance(20) {
            return E::same(*self.pick(&["true", "false"]));
        }
        let d = d - 1;
        match self.rng.below(8) {
            0..=2 => {
                let ops = ["<", "<=", ">", ">=", "==", "!="];
                let i = self.rng.below(6) as usize;
                let (a, b) = (self.num(d), self.num(d));
                let lop = if ops[i] == "!=" { "~=" } else { ops[i] };
                E::two(format!("({} {} {})", a.u, ops[i], b.u), format!("({} {lop} {})", a.l, b.l))
            }
            3 => {
                let op = *self.pick(&["<", "==", "<="]);
                let (a, b) = (self.str(d), self.str(d));
                bin(&a, op, &b)
            }
            4 => self.cond(d).map(|x| format!("(not {x})")),
            5 => {
                let op = *self.pick(&["and", "or"]);
                let (a, b) = (self.cond(d), self.cond(d));
                bin(&a, op, &b)
            }
            6 => {
                let x = self.num(d);
                let mt = if self.cfg.avoid_known { "MT" } else { "math.type" };
                E::two(format!("({mt}({}) == \"integer\")", x.u), format!("({mt}({}) == \"integer\")", x.l))
            }
            _ if self.vobjs.len() >= 2 => {
                let op = *self.pick(&["<", "==", "<="]);
                let a = self.pick(&self.vobjs.clone()).clone();
                let b = self.pick(&self.vobjs.clone()).clone();
                E::same(format!("({a} {op} {b})"))
            }
            _ => self.cond(d),
        }
    }

    fn any(&mut self, d: u32) -> E {
        match self.rng.below(10) {
            0..=3 => self.num(d),
            4 | 5 => self.str(d),
            6 => self.cond(d),
            7 => E::two("none", "nil"),
            8 if !self.tabs.is_empty() => {
                let t = self.pick(&self.tabs.clone()).clone();
                let k = self.key(d);
                E::two(format!("{t}[{}]", k.u), format!("{t}[{}]", k.l))
            }
            _ => self.num(d),
        }
    }

    fn key(&mut self, d: u32) -> E {
        match self.rng.below(5) {
            0 | 1 => E::same((self.rng.below(8) + 1).to_string()),
            2 => E::same(*self.pick(&["\"a\"", "\"b\"", "\"x\"", "1.5", "2.0", "(-1)", "0"])),
            3 => self.str(d.min(1)),
            _ => self.num(d.min(2)),
        }
    }

    // ---- statements ----

    /// A leaf statement wrapped so an error prints ERR and execution goes on.
    fn guarded(&mut self, u: String, l: String) {
        self.line(&format!("S(fn() {{ {u} }})"), &format!("S(function() {l} end)"));
    }

    fn show(&mut self, es: &[E]) {
        let us: Vec<&str> = es.iter().map(|e| e.u.as_str()).collect();
        let ls: Vec<&str> = es.iter().map(|e| e.l.as_str()).collect();
        self.line(
            &format!("show(pcall(fn() {{ return {} }}))", us.join(", ")),
            &format!("show(pcall(function() return {} end))", ls.join(", ")),
        );
    }

    fn stmt(&mut self, depth: u32) {
        if self.budget == 0 {
            return;
        }
        self.budget -= 1;
        let d = 3;
        match self.rng.below(22) {
            20 | 21 => self.idiom(),
            0..=3 => {
                let n = self.rng.below(3) as usize + 1;
                let es: Vec<E> = (0..n).map(|_| self.any(d)).collect();
                self.show(&es);
            }
            4 | 5 if !self.nums.is_empty() => {
                let v = self.pick(&self.nums.clone()).clone();
                let e = self.num(d);
                self.guarded(format!("{v} = {}", e.u), format!("{v} = {}", e.l));
            }
            6 if !self.strs.is_empty() => {
                let v = self.pick(&self.strs.clone()).clone();
                // Capped, or repeated doubling in loops grows strings without bound.
                let e = self.str(d).map(|x| format!("string.sub({x}, 1, 40)"));
                self.guarded(format!("{v} = {}", e.u), format!("{v} = {}", e.l));
            }
            7 | 8 if !self.tabs.is_empty() => {
                let t = self.pick(&self.tabs.clone()).clone();
                let k = self.key(2);
                let v = if self.rng.chance(15) { E::two("none", "nil") } else { self.any(2) };
                // Key, then value: Lua leaves assignment evaluation order
                // unspecified, and the operands may have side effects.
                let (nu, nl) = if self.cfg.avoid_known {
                    (" if k == none { error(\"nil key\") }", " if k == nil then error(\"nil key\") end")
                } else {
                    ("", "")
                };
                self.guarded(
                    format!("let k = {}{nu} let v = {} {t}[k] = v", k.u, v.u),
                    format!("local k = {}{nl} local v = {} {t}[k] = v", k.l, v.l),
                );
                if self.rng.chance(30) {
                    self.show(&[E::same(format!("tsum({t})"))]);
                }
            }
            9 if !self.lists.is_empty() => {
                let l = self.pick(&self.lists.clone()).clone();
                match self.rng.below(4) {
                    0 | 1 => {
                        let e = self.int_lit();
                        self.guarded(format!("table.insert({l}, {})", e.u), format!("table.insert({l}, {})", e.l));
                    }
                    2 => self.show(&[E::same(format!("table.remove({l})"))]),
                    _ => {
                        self.guarded(format!("table.sort({l})"), format!("table.sort({l})"));
                        self.show(&[E::same(format!("table.concat({l}, \" \")"))]);
                    }
                }
            }
            10 | 11 if depth < 3 => {
                let c = self.cond(2);
                self.line(&format!("if T(fn() {{ return {} }}) {{", c.u), &format!("if T(function() return {} end) then", c.l));
                self.block(depth + 1, 3);
                if self.rng.chance(50) {
                    self.line("} else {", "else");
                    self.block(depth + 1, 3);
                }
                self.line("}", "end");
            }
            12 | 13 if depth < 3 => {
                let v = self.fresh("i");
                let a = self.rng.below(5) as i64 - 2;
                let b = a + self.rng.below(6) as i64;
                let step = if self.rng.chance(20) { ", 2".to_string() } else if self.rng.chance(10) { ", 0.5".to_string() } else { String::new() };
                let (s1, s2) = if self.rng.chance(15) { (b, a) } else { (a, b) };
                let step = if s1 > s2 && step.is_empty() { ", -1".to_string() } else { step };
                let s1 = if step == ", 0.5" && self.cfg.avoid_known { format!("{s1}.0") } else { s1.to_string() };
                self.line(&format!("for {v} = {s1}, {s2}{step} {{"), &format!("for {v} = {s1}, {s2}{step} do"));
                self.nums.push(v);
                self.loop_depth += 1;
                self.block(depth + 1, 3);
                self.loop_depth -= 1;
                self.nums.pop();
                self.line("}", "end");
            }
            14 if depth < 3 => {
                let c = self.fresh("c");
                let n = self.rng.below(5) + 1;
                let cond = self.cond(1);
                self.line(&format!("var {c} = 0"), &format!("local {c} = 0"));
                self.line(
                    &format!("while {c} < {n} and T(fn() {{ return {} }}) {{", cond.u),
                    &format!("while {c} < {n} and T(function() return {} end) do", cond.l),
                );
                self.indent += 1;
                self.line(&format!("{c} = {c} + 1"), &format!("{c} = {c} + 1"));
                self.indent -= 1;
                self.loop_depth += 1;
                self.block(depth + 1, 3);
                self.loop_depth -= 1;
                self.line("}", "end");
            }
            15 if self.loop_depth > 0 => {
                let c = self.cond(1);
                if !self.cfg.lua_subset && self.rng.chance(30) {
                    self.line(&format!("if T(fn() {{ return {} }}) {{ continue }}", c.u), "");
                } else {
                    self.line(&format!("if T(fn() {{ return {} }}) {{ break }}", c.u), &format!("if T(function() return {} end) then break end", c.l));
                }
            }
            16 if !self.cos.is_empty() => {
                let co = self.pick(&self.cos.clone()).clone();
                let e = self.num(1);
                self.show(&[E::two(format!("{co}({})", e.u), format!("{co}({})", e.l))]);
            }
            17 if self.nums.len() >= 2 => {
                let a = self.nums[0].clone();
                let b = self.nums[1].clone();
                self.guarded(format!("{a}, {b} = {b}, {a}"), format!("{a}, {b} = {b}, {a}"));
            }
            18 if !self.cfg.lua_subset => self.umbra_only_stmt(),
            _ => {
                let e = self.any(d);
                self.show(&[e]);
            }
        }
    }

    // Fixed shapes with holes for generated operands: loop-edge bounds,
    // per-iteration closures, varargs, goto, __index/__newindex, pack.
    fn idiom(&mut self) {
        let (a, b) = (self.num(1), self.num(1));
        let s = self.str(1);
        let (u, l) = match self.rng.below(10) {
            0 => {
                let lo = *self.pick(&["math.maxinteger - 2", "math.mininteger", "-1", "math.maxinteger"]);
                // Infinite limits with an integer counter hit an open bug.
                let his: &[&str] = if self.cfg.avoid_known { &["math.maxinteger", "math.mininteger + 2", "3.5", "1e300"] } else { &["math.maxinteger", "math.mininteger + 2", "3.5", "-math.huge", "math.huge"] };
                let hi = *self.pick(his);
                let st = *self.pick(&["1", "-1", "2", "math.maxinteger", "math.mininteger"]);
                (
                    format!("S(fn() {{ var n = 0 for i = {lo}, {hi}, {st} {{ n = n + 1 if n > 5 {{ break }} show(true, i) }} show(true, n) }})"),
                    format!("S(function() local n = 0 for i = {lo}, {hi}, {st} do n = n + 1 if n > 5 then break end show(true, i) end show(true, n) end)"),
                )
            }
            1 => (
                "S(fn() { let fs = {} for i = 1, 3 { var j = i * 2 fs[i] = fn() { j = j + 1 return i + j } } show(true, fs[1](), fs[1](), fs[3]()) })".into(),
                "S(function() local fs = {} for i = 1, 3 do local j = i * 2 fs[i] = function() j = j + 1 return i + j end end show(true, fs[1](), fs[1](), fs[3]()) end)".into(),
            ),
            2 => (
                format!("show(pcall(fn(...) {{ let t = table.pack(...) return t.n, select(\"#\", ...), select(-1, ...), table.unpack(t, 1, t.n) }}, {}, none, {}))", a.u, b.u),
                format!("show(pcall(function(...) local t = table.pack(...) return t.n, select(\"#\", ...), select(-1, ...), table.unpack(t, 1, t.n) end, {}, nil, {}))", a.l, b.l),
            ),
            3 => (
                format!("S(fn() {{ var acc = 0 for i = 1, 4 {{ if i == 2 {{ goto cont }} acc = acc * 10 + i ::cont:: }} show(true, acc, {}) }})", a.u),
                format!("S(function() local acc = 0 for i = 1, 4 do if i == 2 then goto cont end acc = acc * 10 + i ::cont:: end show(true, acc, {}) end)", a.l),
            ),
            4 => (
                format!("S(fn() {{ let log = {{}} let p = setmetatable({{}}, {{__index = fn(t, k) {{ return k }}, __newindex = fn(t, k, v) {{ rawset(t, k, v * 2) }}}}) p.x = {} show(true, p.x, p.y, rawget(p, \"y\")) }})", a.u),
                format!("S(function() local log = {{}} local p = setmetatable({{}}, {{__index = function(t, k) return k end, __newindex = function(t, k, v) rawset(t, k, v * 2) end}}) p.x = {} show(true, p.x, p.y, rawget(p, \"y\")) end)", a.l),
            ),
            5 => (
                format!("show(pcall(string.find, {}, \"a\", {}, true))", s.u, if self.cfg.avoid_known { format!("({} or 1)", b.u) } else { b.u.clone() }),
                format!("show(pcall(string.find, {}, \"a\", {}, true))", s.l, if self.cfg.avoid_known { format!("({} or 1)", b.l) } else { b.l.clone() }),
            ),
            6 => (
                format!("S(fn() {{ let co = coroutine.create(fn(x) {{ let y = yield(x + 1) error(y) }}) show(coroutine.resume(co, {})) show(coroutine.status(co)) show(coroutine.resume(co, \"e\")) show(true, coroutine.status(co)) }})", a.u),
                format!("S(function() local co = coroutine.create(function(x) local y = coroutine.yield(x + 1) error(y) end) show(coroutine.resume(co, {})) show(coroutine.status(co)) show(coroutine.resume(co, \"e\")) show(true, coroutine.status(co)) end)", a.l),
            ),
            7 => (
                format!("S(fn() {{ let t = {{}} for i = 1, 5 {{ t[#t + 1] = {} * i }} table.remove(t, 2) table.insert(t, 1, 0) show(true, #t, table.concat(t, \",\")) }})", a.u),
                format!("S(function() local t = {{}} for i = 1, 5 do t[#t + 1] = {} * i end table.remove(t, 2) table.insert(t, 1, 0) show(true, #t, table.concat(t, \",\")) end)", a.l),
            ),
            8 => (
                format!("show(pcall(fn() {{ let t = {{5, 2, 8, 1}} table.sort(t, fn(x, y) {{ return x > y }}) return t[1], t[4], {} == {}, {} < {} }}))", a.u, b.u, a.u, b.u),
                format!("show(pcall(function() local t = {{5, 2, 8, 1}} table.sort(t, function(x, y) return x > y end) return t[1], t[4], {} == {}, {} < {} end))", a.l, b.l, a.l, b.l),
            ),
            _ => (
                format!("show(pcall(fn() {{ return string.format(\"%5.1f|%d|%s\", NN({}), 7, TS({})), math.tointeger({}) }}))", a.u, b.u, a.u),
                format!("show(pcall(function() return string.format(\"%5.1f|%d|%s\", NN({}), 7, TS({})), math.tointeger({}) end))", a.l, b.l, a.l),
            ),
        };
        self.line(&u, &l);
    }

    // Constructs with no Lua counterpart, for the crash fuzzer only.
    fn umbra_only_stmt(&mut self) {
        let v = self.nums.first().cloned().unwrap_or_else(|| "v0".into());
        let line = match self.rng.below(10) {
            0 => format!("S(fn() {{ {v} += {} }})", self.num(2).u),
            1 => format!("S(fn() {{ {v}++ }})"),
            2 => {
                let e = self.num(1).u;
                format!("S(fn() {{ switch {e} {{ case 1 {{ print(1) }} case 2.0 {{ print(2) }} default {{ print(0) }} }} }})")
            }
            3 => format!("S(fn() {{ let f = |x| x * {} print(f(3)) }})", self.num(1).u),
            4 => format!("S(fn() {{ let b = string.pack(\"<i4d s1\", {}, 1.5, \"ab\") print(string.unpack(\"<i4d s1\", b)) }})", self.num(1).u),
            5 => format!("S(fn() {{ let c <close> = {{ close = fn(self, e) {{ print(\"closed\", e) }} }} error({}) }})", self.any(1).u),
            6 => "S(fn() { fn r(n) { return n <= 0 ? 0 : 1 + r(n - 1) } print(r(100000)) })".into(),
            7 => format!("S(fn() {{ let b = bytes.new({}) b[1] = 65 print(#b, bytes.tostring(b)) }})", self.rng.below(5)),
            8 => format!("S(fn() {{ print(string.format(\"%q\", {})) }})", self.any(1).u),
            _ => "S(fn() { var t = {} setmetatable(t, {__index = t}) print(t.x) })".into(),
        };
        self.line(&line, "");
    }

    fn block(&mut self, depth: u32, max: u32) {
        self.indent += 1;
        let n = self.rng.below(max) + 1;
        for _ in 0..n {
            self.stmt(depth);
        }
        self.indent -= 1;
    }

    fn program(mut self) -> Program {
        self.u.push_str(UMBRA_PRELUDE);
        self.l.push_str(LUA_PRELUDE);
        // Variables.
        for i in 0..3 {
            let name = format!("v{i}");
            let e = if self.rng.chance(70) { self.int_lit() } else { self.float_lit() };
            self.line(&format!("var {name} = {}", e.u), &format!("local {name} = {}", e.l));
            self.nums.push(name);
        }
        for i in 0..2 {
            let name = format!("s{i}");
            let e = self.str_lit();
            self.line(&format!("var {name} = {}", e.u), &format!("local {name} = {}", e.l));
            self.strs.push(name);
        }
        for i in 0..2 {
            let name = format!("t{i}");
            self.line(&format!("var {name} = {{1, 2, x = \"q\"}}"), &format!("local {name} = {{1, 2, x = \"q\"}}"));
            self.tabs.push(name);
        }
        self.line("var l0 = {3, 1, 2}", "local l0 = {3, 1, 2}");
        self.lists.push("l0".into());
        for i in 0..2 {
            let name = format!("o{i}");
            let e = self.int_lit();
            self.line(&format!("var {name} = newV({})", e.u), &format!("local {name} = newV({})", e.l));
            self.vobjs.push(name);
        }
        // A coroutine.
        self.line(
            "var co0 = coroutine.wrap(fn(a) { var s = a for i = 1, 3 { s = s + yield(s) } return s * 10 })",
            "local co0 = coroutine.wrap(function(a) local s = a for i = 1, 3 do s = s + coroutine.yield(s) end return s * 10 end)",
        );
        self.cos.push("co0".into());
        // Functions: each sees the variables and the functions before it.
        let nfns = self.rng.below(self.cfg.max_fns as u32 + 1) as usize;
        for i in 0..nfns {
            let name = format!("f{i}");
            let arity = self.rng.below(3) as usize;
            let params: Vec<String> = (0..arity).map(|j| format!("p{i}_{j}")).collect();
            let plist = params.join(", ");
            let vararg = self.rng.chance(20);
            let (pu, pl) = if vararg {
                let sep = if plist.is_empty() { "" } else { ", " };
                (format!("{plist}{sep}..."), format!("{plist}{sep}..."))
            } else {
                (plist.clone(), plist.clone())
            };
            self.line(&format!("fn {name}({pu}) {{"), &format!("function {name}({pl})"));
            let saved = self.nums.len();
            // Parameters may hold anything; treat them as numbers, which
            // makes ill-typed arithmetic (an ERR in both) reachable.
            self.nums.extend(params.iter().cloned());
            let saved_budget = self.budget;
            self.budget = 4;
            self.block(1, 3);
            self.budget = saved_budget;
            let mut ret = vec![self.any(2)];
            if vararg {
                ret.push(E::same("select(\"#\", ...)"));
            }
            let ru: Vec<&str> = ret.iter().map(|e| e.u.as_str()).collect();
            let rl: Vec<&str> = ret.iter().map(|e| e.l.as_str()).collect();
            self.indent += 1;
            self.line(&format!("return {}", ru.join(", ")), &format!("return {}", rl.join(", ")));
            self.indent -= 1;
            self.nums.truncate(saved);
            self.line("}", "end");
            self.fns.push((name, arity));
        }
        while self.budget > 0 {
            self.stmt(0);
        }
        for t in self.tabs.clone() {
            self.line(&format!("show(pcall(tsum, {t}))"), &format!("show(pcall(tsum, {t}))"));
        }
        let vars: Vec<String> = self.nums.iter().chain(&self.strs).cloned().collect();
        let _ = write!(self.u, "show(true, {})\n", vars.join(", "));
        let _ = write!(self.l, "show(true, {})\n", vars.join(", "));
        Program { umbra: self.u, lua: self.l }
    }
}

pub fn generate(rng: &mut impl Rng, cfg: &Config) -> Program {
    let g = G {
        rng,
        cfg: cfg.clone(),
        u: String::new(),
        l: String::new(),
        indent: 0,
        nums: Vec::new(),
        strs: Vec::new(),
        tabs: Vec::new(),
        lists: Vec::new(),
        vobjs: Vec::new(),
        fns: Vec::new(),
        cos: Vec::new(),
        loop_depth: 0,
        fresh: 0,
        budget: cfg.max_stmts,
    };
    g.program()
}

/// Outcome of running a script in a sandboxed VM.
pub struct RunResult {
    pub output: Vec<String>,
    pub error: Option<String>,
}

/// Parses, compiles and runs `src` in a fresh VM with a step budget and an
/// object cap, and with `io`/`require`/`load` removed (generated programs
/// must not touch the file system). Panics if the VM reports an internal
/// error (a caught Rust panic), which is always a bug.
pub fn run_sandboxed(src: &str, steps: u64, max_objects: usize) -> RunResult {
    use std::cell::RefCell;
    use std::rc::Rc;
    let out = Rc::new(RefCell::new(Vec::new()));
    let sink = out.clone();
    let mut vm = umbra::vm::Vm::new_with_print(move |l| {
        let mut o = sink.borrow_mut();
        if o.len() < 10_000 {
            o.push(l);
        }
    });
    umbra::run_with_vm("io = none\nrequire = none\nload = none\nos.getenv = none", &mut vm).unwrap();
    vm.set_step_limit(steps);
    vm.set_max_objects(max_objects);
    let error = umbra::run_with_vm(src, &mut vm).err();
    if let Some(e) = &error {
        assert!(!e.contains("internal error"), "VM internal error: {e}\n--- script ---\n{src}");
    }
    assert!(!vm.poisoned, "VM poisoned without reporting it\n--- script ---\n{src}");
    vm.gc_collect();
    drop(vm);
    let output = out.borrow().clone();
    RunResult { output, error }
}

/// Panic sites of open, already-reported bugs (see tests/prop_regressions.rs):
/// the hook lets these unwind to [`guard`] so fuzzing can go on past them.
/// Remove an entry once its bug is fixed.
pub const KNOWN_PANICS: &[&str] = &[
    // lex_error_inside_table_in_ternary_branch_does_not_panic
    "parser.rs:613:",
];

/// Runs a fuzz case, swallowing only the panics listed in [`KNOWN_PANICS`]
/// (every other panic aborts in the hook before unwinding gets here).
pub fn guard(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

/// Panic hook for the fuzz targets: every panic aborts (so libFuzzer records
/// the input), even one the VM would catch and turn into an "internal
/// error", except the one panic the VM raises on purpose: `table.sort`
/// catches std's "comparison does not implement a total order" panic to
/// report Lua's "invalid order function" error.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = info.to_string();
        if msg.contains("total order") || KNOWN_PANICS.iter().any(|k| msg.contains(k)) {
            return;
        }
        eprintln!("{info}");
        eprintln!("{}", std::backtrace::Backtrace::force_capture());
        // The C runtime's abort raises SIGABRT, which libFuzzer handles by
        // saving the input; std::process::abort is a __fastfail on Windows
        // and would kill the process before the crash input is written.
        unsafe extern "C" {
            fn abort() -> !;
        }
        unsafe { abort() }
    }));
}
