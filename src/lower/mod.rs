//! AST lowering: the single seam between surface syntax and the backends.
//!
//! Every backend — the tree interpreter, the bytecode VM and the LLVM AOT
//! backend — consumes the AST produced here, never the parser's output
//! directly. This is what lets a *syntax* feature be written once as a
//! desugaring instead of three times as an engine feature.
//!
//! # What this pass rewrites
//!
//! Three surface nodes need a **conditional expression**, which the language does
//! not have at the engine level:
//!
//! | Surface | Lowered to |
//! |---|---|
//! | `if (c) { a } else { b }` | `let __t = null; if (c) { __t = a } else { __t = b }` |
//! | `obj?.field` | `let __o = obj; let __t = null; if (__o != null) { __t = __o.field }` |
//! | `a ?? b` | `let __t = a; if (__t == null) { __t = b }` |
//!
//! # The hoisting rule
//!
//! A rewrite produces statements that must run where the expression was. Those
//! statements are hoisted to the enclosing statement, which is only sound if
//! evaluation order is preserved. Consider
//!
//! ```spidr
//! g(h(), if (c) { a } else { b })
//! ```
//!
//! Hoisting the `if` before the call would evaluate `c`/`a`/`b` *before* `h()`,
//! changing the order of side effects. So whenever any child of a composite
//! expression needs a prelude, **every** child is spilled into a temporary in
//! source order:
//!
//! ```spidr
//! let __t0 = h();
//! let __t1 = null; if (c) { __t1 = a } else { __t1 = b }
//! g(__t0, __t1)
//! ```
//!
//! This is ANF, but only where it is needed: a statement containing none of the
//! three nodes is copied through untouched, and `lower` returns
//! `Cow::Borrowed` for a whole program that contains none of them, so existing
//! code pays nothing.
//!
//! # Control flow that must not become eager
//!
//! `and`/`or` short-circuit and return the *operand*, not a bool, so they are
//! never spilled naively. If either side needs a prelude they become:
//!
//! ```spidr
//! let __t = <left>; if (bool(__t)) { __t = <right> }   // and
//! let __t = <left>; if (not bool(__t)) { __t = <right> } // or
//! ```
//!
//! A `while` condition with a prelude becomes `while (true) { <prelude>;
//! if (not cond) { break } ... }`, so the condition is still evaluated once per
//! iteration.
//!
//! # Contract
//!
//! * **Idempotent** — a backend may be handed an already-lowered program (the VM
//!   compiles module programs through the same entry point), and lowered output
//!   contains none of the three nodes.
//! * **Span-preserving** — synthesized statements carry the span of the
//!   construct they replace, so diagnostics and stack traces still point at the
//!   source the user wrote.
//! * **Behaviour-preserving** — `tests/engine_matrix.rs` runs every construct on
//!   every engine against the expected output.

use std::borrow::Cow;

use crate::ast::{AssignOp, BinOp, Block, ClassDecl, Expr, FnProto, Program, Stmt, UnOp, Vis};
use crate::diagnostics::Span;

/// Lower a parsed program into the form the backends execute.
pub fn lower(program: &Program) -> Cow<'_, Program> {
    // The fast path: a program with no surface-only node is passed through by
    // reference, so nothing is copied and nothing can change.
    if !program_needs_lowering(program) {
        return Cow::Borrowed(program);
    }
    let mut l = Lower {
        next_temp: 0,
        current_parent: None,
        variants: std::collections::HashMap::new(),
        fns: std::collections::HashMap::new(),
        classes: std::collections::HashMap::new(),
        default_iface_methods: std::collections::HashMap::new(),
    };
    Cow::Owned(l.program(program))
}

/// Lower an owned program, cloning only if a rule fires.
pub fn lower_owned(program: Program) -> Program {
    match lower(&program) {
        Cow::Borrowed(_) => program,
        Cow::Owned(rewritten) => rewritten,
    }
}

// --------------------------------------------------------------------- scan

/// Does this program contain a node that only the lowering pass understands?
fn program_needs_lowering(p: &Program) -> bool {
    p.stmts.iter().any(stmt_needs_lowering)
}

fn is_scalar_default(e: &Expr) -> bool {
    match e {
        Expr::Int(..) | Expr::Float(..) | Expr::Str(..) | Expr::Bool(..) | Expr::Null(..) => true,
        Expr::Unary {
            op: crate::ast::UnOp::Neg,
            expr,
            ..
        } => matches!(&**expr, Expr::Int(..) | Expr::Float(..)),
        _ => false,
    }
}

fn fn_needs_lowering(f: &FnProto) -> bool {
    f.params
        .iter()
        .any(|p| p.name == "_" || p.default.as_ref().is_some_and(|d| !is_scalar_default(d)))
        || block_needs_lowering(&f.body)
}

fn stmt_needs_lowering(s: &Stmt) -> bool {
    match s {
        // `yield` is rewritten by `fn_proto`'s generator pass.
        Stmt::Yield { .. } => true,
        Stmt::Import { .. } => true,
        Stmt::Interface(i) => !i.default_methods.is_empty(),
        Stmt::Break { .. } | Stmt::Continue { .. } => false,
        // An enum always needs lowering: its declaration becomes constructor
        // functions, and a match always needs lowering into an arm chain.
        Stmt::Enum(_) => true,
        Stmt::Fn(f) => fn_needs_lowering(f),
        Stmt::Class(c) => !c.interfaces.is_empty() || c.methods.iter().any(fn_needs_lowering),
        Stmt::Let { name, value, .. } => {
            name == "_"
                || matches!(value, Some(Expr::Fn(f)) if fn_mentions_free_ident(f, name))
                || value.as_ref().map(expr_needs_lowering).unwrap_or(false)
        }
        Stmt::Const { name, value, .. } => name == "_" || expr_needs_lowering(value),
        // Both always need lowering: they expand into ordinary statements.
        Stmt::LetTuple { .. } => true,
        Stmt::If {
            cond,
            then,
            elifs,
            els,
            ..
        } => {
            expr_needs_lowering(cond)
                || block_needs_lowering(then)
                || elifs
                    .iter()
                    .any(|(c, b)| expr_needs_lowering(c) || block_needs_lowering(b))
                || els.as_deref().map(block_needs_lowering).unwrap_or(false)
        }
        Stmt::While { cond, body, .. } => expr_needs_lowering(cond) || block_needs_lowering(body),
        // `for (k, v)` must be rewritten even when nothing else needs lowering:
        // the engines only know the one-variable form, and the value binding is
        // synthesized here.
        Stmt::ForIn {
            var,
            var2,
            iter,
            body,
            ..
        } => {
            var == "_" || var2.is_some() || expr_needs_lowering(iter) || block_needs_lowering(body)
        }
        Stmt::ForC {
            init,
            cond,
            post,
            body,
            ..
        } => {
            stmt_needs_lowering(init)
                || expr_needs_lowering(cond)
                || expr_needs_lowering(post)
                || block_needs_lowering(body)
        }
        Stmt::Return { value, .. } => value.as_ref().map(expr_needs_lowering).unwrap_or(false),
        Stmt::Block(b) => block_needs_lowering(b),
        Stmt::Expr(e) => expr_needs_lowering(e),
        Stmt::Spawn { callable, .. } => expr_needs_lowering(callable),
        Stmt::Try {
            body,
            catch,
            finally,
            ..
        } => {
            block_needs_lowering(body)
                || catch
                    .as_ref()
                    .map(|c| block_needs_lowering(&c.body))
                    .unwrap_or(false)
                || finally
                    .as_deref()
                    .map(block_needs_lowering)
                    .unwrap_or(false)
        }
        Stmt::Throw { value, .. } => expr_needs_lowering(value),
    }
}

fn block_needs_lowering(b: &Block) -> bool {
    b.stmts.iter().any(stmt_needs_lowering)
}

fn expr_needs_lowering(e: &Expr) -> bool {
    match e {
        // `?.` is a first-class operation since the F-4 fix: every backend
        // implements `Expr::OptField` directly (soft read). The node itself
        // survives lowering, but its receiver may still need it.
        Expr::OptField { object, .. } => expr_needs_lowering(object),
        Expr::If { .. } | Expr::Coalesce { .. } | Expr::NamedArg { .. } => true,
        Expr::Match { .. } | Expr::Propagate(..) => true,
        // `super` is rewritten into a resolved `SuperCall`.
        Expr::Super { .. } => true,
        Expr::Int(..)
        | Expr::Float(..)
        | Expr::Str(..)
        | Expr::Bool(..)
        | Expr::Null(..)
        | Expr::Ident(..) => false,
        // An already-resolved `SuperCall` needs no further lowering.
        Expr::SuperCall { .. } => false,
        Expr::List(items, _) => items.iter().any(expr_needs_lowering),
        Expr::Fn(f) => fn_needs_lowering(f),
        Expr::Unary { expr, .. } => expr_needs_lowering(expr),
        Expr::Binary { l, r, .. } | Expr::Logical { l, r, .. } => {
            expr_needs_lowering(l) || expr_needs_lowering(r)
        }
        Expr::Assign { target, value, .. } => {
            expr_needs_lowering(target) || expr_needs_lowering(value)
        }
        Expr::Call { callee, args, .. } => {
            expr_needs_lowering(callee) || args.iter().any(expr_needs_lowering)
        }
        Expr::Method { object, args, .. } => {
            expr_needs_lowering(object) || args.iter().any(expr_needs_lowering)
        }
        Expr::Index { object, index, .. } => {
            expr_needs_lowering(object) || expr_needs_lowering(index)
        }
        Expr::Field { object, .. } => expr_needs_lowering(object),
        Expr::New { args, .. } => args.iter().any(expr_needs_lowering),
        Expr::Await(inner, _) => expr_needs_lowering(inner),
        Expr::Spawn { callable, .. } => expr_needs_lowering(callable),
    }
}

