//! Single-pass compiler from the AST to register bytecode, one `FnComp` per
//! function being compiled; decides which locals are captured (and boxed).

use crate::ast::*;
use crate::chunk::{Const, Op, Proto, RK_BIT, enc_abc, enc_abx, enc_asbx, iop, isbx};
const BIAS: i32 = crate::chunk::BIAS;
// Register operands share an 8-bit field with RK constants (bit 7 set), so
// both registers and RK-encodable constants are limited to 0..128.
const MAX_REGS: u8 = 128;
const MAX_RK_CONSTS: usize = 128;
// Call/Return operand meaning "as many results as the callee produced".
const MULTRET: u8 = 255;
// Recursion budget shared by the capture scan and the compiler proper; the
// parser enforces its own limit, but this guards ASTs from any source
// against overflowing the native stack.
const MAX_DEPTH: u32 = 100;

#[derive(Debug, Clone)]
pub struct CompileError {
    pub msg: String,
    pub line: u32,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.msg)
    }
}

impl std::error::Error for CompileError {}

type CResult<T> = Result<T, CompileError>;

fn err(msg: impl Into<String>, line: u32) -> CompileError {
    CompileError { msg: msg.into(), line }
}

// A local binding, identified by the address of its name in the AST. The
// AST outlives compilation and is never moved during it, so the address is
// a stable, unique id for each declaration site (parameter, `local`/`let`
// name, loop variable, local function).
type Binding = *const String;

// The bindings some nested function captures as an upvalue. Only these get
// boxed in a heap cell; every other local lives directly in its register.
type Captures = std::collections::HashSet<Binding>;

// Resolves every identifier to its binding by walking the AST with the same
// scoping rules the compiler uses (see the `locals.push` sites in FnComp),
// and records the bindings that are referenced from a function other than
// the one declaring them. Under-boxing would miscompile a capture, so the
// walk must declare names exactly where the compiler does: values before
// the names of a `local`, a local function's name before its body, loop
// variables after their range/iterator expressions, and a `repeat` body's
// locals still visible in its `until` condition.
//
// The walk recurses at the same points compile_expr/compile_stmt do, so it
// shares their depth budget: past MAX_DEPTH it stops early and reports an
// error rather than silently dropping captures.
struct CaptureScan<'a> {
    // Visible locals of each enclosing function, innermost function last.
    funcs: Vec<Vec<&'a String>>,
    captured: Captures,
    overflow: bool,
}

fn collect_captures(chunk: &FuncBody) -> CResult<Captures> {
    let mut scan = CaptureScan { funcs: Vec::new(), captured: Captures::new(), overflow: false };
    scan.func(chunk, 0);
    if scan.overflow {
        return Err(err("chunk too deeply nested", chunk.line));
    }
    Ok(scan.captured)
}

