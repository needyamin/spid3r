//! Stage-0 oracle dump surface (docs/SELFHOST.md SH-5).
//!
//! Deterministic JSON dumps of the stage-0 front end's internal state — the
//! token stream and the checked-AST-shape parse tree — consumed by the
//! self-host parity harness (`docs/selfhost/SELFHOST.md`) and CI. This is
//! **bootstrap tooling**: it exists so the Spid3r-written lexer and parser can
//! be diffed against the Rust oracle, and it must never change user-visible
//! behavior. Exit codes stay on the standard 0/1/2/4 contract.
//!
//! Both dumps are pure functions of the source text: no environment, no
//! hashing, no pointer identity, fields in fixed order — two runs on the same
//! input produce byte-identical output (`spid3r tokens --json` /
//! `spid3r parse --dump-ast-json`).

use crate::ast::{
    AssignOp, BinOp, Block, CatchClause, ClassDecl, Expr, FieldDecl, FnProto, LogOp, MatchArm,
    Param, Pattern, Program, Stmt, TypeExpr, UnOp, VariantDecl, Vis,
};
use crate::diagnostics::Span;
use crate::lexer::token::{InterpPiece, Token, TokenKind};

// ------------------------------------------------------------------ shared

/// JSON string escaping: quotes, backslashes and control characters. UTF-8
/// beyond ASCII passes through unescaped, so the dump is byte-stable.
fn jstr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `"line":L,"col":C,"len":N` — the span fields, in this order, in every node.
/// `file` is omitted: a dump is single-file, and the top level names it once.
fn span_fields(s: &Span, out: &mut String) {
    out.push_str(&format!(
        "\"line\":{},\"col\":{},\"len\":{}",
        s.line, s.col, s.len
    ));
}

fn vis_str(v: Vis) -> &'static str {
    match v {
        Vis::Public => "public",
        Vis::Private => "private",
    }
}

// ------------------------------------------------------------------- tokens

/// Stream JSON-escaped string directly into a writer (`PARSE-1`: avoids per-token String allocs).
fn write_jstr<W: std::io::Write>(s: &str, w: &mut W) -> std::io::Result<()> {
    w.write_all(b"\"")?;
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0..=0x1F => None,
            _ => continue,
        };
        if start < i {
            w.write_all(&bytes[start..i])?;
        }
        if let Some(e) = esc {
            w.write_all(e)?;
        } else {
            write!(w, "\\u{:04x}", b)?;
        }
        start = i + 1;
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    w.write_all(b"\"")
}

/// Stream the token stream JSON directly to a writer (`PARSE-1`: byte-identical to
/// `tokens_to_json` without allocating a giant output String on multi-MB sources).
pub fn write_tokens_json<W: std::io::Write>(
    file: &str,
    toks: &[Token],
    w: &mut W,
) -> std::io::Result<()> {
    w.write_all(b"{\"file\":")?;
    write_jstr(file, w)?;
    write!(w, ",\"count\":{},\"tokens\":[", toks.len())?;
    for (i, t) in toks.iter().enumerate() {
        if i > 0 {
            w.write_all(b",")?;
        }
        write_token_json(t, w)?;
    }
    w.write_all(b"]}\n")
}

