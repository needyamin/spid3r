//! Recursive-descent parser with explicit precedence-level helpers.

use crate::ast::*;
use crate::diagnostics::{err_at, Phase, Span, SpidResult};
use crate::lexer::token::{Keyword, Token, TokenKind};
use std::sync::Arc;

/// Maximum expression/statement nesting.
///
/// Each level costs roughly one stack frame per precedence function (~13), so
/// the cap has to stay well inside a 2 MB thread stack — the default for a
/// spawned thread, and the size the test suite runs on. At 96 the parser sat on
/// the edge (adding one precedence level overflowed it), so 64 leaves room.
const MAX_PARSE_DEPTH: usize = 64;
/// SEC-D1 (audit fix): maximum AST height of an expression chain. Left-associative
/// operator/postfix loops and interpolated-string folds are iterative, so
/// `MAX_PARSE_DEPTH` does not bound the depth of the AST tree they construct.
/// Every downstream pass (semantic checker, lowerer, bytecode compiler, tree
/// interpreter, Drop glue) recurses one stack frame per AST level, so an
/// unbounded chain aborts the host with an uncatchable stack overflow.
/// Tracking the exact AST height across operator loops, postfix loops, unary
/// chains, interpolated strings, and parenthesized/compound subexpressions
/// guarantees no combination of nesting and chaining can exceed this bound.
const MAX_EXPR_CHAIN: usize = 512;
const MAX_PARSE_DIAGS: usize = 25;

pub struct Parser {
    toks: Vec<Token>,
    pos: usize,
    /// Set when the source uses a big-integer literal (`123n`): the program
    /// then gets a synthetic `import "bigint" as __bigint` so the desugared
    /// `__bigint.from_string("123")` resolves.
    saw_bigint_lit: bool,
    /// Set when the source uses `yield`: the program then gets a synthetic
    /// `import "gen" as __gen` (see `crate::lower`'s generator rewrite).
    saw_yield: bool,
    depth: usize,
    /// Exact AST height of the most recently parsed expression (SEC-D1).
    expr_depth: usize,
    /// Depth of `if`-expression branch blocks. Inside one, a trailing
    /// expression may omit its `;`, because it is the branch's value:
    /// `let x = if (c) { 1 } else { 2 };`
    value_block_depth: usize,
    /// True while parsing a `match` arm's `if <guard>` expression so a bare
    /// identifier or parenthesized guard before `=>` is not parsed as an arrow closure.
    in_match_guard: bool,
    /// Statement-level error recovery mode (`check` / LSP only; `run`/`build`
    /// stay fail-fast on the first diagnostic).
    recovering: bool,
    /// Accumulated parser diagnostics when `recovering` is true (capped at
    /// `MAX_PARSE_DIAGS`).
    diags: Vec<crate::diagnostics::Diagnostic>,
    /// True during speculative lookahead (`try_parse_call_type_args`) where
    /// `self.pos` may roll back, so tokens must be cloned rather than moved.
    speculative: bool,
    /// PAR-03: when `expect_type_gt` consumes a `Shr` (`>>`) token as one
    /// closing `>`, the second `>` is remembered here instead of mutating the
    /// token stream. The next `expect_type_gt` consumes the pending `>` without
    /// advancing. Keeping `self.toks` immutable preserves lexer token indices
    /// and spans, and makes PAR-01 rollback a pure `(pos, pending_gt)` restore.
    pending_gt: bool,
    /// Monotonic counter for unique `__html_<id>` buffer bindings generated
    /// when desugaring `html"..."` / `html"""..."""` control blocks.
    html_tmp_id: usize,
    /// False while parsing the start expression of a subscript `xs[start..end]`
    /// so `..` terminates the start expression instead of forming a range.
    allow_range: bool,
    /// True when the file contains a top-level `@strict` directive (`p3_t3`).
    strict_types: bool,
}

pub fn parse(toks: Vec<Token>) -> SpidResult<Program> {
    // The lexer always appends EOF, so an empty stream can only come from a
    // direct API caller — but `kind()`/`span()` index `toks[0]` unconditionally,
    // so an empty vector used to panic here (audit, low severity).
    if toks.is_empty() {
        return Err(crate::diagnostics::Diagnostic::new(
            Phase::Parser,
            "cannot parse an empty token stream (the lexer always emits EOF)",
        ));
    }
    let mut p = Parser {
        toks,
        saw_bigint_lit: false,
        saw_yield: false,
        pos: 0,
        depth: 0,
        expr_depth: 0,
        value_block_depth: 0,
        in_match_guard: false,
        recovering: false,
        diags: Vec::new(),
        speculative: false,
        pending_gt: false,
        html_tmp_id: 0,
        allow_range: true,
        strict_types: false,
    };
    p.parse_program()
}

/// Statement-recovering parse used by `spid3r check` and `spid3r lsp` (R6.1).
/// Returns the partial AST alongside up to `MAX_PARSE_DIAGS` diagnostics, plus
/// a trailing suppression notice when the cap was reached (PAR-02).
pub fn parse_recovering(toks: Vec<Token>) -> (Program, Vec<crate::diagnostics::Diagnostic>) {
    if toks.is_empty() {
        return (
            Program {
                stmts: Vec::new(),
                strict_types: false,
            },
            vec![crate::diagnostics::Diagnostic::new(
                Phase::Parser,
                "cannot parse an empty token stream (the lexer always emits EOF)",
            )],
        );
    }
    let mut p = Parser {
        toks,
        saw_bigint_lit: false,
        saw_yield: false,
        pos: 0,
        depth: 0,
        expr_depth: 0,
        value_block_depth: 0,
        in_match_guard: false,
        recovering: true,
        diags: Vec::new(),
        speculative: false,
        pending_gt: false,
        html_tmp_id: 0,
        allow_range: true,
        strict_types: false,
    };
    match p.parse_program() {
        Ok(prog) => (prog, p.diags),
        Err(d) => {
            if p.diags.len() < MAX_PARSE_DIAGS {
                p.diags.push(d);
            }
            (
                Program {
                    stmts: Vec::new(),
                    strict_types: false,
                },
                p.diags,
            )
        }
    }
}

/// Does `raw` lex and parse as exactly one expression?
///
/// The lexer calls this on every interpolation-hole capture. Its quote
/// tracking cannot distinguish a hole's own `"` from the closing quote of the
/// literal being lexed, so a literal like `"a{b" + "c}d"` captures
/// `b" + "c` and stops at a `}` that lives past the literal's end. That text
/// is never a valid expression, so rejecting the capture makes the `{`
/// literal and the literal ends where it really does. `depth` bounds the
/// re-lex recursion (each capture re-lexes, which can capture again).
pub(crate) fn hole_is_expression(raw: &str, depth: u32) -> bool {
    let toks = match crate::lexer::Lexer::with_depth(raw, Arc::from("<interp>"), depth).tokenize() {
        Ok(t) => t,
        Err(_) => return false,
    };
    let mut sub = Parser {
        toks,
        saw_bigint_lit: false,
        saw_yield: false,
        pos: 0,
        depth: crate::lexer::MAX_INTERP_DEPTH as usize,
        expr_depth: 0,
        value_block_depth: 0,
        in_match_guard: false,
        recovering: false,
        diags: Vec::new(),
        speculative: false,
        pending_gt: false,
        html_tmp_id: 0,
        allow_range: true,
        strict_types: false,
    };
    match sub.parse_expr() {
        Ok(expr) => {
            if !sub.at(&TokenKind::Eof) {
                return false;
            }
            if matches!(expr, crate::ast::Expr::Str(..)) {
                return false;
            }
            true
        }
        Err(_) => false,
    }
}

/// Parse one expression from source.
///
/// The debugger's `print`/`watch`/`repl` need to evaluate a fragment against
/// an existing environment; `parse_program` would require a whole program.
/// Trailing input is an error: `x = 1` is a statement, not an expression, and
/// ignoring the tail would evaluate something the user did not type.
pub fn parse_expression(src: &str, file: std::sync::Arc<str>) -> SpidResult<Expr> {
    let toks = crate::lexer::Lexer::new(src, file).tokenize()?;
    if toks.is_empty() {
        return Err(crate::diagnostics::Diagnostic::new(
            Phase::Parser,
            "empty expression",
        ));
    }
    let mut p = Parser {
        toks,
        saw_bigint_lit: false,
        saw_yield: false,
        pos: 0,
        depth: 0,
        expr_depth: 0,
        value_block_depth: 0,
        in_match_guard: false,
        recovering: false,
        diags: Vec::new(),
        speculative: false,
        pending_gt: false,
        html_tmp_id: 0,
        allow_range: true,
        strict_types: false,
    };
    let e = p.parse_expr()?;
    if !p.at(&TokenKind::Eof) {
        return Err(crate::diagnostics::Diagnostic::new(
            Phase::Parser,
            "trailing input after the expression",
        ));
    }
    Ok(e)
}

impl Parser {
    // ---- token helpers -------------------------------------------------

    fn kind(&self) -> &TokenKind {
        &self.toks[self.pos].kind
    }

    fn peek_kind(&self, n: usize) -> &TokenKind {
        // `saturating_sub`: an empty stream would otherwise underflow here even
        // if a caller slipped past `parse`'s guard.
        let last = self.toks.len().saturating_sub(1);
        let i = (self.pos + n).min(last);
        &self.toks[i].kind
    }

    fn span(&self) -> Span {
        self.toks[self.pos].span.clone()
    }

    fn prev_span(&self) -> Span {
        self.toks[self.pos.saturating_sub(1)].span.clone()
    }

    fn at_kw(&self, kw: Keyword) -> bool {
        matches!(self.kind(), TokenKind::Kw(k) if *k == kw)
    }

