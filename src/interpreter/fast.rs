//! Track 5 (`TW-1` / `TW-2`) + Phase 2 (`TR-1` / `TR-2` / `TR-3`):
//! Lexical slot-resolved local frame execution, flat `RExpr` arena, thread-safe
//! monomorphic field/method inline caches, non-escaping inline closures, and
//! generation-guarded global/builtin caching for the tree-walk interpreter.
//!
//! Keeps the tree-walk oracle 100% semantics-preserving and simple to audit:
//! - Any function whose body uses only supported slot-resolvable constructs
//!   (including methods, closures with captured environments, and non-escaping
//!   local closures) executes on this fast path.
//! - Everything else (classes, imports, `const`, `try`/`throw`, `spawn`,
//!   `super`, escaping closures in the outer function) executes on the classic
//!   `Arc<FastMutex<EnvironmentData>>` path untouched.
//! - Statement-boundary budget, wall-clock, memory-limit, GC, cancellation,
//!   mutex-guard, and call-stack trace semantics match `exec_block`/`eval` 1:1.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::ast::*;
use crate::diagnostics::{Diagnostic, Phase, Span};
use crate::environment::{self, Env};
use crate::value::collections::{self, FxHashMap};
use crate::value::{ClassData, FunctionData, Value};

use super::{Flow, Interp, InterpCallbackHost, TraceCallee};

/// Index into a `ResolvedFn` or `InlineClosure` contiguous expression arena (`TR-3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ExprId(u32);

#[inline(always)]
fn resolve_fast_idx(len: usize, raw: i64) -> Option<usize> {
    let resolved = if raw < 0 { len as i64 + raw } else { raw };
    if resolved >= 0 && (resolved as usize) < len {
        Some(resolved as usize)
    } else {
        None
    }
}

/// Lock-free, ABA-free, write-once monomorphic field slot inline cache (`TR-1`).
/// Stores `(class_id, slot)` where `class_id == 0` means empty.
pub(super) struct FieldIc {
    class_id: AtomicU64,
    slot: AtomicUsize,
}

impl FieldIc {
    #[inline]
    fn new() -> Self {
        Self {
            class_id: AtomicU64::new(0),
            slot: AtomicUsize::new(0),
        }
    }

    #[inline(always)]
    fn lookup(&self, class_id: u64) -> Option<usize> {
        if self.class_id.load(Ordering::Acquire) == class_id {
            Some(self.slot.load(Ordering::Relaxed))
        } else {
            None
        }
    }

    #[inline]
    fn record(&self, class_id: u64, slot: usize) {
        if class_id == 0 || self.class_id.load(Ordering::Relaxed) != 0 {
            return;
        }
        // Only record once: store slot first, then publish class_id with Release
        // via compare_exchange so concurrent threads observe the initialized slot.
        if self.class_id.load(Ordering::Relaxed) == 0 {
            self.slot.store(slot, Ordering::Relaxed);
            let _ =
                self.class_id
                    .compare_exchange(0, class_id, Ordering::Release, Ordering::Relaxed);
        }
    }
}

/// Cached monomorphic method target (`TR-1`).
pub(super) struct MethodIcEntry {
    class_id: u64,
    class: Arc<ClassData>,
    fd: Arc<FunctionData>,
    rfn: Option<Arc<ResolvedFn>>,
}

/// Non-escaping local closure compiled directly into an enclosing `ResolvedFn` (`TR-2`).
pub(super) struct InlineClosure {
    pub(super) name: Option<String>,
    pub(super) min_arity: usize,
    pub(super) max_arity: usize,
    pub(super) num_slots: usize,
    pub(super) defaults: Vec<Option<ExprId>>,
    pub(super) exprs: Vec<RExpr>,
    pub(super) body: Vec<RStmt>,
}

pub(super) struct ResolvedFn {
    pub(super) num_slots: usize,
    pub(super) defaults: Vec<Option<ExprId>>,
    pub(super) exprs: Vec<RExpr>,
    pub(super) inline_closures: Vec<InlineClosure>,
    pub(super) body: Vec<RStmt>,
}

pub(super) enum RStmt {
    Let {
        slot: u16,
        value: Option<ExprId>,
        span: Span,
    },
    /// Statement placeholder for a non-escaping `let f = fn(...) { ... };`
    /// so budget/limit statement counts stay 1:1 with the tree oracle.
    Nop(Span),
    If {
        cond: ExprId,
        then: Vec<RStmt>,
        elifs: Vec<(ExprId, Vec<RStmt>)>,
        els: Option<Vec<RStmt>>,
        span: Span,
    },
    While {
        cond: ExprId,
        body: Vec<RStmt>,
        span: Span,
    },
    ForIn {
        slot: u16,
        iter: ExprId,
        body: Vec<RStmt>,
        span: Span,
    },
    ForC {
        init: Box<RStmt>,
        cond: ExprId,
        post: ExprId,
        body: Vec<RStmt>,
        span: Span,
    },
    Return {
        value: Option<ExprId>,
        span: Span,
    },
    Break(Span),
    Continue(Span),
    Block(Vec<RStmt>, Span),
    Expr(ExprId, Span),
}

impl RStmt {
    #[inline]
    fn span(&self) -> &Span {
        match self {
            RStmt::Let { span, .. }
            | RStmt::Nop(span)
            | RStmt::If { span, .. }
            | RStmt::While { span, .. }
            | RStmt::ForIn { span, .. }
            | RStmt::ForC { span, .. }
            | RStmt::Return { span, .. }
            | RStmt::Break(span)
            | RStmt::Continue(span)
            | RStmt::Block(_, span)
            | RStmt::Expr(_, span) => span,
        }
    }
}

pub(super) enum RExpr {
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
    NoneVal,
    Str(crate::value::ThinArcStr),
    Local(u16),
    /// Enclosing function's local slot accessed from a non-escaping inline closure (`TR-2`).
    OuterLocal(u16),
    Global(Arc<str>, Span),
    List(Vec<ExprId>, Span),
    Unary {
        op: UnOp,
        expr: ExprId,
        span: Span,
    },
    Binary {
        op: BinOp,
        l: ExprId,
        r: ExprId,
        span: Span,
    },
    Logical {
        op: LogOp,
        l: ExprId,
        r: ExprId,
    },
    AssignLocal {
        slot: u16,
        op: AssignOp,
        value: ExprId,
        span: Span,
    },
    AssignOuterLocal {
        slot: u16,
        op: AssignOp,
        value: ExprId,
        span: Span,
    },
    AssignGlobal {
        name: Arc<str>,
        op: AssignOp,
        value: ExprId,
        span: Span,
    },
    AssignIndex {
        object: ExprId,
        index: ExprId,
        op: AssignOp,
        value: ExprId,
        span: Span,
    },
    AssignField {
        object: ExprId,
        name: Arc<str>,
        op: AssignOp,
        value: ExprId,
        span: Span,
        ic: FieldIc,
    },
    Construct {
        name: Arc<str>,
        args: Vec<ExprId>,
        span: Span,
    },
    CallInlineClosure {
        cid: u16,
        args: Vec<ExprId>,
        span: Span,
    },
    Call {
        callee: ExprId,
        args: Vec<ExprId>,
        span: Span,
    },
    Method {
        object: ExprId,
        name: Arc<str>,
        args: Vec<ExprId>,
        span: Span,
        ic: OnceLock<MethodIcEntry>,
    },
    Index {
        object: ExprId,
        index: ExprId,
        span: Span,
    },
    Field {
        object: ExprId,
        name: Arc<str>,
        span: Span,
        ic: FieldIc,
    },
    OptField {
        object: ExprId,
        name: Arc<str>,
        span: Span,
    },
    New {
        class_slot: Option<u16>,
        class_name: Arc<str>,
        args: Vec<ExprId>,
        span: Span,
    },
    Await(ExprId, Span),
}

// ------------------------------------------------------------ thread-local caches

const GLOBAL_CACHE_SLOTS: usize = 64;

#[derive(Clone)]
struct GlobalCacheEntry {
    env_ptr: usize,
    name_ptr: usize,
    gen: u64,
    val: Value,
}

type ResolvedCacheEntry = (Weak<FunctionData>, Option<Arc<ResolvedFn>>);

thread_local! {
    static RESOLVED_CACHE: RefCell<FxHashMap<usize, ResolvedCacheEntry>> =
        RefCell::new(FxHashMap::default());
    static SLOT_POOL: RefCell<Vec<Vec<Value>>> = const { RefCell::new(Vec::new()) };
    static GLOBAL_CACHE: RefCell<Vec<Option<GlobalCacheEntry>>> =
        RefCell::new(vec![None; GLOBAL_CACHE_SLOTS]);
}

#[inline]
fn alloc_local_slots(n: usize) -> Vec<Value> {
    SLOT_POOL.with(|pool| {
        let mut v = pool
            .borrow_mut()
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(n.max(8)));
        v.clear();
        v.resize(n, Value::Null);
        v
    })
}

#[inline]
fn free_local_slots(mut v: Vec<Value>) {
    v.clear();
    if v.capacity() <= 256 {
        let _ = SLOT_POOL.try_with(|pool| {
            if let Ok(mut p) = pool.try_borrow_mut() {
                if p.len() < 64 {
                    p.push(v);
                }
            }
        });
    }
}

/// Clear all thread-local tree-interpreter caches before a runner/worker
/// thread exits so cached `Value`s drop while all TLS slots are still alive (`R9-9`).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn clear_thread_local_caches() {
    let _ = GLOBAL_CACHE.try_with(|cache| {
        if let Ok(mut c) = cache.try_borrow_mut() {
            for slot in c.iter_mut() {
                *slot = None;
            }
        }
    });
    let _ = SLOT_POOL.try_with(|pool| {
        if let Ok(mut p) = pool.try_borrow_mut() {
            p.clear();
        }
    });
    let _ = RESOLVED_CACHE.try_with(|cache| {
        if let Ok(mut c) = cache.try_borrow_mut() {
            c.clear();
        }
    });
}

#[inline]
fn cached_global_get(env: &Env, name: &Arc<str>) -> Option<Value> {
    let env_ptr = Arc::as_ptr(env) as usize;
    let name_ptr = name.as_ptr() as usize;
    let gen = environment::global_gen();
    let idx = ((env_ptr >> 4) ^ (name_ptr >> 3)) & (GLOBAL_CACHE_SLOTS - 1);
    let hit = GLOBAL_CACHE.with(|cache| {
        let c = cache.borrow();
        if let Some(e) = &c[idx] {
            if e.env_ptr == env_ptr && e.name_ptr == name_ptr && e.gen == gen {
                return Some(e.val.clone());
            }
        }
        None
    });
    if hit.is_some() {
        return hit;
    }
    let resolved = environment::get(env, name.as_ref())?;
    GLOBAL_CACHE.with(|cache| {
        cache.borrow_mut()[idx] = Some(GlobalCacheEntry {
            env_ptr,
            name_ptr,
            gen,
            val: resolved.clone(),
        });
    });
    Some(resolved)
}

#[inline(always)]
fn lookup_env(env: &Env, is_global: bool, name: &Arc<str>) -> Option<Value> {
    if is_global {
        cached_global_get(env, name)
    } else {
        environment::get(env, name.as_ref())
    }
}

/// Look up or build the slot-resolved representation for `fd_arc`.
/// Returns `None` if `fd_arc` uses features requiring heap `EnvironmentData`
/// frames (escaping closures in its body, classes, try/catch, spawn, super, etc.).
///
/// `TR-2`: closures with non-global captured environments (`!fd_arc.env.is_global`)
/// ARE resolved here; their free-variable lookups route through `environment::get(env, name)`
/// instead of the global-only cache.
pub(super) fn get_or_resolve(fd_arc: &Arc<FunctionData>) -> Option<Arc<ResolvedFn>> {
    let key = Arc::as_ptr(fd_arc) as usize;
    let cached = RESOLVED_CACHE.with(|cache| {
        let map = cache.borrow();
        if let Some((weak, entry)) = map.get(&key) {
            if weak.upgrade().is_some_and(|a| Arc::ptr_eq(&a, fd_arc)) {
                return Some(entry.clone());
            }
        }
        None
    });
    if let Some(entry) = cached {
        return entry;
    }
    let resolved = resolve_fn(&fd_arc.proto).map(Arc::new);
    RESOLVED_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if map.len() > 2048 {
            map.clear();
        }
        map.insert(key, (Arc::downgrade(fd_arc), resolved.clone()));
    });
    resolved
}

// ------------------------------------------------------------ lexical resolver

#[derive(Clone, Copy)]
enum Binding {
    Slot(u16),
    InlineClosure(u16),
}

struct Resolver<'a> {
    scopes: Vec<Vec<(String, Binding)>>,
    outer_scopes: Option<&'a [Vec<(String, Binding)>]>,
    next_slot: u16,
    exprs: Vec<RExpr>,
    inline_closures: Vec<InlineClosure>,
}

impl<'a> Resolver<'a> {
    fn new(outer_scopes: Option<&'a [Vec<(String, Binding)>]>) -> Self {
        Self {
            scopes: vec![Vec::new()],
            outer_scopes,
            next_slot: 0,
            exprs: Vec::new(),
            inline_closures: Vec::new(),
        }
    }

    #[inline]
    fn push_expr(&mut self, expr: RExpr) -> Option<ExprId> {
        let id = u32::try_from(self.exprs.len()).ok()?;
        self.exprs.push(expr);
        Some(ExprId(id))
    }

