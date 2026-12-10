//! Recursive-descent parser from tokens to the AST, with Lua-style
//! error recovery and nesting limits.

use crate::ast::*;
use crate::lexer::{InterpPart, LexError, Lexer, Token, TokenKind};

#[derive(Debug, Clone)]
pub enum ParseError {
    Lex(LexError),
    Expected { what: &'static str, line: u32 },
    Unexpected { tok: String, line: u32 },
    // An error inside the `${...}` of an interpolated string; `col` is the
    // column where the embedded expression starts (the inner error already
    // carries the real line).
    Interp { inner: Box<ParseError>, col: u32 },
}

impl From<LexError> for ParseError {
    fn from(e: LexError) -> Self { ParseError::Lex(e) }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Lex(e) => write!(f, "{e}"),
            ParseError::Expected { what, line } => write!(f, "line {line}: expected {what}"),
            ParseError::Unexpected { tok, line } => write!(f, "line {line}: unexpected '{tok}'"),
            ParseError::Interp { inner, col } => write!(f, "{inner} (in string interpolation at column {col})"),
        }
    }
}

// Display already includes any inner lex/interpolation error, so no source().
impl std::error::Error for ParseError {}

type PResult<T> = Result<T, ParseError>;

fn build_case_cond(subject: &Expr, mut values: Vec<Expr>, line: u32) -> Expr {
    let first = values.remove(0);
    let mut cond = Expr::Binop { op: Binop::Eq, lhs: Box::new(subject.clone()), rhs: Box::new(first), line };
    for v in values {
        let eq = Expr::Binop { op: Binop::Eq, lhs: Box::new(subject.clone()), rhs: Box::new(v), line };
        cond = Expr::Binop { op: Binop::Or, lhs: Box::new(cond), rhs: Box::new(eq), line };
    }
    cond
}

pub struct Parser<'src> {
    lexer: Lexer<'src>,
    current: Token,
    lookahead: Option<Token>,
    lookahead2: Option<Token>,
    errors: Vec<ParseError>,
    switch_counter: u32,
    // Recursion budget shared by expressions and blocks; also charged per
    // iteration of the suffix loop so `a.b.c…` can't grow the AST deeper
    // than the compiler can walk.
    depth: u32,
    // Binary-operator links on the current path. The compiler walks
    // left-associative chains (`a+b+…+b`) with a loop, so they don't use
    // `depth`, but the AST still nests along them (and drops recursively).
    chain: u32,
    // Number of enclosing `?:` then-branches currently being parsed. While
    // nonzero, a `:` followed by `ident args` is ambiguous (method call vs
    // ternary separator) and resolved by speculative parse.
    ternary_depth: u32,
}

// Lua 5.4 stops at ~200 C-stack levels; our recursive-descent frames are
// fatter, so 100 keeps deeply nested sources a clean parse error instead of
// a stack overflow in the parser, the compiler's recursive walks, or AST
// drop — even on a 2 MiB thread stack.
pub(crate) const MAX_DEPTH: u32 = 100;
// Lua has no limit on operator chains; this one only keeps the AST's
// recursive drop well inside a 2 MiB stack.
const MAX_CHAIN: u32 = 2000;

impl<'src> Parser<'src> {
    pub fn new(src: &'src str) -> PResult<Self> {
        Self::at(src, 0, 1)
    }

    // A parser over `src` starting at nesting `depth`, with line numbers
    // counted from `line` (embedded interpolation snippets).
    fn at(src: &'src str, depth: u32, line: u32) -> PResult<Self> {
        let mut lexer = Lexer::at_line(src, line);
        let current = lexer.next_token()?;
        Ok(Self { lexer, current, lookahead: None, lookahead2: None, errors: Vec::new(), switch_counter: 0, depth, chain: 0, ternary_depth: 0 })
    }

    fn nest(&mut self) -> PResult<u32> {
        if self.depth >= MAX_DEPTH {
            return Err(ParseError::Expected { what: "fewer nesting levels", line: self.line() });
        }
        self.depth += 1;
        Ok(self.depth - 1)
    }

    fn peek(&self) -> &TokenKind { &self.current.kind }
    fn line(&self) -> u32 { self.current.line }

    fn peek2(&mut self) -> PResult<&TokenKind> {
        if self.lookahead.is_none() {
            self.lookahead = Some(self.lexer.next_token()?);
        }
        Ok(&self.lookahead.as_ref().unwrap().kind)
    }

    fn peek3(&mut self) -> PResult<&TokenKind> {
        self.peek2()?;
        if self.lookahead2.is_none() {
            self.lookahead2 = Some(self.lexer.next_token()?);
        }
        Ok(&self.lookahead2.as_ref().unwrap().kind)
    }

    fn advance(&mut self) -> PResult<Token> {
        let prev = self.current.clone();
        self.current = match self.lookahead.take() {
            Some(t) => t,
            None => self.lexer.next_token()?,
        };
        if let Some(t) = self.lookahead2.take() {
            self.lookahead = Some(t);
        }
        Ok(prev)
    }