fn write_token_json<W: std::io::Write>(t: &Token, w: &mut W) -> std::io::Result<()> {
    w.write_all(b"{\"kind\":")?;
    match &t.kind {
        TokenKind::Int(n) => write!(w, "\"Int\",\"value\":{}", n)?,
        TokenKind::BigIntLit(digits) => {
            w.write_all(b"\"BigIntLit\",\"value\":")?;
            write_jstr(digits, w)?;
        }
        TokenKind::Float(x) => write!(w, "\"Float\",\"value\":{}", x)?,
        TokenKind::Str(s) => {
            w.write_all(b"\"Str\",\"value\":")?;
            write_jstr(s, w)?;
        }
        TokenKind::InterpStr(pieces) => {
            w.write_all(b"\"InterpStr\",\"pieces\":[")?;
            for (i, p) in pieces.iter().enumerate() {
                if i > 0 {
                    w.write_all(b",")?;
                }
                match p {
                    InterpPiece::Lit(text) => {
                        w.write_all(b"{\"lit\":")?;
                        write_jstr(text, w)?;
                        w.write_all(b"}")?;
                    }
                    InterpPiece::Path(path) => {
                        w.write_all(b"{\"path\":[")?;
                        for (j, seg) in path.iter().enumerate() {
                            if j > 0 {
                                w.write_all(b",")?;
                            }
                            write_jstr(seg, w)?;
                        }
                        w.write_all(b"]}")?;
                    }
                    InterpPiece::Hole(text) => {
                        w.write_all(b"{\"hole\":")?;
                        write_jstr(text, w)?;
                        w.write_all(b"}")?;
                    }
                }
            }
            w.write_all(b"]")?;
        }
        TokenKind::HtmlTemplate(pieces) => {
            w.write_all(b"\"HtmlTemplate\",\"pieces\":[")?;
            for (i, p) in pieces.iter().enumerate() {
                if i > 0 {
                    w.write_all(b",")?;
                }
                match p {
                    crate::lexer::token::HtmlPiece::Lit(text) => {
                        w.write_all(b"{\"lit\":")?;
                        write_jstr(text, w)?;
                        w.write_all(b"}")?;
                    }
                    crate::lexer::token::HtmlPiece::EscExpr(expr) => {
                        w.write_all(b"{\"esc\":")?;
                        write_jstr(expr, w)?;
                        w.write_all(b"}")?;
                    }
                    crate::lexer::token::HtmlPiece::RawExpr(expr) => {
                        w.write_all(b"{\"raw\":")?;
                        write_jstr(expr, w)?;
                        w.write_all(b"}")?;
                    }
                    crate::lexer::token::HtmlPiece::If(cond) => {
                        w.write_all(b"{\"if\":")?;
                        write_jstr(cond, w)?;
                        w.write_all(b"}")?;
                    }
                    crate::lexer::token::HtmlPiece::Elif(cond) => {
                        w.write_all(b"{\"elif\":")?;
                        write_jstr(cond, w)?;
                        w.write_all(b"}")?;
                    }
                    crate::lexer::token::HtmlPiece::Else => {
                        w.write_all(b"{\"else\":true}")?;
                    }
                    crate::lexer::token::HtmlPiece::EndIf => {
                        w.write_all(b"{\"endif\":true}")?;
                    }
                    crate::lexer::token::HtmlPiece::For { var, iter } => {
                        w.write_all(b"{\"for\":[")?;
                        write_jstr(var, w)?;
                        w.write_all(b",")?;
                        write_jstr(iter, w)?;
                        w.write_all(b"]}")?;
                    }
                    crate::lexer::token::HtmlPiece::EndFor => {
                        w.write_all(b"{\"endfor\":true}")?;
                    }
                }
            }
            w.write_all(b"]")?;
        }
        TokenKind::Label(name) => {
            w.write_all(b"\"Label\",\"value\":")?;
            write_jstr(name, w)?;
        }
        TokenKind::Ident(name) => {
            w.write_all(b"\"Ident\",\"value\":")?;
            write_jstr(name, w)?;
        }
        TokenKind::Kw(k) => {
            w.write_all(b"\"Kw\",\"value\":")?;
            write_jstr(k.as_str(), w)?;
        }
        TokenKind::Plus => w.write_all(b"\"Plus\"")?,
        TokenKind::Minus => w.write_all(b"\"Minus\"")?,
        TokenKind::Star => w.write_all(b"\"Star\"")?,
        TokenKind::Slash => w.write_all(b"\"Slash\"")?,
        TokenKind::Percent => w.write_all(b"\"Percent\"")?,
        TokenKind::EqEq => w.write_all(b"\"EqEq\"")?,
        TokenKind::BangEq => w.write_all(b"\"BangEq\"")?,
        TokenKind::Lt => w.write_all(b"\"Lt\"")?,
        TokenKind::Le => w.write_all(b"\"Le\"")?,
        TokenKind::Gt => w.write_all(b"\"Gt\"")?,
        TokenKind::Ge => w.write_all(b"\"Ge\"")?,
        TokenKind::Assign => w.write_all(b"\"Assign\"")?,
        TokenKind::At => w.write_all(b"\"At\"")?,
        TokenKind::PlusEq => w.write_all(b"\"PlusEq\"")?,
        TokenKind::MinusEq => w.write_all(b"\"MinusEq\"")?,
        TokenKind::StarEq => w.write_all(b"\"StarEq\"")?,
        TokenKind::SlashEq => w.write_all(b"\"SlashEq\"")?,
        TokenKind::PercentEq => w.write_all(b"\"PercentEq\"")?,
        TokenKind::LParen => w.write_all(b"\"LParen\"")?,
        TokenKind::RParen => w.write_all(b"\"RParen\"")?,
        TokenKind::LBrace => w.write_all(b"\"LBrace\"")?,
        TokenKind::RBrace => w.write_all(b"\"RBrace\"")?,
        TokenKind::LBracket => w.write_all(b"\"LBracket\"")?,
        TokenKind::RBracket => w.write_all(b"\"RBracket\"")?,
        TokenKind::Comma => w.write_all(b"\"Comma\"")?,
        TokenKind::Colon => w.write_all(b"\"Colon\"")?,
        TokenKind::Semi => w.write_all(b"\"Semi\"")?,
        TokenKind::Dot => w.write_all(b"\"Dot\"")?,
        TokenKind::Arrow => w.write_all(b"\"Arrow\"")?,
        TokenKind::Amp => w.write_all(b"\"Amp\"")?,
        TokenKind::AmpAmp => w.write_all(b"\"AmpAmp\"")?,
        TokenKind::Pipe => w.write_all(b"\"Pipe\"")?,
        TokenKind::PipePipe => w.write_all(b"\"PipePipe\"")?,
        TokenKind::Caret => w.write_all(b"\"Caret\"")?,
        TokenKind::Tilde => w.write_all(b"\"Tilde\"")?,
        TokenKind::DotDot => w.write_all(b"\"DotDot\"")?,
        TokenKind::Shl => w.write_all(b"\"Shl\"")?,
        TokenKind::Shr => w.write_all(b"\"Shr\"")?,
        TokenKind::Question => w.write_all(b"\"Question\"")?,
        TokenKind::QuestionDot => w.write_all(b"\"QuestionDot\"")?,
        TokenKind::QuestionQuestion => w.write_all(b"\"QuestionQuestion\"")?,
        TokenKind::FatArrow => w.write_all(b"\"FatArrow\"")?,
        TokenKind::IntMinMagnitude => w.write_all(b"\"IntMinMagnitude\"")?,
        TokenKind::Eof => w.write_all(b"\"Eof\"")?,
    }
    write!(
        w,
        ",\"line\":{},\"col\":{},\"len\":{}}}",
        t.span.line, t.span.col, t.span.len
    )
}

