//! `spid3r lsp` — a Language Server Protocol server over stdio.
//!
//! JSON-RPC 2.0 with `Content-Length` framing, implementing the subset an
//! editor needs to work on a dynamic scripting language:
//!
//! - `textDocument/publishDiagnostics` on open/change — the *same* lexer,
//!   parser, semantic checker and lint pass `spid3r check` uses, so the editor
//!   and the CLI can never disagree about a problem.
//! - `textDocument/hover`, `textDocument/definition` — symbol navigation from
//!   an index built out of the AST (top-level declarations plus each function
//!   body's locals), with doc comments recovered from the lexer's comment
//!   side-channel.
//! - `textDocument/documentSymbol` — the outline tree.
//! - `textDocument/completion` — file symbols and keywords.
//! - `textDocument/formatting` — the same formatter as `spid3r fmt`.
//!
//! Wire positions are `(line, character)` **character** offsets, 0-based,
//! which is what Spid3r's diagnostics already use. See `docs/LSP.md`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::sync::Arc;

use crate::ast::{self, Block, Expr, Program, Stmt};
use crate::diagnostics::{Diagnostic, Severity, Span};
use crate::lexer::token::{Token, TokenKind};
use crate::lexer::{Comment, Lexer};
use crate::parser;
use crate::semantic;
use crate::value::Value;

// ---------------------------------------------------------------- JSON layer

/// A JSON value.
///
/// The stdlib already owns a JSON reader and writer (`json_parse` /
/// `json_write`, both exercised by tests), so the LSP parses inbound messages
/// into that `Value` and converts once into this lock-free shape. Outbound
/// messages are built directly as `Json` and serialized here, which avoids
/// going through the runtime's `Arc<Mutex<..>>` collections at all.
#[derive(Clone, Debug)]
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(o) => o.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
    fn as_i(&self) -> Option<i64> {
        match self {
            Json::Int(i) => Some(*i),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn arr(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Arr(a) => Some(a),
            _ => None,
        }
    }
    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => out.push_str(&i.to_string()),
            Json::Str(s) => {
                out.push('"');
                for c in s.chars() {
                    match c {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\t' => out.push_str("\\t"),
                        '\r' => out.push_str("\\r"),
                        c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            Json::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Json::Obj(o) => {
                out.push('{');
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    Json::Str(k.clone()).write(out);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

/// Convert the runtime `Value` produced by [`crate::stdlib::json_parse_text`]
/// into the lock-free [`Json`] shape.
fn from_value(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::Int(*i),
        Value::Float(f) => Json::Int(*f as i64),
        Value::Str(s) => Json::Str(s.to_string()),
        Value::List(d) => {
            let guard = d.lock().unwrap();
            Json::Arr(guard.iter_values().map(|v| from_value(&v)).collect())
        }
        Value::Map(d) => {
            let guard = d.lock().unwrap();
            let mut obj = Vec::with_capacity(guard.len());
            for (k, val) in guard.iter_entries() {
                let key = match k {
                    crate::value::collections::MapKeyRef::Null => "null".to_string(),
                    crate::value::collections::MapKeyRef::Bool(b) => b.to_string(),
                    crate::value::collections::MapKeyRef::Int(i) => i.to_string(),
                    crate::value::collections::MapKeyRef::Str(s) => s.as_str().to_string(),
                };
                obj.push((key, from_value(val)));
            }
            Json::Obj(obj)
        }
        _ => Json::Null,
    }
}

// --------------------------------------------------- positions, spans, extents

/// A document position: 0-based `(line, character)`, matching Spid3r's
/// character-based diagnostic columns.
type Pos = (u32, u32);

/// A rectangular region `(start_line, start_char, end_line, end_char)`, 0-based.
/// Used for scope regions, where a name is visible.
type Extent = (u32, u32, u32, u32);

/// LSP measures `character` in UTF-16 code units; Spid3r spans count Unicode
/// scalar values. The two differ as soon as an astral character (emoji, rare
/// CJK) appears earlier on the line, so every position crossing the wire is
/// converted here. Without this a client (VS Code) applies hover/rename edits
/// a couple of units early and corrupts the user's file.
fn line_at(text: &str, line_no: u32) -> &str {
    text.split('\n').nth(line_no as usize).unwrap_or("")
}

/// Char column on `line` -> UTF-16 code-unit column.
fn char_to_utf16_col(line: &str, char_col: u32) -> u32 {
    line.chars()
        .take(char_col as usize)
        .map(|c| c.len_utf16() as u32)
        .sum()
}

/// UTF-16 code-unit column on `line` -> char column.
fn utf16_to_char_col(line: &str, utf16_col: u32) -> u32 {
    let mut units = 0u32;
    let mut chars = 0u32;
    for c in line.chars() {
        if units >= utf16_col {
            break;
        }
        units += c.len_utf16() as u32;
        chars += 1;
    }
    chars
}

fn cmp_pos(a: Pos, b: Pos) -> std::cmp::Ordering {
    a.0.cmp(&b.0).then(a.1.cmp(&b.1))
}

fn contains(e: Extent, p: Pos) -> bool {
    cmp_pos((e.0, e.1), p) != std::cmp::Ordering::Greater
        && cmp_pos(p, (e.2, e.3)) != std::cmp::Ordering::Greater
}

fn extent_size(e: Extent) -> u64 {
    let lines = e.2.saturating_sub(e.0);
    let chars = if lines == 0 {
        e.3.saturating_sub(e.1)
    } else {
        0
    };
    u64::from(lines) * 1_000_000 + u64::from(chars)
}

/// A Spid3r `Span` (1-based line/col, `len` in characters, single line) as an
/// LSP `Range`. Columns are converted from Spid3r's char counts to the UTF-16
/// code units the protocol specifies.
fn span_range(text: &str, s: &Span) -> Json {
    let line = s.line.saturating_sub(1);
    let col = s.col.saturating_sub(1);
    let line_text = line_at(text, line);
    let start = char_to_utf16_col(line_text, col);
    let end = char_to_utf16_col(line_text, col + s.len);
    Json::Obj(vec![
        (
            "start".into(),
            Json::Obj(vec![
                ("line".into(), Json::Int(i64::from(line))),
                ("character".into(), Json::Int(i64::from(start))),
            ]),
        ),
        (
            "end".into(),
            Json::Obj(vec![
                ("line".into(), Json::Int(i64::from(line))),
                ("character".into(), Json::Int(i64::from(end))),
            ]),
        ),
    ])
}

fn span_extent(s: &Span) -> Extent {
    let line = s.line.saturating_sub(1);
    let col = s.col.saturating_sub(1);
    (line, col, line, col + s.len)
}

/// The whole-document extent, for declarations that are visible everywhere.
fn whole_extent(text: &str) -> Extent {
    let lines: Vec<&str> = text.split('\n').collect();
    let last_line = lines.len().saturating_sub(1) as u32;
    let last_char = lines.last().map(|l| l.chars().count()).unwrap_or(0) as u32;
    (0, 0, last_line, last_char)
}

/// A full-document `Range`, for formatting edits.
fn full_range(text: &str) -> Json {
    let e = whole_extent(text);
    let last_line_text = line_at(text, e.2);
    let end_char = char_to_utf16_col(last_line_text, e.3);
    Json::Obj(vec![
        (
            "start".into(),
            Json::Obj(vec![
                ("line".into(), Json::Int(0)),
                ("character".into(), Json::Int(0)),
            ]),
        ),
        (
            "end".into(),
            Json::Obj(vec![
                ("line".into(), Json::Int(i64::from(e.2))),
                ("character".into(), Json::Int(i64::from(end_char))),
            ]),
        ),
    ])
}

/// Byte offset of a document position, for locating the token under the cursor.
fn byte_offset(text: &str, pos: Pos) -> usize {
    let mut off = 0usize;
    for (i, line) in text.split('\n').enumerate() {
        if i as u32 == pos.0 {
            let skip: usize = line
                .chars()
                .take(pos.1 as usize)
                .map(|c| c.len_utf8())
                .sum();
            return off + skip;
        }
        off += line.len() + 1; // + 1 for the '\n' that `split` removed
    }
    text.len()
}

// ------------------------------------------------------------- symbol index

/// What a declaration is, mapped onto LSP `SymbolKind` numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SymKind {
    Function,
    Method,
    Class,
    Interface,
    TypeAlias,
    Enum,
    Variant,
    Field,
    Let,
    Const,
    Parameter,
}

fn kind_num(k: SymKind) -> i64 {
    match k {
        SymKind::Function => 12,
        SymKind::Method => 6,
        SymKind::Class => 5,
        SymKind::Interface => 11,
        SymKind::TypeAlias => 26,
        SymKind::Enum => 10,
        SymKind::Variant => 22,
        SymKind::Field => 8,
        SymKind::Let => 13,
        SymKind::Const => 14,
        SymKind::Parameter => 13,
    }
}

fn kind_word(k: SymKind) -> &'static str {
    match k {
        SymKind::Function => "function",
        SymKind::Method => "method",
        SymKind::Class => "class",
        SymKind::Interface => "interface",
        SymKind::TypeAlias => "type",
        SymKind::Enum => "enum",
        SymKind::Variant => "variant",
        SymKind::Field => "field",
        SymKind::Let => "variable",
        SymKind::Const => "constant",
        SymKind::Parameter => "parameter",
    }
}

/// One name and where it is declared. `extent` is the region over which the
/// name resolves — a function's parameter is only visible in its body, a
/// top-level declaration everywhere in the file.
struct Decl {
    name: String,
    kind: SymKind,
    def_span: Span,
    extent: Extent,
    detail: String,
    doc: Option<String>,
}

use crate::doc::doc_above;

fn type_str(ty: &Option<ast::TypeExpr>) -> String {
    match ty {
        Some(t) => {
            let mut s = t.name.clone();
            if !t.args.is_empty() {
                s.push('<');
                let rendered: Vec<String> =
                    t.args.iter().map(|a| type_str(&Some(a.clone()))).collect();
                s.push_str(&rendered.join(", "));
                s.push('>');
            }
            s
        }
        None => String::new(),
    }
}

fn fn_signature(f: &ast::FnProto) -> String {
    let params: Vec<String> = f
        .params
        .iter()
        .map(|p| {
            let t = p.ty.as_deref().map(|t| t.name.clone()).unwrap_or_default();
            if t.is_empty() {
                p.name.clone()
            } else {
                format!("{}: {}", p.name, t)
            }
        })
        .collect();
    let ret = f
        .ret
        .as_ref()
        .map(|r| format!(" -> {}", r.name))
        .unwrap_or_default();
    format!(
        "{}({}){}",
        f.name.as_deref().unwrap_or("<anonymous>"),
        params.join(", "),
        ret
    )
}

/// Grow `[start, end]` to cover a span.
fn grow(start: &mut Pos, end: &mut Pos, sp: &Span) {
    let ss = (sp.line.saturating_sub(1), sp.col.saturating_sub(1));
    let ee = (sp.line.saturating_sub(1), sp.col.saturating_sub(1) + sp.len);
    if cmp_pos(ss, *start) == std::cmp::Ordering::Less {
        *start = ss;
    }
    if cmp_pos(ee, *end) == std::cmp::Ordering::Greater {
        *end = ee;
    }
}

/// The textual region a block covers: the union of its statements, nested ones
/// included. A declaration's *visibility* extent is the whole enclosing body,
/// so a local declared inside an `if` is still offered as a hover target in the
/// rest of the function — over-permissive in one direction, never silent in
/// the other.
fn block_extent(b: &Block) -> Extent {
    let mut start: Pos = (u32::MAX, u32::MAX);
    let mut end: Pos = (0, 0);
    for s in &b.stmts {
        grow(&mut start, &mut end, s.span());
        stmt_extent(s, &mut start, &mut end);
    }
    if start.0 == u32::MAX {
        span_extent(&b.span)
    } else {
        (start.0, start.1, end.0, end.1)
    }
}

fn stmt_extent(s: &Stmt, start: &mut Pos, end: &mut Pos) {
    match s {
        Stmt::If {
            cond,
            then,
            elifs,
            els,
            span,
        } => {
            grow(start, end, span);
            expr_extent(cond, start, end);
            grow(start, end, &then.span);
            for (c, b) in elifs {
                expr_extent(c, start, end);
                grow(start, end, &b.span);
            }
            if let Some(b) = els {
                grow(start, end, &b.span);
            }
        }
        Stmt::While {
            cond, body, span, ..
        } => {
            grow(start, end, span);
            expr_extent(cond, start, end);
            grow(start, end, &body.span);
        }
        Stmt::ForIn {
            iter, body, span, ..
        } => {
            grow(start, end, span);
            expr_extent(iter, start, end);
            grow(start, end, &body.span);
        }
        Stmt::ForC {
            cond,
            post,
            body,
            span,
            ..
        } => {
            grow(start, end, span);
            expr_extent(cond, start, end);
            expr_extent(post, start, end);
            grow(start, end, &body.span);
        }
        Stmt::Block(b) => grow(start, end, &b.span),
        Stmt::Try {
            body,
            catch,
            finally,
            span,
        } => {
            grow(start, end, span);
            grow(start, end, &body.span);
            if let Some(c) = catch {
                grow(start, end, &c.span);
            }
            if let Some(b) = finally {
                grow(start, end, &b.span);
            }
        }
        Stmt::Spawn { callable, span } => {
            grow(start, end, span);
            expr_extent(callable, start, end);
        }
        Stmt::Throw { value, span } => {
            grow(start, end, span);
            expr_extent(value, start, end);
        }
        Stmt::Expr(e) => expr_extent(e, start, end),
        // `Return`'s own span stops at the keyword, so the value has to be
        // grown separately or the body's extent ends at `return`.
        Stmt::Return { value: Some(v), .. } => expr_extent(v, start, end),
        _ => {}
    }
}

/// Grow over an expression.
///
/// Every `Expr` span covers its entire source text (arguments, operands,
/// branches included), so growing over it is enough — there is no need to walk
/// into the children to keep a region complete. A nested `fn` literal is a
/// scope of its own and is registered separately in [`collect_locals_stmt`].
fn expr_extent(e: &Expr, start: &mut Pos, end: &mut Pos) {
    grow(start, end, e.span());
}

/// Collect the locals of a statement (and the blocks it nests) into `decls`,
/// each visible over `extent`.
fn collect_locals_stmt(s: &Stmt, extent: Extent, decls: &mut Vec<Decl>) {
    let add = |name: &str, kind: SymKind, span: &Span, ty: String, decls: &mut Vec<Decl>| {
        decls.push(Decl {
            name: name.to_string(),
            kind,
            def_span: span.clone(),
            extent,
            detail: ty,
            doc: None,
        });
    };
    match s {
        Stmt::Let { name, ty, span, .. } => add(
            name,
            SymKind::Let,
            span,
            type_str(&ty.as_deref().cloned()),
            decls,
        ),
        Stmt::Const { name, ty, span, .. } => add(
            name,
            SymKind::Const,
            span,
            type_str(&ty.as_deref().cloned()),
            decls,
        ),
        Stmt::LetTuple { names, span, .. } => {
            for n in names {
                add(n, SymKind::Let, span, String::new(), decls);
            }
        }
        Stmt::ForIn {
            var,
            var2,
            span,
            body,
            ..
        } => {
            add(var, SymKind::Let, span, String::new(), decls);
            if let Some(v) = var2 {
                add(v, SymKind::Let, span, String::new(), decls);
            }
            // Narrow to the loop body: a loop variable is not visible outside
            // it, and a same-named binding inside must shadow (rename needs
            // that distinction).
            let be = block_extent(body);
            for s in &body.stmts {
                collect_locals_stmt(s, be, decls);
            }
        }
        Stmt::ForC { init, body, .. } => {
            collect_locals_stmt(init, extent, decls);
            let be = block_extent(body);
            for s in &body.stmts {
                collect_locals_stmt(s, be, decls);
            }
        }
        Stmt::If {
            then, elifs, els, ..
        } => {
            for b in [then.as_ref()]
                .into_iter()
                .chain(elifs.iter().map(|(_, b)| b))
            {
                let be = block_extent(b);
                for s in &b.stmts {
                    collect_locals_stmt(s, be, decls);
                }
            }
            if let Some(b) = els {
                let be = block_extent(b);
                for s in &b.stmts {
                    collect_locals_stmt(s, be, decls);
                }
            }
        }
        Stmt::While { body, .. } => {
            let be = block_extent(body);
            for s in &body.stmts {
                collect_locals_stmt(s, be, decls);
            }
        }
        Stmt::Block(body) => {
            let be = block_extent(body);
            for s in &body.stmts {
                collect_locals_stmt(s, be, decls);
            }
        }
        Stmt::Try {
            body,
            catch,
            finally,
            ..
        } => {
            let be = block_extent(body);
            for s in &body.stmts {
                collect_locals_stmt(s, be, decls);
            }
            if let Some(c) = catch {
                let ce = block_extent(&c.body);
                for s in &c.body.stmts {
                    collect_locals_stmt(s, ce, decls);
                }
            }
            if let Some(b) = finally {
                let fe = block_extent(b);
                for s in &b.stmts {
                    collect_locals_stmt(s, fe, decls);
                }
            }
        }
        _ => {}
    }
}

fn collect_locals(b: &Block, extent: Extent, decls: &mut Vec<Decl>) {
    for s in &b.stmts {
        collect_locals_stmt(s, extent, decls);
    }
}

/// Build the flat declaration index used for hover, definition and completion.
///
/// Top-level declarations resolve over the whole file; a function's parameters
/// and locals resolve over its body, so an inner `let x` shadows an outer one
/// by being the smallest extent that contains the cursor.
fn build_index(program: &Program, comments: &[Comment], file_extent: Extent) -> Vec<Decl> {
    let mut decls: Vec<Decl> = Vec::new();
    for s in &program.stmts {
        match s {
            Stmt::Fn(f) => {
                let be = block_extent(&f.body);
                if let Some(name) = &f.name {
                    decls.push(Decl {
                        name: name.clone(),
                        kind: SymKind::Function,
                        def_span: f.span.clone(),
                        extent: file_extent,
                        detail: fn_signature(f),
                        doc: doc_above(&f.span, comments),
                    });
                }
                for p in &f.params {
                    decls.push(Decl {
                        name: p.name.clone(),
                        kind: SymKind::Parameter,
                        def_span: p.span.clone(),
                        extent: be,
                        detail: p.ty.as_deref().map(|t| t.name.clone()).unwrap_or_default(),
                        doc: None,
                    });
                }
                collect_locals(&f.body, be, &mut decls);
            }
            Stmt::Class(c) => {
                decls.push(Decl {
                    name: c.name.clone(),
                    kind: SymKind::Class,
                    def_span: c.span.clone(),
                    extent: file_extent,
                    detail: String::new(),
                    doc: doc_above(&c.span, comments),
                });
                for m in &c.methods {
                    let be = block_extent(&m.body);
                    if let Some(name) = &m.name {
                        decls.push(Decl {
                            name: name.clone(),
                            kind: SymKind::Method,
                            def_span: m.span.clone(),
                            extent: file_extent,
                            detail: fn_signature(m),
                            doc: doc_above(&m.span, comments),
                        });
                    }
                    for p in &m.params {
                        decls.push(Decl {
                            name: p.name.clone(),
                            kind: SymKind::Parameter,
                            def_span: p.span.clone(),
                            extent: be,
                            detail: p.ty.as_deref().map(|t| t.name.clone()).unwrap_or_default(),
                            doc: None,
                        });
                    }
                    collect_locals(&m.body, be, &mut decls);
                }
            }
            Stmt::Interface(i) => {
                decls.push(Decl {
                    name: i.name.clone(),
                    kind: SymKind::Interface,
                    def_span: i.span.clone(),
                    extent: file_extent,
                    detail: String::new(),
                    doc: doc_above(&i.span, comments),
                });
            }
            Stmt::TypeAlias(ta) => {
                let tparams = if ta.type_params.is_empty() {
                    String::new()
                } else {
                    format!("<{}>", ta.type_params.join(", "))
                };
                decls.push(Decl {
                    name: ta.name.clone(),
                    kind: SymKind::TypeAlias,
                    def_span: ta.span.clone(),
                    extent: file_extent,
                    detail: format!(
                        "{}{} = {}",
                        ta.name,
                        tparams,
                        type_str(&Some(ta.target.clone()))
                    ),
                    doc: doc_above(&ta.span, comments),
                });
            }
            Stmt::Enum(e) => {
                decls.push(Decl {
                    name: e.name.clone(),
                    kind: SymKind::Enum,
                    def_span: e.span.clone(),
                    extent: file_extent,
                    detail: String::new(),
                    doc: doc_above(&e.span, comments),
                });
                for v in &e.variants {
                    decls.push(Decl {
                        name: v.name.clone(),
                        kind: SymKind::Variant,
                        def_span: v.span.clone(),
                        extent: file_extent,
                        detail: v.fields.join(", "),
                        doc: None,
                    });
                }
            }
            Stmt::Let { name, ty, span, .. } => decls.push(Decl {
                name: name.clone(),
                kind: SymKind::Let,
                def_span: span.clone(),
                extent: file_extent,
                detail: type_str(&ty.as_deref().cloned()),
                doc: None,
            }),
            Stmt::Const { name, ty, span, .. } => decls.push(Decl {
                name: name.clone(),
                kind: SymKind::Const,
                def_span: span.clone(),
                extent: file_extent,
                detail: type_str(&ty.as_deref().cloned()),
                doc: None,
            }),
            Stmt::LetTuple { names, span, .. } => {
                for n in names {
                    decls.push(Decl {
                        name: n.clone(),
                        kind: SymKind::Let,
                        def_span: span.clone(),
                        extent: file_extent,
                        detail: String::new(),
                        doc: None,
                    });
                }
            }
            _ => {}
        }
    }
    decls
}

// ---------------------------------------------------------------- documents

/// Everything the feature handlers need about one open file, computed once per
/// edit so hover/definition/symbols/completion never re-parse.
struct Doc {
    content_hash: u64,
    text: String,
    program: Program,
    diags: Vec<Diagnostic>,
    decls: Vec<Decl>,
    tokens: Vec<Token>,
    ranges: Vec<(usize, usize)>,
    /// Kept for semantic tokens: comments have no token, so the only way to
    /// colour them is the lexer's side-channel.
    comments: Vec<Comment>,
}

/// Compact exported symbol signature retained per workspace file (`P6-2`)
/// without keeping full ASTs, token streams, or comment vectors in memory.
#[derive(Clone, Debug)]
struct ExportSig {
    name: String,
    kind: SymKind,
    detail: String,
    range: Json,
}

/// Content-hashed incremental multi-file workspace symbol & export cache (`P6-2`).
#[derive(Default)]
struct WorkspaceIndex {
    exports_by_uri: HashMap<String, (u64, Vec<ExportSig>)>,
}

impl WorkspaceIndex {
    fn extract_exports(text: &str, decls: &[Decl], file_extent: Extent) -> Vec<ExportSig> {
        let mut sigs = Vec::new();
        for d in decls {
            if d.extent == file_extent && !matches!(d.kind, SymKind::Parameter) {
                sigs.push(ExportSig {
                    name: d.name.clone(),
                    kind: d.kind,
                    detail: d.detail.clone(),
                    range: span_range(text, &d.def_span),
                });
            }
        }
        sigs
    }

    fn index_doc(&mut self, uri: &str, doc: &Doc) {
        if self
            .exports_by_uri
            .get(uri)
            .is_some_and(|(h, _)| *h == doc.content_hash)
        {
            return;
        }
        let file_extent = whole_extent(&doc.text);
        let sigs = Self::extract_exports(&doc.text, &doc.decls, file_extent);
        self.exports_by_uri
            .insert(uri.to_string(), (doc.content_hash, sigs));
    }

    /// Parse & extract top-level export signatures for a workspace file and
    /// immediately drop its `Program`, `tokens`, `ranges`, and `comments`.
    /// Returns `true` when the index entry was rebuilt, `false` on content-hash hit.
    fn index_file_light(&mut self, uri: &str, text: &str) -> bool {
        let hash = crate::value::collections::fx_hash_str(text);
        if self
            .exports_by_uri
            .get(uri)
            .is_some_and(|(h, _)| *h == hash)
        {
            return false;
        }
        let sigs = match Lexer::new(text, Arc::from(uri)).tokenize_with_comments() {
            Err(_) => Vec::new(),
            Ok(lexed) => {
                let (p, _) = parser::parse_recovering(lexed.tokens);
                let file_extent = whole_extent(text);
                let decls = build_index(&p, &lexed.comments, file_extent);
                Self::extract_exports(text, &decls, file_extent)
            }
        };
        self.exports_by_uri.insert(uri.to_string(), (hash, sigs));
        true
    }

    fn index_workspace_root(&mut self, root: &std::path::Path) {
        const MAX_FILES: usize = 2000;
        const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
        let mut stack = vec![root.to_path_buf()];
        let mut indexed = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut paths: Vec<std::path::PathBuf> = rd.flatten().map(|e| e.path()).collect();
            paths.sort();
            for p in paths {
                if indexed >= MAX_FILES {
                    return;
                }
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if p.is_dir() {
                    if name.starts_with('.') || matches!(name, "target" | "node_modules") {
                        continue;
                    }
                    stack.push(p);
                } else if matches!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("matrix" | "mt")
                ) {
                    if let Ok(meta) = p.metadata() {
                        if meta.len() > MAX_FILE_BYTES {
                            continue;
                        }
                    }
                    if let Ok(text) = std::fs::read_to_string(&p) {
                        let uri = path_to_file_uri(&p);
                        self.index_file_light(&uri, &text);
                        indexed += 1;
                    }
                }
            }
        }
    }

    fn workspace_symbols(&self, query: &str) -> Json {
        const MAX_RESULTS: usize = 500;
        let q = query.to_ascii_lowercase();
        let mut uris: Vec<&String> = self.exports_by_uri.keys().collect();
        uris.sort();
        let mut out = Vec::new();
        for uri in uris {
            let Some((_, sigs)) = self.exports_by_uri.get(uri) else {
                continue;
            };
            for sig in sigs {
                if !q.is_empty() && !sig.name.to_ascii_lowercase().contains(&q) {
                    continue;
                }
                out.push(Json::Obj(vec![
                    ("name".into(), Json::Str(sig.name.clone())),
                    ("kind".into(), Json::Int(kind_num(sig.kind))),
                    (
                        "location".into(),
                        Json::Obj(vec![
                            ("uri".into(), Json::Str(uri.clone())),
                            ("range".into(), sig.range.clone()),
                        ]),
                    ),
                ]));
                if out.len() >= MAX_RESULTS {
                    return Json::Arr(out);
                }
            }
        }
        Json::Arr(out)
    }
}