// ------------------------------------------------------------------- lowering

/// A class's parameter table: its parent class name, its own constructor's
/// parameters (if declared on this class), plus one entry per method (with the
/// leading `self` stripped). Used to reorder named-argument calls.
#[derive(Default)]
struct ClassParams {
    parent: Option<String>,
    ctor: Option<Vec<crate::ast::Param>>,
    methods: std::collections::HashMap<String, Vec<crate::ast::Param>>,
}

struct Lower {
    next_temp: usize,
    /// Top-level function name -> its parameters, in declaration order.
    /// Named-argument calls are reordered against it.
    fns: std::collections::HashMap<String, Vec<crate::ast::Param>>,
    /// Class name -> parameter table. Same purpose for `new X(...)` and
    /// `super` calls.
    classes: std::collections::HashMap<String, ClassParams>,
    /// The parent class of the class whose body is being lowered. `super`
    /// resolves against it: `super.m(...)` calls the parent's implementation
    /// of `m`, `super(...)` calls the parent's constructor.
    current_parent: Option<String>,
    /// Variant name -> payload field names, collected from the program's own
    /// `enum` declarations. A match needs the field names to bind them.
    variants: std::collections::HashMap<String, Vec<String>>,
    /// Interface name -> default method implementations.
    default_iface_methods: std::collections::HashMap<String, Vec<FnProto>>,
}

impl Lower {
    fn fresh(&mut self) -> String {
        let n = self.next_temp;
        self.next_temp += 1;
        format!("__spid3r_t{n}")
    }

    fn resolve_ctor_params(&self, class: &str) -> Option<&[crate::ast::Param]> {
        let mut cur = Some(class);
        let mut seen = std::collections::HashSet::new();
        while let Some(c) = cur {
            if !seen.insert(c) {
                return None;
            }
            let cp = self.classes.get(c)?;
            if let Some(ctor) = &cp.ctor {
                return Some(ctor);
            }
            cur = cp.parent.as_deref();
        }
        None
    }

    fn resolve_method_params(&self, class: &str, method: &str) -> Option<&[crate::ast::Param]> {
        let mut cur = Some(class);
        let mut seen = std::collections::HashSet::new();
        while let Some(c) = cur {
            if !seen.insert(c) {
                return None;
            }
            let cp = self.classes.get(c)?;
            if let Some(params) = cp.methods.get(method) {
                return Some(params);
            }
            cur = cp.parent.as_deref();
        }
        None
    }

    fn program(&mut self, p: &Program) -> Program {
        // Named-argument reorder tables: the checker has already validated the
        // names against these signatures; the reorder is purely positional.
        for s in &p.stmts {
            match s {
                Stmt::Import { path, alias, span } => {
                    let selections = alias
                        .as_deref()
                        .and_then(crate::modules::parse_import_selections);
                    let import_types = alias.is_none() || selections.is_some();
                    if let Ok(exports) = crate::modules::module_exports_of_in(
                        path,
                        &span.file,
                        span,
                        &crate::modules::default_module_dirs(),
                    ) {
                        if import_types {
                            for i in exports.interfaces {
                                if !i.default_methods.is_empty() {
                                    self.default_iface_methods
                                        .entry(i.name.clone())
                                        .or_insert_with(|| i.default_methods.clone());
                                    if let Some(sel) = &selections {
                                        for (exp, loc) in sel {
                                            if exp == &i.name && loc != &i.name {
                                                self.default_iface_methods
                                                    .entry(loc.clone())
                                                    .or_insert_with(|| i.default_methods.clone());
                                            }
                                        }
                                    }
                                }
                            }
                            for c in exports.classes {
                                let mut cp = ClassParams {
                                    parent: c.parent.clone(),
                                    ctor: None,
                                    methods: std::collections::HashMap::new(),
                                };
                                for m in &c.methods {
                                    if m.name.as_deref() == Some("new") {
                                        cp.ctor = Some(m.params.clone());
                                    } else if let Some(mn) = &m.name {
                                        let params = if m.params.first().map(|p| p.name.as_str())
                                            == Some("self")
                                        {
                                            m.params[1..].to_vec()
                                        } else {
                                            m.params.clone()
                                        };
                                        cp.methods.insert(mn.clone(), params);
                                    }
                                }
                                if let Some(sel) = &selections {
                                    for (exp, loc) in sel {
                                        if exp == &c.name && loc != &c.name {
                                            self.classes.entry(loc.clone()).or_insert_with(|| {
                                                ClassParams {
                                                    parent: cp.parent.clone(),
                                                    ctor: cp.ctor.clone(),
                                                    methods: cp.methods.clone(),
                                                }
                                            });
                                        }
                                    }
                                }
                                self.classes.entry(c.name.clone()).or_insert(cp);
                            }
                        }
                        for e in exports.enums {
                            for v in &e.variants {
                                self.variants
                                    .entry(v.name.clone())
                                    .or_insert_with(|| v.fields.clone());
                            }
                        }
                    }
                }
                Stmt::Interface(i) => {
                    if !i.default_methods.is_empty() {
                        self.default_iface_methods
                            .insert(i.name.clone(), i.default_methods.clone());
                    }
                }
                Stmt::Fn(f) => {
                    if let Some(name) = &f.name {
                        self.fns.insert(name.clone(), f.params.clone());
                    }
                }
                Stmt::Enum(e) => {
                    for v in &e.variants {
                        if !v.fields.is_empty() {
                            let params = v
                                .fields
                                .iter()
                                .map(|fname| crate::ast::Param {
                                    name: fname.clone(),
                                    ty: None,
                                    default: None,
                                    span: v.span.clone(),
                                })
                                .collect();
                            self.fns.insert(v.name.clone(), params);
                        }
                    }
                }
                Stmt::Class(c) => {
                    let mut cp = ClassParams {
                        parent: c.parent.clone(),
                        ctor: None,
                        methods: std::collections::HashMap::new(),
                    };
                    for m in &c.methods {
                        if m.name.as_deref() == Some("new") {
                            cp.ctor = Some(m.params.clone());
                        } else if let Some(mn) = &m.name {
                            let params =
                                if m.params.first().map(|p| p.name.as_str()) == Some("self") {
                                    m.params[1..].to_vec()
                                } else {
                                    m.params.clone()
                                };
                            cp.methods.insert(mn.clone(), params);
                        }
                    }
                    self.classes.insert(c.name.clone(), cp);
                }
                _ => {}
            }
        }
        let mut stmts = Vec::new();
        for s in &p.stmts {
            stmts.extend(self.stmt(s));
        }
        Program { stmts }
    }

    /// Reorder a call's arguments from named form into the callee's parameter
    /// order. Positional arguments bind first (left to right), named ones fill
    /// the remaining parameters, and parameters left unbound are omitted (the
    /// callee's constant defaults fill them). The checker has already
    /// validated names, duplicates, and ordering — anything reaching the error
    /// paths here survived a checker gap and is left unreordered so a backend
    /// reports it instead of mis-binding.
    fn reorder_named_args(
        &self,
        args: Vec<Expr>,
        params: &[crate::ast::Param],
    ) -> Option<Vec<Expr>> {
        let mut slots: Vec<Option<Expr>> = params.iter().map(|_| None).collect();
        let mut named_seen = false;
        let mut positional = 0usize;
        let mut ok = true;
        let mut extra: Vec<Expr> = Vec::new();
        for a in args {
            match a {
                Expr::NamedArg { name, value, .. } => {
                    named_seen = true;
                    let hit = params.iter().position(|p| p.name == *name);
                    match hit {
                        Some(i) if slots[i].is_none() => slots[i] = Some(*value),
                        Some(_) => ok = false, // duplicate
                        None => ok = false,    // unknown name
                    }
                }
                other => {
                    if named_seen {
                        ok = false;
                    }
                    if positional < slots.len() {
                        slots[positional] = Some(other);
                    } else {
                        extra.push(other);
                    }
                    positional += 1;
                }
            }
        }
        if !ok {
            return None; // caller keeps the original arguments
        }
        // A parameter the call did not bind takes its own constant default,
        // cloned into the slot — so the reordered call stays purely positional
        // and `new Point(y: 5)` really binds 5 to `y` (x falls back to 0).
        // The checker guarantees every unbound parameter has a default.
        let mut out: Vec<Expr> = Vec::with_capacity(params.len());
        for (slot, p) in slots.into_iter().zip(params.iter()) {
            match slot {
                Some(v) => out.push(v),
                None => match &p.default {
                    Some(d) => out.push((**d).clone()),
                    None => {
                        ok = false;
                        break;
                    }
                },
            }
        }
        if !ok {
            return None;
        }
        out.extend(extra);
        Some(out)
    }