/// The token stream as JSON: `{"file":…,"count":…,"tokens":[…]}`. Payloads are
/// the lexer's model values (a `Str` carries the decoded string, a `Float` its
/// f64), not the source spelling — the payload is what every backend consumes,
/// so the payload is the parity contract.
pub fn tokens_to_json(file: &str, toks: &[Token]) -> String {
    let mut buf = Vec::with_capacity(64 + toks.len() * 48);
    let _ = write_tokens_json(file, toks, &mut buf);
    // SAFETY: `write_tokens_json` writes valid UTF-8 ASCII JSON and UTF-8 `&str` slices only.
    String::from_utf8(buf).unwrap_or_default()
}

// ----------------------------------------------------------------- the AST

/// The parse tree as JSON: `{"file":…,"stmts":[…]}`. Every node is
/// `{"node":"<Variant>",…fields in declaration order…,"span":{line,col,len}}`.
/// This shape is the Phase-2 parity contract (roadmap 2.1/2.2): the
/// Spid3r-written parser must reproduce it byte-for-byte on the frozen corpus.
pub fn program_to_json(file: &str, prog: &Program) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str("{\"file\":");
    out.push_str(&jstr(file));
    out.push_str(",\"stmts\":[");
    for (i, s) in prog.stmts.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        stmt_json(s, &mut out);
    }
    out.push_str("]}\n");
    out
}