    fn declare(&mut self, name: &str) -> Option<u16> {
        let slot = self.next_slot;
        self.next_slot = self.next_slot.checked_add(1)?;
        self.scopes
            .last_mut()?
            .push((name.to_string(), Binding::Slot(slot)));
        Some(slot)
    }

    fn declare_inline_closure(&mut self, name: &str, cid: u16) -> Option<()> {
        self.scopes
            .last_mut()?
            .push((name.to_string(), Binding::InlineClosure(cid)));
        Some(())
    }

    fn lookup_local(&self, name: &str) -> Option<Binding> {
        for scope in self.scopes.iter().rev() {
            for (n, b) in scope.iter().rev() {
                if n == name {
                    return Some(*b);
                }
            }
        }
        None
    }

    fn lookup_outer(&self, name: &str) -> Option<Binding> {
        let outer = self.outer_scopes?;
        for scope in outer.iter().rev() {
            for (n, b) in scope.iter().rev() {
                if n == name {
                    return Some(*b);
                }
            }
        }
        None
    }

    fn resolve_block(&mut self, stmts: &[Stmt], push_scope: bool) -> Option<Vec<RStmt>> {
        if push_scope {
            self.scopes.push(Vec::new());
        }
        let mut out = Vec::with_capacity(stmts.len());
        for s in stmts {
            out.push(self.resolve_stmt(s)?);
        }
        if push_scope {
            self.scopes.pop();
        }
        Some(out)
    }

    fn resolve_inline_closure(&mut self, proto: &FnProto) -> Option<u16> {
        if self.outer_scopes.is_some() || proto.is_async {
            return None;
        }
        let mut r = Resolver::new(Some(&self.scopes));
        let mut defaults = Vec::with_capacity(proto.params.len());
        for p in &proto.params {
            r.declare(&p.name)?;
            defaults.push(match &p.default {
                Some(d) => Some(r.resolve_expr(d)?),
                None => None,
            });
        }
        let body = r.resolve_block(&proto.body.stmts, false)?;
        let cid = u16::try_from(self.inline_closures.len()).ok()?;
        self.inline_closures.push(InlineClosure {
            name: proto.name.clone(),
            min_arity: proto.min_arity(),
            max_arity: proto.params.len(),
            num_slots: r.next_slot as usize,
            defaults,
            exprs: r.exprs,
            body,
        });
        Some(cid)
    }

    fn resolve_stmt(&mut self, s: &Stmt) -> Option<RStmt> {
        match s {
            Stmt::Let {
                name,
                value,
                vis,
                span,
                ..
            } => {
                if *vis == Vis::Public {
                    return None;
                }
                if let Some(Expr::Fn(proto)) = value {
                    // Non-escaping local closure candidate (`TR-2`): resolve its body
                    // against the current outer scopes, then bind `name` as an inline
                    // closure. Any non-call reference to `name` later in the function
                    // causes `resolve_expr` to return `None`, falling back cleanly to
                    // the classic `EnvironmentData` interpreter.
                    let cid = self.resolve_inline_closure(proto)?;
                    self.declare_inline_closure(name, cid)?;
                    return Some(RStmt::Nop(span.clone()));
                }
                let rval = match value {
                    Some(e) => Some(self.resolve_expr(e)?),
                    None => None,
                };
                let slot = self.declare(name)?;
                Some(RStmt::Let {
                    slot,
                    value: rval,
                    span: span.clone(),
                })
            }
            Stmt::If {
                cond,
                then,
                elifs,
                els,
                span,
            } => {
                let rcond = self.resolve_expr(cond)?;
                let rthen = self.resolve_block(&then.stmts, true)?;
                let mut relifs = Vec::with_capacity(elifs.len());
                for (ec, eb) in elifs {
                    relifs.push((self.resolve_expr(ec)?, self.resolve_block(&eb.stmts, true)?));
                }
                let rels = match els {
                    Some(eb) => Some(self.resolve_block(&eb.stmts, true)?),
                    None => None,
                };
                Some(RStmt::If {
                    cond: rcond,
                    then: rthen,
                    elifs: relifs,
                    els: rels,
                    span: span.clone(),
                })
            }
            Stmt::While {
                cond, body, span, ..
            } => Some(RStmt::While {
                cond: self.resolve_expr(cond)?,
                body: self.resolve_block(&body.stmts, true)?,
                span: span.clone(),
            }),
            Stmt::ForIn {
                var,
                var2: None,
                iter,
                body,
                span,
                ..
            } => {
                let riter = self.resolve_expr(iter)?;
                self.scopes.push(Vec::new());
                let slot = self.declare(var)?;
                let rbody = self.resolve_block(&body.stmts, false)?;
                self.scopes.pop();
                Some(RStmt::ForIn {
                    slot,
                    iter: riter,
                    body: rbody,
                    span: span.clone(),
                })
            }
            Stmt::ForC {
                init,
                cond,
                post,
                body,
                span,
                ..
            } => {
                self.scopes.push(Vec::new());
                let rinit = Box::new(self.resolve_stmt(init)?);
                let rcond = self.resolve_expr(cond)?;
                let rpost = self.resolve_expr(post)?;
                let rbody = self.resolve_block(&body.stmts, true)?;
                self.scopes.pop();
                Some(RStmt::ForC {
                    init: rinit,
                    cond: rcond,
                    post: rpost,
                    body: rbody,
                    span: span.clone(),
                })
            }
            Stmt::Return { value, span } => {
                let rval = match value {
                    Some(e) => Some(self.resolve_expr(e)?),
                    None => None,
                };
                Some(RStmt::Return {
                    value: rval,
                    span: span.clone(),
                })
            }
            Stmt::Break { span, .. } => Some(RStmt::Break(span.clone())),
            Stmt::Continue { span, .. } => Some(RStmt::Continue(span.clone())),
            Stmt::Block(b) => Some(RStmt::Block(
                self.resolve_block(&b.stmts, true)?,
                b.span.clone(),
            )),
            Stmt::Expr(e) => Some(RStmt::Expr(self.resolve_expr(e)?, e.span().clone())),
            _ => None,
        }
    }

    fn resolve_expr(&mut self, e: &Expr) -> Option<ExprId> {
        let rexpr = match e {
            Expr::Int(i, _) => RExpr::Int(*i),
            Expr::Float(f, _) => RExpr::Float(*f),
            Expr::Bool(b, _) => RExpr::Bool(*b),
            Expr::Null(_) => RExpr::Null,
            Expr::Str(s, _) => RExpr::Str(crate::value::ThinArcStr::from(s.as_str())),
            Expr::Ident(name, span) => {
                if name == "none" {
                    RExpr::NoneVal
                } else if let Some(b) = self.lookup_local(name) {
                    match b {
                        Binding::Slot(slot) => RExpr::Local(slot),
                        // Inline closure used as a first-class value -> escapes; bail out.
                        Binding::InlineClosure(_) => return None,
                    }
                } else if let Some(b) = self.lookup_outer(name) {
                    match b {
                        Binding::Slot(slot) => RExpr::OuterLocal(slot),
                        Binding::InlineClosure(_) => return None,
                    }
                } else {
                    RExpr::Global(Arc::from(name.as_str()), span.clone())
                }
            }
            Expr::List(items, span) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(self.resolve_expr(it)?);
                }
                RExpr::List(out, span.clone())
            }
            Expr::Unary { op, expr, span } => RExpr::Unary {
                op: *op,
                expr: self.resolve_expr(expr)?,
                span: span.clone(),
            },
            Expr::Binary { op, l, r, span } => RExpr::Binary {
                op: *op,
                l: self.resolve_expr(l)?,
                r: self.resolve_expr(r)?,
                span: span.clone(),
            },
            Expr::Logical { op, l, r, .. } => RExpr::Logical {
                op: *op,
                l: self.resolve_expr(l)?,
                r: self.resolve_expr(r)?,
            },
            Expr::Assign {
                target,
                op,
                value,
                span,
            } => {
                let rval = self.resolve_expr(value)?;
                match &**target {
                    Expr::Ident(name, _) => {
                        if let Some(b) = self.lookup_local(name) {
                            match b {
                                Binding::Slot(slot) => RExpr::AssignLocal {
                                    slot,
                                    op: *op,
                                    value: rval,
                                    span: span.clone(),
                                },
                                // Reassigning an inline closure binding -> bail out.
                                Binding::InlineClosure(_) => return None,
                            }
                        } else if let Some(b) = self.lookup_outer(name) {
                            match b {
                                Binding::Slot(slot) => RExpr::AssignOuterLocal {
                                    slot,
                                    op: *op,
                                    value: rval,
                                    span: span.clone(),
                                },
                                Binding::InlineClosure(_) => return None,
                            }
                        } else {
                            RExpr::AssignGlobal {
                                name: Arc::from(name.as_str()),
                                op: *op,
                                value: rval,
                                span: span.clone(),
                            }
                        }
                    }
                    Expr::Index { object, index, .. } => RExpr::AssignIndex {
                        object: self.resolve_expr(object)?,
                        index: self.resolve_expr(index)?,
                        op: *op,
                        value: rval,
                        span: span.clone(),
                    },
                    Expr::Field { object, name, .. } => RExpr::AssignField {
                        object: self.resolve_expr(object)?,
                        name: Arc::from(name.as_str()),
                        op: *op,
                        value: rval,
                        span: span.clone(),
                        ic: FieldIc::new(),
                    },
                    _ => return None,
                }
            }
            Expr::Call {
                callee, args, span, ..
            } => {
                let mut rargs = Vec::with_capacity(args.len());
                for a in args {
                    rargs.push(self.resolve_expr(a)?);
                }
                if let Expr::Ident(name, _) = &**callee {
                    if let Some(Binding::InlineClosure(cid)) = self.lookup_local(name) {
                        if self.outer_scopes.is_some() {
                            return None;
                        }
                        return self.push_expr(RExpr::CallInlineClosure {
                            cid,
                            args: rargs,
                            span: span.clone(),
                        });
                    }
                    if self.lookup_local(name).is_none()
                        && self.lookup_outer(name).is_none()
                        && collections::is_constructor(name)
                    {
                        return self.push_expr(RExpr::Construct {
                            name: Arc::from(name.as_str()),
                            args: rargs,
                            span: span.clone(),
                        });
                    }
                }
                RExpr::Call {
                    callee: self.resolve_expr(callee)?,
                    args: rargs,
                    span: span.clone(),
                }
            }
            Expr::Method {
                object,
                name,
                args,
                span,
            } => {
                let mut rargs = Vec::with_capacity(args.len());
                for a in args {
                    rargs.push(self.resolve_expr(a)?);
                }
                RExpr::Method {
                    object: self.resolve_expr(object)?,
                    name: Arc::from(name.as_str()),
                    args: rargs,
                    span: span.clone(),
                    ic: OnceLock::new(),
                }
            }
            Expr::Index {
                object,
                index,
                span,
            } => RExpr::Index {
                object: self.resolve_expr(object)?,
                index: self.resolve_expr(index)?,
                span: span.clone(),
            },
            Expr::Field { object, name, span } => RExpr::Field {
                object: self.resolve_expr(object)?,
                name: Arc::from(name.as_str()),
                span: span.clone(),
                ic: FieldIc::new(),
            },
            Expr::OptField { object, name, span } => RExpr::OptField {
                object: self.resolve_expr(object)?,
                name: Arc::from(name.as_str()),
                span: span.clone(),
            },
            Expr::New {
                class, args, span, ..
            } => {
                let mut rargs = Vec::with_capacity(args.len());
                for a in args {
                    rargs.push(self.resolve_expr(a)?);
                }
                let class_slot = match self.lookup_local(class) {
                    Some(Binding::Slot(s)) => Some(s),
                    Some(Binding::InlineClosure(_)) => return None,
                    None => {
                        // If a local class was captured from an outer function, fall back.
                        if self.lookup_outer(class).is_some() {
                            return None;
                        }
                        None
                    }
                };
                RExpr::New {
                    class_slot,
                    class_name: Arc::from(class.as_str()),
                    args: rargs,
                    span: span.clone(),
                }
            }
            Expr::Await(inner, span) => RExpr::Await(self.resolve_expr(inner)?, span.clone()),
            _ => return None,
        };
        self.push_expr(rexpr)
    }
}

fn resolve_fn(proto: &FnProto) -> Option<ResolvedFn> {
    let mut r = Resolver::new(None);
    let mut defaults = Vec::with_capacity(proto.params.len());
    for p in &proto.params {
        r.declare(&p.name)?;
        defaults.push(match &p.default {
            Some(d) => Some(r.resolve_expr(d)?),
            None => None,
        });
    }
    let body = r.resolve_block(&proto.body.stmts, false)?;
    Some(ResolvedFn {
        num_slots: r.next_slot as usize,
        defaults,
        exprs: r.exprs,
        inline_closures: r.inline_closures,
        body,
    })
}

// ------------------------------------------------------------ slot executor

struct FastSlots<'a> {
    vals: &'a mut [Value],
    pending: Option<(u16, String)>,
    is_global: bool,
}

impl<'a> FastSlots<'a> {
    #[inline(always)]
    fn new(vals: &'a mut [Value], is_global: bool) -> Self {
        FastSlots {
            vals,
            pending: None,
            is_global,
        }
    }

    #[inline(always)]
    fn is_pending(&self, slot: u16) -> bool {
        self.pending.as_ref().is_some_and(|&(s, _)| s == slot)
    }

    #[inline(always)]
    fn flush(&mut self) {
        if let Some((slot, buf)) = self.pending.take() {
            self.vals[slot as usize] = Value::Str(crate::value::ThinArcStr::from(buf.as_str()));
        }
    }