    fn check(&self, kind: &TokenKind) -> bool {
        std::mem::discriminant(self.peek()) == std::mem::discriminant(kind)
    }

    fn eat(&mut self, kind: &TokenKind) -> PResult<bool> {
        if self.check(kind) { self.advance()?; Ok(true) } else { Ok(false) }
    }

    fn expect(&mut self, kind: &TokenKind, what: &'static str) -> PResult<Token> {
        if self.check(kind) {
            self.advance()
        } else {
            Err(ParseError::Expected { what, line: self.line() })
        }
    }

    fn expect_ident(&mut self) -> PResult<String> {
        if matches!(self.current.kind, TokenKind::Ident(_)) {
            match self.advance()?.kind {
                TokenKind::Ident(s) => Ok(s),
                _ => unreachable!(),
            }
        } else {
            Err(ParseError::Expected { what: "identifier", line: self.line() })
        }
    }

    fn expect_string(&mut self) -> PResult<String> {
        if matches!(self.current.kind, TokenKind::String(_)) {
            match self.advance()?.kind {
                TokenKind::String(s) => Ok(s),
                _ => unreachable!(),
            }
        } else {
            Err(ParseError::Expected { what: "string", line: self.line() })
        }
    }

    fn sync_to_stmt(&mut self) {
        loop {
            match self.peek() {
                TokenKind::Eof
                | TokenKind::RBrace
                | TokenKind::Else
                | TokenKind::If
                | TokenKind::While
                | TokenKind::For
                | TokenKind::Do
                | TokenKind::Let
                | TokenKind::Var
                | TokenKind::Fn
                | TokenKind::Return => break,
                _ => { let _ = self.advance(); }
            }
        }
    }

    fn record(&mut self, e: ParseError) {
        self.errors.push(e);
    }

    pub fn parse_chunk(src: &'src str) -> (Block, Vec<ParseError>) {
        match Self::new(src) {
            Err(e) => (Block { stmts: vec![], ret: None, line: 1 }, vec![e]),
            Ok(mut p) => {
                let block = p.parse_block();
                (block, p.errors)
            }
        }
    }

    fn parse_block(&mut self) -> Block {
        self.parse_block_body(false)
    }

    fn parse_braced_block(&mut self) -> PResult<Block> {
        let saved = self.nest()?;
        let block = self.parse_braced_block_inner();
        self.depth = saved;
        block
    }

    fn parse_braced_block_inner(&mut self) -> PResult<Block> {
        self.expect(&TokenKind::LBrace, "'{'")?;
        // A ':' inside a braced block can never be an enclosing ternary's
        // separator, so method calls parse normally in there.
        let td = std::mem::replace(&mut self.ternary_depth, 0);
        let block = self.parse_block_body(true);
        self.ternary_depth = td;
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(block)
    }

    fn parse_block_body(&mut self, stop_at_brace: bool) -> Block {
        let line = self.line();
        let mut stmts = Vec::new();
        let mut ret = None;
        loop {
            while self.eat(&TokenKind::Semicolon).unwrap_or(false) {}
            let done = if stop_at_brace {
                matches!(self.peek(), TokenKind::RBrace | TokenKind::Eof)
            } else {
                matches!(self.peek(), TokenKind::Eof)
            };
            if done { break; }

            if self.check(&TokenKind::Return) {
                match self.parse_return() {
                    Ok(r) => ret = Some(r),
                    Err(e) => self.record(e),
                }
                let _ = self.eat(&TokenKind::Semicolon);
                let at_end = if stop_at_brace {
                    matches!(self.peek(), TokenKind::RBrace | TokenKind::Eof)
                } else {
                    matches!(self.peek(), TokenKind::Eof)
                };
                if !at_end {
                    self.record(ParseError::Expected {
                        what: "end of block after 'return'",
                        line: self.line(),
                    });
                }
                break;
            }

            match self.parse_stmt() {
                Ok(s) => stmts.push(s),
                Err(e) => {
                    self.record(e);
                    // A stray `}`/`else` is a sync point sync_to_stmt won't
                    // step over; skip it here or the loop never advances.
                    let stray = matches!(self.peek(), TokenKind::Else)
                        || (!stop_at_brace && matches!(self.peek(), TokenKind::RBrace));
                    if stray { let _ = self.advance(); }
                    self.sync_to_stmt();
                }
            }
        }
        Block { stmts, ret, line }
    }

    fn parse_return(&mut self) -> PResult<Vec<Expr>> {
        self.advance()?;
        match self.peek() {
            TokenKind::Eof | TokenKind::RBrace | TokenKind::Semicolon => Ok(vec![]),
            _ => self.parse_exprlist(),
        }
    }

