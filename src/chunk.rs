//! Bytecode: the instruction encoding, opcodes, constants and the `Proto`
//! (compiled function) the compiler emits and the VM runs.

use std::cell::Cell;

// ABC format:  [ op:8 | A:8 | B:8  | C:8  ]
// ABx format:  [ op:8 | A:8 | Bx:16       ]  (Bx unsigned)
// AsBx format: [ op:8 | A:8 | sBx:16      ]  (sBx = raw - BIAS)

pub const BIAS: i32 = 32767;

#[inline(always)] pub fn iop(i: u32)   -> u8    { (i & 0xFF) as u8 }
#[inline(always)] pub fn ia(i: u32)    -> usize { ((i >> 8)  & 0xFF) as usize }
#[inline(always)] pub fn ib(i: u32)    -> usize { ((i >> 16) & 0xFF) as usize }
#[inline(always)] pub fn ic(i: u32)    -> usize { ((i >> 24) & 0xFF) as usize }
#[inline(always)] pub fn ibx(i: u32)   -> usize { ((i >> 16) & 0xFFFF) as usize }
#[inline(always)] pub fn isbx(i: u32)  -> i32   { i32::from((i >> 16) as u16) - BIAS }
#[inline(always)] pub fn ici(i: u32)   -> i64   { i64::from(((i >> 24) as u8).cast_signed()) }

#[inline(always)]
pub fn enc_abc(op: Op, a: u8, b: u8, c: u8) -> u32 {
    op as u32 | (u32::from(a) << 8) | (u32::from(b) << 16) | (u32::from(c) << 24)
}
#[inline(always)]
pub fn enc_abx(op: Op, a: u8, bx: u16) -> u32 {
    op as u32 | (u32::from(a) << 8) | (u32::from(bx) << 16)
}
#[inline(always)]
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "callers range-check sbx + BIAS into 0..=u16::MAX before encoding")]
pub fn enc_asbx(op: Op, a: u8, sbx: i32) -> u32 {
    enc_abx(op, a, (sbx + BIAS) as u16)
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    LoadNil,
    LoadBool,
    LoadInt,
    LoadK,
    Move,

    Add, Sub, Mul, Div, IDiv, Mod, Pow,
    Unm,
    BAnd, BOr, BXor, Shl, Shr,
    BNot,
    Concat,
    Len,
    Not,

    Eq, Lt, Le,

    Test,
    TestSet,

    Jmp,

    NewTable,
    GetTable,
    SetTable,
    SetList,

    GetGlobal,
    SetGlobal,

    Call,
    // Return A B C: B-1 values from R[A] (B=0: up to top). C > 0 closes the
    // newest C to-be-closed marks after the values are final (`return f()`
    // with <close> locals in scope), each as close(v, none).
    Return,

    ForPrep,
    ForLoop,

    TForCall,
    TForLoop,

    Closure,
    Vararg,

    GetUpval,
    SetUpval,

    // Tbc marks register A as to-be-closed (B != 0 when it holds an upvalue
    // box); TbcPop unmarks the most recent mark. The marks let an error
    // unwinding through a frame run close() on the locals it tears down.
    Tbc,
    TbcPop,

    // Immediate forms: C is a signed 8-bit integer literal, not an RK
    // operand. The metamethod fallback still sees the literal as a regular
    // int value, so behavior matches the generic op exactly.
    AddI,
    SubI,

    // Compare-and-jump with an 8-bit immediate: A is the jump sense, B the
    // register, C the literal. GtI/GeI compare imm against R[B] (the
    // operands of the source-level `x > k` / `k < x` are already swapped by
    // the compiler, matching how Gt/Ge reuse Lt/Le).
    LtI,
    LeI,
    GtI,
    GeI,
    EqI,

    // Field access with a constant-string key: C is a raw const index (not
    // RK), skipping the RK tag check on the lookup path.
    GetField,
    SetField,

    // Method-call setup: R[A+1] = R[B]; R[A] = R[B][K[C]] — fuses the
    // receiver move and the method lookup that a `obj:name(...)` call needs.
    #[expect(clippy::enum_variant_names, reason = "Lua's OP_SELF; `Self` is a keyword")]
    SelfOp,

    // Interp A B C: R[A] = tostring(R[B]) .. ... .. tostring(R[C]) — string
    // interpolation; same register layout as Concat.
    Interp,

    // `return f(...)`: reuses the current frame instead of pushing one.
    // Operands match Call; the compiler only emits it when no <close> local
    // is pending and the call is the sole return value.
    TailCall,

    // Heap cells for captured locals (see vm::UpCell):
    // NewCell A: R[A] = cell(R[A]); GetCell A B: R[A] = R[B].v;
    // SetCell A B: R[A].v = R[B]; GetUpvalCell A B: R[A] = U[B].v;
    // SetUpvalCell A B: U[B].v = R[A].
    NewCell,
    GetCell,
    SetCell,
    GetUpvalCell,
    SetUpvalCell,
}

impl Op {
    // The highest opcode; variants are contiguous from 0.
    pub const LAST: Op = Op::SetUpvalCell;

    #[inline(always)]
    pub fn from_u8(b: u8) -> Option<Self> {
        if b <= Op::LAST as u8 {
            // SAFETY: Op is #[repr(u8)] with contiguous variants 0..=Op::LAST, and b <= Op::LAST.
            Some(unsafe { std::mem::transmute::<u8, Op>(b) })
        } else {
            None
        }
    }
}