    fn eat_kw(&mut self, kw: Keyword) -> bool {
        if self.at_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn at(&self, k: &TokenKind) -> bool {
        self.kind() == k
    }

    fn eat(&mut self, k: &TokenKind) -> bool {
        if self.at(k) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, k: &TokenKind, what: &str) -> SpidResult<()> {
        if self.eat(k) {
            Ok(())
        } else {
            Err(err_at(
                Phase::Parser,
                self.span(),
                format!("expected {}, found {}", what, describe(self.kind())),
            ))
        }
    }

    /// LB-50: expect the terminating `;` of a `let`/`const` statement. When the
    /// next token sits on a later line (e.g. an unterminated `let x = if ... { ... } else { ... }`),
    /// anchor the diagnostic on the end of the unterminated statement rather
    /// than on the innocent following declaration.
    fn expect_stmt_semi(&mut self, stmt_kw: &str, stmt_start: &Span) -> SpidResult<()> {
        if self.eat(&TokenKind::Semi) {
            return Ok(());
        }
        let prev = self.prev_span();
        let cur = self.span();
        if !self.at(&TokenKind::Eof) && cur.line > prev.line {
            let prev_line = prev.line;
            let mut d = err_at(
                Phase::Parser,
                prev,
                format!(
                    "expected ';' to end this {} (before {} on line {})",
                    stmt_kw,
                    describe(self.kind()),
                    cur.line
                ),
            );
            if stmt_start.line != prev_line {
                d = d.with_note(format!(
                    "{} statement started at line {}:{}",
                    stmt_kw, stmt_start.line, stmt_start.col
                ));
            }
            return Err(d);
        }
        Err(err_at(
            Phase::Parser,
            if self.at(&TokenKind::Eof) { prev } else { cur },
            format!(
                "expected ';' after {}, found {}",
                stmt_kw,
                describe(self.kind())
            ),
        ))
    }

    /// Take the owned string out of an `Ident` token in place (zero clone) so
    /// consumed token strings do not stay duplicated inside `self.toks` during
    /// large-file parsing (`SRV-PERF1`).
    fn expect_ident(&mut self) -> SpidResult<(String, Span)> {
        let p = self.pos.min(self.toks.len().saturating_sub(1));
        if self.speculative {
            return match self.toks[p].kind.clone() {
                TokenKind::Ident(s) => {
                    let sp = self.toks[p].span.clone();
                    self.pos += 1;
                    Ok((s, sp))
                }
                TokenKind::Kw(Keyword::SelfKw) => {
                    let sp = self.toks[p].span.clone();
                    self.pos += 1;
                    Ok(("self".to_string(), sp))
                }
                _ => Err(err_at(
                    Phase::Parser,
                    self.span(),
                    format!("expected an identifier, found {}", describe(self.kind())),
                )),
            };
        }
        match &mut self.toks[p].kind {
            TokenKind::Ident(s) => {
                let name = std::mem::take(s);
                let sp = self.toks[p].span.clone();
                self.toks[p].kind = TokenKind::Eof;
                self.pos += 1;
                Ok((name, sp))
            }
            TokenKind::Kw(Keyword::SelfKw) => {
                let sp = self.toks[p].span.clone();
                self.pos += 1;
                Ok(("self".to_string(), sp))
            }
            _ => Err(err_at(
                Phase::Parser,
                self.span(),
                format!("expected an identifier, found {}", describe(self.kind())),
            )),
        }
    }

    fn expect_kw(&mut self, kw: Keyword) -> SpidResult<Span> {
        if self.at_kw(kw) {
            let sp = self.span();
            self.pos += 1;
            Ok(sp)
        } else {
            Err(err_at(
                Phase::Parser,
                self.span(),
                format!(
                    "expected '{}', found {}",
                    kw.as_str(),
                    describe(self.kind())
                ),
            ))
        }
    }

    fn err_here(&self, msg: impl Into<String>) -> crate::diagnostics::Diagnostic {
        err_at(Phase::Parser, self.span(), msg)
    }

    /// Synchronize to the next statement or declaration boundary after a syntax
    /// error in `recovering` mode (R6.1). Consumes a trailing `;` if reached;
    /// stops *before* statement-start keywords, `@`, `}`, or `EOF` (never
    /// consumes braces inside blocks so enclosing `parse_block` loops stay
    /// balanced; at top level `depth == 0`, an unmatched `}` is consumed so
    /// recovery advances instead of emitting repeated errors on the same token).
    fn synchronize(&mut self, start_pos: usize) {
        if self.pos == start_pos
            && !self.at(&TokenKind::Eof)
            && (self.depth == 0 || !self.at(&TokenKind::RBrace))
        {
            self.pos += 1;
        }
        while !self.at(&TokenKind::Eof) {
            if self.at(&TokenKind::Semi) {
                self.pos += 1;
                return;
            }
            if (self.depth > 0 && self.at(&TokenKind::RBrace)) || self.at(&TokenKind::At) {
                return;
            }
            if matches!(
                self.kind(),
                TokenKind::Kw(
                    Keyword::Fn
                        | Keyword::Let
                        | Keyword::Const
                        | Keyword::If
                        | Keyword::While
                        | Keyword::For
                        | Keyword::Break
                        | Keyword::Continue
                        | Keyword::Return
                        | Keyword::Import
                        | Keyword::Try
                        | Keyword::Throw
                        | Keyword::Class
                        | Keyword::Abstract
                        | Keyword::Interface
                        | Keyword::Public
                        | Keyword::Private
                        | Keyword::Spawn
                        | Keyword::Async
                        | Keyword::Enum
                )
            ) {
                return;
            }
            self.pos += 1;
        }
    }

    fn record_recovery_err(&mut self, d: crate::diagnostics::Diagnostic, start_pos: usize) -> bool {
        self.diags.push(d);
        if self.diags.len() >= MAX_PARSE_DIAGS {
            // PAR-02: make the truncation explicit instead of silently dropping
            // every later syntax error. The notice is the final entry and pushes
            // the vector to MAX_PARSE_DIAGS + 1; callers that gate on
            // `diags.len() < MAX_PARSE_DIAGS` stop adding real errors here.
            self.diags.push(crate::diagnostics::Diagnostic::new(
                Phase::Parser,
                format!(
                    "too many syntax errors ({} shown); further parser diagnostics suppressed",
                    MAX_PARSE_DIAGS
                ),
            ));
            self.pending_gt = false;
            self.pos = self.toks.len().saturating_sub(1);
            return false;
        }
        self.synchronize(start_pos);
        if self.depth == 0 && self.pos == start_pos && !self.at(&TokenKind::Eof) {
            self.pos += 1;
        }
        true
    }

    // ---- program -------------------------------------------------------

    fn parse_program(&mut self) -> SpidResult<Program> {
        let mut stmts = Vec::new();
        let mut seen_non_import = false;
        self.parse_program_into(&mut stmts, &mut seen_non_import)?;
        Ok(finalize_program(
            stmts,
            self.saw_yield,
            self.saw_bigint_lit,
            self.strict_types,
        ))
    }

    fn parse_program_into(
        &mut self,
        stmts: &mut Vec<Stmt>,
        seen_non_import: &mut bool,
    ) -> SpidResult<()> {
        while !self.at(&TokenKind::Eof) {
            let item_start = self.pos;
            let step: SpidResult<()> = (|| {
                if self.at(&TokenKind::At) {
                    let decs = self.parse_decorators()?;
                    let mut derives = Vec::new();
                    let mut rt_decs = Vec::new();
                    for dec in decs {
                        if matches!(&dec, Expr::Ident(n, _) if n == "strict") {
                            self.strict_types = true;
                            continue;
                        }
                        if let Expr::Call {
                            ref callee,
                            ref args,
                            ref span,
                            ..
                        } = dec
                        {
                            if matches!(callee.as_ref(), Expr::Ident(n, _) if n == "derive") {
                                if args.is_empty() {
                                    return Err(err_at(
                                        Phase::Parser,
                                        span.clone(),
                                        "@derive(...) requires at least one trait (Eq, Display, or Json)",
                                    ));
                                }
                                for a in args {
                                    match a {
                                        Expr::Ident(tname, tspan) => {
                                            if !matches!(tname.as_str(), "Eq" | "Display" | "Json")
                                            {
                                                return Err(err_at(
                                                    Phase::Parser,
                                                    tspan.clone(),
                                                    format!(
                                                        "unknown derive trait '{}'; expected Eq, Display, or Json",
                                                        tname
                                                    ),
                                                ));
                                            }
                                            if !derives.iter().any(|d| d == tname) {
                                                derives.push(tname.clone());
                                            }
                                        }
                                        _ => {
                                            return Err(err_at(
                                                Phase::Parser,
                                                a.span().clone(),
                                                "@derive(...) expects trait names (Eq, Display, or Json)",
                                            ));
                                        }
                                    }
                                }
                                continue;
                            }
                        }
                        rt_decs.push(dec);
                    }
                    if derives.is_empty() && rt_decs.is_empty() {
                        // Standalone `@strict` directive (may precede imports or declarations).
                        return Ok(());
                    }
                    *seen_non_import = true;
                    let mut decl = self.parse_declaration()?;
                    if !derives.is_empty() {
                        match &mut decl {
                            Stmt::Class(c) => c.derives.extend(derives),
                            Stmt::Enum(e) => e.derives.extend(derives),
                            _ => {
                                return Err(self.err_here(
                                    "@derive(...) must precede a class or enum declaration",
                                ));
                            }
                        }
                    }
                    if rt_decs.is_empty() {
                        stmts.push(decl);
                        return Ok(());
                    }
                    let name = match &decl {
                        Stmt::Fn(f) => f.name.clone(),
                        Stmt::Class(c) => Some(c.name.clone()),
                        _ => None,
                    };
                    let Some(name) = name else {
                        return Err(self.err_here(
                            "a decorator must precede a function or a class declaration",
                        ));
                    };
                    stmts.push(decl);
                    // Bottom-up, like Python: the last decorator is applied first.
                    for dec in rt_decs.into_iter().rev() {
                        let sp = self.prev_span();
                        let call = Expr::Call {
                            callee: Box::new(dec),
                            type_args: Vec::new(),
                            args: vec![Expr::Ident(name.clone(), sp.clone())],
                            span: sp.clone(),
                        };
                        stmts.push(Stmt::Expr(Expr::Assign {
                            target: Box::new(Expr::Ident(name.clone(), sp.clone())),
                            op: crate::ast::AssignOp::Assign,
                            value: Box::new(call),
                            span: sp,
                        }));
                    }
                    return Ok(());
                }
                if self.at_kw(Keyword::Import) {
                    if *seen_non_import {
                        return Err(self.err_here("import must appear before other declarations"));
                    }
                    stmts.push(self.parse_import()?);
                } else {
                    *seen_non_import = true;
                    stmts.push(self.parse_declaration()?);
                }
                Ok(())
            })();
            if let Err(d) = step {
                if self.recovering {
                    if !self.record_recovery_err(d, item_start) {
                        break;
                    }
                } else {
                    return Err(d);
                }
            }
        }
        Ok(())
    }

    /// `@name` or `@name(args)`, one or more in a row.
    fn parse_decorators(&mut self) -> SpidResult<Vec<Expr>> {
        let mut out = Vec::new();
        while self.at(&TokenKind::At) {
            self.pos += 1;
            let sp = self.span();
            let mut dec = match self.kind().clone() {
                TokenKind::Ident(name) => {
                    self.pos += 1;
                    Expr::Ident(name, sp.clone())
                }
                _ => {
                    return Err(self.err_here(
                        "a decorator must be a name or a call, e.g. `@memo` or `@cache(10)`",
                    ))
                }
            };
            if self.at(&TokenKind::LParen) {
                let args = self.parse_args()?;
                let span = join(sp, self.prev_span());
                dec = Expr::Call {
                    callee: Box::new(dec),
                    type_args: Vec::new(),
                    args,
                    span,
                };
            }
            out.push(dec);
        }
        Ok(out)
    }

    fn parse_import(&mut self) -> SpidResult<Stmt> {
        let sp = self.expect_kw(Keyword::Import)?;
        if self.eat(&TokenKind::LBrace) {
            let mut specs = Vec::new();
            while !self.at(&TokenKind::RBrace) {
                let (export_name, _) = self.expect_ident()?;
                if self.eat_kw(Keyword::As) {
                    let (local_name, _) = self.expect_ident()?;
                    specs.push(format!("{}:{}", export_name, local_name));
                } else {
                    specs.push(export_name);
                }
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            if specs.is_empty() {
                return Err(self.err_here("selective import requires at least one symbol"));
            }
            self.expect(&TokenKind::RBrace, "'}' after selective import list")?;
            match self.kind() {
                TokenKind::Ident(s) if s == "from" => {
                    self.pos += 1;
                }
                _ => return Err(self.err_here("expected 'from' after selective import list")),
            }
            let path = match self.kind().clone() {
                TokenKind::Str(s) => {
                    self.pos += 1;
                    s
                }
                _ => return Err(self.err_here(
                    "import expects a quoted module path, e.g. import { a } from \"math_util\";",
                )),
            };
            self.expect(&TokenKind::Semi, "';' after import")?;
            return Ok(Stmt::Import {
                path,
                alias: Some(format!("{{{}}}", specs.join(","))),
                span: sp,
            });
        }
        let path = match self.kind().clone() {
            TokenKind::Str(s) => {
                self.pos += 1;
                s
            }
            _ => {
                return Err(self
                    .err_here("import expects a quoted module path, e.g. import \"math_util\";"))
            }
        };
        let alias = if self.eat_kw(Keyword::As) {
            let (name, _) = self.expect_ident()?;
            Some(name)
        } else {
            None
        };
        self.expect(&TokenKind::Semi, "';' after import")?;
        Ok(Stmt::Import {
            path,
            alias,
            span: sp,
        })
    }

    fn parse_declaration(&mut self) -> SpidResult<Stmt> {
        // A module-level `public` / `private` may precede any declaration:
        // fn, class, interface, const, or let. `private` is the default.
        let mut vis = Vis::Private;
        let mut had_vis = false;
        if self.eat_kw(Keyword::Public) {
            vis = Vis::Public;
            had_vis = true;
        } else if self.eat_kw(Keyword::Private) {
            had_vis = true;
        }
        // `extern fn …;` — an FFI declaration. `extern` is not a keyword (it
        // must remain usable as an ordinary identifier), so this is a
        // two-token lookahead rather than a keyword arm. Works with or
        // without a visibility prefix (`public extern fn` exports the FFI
        // symbol from its module).
        if matches!(self.kind(), TokenKind::Ident(w) if w == "extern") {
            let save = self.pos;
            self.pos += 1;
            if self.at_kw(Keyword::Fn) {
                let pre_vis = if had_vis { Some(vis) } else { None };
                return Ok(Stmt::Fn(Box::new(self.parse_fn(false, pre_vis, true)?)));
            }
            self.pos = save;
        }
        // Contextual `type Alias[<T, ...>] = <TypeExpr>;`.
        if matches!(self.kind(), TokenKind::Ident(w) if w == "type")
            && matches!(self.peek_kind(1), TokenKind::Ident(_))
        {
            let save = self.pos;
            let start = self.span();
            self.pos += 1;
            let (name, _) = self.expect_ident()?;
            let is_alias = if self.at(&TokenKind::Assign) {
                true
            } else if self.at(&TokenKind::Lt) {
                // Scan balanced `<...>` and check for `=`.
                let mut i = self.pos;
                let mut depth = 0i32;
                let mut found = false;
                while i < self.toks.len() {
                    match self.toks[i].kind {
                        TokenKind::Lt => depth += 1,
                        TokenKind::Gt => {
                            depth -= 1;
                            if depth == 0 {
                                found = matches!(
                                    self.toks.get(i + 1).map(|t| &t.kind),
                                    Some(TokenKind::Assign)
                                );
                                break;
                            }
                        }
                        TokenKind::Semi | TokenKind::LBrace | TokenKind::Eof => break,
                        _ => {}
                    }
                    i += 1;
                }
                found
            } else {
                false
            };
            if is_alias {
                let (type_params, _) = self.parse_type_params()?;
                self.expect(&TokenKind::Assign, "'=' after type alias name")?;
                let target = self.parse_type()?;
                let end = self.span();
                self.expect(&TokenKind::Semi, "';' after type alias")?;
                return Ok(Stmt::TypeAlias(Box::new(crate::ast::TypeAliasDecl {
                    vis,
                    name,
                    type_params,
                    target,
                    span: join(start, end),
                })));
            }
            self.pos = save;
        }
        match self.kind() {
            TokenKind::Kw(Keyword::Fn) | TokenKind::Kw(Keyword::Async) => Ok(Stmt::Fn(Box::new(
                self.parse_fn(false, if had_vis { Some(vis) } else { None }, false)?,
            ))),
            TokenKind::Kw(Keyword::Class) => {
                Ok(Stmt::Class(Box::new(self.parse_class(vis, false)?)))
            }
            TokenKind::Kw(Keyword::Abstract) => {
                self.pos += 1;
                if !self.at_kw(Keyword::Class) {
                    return Err(self.err_here("`abstract` must be followed by `class`"));
                }
                Ok(Stmt::Class(Box::new(self.parse_class(vis, true)?)))
            }
            TokenKind::Kw(Keyword::Interface) => {
                Ok(Stmt::Interface(Box::new(self.parse_interface(vis)?)))
            }
            TokenKind::Kw(Keyword::Enum) => Ok(Stmt::Enum(Box::new(self.parse_enum(vis)?))),
            TokenKind::Kw(Keyword::Let) | TokenKind::Kw(Keyword::Const) => {
                let s = self.parse_statement()?;
                // attach the visibility the declaration carried
                Ok(match s {
                    Stmt::Let {
                        name,
                        ty,
                        value,
                        span,
                        ..
                    } => Stmt::Let {
                        vis,
                        name,
                        ty,
                        value,
                        span,
                    },
                    Stmt::Const {
                        name,
                        ty,
                        value,
                        span,
                        ..
                    } => Stmt::Const {
                        vis,
                        name,
                        ty,
                        value,
                        span,
                    },
                    Stmt::LetTuple {
                        names, value, span, ..
                    } => Stmt::LetTuple {
                        vis,
                        names,
                        value,
                        span,
                    },
                    Stmt::LetPat {
                        pattern,
                        value,
                        span,
                        ..
                    } => Stmt::LetPat {
                        vis,
                        pattern,
                        value,
                        span,
                    },
                    other => {
                        if had_vis {
                            return Err(self.err_here(
                                "public/private must precede a fn, class, interface, const, or let",
                            ));
                        }
                        other
                    }
                })
            }
            _ => {
                if had_vis {
                    return Err(self.err_here(
                        "public/private must precede a fn, class, interface, const, or let",
                    ));
                }
                if matches!(self.kind(), TokenKind::Ident(s) if s == "function")
                    && matches!(self.peek_kind(1), TokenKind::Ident(_))
                {
                    let sp = self.span();
                    return Err(err_at(Phase::Parser, sp.clone(), "unexpected 'function'")
                        .with_help("use 'fn' instead of 'function' to declare functions in Spid3r")
                        .with_fix("Replace 'function' with 'fn'", sp, "fn"));
                }
                self.parse_statement()
            }
        }
    }

    // ---- functions -----------------------------------------------------

    /// `allow_anon` permits the nameless `fn(...) {...}` literal form.
    /// `pre_vis` is the visibility already read by a caller (module-level
    /// declarations); when None the keyword is read here (class bodies).
    fn parse_fn(
        &mut self,
        allow_anon: bool,
        pre_vis: Option<Vis>,
        is_extern: bool,
    ) -> SpidResult<FnProto> {
        let start = self.span();
        let mut vis = pre_vis.unwrap_or(Vis::Private);
        if pre_vis.is_none() {
            if self.eat_kw(Keyword::Public) {
                vis = Vis::Public;
            } else if self.eat_kw(Keyword::Private) {
                vis = Vis::Private;
            }
        }
        let is_async = self.eat_kw(Keyword::Async);
        self.expect_kw(Keyword::Fn)?;
        let name = match self.kind().clone() {
            TokenKind::Ident(s) => {
                self.pos += 1;
                Some(s)
            }
            TokenKind::Kw(Keyword::New) => {
                // inside classes the constructor is `fn new(...)`
                self.pos += 1;
                Some("new".to_string())
            }
            _ if allow_anon && matches!(self.kind(), TokenKind::LParen) => None,
            _ => {
                return Err(self.err_here(format!(
                    "expected a function name, found {}",
                    describe(self.kind())
                )))
            }
        };
        if name.is_none() && !allow_anon {
            return Err(self.err_here("a function declaration needs a name"));
        }
        let (type_params, type_bounds) = self.parse_type_params()?;
        let (params, is_variadic) = self.parse_params_inner(is_extern)?;
        let ret = if self.eat(&TokenKind::Arrow) {
            Some(self.parse_type()?)
        } else {
            None
        };
        // An extern declaration has no body: it ends at the semicolon, and the
        // backend links the symbol instead.
        let body = if is_extern {
            let semi = self.span();
            self.expect(&TokenKind::Semi, "';'")?;
            Block {
                stmts: Vec::new(),
                span: semi,
            }
        } else {
            self.parse_block()?
        };
        let span = join(start, body.span.clone());
        Ok(FnProto {
            vis,
            is_async,
            is_extern,
            is_variadic,
            name,
            params,
            ret: ret.map(Box::new),
            type_params,
            type_bounds,
            body,
            span,
        })
    }

    fn parse_params(&mut self) -> SpidResult<Vec<Param>> {
        Ok(self.parse_params_inner(false)?.0)
    }

    fn parse_params_inner(&mut self, allow_variadic: bool) -> SpidResult<(Vec<Param>, bool)> {
        self.expect(&TokenKind::LParen, "'('")?;
        let mut params = Vec::new();
        let mut is_variadic = false;
        // Defaults are trailing-only: once `p = v` appears, every parameter
        // after it needs one too (the arity range is otherwise ambiguous).
        let mut seen_default = false;
        if !self.at(&TokenKind::RParen) {
            loop {
                if self.at(&TokenKind::DotDot) || self.at(&TokenKind::Dot) {
                    if !allow_variadic {
                        return Err(self.err_here(
                            "variadic '...' is only supported on extern fn declarations",
                        ));
                    }
                    if self.eat(&TokenKind::DotDot) {
                        self.expect(&TokenKind::Dot, "'.'")?;
                    } else {
                        self.expect(&TokenKind::Dot, "'.'")?;
                        self.expect(&TokenKind::Dot, "'.'")?;
                        self.expect(&TokenKind::Dot, "'.'")?;
                    }
                    if params.is_empty() {
                        return Err(self.err_here(
                            "variadic extern fn requires at least one fixed parameter before '...'",
                        ));
                    }
                    if !self.at(&TokenKind::RParen) {
                        return Err(self.err_here("variadic '...' must be the last parameter"));
                    }
                    is_variadic = true;
                    break;
                }
                let sp = self.span();
                let (name, _) = self.expect_ident()?;
                let ty = if self.eat(&TokenKind::Colon) {
                    Some(self.parse_type()?)
                } else {
                    None
                };
                let default = if self.eat(&TokenKind::Assign) {
                    seen_default = true;
                    Some(self.parse_expr()?)
                } else if seen_default {
                    return Err(self.err_here(format!(
                        "parameter '{}' needs a default value: once one parameter has \
                         a default, every parameter after it must have one",
                        name
                    )));
                } else {
                    None
                };
                if name == "self" && default.is_some() {
                    return Err(self.err_here("the receiver 'self' cannot have a default value"));
                }
                params.push(Param {
                    name,
                    ty: ty.map(Box::new),
                    default: default.map(Box::new),
                    span: sp,
                });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::RParen, "')'")?;
        Ok((params, is_variadic))
    }

    fn expect_type_gt(&mut self) -> SpidResult<()> {
        // PAR-03: the second half of a previously split `>>` is virtual; do
        // not touch `self.toks` at all.
        if self.pending_gt {
            self.pending_gt = false;
            return Ok(());
        }
        if self.eat(&TokenKind::Gt) {
            return Ok(());
        }
        if self.at(&TokenKind::Shr) {
            self.pos += 1;
            self.pending_gt = true;
            return Ok(());
        }
        self.expect(&TokenKind::Gt, "'>'")
    }

    fn parse_type_arg_list(&mut self) -> SpidResult<Vec<TypeExpr>> {
        let mut args = Vec::new();
        if !self.at(&TokenKind::Gt) && !self.at(&TokenKind::Shr) {
            loop {
                args.push(self.parse_type()?);
                if self.pending_gt || !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_type_gt()?;
        Ok(args)
    }

    fn parse_single_type(&mut self) -> SpidResult<TypeExpr> {
        // Tuple type annotation: `(T1, T2, ...)` (`p3_t2`).
        if self.at(&TokenKind::LParen) {
            let sp = self.span();
            self.pos += 1;
            let mut args = Vec::new();
            if !self.at(&TokenKind::RParen) {
                loop {
                    args.push(self.parse_type()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    if self.at(&TokenKind::RParen) {
                        break;
                    }
                }
            }
            self.expect(&TokenKind::RParen, "')'")?;
            let nullable = !self.pending_gt && self.eat(&TokenKind::Question);
            return Ok(TypeExpr {
                name: "tuple".to_string(),
                args,
                nullable,
                union: Vec::new(),
                span: sp,
            });
        }
        // Callable type annotation: `fn(T1, T2) -> R` (`p3_t1`).
        // Packed as `name = "fn"`, `args = [ret, params...]`.
        if self.at_kw(Keyword::Fn) {
            let sp = self.span();
            self.pos += 1;
            let mut args = Vec::new();
            if self.eat(&TokenKind::LParen) {
                let mut params = Vec::new();
                if !self.at(&TokenKind::RParen) {
                    loop {
                        params.push(self.parse_type()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                        if self.at(&TokenKind::RParen) {
                            break;
                        }
                    }
                }
                self.expect(&TokenKind::RParen, "')'")?;
                let ret = if self.eat(&TokenKind::Arrow) {
                    self.parse_single_type()?
                } else {
                    TypeExpr {
                        name: "any".to_string(),
                        args: Vec::new(),
                        nullable: false,
                        union: Vec::new(),
                        span: sp.clone(),
                    }
                };
                args.push(ret);
                args.extend(params);
            }
            let nullable = !self.pending_gt && self.eat(&TokenKind::Question);
            return Ok(TypeExpr {
                name: "fn".to_string(),
                args,
                nullable,
                union: Vec::new(),
                span: sp,
            });
        }
        let (name, span) = match self.kind().clone() {
            TokenKind::Kw(Keyword::Null) => {
                let sp = self.span();
                self.pos += 1;
                ("null".to_string(), sp)
            }
            _ => self.expect_ident()?,
        };
        let args = if self.eat(&TokenKind::Lt) {
            self.parse_type_arg_list()?
        } else {
            Vec::new()
        };
        let nullable = !self.pending_gt && self.eat(&TokenKind::Question);
        Ok(TypeExpr {
            name,
            args,
            nullable,
            union: Vec::new(),
            span,
        })
    }

    fn parse_type(&mut self) -> SpidResult<TypeExpr> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(err_at(
                Phase::Parser,
                self.span(),
                format!("nesting deeper than {} levels", MAX_PARSE_DEPTH),
            ));
        }
        self.depth += 1;
        let res = (|| {
            let mut first = self.parse_single_type()?;
            while !self.pending_gt && self.eat(&TokenKind::Pipe) {
                let next = self.parse_single_type()?;
                first.union.push(next);
            }
            Ok(first)
        })();
        self.depth -= 1;
        res
    }

    // ---- classes and interfaces ----------------------------------------

    /// Parse `<T, U: Bound>` type parameters and optional constraint bounds.
    fn parse_type_params(&mut self) -> SpidResult<(Vec<String>, Vec<Option<String>>)> {
        if !self.eat(&TokenKind::Lt) {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut names = Vec::new();
        let mut bounds = Vec::new();
        if !self.at(&TokenKind::Gt) {
            loop {
                let (name, _) = self.expect_ident()?;
                let bound = if self.eat(&TokenKind::Colon) {
                    Some(self.expect_ident()?.0)
                } else {
                    None
                };
                names.push(name);
                bounds.push(bound);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::Gt, "'>'")?;
        Ok((names, bounds))
    }

    fn parse_class(&mut self, vis: Vis, is_abstract: bool) -> SpidResult<ClassDecl> {
        let start = self.expect_kw(Keyword::Class)?;
        let (name, _) = self.expect_ident()?;
        let (type_params, type_bounds) = self.parse_type_params()?;
        let parent = if self.eat_kw(Keyword::Extends) {
            Some(self.expect_ident()?.0)
        } else {
            None
        };
        let mut interfaces = Vec::new();
        if self.eat_kw(Keyword::Implements) {
            interfaces.push(self.expect_ident()?.0);
            while self.eat(&TokenKind::Comma) {
                interfaces.push(self.expect_ident()?.0);
            }
        }
        self.expect(&TokenKind::LBrace, "'{' to open the class body")?;
        let mut fields = Vec::new();
        let mut methods = Vec::new();
        let mut abstracts: Vec<String> = Vec::new();
        while !self.at(&TokenKind::RBrace) {
            if self.at(&TokenKind::Eof) {
                return Err(self.err_here("unterminated class body"));
            }
            let mut is_abstract_method = self.eat_kw(Keyword::Abstract);
            let vis = if self.eat_kw(Keyword::Public) {
                Vis::Public
            } else {
                let _ = self.eat_kw(Keyword::Private);
                Vis::Private
            };
            if !is_abstract_method && self.eat_kw(Keyword::Abstract) {
                is_abstract_method = true;
            }
            let is_static_method = if matches!(self.kind(), TokenKind::Ident(s) if s == "static") {
                self.pos += 1;
                true
            } else {
                false
            };
            if self.eat_kw(Keyword::Let) {
                let (fname, fspan) = self.expect_ident()?;
                let ty = if self.eat(&TokenKind::Colon) {
                    Some(self.parse_type()?)
                } else {
                    None
                };
                self.expect(&TokenKind::Semi, "';' after field declaration")?;
                fields.push(FieldDecl {
                    name: fname,
                    vis,
                    ty,
                    span: fspan,
                });
            } else if is_abstract_method
                || is_static_method
                || self.at_kw(Keyword::Fn)
                || self.at_kw(Keyword::Async)
            {
                let is_async = self.eat_kw(Keyword::Async);
                let _ = self.eat_kw(Keyword::Fn);
                let (mut mname, mspan, is_op) = if self.at_kw(Keyword::New) {
                    let sp = self.span();
                    self.pos += 1;
                    ("new".to_string(), sp, false)
                } else if let Some(res) = self.try_parse_op_method_name()? {
                    res
                } else {
                    let (n, sp) = self.expect_ident()?;
                    (n, sp, false)
                };
                let mut params = self.parse_params()?;
                if (is_static_method || is_op)
                    && mname != "new"
                    && params.first().map(|p| p.name.as_str()) != Some("self")
                {
                    params.insert(
                        0,
                        Param {
                            name: "self".to_string(),
                            ty: None,
                            default: None,
                            span: mspan.clone(),
                        },
                    );
                }
                if is_op && mname == "__sub_or_neg__" {
                    mname = if params.len() == 1 {
                        "__neg__".to_string()
                    } else {
                        "__sub__".to_string()
                    };
                }
                let ret = if self.eat(&TokenKind::Arrow) || self.eat(&TokenKind::Colon) {
                    Some(self.parse_type()?)
                } else {
                    None
                };
                if is_abstract_method || (is_abstract && self.at(&TokenKind::Semi)) {
                    self.expect(&TokenKind::Semi, "';' after an abstract method")?;
                    let semi = self.prev_span();
                    abstracts.push(mname.clone());
                    methods.push(FnProto {
                        vis,
                        is_async,
                        is_extern: false,
                        is_variadic: false,
                        name: Some(mname),
                        params,
                        ret: ret.map(Box::new),
                        type_params: Vec::new(),
                        type_bounds: Vec::new(),
                        body: Block {
                            stmts: Vec::new(),
                            span: semi.clone(),
                        },
                        span: join(mspan, semi),
                    });
                } else {
                    let body = self.parse_block()?;
                    let body_span = body.span.clone();
                    methods.push(FnProto {
                        vis,
                        is_async,
                        is_extern: false,
                        is_variadic: false,
                        name: Some(mname),
                        params,
                        ret: ret.map(Box::new),
                        type_params: Vec::new(),
                        type_bounds: Vec::new(),
                        body,
                        span: join(mspan, body_span),
                    });
                }
            } else if self.at_kw(Keyword::New) {
                // constructor shorthand: `new(params) { ... }`
                let sp = self.expect_kw(Keyword::New)?;
                let params = self.parse_params()?;
                let body = self.parse_block()?;
                let body_span = body.span.clone();
                methods.push(FnProto {
                    vis,
                    is_async: false,
                    is_extern: false,
                    is_variadic: false,
                    name: Some("new".to_string()),
                    params,
                    ret: None,
                    type_params: Vec::new(),
                    type_bounds: Vec::new(),
                    body,
                    span: join(sp, body_span),
                });
            } else {
                return Err(self.err_here(format!(
                    "expected a field or method in class body, found {}",
                    describe(self.kind())
                )));
            }
        }
        let end = self.expect_kw_rbrace()?;
        Ok(ClassDecl {
            is_abstract,
            abstracts,
            vis,
            name,
            parent,
            interfaces,
            type_params,
            type_bounds,
            derives: Vec::new(),
            fields,
            methods,
            span: join(start, end),
        })
    }

    /// Parse symbolic operator name in `fn +(o)` / `fn -()` / `fn [](i)` / `fn []=(i, v)`.
    /// Returns `Ok(Some((dunder_name, span, true)))` when matched, `Ok(None)` for regular names.
    fn try_parse_op_method_name(&mut self) -> SpidResult<Option<(String, Span, bool)>> {
        let sp = self.span();
        match self.kind() {
            TokenKind::Kw(Keyword::And) => Err(err_at(
                Phase::Parser,
                sp,
                "short-circuit operator 'and' cannot be overloaded",
            )),
            TokenKind::Kw(Keyword::Or) => Err(err_at(
                Phase::Parser,
                sp,
                "short-circuit operator 'or' cannot be overloaded",
            )),
            TokenKind::AmpAmp => Err(err_at(
                Phase::Parser,
                sp,
                "short-circuit operator '&&' cannot be overloaded",
            )),
            TokenKind::PipePipe => Err(err_at(
                Phase::Parser,
                sp,
                "short-circuit operator '||' cannot be overloaded",
            )),
            TokenKind::QuestionQuestion => Err(err_at(
                Phase::Parser,
                sp,
                "short-circuit operator '??' cannot be overloaded",
            )),
            TokenKind::QuestionDot => Err(err_at(
                Phase::Parser,
                sp,
                "short-circuit operator '?.' cannot be overloaded",
            )),
            TokenKind::Plus => {
                self.pos += 1;
                Ok(Some(("__add__".to_string(), sp, true)))
            }
            TokenKind::Minus => {
                self.pos += 1;
                Ok(Some(("__sub_or_neg__".to_string(), sp, true)))
            }
            TokenKind::Star => {
                self.pos += 1;
                Ok(Some(("__mul__".to_string(), sp, true)))
            }
            TokenKind::Slash => {
                self.pos += 1;
                Ok(Some(("__div__".to_string(), sp, true)))
            }
            TokenKind::Percent => {
                self.pos += 1;
                Ok(Some(("__mod__".to_string(), sp, true)))
            }
            TokenKind::EqEq => {
                self.pos += 1;
                Ok(Some(("__eq__".to_string(), sp, true)))
            }
            TokenKind::BangEq => {
                self.pos += 1;
                Ok(Some(("__ne__".to_string(), sp, true)))
            }
            TokenKind::Lt => {
                self.pos += 1;
                Ok(Some(("__lt__".to_string(), sp, true)))
            }
            TokenKind::Le => {
                self.pos += 1;
                Ok(Some(("__le__".to_string(), sp, true)))
            }
            TokenKind::Gt => {
                self.pos += 1;
                Ok(Some(("__gt__".to_string(), sp, true)))
            }
            TokenKind::Ge => {
                self.pos += 1;
                Ok(Some(("__ge__".to_string(), sp, true)))
            }
            TokenKind::LBracket if matches!(self.peek_kind(1), TokenKind::RBracket) => {
                self.pos += 2;
                if self.eat(&TokenKind::Assign) {
                    Ok(Some((
                        "__setitem__".to_string(),
                        join(sp, self.prev_span()),
                        true,
                    )))
                } else {
                    Ok(Some((
                        "__getitem__".to_string(),
                        join(sp, self.prev_span()),
                        true,
                    )))
                }
            }
            _ => Ok(None),
        }
    }

    fn expect_kw_rbrace(&mut self) -> SpidResult<Span> {
        if self.eat(&TokenKind::RBrace) {
            Ok(self.prev_span())
        } else {
            Err(self.err_here("expected '}'"))
        }
    }

    /// `enum Name { A, B(x), C(x, y) }`
    fn parse_enum(&mut self, vis: Vis) -> SpidResult<EnumDecl> {
        let start = self.expect_kw(Keyword::Enum)?;
        let (name, _) = self.expect_ident()?;
        self.expect(&TokenKind::LBrace, "'{' to open the enum body")?;
        let mut variants = Vec::new();
        while !self.at(&TokenKind::RBrace) {
            if self.at(&TokenKind::Eof) {
                return Err(self.err_here("unterminated enum body"));
            }
            let (vname, vspan) = self.expect_ident()?;
            let mut fields = Vec::new();
            if self.eat(&TokenKind::LParen) {
                while !self.at(&TokenKind::RParen) {
                    let (fname, _) = self.expect_ident()?;
                    if self.eat(&TokenKind::Colon) {
                        let _ = self.parse_type()?;
                    }
                    fields.push(fname);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen, "')' after the variant's fields")?;
            }
            variants.push(VariantDecl {
                name: vname,
                fields,
                span: vspan,
            });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let end = self.expect_kw_rbrace()?;
        Ok(EnumDecl {
            vis,
            name,
            derives: Vec::new(),
            variants,
            span: join(start, end),
        })
    }

    fn parse_interface(&mut self, vis: Vis) -> SpidResult<InterfaceDecl> {
        let start = self.expect_kw(Keyword::Interface)?;
        let (name, _) = self.expect_ident()?;
        self.expect(&TokenKind::LBrace, "'{' to open the interface body")?;
        let mut methods = Vec::new();
        let mut default_methods = Vec::new();
        while !self.at(&TokenKind::RBrace) {
            if self.at(&TokenKind::Eof) {
                return Err(self.err_here("unterminated interface body"));
            }
            let _ = self.eat_kw(Keyword::Public);
            self.expect_kw(Keyword::Fn)?;
            let (mut mname, mspan, is_op) = if let Some(res) = self.try_parse_op_method_name()? {
                res
            } else {
                let (n, sp) = self.expect_ident()?;
                (n, sp, false)
            };
            let mut params = self.parse_params()?;
            if is_op && params.first().map(|p| p.name.as_str()) != Some("self") {
                params.insert(
                    0,
                    Param {
                        name: "self".to_string(),
                        ty: None,
                        default: None,
                        span: mspan.clone(),
                    },
                );
            }
            if is_op && mname == "__sub_or_neg__" {
                mname = if params.len() == 1 {
                    "__neg__".to_string()
                } else {
                    "__sub__".to_string()
                };
            }
            let ret = if self.eat(&TokenKind::Arrow) || self.eat(&TokenKind::Colon) {
                Some(self.parse_type()?)
            } else {
                None
            };
            if self.at(&TokenKind::LBrace) {
                let body = self.parse_block()?;
                let body_span = body.span.clone();
                default_methods.push(FnProto {
                    vis: Vis::Public,
                    is_async: false,
                    is_extern: false,
                    is_variadic: false,
                    name: Some(mname),
                    params,
                    ret: ret.map(Box::new),
                    type_params: Vec::new(),
                    type_bounds: Vec::new(),
                    body,
                    span: join(mspan, body_span),
                });
            } else {
                self.expect(&TokenKind::Semi, "';' after interface method")?;
                methods.push((mname, params, ret, mspan));
            }
        }
        let end = self.expect_kw_rbrace()?;
        Ok(InterfaceDecl {
            vis,
            name,
            methods,
            default_methods,
            span: join(start, end),
        })
    }

    // ---- statements ----------------------------------------------------

    fn parse_block(&mut self) -> SpidResult<Block> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(err_at(
                Phase::Parser,
                self.span(),
                format!("nesting deeper than {} levels", MAX_PARSE_DEPTH),
            ));
        }
        self.depth += 1;
        let res = (|| {
            let start = self
                .expect(&TokenKind::LBrace, "'{'")
                .map(|()| self.prev_span())?;
            let mut stmts = Vec::new();
            let mut max_depth = 0usize;
            while !self.at(&TokenKind::RBrace) {
                if self.at(&TokenKind::Eof) {
                    return Err(err_at(
                        Phase::Parser,
                        start,
                        "unterminated block; expected '}'",
                    ));
                }
                let stmt_start = self.pos;
                self.expr_depth = 0;
                match self.parse_statement() {
                    Ok(s) => {
                        max_depth = max_depth.max(self.expr_depth);
                        stmts.push(s);
                    }
                    Err(d) if self.recovering => {
                        if !self.record_recovery_err(d, stmt_start) {
                            break;
                        }
                    }
                    Err(d) => return Err(d),
                }
            }
            let end = self.expect_kw_rbrace()?;
            self.expr_depth = max_depth;
            Ok(Block {
                stmts,
                span: join(start, end),
            })
        })();
        self.depth -= 1;
        res
    }

    /// A block in value position: like `parse_block`, but the trailing
    /// expression may omit its `;`.
    fn parse_value_block(&mut self) -> SpidResult<Block> {
        self.value_block_depth += 1;
        let res = self.parse_block();
        self.value_block_depth -= 1;
        res
    }

    fn parse_statement(&mut self) -> SpidResult<Stmt> {
        match self.kind() {
            TokenKind::Kw(Keyword::Yield) => {
                let sp = self.expect_kw(Keyword::Yield)?;
                if self.at(&TokenKind::LParen) && self.peek_kind(1) == &TokenKind::RParen {
                    self.pos += 2;
                    self.expect(&TokenKind::Semi, "';' after yield()")?;
                    let span = join(sp.clone(), self.prev_span());
                    return Ok(Stmt::Expr(Expr::Call {
                        callee: Box::new(Expr::Ident("yield".to_string(), sp)),
                        type_args: Vec::new(),
                        args: Vec::new(),
                        span,
                    }));
                }
                self.saw_yield = true;
                let value = if self.at(&TokenKind::Semi) {
                    Expr::Null(sp.clone())
                } else {
                    self.parse_expr()?
                };
                self.expect(&TokenKind::Semi, "';' after yield")?;
                let span = join(sp, self.prev_span());
                Ok(Stmt::Yield {
                    value: Box::new(value),
                    span,
                })
            }

            TokenKind::Kw(Keyword::Let) if matches!(self.peek_kind(1), TokenKind::LParen) => {
                self.parse_let_tuple(Vis::Private)
            }
            TokenKind::Kw(Keyword::Let)
                if matches!(self.peek_kind(1), TokenKind::LBracket | TokenKind::LBrace) =>
            {
                self.parse_let_pat(Vis::Private)
            }
            TokenKind::Kw(Keyword::Let) => self.parse_let(true),
            TokenKind::Ident(s) if s == "defer" && self.is_defer_stmt() => {
                let sp = self.span();
                self.pos += 1;
                let body = self.parse_statement()?;
                let span = join(sp, body.span().clone());
                Ok(Stmt::Defer {
                    body: Box::new(body),
                    span,
                })
            }
            TokenKind::Kw(Keyword::Const) => self.parse_const(),
            TokenKind::Kw(Keyword::Fn) if matches!(self.peek_kind(1), TokenKind::Ident(_)) => Ok(
                Stmt::Fn(Box::new(self.parse_fn(false, Some(Vis::Private), false)?)),
            ),
            TokenKind::Kw(Keyword::Async)
                if matches!(self.peek_kind(1), TokenKind::Kw(Keyword::Fn))
                    && matches!(self.peek_kind(2), TokenKind::Ident(_)) =>
            {
                Ok(Stmt::Fn(Box::new(self.parse_fn(
                    false,
                    Some(Vis::Private),
                    false,
                )?)))
            }
            TokenKind::Label(lbl) if matches!(self.peek_kind(1), TokenKind::Colon) => {
                let lbl = lbl.clone();
                let lsp = self.span();
                self.pos += 2;
                match self.kind() {
                    TokenKind::Kw(Keyword::While) => self.parse_while(Some(lbl)),
                    TokenKind::Kw(Keyword::For) => self.parse_for(Some(lbl)),
                    _ => Err(err_at(
                        Phase::Parser,
                        lsp,
                        "loop label must precede 'while' or 'for'",
                    )),
                }
            }
            TokenKind::Ident(lbl)
                if matches!(self.peek_kind(1), TokenKind::Colon)
                    && matches!(
                        self.peek_kind(2),
                        TokenKind::Kw(Keyword::While | Keyword::For)
                    ) =>
            {
                let lbl = lbl.clone();
                self.pos += 2;
                match self.kind() {
                    TokenKind::Kw(Keyword::While) => self.parse_while(Some(lbl)),
                    TokenKind::Kw(Keyword::For) => self.parse_for(Some(lbl)),
                    _ => unreachable!(),
                }
            }
            TokenKind::Kw(Keyword::If) => self.parse_if(),
            TokenKind::Kw(Keyword::While) => self.parse_while(None),
            TokenKind::Kw(Keyword::For) => self.parse_for(None),
            TokenKind::Kw(Keyword::Return) => {
                let sp = self.span();
                self.pos += 1;
                let value = if self.at(&TokenKind::Semi) {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                self.expect(&TokenKind::Semi, "';' after return")?;
                Ok(Stmt::Return { value, span: sp })
            }
            TokenKind::Kw(Keyword::Break) => {
                let sp = self.span();
                self.pos += 1;
                let label = match self.kind().clone() {
                    TokenKind::Label(l) | TokenKind::Ident(l) => {
                        self.pos += 1;
                        Some(l)
                    }
                    _ => None,
                };
                self.expect(&TokenKind::Semi, "';' after break")?;
                Ok(Stmt::Break { label, span: sp })
            }
            TokenKind::Kw(Keyword::Continue) => {
                let sp = self.span();
                self.pos += 1;
                let label = match self.kind().clone() {
                    TokenKind::Label(l) | TokenKind::Ident(l) => {
                        self.pos += 1;
                        Some(l)
                    }
                    _ => None,
                };
                self.expect(&TokenKind::Semi, "';' after continue")?;
                Ok(Stmt::Continue { label, span: sp })
            }
            TokenKind::Kw(Keyword::Try) if matches!(self.peek_kind(1), TokenKind::LBrace) => {
                self.parse_try()
            }
            TokenKind::Kw(Keyword::Throw) => {
                let sp = self.span();
                self.pos += 1;
                let value = self.parse_expr()?;
                self.expect(&TokenKind::Semi, "';' after throw")?;
                Ok(Stmt::Throw { value, span: sp })
            }
            TokenKind::Kw(Keyword::Spawn) => {
                let sp = self.span();
                self.pos += 1;
                let callable = self.parse_expr()?;
                self.expect(&TokenKind::Semi, "';' after spawn")?;
                // Any expression that evaluates to a function: a `fn` literal,
                // a named function, a closure held in a variable, a method
                // reference. The runtime reports a clear error when the value is
                // not callable.
                Ok(Stmt::Spawn { callable, span: sp })
            }
            // A `match` in statement position: like `if`, the trailing `;` is
            // optional because the arm bodies are already delimited.
            TokenKind::Kw(Keyword::Match) => {
                let e = self.parse_match_expr()?;
                let _ = self.eat(&TokenKind::Semi);
                Ok(Stmt::Expr(e))
            }
            TokenKind::LBrace if !self.is_map_literal_at_lbrace() => {
                Ok(Stmt::Block(self.parse_block()?))
            }
            _ => {
                if matches!(self.kind(), TokenKind::Ident(s) if s == "function")
                    && matches!(self.peek_kind(1), TokenKind::Ident(_))
                {
                    let sp = self.span();
                    return Err(err_at(Phase::Parser, sp.clone(), "unexpected 'function'")
                        .with_help("use 'fn' instead of 'function' to declare functions in Spid3r")
                        .with_fix("Replace 'function' with 'fn'", sp, "fn"));
                }
                if self.is_switch_stmt_lookahead() {
                    let sp = self.span();
                    return Err(err_at(Phase::Parser, sp.clone(), "unexpected 'switch'")
                        .with_help("use 'match (expr) { ... }' instead of 'switch' in Spid3r")
                        .with_fix("Replace 'switch' with 'match'", sp, "match"));
                }
                let e = self.parse_expr()?;
                // The last expression of an `if`-expression branch is its
                // value, so the `;` is optional there.
                if !(self.value_block_depth > 0 && self.at(&TokenKind::RBrace)) {
                    self.expect(&TokenKind::Semi, "';' after expression")?;
                }
                Ok(Stmt::Expr(e))
            }
        }
    }

    fn is_switch_stmt_lookahead(&self) -> bool {
        if !matches!(self.kind(), TokenKind::Ident(s) if s == "switch") {
            return false;
        }
        match self.peek_kind(1) {
            TokenKind::Ident(_) => matches!(self.peek_kind(2), TokenKind::LBrace),
            TokenKind::LParen => {
                let mut idx = self.pos + 2;
                let mut depth = 1i32;
                while idx < self.toks.len() {
                    match &self.toks[idx].kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => {
                            depth -= 1;
                            if depth == 0 {
                                return self
                                    .toks
                                    .get(idx + 1)
                                    .is_some_and(|t| matches!(t.kind, TokenKind::LBrace));
                            }
                        }
                        TokenKind::Eof | TokenKind::Semi => return false,
                        _ => {}
                    }
                    idx += 1;
                }
                false
            }
            _ => false,
        }
    }

    /// `let (a, b) = expr;` — destructuring bind of a list or tuple.
    fn parse_let_tuple(&mut self, vis: Vis) -> SpidResult<Stmt> {
        let start = self.expect_kw(Keyword::Let)?;
        self.expect(&TokenKind::LParen, "'(' after let")?;
        let mut names = Vec::new();
        loop {
            names.push(self.expect_ident()?.0);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
            // A trailing comma before `)` is allowed, matching the
            // match-arm / call-argument / tuple-literal policy (F-5).
            if self.at(&TokenKind::RParen) {
                break;
            }
        }
        self.expect(&TokenKind::RParen, "')' after the names")?;
        self.expect(&TokenKind::Assign, "'=' before the value")?;
        let value = self.parse_expr()?;
        let span = join(start.clone(), value.span().clone());
        self.expect_stmt_semi("let", &start)?;
        Ok(Stmt::LetTuple {
            vis,
            names,
            value,
            span,
        })
    }

    fn is_defer_stmt(&self) -> bool {
        !matches!(
            self.peek_kind(1),
            TokenKind::Assign
                | TokenKind::PlusEq
                | TokenKind::MinusEq
                | TokenKind::StarEq
                | TokenKind::SlashEq
                | TokenKind::PercentEq
                | TokenKind::LParen
                | TokenKind::Dot
                | TokenKind::LBracket
                | TokenKind::Semi
                | TokenKind::Comma
                | TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::RBrace
                | TokenKind::Plus
                | TokenKind::Minus
                | TokenKind::Star
                | TokenKind::Slash
                | TokenKind::Percent
                | TokenKind::EqEq
                | TokenKind::BangEq
                | TokenKind::Lt
                | TokenKind::Le
                | TokenKind::Gt
                | TokenKind::Ge
                | TokenKind::QuestionDot
                | TokenKind::QuestionQuestion
                | TokenKind::Question
                | TokenKind::Amp
                | TokenKind::AmpAmp
                | TokenKind::Pipe
                | TokenKind::PipePipe
                | TokenKind::Caret
                | TokenKind::Shl
                | TokenKind::Shr
                | TokenKind::DotDot
                | TokenKind::Colon
                | TokenKind::FatArrow
                | TokenKind::Eof
                | TokenKind::Kw(Keyword::And | Keyword::Or | Keyword::As | Keyword::In)
        )
    }

    /// `let [head, ...tail] = expr;` / `let {name, age} = expr;`.
    fn parse_let_pat(&mut self, vis: Vis) -> SpidResult<Stmt> {
        let start = self.expect_kw(Keyword::Let)?;
        let pattern = self.parse_pattern_atom()?;
        if !matches!(pattern, Pattern::List { .. } | Pattern::Map { .. }) {
            return Err(self.err_here("expected '[' or '{' destructuring pattern after 'let'"));
        }
        self.expect(&TokenKind::Assign, "'=' before the value")?;
        let value = self.parse_expr()?;
        let span = join(start.clone(), value.span().clone());
        self.expect_stmt_semi("let", &start)?;
        Ok(Stmt::LetPat {
            vis,
            pattern,
            value,
            span,
        })
    }

    fn parse_let(&mut self, with_semi: bool) -> SpidResult<Stmt> {
        self.parse_let_inner(with_semi, true)
    }

    fn parse_let_inner(&mut self, with_semi: bool, eat_let: bool) -> SpidResult<Stmt> {
        let sp = if eat_let {
            self.expect_kw(Keyword::Let)?
        } else {
            self.prev_span()
        };
        if matches!(self.kind(), TokenKind::Ident(s) if s == "mut")
            && matches!(self.peek_kind(1), TokenKind::Ident(_))
        {
            let mut_sp = self.span();
            return Err(err_at(Phase::Parser, mut_sp.clone(), "unexpected 'mut' after 'let'")
                .with_help(
                    "'let' bindings are mutable by default in Spid3r; remove 'mut' (use 'const' for immutable bindings)",
                )
                .with_fix("Remove 'mut'", mut_sp, ""));
        }
        let (name, _) = self.expect_ident()?;
        let ty = if self.eat(&TokenKind::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };
        let value = if self.eat(&TokenKind::Assign) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        if with_semi {
            if self.at(&TokenKind::Colon) {
                let col_sp = self.span();
                return Err(err_at(
                    Phase::Parser,
                    col_sp.clone(),
                    "expected ';' after let, found ':'",
                )
                .with_help("type annotations go before '=': write 'let name: Type = value;'")
                .with_fix(
                    "Replace ':' with ';' (move type annotation before '=')",
                    col_sp,
                    ";",
                ));
            }
            self.expect_stmt_semi("let", &sp)?;
        }
        Ok(Stmt::Let {
            vis: Vis::Private,
            name,
            ty: ty.map(Box::new),
            value,
            span: sp,
        })
    }

    fn parse_const(&mut self) -> SpidResult<Stmt> {
        let sp = self.expect_kw(Keyword::Const)?;
        let (name, _) = self.expect_ident()?;
        let ty = if self.eat(&TokenKind::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&TokenKind::Assign, "'=' in const declaration")?;
        let value = self.parse_expr()?;
        self.expect_stmt_semi("const", &sp)?;
        Ok(Stmt::Const {
            vis: Vis::Private,
            name,
            ty: ty.map(Box::new),
            value,
            span: sp,
        })
    }

    /// Look ahead from `{` (`self.pos`) to distinguish a map literal
    /// (`{ "a": 1 }`, `{ k: v }`, or `{}` as the sole value of a value block)
    /// from a statement block (`{ let x = 1; }`).
    fn is_map_literal_at_lbrace(&self) -> bool {
        if !self.at(&TokenKind::LBrace) {
            return false;
        }
        if self.value_block_depth > 0
            && self.peek_kind(1) == &TokenKind::RBrace
            && self.peek_kind(2) == &TokenKind::RBrace
        {
            return true;
        }
        let first = self.peek_kind(1);
        if matches!(
            first,
            TokenKind::RBrace
                | TokenKind::Semi
                | TokenKind::Kw(
                    Keyword::Let
                        | Keyword::Const
                        | Keyword::Fn
                        | Keyword::Return
                        | Keyword::While
                        | Keyword::For
                        | Keyword::Try
                        | Keyword::Throw
                        | Keyword::Break
                        | Keyword::Continue
                        | Keyword::Spawn
                        | Keyword::Class
                        | Keyword::Interface
                        | Keyword::Enum
                        | Keyword::Import
                        | Keyword::If
                        | Keyword::Yield
                        | Keyword::Async
                        | Keyword::Public
                        | Keyword::Private
                        | Keyword::Abstract
                )
        ) {
            return false;
        }
        let mut idx = self.pos + 1;
        let mut depth = 0i32;
        while idx < self.toks.len() {
            match &self.toks[idx].kind {
                TokenKind::Colon if depth == 0 => return true,
                TokenKind::RBrace | TokenKind::Semi | TokenKind::Eof if depth == 0 => return false,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                _ => {}
            }
            idx += 1;
        }
        false
    }

    /// `if` in value position: `let x = if (c) { a } elif (d) { b } else { c };`.
    ///
    /// `elif` / `else if` chains are represented by nesting the next `if`
    /// inside a one-statement block, so `lower` only ever sees a single `els`
    /// block.
    fn parse_if_expr(&mut self) -> SpidResult<Expr> {
        let sp = self.expect_kw(Keyword::If)?;
        self.parse_if_expr_after_kw(sp)
    }

    fn parse_if_expr_after_kw(&mut self, sp: Span) -> SpidResult<Expr> {
        let cond = self.parse_expr()?;
        let mut max_depth = self.expr_depth;
        let then = self.parse_value_block()?;
        max_depth = max_depth.max(self.expr_depth);
        let mut els = None;
        if self.eat_kw(Keyword::Elif) {
            let elif_sp = self.prev_span();
            if self.depth >= MAX_PARSE_DEPTH {
                return Err(err_at(
                    Phase::Parser,
                    elif_sp,
                    format!("nesting deeper than {} levels", MAX_PARSE_DEPTH),
                ));
            }
            self.depth += 1;
            let nested = self.parse_if_expr_after_kw(elif_sp);
            self.depth -= 1;
            let nested = nested?;
            max_depth = max_depth.max(self.expr_depth);
            let span = nested.span().clone();
            els = Some(Block {
                stmts: vec![Stmt::Expr(nested)],
                span,
            });
        } else if self.eat_kw(Keyword::Else) {
            if self.at_kw(Keyword::If) {
                // Each `else if` nests another value-position `if`; count the
                // nesting against the depth budget (the statement form is an
                // iterative loop and needs no budget).
                if self.depth >= MAX_PARSE_DEPTH {
                    return Err(err_at(
                        Phase::Parser,
                        self.span(),
                        format!("nesting deeper than {} levels", MAX_PARSE_DEPTH),
                    ));
                }
                self.depth += 1;
                let nested = self.parse_if_expr();
                self.depth -= 1;
                let nested = nested?;
                max_depth = max_depth.max(self.expr_depth);
                let span = nested.span().clone();
                els = Some(Block {
                    stmts: vec![Stmt::Expr(nested)],
                    span,
                });
            } else {
                els = Some(self.parse_value_block()?);
                max_depth = max_depth.max(self.expr_depth);
            }
        }
        let depth = max_depth + 1;
        self.check_expr_depth(depth)?;
        self.expr_depth = depth;
        let end_span = els
            .as_ref()
            .map(|b| b.span.clone())
            .unwrap_or_else(|| then.span.clone());
        let span = join(sp, end_span);
        Ok(Expr::If {
            cond: Box::new(cond),
            then: Box::new(then),
            els: els.map(Box::new),
            span,
        })
    }

    /// `match (value) { Pattern => body, … }` — the same parser serves the
    /// statement and the value form.
    fn parse_match_expr(&mut self) -> SpidResult<Expr> {
        let start = self.expect_kw(Keyword::Match)?;
        self.expect(&TokenKind::LParen, "'(' after match")?;
        let scrutinee = self.parse_expr()?;
        let mut max_depth = self.expr_depth;
        self.expect(&TokenKind::RParen, "')' after the matched value")?;
        self.expect(&TokenKind::LBrace, "'{' to open the match arms")?;
        let mut arms = Vec::new();
        while !self.at(&TokenKind::RBrace) {
            if self.at(&TokenKind::Eof) {
                return Err(self.err_here("unterminated match body"));
            }
            let arm_start = self.span();
            let pattern = self.parse_pattern()?;
            let guard = if self.eat_kw(Keyword::If) {
                let prev = self.in_match_guard;
                self.in_match_guard = true;
                let g = self.parse_expr();
                self.in_match_guard = prev;
                let g = g?;
                max_depth = max_depth.max(self.expr_depth);
                Some(g)
            } else {
                None
            };
            self.expect(&TokenKind::FatArrow, "'=>' after the pattern")?;
            // `=> expr` and `=> { statements; value }` are both accepted; the
            // bare form is wrapped in a one-statement block.
            let body = if self.at(&TokenKind::LBrace) && !self.is_map_literal_at_lbrace() {
                let b = self.parse_value_block()?;
                max_depth = max_depth.max(self.expr_depth);
                b
            } else {
                let e = self.parse_expr()?;
                max_depth = max_depth.max(self.expr_depth);
                let span = e.span().clone();
                Block {
                    stmts: vec![Stmt::Expr(e)],
                    span,
                }
            };
            let span = join(arm_start, body.span.clone());
            arms.push(MatchArm {
                pattern,
                guard,
                body,
                span,
            });
            // Arms may be separated by a comma, or just follow each other.
            let _ = self.eat(&TokenKind::Comma);
        }
        let end = self.expect_kw_rbrace()?;
        let depth = max_depth + 1;
        self.check_expr_depth(depth)?;
        self.expr_depth = depth;
        Ok(Expr::Match {
            scrutinee: Box::new(scrutinee),
            arms,
            span: join(start, end),
        })
    }

    fn parse_pattern(&mut self) -> SpidResult<Pattern> {
        let first = self.parse_pattern_atom()?;
        if !self.eat(&TokenKind::Pipe) {
            return Ok(first);
        }
        let start = first.span();
        let mut alts = vec![first];
        loop {
            alts.push(self.parse_pattern_atom()?);
            if !self.eat(&TokenKind::Pipe) {
                break;
            }
        }
        let end = alts.last().unwrap().span();
        Ok(Pattern::Or {
            alts,
            span: join(start, end),
        })
    }

    fn parse_pat_num_bound(&mut self) -> SpidResult<Expr> {
        let neg = if self.at(&TokenKind::Minus) {
            let sp = self.span();
            self.pos += 1;
            Some(sp)
        } else {
            None
        };
        let e = match self.kind().clone() {
            TokenKind::Int(v) => {
                let sp = self.span();
                self.pos += 1;
                Expr::Int(v, sp)
            }
            TokenKind::Float(v) => {
                let sp = self.span();
                self.pos += 1;
                Expr::Float(v, sp)
            }
            _ => return Err(self.err_here("expected numeric literal in range pattern")),
        };
        Ok(match neg {
            Some(sp) => {
                let span = join(sp, e.span().clone());
                Expr::Unary {
                    op: UnOp::Neg,
                    expr: Box::new(e),
                    span,
                }
            }
            None => e,
        })
    }

    fn parse_pattern_atom(&mut self) -> SpidResult<Pattern> {
        // Nested patterns recurse without another depth-guarded call in between.
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(err_at(
                Phase::Parser,
                self.span(),
                format!("nesting deeper than {} levels", MAX_PARSE_DEPTH),
            ));
        }
        self.depth += 1;
        let res = (|| {
            match self.kind().clone() {
                TokenKind::LBracket => {
                    let start = self.span();
                    self.pos += 1;
                    let mut elems = Vec::new();
                    let mut rest = None;
                    if !self.at(&TokenKind::RBracket) {
                        loop {
                            if self.at(&TokenKind::DotDot)
                                && matches!(self.peek_kind(1), TokenKind::Dot)
                            {
                                self.pos += 2;
                                let (rname, _) = self.expect_ident()?;
                                rest = Some(rname);
                                let _ = self.eat(&TokenKind::Comma);
                                break;
                            }
                            elems.push(self.parse_pattern()?);
                            if !self.eat(&TokenKind::Comma) {
                                break;
                            }
                            if self.at(&TokenKind::RBracket) {
                                break;
                            }
                        }
                    }
                    let end = self
                        .expect(&TokenKind::RBracket, "']' after list pattern")
                        .map(|()| self.prev_span())?;
                    Ok(Pattern::List {
                        elems,
                        rest,
                        span: join(start, end),
                    })
                }
                TokenKind::LBrace => {
                    let start = self.span();
                    self.pos += 1;
                    let mut entries = Vec::new();
                    if !self.at(&TokenKind::RBrace) {
                        loop {
                            let (key, pat) = match self.kind().clone() {
                                TokenKind::Ident(k) => {
                                    self.pos += 1;
                                    if self.eat(&TokenKind::Colon) {
                                        let p = self.parse_pattern()?;
                                        (k, p)
                                    } else {
                                        (k.clone(), Pattern::Bind(k))
                                    }
                                }
                                TokenKind::Str(k) => {
                                    self.pos += 1;
                                    self.expect(&TokenKind::Colon, "':' after map pattern key")?;
                                    let p = self.parse_pattern()?;
                                    (k, p)
                                }
                                _ => {
                                    return Err(
                                        self.err_here("expected identifier or string key in map pattern")
                                    );
                                }
                            };
                            entries.push((key, pat));
                            if !self.eat(&TokenKind::Comma) {
                                break;
                            }
                            if self.at(&TokenKind::RBrace) {
                                break;
                            }
                        }
                    }
                    let end = self
                        .expect(&TokenKind::RBrace, "'}' after map pattern")
                        .map(|()| self.prev_span())?;
                    Ok(Pattern::Map {
                        entries,
                        span: join(start, end),
                    })
                }
                TokenKind::Ident(name) => {
                    let sp = self.span();
                    if matches!(self.peek_kind(1), TokenKind::At) {
                        self.pos += 2;
                        let pat = self.parse_pattern_atom()?;
                        let span = join(sp, pat.span());
                        return Ok(Pattern::At {
                            name,
                            pat: Box::new(pat),
                            span,
                        });
                    }
                    self.pos += 1;
                    // Qualified enum variant pattern: `Enum.Variant`, `Mod.Enum.Variant(...)`.
                    let mut qualified = false;
                    let mut name = name;
                    while self.eat(&TokenKind::Dot) {
                        let (vname, _) = self.expect_ident()?;
                        name = vname;
                        qualified = true;
                    }
                    // `Name(...)` is a variant pattern; a bare identifier binds.
                    if self.at(&TokenKind::LParen) {
                        self.pos += 1;
                        let mut args = Vec::new();
                        while !self.at(&TokenKind::RParen) {
                            args.push(self.parse_pattern()?);
                            if !self.eat(&TokenKind::Comma) {
                                break;
                            }
                        }
                        self.expect(&TokenKind::RParen, "')' after the variant's fields")?;
                        return Ok(Pattern::Variant {
                            name,
                            args,
                            span: sp,
                        });
                    }
                    if qualified {
                        return Ok(Pattern::Variant {
                            name,
                            args: Vec::new(),
                            span: sp,
                        });
                    }
                    if name == "_" {
                        Ok(Pattern::Wild)
                    } else if name.chars().next().is_some_and(|c| c.is_uppercase()) {
                        Ok(Pattern::Variant {
                            name,
                            args: Vec::new(),
                            span: sp,
                        })
                    } else {
                        Ok(Pattern::Bind(name))
                    }
                }
                TokenKind::Int(_) | TokenKind::Float(_) | TokenKind::Minus => {
                    let lo = self.parse_pat_num_bound()?;
                    if self.eat(&TokenKind::DotDot) {
                        let hi = self.parse_pat_num_bound()?;
                        let span = join(lo.span().clone(), hi.span().clone());
                        Ok(Pattern::Range {
                            lo: Box::new(lo),
                            hi: Box::new(hi),
                            span,
                        })
                    } else {
                        Ok(Pattern::Literal(lo))
                    }
                }
                TokenKind::Str(_)
                | TokenKind::InterpStr(_)
                | TokenKind::HtmlTemplate(_)
                | TokenKind::Kw(Keyword::True)
                | TokenKind::Kw(Keyword::False)
                | TokenKind::Kw(Keyword::Null) => {
                    let e = self.parse_primary()?;
                    Ok(Pattern::Literal(e))
                }
                _ => Err(self.err_here(
                    "expected a pattern: `_`, a name to bind, a literal, a range, `[...]`, `{...}`, or `Variant(...)`",
                )),
            }
        })();
        self.depth -= 1;
        res
    }

    fn parse_if(&mut self) -> SpidResult<Stmt> {
        let sp = self.expect_kw(Keyword::If)?;
        let cond = self.parse_expr()?;
        let then = self.parse_block()?;
        let mut elifs = Vec::new();
        let mut els = None;
        loop {
            if self.eat_kw(Keyword::Elif) {
                let c = self.parse_expr()?;
                let b = self.parse_block()?;
                elifs.push((c, b));
            } else if self.eat_kw(Keyword::Else) {
                // `else if` is `elif`. Every C-family programmer writes it, and
                // rejecting it was a gratuitous difference from the languages
                // people arrive from (the keyword `elif` still works).
                if self.at_kw(Keyword::If) {
                    self.pos += 1;
                    let c = self.parse_expr()?;
                    let b = self.parse_block()?;
                    elifs.push((c, b));
                    continue;
                }
                els = Some(self.parse_block()?);
                break;
            } else {
                break;
            }
        }
        let end_span = els
            .as_ref()
            .map(|b| b.span.clone())
            .or_else(|| elifs.last().map(|(_, b)| b.span.clone()))
            .unwrap_or_else(|| then.span.clone());
        let span = join(sp, end_span);
        Ok(Stmt::If {
            cond: Box::new(cond),
            then: Box::new(then),
            elifs,
            els: els.map(Box::new),
            span,
        })
    }

    fn parse_while(&mut self, label: Option<String>) -> SpidResult<Stmt> {
        let sp = self.expect_kw(Keyword::While)?;
        let cond = self.parse_expr()?;
        let body = self.parse_block()?;
        let span = join(sp, body.span.clone());
        Ok(Stmt::While {
            label,
            cond: Box::new(cond),
            body: Box::new(body),
            span,
        })
    }

    fn parse_for(&mut self, label: Option<String>) -> SpidResult<Stmt> {
        let sp = self.expect_kw(Keyword::For)?;
        // `for x in …`, `for (k, v) in map`, or the C-style `for let i = …`.
        if self.at(&TokenKind::LParen) && matches!(self.peek_kind(1), TokenKind::Kw(Keyword::Let)) {
            let lp_sp = self.span();
            return Err(
                err_at(Phase::Parser, lp_sp.clone(), "unexpected '(' after 'for'")
                    .with_help(
                        "Spid3r C-style 'for' loops do not use parentheses: write 'for let i = 0; i < n; i += 1 { ... }'",
                    )
                    .with_fix("Remove '(' after 'for'", lp_sp, ""),
            );
        }
        // A `(` after `for` is always the two-variable form: the C-style header
        // starts with `let`, never with a parenthesis.
        // `for` is already consumed, so the current token is `(` or the variable.
        let for_in = matches!(self.kind(), TokenKind::LParen)
            || matches!(self.peek_kind(1), TokenKind::Kw(Keyword::In));
        if for_in {
            // `for x in …` or `for (k, v) in map`. The parenthesized form also
            // accepts a single variable — `for (x) in list` — so the two
            // spellings stay symmetric (the single bare form is unchanged).
            let (var, var2) = if self.eat(&TokenKind::LParen) {
                let (a, _) = self.expect_ident()?;
                let b = if self.eat(&TokenKind::Comma) {
                    Some(self.expect_ident()?.0)
                } else {
                    None
                };
                self.expect(&TokenKind::RParen, "')' after the loop variables")?;
                (a, b)
            } else {
                (self.expect_ident()?.0, None)
            };
            self.expect_kw(Keyword::In)?;
            let iter = self.parse_expr()?;
            let body = self.parse_block()?;
            let span = join(sp, body.span.clone());
            return Ok(Stmt::ForIn {
                label,
                var,
                var2,
                iter: Box::new(iter),
                body: Box::new(body),
                span,
            });
        }
        self.expect_kw(Keyword::Let)?;
        let init = self.parse_let_inner(false, false)?;
        self.expect(&TokenKind::Semi, "';' after for-init")?;
        let cond = self.parse_expr()?;
        self.expect(&TokenKind::Semi, "';' after for-condition")?;
        let post = self.parse_expr()?;
        let body = self.parse_block()?;
        let span = join(sp, body.span.clone());
        Ok(Stmt::ForC {
            label,
            init: Box::new(init),
            cond: Box::new(cond),
            post: Box::new(post),
            body: Box::new(body),
            span,
        })
    }

    fn parse_try(&mut self) -> SpidResult<Stmt> {
        let sp = self.expect_kw(Keyword::Try)?;
        let body = self.parse_block()?;
        let catch = if self.eat_kw(Keyword::Catch) {
            let catch_sp = self.prev_span();
            let name = if self.eat(&TokenKind::LParen) {
                let (name, _) = self.expect_ident()?;
                self.expect(&TokenKind::RParen, "')'")?;
                name
            } else if let TokenKind::Ident(_) = self.kind() {
                let (name, _) = self.expect_ident()?;
                name
            } else {
                return Err(err_at(
                    Phase::Parser,
                    self.span(),
                    "catch requires parentheses: `catch (err)`",
                ));
            };
            let cbody = self.parse_block()?;
            let cspan = join(catch_sp, cbody.span.clone());
            Some(CatchClause {
                name,
                body: cbody,
                span: cspan,
            })
        } else {
            None
        };
        let finally = if self.eat_kw(Keyword::Finally) {
            Some(self.parse_block()?)
        } else {
            None
        };
        if catch.is_none() && finally.is_none() {
            return Err(err_at(
                Phase::Parser,
                sp,
                "try needs a catch or a finally block",
            ));
        }
        let end_span = finally
            .as_ref()
            .map(|f| f.span.clone())
            .or_else(|| catch.as_ref().map(|c| c.span.clone()))
            .unwrap_or_else(|| body.span.clone());
        let span = join(sp, end_span);
        Ok(Stmt::Try {
            body: Box::new(body),
            catch: catch.map(Box::new),
            finally: finally.map(Box::new),
            span,
        })
    }

    fn is_expr_start(k: &TokenKind) -> bool {
        matches!(
            k,
            TokenKind::Int(_)
                | TokenKind::BigIntLit(_)
                | TokenKind::Float(_)
                | TokenKind::Str(_)
                | TokenKind::InterpStr(_)
                | TokenKind::HtmlTemplate(_)
                | TokenKind::Ident(_)
                | TokenKind::LParen
                | TokenKind::LBracket
                | TokenKind::LBrace
                | TokenKind::Minus
                | TokenKind::Tilde
                | TokenKind::Kw(
                    Keyword::True
                        | Keyword::False
                        | Keyword::Null
                        | Keyword::SelfKw
                        | Keyword::Super
                        | Keyword::Not
                        | Keyword::New
                        | Keyword::Fn
                        | Keyword::Async
                        | Keyword::Await
                        | Keyword::Spawn
                        | Keyword::If
                        | Keyword::Match
                        | Keyword::Try
                )
        )
    }

    /// `try <expr> catch <fallback>` / `try <expr> catch (e) <fallback>`.
    fn parse_try_expr(&mut self, sp: Span) -> SpidResult<Expr> {
        self.expect_kw(Keyword::Try)?;
        let expr = self.parse_expr()?;
        self.expect_kw(Keyword::Catch)?;
        let catch_var = if self.at(&TokenKind::LParen)
            && matches!(self.peek_kind(1), TokenKind::Ident(_))
            && matches!(self.peek_kind(2), TokenKind::RParen)
            && Self::is_expr_start(self.peek_kind(3))
        {
            self.pos += 1;
            let (name, _) = self.expect_ident()?;
            self.expect(&TokenKind::RParen, "')'")?;
            Some(name)
        } else {
            None
        };
        let fallback = self.parse_expr()?;
        let span = join(sp, fallback.span().clone());
        Ok(Expr::Try {
            expr: Box::new(expr),
            catch_var,
            fallback: Box::new(fallback),
            span,
        })
    }

    // ---- expressions ---------------------------------------------------

    /// SEC-D1: exact AST expression-height error helper (cold + never-inlined
    /// so checking `if depth > MAX_EXPR_CHAIN` adds zero `Result<(), Diagnostic>`
    /// stack-frame overhead to each of the 13 precedence functions).
    #[cold]
    #[inline(never)]
    fn chain_depth_err(&self) -> crate::diagnostics::Diagnostic {
        err_at(
            Phase::Parser,
            self.span(),
            format!("expression chain deeper than {} levels", MAX_EXPR_CHAIN),
        )
    }

    fn check_expr_depth(&self, depth: usize) -> SpidResult<()> {
        if depth > MAX_EXPR_CHAIN {
            return Err(self.chain_depth_err());
        }
        Ok(())
    }

    pub fn parse_expr(&mut self) -> SpidResult<Expr> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(err_at(
                Phase::Parser,
                self.span(),
                format!("nesting deeper than {} levels", MAX_PARSE_DEPTH),
            ));
        }
        self.depth += 1;
        let res = self.parse_assign();
        self.depth -= 1;
        res
    }

    fn parse_assign(&mut self) -> SpidResult<Expr> {
        let left = self.parse_bin_prec(1)?;
        let ldepth = self.expr_depth;
        let op = match self.kind() {
            TokenKind::Assign => Some(AssignOp::Assign),
            TokenKind::PlusEq => Some(AssignOp::AddAssign),
            TokenKind::MinusEq => Some(AssignOp::SubAssign),
            TokenKind::StarEq => Some(AssignOp::MulAssign),
            TokenKind::SlashEq => Some(AssignOp::DivAssign),
            TokenKind::PercentEq => Some(AssignOp::ModAssign),
            _ => None,
        };
        if let Some(op) = op {
            let sp = left.span().clone();
            let target_is_ok = matches!(
                &left,
                Expr::Ident(_, _) | Expr::Index { .. } | Expr::Field { .. }
            );
            if !target_is_ok {
                return Err(err_at(
                    Phase::Parser,
                    sp,
                    "invalid assignment target; expected a variable, field, or index",
                ));
            }
            self.pos += 1;
            if self.depth >= MAX_PARSE_DEPTH {
                return Err(err_at(
                    Phase::Parser,
                    self.span(),
                    format!("nesting deeper than {} levels", MAX_PARSE_DEPTH),
                ));
            }
            self.depth += 1;
            let value_res = self.parse_assign();
            self.depth -= 1;
            let value = value_res?;
            let depth = ldepth.max(self.expr_depth) + 1;
            if depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            self.expr_depth = depth;
            let span = join(sp, value.span().clone());
            return Ok(Expr::Assign {
                target: Box::new(left),
                op,
                value: Box::new(value),
                span,
            });
        }
        Ok(left)
    }

    /// Precedence-climbing parser for all binary/logical/coalesce/bitwise/range
    /// operators (`PARSE-1`). Replaces 10 separate recursive-descent precedence
    /// functions with a single frame so 64 actual parenthesized expression levels
    /// fit well inside a 2 MiB debug thread stack while keeping identical precedence,
    /// left-associativity, non-chaining `..`, and `MAX_EXPR_CHAIN` bounds.
    fn parse_bin_prec(&mut self, min_prec: u8) -> SpidResult<Expr> {
        #[derive(Clone, Copy)]
        enum InfixOp {
            Coalesce,
            Log(LogOp),
            Bit(&'static str),
            Bin(BinOp),
            Range,
        }

        let mut left = self.parse_unary()?;
        let mut depth = self.expr_depth;
        if self.at_kw(Keyword::As) {
            left = self.parse_as_tail(left, &mut depth)?;
        }
        let mut saw_dotdot = false;
        loop {
            let (prec, op) = match self.kind() {
                TokenKind::QuestionQuestion => (1, InfixOp::Coalesce),
                TokenKind::Kw(Keyword::Or) | TokenKind::PipePipe => (2, InfixOp::Log(LogOp::Or)),
                TokenKind::Kw(Keyword::And) | TokenKind::AmpAmp => (3, InfixOp::Log(LogOp::And)),
                TokenKind::Pipe => (4, InfixOp::Bit("bit_or")),
                TokenKind::Caret => (5, InfixOp::Bit("bit_xor")),
                TokenKind::Amp => (6, InfixOp::Bit("bit_and")),
                TokenKind::EqEq => (7, InfixOp::Bin(BinOp::Eq)),
                TokenKind::BangEq => (7, InfixOp::Bin(BinOp::Ne)),
                TokenKind::Lt => (7, InfixOp::Bin(BinOp::Lt)),
                TokenKind::Le => (7, InfixOp::Bin(BinOp::Le)),
                TokenKind::Gt => (7, InfixOp::Bin(BinOp::Gt)),
                TokenKind::Ge => (7, InfixOp::Bin(BinOp::Ge)),
                TokenKind::DotDot if !saw_dotdot && self.allow_range => (8, InfixOp::Range),
                TokenKind::Shl => (9, InfixOp::Bit("shl")),
                TokenKind::Shr => (9, InfixOp::Bit("shr")),
                TokenKind::Plus => (10, InfixOp::Bin(BinOp::Add)),
                TokenKind::Minus => (10, InfixOp::Bin(BinOp::Sub)),
                TokenKind::Star => (11, InfixOp::Bin(BinOp::Mul)),
                TokenKind::Slash => (11, InfixOp::Bin(BinOp::Div)),
                TokenKind::Percent => (11, InfixOp::Bin(BinOp::Mod)),
                _ => break,
            };
            if prec < min_prec {
                break;
            }
            let op_span = self.span();
            self.pos += 1;
            if matches!(op, InfixOp::Bin(BinOp::Eq)) && self.at(&TokenKind::Assign) {
                let bad_sp = self.span();
                return Err(err_at(Phase::Parser, bad_sp.clone(), "unexpected '='")
                    .with_help("Spid3r uses '==' for equality (there is no '===' operator)")
                    .with_fix("Replace '===' with '=='", join(op_span, bad_sp), "=="));
            }
            if matches!(op, InfixOp::Bin(BinOp::Add)) && self.at(&TokenKind::Plus) {
                let bad_sp = self.span();
                return Err(err_at(Phase::Parser, bad_sp.clone(), "unexpected '+'")
                    .with_help("Spid3r has no '++' operator; use '+= 1'")
                    .with_fix("Replace '++' with '+= 1'", join(op_span, bad_sp), "+= 1"));
            }
            if matches!(op, InfixOp::Bin(BinOp::Sub))
                && self.at(&TokenKind::Minus)
                && matches!(
                    self.peek_kind(1),
                    TokenKind::Semi
                        | TokenKind::RParen
                        | TokenKind::Comma
                        | TokenKind::RBrace
                        | TokenKind::Eof
                )
            {
                let bad_sp = self.span();
                return Err(err_at(Phase::Parser, bad_sp.clone(), "unexpected '-'")
                    .with_help("Spid3r has no '--' operator; use '-= 1'")
                    .with_fix("Replace '--' with '-= 1'", join(op_span, bad_sp), "-= 1"));
            }
            let right = self.parse_bin_prec(prec + 1)?;
            depth = depth.max(self.expr_depth) + 1;
            if depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            saw_dotdot = matches!(op, InfixOp::Range);
            left = match op {
                InfixOp::Coalesce => {
                    let span = join(left.span().clone(), right.span().clone());
                    Expr::Coalesce {
                        l: Box::new(left),
                        r: Box::new(right),
                        span,
                    }
                }
                InfixOp::Log(lop) => {
                    let span = join(left.span().clone(), right.span().clone());
                    Expr::Logical {
                        op: lop,
                        l: Box::new(left),
                        r: Box::new(right),
                        span,
                    }
                }
                InfixOp::Bit(name) => bit_call(name, left, right),
                InfixOp::Range => bit_call("range", left, right),
                InfixOp::Bin(bop) => {
                    let span = join(left.span().clone(), right.span().clone());
                    Expr::Binary {
                        op: bop,
                        l: Box::new(left),
                        r: Box::new(right),
                        span,
                    }
                }
            };
        }
        self.expr_depth = depth;
        Ok(left)
    }

    /// `expr as type` (PAR-06). `as` is a lexer keyword already reserved for
    /// exactly this; desugared to the `int(...)` / `float(...)` /
    /// `string(...)` / `bool(...)` builtin call — the same
    /// one-implementation pattern as the bitwise operators — so the conversion
    /// errors (and the runtime behavior) come from the stdlib the interpreter,
    /// VM and AOT backend already share. Binds tighter than `*` (like Rust):
    /// `a + b as int` is `a + (b as int)`, and chains (`x as float as int`)
    /// are allowed.
    #[inline(never)]
    fn parse_as_tail(&mut self, mut left: Expr, depth: &mut usize) -> SpidResult<Expr> {
        while self.at_kw(Keyword::As) {
            self.pos += 1;
            let ty = match self.kind() {
                TokenKind::Ident(t)
                    if t == "int" || t == "float" || t == "string" || t == "bool" =>
                {
                    t.clone()
                }
                other => {
                    return Err(self.err_here(format!(
                        "unknown type in 'as' cast: expected int, float, string, or bool, found {}",
                        describe(other)
                    )));
                }
            };
            self.pos += 1;
            *depth += 1;
            if *depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            let span = join(left.span().clone(), self.prev_span());
            left = Expr::Call {
                callee: Box::new(Expr::Ident(ty, span.clone())),
                type_args: Vec::new(),
                args: vec![left],
                span,
            };
        }
        Ok(left)
    }

    #[inline(never)]
    fn parse_tilde_unary(&mut self, sp: Span) -> SpidResult<Expr> {
        self.pos += 1;
        let e = self.parse_unary()?;
        let depth = self.expr_depth + 1;
        if depth > MAX_EXPR_CHAIN {
            return Err(self.chain_depth_err());
        }
        self.expr_depth = depth;
        let span = join(sp.clone(), e.span().clone());
        // LB-31: unary bitwise NOT `~x` desugars to `bit_xor(x, -1)` (two's complement).
        // Keeping `callee_span = sp` (`~`) ensures `callee_span != span`, so the
        // `BitwiseXorLiteral` (`^`) lint never false-fires on `~5`.
        Ok(Expr::Call {
            callee: Box::new(Expr::Ident("bit_xor".to_string(), sp.clone())),
            type_args: Vec::new(),
            args: vec![e, Expr::Int(-1, sp)],
            span,
        })
    }

    fn parse_unary(&mut self) -> SpidResult<Expr> {
        let is_unary = self.at_kw(Keyword::Await)
            || self.at_kw(Keyword::Spawn)
            || self.at_kw(Keyword::Not)
            || self.at(&TokenKind::Tilde)
            || self.at(&TokenKind::Minus);
        if !is_unary {
            return self.parse_postfix();
        }
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(err_at(
                Phase::Parser,
                self.span(),
                format!("nesting deeper than {} levels", MAX_PARSE_DEPTH),
            ));
        }
        self.depth += 1;
        let res = self.parse_unary_inner();
        self.depth -= 1;
        res
    }

    fn parse_unary_inner(&mut self) -> SpidResult<Expr> {
        let sp = self.span();
        if self.at_kw(Keyword::Await) {
            self.pos += 1;
            let e = self.parse_unary()?;
            let depth = self.expr_depth + 1;
            if depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            self.expr_depth = depth;
            let span = join(sp, e.span().clone());
            return Ok(Expr::Await(Box::new(e), span));
        }
        if self.at_kw(Keyword::Spawn) {
            self.pos += 1;
            let callable = self.parse_unary()?;
            let depth = self.expr_depth + 1;
            if depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            self.expr_depth = depth;
            let span = join(sp, callable.span().clone());
            return Ok(Expr::Spawn {
                callable: Box::new(callable),
                span,
            });
        }
        if self.at_kw(Keyword::Not) {
            self.pos += 1;
            let e = self.parse_unary()?;
            let depth = self.expr_depth + 1;
            if depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            self.expr_depth = depth;
            let span = join(sp, e.span().clone());
            return Ok(Expr::Unary {
                op: UnOp::Not,
                expr: Box::new(e),
                span,
            });
        }
        if self.at(&TokenKind::Tilde) {
            return self.parse_tilde_unary(sp);
        }
        if self.at(&TokenKind::Minus) {
            self.pos += 1;
            if self.at(&TokenKind::IntMinMagnitude) {
                let min_span = self.span();
                self.pos += 1;
                self.expr_depth = 1;
                let span = join(sp, min_span);
                return Ok(Expr::Int(i64::MIN, span));
            }
            let e = self.parse_unary()?;
            let depth = self.expr_depth + 1;
            if depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            self.expr_depth = depth;
            let span = join(sp, e.span().clone());
            return Ok(Expr::Unary {
                op: UnOp::Neg,
                expr: Box::new(e),
                span,
            });
        }
        self.parse_postfix()
    }

    /// Speculatively parse `<T1, T2, ...>` right before `(` on a call site
    /// (`identity<int>(7)`). Restores parser position untouched if it does not
    /// form a valid `<type, ...>(` sequence (so `a < b` stays a comparison).
    ///
    /// PAR-01: rollback restores the exact saved `(pos, pending_gt)` pair. The
    /// token vector is never mutated, so a failed speculative parse (including
    /// one that consumed a `Shr` token as part of a nested generic) cannot
    /// leave split/removed tokens behind.
    fn try_parse_call_type_args(&mut self) -> Option<Vec<TypeExpr>> {
        if !self.at(&TokenKind::Lt) {
            return None;
        }
        let saved_pos = self.pos;
        let saved_spec = self.speculative;
        let saved_pending_gt = self.pending_gt;
        self.speculative = true;
        self.pos += 1;
        if let Ok(targs) = self.parse_type_arg_list() {
            // A still-pending `>` means the closing `>>` supplied more than
            // this type-argument list needs (e.g. `f<int>>(1)`): not a call.
            if !targs.is_empty() && !self.pending_gt && self.at(&TokenKind::LParen) {
                self.speculative = saved_spec;
                return Some(targs);
            }
        }
        self.speculative = saved_spec;
        self.pending_gt = saved_pending_gt;
        self.pos = saved_pos;
        None
    }

    fn parse_postfix(&mut self) -> SpidResult<Expr> {
        let mut e = self.parse_primary()?;
        let mut depth = self.expr_depth;
        loop {
            match self.kind() {
                TokenKind::Lt if matches!(e, Expr::Ident(..)) => {
                    if let Some(type_args) = self.try_parse_call_type_args() {
                        let args = self.parse_args()?;
                        let span = join(e.span().clone(), self.prev_span());
                        depth = depth.max(self.expr_depth) + 1;
                        if depth > MAX_EXPR_CHAIN {
                            return Err(self.chain_depth_err());
                        }
                        e = Expr::Call {
                            callee: Box::new(e),
                            type_args,
                            args,
                            span,
                        };
                    } else {
                        self.expr_depth = depth;
                        return Ok(e);
                    }
                }
                TokenKind::LParen => {
                    let args = self.parse_args()?;
                    let span = join(e.span().clone(), self.prev_span());
                    depth = depth.max(self.expr_depth) + 1;
                    if depth > MAX_EXPR_CHAIN {
                        return Err(self.chain_depth_err());
                    }
                    e = Expr::Call {
                        callee: Box::new(e),
                        type_args: Vec::new(),
                        args,
                        span,
                    };
                }
                TokenKind::LBracket => {
                    self.pos += 1;
                    let prev_allow = self.allow_range;
                    if self.eat(&TokenKind::DotDot) {
                        self.allow_range = true;
                        let (start_e, end_e, end_d) = if self.at(&TokenKind::RBracket) {
                            (
                                Expr::Null(e.span().clone()),
                                Expr::Null(self.span()),
                                1usize,
                            )
                        } else {
                            let end_expr = self.parse_expr()?;
                            let d = self.expr_depth;
                            (Expr::Null(e.span().clone()), end_expr, d)
                        };
                        self.allow_range = prev_allow;
                        let end = self
                            .expect(&TokenKind::RBracket, "']'")
                            .map(|()| self.prev_span())?;
                        let span = join(e.span().clone(), end);
                        depth = depth.max(end_d) + 1;
                        if depth > MAX_EXPR_CHAIN {
                            return Err(self.chain_depth_err());
                        }
                        e = Expr::Method {
                            object: Box::new(e),
                            name: "__slice".to_string(),
                            args: vec![start_e, end_e],
                            span,
                        };
                    } else {
                        self.allow_range = false;
                        let first_res = self.parse_expr();
                        self.allow_range = prev_allow;
                        let first = first_res?;
                        let first_depth = self.expr_depth;
                        if self.eat(&TokenKind::DotDot) {
                            self.allow_range = true;
                            let (end_e, end_d) = if self.at(&TokenKind::RBracket) {
                                (Expr::Null(self.span()), 1usize)
                            } else {
                                let end_expr = self.parse_expr()?;
                                let d = self.expr_depth;
                                (end_expr, d)
                            };
                            self.allow_range = prev_allow;
                            let end = self
                                .expect(&TokenKind::RBracket, "']'")
                                .map(|()| self.prev_span())?;
                            let span = join(e.span().clone(), end);
                            depth = depth.max(first_depth.max(end_d)) + 1;
                            if depth > MAX_EXPR_CHAIN {
                                return Err(self.chain_depth_err());
                            }
                            e = Expr::Method {
                                object: Box::new(e),
                                name: "__slice".to_string(),
                                args: vec![first, end_e],
                                span,
                            };
                        } else {
                            let end = self
                                .expect(&TokenKind::RBracket, "']'")
                                .map(|()| self.prev_span())?;
                            let span = join(e.span().clone(), end);
                            depth = depth.max(first_depth) + 1;
                            if depth > MAX_EXPR_CHAIN {
                                return Err(self.chain_depth_err());
                            }
                            e = Expr::Index {
                                object: Box::new(e),
                                index: Box::new(first),
                                span,
                            };
                        }
                    }
                }
                TokenKind::Dot => {
                    self.pos += 1;
                    let (name, nspan) = self.expect_ident()?;
                    if self.at(&TokenKind::LParen) {
                        let args = self.parse_args()?;
                        let span = join(e.span().clone(), self.prev_span());
                        depth = depth.max(self.expr_depth) + 1;
                        if depth > MAX_EXPR_CHAIN {
                            return Err(self.chain_depth_err());
                        }
                        e = Expr::Method {
                            object: Box::new(e),
                            name,
                            args,
                            span,
                        };
                    } else {
                        let span = join(e.span().clone(), nspan);
                        depth += 1;
                        if depth > MAX_EXPR_CHAIN {
                            return Err(self.chain_depth_err());
                        }
                        e = Expr::Field {
                            object: Box::new(e),
                            name,
                            span,
                        };
                    }
                }
                // `obj?.field` — null-safe field access. A method call through
                // `?.` is deliberately not accepted yet: it needs the argument
                // list to be skipped when the receiver is null, which is a
                // different lowering.
                TokenKind::QuestionDot => {
                    self.pos += 1;
                    let (name, nspan) = self.expect_ident()?;
                    if self.at(&TokenKind::LParen) {
                        return Err(self.err_here(
                            "`?.` takes a field, not a call; write `(obj?.f)(...)` \
                             or check for null first",
                        ));
                    }
                    let span = join(e.span().clone(), nspan);
                    depth += 1;
                    if depth > MAX_EXPR_CHAIN {
                        return Err(self.chain_depth_err());
                    }
                    e = Expr::OptField {
                        object: Box::new(e),
                        name,
                        span,
                    };
                }
                // `expr?` — propagate a failure out of the function. A lone
                // `?` can only be this: `?.` and `??` are lexed as their own
                // tokens.
                TokenKind::Question => {
                    if self.is_ternary_lookahead() {
                        return Err(err_at(
                            Phase::Parser,
                            self.span(),
                            "the conditional operator is not supported; use an if statement",
                        ));
                    }
                    self.pos += 1;
                    let span = join(e.span().clone(), self.prev_span());
                    depth += 1;
                    if depth > MAX_EXPR_CHAIN {
                        return Err(self.chain_depth_err());
                    }
                    e = Expr::Propagate(Box::new(e), span);
                }
                _ => {
                    self.expr_depth = depth;
                    return Ok(e);
                }
            }
        }
    }

    fn is_ternary_lookahead(&self) -> bool {
        if self.pos + 1 >= self.toks.len() {
            return false;
        }
        match &self.toks[self.pos + 1].kind {
            TokenKind::Ident(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::Str(_)
            | TokenKind::InterpStr(_)
            | TokenKind::HtmlTemplate(_)
            | TokenKind::BigIntLit(_)
            | TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::Minus
            | TokenKind::Kw(crate::lexer::token::Keyword::Fn)
            | TokenKind::Kw(crate::lexer::token::Keyword::True)
            | TokenKind::Kw(crate::lexer::token::Keyword::False)
            | TokenKind::Kw(crate::lexer::token::Keyword::Null)
            | TokenKind::Kw(crate::lexer::token::Keyword::Super)
            | TokenKind::Kw(crate::lexer::token::Keyword::New)
            | TokenKind::Kw(crate::lexer::token::Keyword::Not)
            | TokenKind::Kw(crate::lexer::token::Keyword::Spawn) => {}
            _ => return false,
        }
        let mut depth = 0;
        let mut idx = self.pos + 1;
        while idx < self.toks.len() {
            match &self.toks[idx].kind {
                TokenKind::Semi | TokenKind::Eof => return false,
                TokenKind::Comma if depth == 0 => return false,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                TokenKind::Colon if depth == 0 => return true,
                _ => {}
            }
            idx += 1;
        }
        false
    }

    fn parse_args(&mut self) -> SpidResult<Vec<Expr>> {
        self.expect(&TokenKind::LParen, "'('")?;
        let prev_allow = self.allow_range;
        self.allow_range = true;
        let mut args = Vec::new();
        let mut max_depth = 0usize;
        if !self.at(&TokenKind::RParen) {
            loop {
                // A named argument is `ident : expr` — lookahead distinguishes
                // it from an expression that merely starts with an identifier.
                if let TokenKind::Ident(name) = self.kind().clone() {
                    if matches!(self.peek_kind(1), TokenKind::Colon) {
                        let sp = self.span();
                        self.pos += 2; // ident + ':'
                        let value = match self.parse_expr() {
                            Ok(v) => v,
                            Err(e) => {
                                self.allow_range = prev_allow;
                                return Err(e);
                            }
                        };
                        max_depth = max_depth.max(self.expr_depth + 1);
                        args.push(Expr::NamedArg {
                            name,
                            value: Box::new(value),
                            span: sp,
                        });
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                        // A trailing comma before `)` is allowed, matching the
                        // match-arm and tuple-literal policy (F-5).
                        if self.at(&TokenKind::RParen) {
                            break;
                        }
                        continue;
                    }
                }
                let value = match self.parse_expr() {
                    Ok(v) => v,
                    Err(e) => {
                        self.allow_range = prev_allow;
                        return Err(e);
                    }
                };
                max_depth = max_depth.max(self.expr_depth);
                args.push(value);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
                // Same trailing-comma rule for positional arguments.
                if self.at(&TokenKind::RParen) {
                    break;
                }
            }
        }
        self.allow_range = prev_allow;
        self.expect(&TokenKind::RParen, "')'")?;
        self.expr_depth = max_depth;
        Ok(args)
    }

    fn parse_primary(&mut self) -> SpidResult<Expr> {
        let p = self.pos.min(self.toks.len().saturating_sub(1));
        let sp = self.toks[p].span.clone();
        self.expr_depth = 1;
        // SRV-PERF1: move owned payloads (`Ident`, `Str`, `BigIntLit`, `InterpStr`)
        // out of `self.toks[p]` instead of cloning them on every primary expression.
        let kind = match &mut self.toks[p].kind {
            TokenKind::Ident(_)
            | TokenKind::Str(_)
            | TokenKind::BigIntLit(_)
            | TokenKind::InterpStr(_)
            | TokenKind::HtmlTemplate(_) => {
                std::mem::replace(&mut self.toks[p].kind, TokenKind::Eof)
            }
            other => other.clone(),
        };
        match kind {
            TokenKind::Int(v) => {
                self.pos += 1;
                Ok(Expr::Int(v, sp))
            }
            TokenKind::BigIntLit(digits) => {
                self.pos += 1;
                self.saw_bigint_lit = true;
                Ok(Expr::Method {
                    object: Box::new(Expr::Ident("__bigint".to_string(), sp.clone())),
                    name: "from_string".to_string(),
                    args: vec![Expr::Str(digits, sp.clone())],
                    span: sp,
                })
            }
            TokenKind::Float(v) => {
                self.pos += 1;
                Ok(Expr::Float(v, sp))
            }
            TokenKind::Str(s) => {
                self.pos += 1;
                Ok(Expr::Str(s, sp))
            }
            TokenKind::InterpStr(pieces) => {
                self.pos += 1;
                self.interp_to_expr(&pieces, sp)
            }
            TokenKind::HtmlTemplate(pieces) => {
                self.pos += 1;
                self.html_template_to_expr(&pieces, sp)
            }
            // `if` as an expression: only reachable in value position, because
            // `parse_statement` consumes a leading `if` as a statement.
            TokenKind::Kw(Keyword::If) => self.parse_if_expr(),
            TokenKind::Kw(Keyword::Match) => self.parse_match_expr(),
            TokenKind::Kw(Keyword::Try) => self.parse_try_expr(sp),
            TokenKind::Kw(Keyword::True) => {
                self.pos += 1;
                Ok(Expr::Bool(true, sp))
            }
            TokenKind::Kw(Keyword::False) => {
                self.pos += 1;
                Ok(Expr::Bool(false, sp))
            }
            TokenKind::Kw(Keyword::Null) => {
                self.pos += 1;
                Ok(Expr::Null(sp))
            }
            TokenKind::Kw(Keyword::SelfKw) => {
                self.pos += 1;
                Ok(Expr::Ident("self".to_string(), sp))
            }
            // `super` — the parent class. The postfix loop turns it into
            // `super(args)` (the parent constructor) or `super.m(args)` (the
            // parent implementation of `m`); `crate::lower` resolves both.
            TokenKind::Kw(Keyword::Super) => {
                self.pos += 1;
                Ok(Expr::Super { span: sp })
            }
            TokenKind::Ident(name) => {
                self.pos += 1;
                if !self.in_match_guard && self.eat(&TokenKind::FatArrow) {
                    return self.parse_ident_arrow(name, sp);
                }
                Ok(Expr::Ident(name, sp))
            }
            TokenKind::Kw(Keyword::New) => self.parse_new_expr(sp),
            TokenKind::Kw(Keyword::Fn) | TokenKind::Kw(Keyword::Async) => self.parse_fn_expr(),
            TokenKind::LBrace => self.parse_map_literal(sp),
            TokenKind::LBracket => self.parse_list_literal(sp),
            TokenKind::LParen => {
                if !self.in_match_guard && self.is_arrow_closure_at_lparen() {
                    return self.parse_paren_arrow(sp);
                }
                self.pos += 1;
                // `(e)` is a parenthesized expression; `(a, b, c)` is a tuple
                // literal, desugared into the `tuple(...)` constructor call
                // (the same one-implementation desugar as the bitwise ops, so
                // every engine — and the checker — sees an ordinary call).
                // `(e,)` is a one-element tuple; `()` is the empty tuple.
                if self.at(&TokenKind::RParen) {
                    self.pos += 1;
                    let span = join(sp, self.prev_span());
                    return Ok(Expr::Call {
                        callee: Box::new(Expr::Ident("tuple".to_string(), span.clone())),
                        type_args: Vec::new(),
                        args: Vec::new(),
                        span,
                    });
                }
                let prev_allow = self.allow_range;
                self.allow_range = true;
                let first_res = self.parse_expr();
                self.allow_range = prev_allow;
                let first = first_res?;
                if self.eat(&TokenKind::Comma) {
                    return self.parse_tuple_rest(first, sp);
                }
                self.expect(&TokenKind::RParen, "')'")?;
                Ok(first)
            }
            TokenKind::Kw(Keyword::Yield) => {
                let sp = self.expect_kw(Keyword::Yield)?;
                if self.at(&TokenKind::LParen) && self.peek_kind(1) == &TokenKind::RParen {
                    self.pos += 2;
                    let span = join(sp.clone(), self.prev_span());
                    Ok(Expr::Call {
                        callee: Box::new(Expr::Ident("yield".to_string(), sp)),
                        type_args: Vec::new(),
                        args: Vec::new(),
                        span,
                    })
                } else {
                    Err(self.err_here("`yield` in expression position must be `yield()`"))
                }
            }
            TokenKind::IntMinMagnitude => {
                Err(err_at(
                    crate::diagnostics::Phase::Lexer,
                    self.span(),
                    "integer '9223372036854775808' is out of i64 range (add an `n` suffix for a big integer)",
                ))
            }
            _ => Err(self.err_here(format!("unexpected {}", describe(&kind)))),
        }
    }

    #[inline(never)]
    fn parse_new_expr(&mut self, sp: Span) -> SpidResult<Expr> {
        self.pos += 1;
        let (class, cls_sp) = self.expect_ident()?;
        // LB-23: `new module.Class(args)` (and chained `new a.b.Class(args)`)
        // constructs a class exported on a module namespace map by desugaring
        // to the equivalent `module.Class(args)` call.
        if self.eat(&TokenKind::Dot) {
            let mut object = Expr::Ident(class, cls_sp);
            let (mut member, mut mem_sp) = self.expect_ident()?;
            while self.eat(&TokenKind::Dot) {
                let fspan = join(object.span().clone(), mem_sp);
                object = Expr::Field {
                    object: Box::new(object),
                    name: member,
                    span: fspan,
                };
                let next = self.expect_ident()?;
                member = next.0;
                mem_sp = next.1;
            }
            if self.eat(&TokenKind::Lt) {
                let _ = self.parse_type_arg_list()?;
            }
            let args = self.parse_args()?;
            let depth = self.expr_depth + 1;
            if depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            self.expr_depth = depth;
            let span = join(sp, self.prev_span());
            return Ok(Expr::Method {
                object: Box::new(object),
                name: member,
                args,
                span,
            });
        }
        let type_args = if self.eat(&TokenKind::Lt) {
            self.parse_type_arg_list()?
        } else {
            Vec::new()
        };
        let args = self.parse_args()?;
        let depth = self.expr_depth + 1;
        if depth > MAX_EXPR_CHAIN {
            return Err(self.chain_depth_err());
        }
        self.expr_depth = depth;
        let span = join(sp, self.prev_span());
        Ok(Expr::New {
            class,
            type_args,
            args,
            span,
        })
    }

    #[inline(never)]
    fn parse_fn_expr(&mut self) -> SpidResult<Expr> {
        let proto = self.parse_fn(true, None, false)?;
        let depth = self.expr_depth + 1;
        self.check_expr_depth(depth)?;
        self.expr_depth = depth;
        Ok(Expr::Fn(Box::new(proto)))
    }

    #[inline(never)]
    fn parse_ident_arrow(&mut self, name: String, sp: Span) -> SpidResult<Expr> {
        let body = self.parse_arrow_body()?;
        let depth = self.expr_depth + 1;
        self.check_expr_depth(depth)?;
        self.expr_depth = depth;
        let span = join(sp.clone(), body.span.clone());
        Ok(Expr::Fn(Box::new(FnProto {
            vis: Vis::Private,
            is_async: false,
            is_extern: false,
            is_variadic: false,
            name: None,
            params: vec![Param {
                name,
                ty: None,
                default: None,
                span: sp,
            }],
            ret: None,
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            body,
            span,
        })))
    }

    #[inline(never)]
    fn parse_paren_arrow(&mut self, sp: Span) -> SpidResult<Expr> {
        let params = self.parse_params()?;
        let ret = if self.eat(&TokenKind::Arrow) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&TokenKind::FatArrow, "'=>' after arrow parameters")?;
        let body = self.parse_arrow_body()?;
        let depth = self.expr_depth + 1;
        self.check_expr_depth(depth)?;
        self.expr_depth = depth;
        let span = join(sp, body.span.clone());
        Ok(Expr::Fn(Box::new(FnProto {
            vis: Vis::Private,
            is_async: false,
            is_extern: false,
            is_variadic: false,
            name: None,
            params,
            ret: ret.map(Box::new),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            body,
            span,
        })))
    }

    #[inline(never)]
    fn parse_map_literal(&mut self, sp: Span) -> SpidResult<Expr> {
        self.pos += 1;
        let mut args = Vec::new();
        let mut max_depth = 0usize;
        if !self.at(&TokenKind::RBrace) {
            loop {
                let key = self.parse_expr()?;
                max_depth = max_depth.max(self.expr_depth);
                self.expect(&TokenKind::Colon, "':' after map key")?;
                let val = self.parse_expr()?;
                max_depth = max_depth.max(self.expr_depth);
                args.push(key);
                args.push(val);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
                if self.at(&TokenKind::RBrace) {
                    break;
                }
            }
        }
        let end = self
            .expect(&TokenKind::RBrace, "'}'")
            .map(|()| self.prev_span())?;
        let depth = max_depth + 1;
        self.check_expr_depth(depth)?;
        self.expr_depth = depth;
        let span = join(sp, end);
        Ok(Expr::Call {
            callee: Box::new(Expr::Ident("map".to_string(), span.clone())),
            type_args: Vec::new(),
            args,
            span,
        })
    }

    #[inline(never)]
    fn parse_list_literal(&mut self, sp: Span) -> SpidResult<Expr> {
        self.pos += 1;
        let prev_allow = self.allow_range;
        self.allow_range = true;
        let mut items = Vec::new();
        let mut max_depth = 0usize;
        if !self.at(&TokenKind::RBracket) {
            loop {
                let it = match self.parse_expr() {
                    Ok(v) => v,
                    Err(e) => {
                        self.allow_range = prev_allow;
                        return Err(e);
                    }
                };
                items.push(it);
                max_depth = max_depth.max(self.expr_depth);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
                if self.at(&TokenKind::RBracket) {
                    break;
                }
            }
        }
        self.allow_range = prev_allow;
        let end = self
            .expect(&TokenKind::RBracket, "']'")
            .map(|()| self.prev_span())?;
        let depth = max_depth + 1;
        self.check_expr_depth(depth)?;
        self.expr_depth = depth;
        let span = join(sp, end);
        Ok(Expr::List(items, span))
    }

    #[inline(never)]
    fn parse_tuple_rest(&mut self, first: Expr, sp: Span) -> SpidResult<Expr> {
        let mut max_depth = self.expr_depth;
        let mut items = vec![first];
        while !self.at(&TokenKind::RParen) {
            items.push(self.parse_expr()?);
            max_depth = max_depth.max(self.expr_depth);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen, "')'")?;
        let depth = max_depth + 1;
        self.check_expr_depth(depth)?;
        self.expr_depth = depth;
        let span = join(sp, self.prev_span());
        Ok(Expr::Call {
            callee: Box::new(Expr::Ident("tuple".to_string(), span.clone())),
            type_args: Vec::new(),
            args: items,
            span,
        })
    }

    /// Look ahead from `(` (`self.pos`) to see if this parenthesized list is an
    /// arrow closure parameter list `(a, b) => ...` or `(a: int) -> int => ...`.
    #[inline(never)]
    fn is_arrow_closure_at_lparen(&self) -> bool {
        let mut idx = self.pos + 1;
        match self.toks.get(idx).map(|t| &t.kind) {
            Some(TokenKind::RParen) | Some(TokenKind::Ident(_)) => {}
            _ => return false,
        }
        let mut depth = 1usize;
        while idx < self.toks.len() && depth > 0 {
            match &self.toks[idx].kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth -= 1,
                TokenKind::Semi | TokenKind::Eof => return false,
                _ => {}
            }
            idx += 1;
        }
        if depth != 0 {
            return false;
        }
        if matches!(self.toks.get(idx).map(|t| &t.kind), Some(TokenKind::Arrow)) {
            idx += 1;
            loop {
                match self.toks.get(idx).map(|t| &t.kind) {
                    Some(TokenKind::Ident(_)) | Some(TokenKind::Kw(Keyword::Null)) => idx += 1,
                    _ => return false,
                }
                if matches!(self.toks.get(idx).map(|t| &t.kind), Some(TokenKind::Lt)) {
                    let mut adepth = 1usize;
                    idx += 1;
                    while idx < self.toks.len() && adepth > 0 {
                        match &self.toks[idx].kind {
                            TokenKind::Lt => adepth += 1,
                            TokenKind::Gt => adepth -= 1,
                            TokenKind::Eof => return false,
                            _ => {}
                        }
                        idx += 1;
                    }
                }
                if matches!(
                    self.toks.get(idx).map(|t| &t.kind),
                    Some(TokenKind::Question)
                ) {
                    idx += 1;
                }
                if matches!(self.toks.get(idx).map(|t| &t.kind), Some(TokenKind::Pipe)) {
                    idx += 1;
                    continue;
                }
                break;
            }
        }
        matches!(
            self.toks.get(idx).map(|t| &t.kind),
            Some(TokenKind::FatArrow)
        )
    }

    fn parse_arrow_body(&mut self) -> SpidResult<Block> {
        let is_map_lit = self.at(&TokenKind::LBrace)
            && !matches!(
                self.peek_kind(1),
                TokenKind::RBrace
                    | TokenKind::Kw(Keyword::Let)
                    | TokenKind::Kw(Keyword::Const)
                    | TokenKind::Kw(Keyword::Return)
                    | TokenKind::Kw(Keyword::If)
                    | TokenKind::Kw(Keyword::While)
                    | TokenKind::Kw(Keyword::For)
                    | TokenKind::Kw(Keyword::Try)
                    | TokenKind::Kw(Keyword::Throw)
                    | TokenKind::Kw(Keyword::Break)
                    | TokenKind::Kw(Keyword::Continue)
                    | TokenKind::Kw(Keyword::Yield)
                    | TokenKind::Kw(Keyword::Fn)
                    | TokenKind::Kw(Keyword::Class)
            )
            && self.peek_kind(2) == &TokenKind::Colon;
        if self.at(&TokenKind::LBrace) && !is_map_lit {
            self.parse_block()
        } else {
            let e = self.parse_expr()?;
            let span = e.span().clone();
            Ok(Block {
                stmts: vec![Stmt::Return {
                    value: Some(e),
                    span: span.clone(),
                }],
                span,
            })
        }
    }
}

fn describe(k: &TokenKind) -> String {
    match k {
        TokenKind::Eof => "end of file".to_string(),
        TokenKind::Kw(kw) => format!("keyword '{}'", kw.as_str()),
        TokenKind::Ident(s) => format!("'{}'", s),
        TokenKind::Int(v) => format!("integer {}", v),
        TokenKind::BigIntLit(s) => format!("big integer {}n", s),
        TokenKind::IntMinMagnitude => "integer 9223372036854775808".to_string(),
        TokenKind::Float(v) => format!("number {}", v),
        TokenKind::Str(s) => format!("string \"{}\"", s),
        TokenKind::InterpStr(_) => "interpolated string".to_string(),
        TokenKind::HtmlTemplate(_) => "html template".to_string(),
        TokenKind::Label(s) => format!("label '{}", s),
        TokenKind::Plus => "'+'".to_string(),
        TokenKind::Minus => "'-'".to_string(),
        TokenKind::Star => "'*'".to_string(),
        TokenKind::Slash => "'/'".to_string(),
        TokenKind::Percent => "'%'".to_string(),
        TokenKind::EqEq => "'=='".to_string(),
        TokenKind::BangEq => "'!='".to_string(),
        TokenKind::Lt => "'<'".to_string(),
        TokenKind::Le => "'<='".to_string(),
        TokenKind::Gt => "'>'".to_string(),
        TokenKind::Ge => "'>='".to_string(),
        TokenKind::Assign => "'='".to_string(),
        TokenKind::At => "'@'".to_string(),
        TokenKind::PlusEq => "'+='".to_string(),
        TokenKind::MinusEq => "'-='".to_string(),
        TokenKind::StarEq => "'*='".to_string(),
        TokenKind::SlashEq => "'/='".to_string(),
        TokenKind::PercentEq => "'%='".to_string(),
        TokenKind::LParen => "'('".to_string(),
        TokenKind::RParen => "')'".to_string(),
        TokenKind::LBrace => "'{'".to_string(),
        TokenKind::RBrace => "'}'".to_string(),
        TokenKind::LBracket => "'['".to_string(),
        TokenKind::RBracket => "']'".to_string(),
        TokenKind::Comma => "','".to_string(),
        TokenKind::Colon => "':'".to_string(),
        TokenKind::Semi => "';'".to_string(),
        TokenKind::Dot => "'.'".to_string(),
        TokenKind::Arrow => "'->'".to_string(),
        TokenKind::Amp => "'&'".to_string(),
        TokenKind::AmpAmp => "'&&'".to_string(),
        TokenKind::Pipe => "'|'".to_string(),
        TokenKind::PipePipe => "'||'".to_string(),
        TokenKind::Caret => "'^'".to_string(),
        TokenKind::Tilde => "'~'".to_string(),
        TokenKind::DotDot => "'..'".to_string(),
        TokenKind::Shl => "'<<'".to_string(),
        TokenKind::Shr => "'>>'".to_string(),
        TokenKind::Question => "'?'".to_string(),
        TokenKind::QuestionDot => "'?.'".to_string(),
        TokenKind::QuestionQuestion => "'??'".to_string(),
        TokenKind::FatArrow => "'=>'".to_string(),
    }
}

/// Desugar a bitwise operator into a call of the stdlib native.
///
/// Keeping these as calls rather than new opcodes means one implementation
/// serves the interpreter, the VM and the AOT backend, and the type/range
/// errors come from one place.
fn bit_call(name: &str, l: Expr, r: Expr) -> Expr {
    let span = join(l.span().clone(), r.span().clone());
    Expr::Call {
        callee: Box::new(Expr::Ident(name.to_string(), span.clone())),
        type_args: Vec::new(),
        args: vec![l, r],
        span,
    }
}

/// Desugar an interpolated literal into a concatenation.
///
/// `"hi {name} and {user.age}"` becomes
/// `"hi " + string(name) + " and " + string(user.age)`.
///
/// Doing it here rather than in `crate::lower` is deliberate: the rewrite needs
/// no scope information, and expanding it into ordinary `Ident`/`Field` nodes
/// means the semantic checker reports `unknown name 'name'` and the type of a
/// mistyped hole for free — no new AST node, no engine work.
///
/// Every hole is wrapped in `string(...)` so an `int` or `bool` interpolates
/// without an explicit conversion (`string` is idempotent on strings).
impl Parser {
    /// Build the concatenation for an interpolated string. `{path}` holes are
    /// spliced directly; `{expr}` holes are compiled by lexing and parsing the
    /// captured text as an expression (`"{len(xs)}"`, `"{a + 1}"`).
    fn interp_to_expr(
        &mut self,
        pieces: &[crate::lexer::token::InterpPiece],
        sp: Span,
    ) -> SpidResult<Expr> {
        use crate::lexer::token::InterpPiece;
        let mut parts: Vec<(Expr, usize)> = Vec::new();
        for piece in pieces {
            match piece {
                InterpPiece::Lit(text) => {
                    if !text.is_empty() {
                        parts.push((Expr::Str(text.clone(), sp.clone()), 1));
                    }
                }
                InterpPiece::Path(segments) => {
                    let seg_depth = segments.len().saturating_add(1);
                    self.check_expr_depth(seg_depth)?;
                    let mut path = Expr::Ident(segments[0].clone(), sp.clone());
                    for seg in &segments[1..] {
                        path = Expr::Field {
                            object: Box::new(path),
                            name: seg.clone(),
                            span: sp.clone(),
                        };
                    }
                    parts.push((
                        Expr::Call {
                            callee: Box::new(Expr::Ident("string".to_string(), sp.clone())),
                            type_args: Vec::new(),
                            args: vec![path],
                            span: sp.clone(),
                        },
                        seg_depth,
                    ));
                }
                InterpPiece::Hole(raw) => {
                    // Try to compile the hole as an expression. If it does not
                    // parse (`"{not a hole}"`, `"{a, b}"`), the braces are
                    // plain text - that keeps prose and template text working
                    // while still allowing `"{len(xs)}"`.
                    let compiled = crate::lexer::Lexer::new(raw, Arc::from("<interp>"))
                        .tokenize()
                        .ok()
                        .and_then(|toks| {
                            let mut sub = Parser {
                                toks,
                                pos: 0,
                                // Inherit the parent's nesting budget: each
                                // hole used to start a fresh parser at depth 0,
                                // so a chain of nested holes never tripped
                                // MAX_PARSE_DEPTH and overflowed the stack.
                                depth: self.depth,
                                expr_depth: 0,
                                saw_bigint_lit: false,
                                saw_yield: false,
                                value_block_depth: self.value_block_depth,
                                in_match_guard: false,
                                recovering: false,
                                diags: Vec::new(),
                                speculative: false,
                                pending_gt: false,
                                html_tmp_id: self.html_tmp_id,
                                allow_range: true,
                                strict_types: false,
                            };
                            match sub.parse_expr() {
                                Ok(e) if sub.at(&TokenKind::Eof) => {
                                    self.html_tmp_id = sub.html_tmp_id;
                                    Some((e, sub.saw_bigint_lit, sub.expr_depth))
                                }
                                _ => None,
                            }
                        });
                    let Some((expr, used_bigint, hole_depth)) = compiled else {
                        parts.push((Expr::Str(format!("{{{}}}", raw), sp.clone()), 1));
                        continue;
                    };
                    // A big-integer literal inside the hole needs the program
                    // import too.
                    if used_bigint {
                        self.saw_bigint_lit = true;
                    }
                    let d = hole_depth + 1;
                    self.check_expr_depth(d)?;
                    parts.push((
                        Expr::Call {
                            callee: Box::new(Expr::Ident("string".to_string(), sp.clone())),
                            type_args: Vec::new(),
                            args: vec![expr],
                            span: sp.clone(),
                        },
                        d,
                    ));
                }
            }
        }
        if parts.is_empty() {
            self.expr_depth = 1;
            return Ok(Expr::Str(String::new(), sp));
        }
        // Fold with `+`, which concatenates strings. Each step deepens the
        // left-associative AST spine by 1, so guard against unbounded chains.
        let mut iter = parts.into_iter();
        let (mut out, mut depth) = iter.next().expect("non-empty");
        for (p, pdepth) in iter {
            depth = depth.max(pdepth) + 1;
            if depth > MAX_EXPR_CHAIN {
                return Err(self.chain_depth_err());
            }
            out = Expr::Binary {
                op: crate::ast::BinOp::Add,
                l: Box::new(out),
                r: Box::new(p),
                span: sp.clone(),
            };
        }
        self.expr_depth = depth;
        Ok(out)
    }

    fn parse_html_sub_expr(&mut self, raw: &str, sp: &Span) -> SpidResult<(Expr, usize)> {
        let toks = crate::lexer::Lexer::new(raw, Arc::from("<interp>"))
            .tokenize()
            .map_err(|mut d| {
                d.phase = Phase::Parser;
                d.span = Some(sp.clone());
                d.message = format!(
                    "invalid expression in html template '{}': {}",
                    raw, d.message
                );
                d
            })?;
        let mut sub = Parser {
            toks,
            pos: 0,
            depth: self.depth,
            expr_depth: 0,
            saw_bigint_lit: false,
            saw_yield: false,
            value_block_depth: self.value_block_depth,
            in_match_guard: false,
            recovering: false,
            diags: Vec::new(),
            speculative: false,
            pending_gt: false,
            html_tmp_id: self.html_tmp_id,
            allow_range: true,
            strict_types: false,
        };
        let expr = sub.parse_expr().map_err(|d| {
            err_at(
                Phase::Parser,
                sp.clone(),
                format!(
                    "invalid expression in html template '{}': {}",
                    raw, d.message
                ),
            )
        })?;
        if !sub.at(&TokenKind::Eof) {
            return Err(err_at(
                Phase::Parser,
                sp.clone(),
                format!(
                    "invalid expression in html template '{}': trailing input",
                    raw
                ),
            ));
        }
        if sub.saw_bigint_lit {
            self.saw_bigint_lit = true;
        }
        self.html_tmp_id = sub.html_tmp_id;
        Ok((expr, sub.expr_depth))
    }

    fn html_escape_call(&self, expr: Expr, sp: &Span) -> Expr {
        let mut out = Expr::Call {
            callee: Box::new(Expr::Ident("string".to_string(), sp.clone())),
            type_args: Vec::new(),
            args: vec![expr],
            span: sp.clone(),
        };
        for (from, to) in [
            ("&", "&amp;"),
            ("<", "&lt;"),
            (">", "&gt;"),
            ("\"", "&quot;"),
            ("'", "&#39;"),
        ] {
            out = Expr::Method {
                object: Box::new(out),
                name: "replace".to_string(),
                args: vec![
                    Expr::Str(from.to_string(), sp.clone()),
                    Expr::Str(to.to_string(), sp.clone()),
                ],
                span: sp.clone(),
            };
        }
        out
    }

    fn html_string_call(&self, expr: Expr, sp: &Span) -> Expr {
        Expr::Call {
            callee: Box::new(Expr::Ident("string".to_string(), sp.clone())),
            type_args: Vec::new(),
            args: vec![expr],
            span: sp.clone(),
        }
    }

    fn parse_html_stmts(
        &mut self,
        pieces: &[crate::lexer::token::HtmlPiece],
        idx: &mut usize,
        buf: &str,
        stop_mode: u8, // 0 = top-level, 1 = inside if/elif, 2 = inside else, 3 = inside for
        sp: &Span,
    ) -> SpidResult<Vec<Stmt>> {
        use crate::lexer::token::HtmlPiece;
        let mut stmts = Vec::new();
        while *idx < pieces.len() {
            match &pieces[*idx] {
                HtmlPiece::Lit(text) => {
                    *idx += 1;
                    if !text.is_empty() {
                        stmts.push(Stmt::Expr(Expr::Method {
                            object: Box::new(Expr::Ident(buf.to_string(), sp.clone())),
                            name: "push".to_string(),
                            args: vec![Expr::Str(text.clone(), sp.clone())],
                            span: sp.clone(),
                        }));
                    }
                }
                HtmlPiece::EscExpr(raw) => {
                    *idx += 1;
                    let (expr, ed) = self.parse_html_sub_expr(raw, sp)?;
                    self.check_expr_depth(ed + 6)?;
                    let escaped = self.html_escape_call(expr, sp);
                    stmts.push(Stmt::Expr(Expr::Method {
                        object: Box::new(Expr::Ident(buf.to_string(), sp.clone())),
                        name: "push".to_string(),
                        args: vec![escaped],
                        span: sp.clone(),
                    }));
                }
                HtmlPiece::RawExpr(raw) => {
                    *idx += 1;
                    let (expr, ed) = self.parse_html_sub_expr(raw, sp)?;
                    self.check_expr_depth(ed + 1)?;
                    let s_expr = self.html_string_call(expr, sp);
                    stmts.push(Stmt::Expr(Expr::Method {
                        object: Box::new(Expr::Ident(buf.to_string(), sp.clone())),
                        name: "push".to_string(),
                        args: vec![s_expr],
                        span: sp.clone(),
                    }));
                }
                HtmlPiece::If(cond_raw) => {
                    *idx += 1;
                    let (cond, cd) = self.parse_html_sub_expr(cond_raw, sp)?;
                    self.check_expr_depth(cd)?;
                    let then_stmts = self.parse_html_stmts(pieces, idx, buf, 1, sp)?;
                    let mut elifs = Vec::new();
                    let mut els = None;
                    let mut closed = false;
                    while *idx < pieces.len() {
                        match &pieces[*idx] {
                            HtmlPiece::Elif(ec_raw) => {
                                if els.is_some() {
                                    return Err(err_at(
                                        Phase::Parser,
                                        sp.clone(),
                                        "unexpected {elif} after {else} in html template",
                                    ));
                                }
                                *idx += 1;
                                let (ec, ecd) = self.parse_html_sub_expr(ec_raw, sp)?;
                                self.check_expr_depth(ecd)?;
                                let e_stmts = self.parse_html_stmts(pieces, idx, buf, 1, sp)?;
                                elifs.push((
                                    ec,
                                    Block {
                                        stmts: e_stmts,
                                        span: sp.clone(),
                                    },
                                ));
                            }
                            HtmlPiece::Else => {
                                if els.is_some() {
                                    return Err(err_at(
                                        Phase::Parser,
                                        sp.clone(),
                                        "duplicate {else} in html template",
                                    ));
                                }
                                *idx += 1;
                                let el_stmts = self.parse_html_stmts(pieces, idx, buf, 2, sp)?;
                                els = Some(Box::new(Block {
                                    stmts: el_stmts,
                                    span: sp.clone(),
                                }));
                            }
                            HtmlPiece::EndIf => {
                                *idx += 1;
                                closed = true;
                                break;
                            }
                            HtmlPiece::EndFor => {
                                return Err(err_at(
                                    Phase::Parser,
                                    sp.clone(),
                                    "mismatched {/for} inside {if} in html template",
                                ));
                            }
                            _ => break,
                        }
                    }
                    if !closed {
                        return Err(err_at(
                            Phase::Parser,
                            sp.clone(),
                            "unclosed {if} in html template",
                        ));
                    }
                    stmts.push(Stmt::If {
                        cond: Box::new(cond),
                        then: Box::new(Block {
                            stmts: then_stmts,
                            span: sp.clone(),
                        }),
                        elifs,
                        els,
                        span: sp.clone(),
                    });
                }
                HtmlPiece::For { var, iter } => {
                    *idx += 1;
                    let (iter_expr, id) = self.parse_html_sub_expr(iter, sp)?;
                    self.check_expr_depth(id)?;
                    let body_stmts = self.parse_html_stmts(pieces, idx, buf, 3, sp)?;
                    match pieces.get(*idx) {
                        Some(HtmlPiece::EndFor) => {
                            *idx += 1;
                        }
                        _ => {
                            return Err(err_at(
                                Phase::Parser,
                                sp.clone(),
                                "unclosed {for} in html template",
                            ));
                        }
                    }
                    stmts.push(Stmt::ForIn {
                        label: None,
                        var: var.clone(),
                        var2: None,
                        iter: Box::new(iter_expr),
                        body: Box::new(Block {
                            stmts: body_stmts,
                            span: sp.clone(),
                        }),
                        span: sp.clone(),
                    });
                }
                HtmlPiece::Elif(_) => {
                    if stop_mode == 1 {
                        return Ok(stmts);
                    }
                    return Err(err_at(
                        Phase::Parser,
                        sp.clone(),
                        "unexpected {elif} in html template",
                    ));
                }
                HtmlPiece::Else => {
                    if stop_mode == 1 {
                        return Ok(stmts);
                    }
                    return Err(err_at(
                        Phase::Parser,
                        sp.clone(),
                        "unexpected {else} in html template",
                    ));
                }
                HtmlPiece::EndIf => {
                    if stop_mode == 1 || stop_mode == 2 {
                        return Ok(stmts);
                    }
                    return Err(err_at(
                        Phase::Parser,
                        sp.clone(),
                        "unexpected {/if} in html template",
                    ));
                }
                HtmlPiece::EndFor => {
                    if stop_mode == 3 {
                        return Ok(stmts);
                    }
                    return Err(err_at(
                        Phase::Parser,
                        sp.clone(),
                        "unexpected {/for} in html template",
                    ));
                }
            }
        }
        Ok(stmts)
    }

    fn html_template_to_expr(
        &mut self,
        pieces: &[crate::lexer::token::HtmlPiece],
        sp: Span,
    ) -> SpidResult<Expr> {
        use crate::lexer::token::HtmlPiece;
        let has_ctrl = pieces.iter().any(|p| {
            matches!(
                p,
                HtmlPiece::If(_)
                    | HtmlPiece::Elif(_)
                    | HtmlPiece::Else
                    | HtmlPiece::EndIf
                    | HtmlPiece::For { .. }
                    | HtmlPiece::EndFor
            )
        });
        if !has_ctrl {
            let mut parts: Vec<(Expr, usize)> = Vec::new();
            for piece in pieces {
                match piece {
                    HtmlPiece::Lit(text) => {
                        if !text.is_empty() {
                            parts.push((Expr::Str(text.clone(), sp.clone()), 1));
                        }
                    }
                    HtmlPiece::EscExpr(raw) => {
                        let (expr, ed) = self.parse_html_sub_expr(raw, &sp)?;
                        let d = ed + 6;
                        self.check_expr_depth(d)?;
                        parts.push((self.html_escape_call(expr, &sp), d));
                    }
                    HtmlPiece::RawExpr(raw) => {
                        let (expr, ed) = self.parse_html_sub_expr(raw, &sp)?;
                        let d = ed + 1;
                        self.check_expr_depth(d)?;
                        parts.push((self.html_string_call(expr, &sp), d));
                    }
                    _ => unreachable!(),
                }
            }
            if parts.is_empty() {
                self.expr_depth = 1;
                return Ok(Expr::Str(String::new(), sp));
            }
            let mut iter = parts.into_iter();
            let (mut out, mut depth) = iter.next().expect("non-empty");
            for (p, pdepth) in iter {
                depth = depth.max(pdepth) + 1;
                if depth > MAX_EXPR_CHAIN {
                    return Err(self.chain_depth_err());
                }
                out = Expr::Binary {
                    op: crate::ast::BinOp::Add,
                    l: Box::new(out),
                    r: Box::new(p),
                    span: sp.clone(),
                };
            }
            self.expr_depth = depth;
            return Ok(out);
        }

        let buf = format!("__html_{}", self.html_tmp_id);
        self.html_tmp_id += 1;
        let mut idx = 0usize;
        let mut body_stmts = Vec::new();
        body_stmts.push(Stmt::Let {
            vis: Vis::Private,
            name: buf.clone(),
            ty: None,
            value: Some(Expr::List(Vec::new(), sp.clone())),
            span: sp.clone(),
        });
        let inner = self.parse_html_stmts(pieces, &mut idx, &buf, 0, &sp)?;
        body_stmts.extend(inner);
        body_stmts.push(Stmt::Expr(Expr::Method {
            object: Box::new(Expr::Ident(buf, sp.clone())),
            name: "join".to_string(),
            args: vec![Expr::Str(String::new(), sp.clone())],
            span: sp.clone(),
        }));
        self.expr_depth = 3;
        Ok(Expr::If {
            cond: Box::new(Expr::Bool(true, sp.clone())),
            then: Box::new(Block {
                stmts: body_stmts,
                span: sp.clone(),
            }),
            els: Some(Box::new(Block {
                stmts: vec![Stmt::Expr(Expr::Str(String::new(), sp.clone()))],
                span: sp.clone(),
            })),
            span: sp,
        })
    }
}

fn join(a: Span, b: Span) -> Span {
    // Span a composite node from a's start to b's end. b's length is its own
    // token width, so b's end column is `b.col + b.len`; the composite length is
    // the distance from a's start to that end. For multi-line spans only the
    // start position is meaningful, so we keep a's own length.
    if b.line >= a.line {
        let end_col = b.col.saturating_add(b.len);
        let len = end_col.saturating_sub(a.col).max(1);
        Span::new(a.file, a.line, a.col, len)
    } else {
        Span::new(a.file, a.line, a.col, a.len.max(1))
    }
}

fn finalize_program(
    mut stmts: Vec<Stmt>,
    saw_yield: bool,
    saw_bigint_lit: bool,
    strict_types: bool,
) -> Program {
    if saw_yield {
        stmts.insert(
            0,
            Stmt::Import {
                path: "gen".to_string(),
                alias: Some("__gen".to_string()),
                span: Span::new("<yield>", 0, 0, 0),
            },
        );
    }
    if saw_bigint_lit {
        // A big-integer literal needs the bigint module. Inject the
        // import first so the module loader sees it like any other.
        stmts.insert(
            0,
            Stmt::Import {
                path: "bigint".to_string(),
                alias: Some("__bigint".to_string()),
                span: Span::new("<bigint-literal>", 0, 0, 0),
            },
        );
    }
    Program {
        stmts,
        strict_types,
    }
}

/// Byte threshold above which `parse_file` / `parse_file_recovering` stream
/// tokens in top-level chunks (`SRV-PERF1`) to avoid holding a full file's
/// `Vec<Token>` simultaneously with the AST.
const CHUNKED_PARSE_MIN_BYTES: usize = 65_536;
const CHUNKED_PARSE_TARGET_TOKENS: usize = 4_096;

pub fn parse_file(src: &str, file: Arc<str>) -> SpidResult<Program> {
    if src.len() < CHUNKED_PARSE_MIN_BYTES {
        let toks = crate::lexer::Lexer::new(src, file).tokenize()?;
        return parse(toks);
    }
    let mut lexer = crate::lexer::Lexer::new(src, file);
    let mut carry = None;
    let mut stmts = Vec::new();
    let mut seen_non_import = false;
    let mut saw_yield = false;
    let mut saw_bigint_lit = false;
    let mut strict_types = false;
    let mut html_tmp_id = 0usize;
    loop {
        let (toks, done) =
            lexer.tokenize_top_level_chunk(CHUNKED_PARSE_TARGET_TOKENS, &mut carry)?;
        let mut p = Parser {
            toks,
            saw_bigint_lit: false,
            saw_yield: false,
            pos: 0,
            depth: 0,
            expr_depth: 0,
            value_block_depth: 0,
            in_match_guard: false,
            recovering: false,
            diags: Vec::new(),
            speculative: false,
            pending_gt: false,
            html_tmp_id,
            allow_range: true,
            strict_types,
        };
        p.parse_program_into(&mut stmts, &mut seen_non_import)?;
        saw_yield |= p.saw_yield;
        saw_bigint_lit |= p.saw_bigint_lit;
        strict_types |= p.strict_types;
        html_tmp_id = p.html_tmp_id;
        if done {
            break;
        }
    }
    Ok(finalize_program(
        stmts,
        saw_yield,
        saw_bigint_lit,
        strict_types,
    ))
}

pub fn parse_file_recovering(
    src: &str,
    file: Arc<str>,
) -> (Program, Vec<crate::diagnostics::Diagnostic>) {
    if src.len() < CHUNKED_PARSE_MIN_BYTES {
        return match crate::lexer::Lexer::new(src, file).tokenize() {
            Ok(toks) => parse_recovering(toks),
            Err(d) => (
                Program {
                    stmts: Vec::new(),
                    strict_types: false,
                },
                vec![d],
            ),
        };
    }
    let mut lexer = crate::lexer::Lexer::new(src, file);
    let mut carry = None;
    let mut stmts = Vec::new();
    let mut seen_non_import = false;
    let mut saw_yield = false;
    let mut saw_bigint_lit = false;
    let mut strict_types = false;
    let mut html_tmp_id = 0usize;
    let mut diags: Vec<crate::diagnostics::Diagnostic> = Vec::new();
    loop {
        let (toks, done) =
            match lexer.tokenize_top_level_chunk(CHUNKED_PARSE_TARGET_TOKENS, &mut carry) {
                Ok(pair) => pair,
                Err(d) => {
                    if diags.len() < MAX_PARSE_DIAGS {
                        diags.push(d);
                    }
                    return (
                        Program {
                            stmts: Vec::new(),
                            strict_types: false,
                        },
                        diags,
                    );
                }
            };
        let mut p = Parser {
            toks,
            saw_bigint_lit: false,
            saw_yield: false,
            pos: 0,
            depth: 0,
            expr_depth: 0,
            value_block_depth: 0,
            in_match_guard: false,
            recovering: true,
            diags: std::mem::take(&mut diags),
            speculative: false,
            pending_gt: false,
            html_tmp_id,
            allow_range: true,
            strict_types,
        };
        match p.parse_program_into(&mut stmts, &mut seen_non_import) {
            Ok(()) => {
                diags = p.diags;
                saw_yield |= p.saw_yield;
                saw_bigint_lit |= p.saw_bigint_lit;
                strict_types |= p.strict_types;
                html_tmp_id = p.html_tmp_id;
            }
            Err(d) => {
                diags = p.diags;
                if diags.len() < MAX_PARSE_DIAGS {
                    diags.push(d);
                }
                return (
                    Program {
                        stmts: Vec::new(),
                        strict_types: false,
                    },
                    diags,
                );
            }
        }
        if done || diags.len() >= MAX_PARSE_DIAGS {
            break;
        }
    }
    (
        finalize_program(stmts, saw_yield, saw_bigint_lit, strict_types),
        diags,
    )
}

#[cfg(test)]
mod audit_fix_tests {
    use super::*;

    /// SEC-D1: a flat operator chain deeper than `MAX_EXPR_CHAIN` must be a
    /// clean parser error rather than overflowing downstream recursive passes.
    #[test]
    fn chain_deeper_than_cap_is_clean_parser_error() {
        let n = MAX_EXPR_CHAIN + 50;
        let mut src = String::with_capacity(n * 2);
        for i in 0..n {
            if i > 0 {
                src.push('+');
            }
            src.push('1');
        }
        let file: std::sync::Arc<str> = std::sync::Arc::from("chain.matrix");
        let err = parse_expression(&src, file).expect_err("chain over cap must fail cleanly");
        assert!(
            err.message.contains("expression chain deeper"),
            "unexpected error: {}",
            err.message
        );
    }

    /// SEC-D1 regression guard: a moderate chain parses fine.
    #[test]
    fn moderate_chain_parses() {
        let file: std::sync::Arc<str> = std::sync::Arc::from("chain_ok.matrix");
        let mut src = String::new();
        for i in 0..500 {
            if i > 0 {
                src.push('+');
            }
            src.push('1');
        }
        parse_expression(&src, file).expect("500-term chain must parse");
    }

    /// SEC-D1: wide sibling collections (e.g. a large list literal) have
    /// bounded depth and must still parse cleanly.
    #[test]
    fn wide_list_literal_parses() {
        let mut src = String::from("[");
        for i in 0..(MAX_EXPR_CHAIN + 200) {
            if i > 0 {
                src.push(',');
            }
            src.push_str("1+2");
        }
        src.push(']');
        let file: std::sync::Arc<str> = std::sync::Arc::from("wide.matrix");
        parse_expression(&src, file).expect("wide list with shallow elements must parse");
    }

    /// SEC-D1: postfix chains (`.a.a.a...`) are bounded by `MAX_EXPR_CHAIN`.
    #[test]
    fn postfix_chain_deeper_than_cap_is_clean_parser_error() {
        let n = MAX_EXPR_CHAIN + 50;
        let mut src = String::from("t");
        for _ in 0..n {
            src.push_str(".a");
        }
        let file: std::sync::Arc<str> = std::sync::Arc::from("postfix.matrix");
        let err = parse_expression(&src, file).expect_err("postfix chain over cap must fail");
        assert!(
            err.message.contains("expression chain deeper"),
            "unexpected error: {}",
            err.message
        );
    }

    /// SEC-D1: combining parens + chains cannot multiply past `MAX_EXPR_CHAIN`.
    #[test]
    fn nested_parens_plus_chains_cannot_bypass_cap() {
        // 4 nested parens each adding (MAX_EXPR_CHAIN / 2) additions => depth ~2 * MAX_EXPR_CHAIN
        let chunk = (MAX_EXPR_CHAIN / 2) + 5;
        let mut expr = String::from("1");
        for _ in 0..4 {
            let mut next = format!("({})", expr);
            for _ in 0..chunk {
                next.push_str("+1");
            }
            expr = next;
        }
        let file: std::sync::Arc<str> = std::sync::Arc::from("nested_chain.matrix");
        let err = parse_expression(&expr, file).expect_err("nested chains over cap must fail");
        assert!(
            err.message.contains("expression chain deeper"),
            "unexpected error: {}",
            err.message
        );
    }

    /// SEC-D1: interpolated strings with thousands of holes build a `+` chain
    /// and must also be bounded by `MAX_EXPR_CHAIN`.
    #[test]
    fn interpolated_string_chain_is_bounded() {
        let mut src = String::from("\"");
        for _ in 0..(MAX_EXPR_CHAIN + 50) {
            src.push_str("{x}");
        }
        src.push('"');
        let file: std::sync::Arc<str> = std::sync::Arc::from("interp_chain.matrix");
        let err = parse_expression(&src, file).expect_err("interp chain over cap must fail");
        assert!(
            err.message.contains("expression chain deeper"),
            "unexpected error: {}",
            err.message
        );
    }

    /// SEC-D1: chains right at the cap (`MAX_EXPR_CHAIN`) — both binary `+`
    /// and postfix `.a` — must parse, type-check, lower, and compile in linear
    /// time without overflowing a 2 MB debug stack.
    #[test]
    fn max_allowed_chain_checks_on_2mb_stack() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let mut expr = String::with_capacity(MAX_EXPR_CHAIN * 2);
                for i in 0..MAX_EXPR_CHAIN {
                    if i > 0 {
                        expr.push('+');
                    }
                    expr.push('1');
                }
                let src = format!("fn main() {{ let x = {}; return x; }}", expr);
                let file: std::sync::Arc<str> = std::sync::Arc::from("chain_max.matrix");
                let prog = parse_file(&src, file).expect("MAX_EXPR_CHAIN + program must parse");
                crate::semantic::check(&prog, true)
                    .expect("MAX_EXPR_CHAIN + program must type-check");
                let lowered = crate::lower::lower(&prog);
                crate::vm::compile_program(&lowered, "chain_max.matrix", &[])
                    .expect("MAX_EXPR_CHAIN + program must compile");

                // Postfix `.a` chain right at the cap exercises recursive
                // non-binary AST walks across every compiler pass.
                let mut pexpr = String::from("t");
                for _ in 0..(MAX_EXPR_CHAIN - 1) {
                    pexpr.push_str(".a");
                }
                let psrc = format!("fn main() {{ let t = null; let x = {}; return x; }}", pexpr);
                let pfile: std::sync::Arc<str> = std::sync::Arc::from("postfix_max.matrix");
                let pprog =
                    parse_file(&psrc, pfile).expect("MAX_EXPR_CHAIN postfix program must parse");
                crate::semantic::check(&pprog, true)
                    .expect("MAX_EXPR_CHAIN postfix program must type-check");
                let plowered = crate::lower::lower(&pprog);
                crate::vm::compile_program(&plowered, "postfix_max.matrix", &[])
                    .expect("MAX_EXPR_CHAIN postfix program must compile");
            })
            .expect("spawn 2 MB test thread")
            .join()
            .expect("MAX_EXPR_CHAIN check/lower/compile must not overflow 2 MB stack");
    }

    /// Phase 4 / N-4: nested control-flow expressions (`fn`, `if`, `match`)
    /// must propagate their inner `expr_depth` upward so stacking closures +
    /// chains cannot exceed `MAX_EXPR_CHAIN`.
    #[test]
    fn n4_nested_closures_and_if_propagate_expr_depth() {
        // Closure body has 300-deep `+` chain, followed by 300 more `+ 1` outside
        // (left-associative): true AST height ~603 > MAX_EXPR_CHAIN (512) with
        // minimal nesting (self.depth << 64).
        let chain300 = (0..300).map(|_| "1").collect::<Vec<_>>().join("+");
        let tail300 = "+1".repeat(300);
        let src = format!(
            "fn main() {{ let x = (fn() {{ return {chain300}; }})(){tail300}; return x; }}"
        );
        let file: std::sync::Arc<str> = std::sync::Arc::from("n4_closures.matrix");
        let err = parse_file(&src, file).expect_err("deep closure+chain nesting must fail parse");
        assert!(
            err.message.contains("expression chain deeper than"),
            "expected N-4 depth cap error, got: {}",
            err.message
        );

        // Same check through value-position `if`: deep `then` branch is NOT masked
        // by a shallow `else` branch; max(cond, then, else) + 1 propagates out.
        let src_if = format!(
            "fn main() {{ let x = (if true {{ {chain300} }} else {{ 0 }}){tail300}; return x; }}"
        );
        let file_if: std::sync::Arc<str> = std::sync::Arc::from("n4_if.matrix");
        let err_if = parse_file(&src_if, file_if).expect_err("deep if+chain nesting must fail");
        assert!(
            err_if.message.contains("expression chain deeper than"),
            "expected N-4 depth cap error on if-expr, got: {}",
            err_if.message
        );
    }

    /// PARSE-1: parenthesized expressions count 1 nesting level per `(` instead of
    /// double-counting inside `parse_unary`, so 60 nested parens parse cleanly on a
    /// 2 MiB stack while 65 nested parens are cleanly rejected.
    #[test]
    fn parse1_paren_depth_counts_once_per_level() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let expr60 = format!("{}1{}", "(".repeat(60), ")".repeat(60));
                let src60 = format!("fn main() {{ let x = {expr60}; return x; }}");
                let f60: std::sync::Arc<str> = std::sync::Arc::from("paren60.matrix");
                parse_file(&src60, f60).expect("60 nested parens must parse cleanly");

                let expr65 = format!("{}1{}", "(".repeat(65), ")".repeat(65));
                let src65 = format!("fn main() {{ let x = {expr65}; return x; }}");
                let f65: std::sync::Arc<str> = std::sync::Arc::from("paren65.matrix");
                let err = parse_file(&src65, f65).expect_err("65 nested parens must fail");
                assert!(
                    err.message.contains("nesting deeper than 64 levels"),
                    "expected 64-level cap error, got: {}",
                    err.message
                );
            })
            .expect("spawn 2 MB test thread")
            .join()
            .expect("paren depth test must not overflow 2 MB stack");
    }

    #[test]
    fn par01_par03_speculative_generic_rollback_and_split_shr_keep_tokens_intact() {
        let file: std::sync::Arc<str> = std::sync::Arc::from("par01.matrix");
        // `>>` must stay a shift when `<` turns out to be a comparison. The old
        // rollback mutated the Shr token and inserted a synthetic Gt.
        let e =
            parse_expression("a < b >> c", file.clone()).expect("comparison + shift must parse");
        match e {
            Expr::Binary {
                op: BinOp::Lt, r, ..
            } => match *r {
                Expr::Call { callee, .. } => match *callee {
                    Expr::Ident(name, _) if name == "shr" => {}
                    other => panic!("expected `shr` call on the right, got {:?}", other),
                },
                other => panic!("expected `shr` call on the right, got {:?}", other),
            },
            other => panic!("expected `<` at the top, got {:?}", other),
        }
        // Generic call type args followed by shift still parse.
        parse_expression("f<int>(1) >> 2", file.clone()).expect("call + shift must parse");
        // Nested generics closing with `>>` parse and leave a following shift.
        parse_expression("g<A<B>>(1) >> 2", file.clone())
            .expect("nested generic call + shift must parse");
        let prog = parse_file(
            "fn main() { let x: Map<int, List<int>> = null; return x; }",
            file,
        )
        .expect("nested generic type annotation must parse");
        assert_eq!(prog.stmts.len(), 1);
    }

    #[test]
    fn par02_parser_emits_suppression_notice_at_diag_cap() {
        let mut src = String::new();
        for _ in 0..(MAX_PARSE_DIAGS + 15) {
            src.push_str("let = ;\n");
        }
        let toks = crate::lexer::Lexer::new(&src, std::sync::Arc::from("par02.matrix"))
            .tokenize()
            .expect("lex");
        let (_prog, diags) = parse_recovering(toks);
        assert_eq!(
            diags.len(),
            MAX_PARSE_DIAGS + 1,
            "expected {MAX_PARSE_DIAGS} errors plus one suppression notice, got {}",
            diags.len()
        );
        let last = &diags[diags.len() - 1].message;
        assert!(
            last.contains("further parser diagnostics suppressed"),
            "missing suppression notice: {last}"
        );
    }

    #[test]
    fn bug11_describe_never_leaks_debug_variant_names() {
        let probes = [
            ("let x = 1 => 2;", "'=>'", "FatArrow"),
            ("let x = ..;", "'..'", "DotDot"),
            ("let x = && 1;", "'&&'", "AmpAmp"),
            ("let x = ? 1;", "'?'", "Question"),
            ("let x = 1: int;", "':'", "Colon"),
            ("i++;", "'+'", "Plus"),
        ];
        for (src, expect_tok, forbidden) in probes {
            let file: std::sync::Arc<str> = std::sync::Arc::from("bug11.matrix");
            let err = parse_file(src, file).expect_err("probe must fail parse");
            assert!(
                err.message.contains(expect_tok) && !err.message.contains(forbidden),
                "probe {src:?}: expected {expect_tok} without {forbidden}, got: {}",
                err.message
            );
        }
    }

    #[test]
    fn p3_t1_t2_t3_parse_callable_tuple_and_strict_directive() {
        let src = r#"
@strict
public fn apply(f: fn(int, string) -> bool, pair: (int, string)) -> (bool, int) {
    let (n, s) = pair;
    return tuple(f(n, s), n);
}
"#;
        let prog = parse_file(src, std::sync::Arc::from("p3_types.matrix")).expect("must parse");
        assert!(prog.strict_types, "@strict directive must set strict_types");
        assert_eq!(prog.stmts.len(), 1);
    }
}