    /// Lower one statement into one or more statements (a prelude plus itself).
    fn stmt(&mut self, s: &Stmt) -> Vec<Stmt> {
        match s {
            // `fn_proto` rewrites generator bodies before lowering them, so
            // this arm is only reached for a `yield` outside a function
            // declaration; keep the emit form so it still means something.
            Stmt::Yield { value, span } => {
                let call = Expr::Call {
                    callee: Box::new(Expr::Ident("emit".to_string(), span.clone())),
                    type_args: Vec::new(),
                    args: vec![(**value).clone()],
                    span: span.clone(),
                };
                self.stmt(&Stmt::Expr(call))
            }
            Stmt::Fn(f) => {
                let mut out = vec![Stmt::Fn(Box::new(self.fn_proto(f)))];
                out.retain(|_| true);
                out
            }
            Stmt::Class(c) => vec![Stmt::Class(Box::new(self.class_decl(c)))],
            Stmt::Enum(e) => self.enum_decl(e),
            Stmt::Interface(_)
            | Stmt::Import { .. }
            | Stmt::Break { .. }
            | Stmt::Continue { .. } => {
                vec![s.clone()]
            }
            Stmt::Let {
                vis,
                name,
                ty,
                value,
                span,
            } => {
                if name == "_" {
                    return match value {
                        Some(v) => {
                            let (value, mut pre) = self.expr(v);
                            pre.push(Stmt::Expr(value));
                            pre
                        }
                        None => Vec::new(),
                    };
                }
                match value {
                    Some(v) => {
                        let is_rec_fn = matches!(v, Expr::Fn(f) if fn_mentions_free_ident(f, name));
                        let (value, pre) = self.expr(v);
                        let mut out = pre;
                        if is_rec_fn {
                            // P4-LANG: split self-recursive `let f = fn(...) { ... f(...) ... }`
                            // into `let f = null; f = fn(...) { ... };` so every backend allocates
                            // the mutable binding cell before capturing `f`.
                            out.push(Stmt::Let {
                                vis: *vis,
                                name: name.clone(),
                                ty: None,
                                value: Some(Expr::Null(span.clone())),
                                span: span.clone(),
                            });
                            out.push(Stmt::Expr(Expr::Assign {
                                target: Box::new(Expr::Ident(name.clone(), span.clone())),
                                op: AssignOp::Assign,
                                value: Box::new(value),
                                span: span.clone(),
                            }));
                        } else {
                            out.push(Stmt::Let {
                                vis: *vis,
                                name: name.clone(),
                                ty: ty.clone(),
                                value: Some(value),
                                span: span.clone(),
                            });
                        }
                        out
                    }
                    None => vec![s.clone()],
                }
            }
            // `let (a, b) = e;` -> `let __d = e; let a = __d[0]; let b = __d[1];`
            Stmt::LetTuple {
                vis,
                names,
                value,
                span,
            } => {
                let (value, mut pre) = self.expr(value);
                let d = self.fresh();
                pre.push(let_stmt(&d, value, span.clone()));
                for (i, n) in names.iter().enumerate() {
                    let elem = Expr::Index {
                        object: Box::new(Expr::Ident(d.clone(), span.clone())),
                        index: Box::new(Expr::Int(i as i64, span.clone())),
                        span: span.clone(),
                    };
                    if n == "_" {
                        pre.push(Stmt::Expr(elem));
                    } else {
                        pre.push(Stmt::Let {
                            vis: *vis,
                            name: n.clone(),
                            ty: None,
                            value: Some(elem),
                            span: span.clone(),
                        });
                    }
                }
                pre
            }
            Stmt::Const {
                vis,
                name,
                ty,
                value,
                span,
            } => {
                let (value, mut pre) = self.expr(value);
                if name == "_" {
                    pre.push(Stmt::Expr(value));
                    return pre;
                }
                pre.push(Stmt::Const {
                    vis: *vis,
                    name: name.clone(),
                    ty: ty.clone(),
                    value,
                    span: span.clone(),
                });
                pre
            }
            Stmt::If {
                cond,
                then,
                elifs,
                els,
                span,
            } => self.if_stmt(cond, then, elifs, els.as_deref(), span),
            Stmt::While { cond, body, span } => self.while_stmt(cond, body, span),
            Stmt::ForIn {
                var,
                var2,
                iter,
                body,
                span,
            } => {
                let (iter, mut pre) = self.expr(iter);
                let body = self.block(body);
                let var = if var == "_" {
                    self.fresh()
                } else {
                    var.clone()
                };
                let var2 = var2
                    .as_ref()
                    .map(|v2| if v2 == "_" { self.fresh() } else { v2.clone() });
                // `for (k, v) in m` -> `for k in m { let v = m[k]; … }`. The
                // iterable expression is evaluated once into a temp so the
                // lookup does not repeat it.
                if let Some(ref v2) = var2 {
                    let src = self.fresh();
                    let idx = self.fresh();
                    let item = self.fresh();
                    pre.push(let_stmt(&src, iter.clone(), span.clone()));

                    let mut body_map = body.clone();
                    body_map.stmts.insert(
                        0,
                        Stmt::Let {
                            vis: Vis::Private,
                            name: v2.clone(),
                            ty: None,
                            value: Some(Expr::Index {
                                object: Box::new(Expr::Ident(src.clone(), span.clone())),
                                index: Box::new(Expr::Ident(var.clone(), span.clone())),
                                span: span.clone(),
                            }),
                            span: span.clone(),
                        },
                    );
                    let for_map = Stmt::ForIn {
                        var: var.clone(),
                        var2: None,
                        iter: Box::new(Expr::Ident(src.clone(), span.clone())),
                        body: Box::new(body_map),
                        span: span.clone(),
                    };

                    let mut body_seq = body;
                    body_seq.stmts.insert(
                        0,
                        set_local(
                            &idx,
                            Expr::Binary {
                                l: Box::new(Expr::Ident(idx.clone(), span.clone())),
                                op: BinOp::Add,
                                r: Box::new(Expr::Int(1, span.clone())),
                                span: span.clone(),
                            },
                            span,
                        ),
                    );
                    body_seq.stmts.insert(
                        0,
                        let_stmt(v2, Expr::Ident(item.clone(), span.clone()), span.clone()),
                    );
                    body_seq.stmts.insert(
                        0,
                        let_stmt(&var, Expr::Ident(idx.clone(), span.clone()), span.clone()),
                    );
                    let for_seq = Stmt::ForIn {
                        var: item,
                        var2: None,
                        iter: Box::new(Expr::Ident(src.clone(), span.clone())),
                        body: Box::new(body_seq),
                        span: span.clone(),
                    };

                    let call_type_of = Expr::Call {
                        callee: Box::new(Expr::Ident("type_of".to_string(), span.clone())),
                        type_args: Vec::new(),
                        args: vec![Expr::Ident(src.clone(), span.clone())],
                        span: span.clone(),
                    };
                    let is_map_type = Expr::Binary {
                        l: Box::new(call_type_of.clone()),
                        op: BinOp::Eq,
                        r: Box::new(Expr::Str("map".to_string(), span.clone())),
                        span: span.clone(),
                    };
                    let not_gen = Expr::Unary {
                        op: UnOp::Not,
                        expr: Box::new(Expr::Method {
                            object: Box::new(Expr::Ident(src.clone(), span.clone())),
                            name: "has".to_string(),
                            args: vec![Expr::Str("__spid3r_gen".to_string(), span.clone())],
                            span: span.clone(),
                        }),
                        span: span.clone(),
                    };
                    let is_map = Expr::Logical {
                        op: crate::ast::LogOp::And,
                        l: Box::new(is_map_type),
                        r: Box::new(not_gen),
                        span: span.clone(),
                    };
                    let is_hash_table = Expr::Binary {
                        l: Box::new(call_type_of),
                        op: BinOp::Eq,
                        r: Box::new(Expr::Str("hash_table".to_string(), span.clone())),
                        span: span.clone(),
                    };
                    let cond = Expr::Logical {
                        op: crate::ast::LogOp::Or,
                        l: Box::new(is_map),
                        r: Box::new(is_hash_table),
                        span: span.clone(),
                    };

                    pre.push(Stmt::If {
                        cond: Box::new(cond),
                        then: Box::new(Block {
                            stmts: vec![for_map],
                            span: span.clone(),
                        }),
                        elifs: Vec::new(),
                        els: Some(Box::new(Block {
                            stmts: vec![
                                let_stmt(&idx, Expr::Int(0, span.clone()), span.clone()),
                                for_seq,
                            ],
                            span: span.clone(),
                        })),
                        span: span.clone(),
                    });
                    return pre;
                }
                pre.push(Stmt::ForIn {
                    var: var.clone(),
                    var2: None,
                    iter: Box::new(iter),
                    body: Box::new(body),
                    span: span.clone(),
                });
                pre
            }
            Stmt::ForC {
                init,
                cond,
                post,
                body,
                span,
            } => self.for_c_stmt(init, cond, post, body, span),
            Stmt::Return { value, span } => match value {
                Some(v) => {
                    let (value, mut pre) = self.expr(v);
                    pre.push(Stmt::Return {
                        value: Some(value),
                        span: span.clone(),
                    });
                    pre
                }
                None => vec![s.clone()],
            },
            Stmt::Block(b) => vec![Stmt::Block(self.block(b))],
            Stmt::Expr(e) => {
                let (e, mut pre) = self.expr(e);
                pre.push(Stmt::Expr(e));
                pre
            }
            Stmt::Spawn { callable, span } => {
                let (callable, mut pre) = self.expr(callable);
                pre.push(Stmt::Spawn {
                    callable,
                    span: span.clone(),
                });
                pre
            }
            Stmt::Try {
                body,
                catch,
                finally,
                span,
            } => vec![Stmt::Try {
                body: Box::new(self.block(body)),
                catch: catch.as_ref().map(|c| {
                    Box::new(crate::ast::CatchClause {
                        name: c.name.clone(),
                        body: self.block(&c.body),
                        span: c.span.clone(),
                    })
                }),
                finally: finally.as_ref().map(|b| Box::new(self.block(b))),
                span: span.clone(),
            }],
            Stmt::Throw { value, span } => {
                let (value, mut pre) = self.expr(value);
                pre.push(Stmt::Throw {
                    value,
                    span: span.clone(),
                });
                pre
            }
        }
    }

    fn block(&mut self, b: &Block) -> Block {
        let mut stmts = Vec::new();
        for s in &b.stmts {
            stmts.extend(self.stmt(s));
        }
        Block {
            stmts,
            span: b.span.clone(),
        }
    }