    #[inline(always)]
    fn flush_if(&mut self, slot: u16) {
        if self.pending.as_ref().is_some_and(|&(s, _)| s == slot) {
            self.flush();
        }
    }

    #[inline(always)]
    fn clear_if(&mut self, slot: u16) {
        if self.pending.as_ref().is_some_and(|&(s, _)| s == slot) {
            self.pending = None;
        }
    }

    #[inline(always)]
    fn get(&mut self, slot: u16) -> Value {
        self.flush_if(slot);
        self.vals[slot as usize].clone()
    }

    #[inline(always)]
    fn set(&mut self, slot: u16, v: Value) {
        self.clear_if(slot);
        self.vals[slot as usize] = v;
    }

    #[inline(always)]
    fn is_str(&self, slot: u16) -> bool {
        self.pending.as_ref().is_some_and(|&(ps, _)| ps == slot)
            || matches!(self.vals[slot as usize], Value::Str(_))
    }

    #[inline(always)]
    fn try_append_str(&mut self, slot: u16, rhs: &str) -> Result<bool, String> {
        if let Some((ps, ref mut buf)) = self.pending {
            if ps == slot {
                crate::budget::append_string_checked(buf, rhs)?;
                return Ok(true);
            }
        }
        if let Value::Str(cur) = &self.vals[slot as usize] {
            let cur_s = cur.clone();
            self.flush();
            let buf = crate::budget::concat_strings_checked(cur_s.as_ref(), rhs)?;
            self.pending = Some((slot, buf));
            return Ok(true);
        }
        Ok(false)
    }

    #[inline(always)]
    fn try_append_strs(
        &mut self,
        slot: u16,
        parts: &[crate::value::ThinArcStr],
    ) -> Result<bool, String> {
        if let Some((ps, ref mut buf)) = self.pending {
            if ps == slot {
                let orig_len = buf.len();
                for p in parts {
                    if let Err(e) = crate::budget::append_string_checked(buf, p.as_ref()) {
                        buf.truncate(orig_len);
                        return Err(e);
                    }
                }
                return Ok(true);
            }
        }
        if let Value::Str(cur) = &self.vals[slot as usize] {
            let cur_s = cur.clone();
            self.flush();
            let total_extra: usize = parts.iter().map(|p| p.len()).sum();
            let mut buf = String::with_capacity(cur_s.len().saturating_add(total_extra));
            crate::budget::append_string_checked(&mut buf, cur_s.as_ref())?;
            for p in parts {
                crate::budget::append_string_checked(&mut buf, p.as_ref())?;
            }
            self.pending = Some((slot, buf));
            return Ok(true);
        }
        Ok(false)
    }
}

/// Execution context referencing the active flat expression arena and optional
/// enclosing frame (for non-escaping inline closures).
struct ExecCtx<'a> {
    exprs: &'a [RExpr],
    closures: &'a [InlineClosure],
    outer: Option<&'a mut [Value]>,
}

fn rexpr_writes_local(exprs: &[RExpr], id: ExprId, slot: u16) -> bool {
    match &exprs[id.0 as usize] {
        RExpr::Int(_)
        | RExpr::Float(_)
        | RExpr::Bool(_)
        | RExpr::Null
        | RExpr::NoneVal
        | RExpr::Str(_)
        | RExpr::Local(_)
        | RExpr::OuterLocal(_)
        | RExpr::Global(_, _) => false,
        RExpr::AssignLocal { slot: s, value, .. } => {
            *s == slot || rexpr_writes_local(exprs, *value, slot)
        }
        RExpr::AssignOuterLocal { value, .. } | RExpr::AssignGlobal { value, .. } => {
            rexpr_writes_local(exprs, *value, slot)
        }
        RExpr::AssignIndex {
            object,
            index,
            value,
            ..
        } => {
            rexpr_writes_local(exprs, *object, slot)
                || rexpr_writes_local(exprs, *index, slot)
                || rexpr_writes_local(exprs, *value, slot)
        }
        RExpr::AssignField { object, value, .. } => {
            rexpr_writes_local(exprs, *object, slot) || rexpr_writes_local(exprs, *value, slot)
        }
        RExpr::Unary { expr, .. } | RExpr::Await(expr, _) => rexpr_writes_local(exprs, *expr, slot),
        RExpr::Binary { l, r, .. } | RExpr::Logical { l, r, .. } => {
            rexpr_writes_local(exprs, *l, slot) || rexpr_writes_local(exprs, *r, slot)
        }
        RExpr::Index { object, index, .. } => {
            rexpr_writes_local(exprs, *object, slot) || rexpr_writes_local(exprs, *index, slot)
        }
        RExpr::Field { object, .. } | RExpr::OptField { object, .. } => {
            rexpr_writes_local(exprs, *object, slot)
        }
        RExpr::List(items, _)
        | RExpr::Construct { args: items, .. }
        | RExpr::New { args: items, .. } => {
            items.iter().any(|&it| rexpr_writes_local(exprs, it, slot))
        }
        // Calling an inline closure may mutate outer slots via `AssignOuterLocal`.
        RExpr::CallInlineClosure { .. } => true,
        RExpr::Call { callee, args, .. } => {
            rexpr_writes_local(exprs, *callee, slot)
                || args.iter().any(|&a| rexpr_writes_local(exprs, a, slot))
        }
        RExpr::Method { object, args, .. } => {
            rexpr_writes_local(exprs, *object, slot)
                || args.iter().any(|&a| rexpr_writes_local(exprs, a, slot))
        }
    }
}

impl Interp {
    pub(super) fn exec_resolved_fn(
        &self,
        fd: &FunctionData,
        rfn: &ResolvedFn,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        if args.len() < fd.proto.min_arity() || args.len() > fd.proto.params.len() {
            let (min, max) = (fd.proto.min_arity(), fd.proto.params.len());
            let want = if min == max {
                format!("{} argument(s)", max)
            } else {
                format!("{} to {} argument(s)", min, max)
            };
            return Err(self.rt(
                span,
                format!(
                    "{} expects {}, got {}",
                    fd.proto.name.as_deref().unwrap_or("fn"),
                    want,
                    args.len()
                ),
            ));
        }
        let is_global = fd.env.with_ref(|e| e.is_global);
        let mut slots_vec = alloc_local_slots(rfn.num_slots);
        let argc = args.len();
        for (i, v) in args.into_iter().enumerate() {
            slots_vec[i] = v;
        }
        let mut slots = FastSlots::new(&mut slots_vec, is_global);
        let mut ctx = ExecCtx {
            exprs: &rfn.exprs,
            closures: &rfn.inline_closures,
            outer: None,
        };
        for (i, def) in rfn.defaults.iter().enumerate().skip(argc) {
            if let Some(d) = *def {
                match self.eval_r(&mut ctx, d, &mut slots, &self.globals) {
                    Ok(v) => slots.set(i as u16, v),
                    Err(e) => {
                        drop(slots);
                        free_local_slots(slots_vec);
                        return Err(e);
                    }
                }
            }
        }
        let mark = self.guard_mark();
        let mut poll = 0u32;
        let flow = self.exec_r_block(&mut ctx, &rfn.body, &mut slots, &fd.env, &mut poll);
        drop(slots);
        self.release_guards(mark);
        free_local_slots(slots_vec);
        match flow {
            Flow::Value(v) => Ok(v),
            Flow::Return(v) => Ok(v),
            Flow::Break => Err(self.rt(span, "break outside a loop")),
            Flow::Continue => Err(self.rt(span, "continue outside a loop")),
            Flow::Error(d) => Err(Flow::Error(d)),
            Flow::Fatal(d) => Err(Flow::Fatal(d)),
        }
    }

    pub(super) fn exec_resolved_fn_1(
        &self,
        fd: &FunctionData,
        rfn: &ResolvedFn,
        arg0: Value,
        span: &Span,
    ) -> Result<Value, Flow> {
        if 1 < fd.proto.min_arity() || fd.proto.params.is_empty() {
            return self.exec_resolved_fn(fd, rfn, vec![arg0], span);
        }
        let is_global = fd.env.with_ref(|e| e.is_global);
        let mut slots_vec = alloc_local_slots(rfn.num_slots);
        slots_vec[0] = arg0;
        let mut slots = FastSlots::new(&mut slots_vec, is_global);
        let mut ctx = ExecCtx {
            exprs: &rfn.exprs,
            closures: &rfn.inline_closures,
            outer: None,
        };
        for (i, def) in rfn.defaults.iter().enumerate().skip(1) {
            if let Some(d) = *def {
                match self.eval_r(&mut ctx, d, &mut slots, &self.globals) {
                    Ok(v) => slots.set(i as u16, v),
                    Err(e) => {
                        drop(slots);
                        free_local_slots(slots_vec);
                        return Err(e);
                    }
                }
            }
        }
        let mark = self.guard_mark();
        let mut poll = 0u32;
        let flow = self.exec_r_block(&mut ctx, &rfn.body, &mut slots, &fd.env, &mut poll);
        drop(slots);
        self.release_guards(mark);
        free_local_slots(slots_vec);
        match flow {
            Flow::Value(v) => Ok(v),
            Flow::Return(v) => Ok(v),
            Flow::Break => Err(self.rt(span, "break outside a loop")),
            Flow::Continue => Err(self.rt(span, "continue outside a loop")),
            Flow::Error(d) => Err(Flow::Error(d)),
            Flow::Fatal(d) => Err(Flow::Fatal(d)),
        }
    }

    /// Execute a resolved class method with `recv` bound to slot 0 and `args` to slots `1..`,
    /// avoiding a second `Vec<Value>` allocation (`TR-1`).
    pub(super) fn exec_resolved_fn_with_self(
        &self,
        fd: &FunctionData,
        rfn: &ResolvedFn,
        recv: Value,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        let total = args.len() + 1;
        if total < fd.proto.min_arity() || total > fd.proto.params.len() {
            let (min, max) = (fd.proto.min_arity(), fd.proto.params.len());
            let want = if min == max {
                format!("{} argument(s)", max.saturating_sub(1))
            } else {
                format!(
                    "{} to {} argument(s)",
                    min.saturating_sub(1),
                    max.saturating_sub(1)
                )
            };
            return Err(self.rt(
                span,
                format!(
                    "method {} expects {}, got {}",
                    fd.proto.name.as_deref().unwrap_or("fn"),
                    want,
                    args.len()
                ),
            ));
        }
        let is_global = fd.env.with_ref(|e| e.is_global);
        let mut slots_vec = alloc_local_slots(rfn.num_slots);
        slots_vec[0] = recv;
        for (i, v) in args.into_iter().enumerate() {
            slots_vec[i + 1] = v;
        }
        let mut slots = FastSlots::new(&mut slots_vec, is_global);
        let mut ctx = ExecCtx {
            exprs: &rfn.exprs,
            closures: &rfn.inline_closures,
            outer: None,
        };
        for (i, def) in rfn.defaults.iter().enumerate().skip(total) {
            if let Some(d) = *def {
                match self.eval_r(&mut ctx, d, &mut slots, &self.globals) {
                    Ok(v) => slots.set(i as u16, v),
                    Err(e) => {
                        drop(slots);
                        free_local_slots(slots_vec);
                        return Err(e);
                    }
                }
            }
        }
        let mark = self.guard_mark();
        let mut poll = 0u32;
        let flow = self.exec_r_block(&mut ctx, &rfn.body, &mut slots, &fd.env, &mut poll);
        drop(slots);
        self.release_guards(mark);
        free_local_slots(slots_vec);
        match flow {
            Flow::Value(v) => Ok(v),
            Flow::Return(v) => Ok(v),
            Flow::Break => Err(self.rt(span, "break outside a loop")),
            Flow::Continue => Err(self.rt(span, "continue outside a loop")),
            Flow::Error(d) => Err(Flow::Error(d)),
            Flow::Fatal(d) => Err(Flow::Fatal(d)),
        }
    }