fn stmt_json(s: &Stmt, out: &mut String) {
    out.push_str("{\"node\":");
    match s {
        Stmt::Import { path, alias, span } => {
            out.push_str(&format!(
                "\"Import\",\"path\":{},\"alias\":{}",
                jstr(path),
                opt_str_json(alias.as_deref())
            ));
            span_out(span, out);
        }
        Stmt::Fn(f) => {
            out.push_str("\"Fn\",\"fn\":");
            fn_proto_json(f, out);
            span_out(&f.span, out);
        }
        Stmt::Class(c) => {
            out.push_str("\"Class\",");
            class_json(c, out);
            span_out(&c.span, out);
        }
        Stmt::Interface(i) => {
            out.push_str(&format!(
                "\"Interface\",\"vis\":\"{}\",\"name\":{}",
                vis_str(i.vis),
                jstr(&i.name)
            ));
            out.push_str(",\"methods\":[");
            for (n, (name, params, ret, span)) in i.methods.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&format!("{{\"name\":{},\"params\":", jstr(name)));
                params_json(params, out);
                out.push_str(",\"ret\":");
                opt_type_json(ret.as_ref(), out);
                out.push_str(&format!(
                    ",\"line\":{},\"col\":{},\"len\":{}}}",
                    span.line, span.col, span.len
                ));
            }
            out.push_str("],\"default_methods\":[");
            for (n, f) in i.default_methods.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                fn_proto_json(f, out);
            }
            out.push(']');
            span_out(&i.span, out);
        }
        Stmt::TypeAlias(ta) => {
            out.push_str(&format!(
                "\"TypeAlias\",\"vis\":\"{}\",\"name\":{},\"type_params\":[",
                vis_str(ta.vis),
                jstr(&ta.name)
            ));
            str_list(&ta.type_params, out);
            out.push_str("],\"target\":");
            type_json(&ta.target, out);
            span_out(&ta.span, out);
        }
        Stmt::Enum(e) => {
            out.push_str(&format!(
                "\"Enum\",\"vis\":\"{}\",\"name\":{},\"variants\":[",
                vis_str(e.vis),
                jstr(&e.name)
            ));
            for (n, v) in e.variants.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                variant_json(v, out);
            }
            out.push(']');
            if !e.derives.is_empty() {
                out.push_str(",\"derives\":[");
                str_list(&e.derives, out);
                out.push(']');
            }
            span_out(&e.span, out);
        }
        Stmt::Let {
            vis,
            name,
            ty,
            value,
            span,
        } => {
            out.push_str(&format!(
                "\"Let\",\"vis\":\"{}\",\"name\":{},\"ty\":",
                vis_str(*vis),
                jstr(name)
            ));
            opt_type_json(ty.as_deref(), out);
            out.push_str(",\"value\":");
            opt_expr_json(value.as_ref(), out);
            span_out(span, out);
        }
        Stmt::Const {
            vis,
            name,
            ty,
            value,
            span,
        } => {
            out.push_str(&format!(
                "\"Const\",\"vis\":\"{}\",\"name\":{},\"ty\":",
                vis_str(*vis),
                jstr(name)
            ));
            opt_type_json(ty.as_deref(), out);
            out.push_str(",\"value\":");
            expr_json(value, out);
            span_out(span, out);
        }
        Stmt::LetTuple {
            vis,
            names,
            value,
            span,
        } => {
            out.push_str(&format!(
                "\"LetTuple\",\"vis\":\"{}\",\"names\":[",
                vis_str(*vis)
            ));
            for (n, name) in names.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&jstr(name));
            }
            out.push_str("],\"value\":");
            expr_json(value, out);
            span_out(span, out);
        }
        Stmt::LetPat {
            vis,
            pattern,
            value,
            span,
        } => {
            out.push_str(&format!(
                "\"LetPat\",\"vis\":\"{}\",\"pattern\":",
                vis_str(*vis)
            ));
            pattern_json(pattern, out);
            out.push_str(",\"value\":");
            expr_json(value, out);
            span_out(span, out);
        }
        Stmt::Defer { body, span } => {
            out.push_str("\"Defer\",\"body\":");
            stmt_json(body, out);
            span_out(span, out);
        }
        Stmt::If {
            cond,
            then,
            elifs,
            els,
            span,
        } => {
            out.push_str("\"If\",\"cond\":");
            expr_json(cond, out);
            out.push_str(",\"then\":");
            block_json(then, out);
            out.push_str(",\"elifs\":[");
            for (n, (c, b)) in elifs.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str("{\"cond\":");
                expr_json(c, out);
                out.push_str(",\"body\":");
                block_json(b, out);
                out.push('}');
            }
            out.push_str("],\"els\":");
            opt_block_json(els.as_deref(), out);
            span_out(span, out);
        }
        Stmt::While {
            label,
            cond,
            body,
            span,
        } => {
            out.push_str("\"While\"");
            if let Some(lbl) = label {
                out.push_str(&format!(",\"label\":{}", jstr(lbl)));
            }
            out.push_str(",\"cond\":");
            expr_json(cond, out);
            out.push_str(",\"body\":");
            block_json(body, out);
            span_out(span, out);
        }
        Stmt::ForIn {
            label,
            var,
            var2,
            iter,
            body,
            span,
        } => {
            out.push_str("\"ForIn\"");
            if let Some(lbl) = label {
                out.push_str(&format!(",\"label\":{}", jstr(lbl)));
            }
            out.push_str(&format!(
                ",\"var\":{},\"var2\":{},\"iter\":",
                jstr(var),
                opt_str_json(var2.as_deref())
            ));
            expr_json(iter, out);
            out.push_str(",\"body\":");
            block_json(body, out);
            span_out(span, out);
        }
        Stmt::ForC {
            label,
            init,
            cond,
            post,
            body,
            span,
        } => {
            out.push_str("\"ForC\"");
            if let Some(lbl) = label {
                out.push_str(&format!(",\"label\":{}", jstr(lbl)));
            }
            out.push_str(",\"init\":");
            stmt_json(init, out);
            out.push_str(",\"cond\":");
            expr_json(cond, out);
            out.push_str(",\"post\":");
            expr_json(post, out);
            out.push_str(",\"body\":");
            block_json(body, out);
            span_out(span, out);
        }
        Stmt::Return { value, span } => {
            out.push_str("\"Return\",\"value\":");
            opt_expr_json(value.as_ref(), out);
            span_out(span, out);
        }
        Stmt::Break { label, span } => {
            out.push_str("\"Break\"");
            if let Some(lbl) = label {
                out.push_str(&format!(",\"label\":{}", jstr(lbl)));
            }
            span_out(span, out);
        }
        Stmt::Continue { label, span } => {
            out.push_str("\"Continue\"");
            if let Some(lbl) = label {
                out.push_str(&format!(",\"label\":{}", jstr(lbl)));
            }
            span_out(span, out);
        }
        Stmt::Block(b) => {
            out.push_str("\"Block\",\"block\":");
            block_json(b, out);
            span_out(&b.span, out);
        }
        Stmt::Expr(e) => {
            out.push_str("\"Expr\",\"expr\":");
            expr_json(e, out);
            span_out(e.span(), out);
        }
        Stmt::Spawn { callable, span } => {
            out.push_str("\"Spawn\",\"callable\":");
            expr_json(callable, out);
            span_out(span, out);
        }
        Stmt::Yield { value, span } => {
            out.push_str("\"Yield\",\"value\":");
            expr_json(value, out);
            span_out(span, out);
        }
        Stmt::Try {
            body,
            catch,
            finally,
            span,
        } => {
            out.push_str("\"Try\",\"body\":");
            block_json(body, out);
            out.push_str(",\"catch\":");
            match catch {
                None => out.push_str("null"),
                Some(c) => {
                    let CatchClause { name, body, span } = c.as_ref();
                    out.push_str(&format!("{{\"name\":{},\"body\":", jstr(name)));
                    block_json(body, out);
                    out.push(',');
                    span_fields(span, out);
                    out.push('}');
                }
            }
            out.push_str(",\"finally\":");
            opt_block_json(finally.as_deref(), out);
            span_out(span, out);
        }
        Stmt::Throw { value, span } => {
            out.push_str("\"Throw\",\"value\":");
            expr_json(value, out);
            span_out(span, out);
        }
    }
    out.push('}');
}