impl<'a> CaptureScan<'a> {
    fn locals(&mut self) -> &mut Vec<&'a String> {
        self.funcs.last_mut().expect("scan runs inside a function")
    }

    fn declare(&mut self, name: &'a String) { self.locals().push(name); }

    fn use_name(&mut self, name: &str) {
        let innermost = self.funcs.len() - 1;
        for (i, locals) in self.funcs.iter().enumerate().rev() {
            if let Some(&b) = locals.iter().rev().find(|b| b.as_str() == name) {
                if i != innermost { self.captured.insert(std::ptr::from_ref(b)); }
                return;
            }
        }
    }

    fn func(&mut self, body: &'a FuncBody, depth: u32) {
        self.funcs.push(body.params.iter().collect());
        self.block(&body.body, depth);
        self.funcs.pop();
    }

    fn block(&mut self, block: &'a Block, depth: u32) {
        let top = self.locals().len();
        self.block_body(block, depth);
        self.locals().truncate(top);
    }

    // A block's statements and return without its own scope (the caller
    // owns it: see RepeatUntil).
    fn block_body(&mut self, block: &'a Block, depth: u32) {
        if depth >= MAX_DEPTH { self.overflow = true; return; }
        for stmt in &block.stmts { self.stmt(stmt, depth + 1); }
        if let Some(ret) = &block.ret {
            for e in ret { self.expr(e, depth + 1); }
        }
    }

    fn stmt(&mut self, stmt: &'a Stmt, depth: u32) {
        if depth >= MAX_DEPTH { self.overflow = true; return; }
        let d = depth + 1;
        match stmt {
            Stmt::Assign { targets, values, .. } => {
                for e in targets { self.expr(e, d); }
                for e in values { self.expr(e, d); }
            }
            Stmt::CompoundAssign { target, value, .. } => { self.expr(target, d); self.expr(value, d); }
            Stmt::Local { names, values, .. } => {
                for e in values { self.expr(e, d); }
                for n in names { self.declare(n); }
            }
            Stmt::Destructure { fields, value, .. } => {
                self.expr(value, d);
                for n in fields { self.declare(n); }
            }
            Stmt::Do { body } | Stmt::Switch { body } => self.block(body, d),
            Stmt::While { cond, body, .. } => { self.expr(cond, d); self.block(body, d); }
            Stmt::RepeatUntil { body, cond, .. } => {
                let top = self.locals().len();
                self.block_body(body, d);
                self.expr(cond, d);
                self.locals().truncate(top);
            }
            Stmt::If { cond, then, elseifs, else_, .. } => {
                self.expr(cond, d);
                self.block(then, d);
                for (c, b) in elseifs { self.expr(c, d); self.block(b, d); }
                if let Some(b) = else_ { self.block(b, d); }
            }
            Stmt::ForNum { var, start, limit, step, body, .. } => {
                self.expr(start, d);
                self.expr(limit, d);
                if let Some(s) = step { self.expr(s, d); }
                let top = self.locals().len();
                self.declare(var);
                self.block(body, d);
                self.locals().truncate(top);
            }
            Stmt::ForIn { vars, iters, body, .. } => {
                for e in iters { self.expr(e, d); }
                let top = self.locals().len();
                for v in vars { self.declare(v); }
                self.block(body, d);
                self.locals().truncate(top);
            }
            Stmt::FuncDef { name, body, .. } => {
                self.use_name(&name.parts[0]);
                self.func(body, d);
            }
            Stmt::LocalFunc { name, body, .. } => {
                self.declare(name);
                self.func(body, d);
            }
            Stmt::Call(c) => self.call(c, d),
            Stmt::MethodCall(m) => self.method_call(m, d),
            Stmt::Break(_) | Stmt::Continue(_) | Stmt::Goto(_, _) | Stmt::Label(_, _) => {}
        }
    }

    fn call(&mut self, c: &'a CallExpr, depth: u32) {
        self.expr(&c.callee, depth);
        self.args(&c.args, depth);
    }

    fn method_call(&mut self, m: &'a MethodCallExpr, depth: u32) {
        self.expr(&m.receiver, depth);
        self.args(&m.args, depth);
    }

    fn args(&mut self, args: &'a Args, depth: u32) {
        match args {
            Args::Exprs(exprs) => for e in exprs { self.expr(e, depth); },
            Args::String(_) => {}
        }
    }

    fn expr(&mut self, expr: &'a Expr, depth: u32) {
        if depth >= MAX_DEPTH { self.overflow = true; return; }
        let d = depth + 1;
        match expr {
            Expr::Nil(_) | Expr::True(_) | Expr::False(_) | Expr::Int(_, _) | Expr::Float(_, _)
            | Expr::String(_, _) | Expr::Vararg(_) => {}
            Expr::Ident(id) => self.use_name(&id.name),
            Expr::Index { table, key, .. } => { self.expr(table, d); self.expr(key, d); }
            Expr::Field { table, .. } => self.expr(table, d),
            Expr::Unop { operand, .. } => self.expr(operand, d),
            // Looped over the left spine: chains are flat in the source (see
            // FnComp::compile_arith_chain).
            Expr::Binop { .. } => {
                let mut e = expr;
                while let Expr::Binop { lhs, rhs, .. } = e {
                    self.expr(rhs, d);
                    e = lhs;
                }
                self.expr(e, d);
            }
            Expr::Paren(e) => self.expr(e, d),
            Expr::Concat { parts, .. } | Expr::Interp { parts, .. } => for e in parts { self.expr(e, d); },
            Expr::Call(c) => self.call(c, d),
            Expr::MethodCall(m) => self.method_call(m, d),
            Expr::Function(body) => self.func(body, d),
            Expr::Table(tc) => for f in &tc.fields {
                match f {
                    TableField::Indexed { key, val } => { self.expr(key, d); self.expr(val, d); }
                    TableField::Named { val, .. } | TableField::Positional(val) => self.expr(val, d),
                }
            },
            Expr::Ternary { cond, then, else_, .. } => { self.expr(cond, d); self.expr(then, d); self.expr(else_, d); }
            Expr::IncrDecr { target, .. } => self.expr(target, d),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ExprKind {
    Nil,
    True,
    False,
    IntK(i64),
    FloatK(f64),
    K(usize),
    Reg(u8),
    Global(usize),
    Upval(u8),
}

#[derive(Debug, Clone, Copy)]
struct Expr2 {
    kind: ExprKind,
}

impl Expr2 {
    fn reg(r: u8) -> Self { Self { kind: ExprKind::Reg(r) } }
}

// An assignment target with its subexpressions already evaluated (see
// resolve_lvalue), so it can be read and written without re-evaluating them.
#[derive(Debug, Clone, Copy)]
enum LValue {
    Local(u8),        // unboxed local's register
    Boxed(u8),        // register holding the cell of a captured local
    Upval(u8),        // unboxed upvalue index
    UpvalCell(u8),    // upvalue index holding a captured local's cell
    Global(u16),      // name constant
    Field(u8, u8),    // table register, raw string-constant key (GetField/SetField)
    Index(u8, u8),    // table register, RK key
}

#[derive(Debug, Clone)]
struct Local {
    name: String,
    reg: u8,
    mutable: bool,
    close: bool,
    // If true, `reg` holds a heap cell (vm::UpCell) wrapping the real
    // value instead of the value itself, so every closure that captures this
    // local as an upvalue shares the same cell — a plain copy-by-value
    // upvalue (what non-boxed locals use) can't support a mutation made
    // inside one closure being visible to another closure or the outer
    // scope, since each copy would be independent. See box_in_place.
    boxed: bool,
    // pc at which the local's register starts holding its value; paired
    // with the pop-site pc to build Proto::locvars for error naming.
    start_pc: usize,
}

#[derive(Debug, Clone)]
struct UpvalInfo {
    name: String,
    in_stack: bool,
    outer_idx: u8,
    boxed: bool,
    // False when the captured binding is a `let`: assigning through the
    // upvalue is the same compile error as assigning the local directly.
    mutable: bool,
}

// A `break` target: a loop, or a switch (`switch: true`), which `break`
// exits but `continue` sees through to the enclosing loop.
struct LoopScope {
    break_jumps: Vec<usize>,
    continue_jumps: Vec<usize>,
    locals_top: usize,
    switch: bool,
}

impl LoopScope {
    fn new(locals_top: usize, switch: bool) -> Self {
        Self { break_jumps: Vec::new(), continue_jumps: Vec::new(), locals_top, switch }
    }
}

// A label records where it sits: the block that owns it, whether that block
// is the last statement of its own parent (Lua's "label at the end of a
// block is visible in the enclosing block" rule, applied transitively), and
// how many locals were live at that point — a goto may not jump into the
// scope of a local declared after the label.
#[derive(Debug, Clone)]
struct LabelInfo {
    pc: usize,
    block: usize,
    locals: usize,
}

// A goto records everything needed to resolve it once the whole function is
// compiled: its jump slot, the block it appears in, the locals live there
// (count for the scope check, plus each <close> local's index/register so a
// jump that leaves their scope can run close() first), and the free
// register at that point so the close stub's scratch registers can't
// clobber live values.
struct PendingGoto {
    name: String,
    jump: usize,
    line: u32,
    block: usize,
    locals: usize,
    closers: Vec<(usize, u8, bool)>,
    free_reg: u8,
}

struct FnComp {
    proto: Proto,
    locals: Vec<Local>,
    upvals: Vec<UpvalInfo>,
    // Raw pointer to the enclosing function's still-being-compiled FnComp
    // (compile_fn recurses synchronously, so it's genuinely alive for the
    // whole time this one is), not an owned snapshot — so resolve_upval can
    // walk the *entire* live chain (see its doc) rather than being stuck
    // once the immediate parent's own locals/upvals don't have the name.
    outer_scope: Option<*mut FnComp>,
    free_reg: u8,
    loops: Vec<LoopScope>,
    line: u32,
    labels: std::collections::HashMap<String, LabelInfo>,
    pending_gotos: Vec<PendingGoto>,
    // Block ancestry for label visibility: block_parent[i] is the block that
    // lexically contains block i, block_tail[i] is whether block i was the
    // last statement of that parent. Block 0 is the function body. `blocks`
    // is the stack of currently open block ids.
    block_parent: Vec<Option<usize>>,
    block_tail: Vec<bool>,
    blocks: Vec<usize>,
    // statement of its block. Read by new_block for block_tail.
    tail_stmt: bool,
    // Recursion depth across compile_stmt/compile_expr and nested function
    // compilation; guards the native stack against pathological nesting.
    depth: u32,
    is_vararg: bool,
    // Bindings captured by some nested function (see CaptureScan), shared
    // by every FnComp of the chunk. Consulted when a local/param is
    // declared to decide whether it needs boxing.
    captured: std::rc::Rc<Captures>,
    // Finished (name, reg, live-range) entries for Proto::locvars; a local
    // moves here when its scope pops it.
    locvars: Vec<crate::chunk::LocVar>,
}

#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "bytecode operands are range-checked (reserve, MAX_RK_CONSTS, jump and constant limits) before or right after encoding; an out-of-range function fails to compile")]
impl FnComp {
    fn new(source: Option<String>, outer: Option<*mut FnComp>, captured: std::rc::Rc<Captures>, depth: u32, is_vararg: bool) -> Self {
        let mut proto = Proto::new();
        proto.source = source;
        Self {
            proto, locals: Vec::new(), upvals: Vec::new(), outer_scope: outer,
            free_reg: 0, loops: Vec::new(), line: 1,
            labels: std::collections::HashMap::new(), pending_gotos: Vec::new(),
            block_parent: vec![None], block_tail: vec![false], blocks: vec![0],
            tail_stmt: true, depth, is_vararg,
            captured, locvars: Vec::new(),
        }
    }

    // Opens a lexical block and returns its id. `tail_stmt` (set by the
    // caller before compiling the statement that contains this block)
    // decides whether labels at this block's end are also visible in the
    // enclosing block, matching Lua's end-of-block label rule.
    fn new_block(&mut self) -> usize {
        let id = self.block_parent.len();
        self.block_parent.push(self.blocks.last().copied());
        self.block_tail.push(self.tail_stmt);
        self.blocks.push(id);
        id
    }

    fn end_block(&mut self) {
        self.blocks.pop();
    }

    fn alloc_reg(&mut self) -> CResult<u8> {
        let r = self.free_reg;
        self.reserve(r as usize + 1)?;
        self.free_reg = r + 1;
        Ok(r)
    }

    // Registers written by hint (to_reg with Some(dst), call results, arg
    // slots) never go through alloc_reg, so max_regs is bumped here instead;
    // the VM's GC root scan trusts max_regs to cover every live register.
    fn reserve(&mut self, top: usize) -> CResult<()> {
        if top > MAX_REGS as usize {
            return Err(err("function needs too many registers", self.line));
        }
        if self.proto.max_regs < top as u8 { self.proto.max_regs = top as u8; }
        Ok(())
    }

    fn free_reg_to(&mut self, base: u8) {
        self.free_reg = base;
    }

    fn const_str(&mut self, s: &str) -> usize { self.proto.add_string(s) }

    fn const_val(&mut self, c: Const) -> usize { self.proto.add_const(c) }

    // Const index for GetField/SetField/SelfOp's 8-bit key operand; names
    // past 255 fall back to the RK forms.
    fn field_key(&mut self, s: &str) -> Option<u8> {
        let i = self.const_str(s);
        if i <= u8::MAX as usize { Some(i as u8) } else { None }
    }

    // Constants past the RK range are loaded into a fresh register instead;
    // the register stays reserved until the caller resets free_reg.
    fn rk_const(&mut self, c: Const) -> CResult<usize> {
        let idx = self.const_val(c);
        if idx < MAX_RK_CONSTS { return Ok(idx | RK_BIT); }
        let r = self.alloc_reg()?;
        self.emit(enc_abx(Op::LoadK, r, idx as u16));
        Ok(r as usize)
    }

    fn rk_str(&mut self, s: &str) -> CResult<u8> {
        Ok(self.rk_const(Const::Str(crate::chunk::StrConst::new(s.to_owned())))? as u8)
    }

    // Returns (register, boxed).
    fn resolve_local(&self, name: &str) -> Option<(u8, bool)> {
        self.locals.iter().rev().find(|l| l.name == name).map(|l| (l.reg, l.boxed))
    }

    fn is_captured(&self, name: &String) -> bool {
        self.captured.contains(&std::ptr::from_ref(name))
    }

    fn push_local(&mut self, name: &String, mutable: bool) -> CResult<u8> {
        let boxed = self.is_captured(name);
        let r = self.alloc_reg()?;
        self.locals.push(Local { name: name.clone(), reg: r, mutable, close: false, boxed, start_pc: self.pc() });
        Ok(r)
    }

    // Wraps the value currently sitting in `reg` into a fresh heap cell and
    // leaves the cell in reg instead — see the `boxed` field doc on Local.
    fn box_in_place(&mut self, reg: u8) -> CResult<()> {
        self.emit(enc_abc(Op::NewCell, reg, 0, 0));
        Ok(())
    }

    fn unbox_into(&mut self, dst: u8, box_reg: u8) -> CResult<()> {
        self.emit(enc_abc(Op::GetCell, dst, box_reg, 0));
        Ok(())
    }

    fn set_boxed(&mut self, box_reg: u8, src: u8) -> CResult<()> {
        self.emit(enc_abc(Op::SetCell, box_reg, src, 0));
        Ok(())
    }

    fn locals_top(&self) -> usize { self.locals.len() }

    fn pop_locals_to(&mut self, top: usize) {
        let new_free = self.locals.get(top).map(|l| l.reg).unwrap_or(self.free_reg);
        // Record the live range of every local leaving scope so the VM can
        // name it in error messages and tracebacks.
        let end = self.pc() as u32;
        for l in self.locals.drain(top..) {
            self.locvars.push(crate::chunk::LocVar {
                name: l.name, reg: l.reg, start_pc: l.start_pc as u32, end_pc: end,
            });
        }
        self.free_reg = new_free;
    }

    // Emits `local:close()` calls (LIFO) for the <close> locals in
    // locals[from_top..]. Called at a scope's fall-through end and before
    // break/continue/return; each close is preceded by a TbcPop so the
    // register's unwind-time mark (see Op::Tbc) is dropped before the call —
    // an error propagating out of close() must not close it a second time.
    fn emit_closes(&mut self, from_top: usize) -> CResult<()> {
        let closers: Vec<(u8, bool)> = self.locals[from_top..].iter()
            .filter(|l| l.close)
            .map(|l| (l.reg, l.boxed))
            .collect();
        let saved_free = self.free_reg;
        for (reg, boxed) in closers.into_iter().rev() {
            self.emit_close_one(reg, boxed)?;
            self.free_reg = saved_free;
        }
        Ok(())
    }

    // Emits one `local:close(none)` call; the value lives in `reg` (or in
    // the box `reg` points at when `boxed`). A `none`/`false` value is
    // skipped, as in Lua. Scratch registers come from alloc_reg, so the
    // caller must ensure free_reg sits above every live value and restore
    // it afterwards.
    fn emit_close_one(&mut self, reg: u8, boxed: bool) -> CResult<()> {
        self.emit(enc_abc(Op::TbcPop, 0, 0, 0));
        // A <close> local that's also captured by a nested closure holds
        // a box (see the `boxed` field), not the resource itself — unbox
        // first so `close` is looked up on the real value.
        let value_reg = if boxed {
            let dst = self.alloc_reg()?;
            self.unbox_into(dst, reg)?;
            dst
        } else {
            reg
        };
        self.emit(enc_abc(Op::Test, value_reg, 0, 0));
        let skip = self.proto.emit_jump(self.line);
        let fn_reg = self.alloc_reg()?;
        self.reserve(fn_reg as usize + 3)?;
        match self.field_key("close") {
            Some(ki) => { self.emit(enc_abc(Op::GetField, fn_reg, value_reg, ki)); },
            None => { let fki = self.rk_str("close")?; self.emit(enc_abc(Op::GetTable, fn_reg, value_reg, fki)); }
        };
        self.emit_move(fn_reg + 1, value_reg);
        // Normal exit: the error argument is an explicit none.
        self.emit_load_nil(fn_reg + 2);
        self.emit(enc_abc(Op::Call, fn_reg, 3, 1));
        self.patch_here(skip)
    }

    fn has_closes(&self, from_top: usize) -> bool {
        self.locals[from_top..].iter().any(|l| l.close)
    }

    // Returns (upvalue index, boxed). Recurses through the *live* chain of
    // enclosing FnComps (via outer_scope), not just one level: if the
    // immediate parent doesn't have `name` either, this asks the parent to
    // resolve it too (which may itself recurse further up and, as a side
    // effect, gain its own new upvalue entry for `name`) — so a doubly (or
    // more) nested closure can still reach a name that no function in
    // between ever references directly.
    fn resolve_upval(&mut self, name: &str) -> Option<(u8, bool)> {
        if let Some(i) = self.upvals.iter().position(|u| u.name == name) {
            return Some((i as u8, self.upvals[i].boxed));
        }
        let outer_ptr = self.outer_scope?;
        // SAFETY: outer_scope points at the enclosing FnComp, which compile_fn keeps alive (and does not otherwise touch) while this nested one compiles.
        let outer = unsafe { &mut *outer_ptr };
        if let Some(l) = outer.locals.iter().rev().find(|l| l.name == name) {
            let (reg, boxed, mutable) = (l.reg, l.boxed, l.mutable);
            debug_assert!(boxed, "capture analysis missed the capture of '{name}'");
            let idx = self.upvals.len() as u8;
            self.upvals.push(UpvalInfo { name: name.to_owned(), in_stack: true, outer_idx: reg, boxed, mutable });
            return Some((idx, boxed));
        }
        if let Some((outer_uv_idx, boxed)) = outer.resolve_upval(name) {
            let mutable = outer.upvals[outer_uv_idx as usize].mutable;
            let idx = self.upvals.len() as u8;
            self.upvals.push(UpvalInfo { name: name.to_owned(), in_stack: false, outer_idx: outer_uv_idx, boxed, mutable });
            return Some((idx, boxed));
        }
        None
    }

    fn immutable_err(name: &str, line: u32) -> CompileError {
        err(format!("cannot assign to immutable 'let' binding '{name}'"), line)
    }

    fn emit(&mut self, i: u32) -> usize { self.proto.emit(i, self.line) }
    fn pc(&self) -> usize { self.proto.current_pc() }

    fn emit_load_nil(&mut self, r: u8) { self.emit(enc_abc(Op::LoadNil, r, 0, 0)); }
    fn emit_move(&mut self, dst: u8, src: u8) { self.emit(enc_abc(Op::Move, dst, src, 0)); }

    // sBx jump offsets are signed 16-bit; a function body larger than that
    // must fail to compile instead of silently patching a truncated offset.
    fn patch(&mut self, idx: usize, target: usize) -> CResult<()> {
        if self.proto.patch_jump(idx, target) {
            Ok(())
        } else {
            Err(err("function too large (jump out of range)", self.line))
        }
    }

    fn patch_here(&mut self, idx: usize) -> CResult<()> {
        let here = self.pc();
        self.patch(idx, here)
    }

    // Emits a Jmp/ForLoop back-edge to `target`; same range check as patch.
    fn emit_back(&mut self, op: Op, a: u8, target: usize) -> CResult<()> {
        let off = target as i64 - self.pc() as i64 - 1;
        if off < i64::from(-BIAS) || off > i64::from(u16::MAX) - i64::from(BIAS) {
            return Err(err("function too large (jump out of range)", self.line));
        }
        self.emit(enc_asbx(op, a, off as i32));
        Ok(())
    }

    // Emits the branch for a condition, returning the jumps to patch to the
    // "condition false" target.
    fn emit_cond_test(&mut self, cond: &Expr) -> CResult<Vec<usize>> {
        self.cond_jumps(cond, false)
    }

    // Lua-style jump lists: the returned jumps are taken when the
    // condition's truthiness equals `jump_if`; otherwise control falls
    // through. and/or/not never materialize a boolean. Comparisons emit
    // Cmp;Jmp directly — the VM fuses the pair.
    fn cond_jumps(&mut self, cond: &Expr, jump_if: bool) -> CResult<Vec<usize>> {
        if self.depth >= MAX_DEPTH {
            return Err(err("chunk too deeply nested", cond.line()));
        }
        match cond {
            Expr::Binop { op: op @ (Binop::And | Binop::Or), lhs, rhs, line } => {
                self.line = *line;
                // `a and b` jumps-if-false when either fails; `a or b`
                // jumps-if-true when either holds. The other sense needs a
                // short-circuit skip over the right operand's test.
                self.depth += 1;
                let shortcut = (*op == Binop::And) != jump_if;
                let r = if shortcut {
                    let mut j = self.cond_jumps(lhs, jump_if)?;
                    j.extend(self.cond_jumps(rhs, jump_if)?);
                    Ok(j)
                } else {
                    let skip = self.cond_jumps(lhs, !jump_if)?;
                    let j = self.cond_jumps(rhs, jump_if)?;
                    for s in skip { self.patch_here(s)?; }
                    Ok(j)
                };
                self.depth -= 1;
                r
            }
            Expr::Unop { op: Unop::Not, operand, line } => {
                self.line = *line;
                self.depth += 1;
                let r = self.cond_jumps(operand, !jump_if);
                self.depth -= 1;
                r
            }
            Expr::Binop { op, lhs, rhs, line }
                if matches!(op, Binop::Eq | Binop::Ne | Binop::Lt | Binop::Le | Binop::Gt | Binop::Ge) =>
            {
                self.line = *line;
                let temp_base = self.free_reg;
                let invert = matches!(op, Binop::Ne);
                // The VM jumps when the raw comparison equals A.
                let sense = u8::from(invert != jump_if);
                if self.emit_cmp_imm(*op, lhs, rhs, sense)?.is_some() {
                    self.free_reg = temp_base;
                    return Ok(vec![self.proto.emit_jump(*line)]);
                }
                let (vm_op, swap) = match op {
                    Binop::Eq | Binop::Ne => (Op::Eq, false),
                    Binop::Lt => (Op::Lt, false),
                    Binop::Le => (Op::Le, false),
                    Binop::Gt => (Op::Lt, true),
                    Binop::Ge => (Op::Le, true),
                    _ => unreachable!(),
                };
                let (l, r) = if swap { (rhs, lhs) } else { (lhs, rhs) };
                let le = self.compile_expr(l)?;
                let lrk = self.emit_rk(le)?;
                let re = self.compile_expr(r)?;
                let rrk = self.emit_rk(re)?;
                self.free_reg = temp_base;
                self.emit(enc_abc(vm_op, sense, lrk as u8, rrk as u8));
                Ok(vec![self.proto.emit_jump(*line)])
            }
            _ => {
                let base = self.free_reg;
                let e = self.compile_expr(cond)?;
                let r = self.emit_to_reg(e, Some(base))?;
                if self.free_reg <= r { self.free_reg = r + 1; }
                self.emit(enc_abc(Op::Test, r, 0, u8::from(jump_if)));
                let j = self.proto.emit_jump(self.line);
                self.free_reg_to(base);
                Ok(vec![j])
            }
        }
    }

    fn check_vararg(&self, line: u32) -> CResult<()> {
        if self.is_vararg {
            Ok(())
        } else {
            Err(err("cannot use '...' outside a vararg function", line))
        }
    }

    fn cur_block(&self) -> usize { *self.blocks.last().unwrap_or(&0) }

    // Lua label visibility: a label is visible in its own block and every
    // nested block, plus — when its block is the last statement of the
    // parent — in the enclosing block too (transitively). Anything else
    // (sibling blocks, outer blocks) can't be jumped to.
    fn label_visible(&self, label: &LabelInfo, from_block: usize) -> bool {
        let mut b = label.block;
        loop {
            let mut f = from_block;
            loop {
                if f == b { return true; }
                match self.block_parent[f] {
                    Some(p) => f = p,
                    None => break,
                }
            }
            if self.block_tail[b] {
                match self.block_parent[b] {
                    Some(p) => b = p,
                    None => break,
                }
            } else {
                break;
            }
        }
        false
    }

    fn emit_to_reg(&mut self, e: Expr2, hint: Option<u8>) -> CResult<u8> {
        let dst = hint.unwrap_or(self.free_reg);
        self.reserve(dst as usize + 1)?;
        match e.kind {
            ExprKind::Reg(r) => {
                if let Some(h) = hint
                    && h != r { self.emit_move(h, r); return Ok(h); }
                Ok(r)
            }
            ExprKind::Nil => {
                if hint.is_none() { self.alloc_reg()?; }
                self.emit_load_nil(dst);
                Ok(dst)
            }
            ExprKind::True => {
                if hint.is_none() { self.alloc_reg()?; }
                self.emit(enc_abc(Op::LoadBool, dst, 1, 0));
                Ok(dst)
            }
            ExprKind::False => {
                if hint.is_none() { self.alloc_reg()?; }
                self.emit(enc_abc(Op::LoadBool, dst, 0, 0));
                Ok(dst)
            }
            ExprKind::IntK(n) if n >= i64::from(-BIAS) && n <= i64::from(BIAS) => {
                if hint.is_none() { self.alloc_reg()?; }
                self.emit(enc_asbx(Op::LoadInt, dst, n as i32));
                Ok(dst)
            }
            ExprKind::IntK(n) => {
                if hint.is_none() { self.alloc_reg()?; }
                let ki = self.const_val(Const::Int(n));
                self.emit(enc_abx(Op::LoadK, dst, ki as u16));
                Ok(dst)
            }
            ExprKind::FloatK(f) => {
                if hint.is_none() { self.alloc_reg()?; }
                let ki = self.const_val(Const::Float(f));
                self.emit(enc_abx(Op::LoadK, dst, ki as u16));
                Ok(dst)
            }
            ExprKind::K(ki) => {
                if hint.is_none() { self.alloc_reg()?; }
                self.emit(enc_abx(Op::LoadK, dst, ki as u16));
                Ok(dst)
            }
            ExprKind::Global(ki) => {
                if hint.is_none() { self.alloc_reg()?; }
                self.emit(enc_abx(Op::GetGlobal, dst, ki as u16));
                Ok(dst)
            }
            ExprKind::Upval(uv_idx) => {
                if hint.is_none() { self.alloc_reg()?; }
                self.emit(enc_abc(Op::GetUpval, dst, uv_idx, 0));
                Ok(dst)
            }
        }
    }

    fn emit_rk(&mut self, e: Expr2) -> CResult<usize> {
        match e.kind {
            ExprKind::Nil      => self.rk_const(Const::Nil),
            ExprKind::True     => self.rk_const(Const::Bool(true)),
            ExprKind::False    => self.rk_const(Const::Bool(false)),
            ExprKind::IntK(n)  => self.rk_const(Const::Int(n)),
            ExprKind::FloatK(f)=> self.rk_const(Const::Float(f)),
            ExprKind::K(i)     => if i < MAX_RK_CONSTS { Ok(i | RK_BIT) } else { Ok(self.emit_to_reg(e, None)? as usize) },
            ExprKind::Reg(r)   => Ok(r as usize),
            ExprKind::Upval(_) => {
                let r = self.emit_to_reg(e, None)?;
                Ok(r as usize)
            }
            _ => {
                let r = self.emit_to_reg(e, None)?;
                Ok(r as usize)
            }
        }
    }

    fn compile_block(&mut self, block: &Block) -> CResult<()> {
        self.new_block();
        let locals_top = self.locals_top();
        let reg_top = self.free_reg;
        let last = block.stmts.len().saturating_sub(1);
        for (i, stmt) in block.stmts.iter().enumerate() {
            self.tail_stmt = i == last;
            self.compile_stmt(stmt)?;
        }
        if let Some(ret) = &block.ret {
            self.compile_return(ret, block.line)?;
        } else {
            self.emit_closes(locals_top)?;
        }
        self.pop_locals_to(locals_top);
        self.free_reg_to(reg_top);
        self.end_block();
        Ok(())
    }

    // A trailing call or `...` returns all its values (Return b=0). With
    // <close> locals pending, `...` is expanded only after the closes have
    // run (varargs live in the frame, not in registers the close calls
    // could reuse), and a trailing call's results are closed over by
    // Return's C operand, which runs the closes after the values are final.
    //
    // `return f(...)` alone (no other values, no pending <close>) compiles to
    // TailCall: the callee reuses this frame, so recursion in tail position
    // never grows the frame stack. The Return emitted after it is dead code
    // on the normal path — it exists so a coroutine that yields out of a
    // host-function tail call has somewhere to resume into.
    fn compile_return(&mut self, vals: &[Expr], line: u32) -> CResult<()> {
        self.line = line;
        let closes = self.has_closes(0);
        if vals.is_empty() {
            if closes { self.emit_closes(0)?; }
            self.emit(enc_abc(Op::Return, 0, 1, 0));
            return Ok(());
        }
        let base = self.free_reg;
        let n = vals.len();
        let tail_vararg = matches!(vals[n - 1], Expr::Vararg(_));
        if tail_vararg { self.check_vararg(line)?; }
        let last_is_call = matches!(vals[n - 1], Expr::Call(_) | Expr::MethodCall(_));
        // Only a sole trailing call is a real tail call; `return a, f()`
        // still needs the multi-value Call+Return sequence. With <close>
        // locals pending the trailing call still returns all its values:
        // Return's C operand closes them once the results are final.
        let tail_call = !closes && last_is_call && n == 1;
        let fixed = if tail_vararg || last_is_call { n - 1 } else { n };
        if n == 1 && !last_is_call && !tail_vararg {
            // Single value: return it from wherever it landed — no Move to a
            // fixed base. (The closes path is fine too: close scratch
            // registers sit above free_reg, never below it.)
            let e = self.compile_expr(&vals[0])?;
            let r = self.emit_to_reg(e, None)?;
            if closes { self.emit_closes(0)?; }
            self.emit(enc_abc(Op::Return, r, 2, 0));
            return Ok(());
        }
        for (i, v) in vals[..fixed].iter().enumerate() {
            let dst = base + i as u8;
            let e = self.compile_expr(v)?;
            self.emit_to_reg(e, Some(dst))?;
            self.free_reg = dst + 1;
        }
        if tail_vararg {
            if closes { self.emit_closes(0)?; }
            self.reserve(base as usize + fixed + 1)?;
            self.emit(enc_abc(Op::Vararg, base + fixed as u8, 0, 0));
            self.emit(enc_abc(Op::Return, base, 0, 0));
        } else if last_is_call {
            let tbase = base + fixed as u8;
            match &vals[n - 1] {
                Expr::Call(c) => self.compile_call(c, tbase, MULTRET, tail_call)?,
                Expr::MethodCall(m) => self.compile_method_call(m, tbase, MULTRET, tail_call)?,
                _ => unreachable!(),
            }
            let nclose = self.locals.iter().filter(|l| l.close).count();
            if nclose > u8::MAX as usize {
                return Err(err("too many to-be-closed variables", line));
            }
            self.emit(enc_abc(Op::Return, base, 0, nclose as u8));
        } else {
            if closes { self.emit_closes(0)?; }
            self.emit(enc_abc(Op::Return, base, n as u8 + 1, 0));
        }
        Ok(())
    }

    fn compile_stmt(&mut self, stmt: &Stmt) -> CResult<()> {
        if self.depth >= MAX_DEPTH {
            return Err(err("chunk too deeply nested", self.line));
        }
        self.depth += 1;
        let r = self.compile_stmt_inner(stmt);
        self.depth -= 1;
        r
    }

    fn compile_stmt_inner(&mut self, stmt: &Stmt) -> CResult<()> {
        match stmt {
            Stmt::Local { mutable, names, closes, values, line } => {
                self.line = *line;
                let base = self.free_reg;
                let nv = values.len();
                let nn = names.len();
                for (i, val) in values.iter().enumerate() {
                    let dst = base as usize + i;
                    let is_last = i + 1 == nv;
                    let want = if is_last && nn > i { nn - i } else { 1 };
                    if want > 1 {
                        // The whole `want`-wide result window must fit before
                        // any operand is truncated to u8.
                        self.reserve(dst + want)?;
                        match val {
                            Expr::Call(c) => { self.compile_call(c, dst as u8, want as u8, false)?; }
                            Expr::MethodCall(m) => { self.compile_method_call(m, dst as u8, want as u8, false)?; }
                            Expr::Vararg(_) => {
                                self.check_vararg(*line)?;
                                self.emit(enc_abc(Op::Vararg, dst as u8, want as u8 + 1, 0));
                            }
                            _ => {
                                let e = self.compile_expr(val)?;
                                self.emit_to_reg(e, Some(dst as u8))?;
                                for j in 1..want { self.emit_load_nil((dst + j) as u8); }
                            }
                        }
                        if (self.free_reg as usize) < dst + want { self.free_reg = (dst + want) as u8; }
                    } else {
                        let e = self.compile_expr(val)?;
                        self.emit_to_reg(e, Some(dst as u8))?;
                        if self.free_reg as usize <= dst { self.free_reg = (dst + 1) as u8; }
                    }
                }
                let filled = if nv > 0 {
                    let last_i = nv - 1;
                    let last_want = if nn > last_i { nn - last_i } else { 1 };
                    last_i + last_want
                } else { 0 };
                for i in filled..nn {
                    let dst = base as usize + i;
                    self.reserve(dst + 1)?;
                    if self.free_reg as usize <= dst { self.free_reg = (dst + 1) as u8; }
                    self.emit_load_nil(dst as u8);
                }
                for (i, name) in names.iter().enumerate() {
                    let boxed = self.is_captured(name);
                    self.locals.push(Local { name: name.clone(), reg: base + i as u8, mutable: *mutable, close: closes[i], boxed, start_pc: self.pc() });
                }
                if self.free_reg < base + nn as u8 { self.free_reg = base + nn as u8; }
                for (i, name) in names.iter().enumerate() {
                    if self.is_captured(name) { self.box_in_place(base + i as u8)?; }
                    if closes[i] {
                        let boxed = u8::from(self.is_captured(name));
                        self.emit(enc_abc(Op::Tbc, base + i as u8, boxed, 0));
                    }
                }
            }

            Stmt::Destructure { mutable, fields, value, line } => {
                self.line = *line;
                let ve = self.compile_expr(value)?;
                let vr = self.emit_to_reg(ve, None)?;
                for name in fields {
                    let dst = self.alloc_reg()?;
                    match self.field_key(name) {
                        Some(ki) => { self.emit(enc_abc(Op::GetField, dst, vr, ki)); },
                        None => { let fki = self.rk_str(name)?; self.emit(enc_abc(Op::GetTable, dst, vr, fki)); }
                    };
                    let boxed = self.is_captured(name);
                    self.locals.push(Local { name: name.clone(), reg: dst, mutable: *mutable, close: false, boxed, start_pc: self.pc() });
                    if boxed { self.box_in_place(dst)?; }
                }
                if self.proto.max_regs < self.free_reg { self.proto.max_regs = self.free_reg; }
            }

            Stmt::Assign { targets, values, line } => {
                self.line = *line;
                let tmp_base = self.free_reg;
                let nv = values.len();
                let nt = targets.len();
                for (i, value) in values.iter().enumerate() {
                    let dst = tmp_base as usize + i;
                    let is_last = i + 1 == nv;
                    let want = if is_last && nt > i { nt - i } else { 1 };
                    if want > 1 {
                        self.reserve(dst + want)?;
                        match value {
                            Expr::Call(c) => { self.compile_call(c, dst as u8, want as u8, false)?; }
                            Expr::MethodCall(m) => { self.compile_method_call(m, dst as u8, want as u8, false)?; }
                            Expr::Vararg(_) => {
                                self.check_vararg(*line)?;
                                self.emit(enc_abc(Op::Vararg, dst as u8, want as u8 + 1, 0));
                            }
                            val => {
                                let e = self.compile_expr(val)?;
                                self.emit_to_reg(e, Some(dst as u8))?;
                                for j in 1..want { self.emit_load_nil((dst + j) as u8); }
                            }
                        }
                        if (self.free_reg as usize) < dst + want { self.free_reg = (dst + want) as u8; }
                    } else {
                        let e = self.compile_expr(value)?;
                        self.emit_to_reg(e, Some(dst as u8))?;
                        if self.free_reg as usize <= dst { self.free_reg = (dst + 1) as u8; }
                    }
                }
                let filled = if nv > 0 {
                    let last_want = if nt > nv - 1 { nt - (nv - 1) } else { 1 };
                    (nv - 1) + last_want
                } else { 0 };
                for i in filled..nt {
                    let dst = tmp_base as usize + i;
                    self.reserve(dst + 1)?;
                    if self.free_reg as usize <= dst { self.free_reg = (dst + 1) as u8; }
                    self.emit_load_nil(dst as u8);
                }
                self.reserve(self.free_reg as usize)?;
                for (i, tgt) in targets.iter().enumerate() {
                    self.assign_target(tgt, tmp_base + i as u8)?;
                }
                self.free_reg_to(tmp_base);
            }

            Stmt::Do { body, .. } => {
                self.compile_block(body)?;
            }

            Stmt::Switch { body, .. } => {
                self.loops.push(LoopScope::new(self.locals_top(), true));
                self.compile_block(body)?;
                let scope = self.loops.pop().unwrap();
                let here = self.pc();
                for bj in scope.break_jumps { self.patch(bj, here)?; }
            }

            Stmt::While { cond, body, line } => {
                self.line = *line;
                let loop_top = self.pc();
                let exit_jump = self.emit_cond_test(cond)?;

                self.loops.push(LoopScope::new(self.locals_top(), false));
                self.compile_block(body)?;
                let scope = self.loops.pop().unwrap();

                // continue jumps straight to the backedge — same target the loop's
                // own fallthrough uses, so it re-checks cond exactly like a normal iteration.
                let back_pos = self.pc();
                for cj in scope.continue_jumps { self.patch(cj, back_pos)?; }

                self.emit_back(Op::Jmp, 0, loop_top)?;
                let here = self.pc();
                for j in exit_jump { self.patch(j, here)?; }
                for bj in scope.break_jumps {
                    self.patch(bj, here)?;
                }
            }

            Stmt::RepeatUntil { body, cond, line } => {
                self.line = *line;
                let loop_top = self.pc();
                let reg_top = self.free_reg;
                self.loops.push(LoopScope::new(self.locals_top(), false));
                self.new_block();
                let locals_top = self.locals_top();
                let last = body.stmts.len().saturating_sub(1);
                for (i, stmt) in body.stmts.iter().enumerate() {
                    self.tail_stmt = i == last;
                    self.compile_stmt(stmt)?;
                }
                if let Some(r) = &body.ret { self.compile_return(r, body.line)?; }
                let scope = self.loops.pop().unwrap();

                // cond is compiled before popping the body's locals — Lua's repeat-until
                // scoping rule lets `until` see locals the body just declared.
                if !self.has_closes(locals_top) {
                    let cond_pos = self.pc();
                    let back = self.emit_cond_test(cond)?;
                    for j in back { self.patch(j, loop_top)?; }
                    for cj in scope.continue_jumps { self.patch(cj, cond_pos)?; }
                } else {
                    // Each iteration closes its own <close> locals whichever
                    // way the condition goes, so the condition's value waits
                    // in a register above the body's locals while they close.
                    let r = self.alloc_reg()?;
                    let e = self.compile_expr(cond)?;
                    self.emit_to_reg(e, Some(r))?;
                    self.free_reg = r + 1;
                    self.emit_closes(locals_top)?;
                    self.emit(enc_abc(Op::Test, r, 0, 0));
                    self.emit_back(Op::Jmp, 0, loop_top)?;
                    if !scope.continue_jumps.is_empty() {
                        // `continue` already closed everything live at its
                        // jump, so its path only evaluates the condition.
                        let exit = self.proto.emit_jump(*line);
                        let cont_pos = self.pc();
                        for cj in scope.continue_jumps { self.patch(cj, cont_pos)?; }
                        let back = self.emit_cond_test(cond)?;
                        for j in back { self.patch(j, loop_top)?; }
                        self.patch_here(exit)?;
                    }
                }

                self.pop_locals_to(locals_top);
                self.free_reg_to(reg_top);
                self.end_block();

                let here = self.pc();
                for bj in scope.break_jumps { self.patch(bj, here)?; }
            }

            Stmt::If { cond, then, elseifs, else_, line } => {
                self.line = *line;
                let mut exit_jumps = Vec::new();

                let test = |fc: &mut Self, cond: &Expr| -> CResult<Vec<usize>> {
                    fc.emit_cond_test(cond)
                };

                let fail = test(self, cond)?;
                self.compile_block(then)?;
                if !elseifs.is_empty() || else_.is_some() {
                    exit_jumps.push(self.proto.emit_jump(*line));
                }
                for j in fail { self.patch_here(j)?; }

                for (ei_cond, ei_body) in elseifs {
                    let f2 = test(self, ei_cond)?;
                    self.compile_block(ei_body)?;
                    exit_jumps.push(self.proto.emit_jump(*line));
                    for j in f2 { self.patch_here(j)?; }
                }
                if let Some(eb) = else_ {
                    self.compile_block(eb)?;
                }
                let here = self.pc();
                for j in exit_jumps { self.patch(j, here)?; }
            }

            Stmt::ForNum { var, start, limit, step, body, line } => {
                self.line = *line;
                let base = self.free_reg;
                // Slots: base=iter, base+1=limit, base+2=step, base+3=loop var
                for _ in 0..4 { self.alloc_reg()?; }

                let se = self.compile_expr(start)?; self.emit_to_reg(se, Some(base))?;
                let le = self.compile_expr(limit)?; self.emit_to_reg(le, Some(base + 1))?;
                let step_e = if let Some(s) = step {
                    self.compile_expr(s)?
                } else {
                    Expr2 { kind: ExprKind::IntK(1) }
                };
                self.emit_to_reg(step_e, Some(base + 2))?;

                let prep = self.pc();
                self.emit(enc_asbx(Op::ForPrep, base, 0));

                let loop_top = self.pc();
                let lv_reg = base + 3;
                // ForLoop copies the hidden counter (base) into lv_reg at the
                // top of every iteration, so body writes never steer the
                // loop. A captured loop variable is boxed right there: each
                // iteration gets a fresh box shared by that iteration's
                // closures (Lua 5.4 semantics); uncaptured ones cost nothing.
                let boxed = self.is_captured(var);
                if boxed { self.box_in_place(lv_reg)?; }
                self.locals.push(Local { name: var.clone(), reg: lv_reg, mutable: true, close: false, boxed, start_pc: self.pc() });
                let locals_save = self.locals.len() - 1;

                self.loops.push(LoopScope::new(self.locals_top(), false));
                self.new_block();
                let inner_locals = self.locals_top();
                let last = body.stmts.len().saturating_sub(1);
                for (i, stmt) in body.stmts.iter().enumerate() {
                    self.tail_stmt = i == last;
                    self.compile_stmt(stmt)?;
                }
                if let Some(r) = &body.ret {
                    self.compile_return(r, body.line)?;
                } else {
                    self.emit_closes(inner_locals)?;
                }
                self.pop_locals_to(inner_locals);
                self.end_block();
                let scope = self.loops.pop().unwrap();

                // continue jumps to the ForLoop step/condition-check itself.
                let step_pos = self.pc();
                for cj in scope.continue_jumps { self.patch(cj, step_pos)?; }

                self.emit_back(Op::ForLoop, base, loop_top)?;
                let here = self.pc();

                // ForPrep skips the body straight to the ForLoop instruction
                // when the range is empty; same signed-offset range check.
                let prep_off = here as i64 - prep as i64 - 2;
                if prep_off < i64::from(-BIAS) || prep_off > i64::from(u16::MAX) - i64::from(BIAS) {
                    return Err(err("function too large (jump out of range)", *line));
                }
                self.proto.code[prep] = enc_asbx(Op::ForPrep, base, prep_off as i32);

                self.pop_locals_to(locals_save);
                for bj in scope.break_jumps { self.patch(bj, here)?; }
                self.free_reg_to(base);
            }

            Stmt::ForIn { vars, iters, body, line } => {
                self.line = *line;
                let base = self.free_reg;
                // Layout: base=iter fn, base+1=state, base+2=control, base+3=unused buf,
                // base+4..=loop vars (TForCall writes results starting at A+4).
                for _ in 0..(4 + vars.len()) { self.alloc_reg()?; }

                if iters.len() == 1 {
                    match &iters[0] {
                        Expr::Call(c) => { self.compile_call(c, base, 3, false)?; }
                        Expr::MethodCall(m) => { self.compile_method_call(m, base, 3, false)?; }
                        it0 => {
                            let e = self.compile_expr(it0)?;
                            self.emit_to_reg(e, Some(base))?;
                            self.emit_load_nil(base + 1);
                            self.emit_load_nil(base + 2);
                        }
                    }
                    self.free_reg = base + 4 + vars.len() as u8;
                } else {
                    for (i, it) in iters.iter().enumerate().take(3) {
                        let e = self.compile_expr(it)?;
                        self.emit_to_reg(e, Some(base + i as u8))?;
                    }
                    if iters.len() < 2 { self.emit_load_nil(base + 1); }
                    if iters.len() < 3 { self.emit_load_nil(base + 2); }
                }

                let loop_jmp = self.proto.emit_jump(*line);
                let loop_top = self.pc();

                let lv_base = self.locals_top();
                // TForCall writes fresh values into these registers every
                // iteration (after TForLoop has copied the control value), so
                // captured ones are boxed per iteration exactly like ForNum's.
                for (i, v) in vars.iter().enumerate() {
                    let reg = base + 4 + i as u8;
                    let boxed = self.is_captured(v);
                    if boxed { self.box_in_place(reg)?; }
                    self.locals.push(Local { name: v.clone(), reg, mutable: true, close: false, boxed, start_pc: self.pc() });
                }

                self.loops.push(LoopScope::new(self.locals_top(), false));
                self.new_block();
                let inner_locals = self.locals_top();
                let last = body.stmts.len().saturating_sub(1);
                for (i, s) in body.stmts.iter().enumerate() {
                    self.tail_stmt = i == last;
                    self.compile_stmt(s)?;
                }
                if let Some(r) = &body.ret { self.compile_return(r, body.line)?; } else { self.emit_closes(inner_locals)?; }
                self.pop_locals_to(inner_locals);
                self.end_block();
                let scope = self.loops.pop().unwrap();

                // continue jumps to the TForCall/TForLoop pair that advances the iterator.
                let advance_pos = self.pc();
                for cj in scope.continue_jumps { self.patch(cj, advance_pos)?; }

                self.patch_here(loop_jmp)?;
                self.emit(enc_abc(Op::TForCall, base, 0, vars.len() as u8));
                self.emit_back(Op::TForLoop, base, loop_top)?;

                let here = self.pc();
                self.pop_locals_to(lv_base);
                for bj in scope.break_jumps { self.patch(bj, here)?; }
                self.free_reg_to(base);
            }

            Stmt::FuncDef { name, body, line } => {
                self.line = *line;
                let outer = Some(std::ptr::from_mut::<FnComp>(self));
                let proto = compile_fn(body, self.proto.source.clone(), outer, std::rc::Rc::clone(&self.captured), self.depth)?;
                let pi = self.proto.protos.len();
                self.proto.protos.push(proto);
                let dst = self.alloc_reg()?;
                self.emit(enc_abx(Op::Closure, dst, pi as u16));

                let nparts = name.parts.len();
                if nparts == 1 && name.method.is_none() {
                    let ki = self.const_str(&name.parts[0]);
                    self.emit(enc_abx(Op::SetGlobal, dst, ki as u16));
                } else {
                    let ki = self.const_str(&name.parts[0]);
                    let base_r = self.alloc_reg()?;
                    if let Some((lr, boxed)) = self.resolve_local(&name.parts[0]) {
                        if boxed { self.unbox_into(base_r, lr)?; } else { self.emit_move(base_r, lr); }
                    } else if let Some((uv, boxed)) = self.resolve_upval(&name.parts[0]) {
                        let op = if boxed { Op::GetUpvalCell } else { Op::GetUpval };
                        self.emit(enc_abc(op, base_r, uv, 0));
                    } else {
                        self.emit(enc_abx(Op::GetGlobal, base_r, ki as u16));
                    }
                    let mut cur = base_r;
                    let field_end = if name.method.is_some() { nparts } else { nparts - 1 };
                    for p in &name.parts[1..field_end] {
                        let next = self.alloc_reg()?;
                        match self.field_key(p) {
                            Some(ki) => { self.emit(enc_abc(Op::GetField, next, cur, ki)); },
                            None => { let fki = self.rk_str(p)?; self.emit(enc_abc(Op::GetTable, next, cur, fki)); }
                        };
                        cur = next;
                    }
                    let last_key = name.method.as_deref()
                        .unwrap_or_else(|| name.parts.last().unwrap());
                    match self.field_key(last_key) {
                        Some(ki) => { self.emit(enc_abc(Op::SetField, cur, ki, dst)); },
                        None => { let lki = self.rk_str(last_key)?; self.emit(enc_abc(Op::SetTable, cur, lki, dst)); }
                    };
                    self.free_reg_to(base_r);
                }
                self.free_reg_to(dst);
            }

            Stmt::LocalFunc { mutable, name, body, line } => {
                self.line = *line;
                // outer_scope is a live pointer back to this FnComp, so a
                // self-recursive call inside body needs "name" registered as
                // a local *before* compiling body, so resolve_upval can find
                // it. That's only safe because of boxing: an empty box is
                // created up front and registered now, body captures that
                // box by reference if it self-recurses, and only afterward
                // does the actual closure value get written into the box —
                // so the recursive call sees a real closure once it runs,
                // never the empty placeholder. Without boxing (the `else`
                // arm) there's no such placeholder to capture, so a
                // non-recursive LocalFunc just gets Closure written directly.
                let outer = Some(std::ptr::from_mut::<FnComp>(self));
                let r = self.alloc_reg()?;
                let boxed = self.is_captured(name);
                if boxed {
                    self.emit_load_nil(r);
                    self.box_in_place(r)?;
                }
                self.locals.push(Local { name: name.clone(), reg: r, mutable: *mutable, close: false, boxed, start_pc: self.pc() });
                let proto = compile_fn(body, self.proto.source.clone(), outer, std::rc::Rc::clone(&self.captured), self.depth)?;
                let pi = self.proto.protos.len();
                self.proto.protos.push(proto);
                if boxed {
                    let tmp = self.alloc_reg()?;
                    self.emit(enc_abx(Op::Closure, tmp, pi as u16));
                    self.set_boxed(r, tmp)?;
                    self.free_reg_to(tmp);
                } else {
                    self.emit(enc_abx(Op::Closure, r, pi as u16));
                }
            }

            Stmt::Call(c) => {
                self.line = c.line;
                let base = self.free_reg;
                self.compile_call(c, base, 0, false)?;
                self.free_reg_to(base);
            }

            Stmt::CompoundAssign { target, op, value, line } => {
                self.line = *line;
                let base = self.free_reg;
                let lv = self.resolve_lvalue(target, Self::has_incdec(value, 0))?;
                // An unboxed local's register is both operand and result
                // (`x += 1` is a single AddI); anything else works in a temp.
                let cur = self.load_lvalue(lv)?;
                self.line = *line;
                self.emit_compound_op(*op, cur, value)?;
                self.store_lvalue(lv, cur)?;
                self.free_reg_to(base);
            }

            Stmt::MethodCall(m) => {
                self.line = m.line;
                let base = self.free_reg;
                self.compile_method_call(m, base, 0, false)?;
                self.free_reg_to(base);
            }

            Stmt::Break(line) => {
                self.line = *line;
                let Some(scope) = self.loops.last() else {
                    return Err(err("'break' outside loop or switch", *line));
                };
                let locals_top = scope.locals_top;
                self.emit_closes(locals_top)?;
                let j = self.proto.emit_jump(*line);
                self.loops.last_mut().unwrap().break_jumps.push(j);
            }
            Stmt::Continue(line) => {
                self.line = *line;
                // A switch is transparent to `continue`.
                let Some(i) = self.loops.iter().rposition(|s| !s.switch) else {
                    return Err(err("'continue' outside loop", *line));
                };
                let locals_top = self.loops[i].locals_top;
                self.emit_closes(locals_top)?;
                let j = self.proto.emit_jump(*line);
                self.loops[i].continue_jumps.push(j);
            }
            Stmt::Goto(name, line) => {
                self.line = *line;
                let j = self.proto.emit_jump(*line);
                let closers = self.locals.iter().enumerate()
                    .filter(|(_, l)| l.close)
                    .map(|(i, l)| (i, l.reg, l.boxed))
                    .collect();
                self.pending_gotos.push(PendingGoto {
                    name: name.clone(), jump: j, line: *line,
                    block: self.cur_block(), locals: self.locals_top(),
                    closers, free_reg: self.free_reg,
                });
            }
            Stmt::Label(name, line) => {
                self.line = *line;
                if self.labels.contains_key(name) {
                    return Err(err(format!("label '{name}' already defined in this function"), *line));
                }
                self.labels.insert(name.clone(), LabelInfo {
                    pc: self.pc(), block: self.cur_block(), locals: self.locals_top(),
                });
            }
        }
        Ok(())
    }

    fn assign_target(&mut self, tgt: &Expr, src: u8) -> CResult<()> {
        let reg_top = self.free_reg;
        let lv = self.resolve_lvalue(tgt, false)?;
        self.store_lvalue(lv, src)?;
        self.free_reg_to(reg_top);
        Ok(())
    }

    // Evaluates an assignment target's subexpressions (table, key) once,
    // leaving them in registers/constants for any number of loads and
    // stores. With `copy_locals`, a table or key that is a named local's
    // own register is copied to a temp first, so a later `++` in the
    // right-hand side can't redirect the store.
    fn resolve_lvalue(&mut self, tgt: &Expr, copy_locals: bool) -> CResult<LValue> {
        let top = self.free_reg;
        match tgt {
            Expr::Ident(id) => {
                if let Some(loc) = self.locals.iter().rev().find(|l| l.name == id.name) {
                    if !loc.mutable { return Err(Self::immutable_err(&id.name, id.line)); }
                    Ok(if loc.boxed { LValue::Boxed(loc.reg) } else { LValue::Local(loc.reg) })
                } else if let Some((uv, boxed)) = self.resolve_upval(&id.name) {
                    if !self.upvals[uv as usize].mutable { return Err(Self::immutable_err(&id.name, id.line)); }
                    Ok(if boxed { LValue::UpvalCell(uv) } else { LValue::Upval(uv) })
                } else {
                    Ok(LValue::Global(self.const_str(&id.name) as u16))
                }
            }
            Expr::Field { table, field, line } => {
                self.line = *line;
                let tr = self.lvalue_operand(table, top, copy_locals)?;
                Ok(match self.field_key(field) {
                    Some(ki) => LValue::Field(tr, ki),
                    None => LValue::Index(tr, self.rk_str(field)?),
                })
            }
            Expr::Index { table, key, line } => {
                self.line = *line;
                let tr = self.lvalue_operand(table, top, copy_locals)?;
                if let Expr::String(s, _) = &**key
                    && let Some(ki) = self.field_key(s) {
                        self.compile_expr(key)?;
                        return Ok(LValue::Field(tr, ki));
                    }
                let ke = self.compile_expr(key)?;
                let mut kr = self.emit_rk(ke)? as u8;
                // RK constants have RK_BIT set, so they never compare below top.
                if copy_locals && kr < top {
                    let t = self.alloc_reg()?;
                    self.emit_move(t, kr);
                    kr = t;
                }
                Ok(LValue::Index(tr, kr))
            }
            other => Err(err("invalid assignment target", other.line())),
        }
    }

    fn lvalue_operand(&mut self, e: &Expr, top: u8, copy_locals: bool) -> CResult<u8> {
        let te = self.compile_expr(e)?;
        let r = self.emit_to_reg(te, None)?;
        if copy_locals && r < top {
            let t = self.alloc_reg()?;
            self.emit_move(t, r);
            return Ok(t);
        }
        Ok(r)
    }

    // Current value of `lv`: an unboxed local is read in place, anything
    // else lands in a fresh temp (the top register).
    fn load_lvalue(&mut self, lv: LValue) -> CResult<u8> {
        if let LValue::Local(r) = lv { return Ok(r); }
        let d = self.alloc_reg()?;
        match lv {
            LValue::Local(_) => unreachable!(),
            LValue::Boxed(b) => self.unbox_into(d, b)?,
            LValue::Upval(u) => { self.emit(enc_abc(Op::GetUpval, d, u, 0)); }
            LValue::UpvalCell(u) => { self.emit(enc_abc(Op::GetUpvalCell, d, u, 0)); }
            LValue::Global(k) => { self.emit(enc_abx(Op::GetGlobal, d, k)); }
            LValue::Field(t, k) => { self.emit(enc_abc(Op::GetField, d, t, k)); }
            LValue::Index(t, k) => { self.emit(enc_abc(Op::GetTable, d, t, k)); }
        }
        Ok(d)
    }

    fn store_lvalue(&mut self, lv: LValue, src: u8) -> CResult<()> {
        match lv {
            LValue::Local(r) => if r != src { self.emit_move(r, src); },
            LValue::Boxed(b) => self.set_boxed(b, src)?,
            LValue::Upval(u) => { self.emit(enc_abc(Op::SetUpval, src, u, 0)); }
            LValue::UpvalCell(u) => { self.emit(enc_abc(Op::SetUpvalCell, src, u, 0)); }
            LValue::Global(k) => { self.emit(enc_abx(Op::SetGlobal, src, k)); }
            LValue::Field(t, k) => { self.emit(enc_abc(Op::SetField, t, k, src)); }
            LValue::Index(t, k) => { self.emit(enc_abc(Op::SetTable, t, k, src)); }
        }
        Ok(())
    }

    // `R[cur] = R[cur] op rhs` for a compound assignment.
    fn emit_compound_op(&mut self, op: Binop, cur: u8, rhs: &Expr) -> CResult<()> {
        if op == Binop::Concat {
            // Concat reads a contiguous run: the current value, then rhs.
            let s = if cur + 1 == self.free_reg { cur } else {
                let s = self.alloc_reg()?;
                self.emit_move(s, cur);
                s
            };
            let e = self.compile_expr(rhs)?;
            self.emit_to_reg(e, Some(s + 1))?;
            self.free_reg = s + 2;
            self.emit(enc_abc(Op::Concat, cur, s, s + 1));
            return Ok(());
        }
        if let (Binop::Add | Binop::Sub, Some(imm)) = (op, Self::lit_i8(rhs)) {
            // The literal still compiles (depth parity) but emits nothing.
            self.compile_expr(rhs)?;
            let vm_op = if op == Binop::Add { Op::AddI } else { Op::SubI };
            self.emit(enc_abc(vm_op, cur, cur, imm as u8));
            return Ok(());
        }
        let re = self.compile_expr(rhs)?;
        let rrk = self.emit_rk(re)?;
        self.emit(enc_abc(Self::arith_op(op), cur, cur, rrk as u8));
        Ok(())
    }

    // Whether evaluating `e` can write an unboxed local of this frame —
    // only `++`/`--` can (nested function bodies reach locals solely
    // through boxes). Errs toward true past the depth budget.
    fn has_incdec(e: &Expr, depth: u32) -> bool {
        if depth >= MAX_DEPTH { return true; }
        let d = depth + 1;
        let args = |a: &Args| match a {
            Args::Exprs(v) => v.iter().any(|e| Self::has_incdec(e, d)),
            Args::String(_) => false,
        };
        match e {
            Expr::IncrDecr { .. } => true,
            Expr::Nil(_) | Expr::True(_) | Expr::False(_) | Expr::Int(..) | Expr::Float(..)
            | Expr::String(..) | Expr::Vararg(_) | Expr::Ident(_) | Expr::Function(_) => false,
            Expr::Index { table, key, .. } => Self::has_incdec(table, d) || Self::has_incdec(key, d),
            Expr::Field { table, .. } => Self::has_incdec(table, d),
            Expr::Unop { operand, .. } => Self::has_incdec(operand, d),
            Expr::Binop { .. } => {
                let mut e = e;
                while let Expr::Binop { lhs, rhs, .. } = e {
                    if Self::has_incdec(rhs, d) { return true; }
                    e = lhs;
                }
                Self::has_incdec(e, d)
            }
            Expr::Paren(e) => Self::has_incdec(e, d),
            Expr::Concat { parts, .. } | Expr::Interp { parts, .. } => parts.iter().any(|p| Self::has_incdec(p, d)),
            Expr::Call(c) => Self::has_incdec(&c.callee, d) || args(&c.args),
            Expr::MethodCall(m) => Self::has_incdec(&m.receiver, d) || args(&m.args),
            Expr::Table(tc) => Self::table_has_incdec(tc, d),
            Expr::Ternary { cond, then, else_, .. } =>
                Self::has_incdec(cond, d) || Self::has_incdec(then, d) || Self::has_incdec(else_, d),
        }
    }

    fn table_has_incdec(tc: &TableConstructor, depth: u32) -> bool {
        tc.fields.iter().any(|f| match f {
            TableField::Indexed { key, val } => Self::has_incdec(key, depth) || Self::has_incdec(val, depth),
            TableField::Named { val, .. } | TableField::Positional(val) => Self::has_incdec(val, depth),
        })
    }

    fn arith_op(op: Binop) -> Op {
        match op {
            Binop::Add => Op::Add, Binop::Sub => Op::Sub,
            Binop::Mul => Op::Mul, Binop::Div => Op::Div,
            Binop::IDiv=> Op::IDiv,Binop::Mod => Op::Mod,
            Binop::Pow => Op::Pow,
            Binop::BAnd=> Op::BAnd,Binop::BOr => Op::BOr,
            Binop::BXor=> Op::BXor,Binop::Shl => Op::Shl,
            Binop::Shr => Op::Shr,
            _ => unreachable!("not an arithmetic operator: {op:?}"),
        }
    }

    fn compile_expr(&mut self, expr: &Expr) -> CResult<Expr2> {
        if self.depth >= MAX_DEPTH {
            return Err(err("chunk too deeply nested", expr.line()));
        }
        self.depth += 1;
        let r = self.compile_expr_inner(expr);
        self.depth -= 1;
        r
    }

    fn compile_expr_inner(&mut self, expr: &Expr) -> CResult<Expr2> {
        let line = expr.line();
        self.line = line;
        match expr {
            Expr::Nil(_)   => Ok(Expr2 { kind: ExprKind::Nil }),
            Expr::True(_)  => Ok(Expr2 { kind: ExprKind::True }),
            Expr::False(_) => Ok(Expr2 { kind: ExprKind::False }),
            Expr::Int(n, _)   => Ok(Expr2 { kind: ExprKind::IntK(*n) }),
            Expr::Float(f, _) => Ok(Expr2 { kind: ExprKind::FloatK(*f) }),
            Expr::String(s, _) => {
                let ki = self.const_str(s);
                Ok(Expr2 { kind: ExprKind::K(ki) })
            }
            Expr::Ident(id) => {
                if let Some((r, boxed)) = self.resolve_local(&id.name) {
                    if boxed {
                        let dst = self.alloc_reg()?;
                        self.unbox_into(dst, r)?;
                        Ok(Expr2::reg(dst))
                    } else {
                        Ok(Expr2 { kind: ExprKind::Reg(r) })
                    }
                } else if let Some((uv, boxed)) = self.resolve_upval(&id.name) {
                    if boxed {
                        let dst = self.alloc_reg()?;
                        self.emit(enc_abc(Op::GetUpvalCell, dst, uv, 0));
                        Ok(Expr2::reg(dst))
                    } else {
                        Ok(Expr2 { kind: ExprKind::Upval(uv) })
                    }
                } else {
                    let ki = self.const_str(&id.name);
                    Ok(Expr2 { kind: ExprKind::Global(ki) })
                }
            }
            Expr::Vararg(l) => {
                self.check_vararg(*l)?;
                let r = self.alloc_reg()?;
                self.emit(enc_abc(Op::Vararg, r, 2, 0));
                Ok(Expr2::reg(r))
            }
            Expr::Unop { op, operand, line } => {
                self.line = *line;
                let e = self.compile_expr(operand)?;
                let r = self.emit_to_reg(e, None)?;
                // When the operand landed in a scratch register (anything
                // that isn't a named local's slot), the result can reuse it —
                // same convention Expr::Field uses — instead of allocating a
                // fresh register and then freeing the result slot by mistake.
                let dst = if matches!(e.kind, ExprKind::Reg(_)) { self.alloc_reg()? } else { r };
                let instr = match op {
                    Unop::Neg  => enc_abc(Op::Unm,  dst, r, 0),
                    Unop::Not  => enc_abc(Op::Not,  dst, r, 0),
                    Unop::Len  => enc_abc(Op::Len,  dst, r, 0),
                    Unop::BNot => enc_abc(Op::BNot, dst, r, 0),
                };
                self.emit(instr);
                Ok(Expr2::reg(dst))
            }
            Expr::Binop { op, lhs, rhs, line } => self.compile_binop(*op, lhs, rhs, *line),
            // Calls and `...` compiled as a plain expression yield one value.
            Expr::Paren(e) => self.compile_expr(e),
            Expr::Concat { parts, line } | Expr::Interp { parts, line } => {
                let op = if matches!(expr, Expr::Interp { .. }) { Op::Interp } else { Op::Concat };
                self.line = *line;
                let base = self.free_reg;
                for (i, p) in parts.iter().enumerate() {
                    let slot = base + i as u8;
                    self.free_reg = slot;
                    let e = self.compile_expr(p)?;
                    // to_reg reserves the slot: a part that is already a
                    // register (a local) is moved up without alloc_reg, so
                    // nothing else would raise max_regs to cover it.
                    if !matches!(e.kind, ExprKind::Reg(r) if r == slot) {
                        self.free_reg = slot;
                        self.emit_to_reg(e, Some(slot))?;
                    }
                    self.free_reg = slot + 1;
                }
                let top = base + parts.len() as u8 - 1;
                let dst = base;
                self.emit(enc_abc(op, dst, base, top));
                self.free_reg = base + 1;
                Ok(Expr2::reg(dst))
            }
            Expr::Function(body) => {
                let outer = Some(std::ptr::from_mut::<FnComp>(self));
                let proto = compile_fn(body, self.proto.source.clone(), outer, std::rc::Rc::clone(&self.captured), self.depth)?;
                let pi = self.proto.protos.len();
                self.proto.protos.push(proto);
                let r = self.alloc_reg()?;
                self.emit(enc_abx(Op::Closure, r, pi as u16));
                Ok(Expr2::reg(r))
            }
            Expr::Table(tc) => self.compile_table(tc),
            Expr::Field { table, field, line } => {
                self.line = *line;
                let te = self.compile_expr(table)?;
                let tr = self.emit_to_reg(te, None)?;
                let dst = self.alloc_reg()?;
                match self.field_key(field) {
                    Some(ki) => { self.emit(enc_abc(Op::GetField, dst, tr, ki)); },
                    None => { let fki = self.rk_str(field)?; self.emit(enc_abc(Op::GetTable, dst, tr, fki)); }
                };
                if !matches!(te.kind, ExprKind::Reg(_)) {
                    self.emit_move(tr, dst);
                    self.free_reg = tr + 1;
                    Ok(Expr2::reg(tr))
                } else {
                    Ok(Expr2::reg(dst))
                }
            }
            Expr::Index { table, key, line } => {
                self.line = *line;
                let te = self.compile_expr(table)?;
                let tr = self.emit_to_reg(te, None)?;
                if let Expr::String(s, _) = &**key
                    && let Some(ki) = self.field_key(s) {
                        self.compile_expr(key)?;
                        let dst = self.alloc_reg()?;
                        self.emit(enc_abc(Op::GetField, dst, tr, ki));
                        return Ok(Expr2::reg(dst));
                    }
                let ke = self.compile_expr(key)?;
                let kr = self.emit_rk(ke)?;
                let dst = self.alloc_reg()?;
                self.emit(enc_abc(Op::GetTable, dst, tr, kr as u8));
                Ok(Expr2::reg(dst))
            }
            Expr::Call(c) => {
                self.line = c.line;
                let base = self.free_reg;
                let results = 1;
                self.compile_call(c, base, results, false)?;
                Ok(Expr2::reg(base))
            }
            Expr::MethodCall(m) => {
                self.line = m.line;
                let base = self.free_reg;
                self.compile_method_call(m, base, 1, false)?;
                Ok(Expr2::reg(base))
            }
            Expr::Ternary { cond, then, else_, line } => {
                self.line = *line;
                let base = self.free_reg;
                let else_jump = self.emit_cond_test(cond)?;

                let dst = base;
                let te = self.compile_expr(then)?;
                let tr = self.emit_to_reg(te, Some(dst))?;
                if tr != dst { self.emit_move(dst, tr); }
                self.free_reg = dst + 1;
                let end_jump = self.proto.emit_jump(*line);

                for j in else_jump { self.patch_here(j)?; }
                self.free_reg = dst;
                let ee = self.compile_expr(else_)?;
                let er = self.emit_to_reg(ee, Some(dst))?;
                if er != dst { self.emit_move(dst, er); }
                self.free_reg = dst + 1;

                self.patch_here(end_jump)?;
                Ok(Expr2::reg(dst))
            }
            Expr::IncrDecr { target, delta, prefix, line } => {
                self.line = *line;
                // The target's subexpressions are evaluated once for both
                // the read and the write-back.
                let lv = self.resolve_lvalue(target, false)?;
                let cur = self.load_lvalue(lv)?;
                let vm_op = if *delta >= 0 { Op::AddI } else { Op::SubI };
                let result = if let LValue::Local(r) = lv {
                    // Bumped in place; postfix keeps a copy of the old value.
                    let old = if *prefix { r } else {
                        let o = self.alloc_reg()?;
                        self.emit_move(o, r);
                        o
                    };
                    self.emit(enc_abc(vm_op, r, r, 1));
                    old
                } else {
                    let new = self.alloc_reg()?;
                    self.emit(enc_abc(vm_op, new, cur, 1));
                    self.store_lvalue(lv, new)?;
                    if *prefix { new } else { cur }
                };
                Ok(Expr2::reg(result))
            }
        }
    }

    // Small integer literal usable as an 8-bit immediate operand.
    fn lit_i8(e: &Expr) -> Option<i8> {
        match e {
            Expr::Int(n, _) if *n >= i64::from(i8::MIN) && *n <= i64::from(i8::MAX) => Some(*n as i8),
            _ => None,
        }
    }

    // Literal AST nodes compile to constants; the immediate ops want a
    // register on the other side, so a literal/literal pair keeps the
    // generic RK form (no register load is emitted for it).
    fn is_lit(e: &Expr) -> bool {
        matches!(e, Expr::Nil(_) | Expr::True(_) | Expr::False(_)
            | Expr::Int(..) | Expr::Float(..) | Expr::String(..))
    }

    // `x <op> k` / `k <op> x` with a small literal: emits the immediate
    // compare (the caller emits the fused Jmp). Operand order is preserved:
    // the register side is compiled exactly where the generic path would
    // evaluate it.
    fn emit_cmp_imm(&mut self, op: Binop, lhs: &Expr, rhs: &Expr,
                    sense: u8) -> CResult<Option<()>> {
        // (source op, literal side) -> (immediate op, register side is lhs)
        let (i_op, reg_on_left) = match (op, Self::lit_i8(rhs), Self::lit_i8(lhs)) {
            (Binop::Lt, Some(_), _) if !Self::is_lit(lhs) => (Op::LtI, true),
            (Binop::Lt, _, Some(_)) if !Self::is_lit(rhs) => (Op::GtI, false),
            (Binop::Le, Some(_), _) if !Self::is_lit(lhs) => (Op::LeI, true),
            (Binop::Le, _, Some(_)) if !Self::is_lit(rhs) => (Op::GeI, false),
            (Binop::Gt, Some(_), _) if !Self::is_lit(lhs) => (Op::GtI, true),
            (Binop::Gt, _, Some(_)) if !Self::is_lit(rhs) => (Op::LtI, false),
            (Binop::Ge, Some(_), _) if !Self::is_lit(lhs) => (Op::GeI, true),
            (Binop::Ge, _, Some(_)) if !Self::is_lit(rhs) => (Op::LeI, false),
            (Binop::Eq | Binop::Ne, Some(_), _) if !Self::is_lit(lhs) => (Op::EqI, true),
            (Binop::Eq | Binop::Ne, _, Some(_)) if !Self::is_lit(rhs) => (Op::EqI, false),
            _ => return Ok(None),
        };
        let (reg_src, lit_src) = if reg_on_left { (lhs, rhs) } else { (rhs, lhs) };
        let imm = Self::lit_i8(lit_src).unwrap();
        // The literal side still goes through compile_expr so its depth
        // check runs exactly as the generic path's would.
        if reg_on_left {
            let e = self.compile_expr(reg_src)?;
            let r = self.emit_to_reg(e, None)?;
            self.compile_expr(lit_src)?;
            self.emit(enc_abc(i_op, sense, r, imm as u8));
        } else {
            self.compile_expr(lit_src)?;
            let e = self.compile_expr(reg_src)?;
            let r = self.emit_to_reg(e, None)?;
            self.emit(enc_abc(i_op, sense, r, imm as u8));
        }
        Ok(Some(()))
    }

    fn compile_binop(&mut self, op: Binop, lhs: &Expr, rhs: &Expr, line: u32) -> CResult<Expr2> {
        self.line = line;

        if op == Binop::And || op == Binop::Or {
            return self.compile_logical(op, lhs, rhs, line);
        }

        if Self::is_arith(op) {
            return self.compile_arith_chain(op, lhs, rhs);
        }

        let temp_base = self.free_reg;

        let invert = matches!(op, Binop::Ne);
        if self.emit_cmp_imm(op, lhs, rhs, u8::from(!invert))?.is_some() {
            self.free_reg = temp_base;
            let dst = self.alloc_reg()?;
            return self.emit_bool_from_cmp(dst, line);
        }

        let le = self.compile_expr(lhs)?;
        let lrk = self.emit_rk(le)?;
        let re = self.compile_expr(rhs)?;
        let rrk = self.emit_rk(re)?;

        self.free_reg = temp_base;
        let dst = self.alloc_reg()?;

        match op {
            Binop::Eq  => {
                self.emit(enc_abc(Op::Eq, 1, lrk as u8, rrk as u8));
                self.emit_bool_from_cmp(dst, line)
            }
            Binop::Ne  => {
                self.emit(enc_abc(Op::Eq, 0, lrk as u8, rrk as u8));
                self.emit_bool_from_cmp(dst, line)
            }
            Binop::Lt  => {
                self.emit(enc_abc(Op::Lt, 1, lrk as u8, rrk as u8));
                self.emit_bool_from_cmp(dst, line)
            }
            Binop::Le  => {
                self.emit(enc_abc(Op::Le, 1, lrk as u8, rrk as u8));
                self.emit_bool_from_cmp(dst, line)
            }
            Binop::Gt  => {
                self.emit(enc_abc(Op::Lt, 1, rrk as u8, lrk as u8));
                self.emit_bool_from_cmp(dst, line)
            }
            Binop::Ge  => {
                self.emit(enc_abc(Op::Le, 1, rrk as u8, lrk as u8));
                self.emit_bool_from_cmp(dst, line)
            }
            _ => unreachable!("not a comparison: {op:?}"),
        }
    }

    fn is_arith(op: Binop) -> bool {
        !matches!(op, Binop::And | Binop::Or | Binop::Concat
            | Binop::Eq | Binop::Ne | Binop::Lt | Binop::Le | Binop::Gt | Binop::Ge)
    }

    // Left-associative chains (`a + b - c`, `a and b or c`) nest down the
    // left operand. They're compiled by a loop over that spine, so a long
    // chain costs neither native stack nor nesting depth (Lua accepts them).
    // Every link starts with the same free register, as the recursive form
    // would.
    fn compile_arith_chain(&mut self, op: Binop, lhs: &Expr, rhs: &Expr) -> CResult<Expr2> {
        let mut spine = vec![(op, lhs, rhs)];
        let mut leaf = lhs;
        while let Expr::Binop { op, lhs, rhs, .. } = leaf {
            if !Self::is_arith(*op) { break; }
            spine.push((*op, lhs, rhs));
            leaf = lhs;
        }
        let temp_base = self.free_reg;
        let mut acc = self.compile_expr(leaf)?;
        for &(op, lhs, rhs) in spine.iter().rev() {
            // `x + k` / `x - k` with a small literal: one immediate op, no RK
            // constant. The literal rhs still compiles (depth check parity)
            // but materializes nothing.
            let imm = if matches!(op, Binop::Add | Binop::Sub) && !Self::is_lit(lhs) {
                Self::lit_i8(rhs)
            } else { None };
            let dst = if let Some(k) = imm {
                let lreg = self.emit_to_reg(acc, None)?;
                self.compile_expr(rhs)?;
                self.free_reg = temp_base;
                let dst = self.alloc_reg()?;
                let vm_op = if op == Binop::Add { Op::AddI } else { Op::SubI };
                self.emit(enc_abc(vm_op, dst, lreg, k as u8));
                dst
            } else {
                let lrk = self.emit_rk(acc)?;
                let re = self.compile_expr(rhs)?;
                let rrk = self.emit_rk(re)?;
                self.free_reg = temp_base;
                let dst = self.alloc_reg()?;
                self.emit(enc_abc(Self::arith_op(op), dst, lrk as u8, rrk as u8));
                dst
            };
            acc = Expr2::reg(dst);
        }
        Ok(acc)
    }

    // The comparison opcode's A=1 makes it skip the following JMP when the
    // condition is FALSE; the JMP (taken on TRUE) lands past the false-case
    // LoadBool, so both paths converge with dst set correctly.
    fn emit_bool_from_cmp(&mut self, dst: u8, line: u32) -> CResult<Expr2> {
        let to_true = self.proto.emit_jump(line);
        self.emit(enc_abc(Op::LoadBool, dst, 0, 1));
        self.patch_here(to_true)?;
        self.emit(enc_abc(Op::LoadBool, dst, 1, 0));
        Ok(Expr2::reg(dst))
    }

    fn compile_logical(&mut self, op: Binop, lhs: &Expr, rhs: &Expr, line: u32) -> CResult<Expr2> {
        // Looped over the left spine like compile_arith_chain.
        let mut spine = vec![(op, rhs, line)];
        let mut leaf = lhs;
        while let Expr::Binop { op: op @ (Binop::And | Binop::Or), lhs, rhs, line } = leaf {
            spine.push((*op, rhs, *line));
            leaf = lhs;
        }
        let base = self.free_reg;
        let mut le = self.compile_expr(leaf)?;
        for &(op, rhs, line) in spine.iter().rev() {
            let lr = self.emit_to_reg(le, Some(base))?;
            if self.free_reg <= lr { self.free_reg = lr + 1; }

            let want_c: u8 = if op == Binop::Or { 1 } else { 0 };
            self.emit(enc_abc(Op::TestSet, base, lr, want_c));
            let skip = self.proto.emit_jump(line);
            self.free_reg_to(base);

            let re = self.compile_expr(rhs)?;
            let rr = self.emit_to_reg(re, Some(base))?;
            if rr != base { self.emit_move(base, rr); }

            self.patch_here(skip)?;
            self.free_reg = base + 1;
            le = Expr2::reg(base);
        }
        Ok(le)
    }

    fn compile_table(&mut self, tc: &TableConstructor) -> CResult<Expr2> {
        self.line = tc.line;
        let dst = self.alloc_reg()?;
        let arr_hint = tc.fields.iter().filter(|f| matches!(f, TableField::Positional(_))).count();
        let hash_hint = tc.fields.len() - arr_hint;
        self.emit(enc_abc(Op::NewTable, dst, arr_hint.min(255) as u8, hash_hint.min(255) as u8));

        let mut arr_idx: usize = 0;
        let field_base = self.free_reg;
        let nfields = tc.fields.len();
        // SetList's C operand is the 1-based batch number in a u8, so the
        // array part can't exceed 255 batches of 50.
        let arr_total = tc.fields.iter().filter(|f| matches!(f, TableField::Positional(_))).count();
        if arr_total > 255 * 50 {
            return Err(err("table constructor too large", tc.line));
        }
        // Like Lua, `...` or a call as the very last field contributes every
        // value it produces (SetList b=0 reads up to frame.top).
        let mut open_tail = false;

        for (fi, field) in tc.fields.iter().enumerate() {
            match field {
                TableField::Named { key, val, line } => {
                    self.line = *line;
                    let ve = self.compile_expr(val)?;
                    let vr = self.emit_rk(ve)?;
                    match self.field_key(key) {
                        Some(ki) => { self.emit(enc_abc(Op::SetField, dst, ki, vr as u8)); },
                        None => { let fki = self.rk_str(key)?; self.emit(enc_abc(Op::SetTable, dst, fki, vr as u8)); }
                    };
                }
                TableField::Indexed { key, val } => {
                    if let Expr::String(s, _) = key
                        && let Some(ki) = self.field_key(s) {
                            self.compile_expr(key)?;
                            let ve = self.compile_expr(val)?;
                            let vr = self.emit_rk(ve)?;
                            self.emit(enc_abc(Op::SetField, dst, ki, vr as u8));
                            continue;
                        }
                    let ke = self.compile_expr(key)?;
                    let kr = self.emit_rk(ke)?;
                    let ve = self.compile_expr(val)?;
                    let vr = self.emit_rk(ve)?;
                    self.emit(enc_abc(Op::SetTable, dst, kr as u8, vr as u8));
                }
                TableField::Positional(val) => {
                    arr_idx += 1;
                    let slot = field_base + ((arr_idx - 1) % 50) as u8;
                    let is_last = fi + 1 == nfields;
                    match val {
                        Expr::Vararg(_) if is_last => {
                            self.check_vararg(tc.line)?;
                            self.reserve(slot as usize + 1)?;
                            self.emit(enc_abc(Op::Vararg, slot, 0, 0));
                            open_tail = true;
                        }
                        Expr::Call(c) if is_last => { self.compile_call(c, slot, MULTRET, false)?; open_tail = true; }
                        Expr::MethodCall(m) if is_last => { self.compile_method_call(m, slot, MULTRET, false)?; open_tail = true; }
                        _ => {
                            let ve = self.compile_expr(val)?;
                            self.emit_to_reg(ve, Some(slot))?;
                            self.free_reg = slot + 1;
                        }
                    }
                    if !open_tail && arr_idx.is_multiple_of(50) {
                        let c = (arr_idx / 50) as u8;
                        self.emit(enc_abc(Op::SetList, dst, 50, c));
                        self.free_reg_to(field_base);
                    }
                }
            }
        }
        let rem = arr_idx % 50;
        if open_tail {
            let c = ((arr_idx - 1) / 50 + 1) as u8;
            self.emit(enc_abc(Op::SetList, dst, 0, c));
            self.free_reg_to(field_base);
        } else if rem > 0 {
            let c = (arr_idx / 50 + 1) as u8;
            self.emit(enc_abc(Op::SetList, dst, rem as u8, c));
            self.free_reg_to(field_base);
        }

        Ok(Expr2::reg(dst))
    }

    // Callee at `base`, args above it, results land back at `base`. `tail`
    // emits TailCall instead: the frame is reused, so the caller's
    // expected_results (not nresults) governs where results go.
    fn compile_call(&mut self, c: &CallExpr, base: u8, nresults: u8, tail: bool) -> CResult<()> {
        let ce = self.compile_expr(&c.callee)?;
        self.emit_to_reg(ce, Some(base))?;
        self.free_reg = base + 1;

        let (nargs, is_variable) = self.push_args(&c.args, base + 1)?;
        let b = if is_variable { 0 } else { nargs + 1 };
        self.emit_call(base, b, nresults, tail)
    }

    // Method at `base`, receiver at `base+1` (the implicit first arg), so the
    // results land at `base` exactly like compile_call. SelfOp fuses the
    // receiver move and the method lookup into one instruction.
    fn compile_method_call(&mut self, m: &MethodCallExpr, base: u8, nresults: u8, tail: bool) -> CResult<()> {
        if let Some(ki) = self.field_key(&m.method) {
            let re = self.compile_expr(&m.receiver)?;
            let rr = self.emit_to_reg(re, None)?;
            self.reserve(base as usize + 2)?;
            self.emit(enc_abc(Op::SelfOp, base, rr, ki));
        } else {
            let re = self.compile_expr(&m.receiver)?;
            self.emit_to_reg(re, Some(base + 1))?;
            let fki = self.rk_str(&m.method)?;
            self.emit(enc_abc(Op::GetTable, base, base + 1, fki));
        }
        self.free_reg = base + 2;

        let (nargs, is_variable) = self.push_args(&m.args, base + 2)?;
        let b = if is_variable { 0 } else { nargs + 2 };
        self.emit_call(base, b, nresults, tail)
    }

    fn emit_call(&mut self, base: u8, b: u8, nresults: u8, tail: bool) -> CResult<()> {
        if tail {
            self.emit(enc_abc(Op::TailCall, base, b, 0));
            self.free_reg = base + 1;
            return Ok(());
        }
        if nresults == MULTRET {
            self.emit(enc_abc(Op::Call, base, b, 0));
            self.free_reg = base + 1;
        } else {
            self.reserve(base as usize + nresults as usize)?;
            self.emit(enc_abc(Op::Call, base, b, nresults + 1));
            self.free_reg = base + nresults;
        }
        Ok(())
    }

    // `is_variable` means the last argument was `...` or a call: the VM then
    // reads frame.top (set by Vararg b=0 / Call c=0) for the real arg count.
    fn push_args(&mut self, args: &Args, arg_base: u8) -> CResult<(u8, bool)> {
        self.free_reg = arg_base;
        match args {
            Args::Exprs(exprs) => {
                let n = exprs.len();
                if n == 0 { return Ok((0, false)); }
                if arg_base as usize + n > MAX_REGS as usize { return Err(err("too many arguments", self.line)); }
                let variable = matches!(exprs[n - 1], Expr::Vararg(_) | Expr::Call(_) | Expr::MethodCall(_));
                let fixed = if variable { n - 1 } else { n };
                for (i, e) in exprs[..fixed].iter().enumerate() {
                    let slot = arg_base + i as u8;
                    let ev = self.compile_expr(e)?;
                    self.emit_to_reg(ev, Some(slot))?;
                    self.free_reg = slot + 1;
                }
                if !variable { return Ok((n as u8, false)); }
                let slot = arg_base + fixed as u8;
                match &exprs[n - 1] {
                    Expr::Vararg(_) => { self.check_vararg(self.line)?; self.emit(enc_abc(Op::Vararg, slot, 0, 0)); }
                    Expr::Call(c) => self.compile_call(c, slot, MULTRET, false)?,
                    Expr::MethodCall(m) => self.compile_method_call(m, slot, MULTRET, false)?,
                    _ => unreachable!(),
                }
                Ok((fixed as u8, true))
            }
            Args::String(s) => {
                let ki = self.const_str(s);
                self.reserve(arg_base as usize + 1)?;
                self.emit(enc_abx(Op::LoadK, arg_base, ki as u16));
                self.free_reg = arg_base + 1;
                Ok((1, false))
            }
        }
    }
}

#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, reason = "bytecode operands are range-checked (reserve, MAX_RK_CONSTS, jump and constant limits) before or right after encoding; an out-of-range function fails to compile")]
fn compile_fn(body: &FuncBody, source: Option<String>, outer: Option<*mut FnComp>, captured: std::rc::Rc<Captures>, depth: u32) -> CResult<Proto> {
    let mut fc = FnComp::new(source, outer, captured, depth, body.vararg);
    if body.params.len() > MAX_REGS as usize {
        return Err(err("too many parameters", body.line));
    }
    fc.proto.params = body.params.len() as u8;
    fc.proto.is_vararg = body.vararg;

    // Two passes: the calling convention places every argument into its
    // register before the function body runs at all, so free_reg must
    // reflect all of them before any box_in_place scratch allocation — boxing
    // param i while param i+1's register is still "unclaimed" from the
    // compiler's perspective would let the scratch table clobber param i+1's
    // live incoming value.
    let mut param_regs = Vec::with_capacity(body.params.len());
    for p in &body.params {
        param_regs.push(fc.push_local(p, true)?);
    }
    for (p, r) in body.params.iter().zip(param_regs) {
        if fc.is_captured(p) { fc.box_in_place(r)?; }
    }

    fc.compile_block(&body.body)?;

    // The implicit return must precede any goto stubs: a stub is only
    // reachable through its patched jump, so it has to live past the point
    // where normal fall-through exits the function.
    if fc.proto.code.last().map(|&i| iop(i)) != Some(Op::Return as u8) {
        fc.emit(enc_abc(Op::Return, 0, 1, 0));
    }

    // Resolve gotos now that every label is known. A goto may only reach a
    // label visible from its block (Lua's scoping rule) and may not enter
    // the scope of a local declared after the label. When the jump leaves
    // the scope of <close> locals, it is retargeted at a stub appended here
    // that runs their close() calls before jumping on to the label.
    let gotos = std::mem::take(&mut fc.pending_gotos);
    for g in &gotos {
        match fc.labels.get(&g.name).cloned() {
            Some(l) => {
                if !fc.label_visible(&l, g.block) {
                    return Err(err(format!("no visible label '{}' for goto", g.name), g.line));
                }
                if l.locals > g.locals {
                    return Err(err(format!("goto '{}' jumps into the scope of a local", g.name), g.line));
                }
                let leavers: Vec<(u8, bool)> = g.closers.iter()
                    .filter(|(i, _, _)| *i >= l.locals)
                    .map(|(_, r, b)| (*r, *b))
                    .collect();
                if leavers.is_empty() {
                    fc.patch(g.jump, l.pc)?;
                } else {
                    let stub = fc.pc();
                    fc.patch(g.jump, stub)?;
                    let saved_free = fc.free_reg;
                    let saved_line = fc.line;
                    fc.free_reg = g.free_reg;
                    fc.line = g.line;
                    for (reg, boxed) in leavers.into_iter().rev() {
                        fc.emit_close_one(reg, boxed)?;
                        fc.free_reg = g.free_reg;
                    }
                    fc.free_reg = saved_free;
                    fc.line = saved_line;
                    fc.emit_back(Op::Jmp, 0, l.pc)?;
                }
            }
            None => return Err(err(format!("no visible label '{}' for goto", g.name), g.line)),
        }
    }

    // A conditional at the tail can jump one past the last instruction
    // (e.g. `if x { return }` at function end). The VM no longer bounds-checks
    // pc per instruction, so such a proto needs a real Return to land on.
    let needs_tail = fc.proto.code.iter().enumerate().any(|(i, &instr)| {
        matches!(Op::from_u8(iop(instr)),
            Some(Op::Jmp) | Some(Op::ForPrep) | Some(Op::ForLoop) | Some(Op::TForLoop))
            && i as i32 + 1 + isbx(instr) == fc.proto.code.len() as i32
    });
    if needs_tail {
        fc.emit(enc_abc(Op::Return, 0, 1, 0));
    }

    // Bx and upvalue operands are 16 and 8 bits wide; anything past that
    // would have been silently truncated at emit time.
    if fc.proto.consts.len() > u16::MAX as usize + 1 {
        return Err(err("too many constants", body.line));
    }
    if fc.proto.protos.len() > u16::MAX as usize + 1 {
        return Err(err("too many nested functions", body.line));
    }
    if fc.upvals.len() > u8::MAX as usize + 1 {
        return Err(err("too many upvalues", body.line));
    }

    fc.proto.global_cache.resize(fc.proto.consts.len(), std::cell::Cell::new((0, 0, 0)));
    fc.proto.field_cache.resize(2 * fc.proto.code.len(), std::cell::Cell::new(0));
    fc.proto.kvals = fc.proto.consts.iter().map(|c| {
        use crate::value::{Value, INLINE_INT_MIN, INLINE_INT_MAX};
        match c {
            Const::Nil => Value::nil().raw_bits(),
            Const::Bool(b) => Value::bool(*b).raw_bits(),
            Const::Int(n) if (INLINE_INT_MIN..=INLINE_INT_MAX).contains(n) => Value::int(*n).raw_bits(),
            Const::Float(f) => Value::float(*f).raw_bits(),
            _ => crate::chunk::KVAL_UNRESOLVED,
        }
    }).collect();

    fc.proto.upvals = fc.upvals.iter().map(|u| {
        crate::chunk::UpvalDesc { name: u.name.clone(), in_stack: u.in_stack, idx: u.outer_idx }
    }).collect();

    // Locals still live at function end (params, outermost block) get the
    // end of the code as their range end.
    fc.pop_locals_to(0);
    fc.proto.locvars = std::mem::take(&mut fc.locvars);
    fc.proto.line_defined = body.line;

    // The VM sizes each frame's window and scans GC roots by max_regs, and
    // indexes registers unchecked: every register an instruction touches
    // must lie below it.
    debug_assert!(reg_overflow(&fc.proto).is_none(),
        "register {:?} (pc, reg) at or past max_regs {}", reg_overflow(&fc.proto), fc.proto.max_regs);

    Ok(fc.proto)
}

// The first instruction touching a register at or past max_regs, as
// (pc, register). Ranges follow the VM: Call/TailCall arguments and
// results, Concat/Interp operand runs, the four for-loop slots, generic-for
// results at A+4, SetList/Vararg/Return value runs, and the stack slots a
// Closure captures. Variable-length runs (B=0 / C=0 operands) are exempt:
// they may reach past max_regs, and frame.top records how far.
fn reg_overflow(p: &Proto) -> Option<(usize, usize)> {
    use crate::chunk::{ia, ib, ic, ibx, is_rk};
    for (pc, &i) in p.code.iter().enumerate() {
        let Some(op) = Op::from_u8(iop(i)) else { continue };
        let (a, b, c) = (ia(i), ib(i), ic(i));
        let rk = |x: usize| if is_rk(x) { 0 } else { x };
        let top = match op {
            Op::Jmp | Op::TbcPop => 0,
            Op::LoadNil | Op::LoadBool | Op::LoadInt | Op::LoadK | Op::NewTable | Op::GetGlobal
            | Op::SetGlobal | Op::GetUpval | Op::SetUpval | Op::Tbc | Op::NewCell
            | Op::GetUpvalCell | Op::SetUpvalCell | Op::Test => a,
            Op::Move | Op::Unm | Op::BNot | Op::Len | Op::Not | Op::TestSet | Op::AddI | Op::SubI
            | Op::GetField | Op::GetCell | Op::SetCell => a.max(b),
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::IDiv | Op::Mod | Op::Pow | Op::BAnd
            | Op::BOr | Op::BXor | Op::Shl | Op::Shr | Op::GetTable | Op::SetTable => a.max(rk(b)).max(rk(c)),
            Op::SetField => a.max(rk(c)),
            Op::Eq | Op::Lt | Op::Le => rk(b).max(rk(c)),
            Op::LtI | Op::LeI | Op::GtI | Op::GeI | Op::EqI => b,
            Op::SelfOp => (a + 1).max(b),
            Op::Concat | Op::Interp => a.max(c),
            Op::SetList => a + b,
            Op::Call | Op::TailCall => (a + b.saturating_sub(1)).max(a + c.saturating_sub(2)),
            Op::Return | Op::Vararg => if b >= 2 { a + b - 2 } else { 0 },
            Op::ForPrep | Op::ForLoop => a + 3,
            Op::TForCall => a + 3 + c,
            Op::TForLoop => a + 4,
            Op::Closure => p.protos.get(ibx(i)).map_or(a, |inner| {
                inner.upvals.iter().filter(|u| u.in_stack).map(|u| u.idx as usize).fold(a, usize::max)
            }),
        };
        if top >= p.max_regs as usize { return Some((pc, top)); }
    }
    None
}

pub fn compile(block: Block, source: Option<String>) -> CResult<Proto> {
    let line = block.line;
    let chunk_body = FuncBody {
        params: vec![],
        vararg: true,
        body: block,
        line,
    };
    let captured = std::rc::Rc::new(collect_captures(&chunk_body)?);
    let mut proto = compile_fn(&chunk_body, source, None, captured, 0)?;
    proto.is_main = true;
    Ok(proto)
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn disasm(p: &Proto) -> String {
        let mut out = String::new();
        fn dump(p: &Proto, depth: usize, out: &mut String) {
            use crate::chunk::*;
            let pad = "  ".repeat(depth);
            let _ = writeln!(out, "{pad}proto params={} vararg={} regs={} consts={}",
                p.params, p.is_vararg, p.max_regs, p.consts.len());
            for (i, &ins) in p.code.iter().enumerate() {
                let op = Op::from_u8(iop(ins)).map(|o| format!("{o:?}")).unwrap_or_else(|| "?".into());
                let _ = writeln!(out, "{pad}{i:4} {op:10} a={} b={} c={} bx={} sbx={}",
                    ia(ins), ib(ins), ic(ins), ibx(ins), isbx(ins));
            }
            for c in p.protos.iter() { dump(c, depth + 1, out); }
        }
        dump(p, 0, &mut out);
        out
    }

    #[test]
    fn vm_superinstructions_emitted() {
        let (block, errs) = crate::parser::parse("fn f(n) { if n < 2 { return n } return f(n - 1) }");
        assert!(errs.is_empty());
        let proto = compile(block, None).unwrap();
        let dump = disasm(&proto);
        assert!(dump.contains("LtI"), "{dump}");
        assert!(dump.contains("SubI"), "{dump}");
        assert!(dump.contains("TailCall"), "{dump}");
    }

    // Concat parts that are locals are moved into the operand run; those
    // slots must count toward max_regs like any other register.
    #[test]
    fn concat_of_locals_stays_within_max_regs() {
        let src = "let f = fn(c) { for i = 1, 400 { let x = { \"junk\" .. i .. c } } return c }\n\
                   let g = fn(a, b) { return a .. b .. a .. \"!\" }";
        let (block, errs) = crate::parser::parse(src);
        assert!(errs.is_empty());
        let proto = compile(block, None).unwrap();
        for p in &proto.protos {
            assert_eq!(reg_overflow(p), None, "max_regs {}", p.max_regs);
        }
    }

    fn new_cells(src: &str) -> (usize, usize) {
        let (block, errs) = crate::parser::parse(src);
        assert!(errs.is_empty(), "{errs:?}");
        let proto = compile(block, None).unwrap();
        let count = |p: &Proto| p.code.iter().filter(|&&i| iop(i) == Op::NewCell as u8).count();
        (count(&proto), proto.protos.iter().map(count).sum())
    }

    // Boxing is decided per binding: a nested function's own parameter or
    // local named like an outer local doesn't box the outer one.
    #[test]
    fn same_name_in_nested_function_does_not_box_outer_local() {
        let (outer, _) = new_cells(
            "var i = 0\n\
             for j = 1, 10 { var i = j; i += 1 }\n\
             for i = 1, 10 { i += 1 }\n\
             var f = fn(i) { return i }\n\
             var g = fn() { var i = 2; return i }\n\
             fn h() { for i = 1, 2 { } }\n\
             i += 1",
        );
        assert_eq!(outer, 0);
    }

    #[test]
    fn captured_bindings_are_boxed() {
        // The outer `x`, and the loop variable `i` the closure reads.
        let (outer, _) = new_cells(
            "var x = 1\n\
             var f = fn() { return x }\n\
             for i = 1, 3 { var g = fn() { return i } }",
        );
        assert_eq!(outer, 2);
        // Captured two functions down, through a function that never names it.
        let (outer, _) = new_cells("var x = 1\nvar f = fn() { return fn() { return x } }");
        assert_eq!(outer, 1);
        // A parameter captured by a nested function is boxed in its own proto.
        let (outer, inner) = new_cells("var f = fn(p) { return fn() { return p } }");
        assert_eq!((outer, inner), (0, 1));
    }
}