    fn fn_proto(&mut self, f: &FnProto) -> FnProto {
        // A function containing `yield` becomes a generator: its body moves
        // into an `emit` closure handed to stdlib/gen.matrix, and the function
        // returns the generator object. The backends never see `yield`.
        if contains_yield(&f.body.stmts) {
            let mut body = f.body.clone();
            body.stmts = replace_yields(std::mem::take(&mut body.stmts));
            let emit = crate::ast::Param {
                name: "emit".to_string(),
                ty: None,
                default: None,
                span: f.span.clone(),
            };
            let inner = crate::ast::Expr::Fn(Box::new(FnProto {
                vis: crate::ast::Vis::Private,
                is_async: false,
                is_extern: false,
                is_variadic: false,
                name: None,
                params: vec![emit],
                ret: None,
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                body,
                span: f.span.clone(),
            }));
            let gen_call = crate::ast::Expr::Method {
                object: Box::new(crate::ast::Expr::Ident("__gen".to_string(), f.span.clone())),
                name: "gen".to_string(),
                args: vec![inner],
                span: f.span.clone(),
            };
            let wrapped = crate::ast::Stmt::Return {
                value: Some(gen_call),
                span: f.span.clone(),
            };
            let mut out = f.clone();
            for p in &mut out.params {
                if p.name == "_" {
                    p.name = self.fresh();
                }
            }
            out.body = crate::ast::Block {
                stmts: vec![wrapped],
                span: f.body.span.clone(),
            };
            return FnProto {
                body: self.block(&out.body),
                ..out
            };
        }
        let mut params = f.params.clone();
        let mut init_stmts = Vec::new();
        for p in &mut params {
            if p.name == "_" {
                p.name = self.fresh();
            }
            if let Some(d) = p.default.take() {
                if is_scalar_default(&d) {
                    p.default = Some(d);
                } else {
                    let (d_low, mut pre) = self.expr(&d);
                    let sp = p.span.clone();
                    p.default = Some(Box::new(Expr::Null(sp.clone())));
                    pre.push(Stmt::Expr(Expr::Assign {
                        target: Box::new(Expr::Ident(p.name.clone(), sp.clone())),
                        op: crate::ast::AssignOp::Assign,
                        value: Box::new(d_low),
                        span: sp.clone(),
                    }));
                    init_stmts.push(Stmt::If {
                        cond: Box::new(Expr::Binary {
                            op: crate::ast::BinOp::Eq,
                            l: Box::new(Expr::Ident(p.name.clone(), sp.clone())),
                            r: Box::new(Expr::Null(sp.clone())),
                            span: sp.clone(),
                        }),
                        then: Box::new(Block {
                            stmts: pre,
                            span: sp.clone(),
                        }),
                        elifs: Vec::new(),
                        els: None,
                        span: sp,
                    });
                }
            }
        }
        let mut body = self.block(&f.body);
        if !init_stmts.is_empty() {
            init_stmts.append(&mut body.stmts);
            body.stmts = init_stmts;
        }
        FnProto {
            params,
            body,
            ..f.clone()
        }
    }

    fn class_decl(&mut self, c: &ClassDecl) -> ClassDecl {
        // A method body may use `super`, which resolves against this class's
        // parent. The parent name is known here (the `extends` clause), so the
        // lowering can resolve `super` without the checker rewriting the AST.
        let outer_parent = self.current_parent.clone();
        self.current_parent = c.parent.clone();
        let mut raw_methods = c.methods.clone();
        for iface in &c.interfaces {
            if let Some(defaults) = self.default_iface_methods.get(iface).cloned() {
                for dm in defaults {
                    let dm_name = dm.name.clone().unwrap_or_default();
                    if !raw_methods
                        .iter()
                        .any(|m| m.name.as_deref() == Some(dm_name.as_str()))
                    {
                        raw_methods.push(dm);
                    }
                }
            }
        }
        let methods = raw_methods.iter().map(|m| self.fn_proto(m)).collect();
        self.current_parent = outer_parent;
        ClassDecl {
            methods,
            ..c.clone()
        }
    }

    /// `if` as a statement. Elif arms whose condition needs a prelude are
    /// rewritten as nested `else { <prelude>; if ... }`, because a prelude
    /// cannot sit between two arms.
    fn if_stmt(
        &mut self,
        cond: &Expr,
        then: &Block,
        elifs: &[(Expr, Block)],
        els: Option<&Block>,
        span: &Span,
    ) -> Vec<Stmt> {
        let (cond, mut pre) = self.expr(cond);
        let then = self.block(then);
        let mut lowered_elifs: Vec<(Expr, Block)> = Vec::new();
        let mut tail_els: Option<Block> = els.map(|b| self.block(b));

        for (c, b) in elifs {
            let (lc, lpre) = self.expr(c);
            let lb = self.block(b);
            if lpre.is_empty() {
                lowered_elifs.push((lc, lb));
            } else {
                // Everything after this arm nests inside the else block.
                let mut inner: Vec<Stmt> = lpre;
                inner.push(Stmt::If {
                    cond: Box::new(lc),
                    then: Box::new(lb),
                    elifs: Vec::new(),
                    els: tail_els.take().map(Box::new),
                    span: span.clone(),
                });
                tail_els = Some(Block {
                    stmts: inner,
                    span: span.clone(),
                });
            }
        }

        pre.push(Stmt::If {
            cond: Box::new(cond),
            then: Box::new(then),
            elifs: lowered_elifs,
            els: tail_els.map(Box::new),
            span: span.clone(),
        });
        pre
    }

    /// A `while` whose condition needs a prelude becomes
    /// `while (true) { <prelude>; if (not cond) { break } <body> }`, so the
    /// condition still runs once per iteration.
    fn while_stmt(&mut self, cond: &Expr, body: &Block, span: &Span) -> Vec<Stmt> {
        let (cond, pre) = self.expr(cond);
        if pre.is_empty() {
            return vec![Stmt::While {
                cond: Box::new(cond),
                body: Box::new(self.block(body)),
                span: span.clone(),
            }];
        }
        let mut stmts = pre;
        stmts.push(Stmt::If {
            cond: Box::new(Expr::Unary {
                op: UnOp::Not,
                expr: Box::new(cond),
                span: span.clone(),
            }),
            then: Box::new(Block {
                stmts: vec![Stmt::Break { span: span.clone() }],
                span: span.clone(),
            }),
            elifs: Vec::new(),
            els: None,
            span: span.clone(),
        });
        stmts.extend(self.block(body).stmts);
        vec![Stmt::While {
            cond: Box::new(Expr::Bool(true, span.clone())),
            body: Box::new(Block {
                stmts,
                span: body.span.clone(),
            }),
            span: span.clone(),
        }]
    }

    /// `for let i = …; cond; post { body }`. With preludes in the condition or
    /// the post expression this becomes the equivalent `while (true)` loop, so
    /// each part still runs at the right moment.
    fn for_c_stmt(
        &mut self,
        init: &Stmt,
        cond: &Expr,
        post: &Expr,
        body: &Block,
        span: &Span,
    ) -> Vec<Stmt> {
        let init_stmts = self.stmt(init);
        let (cond, cond_pre) = self.expr(cond);
        let (post, post_pre) = self.expr(post);
        let lowered_body = self.block(body);

        if cond_pre.is_empty() && post_pre.is_empty() {
            let mut out = init_stmts;
            out.push(Stmt::ForC {
                init: Box::new(Stmt::Block(Block {
                    stmts: Vec::new(),
                    span: span.clone(),
                })),
                cond: Box::new(cond),
                post: Box::new(post),
                body: Box::new(lowered_body),
                span: span.clone(),
            });
            return out;
        }

        let mut loop_body: Vec<Stmt> = cond_pre;
        loop_body.push(Stmt::If {
            cond: Box::new(Expr::Unary {
                op: UnOp::Not,
                expr: Box::new(cond),
                span: span.clone(),
            }),
            then: Box::new(Block {
                stmts: vec![Stmt::Break { span: span.clone() }],
                span: span.clone(),
            }),
            elifs: Vec::new(),
            els: None,
            span: span.clone(),
        });
        loop_body.extend(lowered_body.stmts);
        loop_body.extend(post_pre);
        loop_body.push(Stmt::Expr(post));

        let mut out = init_stmts;
        out.push(Stmt::While {
            cond: Box::new(Expr::Bool(true, span.clone())),
            body: Box::new(Block {
                stmts: loop_body,
                span: body.span.clone(),
            }),
            span: span.clone(),
        });
        out
    }