    fn parse_stmt(&mut self) -> PResult<Stmt> {
        let line = self.line();
        match self.peek() {
            TokenKind::Break => {
                self.advance()?;
                Ok(Stmt::Break(line))
            }
            TokenKind::Continue => {
                self.advance()?;
                Ok(Stmt::Continue(line))
            }
            TokenKind::Do => {
                self.advance()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt::Do { body })
            }
            // A statement can't start with a table constructor (a bare table
            // is never a statement), so a leading '{' is rejected outright
            // rather than guessed at; nested blocks are spelled `do { ... }`.
            // The braces are still parsed as a block so recovery resumes
            // after them.
            TokenKind::LBrace => {
                self.record(ParseError::Expected {
                    what: "statement ('{' cannot start a statement; use 'do { ... }' for a nested block)",
                    line,
                });
                let body = self.parse_braced_block()?;
                Ok(Stmt::Do { body })
            }
            TokenKind::While => {
                self.advance()?;
                let cond = self.parse_expr()?;
                let body = self.parse_braced_block()?;
                Ok(Stmt::While { cond, body, line })
            }
            TokenKind::Repeat => {
                self.advance()?;
                let body = self.parse_braced_block()?;
                self.expect(&TokenKind::Until, "'until'")?;
                let cond = self.parse_expr()?;
                Ok(Stmt::RepeatUntil { body, cond, line })
            }
            TokenKind::Goto => {
                self.advance()?;
                let name = self.expect_ident()?;
                Ok(Stmt::Goto(name, line))
            }
            TokenKind::ColonColon => {
                self.advance()?;
                let name = self.expect_ident()?;
                self.expect(&TokenKind::ColonColon, "'::'")?;
                Ok(Stmt::Label(name, line))
            }
            TokenKind::If     => self.parse_if(),
            TokenKind::Switch => self.parse_switch(),
            TokenKind::For => self.parse_for(),
            TokenKind::Fn  => self.parse_fn_stmt(line),
            TokenKind::Let => {
                self.advance()?;
                self.parse_binding(false, line)
            }
            TokenKind::Var => {
                self.advance()?;
                self.parse_binding(true, line)
            }
            _ => {
                let expr = self.parse_expr()?;
                if matches!(self.peek(), TokenKind::Assign | TokenKind::Comma) {
                    self.parse_assign(expr, line)
                } else if let Some(op) = self.compound_assign_op() {
                    self.advance()?;
                    let value = self.parse_expr()?;
                    Ok(Stmt::CompoundAssign { target: expr, op, value, line })
                } else {
                    match expr {
                        // `x++` / `++x` as a statement only needs the write:
                        // the same single-evaluation update as `x += 1`.
                        Expr::IncrDecr { target, delta, line, .. } => {
                            let op = if delta >= 0 { Binop::Add } else { Binop::Sub };
                            Ok(Stmt::CompoundAssign { target: *target, op, value: Expr::Int(1, line), line })
                        }
                        Expr::Call(c)       => Ok(Stmt::Call(c)),
                        Expr::MethodCall(m) => Ok(Stmt::MethodCall(m)),
                        other => Err(ParseError::Expected {
                            what: "statement (an expression's value must be used; functions return values only via 'return')",
                            line: other.line(),
                        }),
                    }
                }
            }
        }
    }

    fn parse_if(&mut self) -> PResult<Stmt> {
        let line = self.line();
        self.expect(&TokenKind::If, "'if'")?;
        let cond = self.parse_expr()?;
        let then = self.parse_braced_block()?;
        let mut elseifs = Vec::new();
        let mut else_ = None;
        loop {
            if self.eat(&TokenKind::Else)? {
                if self.check(&TokenKind::If) {
                    self.advance()?;
                    let c = self.parse_expr()?;
                    let b = self.parse_braced_block()?;
                    elseifs.push((c, b));
                } else {
                    else_ = Some(self.parse_braced_block()?);
                    break;
                }
            } else {
                break;
            }
        }
        Ok(Stmt::If { cond, then, elseifs, else_, line })
    }

    // Desugars at parse time into `Switch { let __switch_N = subject; if ... }`
    // over existing AST nodes; the Switch block only adds a `break` target.
    // Cases never fall through (each is a mutually exclusive if/elseif arm).
    fn parse_switch(&mut self) -> PResult<Stmt> {
        let line = self.line();
        self.expect(&TokenKind::Switch, "'switch'")?;
        let subject = self.parse_expr()?;
        self.expect(&TokenKind::LBrace, "'{'")?;

        let mut arms: Vec<(Vec<Expr>, Block)> = Vec::new();
        while self.check(&TokenKind::Case) {
            if !u32::try_from(arms.len()).is_ok_and(|n| n < MAX_DEPTH) {
                return Err(ParseError::Expected { what: "fewer switch cases", line: self.line() });
            }
            self.advance()?;
            let mut values = vec![self.parse_expr()?];
            while self.eat(&TokenKind::Comma)? {
                values.push(self.parse_expr()?);
            }
            let body = self.parse_braced_block()?;
            arms.push((values, body));
        }
        let else_block = if self.eat(&TokenKind::Else)? {
            Some(self.parse_braced_block()?)
        } else {
            None
        };
        self.expect(&TokenKind::RBrace, "'}'")?;

        self.switch_counter += 1;
        let tmp = format!("__switch_{}", self.switch_counter);
        let tmp_ident = Expr::Ident(Ident { name: tmp.clone(), line });

        let mut acc: Option<Stmt> = else_block.map(|body| Stmt::Do { body });
        for (values, body) in arms.into_iter().rev() {
            let cond = build_case_cond(&tmp_ident, values, line);
            let else_ = acc.map(|s| Block { stmts: vec![s], ret: None, line });
            acc = Some(Stmt::If { cond, then: body, elseifs: vec![], else_, line });
        }

        let mut stmts = vec![Stmt::Local {
            mutable: false,
            names: vec![tmp],
            closes: vec![false],
            values: vec![subject],
            line,
        }];
        stmts.extend(acc);
        Ok(Stmt::Switch { body: Block { stmts, ret: None, line } })
    }

    fn parse_for(&mut self) -> PResult<Stmt> {
        let line = self.line();
        self.expect(&TokenKind::For, "'for'")?;
        let first = self.expect_ident()?;
        if self.eat(&TokenKind::Assign)? {
            let start = self.parse_expr()?;
            self.expect(&TokenKind::Comma, "','")?;
            let limit = self.parse_expr()?;
            let step  = if self.eat(&TokenKind::Comma)? { Some(self.parse_expr()?) } else { None };
            let body  = self.parse_braced_block()?;
            Ok(Stmt::ForNum { var: first, start, limit, step, body, line })
        } else {
            let mut vars = vec![first];
            while self.eat(&TokenKind::Comma)? {
                vars.push(self.expect_ident()?);
            }
            self.expect(&TokenKind::In, "'in'")?;
            let iters = self.parse_exprlist()?;
            let body  = self.parse_braced_block()?;
            Ok(Stmt::ForIn { vars, iters, body, line })
        }
    }

    fn parse_fn_stmt(&mut self, line: u32) -> PResult<Stmt> {
        self.advance()?;
        let name = self.parse_funcname()?;
        let mut body = self.parse_funcbody()?;
        // fn Table:method(...) implicitly receives the receiver as `self`,
        // matching how obj:method(...) call sites already pass it as the
        // first argument.
        if name.method.is_some() {
            body.params.insert(0, "self".to_string());
        }
        Ok(Stmt::FuncDef { name, body, line })
    }

    fn parse_binding(&mut self, mutable: bool, line: u32) -> PResult<Stmt> {
        if self.check(&TokenKind::Fn) {
            self.advance()?;
            let name = self.expect_ident()?;
            let body = self.parse_funcbody()?;
            return Ok(Stmt::LocalFunc { mutable, name, body, line });
        }
        if self.check(&TokenKind::LBrace) {
            self.advance()?;
            let mut fields = Vec::new();
            fields.push(self.expect_ident()?);
            while self.eat(&TokenKind::Comma)? {
                fields.push(self.expect_ident()?);
            }
            self.expect(&TokenKind::RBrace, "'}'")?;
            self.expect(&TokenKind::Assign, "'='")?;
            let value = self.parse_expr()?;
            return Ok(Stmt::Destructure { mutable, fields, value, line });
        }
        let mut names = Vec::new();
        let mut closes = Vec::new();
        names.push(self.expect_ident()?);
        closes.push(self.parse_close_attr()?);
        while self.eat(&TokenKind::Comma)? {
            names.push(self.expect_ident()?);
            closes.push(self.parse_close_attr()?);
        }
        let values = if self.eat(&TokenKind::Assign)? { self.parse_exprlist()? } else { vec![] };
        Ok(Stmt::Local { mutable, names, closes, values, line })
    }

    // <close> after a binding name; the only variable attribute this
    // language supports (no <const>, unlike real Lua 5.4).
    fn parse_close_attr(&mut self) -> PResult<bool> {
        if !self.check(&TokenKind::Lt) { return Ok(false); }
        self.advance()?;
        let name = self.expect_ident()?;
        self.expect(&TokenKind::Gt, "'>'")?;
        if name != "close" {
            return Err(ParseError::Expected { what: "'close' (only variable attribute supported)", line: self.line() });
        }
        Ok(true)
    }

    fn parse_assign(&mut self, first: Expr, line: u32) -> PResult<Stmt> {
        let mut targets = vec![first];
        while self.eat(&TokenKind::Comma)? {
            targets.push(self.parse_suffixed_expr()?);
        }
        self.expect(&TokenKind::Assign, "'='")?;
        let values = self.parse_exprlist()?;
        Ok(Stmt::Assign { targets, values, line })
    }

    fn parse_funcname(&mut self) -> PResult<FuncName> {
        let mut parts = vec![self.expect_ident()?];
        while self.eat(&TokenKind::Dot)? {
            parts.push(self.expect_ident()?);
        }
        let method = if self.eat(&TokenKind::Colon)? {
            Some(self.expect_ident()?)
        } else {
            None
        };
        Ok(FuncName { parts, method })
    }

    fn parse_funcbody(&mut self) -> PResult<FuncBody> {
        let line = self.line();
        self.expect(&TokenKind::LParen, "'('")?;
        let mut params = Vec::new();
        let mut vararg = false;
        if !self.check(&TokenKind::RParen) {
            if self.check(&TokenKind::DotDotDot) {
                self.advance()?;
                vararg = true;
            } else {
                params.push(self.expect_ident()?);
                loop {
                    if !self.eat(&TokenKind::Comma)? { break; }
                    if self.check(&TokenKind::DotDotDot) {
                        self.advance()?;
                        vararg = true;
                        break;
                    }
                    params.push(self.expect_ident()?);
                }
            }
        }
        self.expect(&TokenKind::RParen, "')'")?;
        let body = self.parse_braced_block()?;
        Ok(FuncBody { params, vararg, body, line })
    }

    fn parse_closure(&mut self) -> PResult<Expr> {
        let line = self.line();
        self.advance()?;
        let mut params = Vec::new();
        let mut vararg = false;
        if !self.check(&TokenKind::Pipe) {
            if self.check(&TokenKind::DotDotDot) {
                self.advance()?;
                vararg = true;
            } else {
                params.push(self.expect_ident()?);
                loop {
                    if !self.eat(&TokenKind::Comma)? { break; }
                    if self.check(&TokenKind::DotDotDot) {
                        self.advance()?;
                        vararg = true;
                        break;
                    }
                    params.push(self.expect_ident()?);
                }
            }
        }
        self.expect(&TokenKind::Pipe, "'|'")?;
        let body = if self.check(&TokenKind::LBrace) {
            self.parse_braced_block()?
        } else {
            let expr = self.parse_expr()?;
            let l = expr.line();
            Block { stmts: vec![], ret: Some(vec![expr]), line: l }
        };
        Ok(Expr::Function(FuncBody { params, vararg, body, line }))
    }

    fn parse_exprlist(&mut self) -> PResult<Vec<Expr>> {
        let mut exprs = vec![self.parse_expr()?];
        while self.eat(&TokenKind::Comma)? {
            exprs.push(self.parse_expr()?);
        }
        Ok(exprs)
    }

    fn parse_expr(&mut self) -> PResult<Expr> {
        let cond = self.parse_pratt(0)?;
        if self.check(&TokenKind::Question) {
            let line = self.line();
            self.advance()?;
            // Restored to the saved value, not decremented: a nested parse
            // that errors out may have left it reset to 0.
            let td = self.ternary_depth;
            self.ternary_depth = td + 1;
            let then_e = self.parse_expr();
            self.ternary_depth = td;
            let then_e = then_e?;
            self.expect(&TokenKind::Colon, "':'")?;
            let else_e = self.parse_expr()?; // right-associative: a ? b : c ? d : e
            return Ok(Expr::Ternary {
                cond: Box::new(cond), then: Box::new(then_e), else_: Box::new(else_e), line,
            });
        }
        Ok(cond)
    }

    fn parse_pratt(&mut self, min_bp: u8) -> PResult<Expr> {
        let saved = self.nest()?;
        let chain = self.chain;
        let r = self.parse_pratt_inner(min_bp);
        self.depth = saved;
        self.chain = chain;
        r
    }

    fn parse_pratt_inner(&mut self, min_bp: u8) -> PResult<Expr> {
        let line = self.line();
        let mut lhs = if matches!(self.peek(), TokenKind::PlusPlus | TokenKind::MinusMinus) {
            let delta = if matches!(self.peek(), TokenKind::PlusPlus) { 1 } else { -1 };
            self.advance()?;
            let target = self.parse_suffixed_expr()?;
            Expr::IncrDecr { target: Box::new(target), delta, prefix: true, line }
        } else if let Some((op, rbp)) = self.unary_op() {
            self.advance()?;
            let operand = self.parse_pratt(rbp)?;
            Expr::Unop { op, operand: Box::new(operand), line }
        } else {
            self.parse_simple_expr()?
        };

        loop {
            let line = self.line();
            let Some((op, lbp, rbp)) = self.binary_op() else { break };
            if lbp < min_bp { break; }
            if self.chain >= MAX_CHAIN {
                return Err(ParseError::Expected { what: "a shorter operator chain", line });
            }
            self.chain += 1;
            self.advance()?;
            let rhs = self.parse_pratt(rbp)?;
            if op == Binop::Concat {
                let mut parts = match lhs {
                    Expr::Concat { parts, .. } => parts,
                    other => vec![other],
                };
                match rhs {
                    Expr::Concat { parts: rhs_parts, .. } => parts.extend(rhs_parts),
                    other => parts.push(other),
                };
                lhs = Expr::Concat { parts, line };
            } else {
                lhs = Expr::Binop { op, lhs: Box::new(lhs), rhs: Box::new(rhs), line };
            }
        }
        Ok(lhs)
    }

    fn compound_assign_op(&self) -> Option<Binop> {
        match self.peek() {
            TokenKind::PlusEq       => Some(Binop::Add),
            TokenKind::MinusEq      => Some(Binop::Sub),
            TokenKind::StarEq       => Some(Binop::Mul),
            TokenKind::SlashEq      => Some(Binop::Div),
            TokenKind::SlashSlashEq => Some(Binop::IDiv),
            TokenKind::PercentEq    => Some(Binop::Mod),
            TokenKind::CaretEq      => Some(Binop::Pow),
            TokenKind::AmpEq        => Some(Binop::BAnd),
            TokenKind::PipeEq       => Some(Binop::BOr),
            TokenKind::TildeEq      => Some(Binop::BXor),
            TokenKind::LtLtEq       => Some(Binop::Shl),
            TokenKind::GtGtEq       => Some(Binop::Shr),
            TokenKind::DotDotEq     => Some(Binop::Concat),
            _ => None,
        }
    }

    fn unary_op(&self) -> Option<(Unop, u8)> {
        match self.peek() {
            TokenKind::Minus => Some((Unop::Neg,  20)),
            TokenKind::Not   => Some((Unop::Not,  20)),
            TokenKind::Hash  => Some((Unop::Len,  20)),
            TokenKind::Tilde => Some((Unop::BNot, 20)),
            _ => None,
        }
    }

    fn binary_op(&self) -> Option<(Binop, u8, u8)> {
        match self.peek() {
            TokenKind::Or      => Some((Binop::Or,     1,  2)),
            TokenKind::And     => Some((Binop::And,    3,  4)),
            TokenKind::Lt      => Some((Binop::Lt,     5,  6)),
            TokenKind::Gt      => Some((Binop::Gt,     5,  6)),
            TokenKind::LtEq    => Some((Binop::Le,     5,  6)),
            TokenKind::GtEq    => Some((Binop::Ge,     5,  6)),
            TokenKind::BangEq  => Some((Binop::Ne,     5,  6)),
            TokenKind::Eq      => Some((Binop::Eq,     5,  6)),
            TokenKind::Pipe    => Some((Binop::BOr,    7,  8)),
            TokenKind::Tilde   => Some((Binop::BXor,   9, 10)),
            TokenKind::Amp     => Some((Binop::BAnd,  11, 12)),
            TokenKind::LtLt    => Some((Binop::Shl,   13, 14)),
            TokenKind::GtGt    => Some((Binop::Shr,   13, 14)),
            TokenKind::DotDot  => Some((Binop::Concat, 16, 15)), // lbp > rbp: right-associative
            TokenKind::Plus    => Some((Binop::Add,   17, 18)),
            TokenKind::Minus   => Some((Binop::Sub,   17, 18)),
            TokenKind::Star    => Some((Binop::Mul,   19, 20)),
            TokenKind::Slash      => Some((Binop::Div,  19, 20)),
            TokenKind::SlashSlash => Some((Binop::IDiv, 19, 20)),
            TokenKind::Percent    => Some((Binop::Mod,  19, 20)),
            TokenKind::Caret   => Some((Binop::Pow,   22, 21)), // lbp > rbp: right-associative
            _ => None,
        }
    }

    // Builds "a${expr}b" into Expr::Interp["a", expr, "b"]: every part is
    // stringified with tostring semantics (so "${true}", "${none}" and
    // __tostring work), compiled to Op::Interp. Each ${...} is parsed as its
    // own isolated expression whose lexer starts at the snippet's real
    // line; errors also name the snippet's column.
    fn build_interp_expr(&mut self, parts: Vec<InterpPart>, line: u32) -> PResult<Expr> {
        let mut out = Vec::new();
        for part in parts {
            match part {
                InterpPart::Str(s) => {
                    if !s.is_empty() { out.push(Expr::String(s, line)); }
                }
                InterpPart::Expr { src, line: eline, col } => {
                    let wrap = |inner| ParseError::Interp { inner: Box::new(inner), col };
                    if src.trim().is_empty() {
                        return Err(wrap(ParseError::Expected { what: "expression inside '${}'", line: eline }));
                    }
                    let mut sub = Parser::at(&src, self.depth, eline).map_err(wrap)?;
                    let e = sub.parse_expr().map_err(wrap)?;
                    if !matches!(sub.peek(), TokenKind::Eof) {
                        return Err(wrap(ParseError::Unexpected {
                            tok: sub.peek().to_string(),
                            line: sub.line(),
                        }));
                    }
                    out.push(e);
                }
            }
        }
        if out.is_empty() { out.push(Expr::String(String::new(), line)); }
        Ok(Expr::Interp { parts: out, line })
    }

    fn parse_simple_expr(&mut self) -> PResult<Expr> {
        let line = self.line();
        match self.peek() {
            TokenKind::Int(_) | TokenKind::Float(_) | TokenKind::String(_)
            | TokenKind::InterpString(_)
            | TokenKind::None | TokenKind::True | TokenKind::False
            | TokenKind::DotDotDot => {
                match self.advance()?.kind {
                    TokenKind::Int(n)    => Ok(Expr::Int(n, line)),
                    TokenKind::Float(f)  => Ok(Expr::Float(f, line)),
                    TokenKind::String(s) => Ok(Expr::String(s, line)),
                    TokenKind::InterpString(parts) => self.build_interp_expr(parts, line),
                    TokenKind::None      => Ok(Expr::Nil(line)),
                    TokenKind::True      => Ok(Expr::True(line)),
                    TokenKind::False     => Ok(Expr::False(line)),
                    TokenKind::DotDotDot => Ok(Expr::Vararg(line)),
                    _ => unreachable!(),
                }
            }
            TokenKind::Fn => { self.advance()?; Ok(Expr::Function(self.parse_funcbody()?)) }
            TokenKind::Pipe => self.parse_closure(),
            TokenKind::LBrace => Ok(Expr::Table(self.parse_table_constructor()?)),
            _ => self.parse_suffixed_expr(),
        }
    }

    fn parse_suffixed_expr(&mut self) -> PResult<Expr> {
        let saved = self.depth;
        let r = self.parse_suffixed_expr_inner();
        self.depth = saved;
        r
    }

    fn parse_suffixed_expr_inner(&mut self) -> PResult<Expr> {
        let mut e = self.parse_primary()?;
        loop {
            let line = self.line();
            match self.peek() {
                TokenKind::Dot => {
                    self.advance()?;
                    let field = self.expect_ident()?;
                    e = Expr::Field { table: Box::new(e), field, line };
                }
                TokenKind::LBracket => {
                    self.advance()?;
                    let td = std::mem::replace(&mut self.ternary_depth, 0);
                    let key = self.parse_expr();
                    self.ternary_depth = td;
                    let key = key?;
                    self.expect(&TokenKind::RBracket, "']'")?;
                    e = Expr::Index { table: Box::new(e), key: Box::new(key), line };
                }
                TokenKind::Colon => {
                    // A method call needs `:name` followed by call arguments;
                    // without them the ':' belongs to an enclosing `?:` or
                    // is simply a syntax error downstream.
                    if !matches!(self.peek2()?, TokenKind::Ident(_)) { break; }
                    if self.ternary_depth > 0 {
                        // `x ? a:b() : c` vs `x ? a.b : c(1)`: inside a
                        // then-branch a `:` is ambiguous, so try the method
                        // call and keep it only when a real separator follows.
                        let saved = (self.lexer.clone(), self.current.clone(),
                                     self.lookahead.clone(), self.lookahead2.clone(), self.depth);
                        self.advance()?;
                        let ok = self.expect_ident()
                            .and_then(|m| self.parse_args().map(|a| (m, a)));
                        match ok {
                            Ok((method, args)) if self.check(&TokenKind::Colon) => {
                                e = Expr::MethodCall(MethodCallExpr {
                                    receiver: Box::new(e), method, args, line,
                                });
                            }
                            _ => {
                                let (lx, cur, la, la2, d) = saved;
                                self.lexer = lx; self.current = cur;
                                self.lookahead = la; self.lookahead2 = la2; self.depth = d;
                                break;
                            }
                        }
                        continue;
                    }
                    if !matches!(self.peek3()?, TokenKind::LParen | TokenKind::String(_) | TokenKind::InterpString(_)) {
                        break;
                    }
                    self.advance()?;
                    let method = self.expect_ident()?;
                    let args = self.parse_args()?;
                    e = Expr::MethodCall(MethodCallExpr {
                        receiver: Box::new(e), method, args, line,
                    });
                }
                TokenKind::LParen | TokenKind::String(_) | TokenKind::InterpString(_) => {
                    let args = self.parse_args()?;
                    e = Expr::Call(CallExpr { callee: Box::new(e), args, line });
                }
                TokenKind::PlusPlus | TokenKind::MinusMinus => {
                    let delta = if matches!(self.peek(), TokenKind::PlusPlus) { 1 } else { -1 };
                    self.advance()?;
                    e = Expr::IncrDecr { target: Box::new(e), delta, prefix: false, line };
                    break;
                }
                _ => break,
            }
            self.nest()?;
        }
        Ok(e)
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        let line = self.line();
        match self.peek() {
            TokenKind::Ident(_) => {
                match self.advance()?.kind {
                    TokenKind::Ident(s) => Ok(Expr::Ident(Ident { name: s, line })),
                    _ => unreachable!(),
                }
            }
            TokenKind::Yield => {
                self.advance()?;
                Ok(Expr::Ident(Ident { name: "yield".to_owned(), line }))
            }
            TokenKind::LParen => {
                self.advance()?;
                let td = std::mem::replace(&mut self.ternary_depth, 0);
                let e = self.parse_expr();
                self.ternary_depth = td;
                let e = e?;
                self.expect(&TokenKind::RParen, "')'")?;
                // `(f())` and `(...)` yield exactly one value.
                Ok(match e {
                    Expr::Call(_) | Expr::MethodCall(_) | Expr::Vararg(_) => Expr::Paren(Box::new(e)),
                    e => e,
                })
            }
            _ => Err(ParseError::Unexpected {
                tok: self.peek().to_string(),
                line,
            }),
        }
    }

    fn parse_args(&mut self) -> PResult<Args> {
        match self.peek() {
            TokenKind::LParen => {
                self.advance()?;
                if self.check(&TokenKind::RParen) {
                    self.advance()?;
                    Ok(Args::Exprs(vec![]))
                } else {
                    let td = std::mem::replace(&mut self.ternary_depth, 0);
                    let exprs = self.parse_exprlist();
                    self.ternary_depth = td;
                    let exprs = exprs?;
                    self.expect(&TokenKind::RParen, "')'")?;
                    Ok(Args::Exprs(exprs))
                }
            }
            TokenKind::String(_) => Ok(Args::String(self.expect_string()?)),
            TokenKind::InterpString(_) => {
                let line = self.line();
                match self.advance()?.kind {
                    TokenKind::InterpString(parts) => {
                        Ok(Args::Exprs(vec![self.build_interp_expr(parts, line)?]))
                    }
                    _ => unreachable!(),
                }
            }
            _ => Err(ParseError::Expected { what: "function arguments", line: self.line() }),
        }
    }

    fn parse_table_constructor(&mut self) -> PResult<TableConstructor> {
        let line = self.line();
        self.expect(&TokenKind::LBrace, "'{'")?;
        let td = std::mem::replace(&mut self.ternary_depth, 0);
        let fields = self.parse_table_fields();
        self.ternary_depth = td;
        let fields = fields?;
        self.expect(&TokenKind::RBrace, "'}'")?;
        Ok(TableConstructor { fields, line })
    }

    fn parse_table_fields(&mut self) -> PResult<Vec<TableField>> {
        let mut fields = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.check(&TokenKind::Eof) {
            fields.push(self.parse_table_field()?);
            if !self.eat(&TokenKind::Comma)? && !self.eat(&TokenKind::Semicolon)? {
                break;
            }
        }
        Ok(fields)
    }

    fn parse_table_field(&mut self) -> PResult<TableField> {
        let line = self.line();
        if self.check(&TokenKind::LBracket) {
            self.advance()?;
            let key = self.parse_expr()?;
            self.expect(&TokenKind::RBracket, "']'")?;
            self.expect(&TokenKind::Assign, "'='")?;
            let val = self.parse_expr()?;
            return Ok(TableField::Indexed { key, val });
        }
        if matches!(self.peek(), TokenKind::Ident(_)) && self.peek_ahead_is_assign() {
            let name = self.expect_ident()?;
            self.advance()?;
            let val = self.parse_expr()?;
            return Ok(TableField::Named { key: name, val, line });
        }
        Ok(TableField::Positional(self.parse_expr()?))
    }

    fn peek_ahead_is_assign(&mut self) -> bool {
        matches!(self.peek2(), Ok(TokenKind::Assign))
    }
}