fn variant_json(v: &VariantDecl, out: &mut String) {
    out.push_str(&format!(
        "{{\"node\":\"Variant\",\"name\":{},\"fields\":[",
        jstr(&v.name)
    ));
    for (n, f) in v.fields.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        out.push_str(&jstr(f));
    }
    out.push(']');
    span_out(&v.span, out);
    out.push('}');
}

fn class_json(c: &ClassDecl, out: &mut String) {
    out.push_str(&format!(
        "\"vis\":\"{}\",\"name\":{},\"is_abstract\":{},\"abstracts\":[",
        vis_str(c.vis),
        jstr(&c.name),
        c.is_abstract
    ));
    str_list(&c.abstracts, out);
    out.push_str("],\"parent\":");
    out.push_str(&opt_str_json(c.parent.as_deref()));
    out.push_str(",\"interfaces\":[");
    str_list(&c.interfaces, out);
    out.push_str("],\"type_params\":[");
    str_list(&c.type_params, out);
    out.push_str("],\"fields\":[");
    for (n, f) in c.fields.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        field_json(f, out);
    }
    out.push_str("],\"methods\":[");
    for (n, m) in c.methods.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        fn_proto_json(m, out);
    }
    out.push(']');
    if !c.derives.is_empty() {
        out.push_str(",\"derives\":[");
        str_list(&c.derives, out);
        out.push(']');
    }
}

fn field_json(f: &FieldDecl, out: &mut String) {
    out.push_str(&format!(
        "{{\"node\":\"Field\",\"vis\":\"{}\",\"name\":{},\"ty\":",
        vis_str(f.vis),
        jstr(&f.name)
    ));
    opt_type_json(f.ty.as_ref(), out);
    out.push(',');
    span_fields(&f.span, out);
    out.push('}');
}