    /// `enum Name { A, B(x) }` → one constructor function per variant.
    ///
    /// A variant is a `map` with a `__tag` key plus one key per payload field,
    /// and the constructor is an ordinary **public** function. That choice is
    /// what makes the feature free for the engines and for the module system:
    /// `Circle(1)` is a normal call, so it works across `import` with no
    /// name-resolution step, and `match` only reads a map key.
    fn enum_decl(&mut self, e: &crate::ast::EnumDecl) -> Vec<Stmt> {
        let mut out = Vec::new();
        for v in &e.variants {
            self.variants.insert(v.name.clone(), v.fields.clone());
            let span = v.span.clone();
            let mut body: Vec<Stmt> = Vec::new();
            // let __m = map();
            body.push(Stmt::Let {
                vis: Vis::Private,
                name: "__m".to_string(),
                ty: None,
                value: Some(Expr::Call {
                    callee: Box::new(Expr::Ident("map".to_string(), span.clone())),
                    type_args: Vec::new(),
                    args: Vec::new(),
                    span: span.clone(),
                }),
                span: span.clone(),
            });
            // __m["__tag"] = "Variant";
            body.push(set_index(
                "__m",
                "__tag",
                Expr::Str(v.name.clone(), span.clone()),
                &span,
            ));
            // __m["__fields"] = ["a", "b"] — the field order travels with the
            // value, so a `match` in *another file* (which never sees this
            // declaration) can still bind payload fields by position.
            body.push(set_index(
                "__m",
                "__fields",
                Expr::List(
                    v.fields
                        .iter()
                        .map(|f| Expr::Str(f.clone(), span.clone()))
                        .collect(),
                    span.clone(),
                ),
                &span,
            ));
            for f in &v.fields {
                body.push(set_index(
                    "__m",
                    f,
                    Expr::Ident(f.clone(), span.clone()),
                    &span,
                ));
            }
            // Seal this map as a genuine enum variant (`S1`): plain maps and
            // `json_parse(...)` results never carry the sealed flag and cannot
            // spoof enum variants in `match`.
            body.push(Stmt::Expr(Expr::Method {
                object: Box::new(Expr::Ident("__m".to_string(), span.clone())),
                name: "__spid3r_seal_enum".to_string(),
                args: Vec::new(),
                span: span.clone(),
            }));
            body.push(Stmt::Return {
                value: Some(Expr::Ident("__m".to_string(), span.clone())),
                span: span.clone(),
            });
            out.push(Stmt::Fn(Box::new(FnProto {
                vis: e.vis,
                is_async: false,
                is_extern: false,
                is_variadic: false,
                name: Some(v.name.clone()),
                params: v
                    .fields
                    .iter()
                    .map(|f| crate::ast::Param {
                        name: f.clone(),
                        ty: None,
                        default: None,
                        span: span.clone(),
                    })
                    .collect(),
                ret: None,
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                body: Block {
                    stmts: body,
                    span: span.clone(),
                },
                span: span.clone(),
            })));
        }
        // Bind the enum namespace map (`const Color = map("Red", Red(), "Rgb", Rgb);`)
        // so qualified variant access (`Color.Red`, `Color.Rgb(1, 2, 3)`) works
        // identically across tree, VM, and AOT while keeping bare variant calls
        // (`Red()`, `Rgb(1, 2, 3)`) backwards compatible. Skip when a single-variant
        // newtype enum shares the enum's own name (`enum At { At(x, y) }`) so the
        // constructor function `At(...)` is not shadowed by a map.
        if !e.variants.iter().any(|v| v.name == e.name) {
            let mut map_args = Vec::with_capacity(e.variants.len() * 2);
            for v in &e.variants {
                let vspan = v.span.clone();
                map_args.push(Expr::Str(v.name.clone(), vspan.clone()));
                if v.fields.is_empty() {
                    map_args.push(Expr::Call {
                        callee: Box::new(Expr::Ident(v.name.clone(), vspan.clone())),
                        type_args: Vec::new(),
                        args: Vec::new(),
                        span: vspan,
                    });
                } else {
                    map_args.push(Expr::Ident(v.name.clone(), vspan));
                }
            }
            out.push(Stmt::Const {
                vis: e.vis,
                name: e.name.clone(),
                ty: None,
                value: Expr::Call {
                    callee: Box::new(Expr::Ident("module_namespace".to_string(), e.span.clone())),
                    type_args: Vec::new(),
                    args: map_args,
                    span: e.span.clone(),
                },
                span: e.span.clone(),
            });
        }
        out
    }

    /// `match (v) { P => body, … }` → a linear chain of guarded `if`s.
    ///
    /// ```text
    /// let __s = <scrutinee>;      // evaluated once
    /// let __t = null;             // the result
    /// let __d = false;            // "an arm already ran"
    /// if (not __d and <tag test>) { <binds>; if (<guard>) { <body>; __d = true } }
    /// …
    /// if (not __d) { throw "no match arm matched …" }
    /// ```
    ///
    /// The `__d` flag keeps the chain linear: a failed *guard* falls through to
    /// the next arm without duplicating the remaining arms into every branch.
    fn match_expr(
        &mut self,
        scrutinee: &Expr,
        arms: &[crate::ast::MatchArm],
        span: &Span,
    ) -> (Expr, Vec<Stmt>) {
        let (scrutinee, mut pre) = self.expr(scrutinee);
        let s_span = scrutinee.span().clone();
        let scrut = self.fresh();
        pre.push(let_null(&scrut, scrutinee, s_span.clone()));

        let result = self.fresh();
        pre.push(let_stmt(&result, Expr::Null(span.clone()), span.clone()));
        let done = self.fresh();
        pre.push(let_stmt(
            &done,
            Expr::Bool(false, span.clone()),
            span.clone(),
        ));

        for arm in arms {
            let base = Expr::Ident(scrut.clone(), s_span.clone());
            let (test, binds) = self.pattern_test(&arm.pattern, &base, span);
            let mut inner = binds;
            let body = self.value_block(&arm.body, &result);
            let mut guarded: Vec<Stmt> = body.stmts;
            guarded.push(set_local(&done, Expr::Bool(true, span.clone()), span));
            match &arm.guard {
                Some(g) => {
                    let (g, gpre) = self.expr(g);
                    inner.extend(gpre);
                    inner.push(Stmt::If {
                        cond: Box::new(g),
                        then: Box::new(Block {
                            stmts: guarded,
                            span: span.clone(),
                        }),
                        elifs: Vec::new(),
                        els: None,
                        span: span.clone(),
                    });
                }
                None => inner.extend(guarded),
            }
            // `not __d and <test>`: once an arm has run, later arms are skipped.
            let cond = Expr::Logical {
                op: crate::ast::LogOp::And,
                l: Box::new(Expr::Unary {
                    op: UnOp::Not,
                    expr: Box::new(Expr::Ident(done.clone(), span.clone())),
                    span: span.clone(),
                }),
                r: Box::new(test),
                span: span.clone(),
            };
            pre.push(Stmt::If {
                cond: Box::new(cond),
                then: Box::new(Block {
                    stmts: inner,
                    span: span.clone(),
                }),
                elifs: Vec::new(),
                els: None,
                span: span.clone(),
            });
        }

        pre.push(Stmt::If {
            cond: Box::new(Expr::Unary {
                op: UnOp::Not,
                expr: Box::new(Expr::Ident(done.clone(), span.clone())),
                span: span.clone(),
            }),
            then: Box::new(Block {
                stmts: vec![Stmt::Throw {
                    value: Expr::Str(
                        "no match arm matched the value (the match is not exhaustive)".to_string(),
                        span.clone(),
                    ),
                    span: span.clone(),
                }],
                span: span.clone(),
            }),
            elifs: Vec::new(),
            els: None,
            span: span.clone(),
        });

        (Expr::Ident(result, span.clone()), pre)
    }

    /// `expr?` — return the failure from the enclosing function, otherwise
    /// yield the payload.
    ///
    /// ```text
    /// let __v = <expr>;
    /// if (is_failure(__v)) { return __v; }
    /// __v.unwrap()
    /// ```
    ///
    /// Returning the container itself (not the bare error) is what makes `?`
    /// compose: an `option` propagates `none`, a `result` propagates `err(e)`.
    fn propagate(&mut self, inner: &Expr, span: &Span) -> (Expr, Vec<Stmt>) {
        let (value, mut pre) = self.expr(inner);
        let vspan = value.span().clone();
        let v = self.fresh();
        pre.push(let_null(&v, value, vspan.clone()));
        pre.push(Stmt::If {
            cond: Box::new(Expr::Call {
                callee: Box::new(Expr::Ident("is_failure".to_string(), span.clone())),
                type_args: Vec::new(),
                args: vec![Expr::Ident(v.clone(), vspan.clone())],
                span: span.clone(),
            }),
            then: Box::new(Block {
                stmts: vec![Stmt::Return {
                    value: Some(Expr::Ident(v.clone(), vspan.clone())),
                    span: span.clone(),
                }],
                span: span.clone(),
            }),
            elifs: Vec::new(),
            els: None,
            span: span.clone(),
        });
        let unwrapped = Expr::Method {
            object: Box::new(Expr::Ident(v, vspan.clone())),
            name: "unwrap".to_string(),
            args: Vec::new(),
            span: span.clone(),
        };
        (unwrapped, pre)
    }

    /// The condition a pattern imposes plus the bindings it introduces, tested
    /// against `base` (a temp holding the value).
    fn pattern_test(
        &mut self,
        p: &crate::ast::Pattern,
        base: &Expr,
        span: &Span,
    ) -> (Expr, Vec<Stmt>) {
        use crate::ast::Pattern;
        match p {
            Pattern::Wild => (Expr::Bool(true, span.clone()), Vec::new()),
            Pattern::Bind(name) => (
                Expr::Bool(true, span.clone()),
                vec![let_stmt(name, base.clone(), span.clone())],
            ),
            Pattern::Literal(lit) => (
                Expr::Binary {
                    op: BinOp::Eq,
                    l: Box::new(base.clone()),
                    r: Box::new(lit.clone()),
                    span: span.clone(),
                },
                Vec::new(),
            ),
            Pattern::Variant {
                name,
                args,
                span: vspan,
            } => {
                // `type_of(base) == "map" and base.__spid3r_is_enum("Name")`
                // Guards both non-map scrutinees and forged plain maps carrying
                // a spoofed `"__tag"` key (`S1`).
                let is_map = Expr::Binary {
                    op: BinOp::Eq,
                    l: Box::new(Expr::Call {
                        callee: Box::new(Expr::Ident("type_of".to_string(), vspan.clone())),
                        type_args: Vec::new(),
                        args: vec![base.clone()],
                        span: vspan.clone(),
                    }),
                    r: Box::new(Expr::Str("map".to_string(), vspan.clone())),
                    span: vspan.clone(),
                };
                let is_variant = Expr::Method {
                    object: Box::new(base.clone()),
                    name: "__spid3r_is_enum".to_string(),
                    args: vec![Expr::Str(name.clone(), vspan.clone())],
                    span: vspan.clone(),
                };
                let mut cond = Expr::Logical {
                    op: crate::ast::LogOp::And,
                    l: Box::new(is_map),
                    r: Box::new(is_variant),
                    span: vspan.clone(),
                };
                let fields = self.variants.get(name).cloned();
                let mut binds = Vec::new();
                // When the enum is declared in another file, its field *names*
                // are unknown here — but the constructor stored them in
                // `__fields`, so read the order at run time and index by
                // position. Without this, a cross-module match bound nothing and
                // the arm body failed with `unknown name`.
                let dynamic_fields = if fields.is_none() && !args.is_empty() {
                    let fl = self.fresh();
                    binds.push(let_null(
                        &fl,
                        Expr::Index {
                            object: Box::new(base.clone()),
                            index: Box::new(Expr::Str("__fields".to_string(), vspan.clone())),
                            span: vspan.clone(),
                        },
                        vspan.clone(),
                    ));
                    Some(fl)
                } else {
                    None
                };
                for (i, arg) in args.iter().enumerate() {
                    let key = match (&fields, &dynamic_fields) {
                        (Some(f), _) => match f.get(i) {
                            Some(name) => Expr::Str(name.clone(), vspan.clone()),
                            None => continue,
                        },
                        (None, Some(fl)) => Expr::Index {
                            object: Box::new(Expr::Ident(fl.clone(), vspan.clone())),
                            index: Box::new(Expr::Int(i as i64, vspan.clone())),
                            span: vspan.clone(),
                        },
                        (None, None) => continue,
                    };
                    let sub = Expr::Index {
                        object: Box::new(base.clone()),
                        index: Box::new(key),
                        span: vspan.clone(),
                    };
                    let (sub_cond, mut sub_binds) = self.pattern_test(arg, &sub, span);
                    binds.append(&mut sub_binds);
                    cond = Expr::Logical {
                        op: crate::ast::LogOp::And,
                        l: Box::new(cond),
                        r: Box::new(sub_cond),
                        span: vspan.clone(),
                    };
                }
                (cond, binds)
            }
        }
    }