pub fn parse(src: &str) -> (Block, Vec<ParseError>) {
    Parser::parse_chunk(src)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_while_loop() {
        use crate::ast::Stmt;
        let (block, errs) = parse("while true { let x = 1 }");
        assert!(errs.is_empty(), "{errs:?}");
        assert!(matches!(block.stmts[0], Stmt::While { .. }));
    }

    #[test]
    fn parse_for_numeric() {
        use crate::ast::Stmt;
        let (block, errs) = parse("for i = 1, 10, 2 { }");
        assert!(errs.is_empty(), "{errs:?}");
        assert!(matches!(block.stmts[0], Stmt::ForNum { .. }));
    }

    #[test]
    fn parse_function_call() {
        use crate::ast::Stmt;
        let (block, errs) = parse("print(\"hello\", 42)");
        assert!(errs.is_empty(), "{errs:?}");
        assert!(matches!(block.stmts[0], Stmt::Call(_)));
    }

    #[test]
    fn parse_table_constructor() {
        let (_block, errs) = parse(r#"let t = { x = 1, [2] = 3, "val" }"#);
        assert!(errs.is_empty(), "{errs:?}");
    }

    #[test]
    fn parse_binary_precedence() {
        use crate::ast::{Expr, Binop};
        let (block, errs) = parse("let _ = 1 + 2 * 3");
        assert!(errs.is_empty(), "{errs:?}");
        if let crate::ast::Stmt::Local { values, .. } = &block.stmts[0] {
            assert!(matches!(values[0], Expr::Binop { op: Binop::Add, .. }));
        }
    }

    #[test]
    fn parse_coroutine_yield() {
        let (_block, errs) = parse("while true { aimbot() yield() }");
        assert!(errs.is_empty(), "{errs:?}");
    }

    #[test]
    fn parse_closure_expr() {
        let (_block, errs) = parse("let f = |x| x * 2");
        assert!(errs.is_empty(), "{errs:?}");
    }

    #[test]
    fn parse_bare_expression_statement_is_an_error() {
        let (_block, errs) = parse("fn double(x) { x * 2 }");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].to_string().contains("only via 'return'"), "{}", errs[0]);
    }

    #[test]
    fn parse_error_recovery() {
        let (_block, errs) = parse("let x = @@@");
        assert!(!errs.is_empty());
    }
}