fn fn_proto_json(f: &FnProto, out: &mut String) {
    out.push_str(&format!(
        "{{\"node\":\"FnProto\",\"vis\":\"{}\",\"is_async\":{},\"is_extern\":{},\"name\":",
        vis_str(f.vis),
        f.is_async,
        f.is_extern
    ));
    out.push_str(&opt_str_json(f.name.as_deref()));
    out.push_str(",\"params\":");
    params_json(&f.params, out);
    out.push_str(",\"ret\":");
    opt_type_json(f.ret.as_deref(), out);
    out.push_str(",\"type_params\":[");
    str_list(&f.type_params, out);
    out.push_str("],\"body\":");
    block_json(&f.body, out);
    out.push(',');
    span_fields(&f.span, out);
    out.push('}');
}

fn params_json(params: &[Param], out: &mut String) {
    out.push('[');
    for (n, p) in params.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"node\":\"Param\",\"name\":{},\"ty\":",
            jstr(&p.name)
        ));
        opt_type_json(p.ty.as_deref(), out);
        out.push_str(",\"default\":");
        opt_expr_json(p.default.as_deref(), out);
        out.push(',');
        span_fields(&p.span, out);
        out.push('}');
    }
    out.push(']');
}

fn type_json(t: &TypeExpr, out: &mut String) {
    out.push_str(&format!(
        "{{\"node\":\"Type\",\"name\":{},\"arg\":",
        jstr(&t.name)
    ));
    match t.args.first() {
        None => out.push_str("null"),
        Some(a) => type_json(a, out),
    }
    out.push_str(&format!(",\"nullable\":{},\"union\":[", t.nullable));
    for (n, u) in t.union.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        type_json(u, out);
    }
    out.push(']');
    span_out(&t.span, out);
    out.push('}');
}

fn pattern_json(p: &Pattern, out: &mut String) {
    out.push_str("{\"node\":");
    match p {
        Pattern::Wild => out.push_str("\"Wild\""),
        Pattern::Bind(name) => out.push_str(&format!("\"Bind\",\"name\":{}", jstr(name))),
        Pattern::Literal(e) => {
            out.push_str("\"Literal\",\"expr\":");
            expr_json(e, out);
            out.push(',');
            span_fields(e.span(), out);
        }
        Pattern::Variant { name, args, span } => {
            out.push_str(&format!("\"Variant\",\"name\":{},\"args\":[", jstr(name)));
            for (n, a) in args.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                pattern_json(a, out);
            }
            out.push(']');
            span_out(span, out);
        }
        Pattern::List { elems, rest, span } => {
            out.push_str("\"ListPat\",\"elems\":[");
            for (n, e) in elems.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                pattern_json(e, out);
            }
            out.push_str("],\"rest\":");
            match rest {
                Some(r) => out.push_str(&jstr(r)),
                None => out.push_str("null"),
            }
            span_out(span, out);
        }
        Pattern::Map { entries, span } => {
            out.push_str("\"MapPat\",\"entries\":[");
            for (n, (k, p)) in entries.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&format!("{{\"key\":{},\"pattern\":", jstr(k)));
                pattern_json(p, out);
                out.push('}');
            }
            out.push(']');
            span_out(span, out);
        }
        Pattern::Or { alts, span } => {
            out.push_str("\"OrPat\",\"alts\":[");
            for (n, a) in alts.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                pattern_json(a, out);
            }
            out.push(']');
            span_out(span, out);
        }
        Pattern::Range { lo, hi, span } => {
            out.push_str("\"RangePat\",\"lo\":");
            expr_json(lo, out);
            out.push_str(",\"hi\":");
            expr_json(hi, out);
            span_out(span, out);
        }
        Pattern::At { name, pat, span } => {
            out.push_str(&format!("\"AtPat\",\"name\":{},\"pattern\":", jstr(name)));
            pattern_json(pat, out);
            span_out(span, out);
        }
    }
    out.push('}');
}

fn match_arm_json(a: &MatchArm, out: &mut String) {
    out.push_str("{\"node\":\"MatchArm\",\"pattern\":");
    pattern_json(&a.pattern, out);
    out.push_str(",\"guard\":");
    opt_expr_json(a.guard.as_ref(), out);
    out.push_str(",\"body\":");
    block_json(&a.body, out);
    out.push(',');
    span_fields(&a.span, out);
    out.push('}');
}

