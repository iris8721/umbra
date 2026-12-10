//! Variable naming for error messages, and tracebacks.

use super::*;

// How a value got its name, for `attempt to ... (kind 'name')` suffixes and
// traceback "in <kind> 'name'" entries.
pub(crate) fn chunk_name(proto: &Proto) -> String {
    match &proto.source {
        Some(name) => name.clone(),
        None => "[string \"...\"]".to_owned(),
    }
}

// The last instruction before `pc` that writes `reg` — Lua's findsetreg.
// A write sitting between a forward jump and its target is conditional, so
// it doesn't count; backward jumps only bound the scan.
#[expect(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, reason = "operands decode from compiler-validated bytecode: counts fit in u8 and jumps stay in the code")]
pub(crate) fn find_set_reg(proto: &Proto, pc: usize, reg: usize) -> Option<usize> {
    let mut set = None;
    let mut jmptarget = 0usize;
    for i in 0..pc.min(proto.code.len()) {
        let instr = proto.code[i];
        let op = Op::from_u8(iop(instr))?;
        let a = ia(instr);
        let writes = match op {
            Op::SelfOp => reg == a || reg == a + 1,
            Op::Call | Op::TailCall => reg >= a,
            Op::Vararg => reg >= a,
            Op::TForCall => reg >= a + 4,
            Op::ForLoop => reg == a || reg == a + 3,
            Op::TForLoop => reg == a + 2,
            Op::SetTable | Op::SetField | Op::SetList | Op::SetGlobal | Op::SetUpval
            | Op::SetCell | Op::SetUpvalCell
            | Op::Jmp | Op::Test | Op::Eq | Op::Lt | Op::Le
            | Op::LtI | Op::LeI | Op::GtI | Op::GeI | Op::EqI
            | Op::ForPrep | Op::Tbc | Op::TbcPop | Op::Return => false,
            _ => reg == a,
        };
        if writes { set = Some(i); }
        if matches!(op, Op::Jmp | Op::ForPrep) {
            let target = (i as i32 + 1 + isbx(instr)) as usize;
            if target <= pc { jmptarget = target; }
        }
        if i < jmptarget { set = None; }
    }
    set
}

// Names the value in `reg` at `pc` — Lua's getobjname: a live local wins,
// otherwise the instruction that last wrote the register says where the
// value came from (global, field, method, upvalue, constant, or another
// local via Move). GetTable with a non-string key names the table operand
// instead, which also unboxes captured locals (key 1 into the cell).
pub(crate) fn reg_name(proto: &Proto, pc: usize, reg: usize) -> Option<(&'static str, String)> {
    for lv in &proto.locvars {
        if lv.reg as usize == reg && (lv.start_pc as usize) <= pc && pc < lv.end_pc as usize {
            return Some(("local", lv.name.clone()));
        }
    }
    let set = find_set_reg(proto, pc, reg)?;
    let instr = proto.code[set];
    let const_str = |i: usize| -> Option<&str> {
        match proto.consts.get(i) { Some(Const::Str(s)) => Some(s.s.as_str()), _ => None }
    };
    match Op::from_u8(iop(instr))? {
        Op::Move => reg_name(proto, set, ib(instr)),
        Op::GetGlobal => const_str(ibx(instr)).map(|s| ("global", s.to_owned())),
        Op::GetField => const_str(ic(instr)).map(|s| ("field", s.to_owned())),
        Op::SelfOp => const_str(ic(instr)).map(|s| ("method", s.to_owned())),
        Op::GetUpval | Op::GetUpvalCell => proto.upvals.get(ib(instr)).map(|u| ("upvalue", u.name.clone())),
        // A captured local read out of its cell names the local itself.
        Op::GetCell => reg_name(proto, set, ib(instr)),
        Op::LoadK => Some(("constant", const_str(ibx(instr)).unwrap_or("?").to_owned())),
        Op::GetTable => {
            let k = ic(instr);
            if is_rk(k)
                && let Some(s) = const_str(rk_idx(k)) {
                    return Some(("field", s.to_owned()));
                }
            reg_name(proto, set, ib(instr))
        }
        _ => None,
    }
}

// ` (kind 'name')` suffix for the value in `reg` at `pc`, or "" when the
// register's provenance can't be named.
#[cold]
pub(crate) fn varinfo(proto: &Proto, pc: usize, reg: usize) -> String {
    match reg_name(proto, pc, reg) {
        Some((kind, name)) => format!(" ({kind} '{name}')"),
        None => String::new(),
    }
}
// Same for an RK operand: registers resolve through reg_name, constants
// report "(constant 'name')" for strings and "(constant '?')" otherwise.
// usize::MAX marks a non-register operand (an immediate literal) that
// shouldn't be named at all.
pub(crate) fn rk_varinfo(proto: &Proto, pc: usize, rk: usize) -> String {
    if rk == usize::MAX { return String::new(); }
    if is_rk(rk) {
        let name = match proto.consts.get(rk_idx(rk)) {
            Some(Const::Str(s)) => s.s.clone(),
            _ => "?".to_owned(),
        };
        format!(" (constant '{name}')")
    } else {
        varinfo(proto, pc, rk)
    }
}