fn path_to_file_uri(p: &std::path::Path) -> String {
    let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut s = abs.to_string_lossy().replace('\\', "/");
    if let Some(stripped) = s.strip_prefix("//?/") {
        s = stripped.to_string();
    }
    if s.starts_with('/') {
        format!("file://{}", s)
    } else {
        format!("file:///{}", s)
    }
}

fn file_uri_to_path(raw: &str) -> Option<std::path::PathBuf> {
    let rest = raw.strip_prefix("file://").unwrap_or(raw);
    #[cfg(windows)]
    let cleaned = rest.strip_prefix('/').unwrap_or(rest);
    #[cfg(not(windows))]
    let cleaned = rest;
    if cleaned.is_empty() {
        return None;
    }
    let decoded = cleaned
        .replace("%20", " ")
        .replace("%3A", ":")
        .replace("%3a", ":");
    let p = std::path::PathBuf::from(decoded);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

fn analyze(text: &str) -> Doc {
    let content_hash = crate::value::collections::fx_hash_str(text);
    let mut comments: Vec<Comment> = Vec::new();
    let mut tokens: Vec<Token> = Vec::new();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let program: Program;
    let diags: Vec<Diagnostic>;
    let file = Arc::from("<lsp>");
    match Lexer::new(text, file).tokenize_with_comments() {
        Err(d) => {
            program = Program {
                stmts: vec![],
                strict_types: false,
            };
            diags = vec![d];
        }
        Ok(lexed) => {
            comments = lexed.comments.clone();
            tokens = lexed.tokens.clone();
            ranges = lexed.ranges.clone();
            let (p, parse_diags) = parser::parse_recovering(lexed.tokens);
            if !parse_diags.is_empty() {
                program = p;
                diags = parse_diags;
            } else {
                let has_main = p.stmts.iter().any(|s| match s {
                    Stmt::Fn(f) => f.name.as_deref() == Some("main"),
                    _ => false,
                });
                // Errors and warnings, matching `spid3r check` (LB-24): report
                // all collected semantic errors so the editor shows every issue
                // in one pass.
                diags = match semantic::check_file_collect(&p, has_main, "<lsp>") {
                    Ok(warnings) => warnings,
                    Err(errors) => errors,
                };
                program = p;
            }
        }
    }
    let file_extent = whole_extent(text);
    let decls = build_index(&program, &comments, file_extent);
    Doc {
        content_hash,
        comments,
        text: text.to_string(),
        program,
        diags,
        decls,
        tokens,
        ranges,
    }
}

/// The identifier token under `pos`, as `(name, span)`.
fn ident_at(doc: &Doc, pos: Pos) -> Option<(String, Span)> {
    let off = byte_offset(&doc.text, pos);
    for (tok, (s, e)) in doc.tokens.iter().zip(doc.ranges.iter()) {
        if off < *s {
            break;
        }
        // A cursor parked just past the last character of a word is the
        // common "hover the end" case, so the end is inclusive.
        if off <= *e {
            if let TokenKind::Ident(name) = &tok.kind {
                return Some((name.clone(), tok.span.clone()));
            }
        }
    }
    None
}

/// The declaration a name resolves to at `pos`: the innermost extent that
/// contains the position, which is what makes a local shadow a global.
fn resolve<'a>(doc: &'a Doc, name: &str, pos: Pos) -> Option<&'a Decl> {
    let mut best: Option<&Decl> = None;
    let mut best_size = u64::MAX;
    for d in &doc.decls {
        if d.name == name && contains(d.extent, pos) {
            let size = extent_size(d.extent);
            if size < best_size {
                best = Some(d);
                best_size = size;
            }
        }
    }
    best
}