    /// Execute a non-escaping inline closure directly against the enclosing frame's
    /// live slots (`TR-2`), preserving arity checks, call depth, error traces,
    /// budget/limits, and mutex-guard release.
    fn exec_inline_closure(
        &self,
        ic: &InlineClosure,
        args: &[ExprId],
        outer_ctx: &mut ExecCtx<'_>,
        outer_slots: &mut FastSlots<'_>,
        env: &Env,
        span: &Span,
    ) -> Result<Value, Flow> {
        let argc = args.len();
        if argc < ic.min_arity || argc > ic.max_arity {
            let want = if ic.min_arity == ic.max_arity {
                format!("{} argument(s)", ic.max_arity)
            } else {
                format!("{} to {} argument(s)", ic.min_arity, ic.max_arity)
            };
            return Err(self.rt(
                span,
                format!(
                    "{} expects {}, got {}",
                    ic.name.as_deref().unwrap_or("fn"),
                    want,
                    argc
                ),
            ));
        }
        let mut inner_slots_vec = alloc_local_slots(ic.num_slots);
        for (i, &aid) in args.iter().enumerate() {
            match self.eval_r_atom(outer_ctx, aid, outer_slots, env) {
                Ok(v) => inner_slots_vec[i] = v,
                Err(e) => {
                    free_local_slots(inner_slots_vec);
                    return Err(e);
                }
            }
        }
        let depth = self.depth.fetch_add(1, Ordering::Relaxed);
        if depth >= self.max_call_depth {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            free_local_slots(inner_slots_vec);
            return Err(self.depth_error(span));
        }
        self.call_stack
            .lock()
            .unwrap()
            .push((TraceCallee::Func(ic.name.clone()), span.clone()));
        outer_slots.flush();
        let is_global = outer_slots.is_global;
        let mut inner_slots = FastSlots::new(&mut inner_slots_vec, is_global);
        let mut inner_ctx = ExecCtx {
            exprs: &ic.exprs,
            closures: &[],
            outer: Some(outer_slots.vals),
        };
        for (i, def) in ic.defaults.iter().enumerate().skip(argc) {
            if let Some(d) = *def {
                match self.eval_r(&mut inner_ctx, d, &mut inner_slots, &self.globals) {
                    Ok(v) => inner_slots.set(i as u16, v),
                    Err(e) => {
                        drop(inner_slots);
                        self.call_stack.lock().unwrap().pop();
                        self.depth.fetch_sub(1, Ordering::Relaxed);
                        free_local_slots(inner_slots_vec);
                        return Err(e);
                    }
                }
            }
        }
        let mark = self.guard_mark();
        let mut poll = 0u32;
        let flow = self.exec_r_block(&mut inner_ctx, &ic.body, &mut inner_slots, env, &mut poll);
        drop(inner_slots);
        self.release_guards(mark);
        self.call_stack.lock().unwrap().pop();
        self.depth.fetch_sub(1, Ordering::Relaxed);
        free_local_slots(inner_slots_vec);
        match flow {
            Flow::Value(v) => Ok(v),
            Flow::Return(v) => Ok(v),
            Flow::Break => Err(self.rt(span, "break outside a loop")),
            Flow::Continue => Err(self.rt(span, "continue outside a loop")),
            Flow::Error(d) => Err(Flow::Error(d)),
            Flow::Fatal(d) => Err(Flow::Fatal(d)),
        }
    }