    /// Lower an expression, returning it plus the statements that must run
    /// before it is evaluated.
    fn expr(&mut self, e: &Expr) -> (Expr, Vec<Stmt>) {
        match e {
            // A named argument never survives lowering as a value: the call
            // reorder below consumes it. Reaching this arm directly means the
            // argument was not inside a call's argument list.
            Expr::NamedArg { span, .. } => (Expr::Null(span.clone()), Vec::new()),
            Expr::If {
                cond,
                then,
                els,
                span,
            } => self.if_expr(cond, then, els.as_deref(), span),
            Expr::Coalesce { l, r, span } => self.coalesce(l, r, span),
            // `?.` is a first-class op (F-4): the node survives; only its
            // receiver is lowered here.
            Expr::OptField { object, name, span } => {
                let (object, pre) = self.expr(object);
                (
                    Expr::OptField {
                        object: Box::new(object),
                        name: name.clone(),
                        span: span.clone(),
                    },
                    pre,
                )
            }
            Expr::Match {
                scrutinee,
                arms,
                span,
            } => self.match_expr(scrutinee, arms, span),
            Expr::Propagate(inner, span) => self.propagate(inner, span),
            // A bare `super` is not a value; the checker rejects it. It is
            // passed through so the backend can report it if the checker was
            // bypassed.
            Expr::Super { span } => (Expr::Super { span: span.clone() }, Vec::new()),
            // An already-resolved `SuperCall` passes through unchanged.
            Expr::SuperCall { .. } => (e.clone(), Vec::new()),

            Expr::Int(..)
            | Expr::Float(..)
            | Expr::Str(..)
            | Expr::Bool(..)
            | Expr::Null(..)
            | Expr::Ident(..) => (e.clone(), Vec::new()),

            Expr::List(items, span) => {
                let (items, pre) = self.seq_list(items);
                (Expr::List(items, span.clone()), pre)
            }
            Expr::Fn(f) => (Expr::Fn(Box::new(self.fn_proto(f))), Vec::new()),
            Expr::Unary { op, expr, span } => {
                let (expr, pre) = self.expr(expr);
                (
                    Expr::Unary {
                        op: *op,
                        expr: Box::new(expr),
                        span: span.clone(),
                    },
                    pre,
                )
            }
            Expr::Binary { op, l, r, span } => {
                let (v, pre) = self.seq(&[l, r]);
                let mut it = v.into_iter();
                (
                    Expr::Binary {
                        op: *op,
                        l: Box::new(it.next().expect("two operands")),
                        r: Box::new(it.next().expect("two operands")),
                        span: span.clone(),
                    },
                    pre,
                )
            }
            // Short-circuiting: never spill both sides. `and`/`or` return the
            // operand value, so the temporary carries the result.
            Expr::Logical { op, l, r, span } => self.logical(*op, l, r, span),
            Expr::Assign {
                target,
                op,
                value,
                span,
            } => self.assign(target, *op, value, span),
            Expr::Call {
                callee,
                type_args,
                args,
                span,
            } => {
                // `super(args)` — the parent class's constructor.
                if let Expr::Super { .. } = &**callee {
                    // `super(...)` — reorder against the parent's constructor.
                    let args: Vec<Expr> = if args.iter().any(|a| matches!(a, Expr::NamedArg { .. }))
                    {
                        let parent = self.current_parent.clone().unwrap_or_default();
                        match self.resolve_ctor_params(&parent) {
                            Some(params) => self
                                .reorder_named_args(args.clone(), params)
                                .unwrap_or_else(|| args.clone()),
                            None => args.clone(),
                        }
                    } else {
                        args.clone()
                    };
                    let (args, pre) = self.seq_list(&args);
                    return (
                        Expr::SuperCall {
                            parent: self.current_parent.clone().unwrap_or_default(),
                            method: None,
                            args,
                            span: span.clone(),
                        },
                        pre,
                    );
                }
                // Named arguments: reorder against the callee's declared
                // parameters (the checker validated the names already).
                let args: Vec<Expr> = if args.iter().any(|a| matches!(a, Expr::NamedArg { .. })) {
                    match &**callee {
                        Expr::Ident(fname, _) => match self.fns.get(fname) {
                            Some(params) => self
                                .reorder_named_args(args.clone(), params)
                                .unwrap_or_else(|| args.clone()),
                            None => args.clone(),
                        },
                        _ => args.clone(),
                    }
                } else {
                    args.clone()
                };
                // Builtin constructors (`map`, `list`, `some`, ...) are
                // dispatched syntactically by direct `Expr::Ident` across tree,
                // VM, and AOT backends; spilling the callee into a temp
                // (`let __t = map; __t(...)`) makes it evaluate to `null`.
                if matches!(
                    &**callee,
                    Expr::Ident(n, _) if crate::value::collections::is_constructor(n)
                ) {
                    let (args, pre) = self.seq_list(&args);
                    return (
                        Expr::Call {
                            callee: callee.clone(),
                            type_args: type_args.clone(),
                            args,
                            span: span.clone(),
                        },
                        pre,
                    );
                }
                let mut parts: Vec<&Expr> = vec![callee];
                parts.extend(args.iter());
                let (v, pre) = self.seq(&parts);
                let mut it = v.into_iter();
                let callee = it.next().expect("callee");
                (
                    Expr::Call {
                        callee: Box::new(callee),
                        type_args: type_args.clone(),
                        args: it.collect(),
                        span: span.clone(),
                    },
                    pre,
                )
            }
            Expr::Method {
                object,
                name,
                args,
                span,
            } => {
                // `super.m(args)` — the parent class's implementation of `m`.
                if let Expr::Super { .. } = &**object {
                    // `super.m(...)` — reorder against the parent's method.
                    let args: Vec<Expr> = if args.iter().any(|a| matches!(a, Expr::NamedArg { .. }))
                    {
                        let parent = self.current_parent.clone().unwrap_or_default();
                        match self.resolve_method_params(&parent, name) {
                            Some(params) => self
                                .reorder_named_args(args.clone(), params)
                                .unwrap_or_else(|| args.clone()),
                            None => args.clone(),
                        }
                    } else {
                        args.clone()
                    };
                    let (args, pre) = self.seq_list(&args);
                    return (
                        Expr::SuperCall {
                            parent: self.current_parent.clone().unwrap_or_default(),
                            method: Some(name.clone()),
                            args,
                            span: span.clone(),
                        },
                        pre,
                    );
                }
                let mut parts: Vec<&Expr> = vec![object];
                parts.extend(args.iter());
                let (v, pre) = self.seq(&parts);
                let mut it = v.into_iter();
                let object = it.next().expect("object");
                (
                    Expr::Method {
                        object: Box::new(object),
                        name: name.clone(),
                        args: it.collect(),
                        span: span.clone(),
                    },
                    pre,
                )
            }
            Expr::Index {
                object,
                index,
                span,
            } => {
                let (v, pre) = self.seq(&[object, index]);
                let mut it = v.into_iter();
                (
                    Expr::Index {
                        object: Box::new(it.next().expect("object")),
                        index: Box::new(it.next().expect("index")),
                        span: span.clone(),
                    },
                    pre,
                )
            }
            Expr::Field { object, name, span } => {
                let (object, pre) = self.expr(object);
                (
                    Expr::Field {
                        object: Box::new(object),
                        name: name.clone(),
                        span: span.clone(),
                    },
                    pre,
                )
            }
            Expr::New {
                class,
                type_args,
                args,
                span,
            } => {
                let args: Vec<Expr> = if args.iter().any(|a| matches!(a, Expr::NamedArg { .. })) {
                    match self.resolve_ctor_params(class) {
                        Some(params) => self
                            .reorder_named_args(args.clone(), params)
                            .unwrap_or_else(|| args.clone()),
                        None => args.clone(),
                    }
                } else {
                    args.clone()
                };
                let (args, pre) = self.seq_list(&args);
                (
                    Expr::New {
                        class: class.clone(),
                        type_args: type_args.clone(),
                        args,
                        span: span.clone(),
                    },
                    pre,
                )
            }
            Expr::Await(inner, span) => {
                let (inner, pre) = self.expr(inner);
                (Expr::Await(Box::new(inner), span.clone()), pre)
            }
            Expr::Spawn { callable, span } => {
                let (callable, pre) = self.expr(callable);
                (
                    Expr::Spawn {
                        callable: Box::new(callable),
                        span: span.clone(),
                    },
                    pre,
                )
            }
        }
    }