// A Bytes-tagged null pointer: never a real Value, so it marks a kvals
// entry the VM must resolve itself.
pub const KVAL_UNRESOLVED: u64 = 0x7FF8_0000_0000_0000;

pub const RK_BIT: usize = 0x80;
#[inline(always)] pub fn is_rk(x: usize) -> bool { x & RK_BIT != 0 }
#[inline(always)] pub fn rk_idx(x: usize) -> usize { x & !RK_BIT }

#[derive(Debug, Clone, PartialEq)]
pub enum Const {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(StrConst),
}

// The interned Value is filled in by the first VM that resolves the constant;
// the owner tag keeps a Proto shared across VMs from handing back a pointer
// into another VM's heap. The VM keeps interned constants alive for its whole
// lifetime (Vm::const_strings), so a cached pointer never dangles.
#[derive(Debug)]
pub struct StrConst {
    pub s: String,
    cached: Cell<(usize, u64)>,
}

impl StrConst {
    pub fn new(s: String) -> Self {
        StrConst { s, cached: Cell::new((0, 0)) }
    }

    pub fn cached(&self) -> (usize, u64) { self.cached.get() }
    pub fn set_cached(&self, owner: usize, bits: u64) { self.cached.set((owner, bits)); }
}

impl Clone for StrConst {
    fn clone(&self) -> Self { StrConst::new(self.s.clone()) }
}

impl PartialEq for StrConst {
    fn eq(&self, other: &Self) -> bool { self.s == other.s }
}

#[derive(Debug, Clone)]
pub struct UpvalDesc {
    pub name: String,
    pub in_stack: bool,
    pub idx: u8,
}

// Debug info for naming locals in error messages and tracebacks: the
// register a local occupies and the half-open pc range [start_pc, end_pc)
// over which that register holds it. `boxed` marks locals captured by a
// nested closure — their register holds a 1-element cell, so the value
// itself lives behind a GetTable with key 1.
#[derive(Debug, Clone)]
pub struct LocVar {
    pub name: String,
    pub reg: u8,
    pub start_pc: u32,
    pub end_pc: u32,
}

// Clone deep-copies the function tree (per-VM caches stay keyed by VM id).
#[derive(Debug, Clone)]
pub struct Proto {
    pub code: Vec<u32>,
    pub consts: Vec<Const>,
    pub protos: Vec<Proto>,
    pub upvals: Vec<UpvalDesc>,
    pub max_regs: u8,
    pub params: u8,
    pub is_vararg: bool,
    pub source: Option<String>,
    // Line the function definition starts on; used for the
    // `function <source:line>` fallback name in tracebacks.
    pub line_defined: u32,
    // True for the top-level chunk proto (compile's entry point), so
    // tracebacks can print "in main chunk" instead of a function name.
    pub is_main: bool,
    pub locvars: Vec<LocVar>,
    pub lines: Vec<u32>,
    // Per-const GetGlobal cache, parallel to `consts`: (owner VM, globals
    // generation, cached value bits). Filled lazily by the VM; a globals
    // write bumps the generation and invalidates every entry. Sized to
    // consts.len() at compile time; empty for hand-built protos.
    pub global_cache: Vec<Cell<(usize, u64, u64)>>,
    // Two hash-slot hints per instruction (GetField/SetField/SelfOp inline
    // caches; SelfOp's second is for the metatable's __index table). Sized
    // 2 * code.len() by the compiler; a hint is validated before use.
    pub field_cache: Vec<Cell<u32>>,
    // Value bits per constant, decoded at compile time for the constants
    // that don't depend on the VM (nil, booleans, numbers that fit inline);
    // KVAL_UNRESOLVED for strings and boxed-range integers. Parallel to
    // `consts`; empty for hand-built protos.
    pub kvals: Vec<u64>,
}

impl Proto {
    pub fn new() -> Self {
        Proto {
            code: Vec::new(),
            consts: Vec::new(),
            protos: Vec::new(),
            upvals: Vec::new(),
            max_regs: 2,
            params: 0,
            is_vararg: false,
            source: None,
            line_defined: 0,
            is_main: false,
            locvars: Vec::new(),
            lines: Vec::new(),
            global_cache: Vec::new(),
            field_cache: Vec::new(),
            kvals: Vec::new(),
        }
    }

    pub fn emit(&mut self, instr: u32, line: u32) -> usize {
        let idx = self.code.len();
        self.code.push(instr);
        self.lines.push(line);
        idx
    }

    pub fn emit_jump(&mut self, line: u32) -> usize {
        self.emit(enc_asbx(Op::Jmp, 0, 0), line)
    }
    pub fn add_string(&mut self, s: &str) -> usize {
        self.add_const(Const::Str(StrConst::new(s.to_owned())))
    }
    // callers must turn that into a compile error rather than emit a
    // truncated offset that would jump somewhere arbitrary.
    #[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, reason = "the offset is range-checked right after the conversion; code length is far below i32::MAX")]
    pub fn patch_jump(&mut self, idx: usize, target: usize) -> bool {
        let offset = target as i32 - idx as i32 - 1;
        if offset < -BIAS || offset > i32::from(u16::MAX) - BIAS {
            return false;
        }
        let a = ia(self.code[idx]) as u8;
        self.code[idx] = enc_asbx(Op::Jmp, a, offset);
        true
    }

    pub fn add_const(&mut self, c: Const) -> usize {
        for (i, existing) in self.consts.iter().enumerate() {
            if *existing == c { return i; }
        }
        let i = self.consts.len();
        self.consts.push(c);
        i
    }


    pub fn current_pc(&self) -> usize { self.code.len() }
}