// ------------------------------------------------------------------ handlers

fn uri_of(params: &Json) -> String {
    params
        .get("textDocument")
        .and_then(|t| t.get("uri"))
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_string()
}

/// The cursor position from a request, converted from the protocol's UTF-16
/// columns to Spid3r's char columns (the inverse of `span_range`).
fn position_of(params: &Json, text: &str) -> Pos {
    params
        .get("position")
        .map(|p| {
            let line = p.get("line").and_then(|l| l.as_i()).unwrap_or(0);
            let ch = p.get("character").and_then(|c| c.as_i()).unwrap_or(0);
            let line = line.max(0) as u32;
            let ch = ch.max(0) as u32;
            (line, utf16_to_char_col(line_at(text, line), ch))
        })
        .unwrap_or((0, 0))
}

fn hover_result(docs: &HashMap<String, Doc>, params: &Json) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Null,
    };
    let pos = position_of(params, &doc.text);
    let (name, span) = match ident_at(doc, pos) {
        Some(x) => x,
        None => return Json::Null,
    };
    let decl = match resolve(doc, &name, pos) {
        Some(d) => d,
        None => return Json::Null,
    };
    // `detail` already carries a full signature for callables — it starts with
    // the declaration's own name — so the kind word is all that is missing. For
    // bindings it is only the type, so the name has to be added here, or an
    // untyped binding renders as a bare keyword ("parameter " and nothing else).
    let head = if decl.detail.starts_with(name.as_str()) {
        format!("{} {}", kind_word(decl.kind), decl.detail)
    } else if decl.detail.is_empty() {
        format!("{} {}", kind_word(decl.kind), name)
    } else {
        format!("{} {}: {}", kind_word(decl.kind), name, decl.detail)
    };
    let mut value = format!("```spid3r\n{}\n```", head);
    if let Some(d) = &decl.doc {
        value.push_str("\n\n");
        value.push_str(d);
    }
    Json::Obj(vec![
        (
            "contents".into(),
            Json::Obj(vec![
                ("kind".into(), Json::Str("markdown".into())),
                ("value".into(), Json::Str(value)),
            ]),
        ),
        ("range".into(), span_range(&doc.text, &span)),
    ])
}

fn resolve_import_target_uri(
    cur_uri: &str,
    import_path: &str,
    docs: &HashMap<String, Doc>,
    workspace: &WorkspaceIndex,
) -> Option<String> {
    let base_dir = file_uri_to_path(cur_uri)
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| {
            // Handle synthetic URIs such as file:///dir/main.matrix in tests
            let s = cur_uri.strip_prefix("file://").unwrap_or(cur_uri);
            std::path::Path::new(s).parent().map(|d| d.to_path_buf())
        });
    let mut candidates = Vec::new();
    if let Some(dir) = base_dir {
        candidates.push(dir.join(format!("{import_path}.matrix")));
        candidates.push(dir.join(format!("{import_path}.mt")));
        candidates.push(dir.join(import_path));
    }
    for cand in candidates {
        let u = path_to_file_uri(&cand);
        if docs.contains_key(&u) || workspace.exports_by_uri.contains_key(&u) {
            return Some(u);
        }
    }
    // Fallback: match stem in open docs or indexed workspace exports.
    let target_stem = std::path::Path::new(import_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(import_path);
    for key in docs.keys().chain(workspace.exports_by_uri.keys()) {
        if key == cur_uri {
            continue;
        }
        let stem = std::path::Path::new(key.strip_prefix("file://").unwrap_or(key))
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if stem == target_stem {
            return Some(key.clone());
        }
    }
    None
}

fn find_imported_symbol_origin(
    cur_uri: &str,
    doc: &Doc,
    name: &str,
    docs: &HashMap<String, Doc>,
    workspace: &WorkspaceIndex,
) -> Option<(String, String, Json)> {
    for stmt in &doc.program.stmts {
        if let ast::Stmt::Import { path, alias, .. } = stmt {
            let exported_name = match alias.as_deref() {
                None => name.to_string(),
                Some(a) => {
                    if let Some(sel) = crate::modules::parse_import_selections(a) {
                        match sel.into_iter().find(|(_, loc)| loc == name) {
                            Some((exp, _)) => exp,
                            None => continue,
                        }
                    } else {
                        continue;
                    }
                }
            };
            if let Some(target_uri) = resolve_import_target_uri(cur_uri, path, docs, workspace) {
                if let Some((_, sigs)) = workspace.exports_by_uri.get(&target_uri) {
                    if let Some(sig) = sigs.iter().find(|s| s.name == exported_name) {
                        return Some((target_uri, exported_name, sig.range.clone()));
                    }
                }
                if let Some(tdoc) = docs.get(&target_uri) {
                    let ext = whole_extent(&tdoc.text);
                    if let Some(d) = tdoc
                        .decls
                        .iter()
                        .find(|d| d.extent == ext && d.name == exported_name)
                    {
                        return Some((
                            target_uri,
                            exported_name,
                            span_range(&tdoc.text, &d.def_span),
                        ));
                    }
                }
            }
        }
    }
    // Fallback: unique top-level export in workspace.
    let mut matches = Vec::new();
    for (u, (_, sigs)) in &workspace.exports_by_uri {
        if u == cur_uri {
            continue;
        }
        if let Some(sig) = sigs.iter().find(|s| s.name == name) {
            matches.push((u.clone(), name.to_string(), sig.range.clone()));
        }
    }
    if matches.len() == 1 {
        return matches.into_iter().next();
    }
    None
}

fn rel_module_name_for_import(cur_uri: &str, target_uri: &str) -> String {
    let cur_p = file_uri_to_path(cur_uri);
    let tgt_p = file_uri_to_path(target_uri);
    if let (Some(cp), Some(tp)) = (cur_p, tgt_p) {
        if let Some(dir) = cp.parent() {
            if let Ok(rel) = tp.strip_prefix(dir) {
                let s = rel.to_string_lossy().replace('\\', "/");
                if let Some(st) = s.strip_suffix(".matrix").or_else(|| s.strip_suffix(".mt")) {
                    return st.to_string();
                }
                return s;
            }
        }
    }
    let clean = target_uri.strip_prefix("file://").unwrap_or(target_uri);
    std::path::Path::new(clean)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(clean)
        .to_string()
}

type CrossModuleSymHit = (String, String, Span, bool);
type CrossModuleRefSet = (String, String, Vec<CrossModuleSymHit>);

fn cross_module_locations_and_edits(
    cur_uri: &str,
    cur_doc: &Doc,
    name: &str,
    pos: Pos,
    docs: &HashMap<String, Doc>,
    workspace: &WorkspaceIndex,
) -> Option<CrossModuleRefSet> {
    // Returns (origin_uri, exported_name, vec![(uri, doc_text, span, is_decl)])
    let file_ext = whole_extent(&cur_doc.text);
    let local_decl = resolve(cur_doc, name, pos);
    let (origin_uri, origin_name, is_top_or_import) = match local_decl {
        Some(d) if d.extent == file_ext => (cur_uri.to_string(), name.to_string(), true),
        Some(_) => (cur_uri.to_string(), name.to_string(), false),
        None => match find_imported_symbol_origin(cur_uri, cur_doc, name, docs, workspace) {
            Some((u, exp, _)) => (u, exp, true),
            None => return None,
        },
    };

    if !is_top_or_import {
        let decl = local_decl?;
        let occ = occurrences_of(cur_doc, decl, name)
            .into_iter()
            .map(|(sp, is_d)| (cur_uri.to_string(), cur_doc.text.clone(), sp, is_d))
            .collect();
        return Some((origin_uri, origin_name, occ));
    }

    let mut out = Vec::new();
    let mut candidate_uris: Vec<String> = docs.keys().cloned().collect();
    for u in workspace.exports_by_uri.keys() {
        if !candidate_uris.contains(u) {
            candidate_uris.push(u.clone());
        }
    }
    candidate_uris.sort();

    for u in candidate_uris {
        let owned_doc;
        let dref: &Doc = if let Some(d) = docs.get(&u) {
            d
        } else if let Some(p) = file_uri_to_path(&u) {
            let Ok(text) = std::fs::read_to_string(&p) else {
                continue;
            };
            owned_doc = analyze(&text);
            &owned_doc
        } else {
            continue;
        };

        let is_origin = u == origin_uri;
        let imports_origin = dref.program.stmts.iter().any(|st| {
            if let ast::Stmt::Import { path, alias, .. } = st {
                if resolve_import_target_uri(&u, path, docs, workspace).as_deref()
                    != Some(origin_uri.as_str())
                {
                    return false;
                }
                match alias.as_deref() {
                    None => true,
                    Some(a) => crate::modules::parse_import_selections(a)
                        .is_some_and(|sel| sel.iter().any(|(exp, _)| exp == &origin_name)),
                }
            } else {
                false
            }
        });
        if !is_origin && !imports_origin {
            continue;
        }
        let d_ext = whole_extent(&dref.text);
        if is_origin {
            if let Some(target_decl) = dref
                .decls
                .iter()
                .find(|d| d.extent == d_ext && d.name == origin_name)
            {
                for (sp, is_d) in occurrences_of(dref, target_decl, &origin_name) {
                    out.push((u.clone(), dref.text.clone(), sp, is_d));
                }
                continue;
            }
        }
        // In importing files, collect every identifier token matching `origin_name`
        // that does not resolve to an inner local variable shadowing it.
        for (tok, (s, _e)) in dref.tokens.iter().zip(dref.ranges.iter()) {
            if let TokenKind::Ident(n) = &tok.kind {
                if n != &origin_name {
                    continue;
                }
                let p = pos_at_byte(&dref.text, *s);
                let shadowed = resolve(dref, &origin_name, p).is_some_and(|dd| dd.extent != d_ext);
                if !shadowed {
                    out.push((u.clone(), dref.text.clone(), tok.span.clone(), false));
                }
            }
        }
    }
    Some((origin_uri, origin_name, out))
}

fn definition_result(
    docs: &HashMap<String, Doc>,
    workspace: &WorkspaceIndex,
    params: &Json,
) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Null,
    };
    let pos = position_of(params, &doc.text);
    let (name, _) = match ident_at(doc, pos) {
        Some(x) => x,
        None => return Json::Null,
    };
    if let Some(decl) = resolve(doc, &name, pos) {
        return Json::Arr(vec![Json::Obj(vec![
            ("uri".into(), Json::Str(uri)),
            ("range".into(), span_range(&doc.text, &decl.def_span)),
        ])]);
    }
    if let Some((target_uri, _exp, range)) =
        find_imported_symbol_origin(&uri, doc, &name, docs, workspace)
    {
        return Json::Arr(vec![Json::Obj(vec![
            ("uri".into(), Json::Str(target_uri)),
            ("range".into(), range),
        ])]);
    }
    Json::Null
}