// Names the callee of the call instruction at `pc` in `proto` — used to
// label the callee's frame in tracebacks ("in function 'f'" style).
pub(crate) fn call_site_name(proto: &Proto, pc: usize) -> Option<(&'static str, String)> {
    let instr = *proto.code.get(pc)?;
    match Op::from_u8(iop(instr))? {
        Op::Call | Op::TailCall => reg_name(proto, pc, ia(instr)),
        Op::TForCall => Some(("for iterator", "for iterator".to_owned())),
        _ => None,
    }
}

// True when the message already carries a `source:line:` prefix — either
// from an earlier enrichment or error(msg, 2) — so it isn't prefixed twice.
pub(crate) fn has_position_prefix(msg: &str) -> bool {
    let Some(colon) = msg.find(':') else { return false };
    let rest = &msg[colon + 1..];
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    digits > 0 && rest[digits..].starts_with(':')
}

// Rebuilds a comparison type error with operand names appended. Other
// errors (metamethod failures, already-positioned messages) pass through
// untouched.
#[cold]
pub(crate) fn name_order_err(e: VmError, proto: &Proto, pc: usize, a: Value, b: Value, ra: usize, rb: usize) -> VmError {
    match e {
        VmError::Compare(..) => VmError::RuntimeError(format!(
            "attempt to compare {}{} with {}{}",
            a.type_name(), rk_varinfo(proto, pc, ra),
            b.type_name(), rk_varinfo(proto, pc, rb))),
        e => e,
    }
}

// Like luaL_traceback, a deep stack shows its 10 innermost and 11 outermost
// levels around a "(skipping N levels)" marker.
pub(crate) fn build_traceback(frames: &[Frame]) -> String {
    let n = frames.len();
    let skip = if n > 21 { 11..n - 10 } else { 0..0 };
    let mut out = Vec::with_capacity(n.min(22));
    for (i, f) in frames.iter().enumerate().rev() {
        if skip.contains(&i) {
            if i == skip.end - 1 { out.push(format!("\t...\t(skipping {} levels)", skip.len())); }
            continue;
        }
        // SAFETY: [proto] frames and callables point at live Protos.
        let proto = unsafe { &*f.proto };
        let line = proto.lines.get(f.pc.saturating_sub(1)).copied().unwrap_or(0);
        let src = chunk_name(proto);
        if proto.is_main {
            out.push(format!("\t{src}:{line}: in main chunk"));
            continue;
        }
        // A call_fresh frame was entered from native code (a metamethod,
        // pcall, sort, gsub...), not by the caller's call instruction, so
        // the caller's call site doesn't name it.
        let named = if i == 0 || f.fresh { None } else {
            let caller = &frames[i - 1];
            // SAFETY: [proto] frames and callables point at live Protos.
            let cproto = unsafe { &*caller.proto };
            call_site_name(cproto, caller.pc.saturating_sub(1))
        };
        match named {
            Some(("global", name)) => out.push(format!("\t{src}:{line}: in function '{name}'")),
            Some((kind, name)) => out.push(format!("\t{src}:{line}: in {kind} '{name}'")),
            None => out.push(format!("\t{src}:{line}: in function <{src}:{}>", proto.line_defined)),
        }
        if f.tail { out.push("\t(...tail calls...)".to_owned()); }
    }
    out.join("\n")
}

impl Vm {
    pub(crate) fn enrich_error_line(&mut self, e: VmError) -> VmError {
        // Kinded errors that reach this point unnamed (a frame-limit
        // overflow, a type error raised inside a native) are reported like
        // any positioned error.
        let e = match e {
            e @ (VmError::StackOverflow | VmError::Compare(..) | VmError::Concat(_)) =>
                VmError::RuntimeError(e.to_string()),
            e => e,
        };
        match &e {
            VmError::RuntimeError(msg) => {
                self.last_traceback = Some(build_traceback(&self.frames));
                if !has_position_prefix(msg)
                    && let Some(frame) = self.frames.last() {
                        // SAFETY: [proto] frames and callables point at live Protos.
                        let proto = unsafe { &*frame.proto };
                        let pc = frame.pc.saturating_sub(1);
                        if let Some(&line) = proto.lines.get(pc) {
                            return VmError::RuntimeError(
                                format!("{}:{}: {}", chunk_name(proto), line, msg));
                        }
                    }
            }
            // Thrown values keep their identity (no position prefix), but the
            // traceback is still captured for debug.traceback.
            VmError::Thrown(_) => {
                self.last_traceback = Some(build_traceback(&self.frames));
            }
            _ => {}
        }
        e
    }
}