    /// Lower a list of expressions that are evaluated in source order.
    ///
    /// If none of them needs a prelude, they are returned as-is (the common
    /// case, and the reason ordinary code is untouched). If any does, every one
    /// is spilled into a temporary in order, which preserves the exact sequence
    /// of side effects.
    fn seq_list(&mut self, exprs: &[Expr]) -> (Vec<Expr>, Vec<Stmt>) {
        let refs: Vec<&Expr> = exprs.iter().collect();
        self.seq(&refs)
    }

    fn seq(&mut self, exprs: &[&Expr]) -> (Vec<Expr>, Vec<Stmt>) {
        let mut lowered: Vec<(Expr, Vec<Stmt>)> = Vec::with_capacity(exprs.len());
        for e in exprs {
            lowered.push(self.expr(e));
        }
        if lowered.iter().all(|(_, p)| p.is_empty()) {
            return (lowered.into_iter().map(|(e, _)| e).collect(), Vec::new());
        }
        let mut pre = Vec::new();
        let mut out = Vec::new();
        for (e, p) in lowered {
            pre.extend(p);
            let span = e.span().clone();
            let t = self.fresh();
            pre.push(let_null(&t, e, span.clone()));
            out.push(Expr::Ident(t, span));
        }
        (out, pre)
    }

    /// `if (c) { a } else { b }` → a temporary assigned in both branches.
    fn if_expr(
        &mut self,
        cond: &Expr,
        then: &Block,
        els: Option<&Block>,
        span: &Span,
    ) -> (Expr, Vec<Stmt>) {
        let (cond, mut pre) = self.expr(cond);
        let t = self.fresh();
        pre.push(let_stmt(&t, Expr::Null(span.clone()), span.clone()));
        let then = self.value_block(then, &t);
        let els = els.map(|b| self.value_block(b, &t));
        pre.push(Stmt::If {
            cond: Box::new(cond),
            then: Box::new(then),
            elifs: Vec::new(),
            els: els.map(Box::new),
            span: span.clone(),
        });
        (Expr::Ident(t, span.clone()), pre)
    }

    /// A block whose trailing expression becomes the value of `temp`.
    /// A block that ends in `return`/`throw` needs no assignment.
    fn value_block(&mut self, b: &Block, temp: &str) -> Block {
        let mut stmts = Vec::new();
        let last = b.stmts.len().saturating_sub(1);
        for (i, s) in b.stmts.iter().enumerate() {
            if i == last {
                match s {
                    Stmt::Expr(e) => {
                        let (value, pre) = self.expr(e);
                        let span = value.span().clone();
                        stmts.extend(pre);
                        stmts.push(Stmt::Expr(Expr::Assign {
                            target: Box::new(Expr::Ident(temp.to_string(), span.clone())),
                            op: AssignOp::Assign,
                            value: Box::new(value),
                            span,
                        }));
                        continue;
                    }
                    Stmt::Block(inner) => {
                        stmts.push(Stmt::Block(self.value_block(inner, temp)));
                        continue;
                    }
                    // LANG-F2: trailing `if ... else ...` inside an `if`-expression
                    // or `match`-arm block assigns `temp` in each leaf branch.
                    Stmt::If {
                        cond,
                        then,
                        elifs,
                        els,
                        span,
                    } => {
                        let (cond, mut pre) = self.expr(cond);
                        let then = self.value_block(then, temp);
                        let mut tail_els = els.as_ref().map(|eb| self.value_block(eb, temp));
                        let mut lowered_elifs: Vec<(Expr, Block)> = Vec::new();
                        if elifs.iter().all(|(c, _)| !expr_needs_lowering(c)) {
                            for (c, eb) in elifs {
                                let (lc, _) = self.expr(c);
                                lowered_elifs.push((lc, self.value_block(eb, temp)));
                            }
                        } else {
                            for (c, eb) in elifs.iter().rev() {
                                let (lc, lpre) = self.expr(c);
                                let lb = self.value_block(eb, temp);
                                let mut inner = lpre;
                                inner.push(Stmt::If {
                                    cond: Box::new(lc),
                                    then: Box::new(lb),
                                    elifs: Vec::new(),
                                    els: tail_els.take().map(Box::new),
                                    span: span.clone(),
                                });
                                tail_els = Some(Block {
                                    stmts: inner,
                                    span: span.clone(),
                                });
                            }
                        }
                        pre.push(Stmt::If {
                            cond: Box::new(cond),
                            then: Box::new(then),
                            elifs: lowered_elifs,
                            els: tail_els.map(Box::new),
                            span: span.clone(),
                        });
                        stmts.extend(pre);
                        continue;
                    }
                    _ => {}
                }
            }
            stmts.extend(self.stmt(s));
        }
        Block {
            stmts,
            span: b.span.clone(),
        }
    }

    /// `a ?? b` — `b` is evaluated only when `a` is null.
    fn coalesce(&mut self, l: &Expr, r: &Expr, span: &Span) -> (Expr, Vec<Stmt>) {
        let (left, mut pre) = self.expr(l);
        let t = self.fresh();
        let lspan = left.span().clone();
        pre.push(let_null(&t, left, lspan.clone()));
        let (right, right_pre) = self.expr(r);
        let mut then_stmts = right_pre;
        then_stmts.push(Stmt::Expr(Expr::Assign {
            target: Box::new(Expr::Ident(t.clone(), span.clone())),
            op: AssignOp::Assign,
            value: Box::new(right),
            span: span.clone(),
        }));
        pre.push(Stmt::If {
            cond: Box::new(Expr::Binary {
                op: BinOp::Eq,
                l: Box::new(Expr::Ident(t.clone(), lspan.clone())),
                r: Box::new(Expr::Null(lspan.clone())),
                span: lspan.clone(),
            }),
            then: Box::new(Block {
                stmts: then_stmts,
                span: span.clone(),
            }),
            elifs: Vec::new(),
            els: None,
            span: span.clone(),
        });
        (Expr::Ident(t, span.clone()), pre)
    }

    /// `and`/`or` return a `bool` and evaluate the right operand only when needed.
    fn logical(
        &mut self,
        op: crate::ast::LogOp,
        l: &Expr,
        r: &Expr,
        span: &Span,
    ) -> (Expr, Vec<Stmt>) {
        let (left, left_pre) = self.expr(l);
        let (right, right_pre) = self.expr(r);
        if left_pre.is_empty() && right_pre.is_empty() {
            return (
                Expr::Logical {
                    op,
                    l: Box::new(left),
                    r: Box::new(right),
                    span: span.clone(),
                },
                Vec::new(),
            );
        }
        let t = self.fresh();
        let mut pre = left_pre;
        let lspan = left.span().clone();
        // Coerce to `bool` (`not not expr`) so lowered `and`/`or` with preludes
        // always yields a `bool`, matching `Expr::Logical` without preludes.
        let to_bool = |e: Expr, sp: Span| Expr::Unary {
            op: UnOp::Not,
            expr: Box::new(Expr::Unary {
                op: UnOp::Not,
                expr: Box::new(e),
                span: sp.clone(),
            }),
            span: sp,
        };
        pre.push(let_null(&t, to_bool(left, lspan.clone()), lspan.clone()));
        // `and` takes the right operand when the left is truthy; `or` when it is
        // falsy.
        let t_ident = Expr::Ident(t.clone(), lspan.clone());
        let cond = match op {
            crate::ast::LogOp::And => t_ident,
            crate::ast::LogOp::Or => Expr::Unary {
                op: UnOp::Not,
                expr: Box::new(t_ident),
                span: lspan,
            },
        };
        let rspan = right.span().clone();
        let mut then_stmts = right_pre;
        then_stmts.push(Stmt::Expr(Expr::Assign {
            target: Box::new(Expr::Ident(t.clone(), span.clone())),
            op: AssignOp::Assign,
            value: Box::new(to_bool(right, rspan)),
            span: span.clone(),
        }));
        pre.push(Stmt::If {
            cond: Box::new(cond),
            then: Box::new(Block {
                stmts: then_stmts,
                span: span.clone(),
            }),
            elifs: Vec::new(),
            els: None,
            span: span.clone(),
        });
        (Expr::Ident(t, span.clone()), pre)
    }

    /// Assignment evaluates its target's parts before the value, so both are
    /// lowered with the shared spill rule.
    fn assign(
        &mut self,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
        span: &Span,
    ) -> (Expr, Vec<Stmt>) {
        let (value_l, value_pre) = self.expr(value);
        if value_pre.is_empty() {
            let (target_l, target_pre) = self.expr(target);
            return (
                Expr::Assign {
                    target: Box::new(target_l),
                    op,
                    value: Box::new(value_l),
                    span: span.clone(),
                },
                target_pre,
            );
        }
        // The value needs statements: lower the target's parts first, spilling
        // them so the target is still computed before the value.
        let (target_l, target_pre) = self.expr(target);
        let mut pre = target_pre;
        pre.extend(value_pre);
        (
            Expr::Assign {
                target: Box::new(target_l),
                op,
                value: Box::new(value_l),
                span: span.clone(),
            },
            pre,
        )
    }
}

/// `name["key"] = value;`
fn set_index(name: &str, key: &str, value: Expr, span: &Span) -> Stmt {
    Stmt::Expr(Expr::Assign {
        target: Box::new(Expr::Index {
            object: Box::new(Expr::Ident(name.to_string(), span.clone())),
            index: Box::new(Expr::Str(key.to_string(), span.clone())),
            span: span.clone(),
        }),
        op: AssignOp::Assign,
        value: Box::new(value),
        span: span.clone(),
    })
}