/// The character position for a byte offset — the inverse of `byte_offset`.
/// Document-scale inputs (editor files), so the single pass is fine.
fn pos_at_byte(text: &str, off: usize) -> Pos {
    let mut line = 0u32;
    let mut col = 0u32;
    for (i, c) in text.char_indices() {
        if i >= off {
            break;
        }
        if c == '\n' {
            line += 1;
            col = 0;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Every occurrence of `name` in the document that resolves to `target`,
/// flagged with whether it is the declaration's own name token. Resolution
/// goes through the same `resolve` the hover/definition handlers use, so
/// shadowing is honored: a same-named local inside a tighter extent that
/// resolves elsewhere is NOT a reference. File-scoped by design (see LSP.md).
///
/// The declaration's name token is the FIRST same-named identifier at or after
/// the declaration's start: for `fn helper(a) { … }` that is `helper` (params
/// and body follow it), for `let v = expr` the binding name precedes the
/// initializer — so the rule survives recursion and self-referencing
/// initializers alike.
fn occurrences_of(doc: &Doc, target: &Decl, name: &str) -> Vec<(Span, bool)> {
    let decl_start = byte_offset(
        &doc.text,
        (
            target.def_span.line.saturating_sub(1),
            target.def_span.col.saturating_sub(1),
        ),
    );
    let mut out = Vec::new();
    let mut decl_seen = false;
    for (tok, (s, _e)) in doc.tokens.iter().zip(doc.ranges.iter()) {
        if let TokenKind::Ident(n) = &tok.kind {
            if n != name || *s < decl_start {
                continue;
            }
            let pos = pos_at_byte(&doc.text, *s);
            if let Some(d) = resolve(doc, name, pos) {
                if d.def_span.line == target.def_span.line && d.def_span.col == target.def_span.col
                {
                    let is_decl = !decl_seen;
                    decl_seen = true;
                    out.push((tok.span.clone(), is_decl));
                }
            }
        }
    }
    out
}

fn references_result(
    docs: &HashMap<String, Doc>,
    workspace: &WorkspaceIndex,
    params: &Json,
) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Null,
    };
    let pos = position_of(params, &doc.text);
    let (name, _) = match ident_at(doc, pos) {
        Some(x) => x,
        None => return Json::Null,
    };
    let include_decl = params
        .get("context")
        .and_then(|c| c.get("includeDeclaration"))
        .and_then(|b| b.as_bool())
        .unwrap_or(true);
    let Some((_, _, all_occ)) =
        cross_module_locations_and_edits(&uri, doc, &name, pos, docs, workspace)
    else {
        return Json::Null;
    };
    let mut locs = Vec::new();
    for (u, text, span, is_decl) in all_occ {
        if is_decl && !include_decl {
            continue;
        }
        locs.push(Json::Obj(vec![
            ("uri".into(), Json::Str(u)),
            ("range".into(), span_range(&text, &span)),
        ]));
    }
    Json::Arr(locs)
}

fn prepare_rename_result(
    docs: &HashMap<String, Doc>,
    workspace: &WorkspaceIndex,
    params: &Json,
) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Null,
    };
    let pos = position_of(params, &doc.text);
    let (name, span) = match ident_at(doc, pos) {
        Some(x) => x,
        None => return Json::Null,
    };
    if resolve(doc, &name, pos).is_none()
        && find_imported_symbol_origin(&uri, doc, &name, docs, workspace).is_none()
    {
        return Json::Null;
    }
    Json::Obj(vec![
        ("range".into(), span_range(&doc.text, &span)),
        ("placeholder".into(), Json::Str(name)),
    ])
}

/// Format one function parameter for signature help labels.
fn format_param_label(p: &ast::Param) -> String {
    match p.ty.as_deref() {
        Some(t) => format!("{}: {}", p.name, type_str(&Some(t.clone()))),
        None => p.name.clone(),
    }
}

/// Find the enclosing unclosed function/method/constructor call around `pos`
/// and return `(callee_name, is_method_call, is_new_call, active_param_index)`.
fn enclosing_call_context(doc: &Doc, pos: Pos) -> Option<(String, bool, bool, usize)> {
    let off = byte_offset(&doc.text, pos);
    // Find the last token whose start byte is <= cursor offset.
    let mut end_idx = 0usize;
    for (i, (s, _e)) in doc.ranges.iter().enumerate() {
        if *s < off {
            end_idx = i + 1;
        } else {
            break;
        }
    }
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut commas: usize = 0;
    let mut open_lparen_idx: Option<usize> = None;

    for i in (0..end_idx).rev() {
        match &doc.tokens[i].kind {
            TokenKind::RParen => paren_depth += 1,
            TokenKind::LParen => {
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 {
                    open_lparen_idx = Some(i);
                    break;
                }
                paren_depth -= 1;
            }
            TokenKind::RBracket => bracket_depth += 1,
            TokenKind::LBracket => bracket_depth = (bracket_depth - 1).max(0),
            TokenKind::RBrace => brace_depth += 1,
            TokenKind::LBrace => brace_depth = (brace_depth - 1).max(0),
            TokenKind::Comma if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                commas += 1;
            }
            _ => {}
        }
    }
    let lparen_idx = open_lparen_idx?;
    if lparen_idx == 0 {
        return None;
    }
    let callee_idx = lparen_idx - 1;
    let name = match &doc.tokens[callee_idx].kind {
        TokenKind::Ident(s) => s.clone(),
        _ => return None,
    };
    let is_method = callee_idx > 0 && matches!(doc.tokens[callee_idx - 1].kind, TokenKind::Dot);
    let is_new = callee_idx > 0
        && matches!(
            doc.tokens[callee_idx - 1].kind,
            TokenKind::Kw(crate::lexer::token::Keyword::New)
        );
    Some((name, is_method, is_new, commas))
}

/// `textDocument/signatureHelp` — parameter hints at call sites.
fn signature_help_result(docs: &HashMap<String, Doc>, params: &Json) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Null,
    };
    let pos = position_of(params, &doc.text);
    let (callee, is_method, is_new, active_param) = match enclosing_call_context(doc, pos) {
        Some(c) => c,
        None => return Json::Null,
    };

    let mut sigs: Vec<Json> = Vec::new();
    let build_sig = |f: &ast::FnProto, skip_self: bool| -> Json {
        let visible_params: Vec<&ast::Param> = f
            .params
            .iter()
            .filter(|p| !(skip_self && p.name == "self"))
            .collect();
        let param_labels: Vec<String> = visible_params
            .iter()
            .map(|p| format_param_label(p))
            .collect();
        let ret = f
            .ret
            .as_ref()
            .map(|r| format!(" -> {}", type_str(&Some((**r).clone()))))
            .unwrap_or_default();
        let display_name = if is_new {
            callee.as_str()
        } else {
            f.name.as_deref().unwrap_or(callee.as_str())
        };
        let label = format!("fn {}({}){}", display_name, param_labels.join(", "), ret);
        let params_json: Vec<Json> = param_labels
            .iter()
            .map(|pl| Json::Obj(vec![("label".into(), Json::Str(pl.clone()))]))
            .collect();
        let mut fields = vec![
            ("label".into(), Json::Str(label)),
            ("parameters".into(), Json::Arr(params_json)),
        ];
        if let Some(d) = doc_above(&f.span, &doc.comments) {
            fields.push(("documentation".into(), Json::Str(d)));
        }
        Json::Obj(fields)
    };

    for s in &doc.program.stmts {
        match s {
            Stmt::Fn(f) if !is_method && !is_new && f.name.as_deref() == Some(callee.as_str()) => {
                sigs.push(build_sig(f, false));
            }
            Stmt::Class(c) if is_new && c.name == callee => {
                for m in &c.methods {
                    if m.name.as_deref() == Some("new") {
                        sigs.push(build_sig(m, true));
                    }
                }
            }
            Stmt::Class(c) if is_method => {
                for m in &c.methods {
                    if m.name.as_deref() == Some(callee.as_str()) {
                        sigs.push(build_sig(m, true));
                    }
                }
            }
            _ => {}
        }
    }

    if sigs.is_empty() {
        return Json::Null;
    }
    Json::Obj(vec![
        ("signatures".into(), Json::Arr(sigs)),
        ("activeSignature".into(), Json::Int(0)),
        ("activeParameter".into(), Json::Int(active_param as i64)),
    ])
}

/// Infer a simple display type string for inlay type hints on unannotated `let`/`const`.
fn infer_simple_expr_type(expr: &Expr, fn_returns: &HashMap<String, String>) -> Option<String> {
    match expr {
        Expr::Int(_, _) => Some("int".to_string()),
        Expr::Float(_, _) => Some("float".to_string()),
        Expr::Str(_, _) => Some("string".to_string()),
        Expr::Bool(_, _) => Some("bool".to_string()),
        Expr::List(_, _) => Some("list".to_string()),
        Expr::New { class, .. } => Some(class.clone()),
        Expr::Call { callee, .. } => {
            if let Expr::Ident(name, _) = callee.as_ref() {
                if name == "map" {
                    return Some("map".to_string());
                }
                if name == "set" {
                    return Some("set".to_string());
                }
                if let Some(ret) = fn_returns.get(name) {
                    if !ret.is_empty() {
                        return Some(ret.clone());
                    }
                }
            }
            None
        }
        Expr::Binary { op, l, r, .. } => match op {
            ast::BinOp::Eq
            | ast::BinOp::Ne
            | ast::BinOp::Lt
            | ast::BinOp::Le
            | ast::BinOp::Gt
            | ast::BinOp::Ge => Some("bool".to_string()),
            ast::BinOp::Add => {
                let lt = infer_simple_expr_type(l, fn_returns);
                let rt = infer_simple_expr_type(r, fn_returns);
                if lt.as_deref() == Some("string") || rt.as_deref() == Some("string") {
                    Some("string".to_string())
                } else if lt.as_deref() == Some("float") || rt.as_deref() == Some("float") {
                    Some("float".to_string())
                } else if lt.as_deref() == Some("int") && rt.as_deref() == Some("int") {
                    Some("int".to_string())
                } else {
                    None
                }
            }
            _ => None,
        },
        Expr::Logical { .. } => Some("bool".to_string()),
        _ => None,
    }
}

fn lsp_pos(text: &str, line_1based: u32, char_col_0based: u32) -> Json {
    let line = line_1based.saturating_sub(1);
    let utf16_col = char_to_utf16_col(line_at(text, line), char_col_0based);
    Json::Obj(vec![
        ("line".into(), Json::Int(i64::from(line))),
        ("character".into(), Json::Int(i64::from(utf16_col))),
    ])
}