    #[inline(always)]
    fn eval_r_int(ctx: &ExecCtx<'_>, id: ExprId, slots: &FastSlots<'_>) -> Option<i64> {
        match &ctx.exprs[id.0 as usize] {
            RExpr::Local(s) => {
                if slots.is_pending(*s) {
                    return None;
                }
                match slots.vals[*s as usize] {
                    Value::Int(i) => Some(i),
                    _ => None,
                }
            }
            RExpr::OuterLocal(s) => match ctx.outer.as_deref()?[*s as usize] {
                Value::Int(i) => Some(i),
                _ => None,
            },
            RExpr::Int(i) => Some(*i),
            RExpr::Unary {
                op: UnOp::Neg,
                expr,
                ..
            } => Self::eval_r_int(ctx, *expr, slots)?.checked_neg(),
            RExpr::Binary { op, l, r, .. } => {
                let a = Self::eval_r_int(ctx, *l, slots)?;
                let b = Self::eval_r_int(ctx, *r, slots)?;
                match op {
                    BinOp::Add => a.checked_add(b),
                    BinOp::Sub => a.checked_sub(b),
                    BinOp::Mul => a.checked_mul(b),
                    BinOp::Div if b != 0 => a.checked_div(b),
                    BinOp::Mod if b != 0 => a.checked_rem(b),
                    _ => None,
                }
            }
            // Side-effect-free fast int read from a monomorphic cached instance field (`TR-1`/`TR-3`).
            RExpr::Field { object, ic, .. } => {
                if let RExpr::Local(obj_slot) = ctx.exprs[object.0 as usize] {
                    if !slots.is_pending(obj_slot) {
                        if let Value::Instance(ref inst) = slots.vals[obj_slot as usize] {
                            return inst.with_ref(|ib| {
                                let slot = ic.lookup(ib.class.id)?;
                                match ib.slots[slot] {
                                    Value::Int(i) => Some(i),
                                    _ => None,
                                }
                            });
                        }
                    }
                }
                None
            }
            // Side-effect-free fast int read from 1-D / 2-D `VecStorage::I64` (`P2-5`).
            RExpr::Index { object, index, .. } => match &ctx.exprs[object.0 as usize] {
                RExpr::Local(obj_slot) if !slots.is_pending(*obj_slot) => {
                    let idx = Self::eval_r_int(ctx, *index, slots)?;
                    match &slots.vals[*obj_slot as usize] {
                        Value::List(d) | Value::VecDyn(d) => crate::value::with_ref(d, |g| {
                            let u = resolve_fast_idx(g.len(), idx)?;
                            g.get_i64(u)
                        }),
                        _ => None,
                    }
                }
                RExpr::Index {
                    object: outer,
                    index: row_idx,
                    ..
                } => {
                    let RExpr::Local(obj_slot) = ctx.exprs[outer.0 as usize] else {
                        return None;
                    };
                    if slots.is_pending(obj_slot) {
                        return None;
                    }
                    let ri_raw = Self::eval_r_int(ctx, *row_idx, slots)?;
                    let ci_raw = Self::eval_r_int(ctx, *index, slots)?;
                    match &slots.vals[obj_slot as usize] {
                        Value::List(d) | Value::VecDyn(d) => crate::value::with_ref(d, |g| {
                            let ri = resolve_fast_idx(g.len(), ri_raw)?;
                            let collections::VecStorage::Any(rows) = g.storage() else {
                                return None;
                            };
                            match &rows[ri] {
                                Value::List(row) | Value::VecDyn(row) => {
                                    if Arc::ptr_eq(d, row) {
                                        let ci = resolve_fast_idx(g.len(), ci_raw)?;
                                        g.get_i64(ci)
                                    } else {
                                        crate::value::with_ref(row, |rg| {
                                            let ci = resolve_fast_idx(rg.len(), ci_raw)?;
                                            rg.get_i64(ci)
                                        })
                                    }
                                }
                                _ => None,
                            }
                        }),
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    #[inline(always)]
    fn eval_r_atom(
        &self,
        ctx: &mut ExecCtx<'_>,
        id: ExprId,
        slots: &mut FastSlots<'_>,
        env: &Env,
    ) -> Result<Value, Flow> {
        match &ctx.exprs[id.0 as usize] {
            RExpr::Local(slot) => Ok(slots.get(*slot)),
            RExpr::OuterLocal(slot) => Ok(ctx.outer.as_deref().unwrap()[*slot as usize].clone()),
            RExpr::Int(i) => Ok(Value::Int(*i)),
            RExpr::Bool(b) => Ok(Value::Bool(*b)),
            RExpr::Str(s) => Ok(Value::Str(s.clone())),
            RExpr::Null => Ok(Value::Null),
            _ => self.eval_r(ctx, id, slots, env),
        }
    }

    #[inline(always)]
    fn eval_r_cond(
        &self,
        ctx: &mut ExecCtx<'_>,
        id: ExprId,
        slots: &mut FastSlots<'_>,
        env: &Env,
    ) -> Result<bool, Flow> {
        if let RExpr::Binary { op, l, r, span } = &ctx.exprs[id.0 as usize] {
            let (op, l, r) = (*op, *l, *r);
            if let (Some(a), Some(b)) = (
                Self::eval_r_int(ctx, l, slots),
                Self::eval_r_int(ctx, r, slots),
            ) {
                match op {
                    BinOp::Lt => return Ok(a < b),
                    BinOp::Le => return Ok(a <= b),
                    BinOp::Gt => return Ok(a > b),
                    BinOp::Ge => return Ok(a >= b),
                    BinOp::Eq => return Ok(a == b),
                    BinOp::Ne => return Ok(a != b),
                    _ => {}
                }
            }
            if matches!(op, BinOp::Eq | BinOp::Ne) {
                if let (
                    RExpr::Index {
                        object: lo,
                        index: li,
                        ..
                    },
                    RExpr::Index {
                        object: ro,
                        index: ri,
                        ..
                    },
                ) = (&ctx.exprs[l.0 as usize], &ctx.exprs[r.0 as usize])
                {
                    if let (RExpr::Local(ls), RExpr::Local(rs)) =
                        (&ctx.exprs[lo.0 as usize], &ctx.exprs[ro.0 as usize])
                    {
                        if !slots.is_pending(*ls) && !slots.is_pending(*rs) {
                            if let (Value::Str(s1), Value::Str(s2)) =
                                (&slots.vals[*ls as usize], &slots.vals[*rs as usize])
                            {
                                if let (Some(i1), Some(i2)) = (
                                    Self::eval_r_int(ctx, *li, slots),
                                    Self::eval_r_int(ctx, *ri, slots),
                                ) {
                                    if let (Ok(c1), Ok(c2)) =
                                        (s1.char_code_at(i1), s2.char_code_at(i2))
                                    {
                                        return Ok(if op == BinOp::Eq {
                                            c1 == c2
                                        } else {
                                            c1 != c2
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let lv = self.eval_r_atom(ctx, l, slots, env)?;
            let rv = self.eval_r_atom(ctx, r, slots, env)?;
            match (&lv, &rv) {
                (Value::Int(a), Value::Int(b)) => match op {
                    BinOp::Lt => return Ok(*a < *b),
                    BinOp::Le => return Ok(*a <= *b),
                    BinOp::Gt => return Ok(*a > *b),
                    BinOp::Ge => return Ok(*a >= *b),
                    BinOp::Eq => return Ok(*a == *b),
                    BinOp::Ne => return Ok(*a != *b),
                    _ => {}
                },
                (Value::Str(a), Value::Str(b)) => match op {
                    BinOp::Eq => return Ok(a == b),
                    BinOp::Ne => return Ok(a != b),
                    _ => {}
                },
                (Value::Bool(a), Value::Bool(b)) => match op {
                    BinOp::Eq => return Ok(*a == *b),
                    BinOp::Ne => return Ok(*a != *b),
                    _ => {}
                },
                _ => {}
            }
            let v = self.eval_binary(op, lv, rv, span)?;
            return Ok(crate::value::truthy(&v));
        }
        let v = self.eval_r_atom(ctx, id, slots, env)?;
        Ok(crate::value::truthy(&v))
    }

    fn exec_r_block(
        &self,
        ctx: &mut ExecCtx<'_>,
        stmts: &[RStmt],
        slots: &mut FastSlots<'_>,
        env: &Env,
        poll: &mut u32,
    ) -> Flow {
        for s in stmts {
            if self.budget.is_some() {
                if let Some(flow) = self.charge_budget(s.span()) {
                    return flow;
                }
            }
            if self.wall_clock.is_some() || self.mem_limit.is_some() {
                if let Some(flow) = self.check_limits(s.span()) {
                    return flow;
                }
            }
            *poll = poll.wrapping_add(1);
            if (*poll & 511) == 0 {
                crate::value::gc::maybe_collect();
                if crate::sched::current_task_cancelled() {
                    return self.rt(s.span(), "task cancelled");
                }
            }
            match self.exec_r_stmt(ctx, s, slots, env, poll) {
                Flow::Value(_) => continue,
                other => return other,
            }
        }
        Flow::Value(Value::Null)
    }

    fn exec_r_stmt(
        &self,
        ctx: &mut ExecCtx<'_>,
        s: &RStmt,
        slots: &mut FastSlots<'_>,
        env: &Env,
        poll: &mut u32,
    ) -> Flow {
        match s {
            RStmt::Nop(_) => Flow::Value(Value::Null),
            RStmt::Let { slot, value, .. } => {
                let v = match value {
                    Some(eid) => {
                        if let Some(iv) = Self::eval_r_int(ctx, *eid, slots) {
                            Value::Int(iv)
                        } else {
                            match self.eval_r_atom(ctx, *eid, slots, env) {
                                Ok(v) => v,
                                Err(f) => return f,
                            }
                        }
                    }
                    None => Value::Null,
                };
                slots.set(*slot, v);
                Flow::Value(Value::Null)
            }
            RStmt::If {
                cond,
                then,
                elifs,
                els,
                ..
            } => {
                let c = match self.eval_r_cond(ctx, *cond, slots, env) {
                    Ok(b) => b,
                    Err(f) => return f,
                };
                if c {
                    let mark = self.guard_mark();
                    let r = self.exec_r_block(ctx, then, slots, env, poll);
                    self.release_guards(mark);
                    return r;
                }
                for (ec, eb) in elifs {
                    let c = match self.eval_r_cond(ctx, *ec, slots, env) {
                        Ok(b) => b,
                        Err(f) => return f,
                    };
                    if c {
                        let mark = self.guard_mark();
                        let r = self.exec_r_block(ctx, eb, slots, env, poll);
                        self.release_guards(mark);
                        return r;
                    }
                }
                if let Some(eb) = els {
                    let mark = self.guard_mark();
                    let r = self.exec_r_block(ctx, eb, slots, env, poll);
                    self.release_guards(mark);
                    return r;
                }
                Flow::Value(Value::Null)
            }
            RStmt::While { cond, body, span } => loop {
                if self.budget.is_some() {
                    if let Some(flow) = self.charge_budget(span) {
                        return flow;
                    }
                }
                if self.wall_clock.is_some() || self.mem_limit.is_some() {
                    if let Some(flow) = self.check_limits(span) {
                        return flow;
                    }
                }
                let c = match self.eval_r_cond(ctx, *cond, slots, env) {
                    Ok(b) => b,
                    Err(f) => return f,
                };
                if !c {
                    return Flow::Value(Value::Null);
                }
                let mark = self.guard_mark();
                let res = self.exec_r_block(ctx, body, slots, env, poll);
                self.release_guards(mark);
                match res {
                    Flow::Value(_) | Flow::Continue => {}
                    Flow::Break => return Flow::Value(Value::Null),
                    other => return other,
                }
            },
            RStmt::ForIn {
                slot,
                iter,
                body,
                span,
            } => {
                let iter_val = match self.eval_r(ctx, *iter, slots, env) {
                    Ok(v) => v,
                    Err(f) => return f,
                };
                if collections::is_generator_map(&iter_val) {
                    loop {
                        if self.budget.is_some() {
                            if let Some(flow) = self.charge_budget(span) {
                                let _ = collections::gen_close(&iter_val);
                                return flow;
                            }
                        }
                        if self.wall_clock.is_some() || self.mem_limit.is_some() {
                            if let Some(flow) = self.check_limits(span) {
                                let _ = collections::gen_close(&iter_val);
                                return flow;
                            }
                        }
                        let item = match collections::gen_pull_next(&iter_val) {
                            Ok(Some(v)) => v,
                            Ok(None) => return Flow::Value(Value::Null),
                            Err(msg) => {
                                let _ = collections::gen_close(&iter_val);
                                return self.rt(span, msg);
                            }
                        };
                        slots.set(*slot, item);
                        let mark = self.guard_mark();
                        let res = self.exec_r_block(ctx, body, slots, env, poll);
                        self.release_guards(mark);
                        match res {
                            Flow::Value(_) | Flow::Continue => {}
                            Flow::Break => {
                                let _ = collections::gen_close(&iter_val);
                                return Flow::Value(Value::Null);
                            }
                            other => {
                                let _ = collections::gen_close(&iter_val);
                                return other;
                            }
                        }
                    }
                }
                if let Value::Instance(ref inst) = iter_val {
                    let has_next = {
                        let ib = inst.lock().unwrap();
                        Self::find_method(&ib.class, "next").is_some()
                    };
                    if has_next {
                        loop {
                            if self.budget.is_some() {
                                if let Some(flow) = self.charge_budget(span) {
                                    return flow;
                                }
                            }
                            if self.wall_clock.is_some() || self.mem_limit.is_some() {
                                if let Some(flow) = self.check_limits(span) {
                                    return flow;
                                }
                            }
                            let next_val =
                                match self.call_instance_method(inst, "next", Vec::new(), span) {
                                    Ok(v) => v,
                                    Err(f) => return f,
                                };
                            let item = match next_val {
                                Value::Option(Some(opt)) => opt.0.clone(),
                                Value::Option(None) => return Flow::Value(Value::Null),
                                other => {
                                    return self.rt(
                                        span,
                                        format!(
                                            "Iterator.next() must return option (some(v) or none), found {}",
                                            crate::value::type_name(&other)
                                        ),
                                    );
                                }
                            };
                            slots.set(*slot, item);
                            let mark = self.guard_mark();
                            let res = self.exec_r_block(ctx, body, slots, env, poll);
                            self.release_guards(mark);
                            match res {
                                Flow::Value(_) | Flow::Continue => {}
                                Flow::Break => return Flow::Value(Value::Null),
                                other => return other,
                            }
                        }
                    }
                }
                let items = match collections::iter_values(&iter_val) {
                    Ok(items) => items,
                    Err(msg) => return self.rt(span, msg),
                };
                for item in items {
                    if self.budget.is_some() {
                        if let Some(flow) = self.charge_budget(span) {
                            return flow;
                        }
                    }
                    if self.wall_clock.is_some() || self.mem_limit.is_some() {
                        if let Some(flow) = self.check_limits(span) {
                            return flow;
                        }
                    }
                    slots.set(*slot, item);
                    let mark = self.guard_mark();
                    let res = self.exec_r_block(ctx, body, slots, env, poll);
                    self.release_guards(mark);
                    match res {
                        Flow::Value(_) | Flow::Continue => {}
                        Flow::Break => return Flow::Value(Value::Null),
                        other => return other,
                    }
                }
                Flow::Value(Value::Null)
            }
            RStmt::ForC {
                init,
                cond,
                post,
                body,
                span,
            } => {
                match self.exec_r_stmt(ctx, init, slots, env, poll) {
                    Flow::Value(_) => {}
                    other => return other,
                }
                loop {
                    // SEC-V1: charge one budget unit per iteration like `While`/`ForIn`.
                    if self.budget.is_some() {
                        if let Some(flow) = self.charge_budget(span) {
                            return flow;
                        }
                    }
                    let c = match self.eval_r_cond(ctx, *cond, slots, env) {
                        Ok(b) => b,
                        Err(f) => return f,
                    };
                    if !c {
                        return Flow::Value(Value::Null);
                    }
                    if self.wall_clock.is_some() || self.mem_limit.is_some() {
                        if let Some(flow) = self.check_limits(span) {
                            return flow;
                        }
                    }
                    let mark = self.guard_mark();
                    let body_flow = self.exec_r_block(ctx, body, slots, env, poll);
                    self.release_guards(mark);
                    match body_flow {
                        Flow::Value(_) | Flow::Continue => {}
                        Flow::Break => return Flow::Value(Value::Null),
                        other => return other,
                    }
                    if let Err(f) = self.eval_r(ctx, *post, slots, env) {
                        return f;
                    }
                }
            }
            RStmt::Return { value, .. } => {
                let v = match value {
                    Some(eid) => {
                        if let Some(iv) = Self::eval_r_int(ctx, *eid, slots) {
                            Value::Int(iv)
                        } else {
                            match self.eval_r_atom(ctx, *eid, slots, env) {
                                Ok(v) => v,
                                Err(f) => return f,
                            }
                        }
                    }
                    None => Value::Null,
                };
                Flow::Return(v)
            }
            RStmt::Break(_) => Flow::Break,
            RStmt::Continue(_) => Flow::Continue,
            RStmt::Block(stmts, _) => {
                let mark = self.guard_mark();
                let r = self.exec_r_block(ctx, stmts, slots, env, poll);
                self.release_guards(mark);
                r
            }
            RStmt::Expr(eid, _) => {
                let eid = *eid;
                // Statement-level field assignment fast path (`self.n = self.n + 1;`):
                // avoids cloning `self` Arc and avoids cloning the assigned value.
                if let RExpr::AssignField {
                    object,
                    name,
                    op: AssignOp::Assign,
                    value,
                    span,
                    ic,
                } = &ctx.exprs[eid.0 as usize]
                {
                    let (object, value) = (*object, *value);
                    let v = if let Some(iv) = Self::eval_r_int(ctx, value, slots) {
                        Value::Int(iv)
                    } else {
                        match self.eval_r_atom(ctx, value, slots, env) {
                            Ok(v) => v,
                            Err(f) => return f,
                        }
                    };
                    if let RExpr::Local(obj_slot) = ctx.exprs[object.0 as usize] {
                        if !slots.is_pending(obj_slot) {
                            if let Value::Instance(ref inst) = slots.vals[obj_slot as usize] {
                                let res = inst.with_mut(|ib| {
                                    if let Some(slot) = ic.lookup(ib.class.id) {
                                        ib.slots[slot] = v;
                                        Ok(())
                                    } else if let Some(&slot) =
                                        ib.class.slot_index.get(name.as_ref())
                                    {
                                        ic.record(ib.class.id, slot);
                                        ib.slots[slot] = v;
                                        Ok(())
                                    } else {
                                        Err(format!(
                                            "instance of {} has no field '{}'",
                                            ib.class.name, name
                                        ))
                                    }
                                });
                                return match res {
                                    Ok(()) => Flow::Value(Value::Null),
                                    Err(msg) => self.rt(span, msg),
                                };
                            }
                        }
                    }
                    let obj = match self.eval_r_atom(ctx, object, slots, env) {
                        Ok(o) => o,
                        Err(f) => return f,
                    };
                    if let Value::Instance(ref inst) = obj {
                        let res = inst.with_mut(|ib| {
                            if let Some(slot) = ic.lookup(ib.class.id) {
                                ib.slots[slot] = v;
                                Ok(())
                            } else if let Some(&slot) = ib.class.slot_index.get(name.as_ref()) {
                                ic.record(ib.class.id, slot);
                                ib.slots[slot] = v;
                                Ok(())
                            } else {
                                Err(format!(
                                    "instance of {} has no field '{}'",
                                    ib.class.name, name
                                ))
                            }
                        });
                        return match res {
                            Ok(()) => Flow::Value(Value::Null),
                            Err(msg) => self.rt(span, msg),
                        };
                    }
                    return match self.field_set(&obj, name.as_ref(), v, span) {
                        Ok(()) => Flow::Value(Value::Null),
                        Err(f) => f,
                    };
                }
                // Statement-level list/vec index assignment fast path (`a[i] = expr;` / `a[i] += rhs;`):
                // writes typed `VecStorage::I64`/`F64` in place with zero Arc clones (`P2-5`).
                if let RExpr::AssignIndex {
                    object,
                    index,
                    op,
                    value,
                    span,
                } = &ctx.exprs[eid.0 as usize]
                {
                    let (object, index, op, value, span) =
                        (*object, *index, *op, *value, span.clone());
                    let v = if let Some(iv) = Self::eval_r_int(ctx, value, slots) {
                        Value::Int(iv)
                    } else {
                        match self.eval_r_atom(ctx, value, slots, env) {
                            Ok(v) => v,
                            Err(f) => return f,
                        }
                    };
                    if let RExpr::Local(obj_slot) = ctx.exprs[object.0 as usize] {
                        let idx_val = if let Some(iv) = Self::eval_r_int(ctx, index, slots) {
                            Value::Int(iv)
                        } else {
                            match self.eval_r_atom(ctx, index, slots, env) {
                                Ok(v) => v,
                                Err(f) => return f,
                            }
                        };
                        if !slots.is_pending(obj_slot) {
                            if let (Value::List(d) | Value::VecDyn(d), Value::Int(idx)) =
                                (&slots.vals[obj_slot as usize], &idx_val)
                            {
                                let d = d.clone();
                                let idx = *idx;
                                if op == AssignOp::Assign {
                                    let non_scalar =
                                        !crate::value::collections::seq::is_non_recursive_scalar(
                                            &v,
                                        );
                                    if non_scalar {
                                        let len = d.with_ref(|g| g.len());
                                        if resolve_fast_idx(len, idx).is_none() {
                                            return self.rt(
                                                &span,
                                                format!(
                                                    "index {} out of bounds for length {}",
                                                    idx, len
                                                ),
                                            );
                                        }
                                        crate::value::collections::seq::track_if_untracked(&v);
                                    }
                                    let mut need_track_list = false;
                                    let res = d.with_mut(|g| {
                                        let len = g.len();
                                        let Some(u) = resolve_fast_idx(len, idx) else {
                                            return Err(format!(
                                                "index {} out of bounds for length {}",
                                                idx, len
                                            ));
                                        };
                                        if non_scalar && !g.gc_tracked {
                                            g.gc_tracked = true;
                                            need_track_list = true;
                                        }
                                        match v {
                                            Value::Int(n) => {
                                                g.set_i64_at(u, n);
                                            }
                                            Value::Float(f) => {
                                                g.set_f64_at(u, f);
                                            }
                                            other => {
                                                g.set_item(u, other);
                                            }
                                        }
                                        Ok(())
                                    });
                                    return match res {
                                        Ok(()) => {
                                            if need_track_list {
                                                crate::value::gc::track(d);
                                            }
                                            Flow::Value(Value::Null)
                                        }
                                        Err(msg) => self.rt(&span, msg),
                                    };
                                } else if matches!(
                                    op,
                                    AssignOp::AddAssign
                                        | AssignOp::SubAssign
                                        | AssignOp::MulAssign
                                        | AssignOp::DivAssign
                                        | AssignOp::ModAssign
                                ) {
                                    let updated = d.with_mut(|g| {
                                        let Some(u) = resolve_fast_idx(g.len(), idx) else {
                                            return false;
                                        };
                                        match v {
                                            Value::Int(rhs) => {
                                                g.aug_i64_at(u, rhs, |a, b| match op {
                                                    AssignOp::AddAssign => a.checked_add(b),
                                                    AssignOp::SubAssign => a.checked_sub(b),
                                                    AssignOp::MulAssign => a.checked_mul(b),
                                                    AssignOp::DivAssign if b != 0 => {
                                                        a.checked_div(b)
                                                    }
                                                    AssignOp::ModAssign if b != 0 => {
                                                        a.checked_rem(b)
                                                    }
                                                    _ => None,
                                                })
                                            }
                                            Value::Float(rhs) => {
                                                g.aug_f64_at(u, rhs, |a, b| match op {
                                                    AssignOp::AddAssign => a + b,
                                                    AssignOp::SubAssign => a - b,
                                                    AssignOp::MulAssign => a * b,
                                                    AssignOp::DivAssign => a / b,
                                                    AssignOp::ModAssign => a % b,
                                                    _ => unreachable!(),
                                                })
                                            }
                                            _ => false,
                                        }
                                    });
                                    if updated {
                                        return Flow::Value(Value::Null);
                                    }
                                    let obj_val = Value::List(d);
                                    let old = match self.index_get(&obj_val, &idx_val, &span) {
                                        Ok(o) => o,
                                        Err(f) => return f,
                                    };
                                    let new_v = match self.compound(op, old, v, &span) {
                                        Ok(nv) => nv,
                                        Err(f) => return f,
                                    };
                                    return match self.index_set(&obj_val, &idx_val, new_v, &span) {
                                        Ok(()) => Flow::Value(Value::Null),
                                        Err(f) => f,
                                    };
                                }
                            }
                        }
                        let obj = slots.get(obj_slot);
                        if op == AssignOp::Assign {
                            return match self.index_set(&obj, &idx_val, v, &span) {
                                Ok(()) => Flow::Value(Value::Null),
                                Err(f) => f,
                            };
                        } else {
                            let old = match self.index_get(&obj, &idx_val, &span) {
                                Ok(o) => o,
                                Err(f) => return f,
                            };
                            let new_v = match self.compound(op, old, v, &span) {
                                Ok(nv) => nv,
                                Err(f) => return f,
                            };
                            return match self.index_set(&obj, &idx_val, new_v, &span) {
                                Ok(()) => Flow::Value(Value::Null),
                                Err(f) => f,
                            };
                        }
                    }
                    let obj = match self.eval_r_atom(ctx, object, slots, env) {
                        Ok(o) => o,
                        Err(f) => return f,
                    };
                    let idx_val = match self.eval_r_atom(ctx, index, slots, env) {
                        Ok(iv) => iv,
                        Err(f) => return f,
                    };
                    let new_v = if op == AssignOp::Assign {
                        v
                    } else {
                        let old = match self.index_get(&obj, &idx_val, &span) {
                            Ok(o) => o,
                            Err(f) => return f,
                        };
                        match self.compound(op, old, v, &span) {
                            Ok(nv) => nv,
                            Err(f) => return f,
                        }
                    };
                    return match self.index_set(&obj, &idx_val, new_v, &span) {
                        Ok(()) => Flow::Value(Value::Null),
                        Err(f) => f,
                    };
                }
                // Fast statement-level local assignment (`x = expr;` / `x += expr;`):
                // avoids cloning the assigned value just to discard it and buffers
                // consecutive string appends (`s = s + rhs` / `s += rhs`) in O(1).
                if let RExpr::AssignLocal {
                    slot,
                    op: AssignOp::Assign,
                    value,
                    ..
                } = &ctx.exprs[eid.0 as usize]
                {
                    let (slot, value) = (*slot, *value);
                    if let Some(iv) = Self::eval_r_int(ctx, value, slots) {
                        slots.set(slot, Value::Int(iv));
                        return Flow::Value(Value::Null);
                    }
                    if let RExpr::Binary {
                        op: BinOp::Add,
                        l,
                        r,
                        span: bspan,
                    } = &ctx.exprs[value.0 as usize]
                    {
                        let (l, r) = (*l, *r);
                        if matches!(ctx.exprs[l.0 as usize], RExpr::Local(ls) if ls == slot)
                            && !rexpr_writes_local(ctx.exprs, r, slot)
                        {
                            let rhs = match self.eval_r_atom(ctx, r, slots, env) {
                                Ok(v) => v,
                                Err(f) => return f,
                            };
                            if let Value::Str(rs) = &rhs {
                                match slots.try_append_str(slot, rs.as_ref()) {
                                    Ok(true) => return Flow::Value(Value::Null),
                                    Ok(false) => {}
                                    Err(msg) => return self.rt(bspan, msg),
                                }
                            }
                            let lhs = slots.get(slot);
                            let res = match self.eval_binary(BinOp::Add, lhs, rhs, bspan) {
                                Ok(v) => v,
                                Err(f) => return f,
                            };
                            slots.set(slot, res);
                            return Flow::Value(Value::Null);
                        }
                        if slots.is_str(slot)
                            && matches!(
                                ctx.exprs[l.0 as usize],
                                RExpr::Binary { op: BinOp::Add, .. }
                            )
                        {
                            // Collect left-associative `s + e1 + e2 + ... + ek` chain.
                            let mut chain: [Option<(ExprId, &Span)>; 8] = [None; 8];
                            let mut chain_len = 0usize;
                            let mut cur = value;
                            let mut ok_chain = true;
                            while let RExpr::Binary {
                                op: BinOp::Add,
                                l: cl,
                                r: cr,
                                span: cspan,
                            } = &ctx.exprs[cur.0 as usize]
                            {
                                if chain_len >= chain.len()
                                    || rexpr_writes_local(ctx.exprs, *cr, slot)
                                {
                                    ok_chain = false;
                                    break;
                                }
                                chain[chain_len] = Some((*cr, cspan));
                                chain_len += 1;
                                cur = *cl;
                            }
                            if ok_chain
                                && chain_len >= 2
                                && matches!(ctx.exprs[cur.0 as usize], RExpr::Local(ls) if ls == slot)
                            {
                                chain[..chain_len].reverse();
                                let mut str_parts: [Option<crate::value::ThinArcStr>; 8] =
                                    Default::default();
                                let mut n_strs = 0usize;
                                let mut fallback_from: Option<(usize, Value)> = None;
                                for (idx, item) in chain[..chain_len].iter().enumerate() {
                                    let (expr_i, _) = item.unwrap();
                                    let v = match self.eval_r_atom(ctx, expr_i, slots, env) {
                                        Ok(v) => v,
                                        Err(f) => return f,
                                    };
                                    if let Value::Str(s) = v {
                                        str_parts[n_strs] = Some(s);
                                        n_strs += 1;
                                    } else {
                                        fallback_from = Some((idx, v));
                                        break;
                                    }
                                }
                                if let Some((fail_idx, fail_val)) = fallback_from {
                                    let mut acc = slots.get(slot);
                                    for i in 0..n_strs {
                                        let (_, sp) = chain[i].unwrap();
                                        let part = Value::Str(str_parts[i].take().unwrap());
                                        acc = match self.eval_binary(BinOp::Add, acc, part, sp) {
                                            Ok(v) => v,
                                            Err(f) => return f,
                                        };
                                    }
                                    let (_, fail_sp) = chain[fail_idx].unwrap();
                                    acc = match self.eval_binary(BinOp::Add, acc, fail_val, fail_sp)
                                    {
                                        Ok(v) => v,
                                        Err(f) => return f,
                                    };
                                    for item in &chain[fail_idx + 1..chain_len] {
                                        let (expr_i, sp) = item.unwrap();
                                        let v = match self.eval_r_atom(ctx, expr_i, slots, env) {
                                            Ok(v) => v,
                                            Err(f) => return f,
                                        };
                                        acc = match self.eval_binary(BinOp::Add, acc, v, sp) {
                                            Ok(v) => v,
                                            Err(f) => return f,
                                        };
                                    }
                                    slots.set(slot, acc);
                                    return Flow::Value(Value::Null);
                                }
                                let mut slices: [crate::value::ThinArcStr; 8] = Default::default();
                                for i in 0..n_strs {
                                    slices[i] = str_parts[i].take().unwrap();
                                }
                                match slots.try_append_strs(slot, &slices[..n_strs]) {
                                    Ok(true) => return Flow::Value(Value::Null),
                                    Ok(false) => {
                                        let mut acc = slots.get(slot);
                                        for i in 0..n_strs {
                                            let (_, sp) = chain[i].unwrap();
                                            acc = match self.eval_binary(
                                                BinOp::Add,
                                                acc,
                                                Value::Str(slices[i].clone()),
                                                sp,
                                            ) {
                                                Ok(v) => v,
                                                Err(f) => return f,
                                            };
                                        }
                                        slots.set(slot, acc);
                                        return Flow::Value(Value::Null);
                                    }
                                    Err(msg) => return self.rt(bspan, msg),
                                }
                            }
                        }
                    }
                    let v = match self.eval_r_atom(ctx, value, slots, env) {
                        Ok(v) => v,
                        Err(f) => return f,
                    };
                    slots.set(slot, v);
                    return Flow::Value(Value::Null);
                }
                if let RExpr::AssignLocal {
                    slot,
                    op,
                    value,
                    span,
                } = &ctx.exprs[eid.0 as usize]
                {
                    let (slot, op, value) = (*slot, *op, *value);
                    // Unboxed int compound assignment (`x += expr`, `x -= expr`, `x *= expr`) (`TR-3`).
                    if !slots.is_pending(slot) {
                        if let Value::Int(cur) = slots.vals[slot as usize] {
                            if let Some(rhs_i) = Self::eval_r_int(ctx, value, slots) {
                                let res = match op {
                                    AssignOp::AddAssign => cur.checked_add(rhs_i),
                                    AssignOp::SubAssign => cur.checked_sub(rhs_i),
                                    AssignOp::MulAssign => cur.checked_mul(rhs_i),
                                    _ => None,
                                };
                                if let Some(nv) = res {
                                    slots.vals[slot as usize] = Value::Int(nv);
                                    return Flow::Value(Value::Null);
                                }
                            }
                        }
                    }
                    if op == AssignOp::AddAssign {
                        let rhs = match self.eval_r_atom(ctx, value, slots, env) {
                            Ok(v) => v,
                            Err(f) => return f,
                        };
                        if let Value::Str(rs) = &rhs {
                            match slots.try_append_str(slot, rs.as_ref()) {
                                Ok(true) => return Flow::Value(Value::Null),
                                Ok(false) => {}
                                Err(msg) => return self.rt(span, msg),
                            }
                        }
                        let old = slots.get(slot);
                        let res = match self.compound(AssignOp::AddAssign, old, rhs, span) {
                            Ok(v) => v,
                            Err(f) => return f,
                        };
                        slots.set(slot, res);
                        return Flow::Value(Value::Null);
                    }
                }
                match self.eval_r(ctx, eid, slots, env) {
                    Ok(v) => Flow::Value(v),
                    Err(f) => f,
                }
            }
        }
    }

    fn eval_r(
        &self,
        ctx: &mut ExecCtx<'_>,
        id: ExprId,
        slots: &mut FastSlots<'_>,
        env: &Env,
    ) -> Result<Value, Flow> {
        match &ctx.exprs[id.0 as usize] {
            RExpr::Int(i) => Ok(Value::Int(*i)),
            RExpr::Float(f) => Ok(Value::Float(*f)),
            RExpr::Bool(b) => Ok(Value::Bool(*b)),
            RExpr::Null => Ok(Value::Null),
            RExpr::NoneVal => Ok(Value::Option(None)),
            RExpr::Str(s) => Ok(Value::Str(s.clone())),
            RExpr::Local(slot) => Ok(slots.get(*slot)),
            RExpr::OuterLocal(slot) => Ok(ctx.outer.as_deref().unwrap()[*slot as usize].clone()),
            RExpr::Global(name, span) => match lookup_env(env, slots.is_global, name) {
                Some(v) => Ok(v),
                None => Err(self.rt(span, format!("unknown name '{}'", name))),
            },
            RExpr::List(items, span) => {
                let mut vals = Vec::with_capacity(items.len());
                for &it in items {
                    vals.push(self.eval_r(ctx, it, slots, env)?);
                }
                collections::construct("list", vals).map_err(|msg| self.rt(span, msg))
            }
            RExpr::Unary { op, expr, span } => {
                let (op, expr) = (*op, *expr);
                let v = self.eval_r(ctx, expr, slots, env)?;
                match op {
                    UnOp::Not => Ok(Value::Bool(!crate::value::truthy(&v))),
                    UnOp::Neg => match v {
                        Value::Int(i) => Ok(Value::Int(
                            crate::value::checked_neg(i).map_err(|e| self.rt(span, e))?,
                        )),
                        Value::Float(f) => Ok(Value::Float(-f)),
                        other => match self.unary_operator_call(&other, "__neg__", span) {
                            Some(res) => res,
                            None => {
                                let msg = match &other {
                                    Value::Native(n) if n.name == "inf" || n.name == "nan" => {
                                        format!(
                                            "cannot negate builtin function '{}' (call it as -{}())",
                                            n.name, n.name
                                        )
                                    }
                                    _ => {
                                        format!("cannot negate {}", crate::value::type_name(&other))
                                    }
                                };
                                Err(self.rt(span, msg))
                            }
                        },
                    },
                }
            }
            RExpr::Binary { op, l, r, span } => {
                let (op, l, r) = (*op, *l, *r);
                let lv = self.eval_r_atom(ctx, l, slots, env)?;
                let rv = self.eval_r_atom(ctx, r, slots, env)?;
                match (&lv, &rv) {
                    (Value::Int(a), Value::Int(b)) => match op {
                        BinOp::Add => {
                            return match a.checked_add(*b) {
                                Some(v) => Ok(Value::Int(v)),
                                None => {
                                    Err(self.rt(span, format!("integer overflow: {} + {}", a, b)))
                                }
                            };
                        }
                        BinOp::Sub => {
                            return match a.checked_sub(*b) {
                                Some(v) => Ok(Value::Int(v)),
                                None => {
                                    Err(self.rt(span, format!("integer overflow: {} - {}", a, b)))
                                }
                            };
                        }
                        BinOp::Mul => {
                            return match a.checked_mul(*b) {
                                Some(v) => Ok(Value::Int(v)),
                                None => {
                                    Err(self.rt(span, format!("integer overflow: {} * {}", a, b)))
                                }
                            };
                        }
                        BinOp::Div if *b != 0 => {
                            return match a.checked_div(*b) {
                                Some(v) => Ok(Value::Int(v)),
                                None => {
                                    Err(self.rt(span, format!("integer overflow: {} / {}", a, b)))
                                }
                            };
                        }
                        BinOp::Mod if *b != 0 => {
                            if let Some(v) = a.checked_rem(*b) {
                                return Ok(Value::Int(v));
                            }
                        }
                        BinOp::Lt => return Ok(Value::Bool(*a < *b)),
                        BinOp::Le => return Ok(Value::Bool(*a <= *b)),
                        BinOp::Gt => return Ok(Value::Bool(*a > *b)),
                        BinOp::Ge => return Ok(Value::Bool(*a >= *b)),
                        BinOp::Eq => return Ok(Value::Bool(*a == *b)),
                        BinOp::Ne => return Ok(Value::Bool(*a != *b)),
                        _ => {}
                    },
                    (Value::Str(a), Value::Str(b)) => match op {
                        BinOp::Eq => return Ok(Value::Bool(a == b)),
                        BinOp::Ne => return Ok(Value::Bool(a != b)),
                        _ => {}
                    },
                    (Value::Bool(a), Value::Bool(b)) => match op {
                        BinOp::Eq => return Ok(Value::Bool(*a == *b)),
                        BinOp::Ne => return Ok(Value::Bool(*a != *b)),
                        _ => {}
                    },
                    _ => {}
                }
                self.eval_binary(op, lv, rv, span)
            }
            RExpr::Logical { op, l, r } => {
                let (op, l, r) = (*op, *l, *r);
                let lv = self.eval_r(ctx, l, slots, env)?;
                match op {
                    LogOp::And => {
                        if !crate::value::truthy(&lv) {
                            return Ok(Value::Bool(false));
                        }
                        let rv = self.eval_r(ctx, r, slots, env)?;
                        Ok(Value::Bool(crate::value::truthy(&rv)))
                    }
                    LogOp::Or => {
                        if crate::value::truthy(&lv) {
                            return Ok(Value::Bool(true));
                        }
                        let rv = self.eval_r(ctx, r, slots, env)?;
                        Ok(Value::Bool(crate::value::truthy(&rv)))
                    }
                }
            }
            RExpr::AssignLocal {
                slot,
                op,
                value,
                span,
            } => {
                let (slot, op, value) = (*slot, *op, *value);
                let v = self.eval_r(ctx, value, slots, env)?;
                let new_v = if op == AssignOp::Assign {
                    v
                } else {
                    let old = slots.get(slot);
                    self.compound(op, old, v, span)?
                };
                slots.set(slot, new_v.clone());
                Ok(new_v)
            }
            RExpr::AssignOuterLocal {
                slot,
                op,
                value,
                span,
            } => {
                let (slot, op, value) = (*slot, *op, *value);
                let v = self.eval_r(ctx, value, slots, env)?;
                let new_v = if op == AssignOp::Assign {
                    v
                } else {
                    let old = ctx.outer.as_deref().unwrap()[slot as usize].clone();
                    self.compound(op, old, v, span)?
                };
                ctx.outer.as_deref_mut().unwrap()[slot as usize] = new_v.clone();
                Ok(new_v)
            }
            RExpr::AssignGlobal {
                name,
                op,
                value,
                span,
            } => {
                let (op, value) = (*op, *value);
                let v = self.eval_r(ctx, value, slots, env)?;
                let new_v = if op == AssignOp::Assign {
                    v
                } else {
                    let old = match lookup_env(env, slots.is_global, name) {
                        Some(v) => v,
                        None => return Err(self.rt(span, format!("unknown name '{}'", name))),
                    };
                    self.compound(op, old, v, span)?
                };
                if let Err(e) = environment::assign(env, name.as_ref(), new_v.clone()) {
                    return Err(self.rt(
                        span,
                        match e {
                            environment::AssignError::Const(n) => {
                                format!("cannot assign to const '{}'", n)
                            }
                            environment::AssignError::Unbound(n) => {
                                format!("unknown name '{}'", n)
                            }
                        },
                    ));
                }
                Ok(new_v)
            }
            RExpr::AssignIndex {
                object,
                index,
                op,
                value,
                span,
            } => {
                let (object, index, op, value) = (*object, *index, *op, *value);
                let v = self.eval_r(ctx, value, slots, env)?;
                let obj = self.eval_r(ctx, object, slots, env)?;
                let idx = self.eval_r(ctx, index, slots, env)?;
                let new_v = if op == AssignOp::Assign {
                    v
                } else {
                    let old = self.index_get(&obj, &idx, span)?;
                    self.compound(op, old, v, span)?
                };
                self.index_set(&obj, &idx, new_v.clone(), span)?;
                Ok(new_v)
            }
            RExpr::AssignField {
                object,
                name,
                op,
                value,
                span,
                ic,
            } => {
                let (object, op, value) = (*object, *op, *value);
                let v = self.eval_r(ctx, value, slots, env)?;
                let obj = self.eval_r(ctx, object, slots, env)?;
                if let Value::Instance(ref inst) = obj {
                    let new_v = if op == AssignOp::Assign {
                        v
                    } else {
                        let old_res = inst.with_ref(|ib| {
                            if let Some(slot) = ic.lookup(ib.class.id) {
                                Ok(ib.slots[slot].clone())
                            } else if let Some(&slot) = ib.class.slot_index.get(name.as_ref()) {
                                ic.record(ib.class.id, slot);
                                Ok(ib.slots[slot].clone())
                            } else {
                                Err(format!(
                                    "instance of {} has no field '{}'",
                                    ib.class.name, name
                                ))
                            }
                        });
                        let old = old_res.map_err(|msg| self.rt(span, msg))?;
                        self.compound(op, old, v, span)?
                    };
                    let set_res = inst.with_mut(|ib| {
                        if let Some(slot) = ic.lookup(ib.class.id) {
                            ib.slots[slot] = new_v.clone();
                            Ok(())
                        } else if let Some(&slot) = ib.class.slot_index.get(name.as_ref()) {
                            ic.record(ib.class.id, slot);
                            ib.slots[slot] = new_v.clone();
                            Ok(())
                        } else {
                            Err(format!(
                                "instance of {} has no field '{}'",
                                ib.class.name, name
                            ))
                        }
                    });
                    set_res.map_err(|msg| self.rt(span, msg))?;
                    return Ok(new_v);
                }
                let new_v = if op == AssignOp::Assign {
                    v
                } else {
                    let old = self.field_get(&obj, name.as_ref(), span)?;
                    self.compound(op, old, v, span)?
                };
                self.field_set(&obj, name.as_ref(), new_v.clone(), span)?;
                Ok(new_v)
            }
            RExpr::Construct { name, args, span } => {
                let mut vals = Vec::with_capacity(args.len());
                for &a in args {
                    vals.push(self.eval_r(ctx, a, slots, env)?);
                }
                collections::construct(name.as_ref(), vals).map_err(|msg| self.rt(span, msg))
            }
            RExpr::CallInlineClosure { cid, args, span } => {
                let ic = &ctx.closures[*cid as usize];
                self.exec_inline_closure(ic, args, ctx, slots, env, span)
            }
            RExpr::Call { callee, args, span } => {
                let callee = *callee;
                let f = self.eval_r(ctx, callee, slots, env)?;
                if args.len() == 1 {
                    match &f {
                        Value::Function(fd) => {
                            let arg = self.eval_r_atom(ctx, args[0], slots, env)?;
                            return self.call_function_arc_1(fd, arg, span);
                        }
                        Value::Native(n) => {
                            if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl()) {
                                let arg = self.eval_r_atom(ctx, args[0], slots, env)?;
                                let s = match arg {
                                    Value::Int(i) => crate::stdlib::int_to_string_value(i),
                                    Value::Str(s) => s,
                                    other @ (Value::Instance(_) | Value::Map(_)) => {
                                        self.stringify_value(&other, span)?
                                    }
                                    other => crate::value::display_value(&other).into(),
                                };
                                if self.wall_clock.is_some() || self.mem_limit.is_some() {
                                    if let Some(flow) = self.check_limits(span) {
                                        return Err(flow);
                                    }
                                }
                                return Ok(Value::Str(s));
                            } else if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_len_impl())
                            {
                                let arg = self.eval_r_atom(ctx, args[0], slots, env)?;
                                let len =
                                    collections::len_of(&arg).map_err(|m| self.rt(span, m))?;
                                if self.wall_clock.is_some() || self.mem_limit.is_some() {
                                    if let Some(flow) = self.check_limits(span) {
                                        return Err(flow);
                                    }
                                }
                                return Ok(Value::Int(len as i64));
                            }
                        }
                        _ => {}
                    }
                } else if args.len() == 2 {
                    if let Value::Native(n) = &f {
                        let bit_kind =
                            if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_bit_and_impl()) {
                                Some(0u8)
                            } else if std::ptr::fn_addr_eq(
                                n.func,
                                crate::stdlib::inline_bit_or_impl(),
                            ) {
                                Some(1u8)
                            } else if std::ptr::fn_addr_eq(
                                n.func,
                                crate::stdlib::inline_bit_xor_impl(),
                            ) {
                                Some(2u8)
                            } else if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_shl_impl())
                            {
                                Some(3u8)
                            } else if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_shr_impl())
                            {
                                Some(4u8)
                            } else {
                                None
                            };
                        if let Some(kind) = bit_kind {
                            let a = self.eval_r_atom(ctx, args[0], slots, env)?;
                            let b = self.eval_r_atom(ctx, args[1], slots, env)?;
                            if let (Value::Int(av), Value::Int(bv)) = (&a, &b) {
                                let res = match kind {
                                    0 => Some(av & bv),
                                    1 => Some(av | bv),
                                    2 => Some(av ^ bv),
                                    3 if (*bv as u64) < 64 => Some(av.wrapping_shl(*bv as u32)),
                                    4 if (*bv as u64) < 64 => Some(av.wrapping_shr(*bv as u32)),
                                    _ => None,
                                };
                                if let Some(v) = res {
                                    if self.wall_clock.is_some() || self.mem_limit.is_some() {
                                        if let Some(flow) = self.check_limits(span) {
                                            return Err(flow);
                                        }
                                    }
                                    return Ok(Value::Int(v));
                                }
                            }
                            return self.call_value(f, vec![a, b], span);
                        }
                    }
                }
                let mut vals = Vec::with_capacity(args.len());
                for &a in args {
                    vals.push(self.eval_r_atom(ctx, a, slots, env)?);
                }
                self.call_value(f, vals, span)
            }
            RExpr::Method {
                object,
                name,
                args,
                span,
                ic,
            } => {
                let object = *object;
                let obj = self.eval_r_atom(ctx, object, slots, env)?;
                if let Value::Instance(ref inst) = obj {
                    let class_id = inst.with_ref(|ib| ib.class.id);
                    if let Some(entry) = ic.get() {
                        if entry.class_id == class_id {
                            if let Some(rfn) = &entry.rfn {
                                let total = args.len() + 1;
                                if total >= entry.fd.proto.min_arity()
                                    && total <= entry.fd.proto.params.len()
                                {
                                    if args.is_empty() {
                                        let depth = self.depth.fetch_add(1, Ordering::Relaxed);
                                        if depth >= self.max_call_depth {
                                            self.depth.fetch_sub(1, Ordering::Relaxed);
                                            return Err(self.depth_error(span));
                                        }
                                        self.call_stack.lock().unwrap().push((
                                            TraceCallee::Method(
                                                entry.class.clone(),
                                                entry.fd.clone(),
                                            ),
                                            span.clone(),
                                        ));
                                        let res =
                                            self.exec_resolved_fn_1(&entry.fd, rfn, obj, span);
                                        self.call_stack.lock().unwrap().pop();
                                        self.depth.fetch_sub(1, Ordering::Relaxed);
                                        return res;
                                    } else {
                                        let mut vals = Vec::with_capacity(args.len());
                                        for &a in args {
                                            vals.push(self.eval_r_atom(ctx, a, slots, env)?);
                                        }
                                        let depth = self.depth.fetch_add(1, Ordering::Relaxed);
                                        if depth >= self.max_call_depth {
                                            self.depth.fetch_sub(1, Ordering::Relaxed);
                                            return Err(self.depth_error(span));
                                        }
                                        self.call_stack.lock().unwrap().push((
                                            TraceCallee::Method(
                                                entry.class.clone(),
                                                entry.fd.clone(),
                                            ),
                                            span.clone(),
                                        ));
                                        let res = self.exec_resolved_fn_with_self(
                                            &entry.fd, rfn, obj, vals, span,
                                        );
                                        self.call_stack.lock().unwrap().pop();
                                        self.depth.fetch_sub(1, Ordering::Relaxed);
                                        return res;
                                    }
                                }
                            }
                            let mut vals = Vec::with_capacity(args.len());
                            for &a in args {
                                vals.push(self.eval_r_atom(ctx, a, slots, env)?);
                            }
                            return self.call_class_method(
                                &entry.class,
                                obj,
                                name.as_ref(),
                                vals,
                                span,
                            );
                        }
                    }
                    let class = inst.with_ref(|ib| ib.class.clone());
                    if ic.get().is_none() {
                        if let Some((_, fd)) = class.flat_methods.get(name.as_ref()) {
                            if fd.env.with_ref(|e| e.is_global) {
                                let rfn = get_or_resolve(fd);
                                let _ = ic.set(MethodIcEntry {
                                    class_id: class.id,
                                    class: class.clone(),
                                    fd: fd.clone(),
                                    rfn,
                                });
                            }
                        }
                    }
                    let mut vals = Vec::with_capacity(args.len());
                    for &a in args {
                        vals.push(self.eval_r_atom(ctx, a, slots, env)?);
                    }
                    return self.call_class_method(&class, obj, name.as_ref(), vals, span);
                }
                if let Value::MutexVal(m) = &obj {
                    if name.as_ref() == "lock" {
                        if !args.is_empty() {
                            return Err(self.rt(span, "lock takes no arguments"));
                        }
                        let v = m.lock().map_err(|e| self.native_err(span, e))?;
                        let mut guards = self.guards.lock().unwrap();
                        guards.push(crate::sched::MutexGuardToken::new(m.clone()));
                        self.guards_len.store(guards.len(), Ordering::Relaxed);
                        return Ok(v);
                    }
                    if name.as_ref() == "unlock" {
                        if !args.is_empty() {
                            return Err(self.rt(span, "unlock takes no arguments"));
                        }
                        m.unlock();
                        let mut guards = self.guards.lock().unwrap();
                        for g in guards.iter_mut() {
                            if let Some(held) = g.mutex() {
                                if Arc::ptr_eq(held, m) {
                                    g.disarm();
                                }
                            }
                        }
                        return Ok(Value::Null);
                    }
                }
                if let Value::RwLockVal(rw) = &obj {
                    match name.as_ref() {
                        "read_lock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "read_lock takes no arguments"));
                            }
                            let v = rw.read_lock().map_err(|e| self.native_err(span, e))?;
                            let mut guards = self.guards.lock().unwrap();
                            guards.push(crate::sched::MutexGuardToken::new_rw_read(rw.clone()));
                            self.guards_len.store(guards.len(), Ordering::Relaxed);
                            return Ok(v);
                        }
                        "try_read_lock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "try_read_lock takes no arguments"));
                            }
                            let ok = rw.try_read_lock();
                            if ok {
                                let mut guards = self.guards.lock().unwrap();
                                guards.push(crate::sched::MutexGuardToken::new_rw_read(rw.clone()));
                                self.guards_len.store(guards.len(), Ordering::Relaxed);
                            }
                            return Ok(Value::Bool(ok));
                        }
                        "read_unlock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "read_unlock takes no arguments"));
                            }
                            rw.read_unlock().map_err(|e| self.native_err(span, e))?;
                            let mut guards = self.guards.lock().unwrap();
                            for g in guards.iter_mut().rev() {
                                if let Some(held) = g.rw_read() {
                                    if Arc::ptr_eq(held, rw) {
                                        g.disarm();
                                        break;
                                    }
                                }
                            }
                            return Ok(Value::Null);
                        }
                        "write_lock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "write_lock takes no arguments"));
                            }
                            let v = rw.write_lock().map_err(|e| self.native_err(span, e))?;
                            let mut guards = self.guards.lock().unwrap();
                            guards.push(crate::sched::MutexGuardToken::new_rw_write(rw.clone()));
                            self.guards_len.store(guards.len(), Ordering::Relaxed);
                            return Ok(v);
                        }
                        "try_write_lock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "try_write_lock takes no arguments"));
                            }
                            let ok = rw.try_write_lock();
                            if ok {
                                let mut guards = self.guards.lock().unwrap();
                                guards
                                    .push(crate::sched::MutexGuardToken::new_rw_write(rw.clone()));
                                self.guards_len.store(guards.len(), Ordering::Relaxed);
                            }
                            return Ok(Value::Bool(ok));
                        }
                        "write_unlock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "write_unlock takes no arguments"));
                            }
                            rw.write_unlock().map_err(|e| self.native_err(span, e))?;
                            let mut guards = self.guards.lock().unwrap();
                            for g in guards.iter_mut().rev() {
                                if let Some(held) = g.rw_write() {
                                    if Arc::ptr_eq(held, rw) {
                                        g.disarm();
                                        break;
                                    }
                                }
                            }
                            return Ok(Value::Null);
                        }
                        _ => {}
                    }
                }
                if let Value::Class(class) = &obj {
                    let mut vals = Vec::with_capacity(args.len());
                    for &a in args {
                        vals.push(self.eval_r_atom(ctx, a, slots, env)?);
                    }
                    return self.call_class_method(class, obj.clone(), name.as_ref(), vals, span);
                }
                // Zero-allocation fast path for 1-arg `list.push(v)` (`R9-1`):
                // avoids per-push heap `Vec<Value>` alloc/free heap-lock contention
                // across concurrent worker threads.
                if name.as_ref() == "push" && args.len() == 1 {
                    if let Value::List(d) | Value::VecDyn(d) = &obj {
                        let v = self.eval_r_atom(ctx, args[0], slots, env)?;
                        let non_scalar =
                            !crate::value::collections::seq::is_non_recursive_scalar(&v);
                        if non_scalar {
                            crate::value::collections::seq::track_if_untracked(&v);
                        }
                        let push_res = {
                            let mut g = crate::value::lock_ref(d);
                            let nt = non_scalar && g.needs_track_for(&v);
                            g.try_push_item(v).map(|()| nt)
                        };
                        return match push_res {
                            Ok(track_self) => {
                                if track_self {
                                    crate::value::gc::track(d.clone());
                                }
                                Ok(Value::Null)
                            }
                            Err(msg) => Err(self.rt(span, msg)),
                        };
                    }
                }
                let mut vals = Vec::with_capacity(args.len());
                for &a in args {
                    vals.push(self.eval_r_atom(ctx, a, slots, env)?);
                }
                let mut host = InterpCallbackHost {
                    interp: self,
                    span: span.clone(),
                };
                match collections::call_method_host(&mut host, &obj, name.as_ref(), vals) {
                    Ok(v) => Ok(v),
                    Err(msg) => {
                        let thrown = crate::sched::take_error_thrown();
                        if let Some(wc) = &self.wall_clock {
                            if wc.exceeded() {
                                return Err(self.fatal(span, wc.message()));
                            }
                        }
                        if msg == "execution budget exhausted"
                            && self.budget.as_ref().is_some_and(|b| b.exhausted())
                        {
                            return Err(self.fatal(span, msg));
                        }
                        let mut d = Diagnostic::at(Phase::Runtime, span.clone(), msg)
                            .with_trace(self.trace_frames(span));
                        if let Some(v) = thrown {
                            d.thrown = Some(v);
                        }
                        Err(Flow::Error(Box::new(d)))
                    }
                }
            }
            RExpr::Index {
                object,
                index,
                span,
            } => {
                let (object, index) = (*object, *index);
                if let RExpr::Local(obj_slot) = ctx.exprs[object.0 as usize] {
                    let idx = if let Some(n) = Self::eval_r_int(ctx, index, slots) {
                        Value::Int(n)
                    } else {
                        self.eval_r_atom(ctx, index, slots, env)?
                    };
                    if !slots.is_pending(obj_slot) {
                        match (&slots.vals[obj_slot as usize], &idx) {
                            (Value::List(d) | Value::VecDyn(d), Value::Int(n)) => {
                                return d
                                    .with_ref(|guard| {
                                        if let Some(u) = resolve_fast_idx(guard.len(), *n) {
                                            Ok(guard.get(u).unwrap())
                                        } else {
                                            Err(format!(
                                                "index {} out of bounds for length {}",
                                                n,
                                                guard.len()
                                            ))
                                        }
                                    })
                                    .map_err(|msg| self.rt(span, msg));
                            }
                            (Value::Map(m), Value::Str(k)) => {
                                return m
                                    .with_ref(|guard| match guard.get_str(k.as_ref()) {
                                        Some(v) => Ok(v.clone()),
                                        None => {
                                            Err(crate::value::collections::missing_map_key_str(
                                                k.as_ref(),
                                            ))
                                        }
                                    })
                                    .map_err(|msg| self.rt(span, msg));
                            }
                            (Value::Map(m), Value::Int(k)) => {
                                if let Some(v) = m.with_ref(|guard| guard.get_int(*k).cloned()) {
                                    return Ok(v);
                                }
                            }
                            (Value::Str(s), Value::Int(n)) => {
                                return s
                                    .index_char_str(*n)
                                    .map(Value::Str)
                                    .map_err(|msg| self.rt(span, msg));
                            }
                            _ => {}
                        }
                    }
                    let obj = slots.get(obj_slot);
                    return self.index_get(&obj, &idx, span);
                }
                let obj = self.eval_r_atom(ctx, object, slots, env)?;
                let idx = if let Some(n) = Self::eval_r_int(ctx, index, slots) {
                    Value::Int(n)
                } else {
                    self.eval_r_atom(ctx, index, slots, env)?
                };
                match (&obj, &idx) {
                    (Value::Map(m), Value::Str(k)) => m
                        .with_ref(|guard| match guard.get_str(k.as_ref()) {
                            Some(v) => Ok(v.clone()),
                            None => Err(crate::value::collections::missing_map_key_str(k.as_ref())),
                        })
                        .map_err(|msg| self.rt(span, msg)),
                    (Value::List(d) | Value::VecDyn(d), Value::Int(n)) => d
                        .with_ref(|guard| {
                            if let Some(u) = resolve_fast_idx(guard.len(), *n) {
                                Ok(guard.get(u).unwrap())
                            } else {
                                Err(format!(
                                    "index {} out of bounds for length {}",
                                    n,
                                    guard.len()
                                ))
                            }
                        })
                        .map_err(|msg| self.rt(span, msg)),
                    (Value::Str(s), Value::Int(n)) => s
                        .index_char_str(*n)
                        .map(Value::Str)
                        .map_err(|msg| self.rt(span, msg)),
                    _ => self.index_get(&obj, &idx, span),
                }
            }
            RExpr::Field {
                object,
                name,
                span,
                ic,
            } => {
                let object = *object;
                // Zero-clone borrow fast path for `local.field` (`TR-1`/`TR-2`).
                if let RExpr::Local(obj_slot) = ctx.exprs[object.0 as usize] {
                    if !slots.is_pending(obj_slot) {
                        match &slots.vals[obj_slot as usize] {
                            Value::Instance(inst) => {
                                return inst
                                    .with_ref(|ib| {
                                        if let Some(slot) = ic.lookup(ib.class.id) {
                                            Ok(ib.slots[slot].clone())
                                        } else if let Some(&slot) =
                                            ib.class.slot_index.get(name.as_ref())
                                        {
                                            ic.record(ib.class.id, slot);
                                            Ok(ib.slots[slot].clone())
                                        } else {
                                            Err(format!(
                                                "instance of {} has no field '{}'",
                                                ib.class.name, name
                                            ))
                                        }
                                    })
                                    .map_err(|msg| self.rt(span, msg));
                            }
                            Value::Map(m) => {
                                return m
                                    .with_ref(|guard| match guard.get_str(name.as_ref()) {
                                        Some(v) => Ok(v.clone()),
                                        None => {
                                            Err(crate::value::collections::missing_map_key_str(
                                                name.as_ref(),
                                            ))
                                        }
                                    })
                                    .map_err(|msg| self.rt(span, msg));
                            }
                            _ => {}
                        }
                    }
                }
                let obj = self.eval_r_atom(ctx, object, slots, env)?;
                if let Value::Instance(ref inst) = obj {
                    return inst
                        .with_ref(|ib| {
                            if let Some(slot) = ic.lookup(ib.class.id) {
                                Ok(ib.slots[slot].clone())
                            } else if let Some(&slot) = ib.class.slot_index.get(name.as_ref()) {
                                ic.record(ib.class.id, slot);
                                Ok(ib.slots[slot].clone())
                            } else {
                                Err(format!(
                                    "instance of {} has no field '{}'",
                                    ib.class.name, name
                                ))
                            }
                        })
                        .map_err(|msg| self.rt(span, msg));
                }
                self.field_get(&obj, name.as_ref(), span)
            }
            RExpr::OptField { object, name, span } => {
                let object = *object;
                let obj = self.eval_r_atom(ctx, object, slots, env)?;
                match &obj {
                    Value::Null => Ok(Value::Null),
                    Value::Map(_) => match self.field_get(&obj, name.as_ref(), span) {
                        Ok(v) => Ok(v),
                        Err(_) => Ok(Value::Null),
                    },
                    _ => self.field_get(&obj, name.as_ref(), span),
                }
            }
            RExpr::New {
                class_slot,
                class_name,
                args,
                span,
            } => {
                let val_opt = match class_slot {
                    Some(slot) => Some(slots.get(*slot)),
                    None => lookup_env(env, slots.is_global, class_name),
                };
                let c = match val_opt {
                    Some(Value::Class(c)) => c,
                    Some(_) => {
                        return Err(self.rt(span, format!("'{}' is not a class", class_name)))
                    }
                    None => return Err(self.rt(span, format!("unknown class '{}'", class_name))),
                };
                let mut vals = Vec::with_capacity(args.len());
                for &a in args {
                    vals.push(self.eval_r_atom(ctx, a, slots, env)?);
                }
                self.new_instance(&c, vals, span)
            }
            RExpr::Await(inner, span) => {
                let inner = *inner;
                let v = self.eval_r(ctx, inner, slots, env)?;
                match v {
                    Value::Task(t) => match t.join() {
                        Ok(v) => Ok(v),
                        Err(msg) => {
                            if let Some(wc) = &self.wall_clock {
                                if wc.exceeded() {
                                    return Err(self.fatal(span, wc.message()));
                                }
                            }
                            if msg == "execution budget exhausted"
                                && self.budget.as_ref().is_some_and(|b| b.exhausted())
                            {
                                return Err(self.fatal(span, msg));
                            }
                            let mut d = Diagnostic::at(
                                Phase::Runtime,
                                span.clone(),
                                format!("task failed: {}", msg),
                            )
                            .with_trace(self.trace_frames(span));
                            if let Some(v) = t.thrown_value() {
                                d.thrown = Some(v);
                            }
                            Err(Flow::Error(Box::new(d)))
                        }
                    },
                    Value::Channel(c) => {
                        let val = c.recv();
                        if let Some(flow) = self.check_limits(span) {
                            return Err(flow);
                        }
                        Ok(val)
                    }
                    other => Err(self.rt(
                        span,
                        format!(
                            "await expects a task or a channel, found {}",
                            crate::value::type_name(&other)
                        ),
                    )),
                }
            }
        }
    }
}