fn block_json(b: &Block, out: &mut String) {
    out.push_str("{\"node\":\"Block\",\"stmts\":[");
    for (n, s) in b.stmts.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        stmt_json(s, out);
    }
    out.push(']');
    span_out(&b.span, out);
    out.push('}');
}

fn expr_json(e: &Expr, out: &mut String) {
    out.push_str("{\"node\":");
    match e {
        Expr::Int(v, s) => {
            out.push_str(&format!("\"Int\",\"value\":{}", v));
            span_out(s, out);
        }
        Expr::Float(v, s) => {
            out.push_str(&format!("\"Float\",\"value\":{}", v));
            span_out(s, out);
        }
        Expr::Str(v, s) => {
            out.push_str(&format!("\"Str\",\"value\":{}", jstr(v)));
            span_out(s, out);
        }
        Expr::Bool(v, s) => {
            out.push_str(&format!("\"Bool\",\"value\":{}", v));
            span_out(s, out);
        }
        Expr::Null(s) => {
            out.push_str("\"Null\"");
            span_out(s, out);
        }
        Expr::Ident(name, s) => {
            out.push_str(&format!("\"Ident\",\"name\":{}", jstr(name)));
            span_out(s, out);
        }
        Expr::List(items, s) => {
            out.push_str("\"List\",\"items\":[");
            expr_list(items, out);
            out.push(']');
            span_out(s, out);
        }
        Expr::Fn(f) => {
            out.push_str("\"Fn\",\"fn\":");
            fn_proto_json(f, out);
            span_out(&f.span, out);
        }
        Expr::Unary { op, expr, span } => {
            out.push_str(&format!("\"Unary\",\"op\":\"{}\",\"expr\":", unop_str(*op)));
            expr_json(expr, out);
            span_out(span, out);
        }
        Expr::Binary { op, l, r, span } => {
            out.push_str(&format!("\"Binary\",\"op\":\"{}\",\"l\":", binop_str(*op)));
            expr_json(l, out);
            out.push_str(",\"r\":");
            expr_json(r, out);
            span_out(span, out);
        }
        Expr::Logical { op, l, r, span } => {
            out.push_str(&format!(
                "\"Logical\",\"op\":\"{}\",\"l\":",
                match op {
                    LogOp::And => "And",
                    LogOp::Or => "Or",
                }
            ));
            expr_json(l, out);
            out.push_str(",\"r\":");
            expr_json(r, out);
            span_out(span, out);
        }
        Expr::Assign {
            target,
            op,
            value,
            span,
        } => {
            out.push_str(&format!(
                "\"Assign\",\"op\":\"{}\",\"target\":",
                assignop_str(*op)
            ));
            expr_json(target, out);
            out.push_str(",\"value\":");
            expr_json(value, out);
            span_out(span, out);
        }
        Expr::Call {
            callee, args, span, ..
        } => {
            out.push_str("\"Call\",\"callee\":");
            expr_json(callee, out);
            out.push_str(",\"args\":[");
            expr_list(args, out);
            out.push(']');
            span_out(span, out);
        }
        Expr::Method {
            object,
            name,
            args,
            span,
        } => {
            out.push_str(&format!("\"Method\",\"name\":{},\"object\":", jstr(name)));
            expr_json(object, out);
            out.push_str(",\"args\":[");
            expr_list(args, out);
            out.push(']');
            span_out(span, out);
        }
        Expr::Index {
            object,
            index,
            span,
        } => {
            out.push_str("\"Index\",\"object\":");
            expr_json(object, out);
            out.push_str(",\"index\":");
            expr_json(index, out);
            span_out(span, out);
        }
        Expr::Field { object, name, span } => {
            out.push_str(&format!("\"Field\",\"name\":{},\"object\":", jstr(name)));
            expr_json(object, out);
            span_out(span, out);
        }
        Expr::New {
            class, args, span, ..
        } => {
            out.push_str(&format!("\"New\",\"class\":{},\"args\":[", jstr(class)));
            expr_list(args, out);
            out.push(']');
            span_out(span, out);
        }
        Expr::Await(inner, s) => {
            out.push_str("\"Await\",\"expr\":");
            expr_json(inner, out);
            span_out(s, out);
        }
        Expr::NamedArg { name, value, span } => {
            out.push_str(&format!("\"NamedArg\",\"name\":{},\"value\":", jstr(name)));
            expr_json(value, out);
            span_out(span, out);
        }
        Expr::Spawn { callable, span } => {
            out.push_str("\"Spawn\",\"callable\":");
            expr_json(callable, out);
            span_out(span, out);
        }
        Expr::Super { span } => {
            out.push_str("\"Super\"");
            span_out(span, out);
        }
        Expr::SuperCall {
            parent,
            method,
            args,
            span,
        } => {
            out.push_str(&format!(
                "\"SuperCall\",\"parent\":{},\"method\":{},\"args\":[",
                jstr(parent),
                opt_str_json(method.as_deref())
            ));
            expr_list(args, out);
            out.push(']');
            span_out(span, out);
        }
        Expr::If {
            cond,
            then,
            els,
            span,
        } => {
            out.push_str("\"If\",\"cond\":");
            expr_json(cond, out);
            out.push_str(",\"then\":");
            block_json(then, out);
            out.push_str(",\"els\":");
            opt_block_json(els.as_deref(), out);
            span_out(span, out);
        }
        Expr::OptField { object, name, span } => {
            out.push_str(&format!("\"OptField\",\"name\":{},\"object\":", jstr(name)));
            expr_json(object, out);
            span_out(span, out);
        }
        Expr::Coalesce { l, r, span } => {
            out.push_str("\"Coalesce\",\"l\":");
            expr_json(l, out);
            out.push_str(",\"r\":");
            expr_json(r, out);
            span_out(span, out);
        }
        Expr::Propagate(inner, s) => {
            out.push_str("\"Propagate\",\"expr\":");
            expr_json(inner, out);
            span_out(s, out);
        }
        Expr::Match {
            scrutinee,
            arms,
            span,
        } => {
            out.push_str("\"Match\",\"scrutinee\":");
            expr_json(scrutinee, out);
            out.push_str(",\"arms\":[");
            for (n, a) in arms.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                match_arm_json(a, out);
            }
            out.push(']');
            span_out(span, out);
        }
        Expr::Try {
            expr,
            catch_var,
            fallback,
            span,
        } => {
            out.push_str("\"TryExpr\",\"expr\":");
            expr_json(expr, out);
            out.push_str(",\"catch_var\":");
            out.push_str(&opt_str_json(catch_var.as_deref()));
            out.push_str(",\"fallback\":");
            expr_json(fallback, out);
            span_out(span, out);
        }
    }
    out.push('}');
}