#[allow(clippy::too_many_arguments)]
fn collect_inlay_hints_expr(
    expr: &Expr,
    doc: &Doc,
    from_line: u32,
    to_line: u32,
    fn_params: &HashMap<String, Vec<String>>,
    fn_returns: &HashMap<String, String>,
    out: &mut Vec<Json>,
) {
    match expr {
        Expr::Call { callee, args, .. } => {
            collect_inlay_hints_expr(callee, doc, from_line, to_line, fn_params, fn_returns, out);
            if let Expr::Ident(fname, _) = callee.as_ref() {
                if let Some(pnames) = fn_params.get(fname) {
                    for (arg, pname) in args.iter().zip(pnames.iter()) {
                        if pname == "self" || pname.starts_with('_') {
                            continue;
                        }
                        if matches!(arg, Expr::NamedArg { .. }) {
                            continue;
                        }
                        if let Expr::Ident(aname, _) = arg {
                            if aname == pname {
                                continue;
                            }
                        }
                        let sp = arg.span();
                        let line0 = sp.line.saturating_sub(1);
                        if line0 >= from_line && line0 <= to_line {
                            out.push(Json::Obj(vec![
                                (
                                    "position".into(),
                                    lsp_pos(&doc.text, sp.line, sp.col.saturating_sub(1)),
                                ),
                                ("label".into(), Json::Str(format!("{}:", pname))),
                                ("kind".into(), Json::Int(2)), // Parameter
                                ("paddingLeft".into(), Json::Bool(false)),
                                ("paddingRight".into(), Json::Bool(true)),
                            ]));
                        }
                    }
                }
            }
            for a in args {
                collect_inlay_hints_expr(a, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Expr::Method { object, args, .. } => {
            collect_inlay_hints_expr(object, doc, from_line, to_line, fn_params, fn_returns, out);
            for a in args {
                collect_inlay_hints_expr(a, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Expr::New { args, .. } => {
            for a in args {
                collect_inlay_hints_expr(a, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Expr::Binary { l, r, .. } | Expr::Logical { l, r, .. } | Expr::Coalesce { l, r, .. } => {
            collect_inlay_hints_expr(l, doc, from_line, to_line, fn_params, fn_returns, out);
            collect_inlay_hints_expr(r, doc, from_line, to_line, fn_params, fn_returns, out);
        }
        Expr::Unary { expr, .. }
        | Expr::Await(expr, _)
        | Expr::Propagate(expr, _)
        | Expr::NamedArg { value: expr, .. }
        | Expr::Spawn { callable: expr, .. }
        | Expr::Field { object: expr, .. }
        | Expr::OptField { object: expr, .. } => {
            collect_inlay_hints_expr(expr, doc, from_line, to_line, fn_params, fn_returns, out);
        }
        Expr::Assign { target, value, .. } => {
            collect_inlay_hints_expr(target, doc, from_line, to_line, fn_params, fn_returns, out);
            collect_inlay_hints_expr(value, doc, from_line, to_line, fn_params, fn_returns, out);
        }
        Expr::Index { object, index, .. } => {
            collect_inlay_hints_expr(object, doc, from_line, to_line, fn_params, fn_returns, out);
            collect_inlay_hints_expr(index, doc, from_line, to_line, fn_params, fn_returns, out);
        }
        Expr::List(items, _) => {
            for item in items {
                collect_inlay_hints_expr(item, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Expr::Fn(f) => {
            for s in &f.body.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Expr::If {
            cond, then, els, ..
        } => {
            collect_inlay_hints_expr(cond, doc, from_line, to_line, fn_params, fn_returns, out);
            for s in &then.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
            if let Some(b) = els {
                for s in &b.stmts {
                    collect_inlay_hints_stmt(
                        s, doc, from_line, to_line, fn_params, fn_returns, out,
                    );
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_inlay_hints_stmt(
    stmt: &Stmt,
    doc: &Doc,
    from_line: u32,
    to_line: u32,
    fn_params: &HashMap<String, Vec<String>>,
    fn_returns: &HashMap<String, String>,
    out: &mut Vec<Json>,
) {
    match stmt {
        Stmt::Let {
            name,
            ty,
            value: Some(init),
            span,
            ..
        } => {
            let line0 = span.line.saturating_sub(1);
            if ty.is_none() && line0 >= from_line && line0 <= to_line {
                if let Some(inferred) = infer_simple_expr_type(init, fn_returns) {
                    if let Some(tok) = find_ident_token(&doc.tokens, name, span) {
                        let end_col = tok.span.col.saturating_sub(1) + tok.span.len;
                        out.push(Json::Obj(vec![
                            (
                                "position".into(),
                                lsp_pos(&doc.text, tok.span.line, end_col),
                            ),
                            ("label".into(), Json::Str(format!(": {}", inferred))),
                            ("kind".into(), Json::Int(1)), // Type
                            ("paddingLeft".into(), Json::Bool(false)),
                            ("paddingRight".into(), Json::Bool(false)),
                        ]));
                    }
                }
            }
            collect_inlay_hints_expr(init, doc, from_line, to_line, fn_params, fn_returns, out);
        }
        Stmt::Const {
            name,
            ty,
            value,
            span,
            ..
        } => {
            let line0 = span.line.saturating_sub(1);
            if ty.is_none() && line0 >= from_line && line0 <= to_line {
                if let Some(inferred) = infer_simple_expr_type(value, fn_returns) {
                    if let Some(tok) = find_ident_token(&doc.tokens, name, span) {
                        let end_col = tok.span.col.saturating_sub(1) + tok.span.len;
                        out.push(Json::Obj(vec![
                            (
                                "position".into(),
                                lsp_pos(&doc.text, tok.span.line, end_col),
                            ),
                            ("label".into(), Json::Str(format!(": {}", inferred))),
                            ("kind".into(), Json::Int(1)), // Type
                            ("paddingLeft".into(), Json::Bool(false)),
                            ("paddingRight".into(), Json::Bool(false)),
                        ]));
                    }
                }
            }
            collect_inlay_hints_expr(value, doc, from_line, to_line, fn_params, fn_returns, out);
        }
        Stmt::Fn(f) => {
            for s in &f.body.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Stmt::Class(c) => {
            for m in &c.methods {
                for s in &m.body.stmts {
                    collect_inlay_hints_stmt(
                        s, doc, from_line, to_line, fn_params, fn_returns, out,
                    );
                }
            }
        }
        Stmt::If {
            cond,
            then,
            elifs,
            els,
            ..
        } => {
            collect_inlay_hints_expr(cond, doc, from_line, to_line, fn_params, fn_returns, out);
            for s in &then.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
            for (c, b) in elifs {
                collect_inlay_hints_expr(c, doc, from_line, to_line, fn_params, fn_returns, out);
                for s in &b.stmts {
                    collect_inlay_hints_stmt(
                        s, doc, from_line, to_line, fn_params, fn_returns, out,
                    );
                }
            }
            if let Some(b) = els {
                for s in &b.stmts {
                    collect_inlay_hints_stmt(
                        s, doc, from_line, to_line, fn_params, fn_returns, out,
                    );
                }
            }
        }
        Stmt::While { cond, body, .. } => {
            collect_inlay_hints_expr(cond, doc, from_line, to_line, fn_params, fn_returns, out);
            for s in &body.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Stmt::ForIn { iter, body, .. } => {
            collect_inlay_hints_expr(iter, doc, from_line, to_line, fn_params, fn_returns, out);
            for s in &body.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Stmt::ForC {
            init,
            cond,
            post,
            body,
            ..
        } => {
            collect_inlay_hints_stmt(init, doc, from_line, to_line, fn_params, fn_returns, out);
            collect_inlay_hints_expr(cond, doc, from_line, to_line, fn_params, fn_returns, out);
            collect_inlay_hints_expr(post, doc, from_line, to_line, fn_params, fn_returns, out);
            for s in &body.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Stmt::Block(b) => {
            for s in &b.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
        }
        Stmt::Try {
            body,
            catch,
            finally,
            ..
        } => {
            for s in &body.stmts {
                collect_inlay_hints_stmt(s, doc, from_line, to_line, fn_params, fn_returns, out);
            }
            if let Some(c) = catch {
                for s in &c.body.stmts {
                    collect_inlay_hints_stmt(
                        s, doc, from_line, to_line, fn_params, fn_returns, out,
                    );
                }
            }
            if let Some(f) = finally {
                for s in &f.stmts {
                    collect_inlay_hints_stmt(
                        s, doc, from_line, to_line, fn_params, fn_returns, out,
                    );
                }
            }
        }
        Stmt::Return { value: Some(v), .. } | Stmt::Throw { value: v, .. } | Stmt::Expr(v) => {
            collect_inlay_hints_expr(v, doc, from_line, to_line, fn_params, fn_returns, out);
        }
        Stmt::Spawn { callable, .. } => {
            collect_inlay_hints_expr(
                callable, doc, from_line, to_line, fn_params, fn_returns, out,
            );
        }
        _ => {}
    }
}

/// `textDocument/inlayHint` — inferred variable type hints & call-site parameter names.
fn inlay_hint_result(docs: &HashMap<String, Doc>, params: &Json) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Arr(vec![]),
    };
    let (from_line, to_line) = match params.get("range") {
        Some(r) => (
            r.get("start")
                .and_then(|s| s.get("line"))
                .and_then(|l| l.as_i())
                .unwrap_or(0)
                .max(0) as u32,
            r.get("end")
                .and_then(|s| s.get("line"))
                .and_then(|l| l.as_i())
                .unwrap_or(i64::from(u32::MAX))
                .max(0) as u32,
        ),
        None => (0, u32::MAX),
    };
    let mut fn_params: HashMap<String, Vec<String>> = HashMap::new();
    let mut fn_returns: HashMap<String, String> = HashMap::new();
    for s in &doc.program.stmts {
        if let Stmt::Fn(f) = s {
            if let Some(name) = &f.name {
                fn_params.insert(
                    name.clone(),
                    f.params.iter().map(|p| p.name.clone()).collect(),
                );
                if let Some(ret) = &f.ret {
                    fn_returns.insert(name.clone(), type_str(&Some((**ret).clone())));
                }
            }
        }
    }
    let mut hints = Vec::new();
    for s in &doc.program.stmts {
        collect_inlay_hints_stmt(
            s,
            doc,
            from_line,
            to_line,
            &fn_params,
            &fn_returns,
            &mut hints,
        );
    }
    Json::Arr(hints)
}

fn rename_result(docs: &HashMap<String, Doc>, workspace: &WorkspaceIndex, params: &Json) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Null,
    };
    let pos = position_of(params, &doc.text);
    let (name, _) = match ident_at(doc, pos) {
        Some(x) => x,
        None => return Json::Null,
    };
    let new_name = match params.get("newName").and_then(|n| n.as_str()) {
        Some(n) => n,
        None => return Json::Null,
    };
    let valid = !new_name.is_empty()
        && new_name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !new_name
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(true);
    if !valid {
        return Json::Obj(vec![(
            "failureReason".into(),
            Json::Str(format!("'{}' is not a valid identifier", new_name)),
        )]);
    }
    let Some((_, _, all_occ)) =
        cross_module_locations_and_edits(&uri, doc, &name, pos, docs, workspace)
    else {
        return Json::Null;
    };
    let mut by_uri: std::collections::BTreeMap<String, Vec<Json>> =
        std::collections::BTreeMap::new();
    for (u, text, span, _is_decl) in all_occ {
        by_uri.entry(u).or_default().push(Json::Obj(vec![
            ("range".into(), span_range(&text, &span)),
            ("newText".into(), Json::Str(new_name.to_string())),
        ]));
    }
    let changes: Vec<(String, Json)> = by_uri
        .into_iter()
        .map(|(u, edits)| (u, Json::Arr(edits)))
        .collect();
    Json::Obj(vec![("changes".into(), Json::Obj(changes))])
}

fn find_ident_token<'a>(tokens: &'a [Token], name: &str, span: &Span) -> Option<&'a Token> {
    for t in tokens {
        if t.span.line > span.line || (t.span.line == span.line && t.span.col >= span.col) {
            match &t.kind {
                TokenKind::Ident(s) if s == name => return Some(t),
                TokenKind::Kw(crate::lexer::token::Keyword::New) if name == "new" => {
                    return Some(t)
                }
                TokenKind::LBrace | TokenKind::Semi => break,
                _ => {}
            }
        }
    }
    None
}

fn find_symbol_end(tokens: &[Token], kind: SymKind, span: &Span) -> Option<(u32, u32)> {
    let has_brace_body = matches!(
        kind,
        SymKind::Function | SymKind::Method | SymKind::Class | SymKind::Interface | SymKind::Enum
    );
    if has_brace_body {
        let mut depth = 0usize;
        let mut started = false;
        for t in tokens {
            if t.span.line > span.line || (t.span.line == span.line && t.span.col >= span.col) {
                match t.kind {
                    TokenKind::Semi if !started => {
                        let line = t.span.line.saturating_sub(1);
                        let col = t.span.col.saturating_sub(1) + t.span.len;
                        return Some((line, col));
                    }
                    TokenKind::LBrace => {
                        depth += 1;
                        started = true;
                    }
                    TokenKind::RBrace if depth > 0 => {
                        depth -= 1;
                        if started && depth == 0 {
                            let line = t.span.line.saturating_sub(1);
                            let col = t.span.col.saturating_sub(1) + t.span.len;
                            return Some((line, col));
                        }
                    }
                    _ => {}
                }
            }
        }
    } else if kind == SymKind::Variant {
        let mut paren_depth = 0usize;
        let mut saw_paren = false;
        for t in tokens {
            if t.span.line > span.line || (t.span.line == span.line && t.span.col >= span.col) {
                match t.kind {
                    TokenKind::LParen => {
                        paren_depth += 1;
                        saw_paren = true;
                    }
                    TokenKind::RParen if paren_depth > 0 => {
                        paren_depth -= 1;
                        if paren_depth == 0 {
                            let line = t.span.line.saturating_sub(1);
                            let col = t.span.col.saturating_sub(1) + t.span.len;
                            return Some((line, col));
                        }
                    }
                    TokenKind::Comma | TokenKind::RBrace if !saw_paren => {
                        return None;
                    }
                    _ => {}
                }
            }
        }
    } else {
        for t in tokens {
            if t.span.line > span.line || (t.span.line == span.line && t.span.col >= span.col) {
                match t.kind {
                    TokenKind::Semi => {
                        let line = t.span.line.saturating_sub(1);
                        let col = t.span.col.saturating_sub(1) + t.span.len;
                        return Some((line, col));
                    }
                    TokenKind::LBrace => break,
                    _ => {}
                }
            }
        }
    }
    None
}

fn make_lsp_range(
    text: &str,
    start_line: u32,
    start_col: u32,
    end_line: u32,
    end_col: u32,
) -> Json {
    let start_line_text = line_at(text, start_line);
    let start_char = char_to_utf16_col(start_line_text, start_col);
    let end_line_text = line_at(text, end_line);
    let end_char = char_to_utf16_col(end_line_text, end_col);
    Json::Obj(vec![
        (
            "start".into(),
            Json::Obj(vec![
                ("line".into(), Json::Int(i64::from(start_line))),
                ("character".into(), Json::Int(i64::from(start_char))),
            ]),
        ),
        (
            "end".into(),
            Json::Obj(vec![
                ("line".into(), Json::Int(i64::from(end_line))),
                ("character".into(), Json::Int(i64::from(end_char))),
            ]),
        ),
    ])
}

fn symbol(name: &str, kind: SymKind, span: &Span, children: Vec<Json>, doc: &Doc) -> Json {
    let text = &doc.text;
    let ident_t = find_ident_token(&doc.tokens, name, span);

    let (mut start_line, mut start_col) = (span.line.saturating_sub(1), span.col.saturating_sub(1));
    let (mut end_line, mut end_col) =
        if let Some((el, ec)) = find_symbol_end(&doc.tokens, kind, span) {
            (el, ec)
        } else if let Some(it) = ident_t {
            (
                it.span.line.saturating_sub(1),
                it.span.col.saturating_sub(1) + it.span.len,
            )
        } else {
            (start_line, start_col + span.len)
        };

    let (sel_start_line, sel_start_col, sel_end_line, sel_end_col) = if let Some(it) = ident_t {
        let sl = it.span.line.saturating_sub(1);
        let sc = it.span.col.saturating_sub(1);
        (sl, sc, sl, sc + it.span.len)
    } else {
        (start_line, start_col, start_line, start_col + span.len)
    };

    if (start_line, start_col) > (sel_start_line, sel_start_col) {
        start_line = sel_start_line;
        start_col = sel_start_col;
    }
    if (end_line, end_col) < (sel_end_line, sel_end_col) {
        end_line = sel_end_line;
        end_col = sel_end_col;
    }

    let range = make_lsp_range(text, start_line, start_col, end_line, end_col);
    let selection_range = make_lsp_range(
        text,
        sel_start_line,
        sel_start_col,
        sel_end_line,
        sel_end_col,
    );

    let mut obj = vec![
        ("name".into(), Json::Str(name.to_string())),
        ("kind".into(), Json::Int(kind_num(kind))),
        ("range".into(), range),
        ("selectionRange".into(), selection_range),
    ];
    if !children.is_empty() {
        obj.push(("children".into(), Json::Arr(children)));
    }
    Json::Obj(obj)
}

fn document_symbol_result(docs: &HashMap<String, Doc>, params: &Json) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Arr(vec![]),
    };
    let mut out: Vec<Json> = Vec::new();
    for s in &doc.program.stmts {
        match s {
            Stmt::Fn(f) => {
                if let Some(name) = &f.name {
                    out.push(symbol(name, SymKind::Function, &f.span, vec![], doc));
                }
            }
            Stmt::Class(c) => {
                let mut children = Vec::new();
                for m in &c.methods {
                    if let Some(n) = &m.name {
                        children.push(symbol(n, SymKind::Method, &m.span, vec![], doc));
                    }
                }
                for f in &c.fields {
                    children.push(symbol(&f.name, SymKind::Field, &f.span, vec![], doc));
                }
                out.push(symbol(&c.name, SymKind::Class, &c.span, children, doc));
            }
            Stmt::Interface(i) => {
                let children = i
                    .methods
                    .iter()
                    .map(|(n, _, _, sp)| symbol(n, SymKind::Method, sp, vec![], doc))
                    .collect();
                out.push(symbol(&i.name, SymKind::Interface, &i.span, children, doc));
            }
            Stmt::TypeAlias(ta) => {
                out.push(symbol(&ta.name, SymKind::TypeAlias, &ta.span, vec![], doc));
            }
            Stmt::Enum(e) => {
                let children = e
                    .variants
                    .iter()
                    .map(|v| symbol(&v.name, SymKind::Variant, &v.span, vec![], doc))
                    .collect();
                out.push(symbol(&e.name, SymKind::Enum, &e.span, children, doc));
            }
            Stmt::Let { name, span, .. } => out.push(symbol(name, SymKind::Let, span, vec![], doc)),
            Stmt::Const { name, span, .. } => {
                out.push(symbol(name, SymKind::Const, span, vec![], doc))
            }
            Stmt::LetTuple { names, span, .. } => {
                for n in names {
                    out.push(symbol(n, SymKind::Let, span, vec![], doc));
                }
            }
            _ => {}
        }
    }
    Json::Arr(out)
}

const KEYWORDS: &[&str] = &[
    "fn",
    "let",
    "const",
    "if",
    "elif",
    "else",
    "while",
    "for",
    "in",
    "break",
    "continue",
    "return",
    "true",
    "false",
    "null",
    "and",
    "or",
    "not",
    "import",
    "as",
    "try",
    "catch",
    "finally",
    "throw",
    "class",
    "interface",
    "new",
    "self",
    "public",
    "private",
    "spawn",
    "async",
    "await",
    "extends",
    "implements",
    "match",
    "enum",
];

fn completion_result(
    docs: &HashMap<String, Doc>,
    workspace: &WorkspaceIndex,
    params: &Json,
) -> Json {
    let uri = uri_of(params);
    let doc = docs.get(&uri);
    let mut seen: HashSet<String> = HashSet::new();
    let mut items: Vec<Json> = Vec::new();
    if let Some(doc) = doc {
        for d in &doc.decls {
            if seen.insert(d.name.clone()) {
                items.push(Json::Obj(vec![
                    ("label".into(), Json::Str(d.name.clone())),
                    ("kind".into(), Json::Int(kind_num(d.kind))),
                    ("detail".into(), Json::Str(d.detail.clone())),
                ]));
            }
        }
    }
    for (other_uri, (_, sigs)) in &workspace.exports_by_uri {
        if other_uri == &uri {
            continue;
        }
        for sig in sigs {
            if seen.insert(sig.name.clone()) {
                items.push(Json::Obj(vec![
                    ("label".into(), Json::Str(sig.name.clone())),
                    ("kind".into(), Json::Int(kind_num(sig.kind))),
                    ("detail".into(), Json::Str(sig.detail.clone())),
                ]));
            }
        }
    }
    for kw in KEYWORDS {
        if seen.insert((*kw).to_string()) {
            items.push(Json::Obj(vec![
                ("label".into(), Json::Str((*kw).to_string())),
                ("kind".into(), Json::Int(17)), // Keyword
                ("detail".into(), Json::Str("keyword".into())),
            ]));
        }
    }
    let _ = params;
    Json::Arr(items)
}

fn formatting_result(docs: &HashMap<String, Doc>, params: &Json) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Arr(vec![]),
    };
    let _ = params;
    let file = Arc::from(uri.as_str());
    match crate::fmt::format_source(&doc.text, &file) {
        Ok(formatted) if formatted != doc.text => Json::Arr(vec![Json::Obj(vec![
            ("range".into(), full_range(&doc.text)),
            ("newText".into(), Json::Str(formatted)),
        ])]),
        _ => Json::Arr(vec![]),
    }
}

// -------------------------------------------------------------- wire protocol

/// Read one framed message. Returns `None` on EOF or a framing error, which
/// ends the session.
fn read_message(r: &mut impl BufRead) -> Option<String> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = match r.read_line(&mut line) {
            Ok(n) => n,
            Err(_) => return None,
        };
        if n == 0 {
            return None; // EOF
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break; // end of the header block
        }
        if let Some(rest) = line.strip_prefix("Content-Length:") {
            if let Ok(n) = rest.trim().parse::<usize>() {
                content_length = Some(n);
            }
        }
    }
    let len = content_length?;
    // Cap the frame before allocating: a hostile/broken client can name a
    // 256 GiB Content-Length in a 30-byte header and abort the process on
    // the allocation instead of ending the session cleanly. 64 MiB is far
    // above any real LSP document frame.
    const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
    if len > MAX_FRAME_BYTES {
        return None;
    }
    let mut buf = vec![0u8; len];
    if r.read_exact(&mut buf).is_err() {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn write_message(out: &mut impl Write, body: &Json) {
    let mut s = String::new();
    body.write(&mut s);
    let _ = write!(out, "Content-Length: {}\r\n\r\n", s.len());
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}

fn send_result(out: &mut impl Write, id: &Json, result: Json) {
    let body = Json::Obj(vec![
        ("jsonrpc".into(), Json::Str("2.0".into())),
        ("id".into(), id.clone()),
        ("result".into(), result),
    ]);
    write_message(out, &body);
}

fn send_error(out: &mut impl Write, id: &Json, code: i64, message: &str) {
    let body = Json::Obj(vec![
        ("jsonrpc".into(), Json::Str("2.0".into())),
        ("id".into(), id.clone()),
        (
            "error".into(),
            Json::Obj(vec![
                ("code".into(), Json::Int(code)),
                ("message".into(), Json::Str(message.to_string())),
            ]),
        ),
    ]);
    write_message(out, &body);
}

fn send_notification(out: &mut impl Write, method: &str, params: Json) {
    let body = Json::Obj(vec![
        ("jsonrpc".into(), Json::Str("2.0".into())),
        ("method".into(), Json::Str(method.to_string())),
        ("params".into(), params),
    ]);
    write_message(out, &body);
}

fn publish_diagnostics(out: &mut impl Write, uri: &str, doc: &Doc) {
    let diags: Vec<Json> = doc
        .diags
        .iter()
        .map(|d| {
            let severity = match d.severity {
                Severity::Error => 1,
                Severity::Warning => 2,
            };
            let mut message = d.message.clone();
            if let Some(h) = d.help() {
                message.push_str("\n\n");
                message.push_str(h);
            }
            let range = match &d.span {
                Some(s) => span_range(&doc.text, s),
                None => span_range(&doc.text, &Span::new(Arc::from(uri), 1, 1, 0)),
            };
            Json::Obj(vec![
                ("range".into(), range),
                ("severity".into(), Json::Int(severity)),
                ("code".into(), Json::Str(d.code().to_string())),
                ("source".into(), Json::Str("spid3r".into())),
                ("message".into(), Json::Str(message)),
            ])
        })
        .collect();
    send_notification(
        out,
        "textDocument/publishDiagnostics",
        Json::Obj(vec![
            ("uri".into(), Json::Str(uri.to_string())),
            ("diagnostics".into(), Json::Arr(diags)),
        ]),
    );
}

// ---------------------------------------------------------- semantic tokens

/// Token types this server reports, in legend order.
///
/// The **index** into this array is what goes on the wire, so the order is
/// part of the protocol: changing it breaks every client's theme mapping.
/// These are the standard LSP types (semanticTokens legend), not invented ones.
const TOKEN_TYPES: &[&str] = &[
    "type",       // 0
    "class",      // 1
    "enum",       // 2
    "interface",  // 3
    "parameter",  // 4
    "variable",   // 5
    "property",   // 6
    "enumMember", // 7
    "function",   // 8
    "method",     // 9
    "keyword",    // 10
    "comment",    // 11
    "string",     // 12
    "number",     // 13
    "operator",   // 14
    "decorator",  // 15
];

/// Modifier bits, in legend order: bit 0 = declaration, bit 1 = readonly.
const MOD_DECLARATION: u32 = 1;
const MOD_READONLY: u32 = 2;

fn sym_token_type(k: SymKind) -> u32 {
    match k {
        SymKind::Function => 8,
        SymKind::Method => 9,
        SymKind::Class => 1,
        SymKind::Interface => 3,
        SymKind::TypeAlias => 2,
        SymKind::Enum => 2,
        SymKind::Variant => 7,
        SymKind::Field => 6,
        SymKind::Let | SymKind::Const => 5,
        SymKind::Parameter => 4,
    }
}

/// Is this identifier token the *name* of the declaration?
///
/// `def_span` covers the whole declaration (`fn f(x) { ... }` starts at `fn`),
/// so an exact position comparison never matches. The name is the first
/// occurrence of the declared name inside that span on its first line, which is
/// true for `fn`, `class`, `let`, parameters and fields alike.
fn is_decl_name(doc: &Doc, d: &Decl, span: &Span) -> bool {
    if d.def_span.line != span.line || d.name.is_empty() {
        return false;
    }
    let line: Vec<char> = line_at(&doc.text, d.def_span.line.saturating_sub(1))
        .chars()
        .collect();
    let name: Vec<char> = d.name.chars().collect();
    let start = d.def_span.col.saturating_sub(1) as usize;
    let mut i = start;
    while i + name.len() <= line.len() {
        if line[i..i + name.len()] == name[..] {
            return (i as u32 + 1) == span.col;
        }
        i += 1;
    }
    false
}

/// The declaration a token names or refers to.
///
/// `resolve` answers "what does this *use* refer to", which misses the
/// declaration site itself: a parameter's extent is its function's body, so the
/// parameter token in the signature is not inside it. Falling back to a name
/// match on the declaration line covers that - and also `fn new()`, where the
/// lexer sees `new` as a keyword but the author meant a method name.
fn decl_for_token<'a>(doc: &'a Doc, span: &Span, text: &str) -> Option<&'a Decl> {
    // `Span` is 1-based, `Pos` (and every extent) is 0-based - the same
    // conversion `position_of` performs for wire positions.
    let pos = (span.line.saturating_sub(1), span.col.saturating_sub(1));
    if let Some(d) = resolve(doc, text, pos) {
        return Some(d);
    }
    doc.decls
        .iter()
        .find(|d| d.name == text && is_decl_name(doc, d, span))
}

fn is_operator_lexeme(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| "+-*/%=<>!&|^~?:".contains(c))
}

/// `textDocument/semanticTokens/full`.
///
/// The lexer already produced every token with a span, and the symbol index
/// already resolved names, so this is a classification pass rather than a new
/// analysis: keywords and literals come from the token kind, identifiers from
/// `resolve`, and operators from the lexeme. Punctuation is skipped - colouring
/// brackets is noise, and every client dims it anyway.
///
/// Output is the LSP's delta encoding: 5 integers per token
/// (`deltaLine, deltaStartChar, length, tokenType, modifiers`), relative to
/// the previous token, which is why the list must be sorted first.
fn semantic_tokens_result(docs: &HashMap<String, Doc>, params: &Json) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Obj(vec![("data".into(), Json::Arr(vec![]))]),
    };

    // (line, char, length) are 1-based here, matching Span.
    let mut items: Vec<(u32, u32, u32, u32, u32)> = Vec::new();
    let mut after_dot = false;
    for (i, tok) in doc.tokens.iter().enumerate() {
        let span = &tok.span;
        let lexeme = doc
            .ranges
            .get(i)
            .map(|(a, b)| &doc.text[*a..*b])
            .unwrap_or("");
        let mut modifiers = 0u32;
        let kind = match &tok.kind {
            TokenKind::Kw(_) => {
                // `fn new()`: a keyword spelling that is really a method name.
                decl_for_token(doc, span, lexeme)
                    .filter(|d| is_decl_name(doc, d, span))
                    .map(|d| sym_token_type(d.kind))
                    .or(Some(10))
            }
            TokenKind::Int(_) | TokenKind::Float(_) | TokenKind::BigIntLit(_) => Some(13),
            TokenKind::Str(_) | TokenKind::InterpStr(_) | TokenKind::HtmlTemplate(_) => Some(12),
            TokenKind::Ident(name) => {
                let resolved = decl_for_token(doc, span, name);
                if resolved.is_some_and(|d| is_decl_name(doc, d, span)) {
                    modifiers |= MOD_DECLARATION;
                }
                if resolved.is_some_and(|d| d.kind == SymKind::Const) {
                    modifiers |= MOD_READONLY;
                }
                if after_dot {
                    // `obj.member`: the index cannot know the receiver's type,
                    // so prefer a declared method/field name and fall back to
                    // `property` (the honest answer for a dynamic language).
                    Some(match resolved.map(|d| d.kind) {
                        Some(SymKind::Method) => 9,
                        Some(SymKind::Field) => 6,
                        _ => 6,
                    })
                } else {
                    Some(resolved.map(|d| sym_token_type(d.kind)).unwrap_or(5))
                }
            }
            _ if is_operator_lexeme(lexeme) => Some(14),
            _ => None,
        };
        after_dot = matches!(tok.kind, TokenKind::Dot);
        let Some(kind) = kind else { continue };
        // A multi-line token (a triple-quoted string is not a thing here, but
        // an interpolated literal can contain a newline) must be clipped to its
        // first line: the wire format has no way to express a span.
        let first_line_len = lexeme.chars().take_while(|c| *c != '\n').count() as u32;
        let len = span.len.min(first_line_len.max(1));
        items.push((span.line, span.col, len, kind, modifiers));
    }

    for c in &doc.comments {
        let len = c.text.chars().count() as u32;
        if len > 0 {
            items.push((c.line, c.col, len, 11, 0));
        }
    }

    items.sort_by_key(|(l, c, _, _, _)| (*l, *c));

    let mut data: Vec<Json> = Vec::with_capacity(items.len() * 5);
    let mut prev_line = 0u32;
    let mut prev_char = 0u32;
    for (line, col, len, kind, mods) in items {
        let l = line.saturating_sub(1);
        let c = col.saturating_sub(1);
        let line_text = line_at(&doc.text, l);
        let start = char_to_utf16_col(line_text, c);
        let end = char_to_utf16_col(line_text, c.saturating_add(len));
        // Audit L3: degrade gracefully on unsorted or overlapping items rather
        // than panicking on subtraction underflow in debug builds.
        let delta_line = l.saturating_sub(prev_line);
        let delta_char = if delta_line == 0 {
            start.saturating_sub(prev_char)
        } else {
            start
        };
        data.push(Json::Int(delta_line as i64));
        data.push(Json::Int(delta_char as i64));
        data.push(Json::Int(end.saturating_sub(start) as i64));
        data.push(Json::Int(kind as i64));
        data.push(Json::Int(mods as i64));
        prev_line = l;
        prev_char = start;
    }
    Json::Obj(vec![("data".into(), Json::Arr(data))])
}

// ------------------------------------------------------------ code actions

/// Module names the loader can resolve, for the "add the missing import" fix.
fn stdlib_module_names() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for dir in crate::modules::default_module_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension()
                .map(|x| x == "matrix" || x == "mt")
                .unwrap_or(false)
            {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    out.push(stem.to_string());
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn one_edit(uri: &str, range: Json, new_text: &str) -> Json {
    Json::Obj(vec![(
        "changes".into(),
        Json::Obj(vec![(
            uri.to_string(),
            Json::Arr(vec![Json::Obj(vec![
                ("range".into(), range),
                ("newText".into(), Json::Str(new_text.to_string())),
            ])]),
        )]),
    )])
}

fn diagnostic_of(doc: &Doc, d: &Diagnostic) -> Json {
    let severity = match d.severity {
        Severity::Error => 1,
        Severity::Warning => 2,
    };
    let range = match &d.span {
        Some(s) => span_range(&doc.text, s),
        None => span_range(&doc.text, &Span::new(Arc::from("<lsp>"), 1, 1, 0)),
    };
    Json::Obj(vec![
        ("range".into(), range),
        ("severity".into(), Json::Int(severity)),
        ("source".into(), Json::Str("spid3r".into())),
        ("message".into(), Json::Str(d.message.clone())),
    ])
}

/// `textDocument/codeAction` — quick fixes derived from our own diagnostics.
///
/// Three fixes, each one something the checker can prove is safe:
///
///   * `unused variable/parameter` -> rename it to `_name`, which is the
///     documented way to say "intentionally unused" (the lint skips `_`);
///   * `unused import` -> delete the whole line;
///   * `unknown name 'x'` where `x` is a stdlib module -> insert
///     `import "x";`, which is almost always what the author meant.
///
/// A fix is only offered when the edit is mechanical. Anything that needs
/// judgement (moving a declaration, changing a signature) is left to the
/// author - a code action that guesses is worse than no code action.
fn code_actions_result(
    docs: &HashMap<String, Doc>,
    workspace: &WorkspaceIndex,
    params: &Json,
) -> Json {
    let uri = uri_of(params);
    let doc = match docs.get(&uri) {
        Some(d) => d,
        None => return Json::Arr(vec![]),
    };
    // The client sends the selected range; a cursor has start == end. Compare
    // on lines, which is what "the diagnostic under the cursor" means.
    let (from, to) = match params.get("range") {
        Some(r) => (
            r.get("start")
                .and_then(|s| s.get("line"))
                .and_then(|l| l.as_i())
                .unwrap_or(0),
            r.get("end")
                .and_then(|s| s.get("line"))
                .and_then(|l| l.as_i())
                .unwrap_or(0),
        ),
        None => (0, i64::MAX),
    };
    let modules = stdlib_module_names();
    let mut actions: Vec<Json> = Vec::new();

    for d in &doc.diags {
        let Some(span) = d.span.clone() else { continue };
        let line = span.line as i64 - 1;
        if line < from || line > to {
            continue;
        }
        // Structured compiler FixIt hints (e.g. typo replacement for unknown
        // identifier/type/field/method).
        if let Some(fix) = d.fix() {
            actions.push(Json::Obj(vec![
                ("title".into(), Json::Str(fix.title.clone())),
                ("kind".into(), Json::Str("quickfix".into())),
                ("isPreferred".into(), Json::Bool(true)),
                ("diagnostics".into(), Json::Arr(vec![diagnostic_of(doc, d)])),
                (
                    "edit".into(),
                    one_edit(&uri, span_range(&doc.text, &fix.span), &fix.replacement),
                ),
            ]));
        }

        let msg = d.message.as_str();

        if let Some(name) = msg
            .strip_prefix("unused variable '")
            .or_else(|| msg.strip_prefix("unused parameter '"))
            .and_then(|r| r.strip_suffix("'"))
        {
            // The span points at the identifier; replace exactly that token so
            // a `let x = 1;` keeps its initialiser.
            actions.push(Json::Obj(vec![
                (
                    "title".into(),
                    Json::Str(format!("Rename '{}' to '_{}'", name, name)),
                ),
                ("kind".into(), Json::Str("quickfix".into())),
                ("diagnostics".into(), Json::Arr(vec![diagnostic_of(doc, d)])),
                (
                    "edit".into(),
                    one_edit(&uri, span_range(&doc.text, &span), &format!("_{}", name)),
                ),
            ]));
        }

        if msg.starts_with("unused import '") {
            let l = span.line.saturating_sub(1);
            let start = Json::Obj(vec![
                ("line".into(), Json::Int(l as i64)),
                ("character".into(), Json::Int(0)),
            ]);
            let end = Json::Obj(vec![
                ("line".into(), Json::Int(l as i64 + 1)),
                ("character".into(), Json::Int(0)),
            ]);
            actions.push(Json::Obj(vec![
                ("title".into(), Json::Str("Remove unused import".into())),
                ("kind".into(), Json::Str("quickfix".into())),
                ("diagnostics".into(), Json::Arr(vec![diagnostic_of(doc, d)])),
                (
                    "edit".into(),
                    one_edit(
                        &uri,
                        Json::Obj(vec![("start".into(), start), ("end".into(), end)]),
                        "",
                    ),
                ),
            ]));
        }

        if let Some(name) = msg
            .strip_prefix("unknown name '")
            .and_then(|r| r.strip_suffix("'"))
        {
            if modules.iter().any(|m| m == name) {
                // Insert after the last existing import, or at the very top.
                let mut insert_line = 0u32;
                for (i, text) in doc.text.split('\n').enumerate() {
                    if text.trim_start().starts_with("import ") {
                        insert_line = i as u32 + 1;
                    }
                }
                let at = Json::Obj(vec![
                    ("line".into(), Json::Int(insert_line as i64)),
                    ("character".into(), Json::Int(0)),
                ]);
                actions.push(Json::Obj(vec![
                    (
                        "title".into(),
                        Json::Str(format!("Add import \"{}\"", name)),
                    ),
                    ("kind".into(), Json::Str("quickfix".into())),
                    ("diagnostics".into(), Json::Arr(vec![diagnostic_of(doc, d)])),
                    (
                        "edit".into(),
                        one_edit(
                            &uri,
                            Json::Obj(vec![("start".into(), at.clone()), ("end".into(), at)]),
                            &format!("import \"{}\";\n", name),
                        ),
                    ),
                ]));
            }
            // Cross-module workspace auto-import quickfix (`p4_t1`).
            let mut ws_uris: Vec<&String> = workspace.exports_by_uri.keys().collect();
            ws_uris.sort();
            for target_uri in ws_uris {
                if target_uri == &uri {
                    continue;
                }
                let Some((_, sigs)) = workspace.exports_by_uri.get(target_uri) else {
                    continue;
                };
                if sigs.iter().any(|s| s.name == name) {
                    let mod_path = rel_module_name_for_import(&uri, target_uri);
                    let mut insert_line = 0u32;
                    for (i, text) in doc.text.split('\n').enumerate() {
                        if text.trim_start().starts_with("import ") {
                            insert_line = i as u32 + 1;
                        }
                    }
                    let at = Json::Obj(vec![
                        ("line".into(), Json::Int(insert_line as i64)),
                        ("character".into(), Json::Int(0)),
                    ]);
                    actions.push(Json::Obj(vec![
                        (
                            "title".into(),
                            Json::Str(format!("Import '{}' from \"{}\"", name, mod_path)),
                        ),
                        ("kind".into(), Json::Str("quickfix".into())),
                        ("diagnostics".into(), Json::Arr(vec![diagnostic_of(doc, d)])),
                        (
                            "edit".into(),
                            one_edit(
                                &uri,
                                Json::Obj(vec![("start".into(), at.clone()), ("end".into(), at)]),
                                &format!("import {{ {} }} from \"{}\";\n", name, mod_path),
                            ),
                        ),
                    ]));
                }
            }
        }
    }
    Json::Arr(actions)
}

fn capabilities() -> Json {
    Json::Obj(vec![
        (
            "capabilities".into(),
            Json::Obj(vec![
                ("textDocumentSync".into(), Json::Int(1)), // 1 = Full
                ("hoverProvider".into(), Json::Bool(true)),
                ("definitionProvider".into(), Json::Bool(true)),
                ("referencesProvider".into(), Json::Bool(true)),
                (
                    "renameProvider".into(),
                    Json::Obj(vec![("prepareProvider".into(), Json::Bool(true))]),
                ),
                (
                    "signatureHelpProvider".into(),
                    Json::Obj(vec![(
                        "triggerCharacters".into(),
                        Json::Arr(vec![Json::Str("(".into()), Json::Str(",".into())]),
                    )]),
                ),
                ("inlayHintProvider".into(), Json::Bool(true)),
                ("documentSymbolProvider".into(), Json::Bool(true)),
                ("workspaceSymbolProvider".into(), Json::Bool(true)),
                (
                    "completionProvider".into(),
                    Json::Obj(vec![
                        (
                            "triggerCharacters".into(),
                            Json::Arr(vec![Json::Str(".".into())]),
                        ),
                        ("resolveProvider".into(), Json::Bool(false)),
                    ]),
                ),
                ("documentFormattingProvider".into(), Json::Bool(true)),
                (
                    "semanticTokensProvider".into(),
                    Json::Obj(vec![
                        (
                            "legend".into(),
                            Json::Obj(vec![
                                (
                                    "tokenTypes".into(),
                                    Json::Arr(
                                        TOKEN_TYPES
                                            .iter()
                                            .map(|t| Json::Str((*t).to_string()))
                                            .collect(),
                                    ),
                                ),
                                (
                                    "tokenModifiers".into(),
                                    Json::Arr(vec![
                                        Json::Str("declaration".into()),
                                        Json::Str("readonly".into()),
                                    ]),
                                ),
                            ]),
                        ),
                        ("full".into(), Json::Bool(true)),
                        ("range".into(), Json::Bool(false)),
                    ]),
                ),
                ("codeActionProvider".into(), Json::Bool(true)),
                (
                    "publishDiagnosticsProvider".into(),
                    Json::Obj(vec![("relatedInformation".into(), Json::Bool(false))]),
                ),
            ]),
        ),
        (
            "serverInfo".into(),
            Json::Obj(vec![
                ("name".into(), Json::Str("spid3r".into())),
                (
                    "version".into(),
                    Json::Str(crate::LANGUAGE_VERSION.to_string()),
                ),
            ]),
        ),
    ])
}

// ---------------------------------------------------------------------- loop

/// Run the server until `exit`. Returns the process exit code: 0 when the
/// client said `shutdown` first, 1 otherwise (LSP §exit).
pub fn cmd_lsp() -> i32 {
    let stdin = std::io::stdin();
    let mut reader = std::io::BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let mut docs: HashMap<String, Doc> = HashMap::new();
    let mut workspace = WorkspaceIndex::default();
    let mut shutdown_requested = false;

    while let Some(raw) = read_message(&mut reader) {
        let value = match crate::stdlib::json_parse_text(&raw) {
            Ok(v) => from_value(&v),
            Err(_) => continue, // not JSON: not ours to answer
        };
        let method = match value.get("method").and_then(|m| m.as_str()) {
            Some(m) => m.to_string(),
            None => continue, // a response, not a request
        };
        let id = value.get("id").cloned().unwrap_or(Json::Null);
        let params = value.get("params").cloned().unwrap_or(Json::Null);
        let is_request = value.get("id").is_some();

        match method.as_str() {
            "initialize" => {
                if let Some(root) = params
                    .get("rootUri")
                    .or_else(|| params.get("rootPath"))
                    .and_then(|v| v.as_str())
                    .and_then(file_uri_to_path)
                {
                    workspace.index_workspace_root(&root);
                }
                send_result(&mut out, &id, capabilities());
            }
            "initialized" => {}
            "shutdown" => {
                shutdown_requested = true;
                send_result(&mut out, &id, Json::Null);
            }
            "exit" => return if shutdown_requested { 0 } else { 1 },
            "$/cancelRequest" | "$/setTrace" => {}
            "textDocument/didOpen" => {
                let uri = uri_of(&params);
                let text = params
                    .get("textDocument")
                    .and_then(|t| t.get("text"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string();
                let doc = analyze(&text);
                workspace.index_doc(&uri, &doc);
                publish_diagnostics(&mut out, &uri, &doc);
                docs.insert(uri, doc);
            }
            "textDocument/didChange" => {
                let uri = uri_of(&params);
                let text = params
                    .get("contentChanges")
                    .and_then(|c| c.arr())
                    .and_then(|a| a.first())
                    .and_then(|c| c.get("text"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string();
                let hash = crate::value::collections::fx_hash_str(&text);
                if docs
                    .get(&uri)
                    .is_some_and(|prev| prev.content_hash == hash && prev.text == text)
                {
                    continue;
                }
                let doc = analyze(&text);
                workspace.index_doc(&uri, &doc);
                publish_diagnostics(&mut out, &uri, &doc);
                docs.insert(uri, doc);
            }
            "textDocument/didClose" => {
                let uri = uri_of(&params);
                docs.remove(&uri);
                send_notification(
                    &mut out,
                    "textDocument/publishDiagnostics",
                    Json::Obj(vec![
                        ("uri".into(), Json::Str(uri)),
                        ("diagnostics".into(), Json::Arr(vec![])),
                    ]),
                );
            }
            "workspace/symbol" => {
                if is_request {
                    let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("");
                    send_result(&mut out, &id, workspace.workspace_symbols(query));
                }
            }
            "textDocument/hover" => {
                if is_request {
                    send_result(&mut out, &id, hover_result(&docs, &params));
                }
            }
            "textDocument/definition" => {
                if is_request {
                    send_result(&mut out, &id, definition_result(&docs, &workspace, &params));
                }
            }
            "textDocument/references" => {
                if is_request {
                    send_result(&mut out, &id, references_result(&docs, &workspace, &params));
                }
            }
            "textDocument/prepareRename" => {
                if is_request {
                    send_result(
                        &mut out,
                        &id,
                        prepare_rename_result(&docs, &workspace, &params),
                    );
                }
            }
            "textDocument/rename" => {
                if is_request {
                    send_result(&mut out, &id, rename_result(&docs, &workspace, &params));
                }
            }
            "textDocument/signatureHelp" => {
                if is_request {
                    send_result(&mut out, &id, signature_help_result(&docs, &params));
                }
            }
            "textDocument/inlayHint" => {
                if is_request {
                    send_result(&mut out, &id, inlay_hint_result(&docs, &params));
                }
            }
            "textDocument/documentSymbol" => {
                if is_request {
                    send_result(&mut out, &id, document_symbol_result(&docs, &params));
                }
            }
            "textDocument/completion" => {
                if is_request {
                    send_result(&mut out, &id, completion_result(&docs, &workspace, &params));
                }
            }
            "textDocument/formatting" => {
                if is_request {
                    send_result(&mut out, &id, formatting_result(&docs, &params));
                }
            }
            "textDocument/semanticTokens/full" => {
                if is_request {
                    send_result(&mut out, &id, semantic_tokens_result(&docs, &params));
                }
            }
            "textDocument/codeAction" => {
                if is_request {
                    send_result(
                        &mut out,
                        &id,
                        code_actions_result(&docs, &workspace, &params),
                    );
                }
            }
            _ => {
                if is_request {
                    send_error(&mut out, &id, -32601, "method not supported");
                }
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_FUNCS: &str = "fn helper(a) {\n  return a;\n}\nfn main() {\n  helper(1);\n}\n";

    #[test]
    fn a_parameter_is_declared_in_its_function_scope() {
        let doc = analyze(TWO_FUNCS);
        let (name, _) = ident_at(&doc, (1, 9)).expect("the `a` under the cursor");
        assert_eq!(name, "a");
        let d = resolve(&doc, &name, (1, 9)).expect("resolves to the parameter");
        assert_eq!(d.kind, SymKind::Parameter);
        assert_eq!(d.name, "a");
    }

    #[test]
    fn a_top_level_name_resolves_to_its_declaration() {
        let doc = analyze(TWO_FUNCS);
        let (name, _) = ident_at(&doc, (4, 2)).expect("the call under the cursor");
        assert_eq!(name, "helper");
        let d = resolve(&doc, &name, (4, 2)).expect("resolves to the function");
        assert_eq!(d.kind, SymKind::Function);
        assert_eq!(d.detail, "helper(a)");
    }

    #[test]
    fn a_local_shadows_an_outer_name() {
        // `v` is declared at top level and again inside `shadow`, with
        // different annotations, so the resolved one is identifiable.
        let doc =
            analyze("let v: string = \"a\";\nfn shadow() {\n  let v: int = 2;\n  return v;\n}\n");
        let inside = resolve(&doc, "v", (3, 9)).expect("the inner v");
        assert_eq!(inside.detail, "int");
        let outside = resolve(&doc, "v", (0, 4)).expect("the outer v");
        assert_eq!(outside.detail, "string");
    }

    #[test]
    fn a_doc_comment_is_attached_to_the_declaration_below_it() {
        let doc = analyze("/// Doubles its argument.\nfn double(x) {\n  return x * 2;\n}\n");
        let d = doc
            .decls
            .iter()
            .find(|d| d.name == "double")
            .expect("a decl for double");
        assert_eq!(d.doc.as_deref(), Some("Doubles its argument."));
    }

    #[test]
    fn a_type_error_becomes_a_diagnostic() {
        let doc = analyze("fn main() {\n  let x: int = \"hello\";\n}\n");
        assert_eq!(
            doc.diags.len(),
            1,
            "{:?}",
            doc.diags
                .iter()
                .map(|d| d.message.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(doc.diags[0].severity, Severity::Error);
    }

    #[test]
    fn a_syntax_error_becomes_a_diagnostic() {
        let doc = analyze("fn main() {\n  let x = ;\n}\n");
        assert_eq!(doc.diags.len(), 1);
        assert!(!doc.diags[0].message.is_empty());
    }

    #[test]
    fn dx02_signature_help_inlay_hints_prepare_rename_and_fixit_code_action() {
        let src = concat!(
            "/// Adds two integers.\n",
            "fn add(left: int, right: int) -> int {\n",
            "    return left + right;\n",
            "}\n",
            "fn main() -> int {\n",
            "    let sum = add(10, 20);\n",
            "    return sum;\n",
            "}\n",
        );
        let uri = "file:///dx02.matrix".to_string();
        let mut docs = HashMap::new();
        docs.insert(uri.clone(), analyze(src));

        // 1. signatureHelp on second argument (`add(10, 20)` -> activeParameter == 1)
        let sig_params = Json::Obj(vec![
            (
                "textDocument".into(),
                Json::Obj(vec![("uri".into(), Json::Str(uri.clone()))]),
            ),
            (
                "position".into(),
                Json::Obj(vec![
                    ("line".into(), Json::Int(5)),
                    ("character".into(), Json::Int(22)),
                ]),
            ),
        ]);
        let sig = signature_help_result(&docs, &sig_params);
        assert_eq!(sig.get("activeParameter").and_then(|v| v.as_i()), Some(1));
        let sigs = sig.get("signatures").and_then(|v| v.arr()).unwrap();
        assert_eq!(sigs.len(), 1);
        assert_eq!(
            sigs[0].get("label").and_then(|v| v.as_str()),
            Some("fn add(left: int, right: int) -> int")
        );

        // 2. inlayHint produces both type hint (`: int` on `let sum`) and parameter hints (`left:`, `right:`)
        let hint_params = Json::Obj(vec![
            (
                "textDocument".into(),
                Json::Obj(vec![("uri".into(), Json::Str(uri.clone()))]),
            ),
            (
                "range".into(),
                Json::Obj(vec![
                    (
                        "start".into(),
                        Json::Obj(vec![
                            ("line".into(), Json::Int(0)),
                            ("character".into(), Json::Int(0)),
                        ]),
                    ),
                    (
                        "end".into(),
                        Json::Obj(vec![
                            ("line".into(), Json::Int(10)),
                            ("character".into(), Json::Int(0)),
                        ]),
                    ),
                ]),
            ),
        ]);
        let hints = inlay_hint_result(&docs, &hint_params);
        let hint_arr = hints.arr().unwrap();
        let labels: Vec<&str> = hint_arr
            .iter()
            .filter_map(|h| h.get("label").and_then(|l| l.as_str()))
            .collect();
        assert!(
            labels.contains(&": int"),
            "expected type hint, got {:?}",
            labels
        );
        assert!(
            labels.contains(&"left:"),
            "expected param hint left:, got {:?}",
            labels
        );
        assert!(
            labels.contains(&"right:"),
            "expected param hint right:, got {:?}",
            labels
        );

        // 3. prepareRename on `sum` returns range + placeholder `"sum"`
        let prep_params = Json::Obj(vec![
            (
                "textDocument".into(),
                Json::Obj(vec![("uri".into(), Json::Str(uri.clone()))]),
            ),
            (
                "position".into(),
                Json::Obj(vec![
                    ("line".into(), Json::Int(6)),
                    ("character".into(), Json::Int(12)),
                ]),
            ),
        ]);
        let empty_ws = WorkspaceIndex::default();
        let prep = prepare_rename_result(&docs, &empty_ws, &prep_params);
        assert_eq!(
            prep.get("placeholder").and_then(|v| v.as_str()),
            Some("sum")
        );

        // 4. codeAction surfaces structured FixIt from semantic typo suggestion
        let typo_src = "fn main() -> int {\n    let counter = 1;\n    return countr;\n}\n";
        let typo_uri = "file:///typo.matrix".to_string();
        docs.insert(typo_uri.clone(), analyze(typo_src));
        let ca_params = Json::Obj(vec![
            (
                "textDocument".into(),
                Json::Obj(vec![("uri".into(), Json::Str(typo_uri.clone()))]),
            ),
            (
                "range".into(),
                Json::Obj(vec![
                    (
                        "start".into(),
                        Json::Obj(vec![
                            ("line".into(), Json::Int(2)),
                            ("character".into(), Json::Int(0)),
                        ]),
                    ),
                    (
                        "end".into(),
                        Json::Obj(vec![
                            ("line".into(), Json::Int(2)),
                            ("character".into(), Json::Int(20)),
                        ]),
                    ),
                ]),
            ),
        ]);
        let actions = code_actions_result(&docs, &empty_ws, &ca_params);
        let act_arr = actions.arr().unwrap();
        assert!(
            act_arr.iter().any(|a| a
                .get("title")
                .and_then(|t| t.as_str())
                .is_some_and(|t| t.contains("counter"))),
            "expected FixIt quickfix for 'counter', got {:?}",
            act_arr.len()
        );
    }

    #[test]
    fn p6_2_incremental_workspace_export_index_and_content_hash() {
        let mut ws = WorkspaceIndex::default();
        let dir = std::env::temp_dir().join(format!("spid3r_p6_2_lsp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a_path = dir.join("mod_a.matrix");
        let b_path = dir.join("mod_b.matrix");
        std::fs::write(
            &a_path,
            "public fn compute_alpha(x: int) -> int { return x + 1; }\n",
        )
        .unwrap();
        std::fs::write(&b_path, "public class Widget { public let id: int; }\n").unwrap();

        ws.index_workspace_root(&dir);
        let a_uri = path_to_file_uri(&a_path);
        // Second light index on identical content is an O(1) hash hit (false).
        let text_a = std::fs::read_to_string(&a_path).unwrap();
        assert!(!ws.index_file_light(&a_uri, &text_a));
        // Updating content invalidates hash and rebuilds exports.
        assert!(ws.index_file_light(
            &a_uri,
            "public fn compute_alpha(x: int) -> int { return x + 1; }\npublic fn beta_helper() -> int { return 2; }\n"
        ));

        let syms = ws.workspace_symbols("alpha");
        let arr = syms.arr().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(
            arr[0].get("name").and_then(|v| v.as_str()),
            Some("compute_alpha")
        );

        let syms_all = ws.workspace_symbols("");
        assert!(syms_all.arr().unwrap().len() >= 3);

        // Cross-file completion picks up workspace exports even with empty open docs.
        let docs = HashMap::new();
        let comp = completion_result(
            &docs,
            &ws,
            &Json::Obj(vec![(
                "textDocument".into(),
                Json::Obj(vec![(
                    "uri".into(),
                    Json::Str("file:///main.matrix".into()),
                )]),
            )]),
        );
        assert!(comp
            .arr()
            .unwrap()
            .iter()
            .any(|item| item.get("label").and_then(|v| v.as_str()) == Some("Widget")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p4_t1_cross_module_definition_references_rename_and_auto_import() {
        let dir = std::env::temp_dir().join(format!("spid3r_p4_t1_lsp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lib_p = dir.join("mathlib.matrix");
        let main_p = dir.join("main.matrix");
        let lib_src = "public fn double_it(x: int) -> int {\n    return x * 2;\n}\n";
        let main_src = "import \"mathlib\";\nfn main() -> int {\n    return double_it(21);\n}\n";
        std::fs::write(&lib_p, lib_src).unwrap();
        std::fs::write(&main_p, main_src).unwrap();

        let mut ws = WorkspaceIndex::default();
        ws.index_workspace_root(&dir);
        let mut docs = HashMap::new();
        let main_uri = path_to_file_uri(&main_p);
        let lib_uri = path_to_file_uri(&lib_p);
        docs.insert(main_uri.clone(), analyze(main_src));

        let pos_params = |uri: &str, line: i64, ch: i64| {
            Json::Obj(vec![
                (
                    "textDocument".into(),
                    Json::Obj(vec![("uri".into(), Json::Str(uri.to_string()))]),
                ),
                (
                    "position".into(),
                    Json::Obj(vec![
                        ("line".into(), Json::Int(line)),
                        ("character".into(), Json::Int(ch)),
                    ]),
                ),
            ])
        };

        // 1. Cross-module go-to-definition from main.matrix -> mathlib.matrix
        let def = definition_result(&docs, &ws, &pos_params(&main_uri, 2, 13));
        let def_arr = def.arr().expect("definition array");
        assert_eq!(def_arr.len(), 1);
        assert_eq!(
            def_arr[0].get("uri").and_then(|v| v.as_str()),
            Some(lib_uri.as_str())
        );

        // 2. Cross-module references spans both files
        let refs = references_result(&docs, &ws, &pos_params(&main_uri, 2, 13));
        let ref_uris: std::collections::BTreeSet<&str> = refs
            .arr()
            .expect("refs array")
            .iter()
            .filter_map(|l| l.get("uri").and_then(|v| v.as_str()))
            .collect();
        assert!(
            ref_uris.contains(main_uri.as_str()) && ref_uris.contains(lib_uri.as_str()),
            "{:?}",
            ref_uris
        );

        // 3. Cross-module rename produces edits in both files
        let mut ren_params = match pos_params(&main_uri, 2, 13) {
            Json::Obj(v) => v,
            _ => unreachable!(),
        };
        ren_params.push(("newName".into(), Json::Str("scale_two".into())));
        let ren = rename_result(&docs, &ws, &Json::Obj(ren_params));
        let changes = ren.get("changes").unwrap();
        assert!(changes.get(&main_uri).is_some() && changes.get(&lib_uri).is_some());

        // 4. Auto-import quickfix suggests workspace export
        let use_p = dir.join("consumer.matrix");
        let use_src = "fn main() -> int {\n    return double_it(5);\n}\n";
        let use_uri = path_to_file_uri(&use_p);
        docs.insert(use_uri.clone(), analyze(use_src));
        let ca = code_actions_result(
            &docs,
            &ws,
            &Json::Obj(vec![
                (
                    "textDocument".into(),
                    Json::Obj(vec![("uri".into(), Json::Str(use_uri.clone()))]),
                ),
                (
                    "range".into(),
                    Json::Obj(vec![
                        (
                            "start".into(),
                            Json::Obj(vec![
                                ("line".into(), Json::Int(1)),
                                ("character".into(), Json::Int(0)),
                            ]),
                        ),
                        (
                            "end".into(),
                            Json::Obj(vec![
                                ("line".into(), Json::Int(1)),
                                ("character".into(), Json::Int(30)),
                            ]),
                        ),
                    ]),
                ),
            ]),
        );
        assert!(
            ca.arr().unwrap().iter().any(|a| a
                .get("title")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.contains("Import 'double_it' from \"mathlib\""))),
            "expected workspace auto-import quickfix"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