/// `name = value;` for an existing binding.
fn set_local(name: &str, value: Expr, span: &Span) -> Stmt {
    Stmt::Expr(Expr::Assign {
        target: Box::new(Expr::Ident(name.to_string(), span.clone())),
        op: AssignOp::Assign,
        value: Box::new(value),
        span: span.clone(),
    })
}

fn let_stmt(name: &str, value: Expr, span: Span) -> Stmt {
    Stmt::Let {
        vis: Vis::Private,
        name: name.to_string(),
        ty: None,
        value: Some(value),
        span,
    }
}

/// `let name = value;` — the same as [`let_stmt`]; kept as a named alias so the
/// call sites that mean "spill this expression" read as such.
fn let_null(name: &str, value: Expr, span: Span) -> Stmt {
    let_stmt(name, value, span)
}

/// Does this statement list contain a `yield` (recursively)?
fn contains_yield(stmts: &[Stmt]) -> bool {
    stmts.iter().any(|s| match s {
        Stmt::Yield { .. } => true,
        Stmt::If {
            then, elifs, els, ..
        } => {
            contains_yield(&then.stmts)
                || elifs.iter().any(|(_, b)| contains_yield(&b.stmts))
                || els
                    .as_ref()
                    .map(|b| contains_yield(&b.stmts))
                    .unwrap_or(false)
        }
        Stmt::While { body, .. } | Stmt::ForIn { body, .. } => contains_yield(&body.stmts),
        Stmt::Block(body) => contains_yield(&body.stmts),
        Stmt::ForC { body, .. } => contains_yield(&body.stmts),
        Stmt::Try {
            body,
            catch,
            finally,
            ..
        } => {
            contains_yield(&body.stmts)
                || catch
                    .as_ref()
                    .map(|c| contains_yield(&c.body.stmts))
                    .unwrap_or(false)
                || finally
                    .as_ref()
                    .map(|b| contains_yield(&b.stmts))
                    .unwrap_or(false)
        }
        _ => false,
    })
}

/// Rewrite `yield v;` into `emit(v);` throughout a generator body.
fn replace_yields(stmts: Vec<Stmt>) -> Vec<Stmt> {
    stmts
        .into_iter()
        .map(|s| match s {
            Stmt::Yield { value, span } => Stmt::Expr(Expr::Call {
                callee: Box::new(Expr::Ident("emit".to_string(), span.clone())),
                type_args: Vec::new(),
                args: vec![*value],
                span,
            }),
            Stmt::If {
                cond,
                then,
                elifs,
                els,
                span,
            } => Stmt::If {
                cond,
                then: Box::new(crate::ast::Block {
                    stmts: replace_yields(then.stmts),
                    span: then.span,
                }),
                elifs: elifs
                    .into_iter()
                    .map(|(c, b)| {
                        (
                            c,
                            crate::ast::Block {
                                stmts: replace_yields(b.stmts),
                                span: b.span,
                            },
                        )
                    })
                    .collect(),
                els: els.map(|b| {
                    Box::new(crate::ast::Block {
                        stmts: replace_yields(b.stmts),
                        span: b.span,
                    })
                }),
                span,
            },
            Stmt::While { cond, body, span } => Stmt::While {
                cond,
                body: Box::new(crate::ast::Block {
                    stmts: replace_yields(body.stmts),
                    span: body.span,
                }),
                span,
            },
            Stmt::ForIn {
                var,
                var2,
                iter,
                body,
                span,
            } => Stmt::ForIn {
                var,
                var2,
                iter,
                body: Box::new(crate::ast::Block {
                    stmts: replace_yields(body.stmts),
                    span: body.span,
                }),
                span,
            },
            Stmt::ForC {
                init,
                cond,
                post,
                body,
                span,
            } => Stmt::ForC {
                init,
                cond,
                post,
                body: Box::new(crate::ast::Block {
                    stmts: replace_yields(body.stmts),
                    span: body.span,
                }),
                span,
            },
            Stmt::Block(b) => Stmt::Block(crate::ast::Block {
                stmts: replace_yields(b.stmts),
                span: b.span,
            }),
            other => other,
        })
        .collect()
}

/// P4-LANG: whether `f`'s body mentions `target` as an identifier not shadowed
/// by one of `f`'s own parameters.
fn fn_mentions_free_ident(f: &crate::ast::FnProto, target: &str) -> bool {
    if f.params.iter().any(|p| p.name == target) {
        return false;
    }
    stmts_mention_ident(&f.body.stmts, target)
}

fn stmts_mention_ident(stmts: &[Stmt], target: &str) -> bool {
    for s in stmts {
        match s {
            Stmt::Let { name, value, .. } => {
                if value
                    .as_ref()
                    .is_some_and(|v| expr_mentions_ident(v, target))
                {
                    return true;
                }
                if name == target {
                    return false;
                }
            }
            Stmt::Const { name, value, .. } => {
                if expr_mentions_ident(value, target) {
                    return true;
                }
                if name == target {
                    return false;
                }
            }
            Stmt::LetTuple { names, value, .. } => {
                if expr_mentions_ident(value, target) {
                    return true;
                }
                if names.iter().any(|n| n == target) {
                    return false;
                }
            }
            Stmt::Expr(e) | Stmt::Throw { value: e, .. } => {
                if expr_mentions_ident(e, target) {
                    return true;
                }
            }
            Stmt::Yield { value: e, .. } => {
                if expr_mentions_ident(e, target) {
                    return true;
                }
            }
            Stmt::Return { value: Some(e), .. } => {
                if expr_mentions_ident(e, target) {
                    return true;
                }
            }
            Stmt::If {
                cond,
                then,
                elifs,
                els,
                ..
            } => {
                if expr_mentions_ident(cond, target)
                    || stmts_mention_ident(&then.stmts, target)
                    || elifs.iter().any(|(c, b)| {
                        expr_mentions_ident(c, target) || stmts_mention_ident(&b.stmts, target)
                    })
                    || els
                        .as_ref()
                        .is_some_and(|b| stmts_mention_ident(&b.stmts, target))
                {
                    return true;
                }
            }
            Stmt::While { cond, body, .. } => {
                if expr_mentions_ident(cond, target) || stmts_mention_ident(&body.stmts, target) {
                    return true;
                }
            }
            Stmt::ForIn {
                var,
                var2,
                iter,
                body,
                ..
            } => {
                if expr_mentions_ident(iter, target) {
                    return true;
                }
                if var != target
                    && var2.as_deref() != Some(target)
                    && stmts_mention_ident(&body.stmts, target)
                {
                    return true;
                }
            }
            Stmt::ForC {
                init,
                cond,
                post,
                body,
                ..
            } => {
                if stmts_mention_ident(std::slice::from_ref(init), target)
                    || expr_mentions_ident(cond, target)
                    || expr_mentions_ident(post, target)
                    || stmts_mention_ident(&body.stmts, target)
                {
                    return true;
                }
            }
            Stmt::Try {
                body,
                catch,
                finally,
                ..
            } => {
                if stmts_mention_ident(&body.stmts, target)
                    || catch.as_ref().is_some_and(|c| {
                        c.name != target && stmts_mention_ident(&c.body.stmts, target)
                    })
                    || finally
                        .as_ref()
                        .is_some_and(|b| stmts_mention_ident(&b.stmts, target))
                {
                    return true;
                }
            }
            Stmt::Block(b) => {
                if stmts_mention_ident(&b.stmts, target) {
                    return true;
                }
            }
            Stmt::Fn(f) => {
                if f.name.as_deref() == Some(target) {
                    return false;
                }
                if fn_mentions_free_ident(f, target) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn expr_mentions_ident(e: &Expr, target: &str) -> bool {
    match e {
        Expr::Ident(n, _) => n == target,
        Expr::Unary { expr, .. } | Expr::Await(expr, _) | Expr::Propagate(expr, _) => {
            expr_mentions_ident(expr, target)
        }
        Expr::Binary { l, r, .. }
        | Expr::Logical { l, r, .. }
        | Expr::Coalesce { l, r, .. }
        | Expr::Assign {
            target: l,
            value: r,
            ..
        }
        | Expr::Index {
            object: l,
            index: r,
            ..
        } => expr_mentions_ident(l, target) || expr_mentions_ident(r, target),
        Expr::Call { callee, args, .. } => {
            expr_mentions_ident(callee, target)
                || args.iter().any(|a| expr_mentions_ident(a, target))
        }
        Expr::Method { object, args, .. } => {
            expr_mentions_ident(object, target)
                || args.iter().any(|a| expr_mentions_ident(a, target))
        }
        Expr::Field { object, .. } | Expr::OptField { object, .. } => {
            expr_mentions_ident(object, target)
        }
        Expr::List(items, _) => items.iter().any(|x| expr_mentions_ident(x, target)),
        Expr::If {
            cond, then, els, ..
        } => {
            expr_mentions_ident(cond, target)
                || stmts_mention_ident(&then.stmts, target)
                || els
                    .as_ref()
                    .is_some_and(|b| stmts_mention_ident(&b.stmts, target))
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            expr_mentions_ident(scrutinee, target)
                || arms.iter().any(|a| {
                    a.guard
                        .as_ref()
                        .is_some_and(|g| expr_mentions_ident(g, target))
                        || stmts_mention_ident(&a.body.stmts, target)
                })
        }
        Expr::New { args, .. } | Expr::SuperCall { args, .. } => {
            args.iter().any(|a| expr_mentions_ident(a, target))
        }
        Expr::Spawn { callable, .. } => expr_mentions_ident(callable, target),
        Expr::NamedArg { value, .. } => expr_mentions_ident(value, target),
        Expr::Fn(f) => fn_mentions_free_ident(f, target),
        Expr::Int(_, _)
        | Expr::Float(_, _)
        | Expr::Str(_, _)
        | Expr::Bool(_, _)
        | Expr::Null(_)
        | Expr::Super { .. } => false,
    }
}