fn unop_str(op: UnOp) -> &'static str {
    match op {
        UnOp::Neg => "Neg",
        UnOp::Not => "Not",
    }
}

fn binop_str(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "Add",
        BinOp::Sub => "Sub",
        BinOp::Mul => "Mul",
        BinOp::Div => "Div",
        BinOp::Mod => "Mod",
        BinOp::Eq => "Eq",
        BinOp::Ne => "Ne",
        BinOp::Lt => "Lt",
        BinOp::Le => "Le",
        BinOp::Gt => "Gt",
        BinOp::Ge => "Ge",
    }
}

fn assignop_str(op: AssignOp) -> &'static str {
    match op {
        AssignOp::Assign => "Assign",
        AssignOp::AddAssign => "AddAssign",
        AssignOp::SubAssign => "SubAssign",
        AssignOp::MulAssign => "MulAssign",
        AssignOp::DivAssign => "DivAssign",
        AssignOp::ModAssign => "ModAssign",
    }
}

// ------------------------------------------------------------- small helpers

fn expr_list(items: &[Expr], out: &mut String) {
    for (n, e) in items.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        expr_json(e, out);
    }
}

fn str_list(items: &[String], out: &mut String) {
    for (n, s) in items.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        out.push_str(&jstr(s));
    }
}

fn opt_str_json(v: Option<&str>) -> String {
    match v {
        Some(s) => jstr(s),
        None => "null".to_string(),
    }
}

fn opt_expr_json(e: Option<&Expr>, out: &mut String) {
    match e {
        None => out.push_str("null"),
        Some(e) => expr_json(e, out),
    }
}

fn opt_type_json(t: Option<&TypeExpr>, out: &mut String) {
    match t {
        None => out.push_str("null"),
        Some(t) => type_json(t, out),
    }
}

fn opt_block_json(b: Option<&Block>, out: &mut String) {
    match b {
        None => out.push_str("null"),
        Some(b) => block_json(b, out),
    }
}

/// Append `,"line":L,"col":C,"len":N` and leave the caller to close the node.
fn span_out(s: &Span, out: &mut String) {
    out.push(',');
    span_fields(s, out);
}
