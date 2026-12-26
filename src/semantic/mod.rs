//! Semantic pass: name resolution, scope rules, privacy, interface
//! conformance, arity of statically known callees, a `main` requirement, and
//! optional *gradual* type checking (`spid3r check` enforces `: Type`
//! annotations; unannotated names stay dynamically typed).

mod ty;
use ty::Ty;

use std::collections::HashSet;

use crate::ast::*;
use crate::diagnostics::{Diagnostic, Lint, Phase, Span, SpidResult};
use crate::value::collections::{FxHashMap, FxHashSet};

/// Compact interned identifier handle used inside `Checker` scopes and
/// narrowing stacks so lexical lookups compare `u32` IDs instead of hashing
/// and cloning `String`s on every block/variable operation (COMP-01).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct SymId(u32);

/// Tombstone marker used to clear a narrowed entry without shifting
/// `narrowed_marks` indices.
const TOMBSTONE_SYM: SymId = SymId(u32::MAX);

type NarrowGuardPairs = (Vec<(SymId, Ty)>, Vec<(SymId, Ty)>);

#[derive(Default)]
struct SymInterner {
    map: FxHashMap<String, SymId>,
    strings: Vec<String>,
}

impl SymInterner {
    #[inline]
    fn intern(&mut self, s: &str) -> SymId {
        if let Some(&id) = self.map.get(s) {
            return id;
        }
        let id = SymId(self.strings.len() as u32);
        let owned = s.to_owned();
        self.strings.push(owned.clone());
        self.map.insert(owned, id);
        id
    }

    #[inline]
    fn lookup(&self, s: &str) -> Option<SymId> {
        self.map.get(s).copied()
    }

    #[inline]
    fn resolve(&self, id: SymId) -> &str {
        // SEM-02: never index unchecked — a stale/cross-interner SymId should
        // render as a placeholder rather than panic the compiler or LSP.
        self.strings
            .get(id.0 as usize)
            .map(String::as_str)
            .unwrap_or("<unknown>")
    }
}

/// Signature of a declared method, retained so call sites and `return`s inside
/// the method body can be type-checked.
#[derive(Clone)]
struct MethodInfo {
    vis: Vis,
    /// Parameter types, including `self` at index 0.
    params: Vec<Option<Box<TypeExpr>>>,
    /// Parameter names, including `self` at index 0.
    param_names: Vec<String>,
    ret: Option<Box<TypeExpr>>,
    /// Smallest accepted argument count *including* `self` (`self` is never
    /// defaulted, so it always contributes). Call sites pass one fewer.
    min_arity: usize,
}

impl MethodInfo {
    fn arity(&self) -> usize {
        self.params.len()
    }
}

/// Signature of a top-level (or nested) declared function.
#[derive(Clone)]
struct FuncInfo {
    arity: usize,
    /// Smallest accepted argument count (constant defaults are trailing-only,
    /// parser-enforced). `== arity` when no parameter has a default.
    min_arity: usize,
    is_variadic: bool,
    is_extern: bool,
    params: Vec<Option<Box<TypeExpr>>>,
    /// Parameter names in declaration order (for named arguments).
    param_names: Vec<String>,
    ret: Option<Box<TypeExpr>>,
    type_params: Vec<String>,
    type_bounds: Vec<Option<String>>,
}

#[derive(Clone)]
struct ClassInfo {
    parent: Option<String>,
    interfaces: Vec<String>,
    fields: FxHashMap<String, (Vis, Option<TypeExpr>)>,
    methods: FxHashMap<String, MethodInfo>,
    /// `abstract class` - cannot be instantiated.
    is_abstract: bool,
    /// Methods declared `abstract fn m();` here; a concrete subclass must
    /// provide them.
    abstracts: Vec<String>,
    type_params: Vec<String>,
    type_bounds: Vec<Option<String>>,
}

#[derive(Default)]
struct VarInfo {
    is_const: bool,
    class: Option<String>,
    /// Static type of the binding. `None` means dynamically typed (`Any`).
    ty: Option<Ty>,
    /// True when the binding entered scope through an `import`. Used to
    /// diagnose local declarations that shadow an imported binding (and
    /// imports that would shadow an existing local in the REPL).
    is_import: bool,
    /// What kind of binding this is, for the unused-* lints' wording.
    kind: BindKind,
    /// Set when the name is read. `pop_scope` reports the ones that never are.
    used: bool,
    /// Where the binding was declared, for the warning's snippet. Filled by
    /// `declare`, which already receives the span.
    decl: Option<Span>,
    /// Set when a typed non-nullable `let` binding was declared without an
    /// initializer (`let x: int;`) and cleared once definitely assigned.
    uninit: bool,
    /// For an import **alias** (`import "m" as mu`): the names the module
    /// exports as `public const`. A namespace is a read-only view of the
    /// module, so these must not be rebound through the alias
    /// (`mu["VERSION"] = 1`).
    import_consts: Option<Vec<String>>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum BindKind {
    #[default]
    Local,
    Param,
    Import,
}

struct Checker {
    syms: SymInterner,
    classes: FxHashMap<String, ClassInfo>,
    interfaces: FxHashMap<String, FxHashMap<String, (usize, Option<TypeExpr>)>>,
    funcs: FxHashMap<String, FuncInfo>,
    /// Scope 0 (file top-level) bindings stored in an `FxHashMap<SymId, VarInfo>`
    /// for O(1) lookup even in large multi-thousand-symbol files.
    globals: FxHashMap<SymId, VarInfo>,
    globals_open: bool,
    /// Flat lexical rib stack for nested scopes (depth >= 1). `push_scope`
    /// records `ribs.len()` in `rib_marks` with zero heap allocations per block;
    /// `pop_scope` drains `rib_marks.pop()..` and reuses the underlying buffer.
    ribs: Vec<(SymId, VarInfo)>,
    rib_marks: Vec<usize>,
    loop_depth: usize,
    loop_labels: Vec<Option<String>>,
    defer_depth: usize,
    fn_depth: usize,
    in_async: bool,
    in_main_fn: bool,
    current_class: Option<String>,
    current_ret: Option<Ty>,
    is_main: bool,
    source_file: String,
    /// Top-level `fn` names pass 1 pre-declared into scope[0]. They sit in
    /// scope before any `import` is processed even though they come later in
    /// source order, so the import handler uses this set to tell a later-in-
    /// this-chunk local fn from an earlier one (REPL `known` names).
    predeclared: FxHashSet<String>,
    /// Enum name -> variant names, for the exhaustiveness check.
    enums: FxHashMap<String, Vec<String>>,
    /// Variant name -> its enum, so a match can tell which enum it covers.
    variant_enum: FxHashMap<String, String>,
    /// Type aliases: `type Name<T> = Target;`.
    type_aliases: FxHashMap<String, (Vec<String>, TypeExpr)>,
    /// Externally-bound names (embedding API): host-registered natives and
    /// globals. They resolve as dynamic (`Any`) bindings — known but unchecked.
    externals: FxHashSet<String>,
    /// Warnings produced by the lints. Errors short-circuit the checker, so
    /// these are only collected on a successful check.
    warnings: Vec<Diagnostic>,
    /// Extra module search roots for embedded runs (host `add_module_dir`).
    module_dirs: Vec<std::path::PathBuf>,
    /// Erased generic parameter names, innermost last. A declaration's own
    /// `type_params` are pushed while its body (and its annotations) are
    /// checked, so `-> T` resolves as a type name instead of "unknown type".
    type_params: Vec<Vec<String>>,
    /// Unexported declarations in imported modules (name -> (module_display, kind))
    unexported_module_names: FxHashMap<String, (String, &'static str)>,
    /// Depth of `gui_on` handler arguments being checked. A `gui_on` handler
    /// MUST take an (event, payload) signature it may never read, so the
    /// unused-parameter lint stays silent for closures appearing directly as
    /// its handler argument (B3). Prefixing with `_` still works and remains
    /// the documented way for other callback-taking APIs.
    gui_handler_depth: usize,
    /// Flow-sensitive type narrowing overlay stack (R6.3) stored as a flat rib
    /// buffer + mark stack so blocks and guarded branches allocate zero HashMaps.
    narrowed_ribs: Vec<(SymId, Ty)>,
    narrowed_marks: Vec<usize>,
    /// Imported public function signatures (plain and selective imports), kept
    /// separate from `funcs` so `--dump-registry-json` stays local-only.
    imported_funcs: FxHashMap<String, FuncInfo>,
    /// Imported namespace-aliased function signatures (`alias -> fn -> info`).
    imported_ns_funcs: FxHashMap<String, FxHashMap<String, FuncInfo>>,
    /// Transitive ancestor classes loaded across module boundaries for
    /// inheritance lookup without polluting this module's value scope (LB-39).
    ancestor_classes: FxHashMap<String, ClassInfo>,
    /// Span of the outermost expression of a `Stmt::Expr(e)` currently being
    /// checked, so void-returning mutators (`xs.sort();`) stay silent when
    /// discarded as statements and warn only when consumed as values (LB-41).
    expr_stmt_root: Option<Span>,
    /// Multi-error collection buffer used by `check_file_collect` (`sp check`, LB-24).
    collect_errors: bool,
    errors: Vec<Diagnostic>,
    /// Per-lexical-scope local slot count (parallel to scope depth) and the stack
    /// of function-root scope indices so `check` enforces the VM's 255-local
    /// limit per function (N-2).
    scope_slot_counts: Vec<usize>,
    fn_scope_base: Vec<usize>,
    /// Scoped AST cache for imported modules so pass-1 type scanning and pass-2
    /// value binding share parallel-parsed ASTs without re-reading disk (COMP-01).
    parsed_modules: crate::modules::ParsedModuleCache,
    /// Declaration spans for top-level symbols (`fn`, `class`, `enum`, `interface`,
    /// `let`, `const`) used to attach secondary diagnostic labels (`DX-01`).
    decl_spans: FxHashMap<String, Span>,
    /// When true (`@strict` or `--strict-types`, `p3_t3`), public APIs must
    /// carry explicit non-`any` type annotations.
    strict_types: bool,
}

pub fn check(program: &Program, is_main: bool) -> SpidResult<()> {
    check_file(program, is_main, "<memory>")
}

pub fn check_file(program: &Program, is_main: bool, source_file: &str) -> SpidResult<()> {
    check_file_with(program, is_main, source_file, &Externals::default())
}

/// Like [`check_file`], but also returns the lint warnings.
///
/// Errors still short-circuit: a file that does not check produces no warnings.
/// Callers that only care about validity keep using `check_file`.
pub fn check_file_with_warnings(
    program: &Program,
    is_main: bool,
    source_file: &str,
) -> Result<Vec<Diagnostic>, Diagnostic> {
    let mut c = Checker::new(is_main, source_file);
    c.check_program(program)?;
    // Warnings surface when a scope closes, which is inside-out; sort them so
    // they read top-to-bottom like the source.
    c.warnings.sort_by_key(|w| {
        w.span
            .as_ref()
            .map(|s| (s.line, s.col))
            .unwrap_or((u32::MAX, u32::MAX))
    });
    Ok(c.warnings)
}

/// Like [`check_file_with_warnings`], but collects multiple semantic errors
/// across statements/functions in a single run instead of stopping at the first
/// error (LB-24, used by `spid3r check` and the LSP).
pub fn check_file_collect(
    program: &Program,
    is_main: bool,
    source_file: &str,
) -> Result<Vec<Diagnostic>, Vec<Diagnostic>> {
    check_file_collect_strict(program, is_main, source_file, false)
}

/// Like [`check_file_collect`], optionally enforcing `--strict-types` (`p3_t3`).
pub fn check_file_collect_strict(
    program: &Program,
    is_main: bool,
    source_file: &str,
    strict_types: bool,
) -> Result<Vec<Diagnostic>, Vec<Diagnostic>> {
    let mut c = Checker::new(is_main, source_file);
    c.strict_types = strict_types || program.strict_types;
    c.collect_errors = true;
    if let Err(e) = c.check_program(program) {
        c.errors.push(e);
    }
    if !c.errors.is_empty() {
        c.errors.sort_by_key(|d| {
            d.span
                .as_ref()
                .map(|s| (s.line, s.col))
                .unwrap_or((u32::MAX, u32::MAX))
        });
        return Err(c.errors);
    }
    c.warnings.sort_by_key(|w| {
        w.span
            .as_ref()
            .map(|s| (s.line, s.col))
            .unwrap_or((u32::MAX, u32::MAX))
    });
    Ok(c.warnings)
}

/// Externally-visible configuration for embedded runs: host-bound names
/// (dynamic, unchecked) and extra module search roots.
#[derive(Default, Clone)]
pub struct Externals {
    /// Host-registered natives and globals (embedding API).
    pub names: HashSet<String>,
    /// Module search roots appended after the standard ones.
    pub module_dirs: Vec<std::path::PathBuf>,
    /// Enforce explicit non-`any` type annotations on public declarations (`p3_t3`).
    pub strict_types: bool,
}

/// Like [`check_file`], but with EXTERNALLY-BOUND names (embedding API):
/// host-registered natives and globals. They resolve as dynamically typed
/// (`Any`) bindings — callable, assignable, unchecked — exactly like the
/// stdlib natives the checker treats as builtin functions. Scripts may
/// shadow them with `let` (which overwrites the host binding at runtime).
/// `externals.module_dirs` extends the import search path so scripts can
/// import modules the host ships alongside it.
pub fn check_file_with(
    program: &Program,
    is_main: bool,
    source_file: &str,
    externals: &Externals,
) -> SpidResult<()> {
    let mut c = Checker::new(is_main, source_file);
    c.externals = externals.names.iter().cloned().collect();
    c.module_dirs = externals.module_dirs.clone();
    c.strict_types = externals.strict_types || program.strict_types;
    c.check_program(program).map(|_| ())
}

/// The declaration registry as deterministic JSON (SH-5 oracle tooling,
/// roadmap 3.1): classes, interfaces, enums, top-level functions and imports,
/// emitted in source order. The check runs first — a file that does not check
/// has no registry. The self-host checker (selfhost/semantic.matrix) must
/// produce byte-identical output; consumed by
/// tools/selfhost/selfhost_semantic_parity.sh.
pub fn registry_json(
    program: &Program,
    is_main: bool,
    source_file: &str,
) -> Result<String, Diagnostic> {
    let mut c = Checker::new(is_main, source_file);
    c.check_program(program)?;

    fn jstr(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for ch in s.chars() {
            match ch {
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

    fn opt_str(v: &Option<String>) -> String {
        match v {
            Some(s) => jstr(s),
            None => "null".to_string(),
        }
    }

    let mut out = String::new();
    out.push_str("{\"file\":");
    out.push_str(&jstr(source_file));
    out.push_str(",\"classes\":[");
    let mut first = true;
    for s in &program.stmts {
        if let crate::ast::Stmt::Class(cl) = s {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"name\":");
            out.push_str(&jstr(&cl.name));
            out.push_str(&format!(
                ",\"vis\":\"{}\"",
                if cl.vis == crate::ast::Vis::Public {
                    "public"
                } else {
                    "private"
                }
            ));
            out.push_str(&format!(",\"is_abstract\":{}", cl.is_abstract));
            out.push_str(",\"abstracts\":[");
            for (i, a) in cl.abstracts.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&jstr(a));
            }
            out.push_str("],\"parent\":");
            out.push_str(&opt_str(&cl.parent));
            out.push_str(",\"interfaces\":[");
            for (i, a) in cl.interfaces.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&jstr(a));
            }
            out.push_str("],\"type_params\":[");
            for (i, a) in cl.type_params.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&jstr(a));
            }
            out.push_str("],\"fields\":[");
            for (i, f) in cl.fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"name\":{},\"vis\":\"{}\"}}",
                    jstr(&f.name),
                    if f.vis == crate::ast::Vis::Public {
                        "public"
                    } else {
                        "private"
                    }
                ));
            }
            out.push_str("],\"methods\":[");
            for (i, m) in cl.methods.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let mname = m.name.clone().unwrap_or_default();
                out.push_str(&format!(
                    "{{\"name\":{},\"vis\":\"{}\",\"arity\":{},\"min_arity\":{},\"is_async\":{}}}",
                    jstr(&mname),
                    if m.vis == crate::ast::Vis::Public {
                        "public"
                    } else {
                        "private"
                    },
                    m.params.len(),
                    m.min_arity(),
                    m.is_async
                ));
            }
            out.push_str("]}");
        }
    }
    out.push_str("],\"interfaces\":[");
    let mut first = true;
    for s in &program.stmts {
        if let crate::ast::Stmt::Interface(i) = s {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"name\":");
            out.push_str(&jstr(&i.name));
            out.push_str(&format!(
                ",\"vis\":\"{}\"",
                if i.vis == crate::ast::Vis::Public {
                    "public"
                } else {
                    "private"
                }
            ));
            out.push_str(",\"methods\":[");
            for (n, (mname, params, _, _)) in i.methods.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"name\":{},\"arity\":{}}}",
                    jstr(mname),
                    params.len()
                ));
            }
            out.push_str("],\"defaults\":[");
            for (n, dm) in i.default_methods.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"name\":{},\"arity\":{}}}",
                    jstr(dm.name.as_deref().unwrap_or("")),
                    dm.params.len()
                ));
            }
            out.push_str("]}");
        }
    }
    out.push_str("],\"enums\":[");
    let mut first = true;
    for s in &program.stmts {
        if let crate::ast::Stmt::Enum(e) = s {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"name\":");
            out.push_str(&jstr(&e.name));
            out.push_str(&format!(
                ",\"vis\":\"{}\"",
                if e.vis == crate::ast::Vis::Public {
                    "public"
                } else {
                    "private"
                }
            ));
            out.push_str(",\"variants\":[");
            for (n, v) in e.variants.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"name\":{},\"nfields\":{}}}",
                    jstr(&v.name),
                    v.fields.len()
                ));
            }
            out.push_str("]}");
        }
    }
    out.push_str("],\"functions\":[");
    let mut first = true;
    for s in &program.stmts {
        if let crate::ast::Stmt::Fn(f) = s {
            if !first {
                out.push(',');
            }
            first = false;
            let name = f.name.clone().unwrap_or_default();
            out.push_str("{\"name\":");
            out.push_str(&jstr(&name));
            out.push_str(&format!(
                ",\"vis\":\"{}\"",
                if f.vis == crate::ast::Vis::Public {
                    "public"
                } else {
                    "private"
                }
            ));
            out.push_str(&format!(
                ",\"is_async\":{},\"is_extern\":{}",
                f.is_async, f.is_extern
            ));
            out.push_str(&format!(
                ",\"arity\":{},\"min_arity\":{}",
                f.params.len(),
                f.min_arity()
            ));
            out.push_str(",\"param_names\":[");
            for (i, p) in f.params.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&jstr(&p.name));
            }
            out.push_str("],\"ret\":");
            out.push_str(&match &f.ret {
                Some(t) => jstr(&t.name),
                None => "null".to_string(),
            });
            out.push('}');
        }
    }
    out.push_str("],\"imports\":[");
    let mut first = true;
    for s in &program.stmts {
        if let crate::ast::Stmt::Import { path, alias, .. } = s {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"path\":");
            out.push_str(&jstr(path));
            out.push_str(",\"alias\":");
            out.push_str(&opt_str(alias));
            out.push('}');
        }
    }
    out.push_str(
        "]}
",
    );
    Ok(out)
}

/// Names a chunk of code binds at its top level. The REPL uses this to carry
/// bindings from one line to the next.
pub fn declared_names(program: &Program) -> Vec<String> {
    let mut out = Vec::new();
    for s in &program.stmts {
        match s {
            Stmt::Fn(f) => {
                if let Some(n) = &f.name {
                    out.push(n.clone());
                }
            }
            Stmt::Class(c) => out.push(c.name.clone()),
            Stmt::Interface(i) => out.push(i.name.clone()),
            Stmt::Enum(e) => {
                out.push(e.name.clone());
                for v in &e.variants {
                    out.push(v.name.clone());
                }
            }
            Stmt::Let { name, .. } | Stmt::Const { name, .. } => out.push(name.clone()),
            _ => {}
        }
    }
    out
}

/// Check one REPL chunk. `known` holds the names bound by earlier lines, so a
/// later line can refer to them.
pub fn check_repl(program: &Program, known: &[String]) -> SpidResult<()> {
    check_repl_in(program, known, "<repl>")
}

/// Like [`check_repl`], but with an explicit source file so the import
/// resolver can locate modules relative to it (used to exercise REPL-style
/// chunk checking against real module files).
pub fn check_repl_in(program: &Program, known: &[String], source_file: &str) -> SpidResult<()> {
    let mut c = Checker::new(false, source_file);
    for n in known {
        let id = c.syms.intern(n);
        c.globals.insert(
            id,
            VarInfo {
                is_const: false,
                class: None,
                ty: None,
                is_import: false,
                ..Default::default()
            },
        );
    }
    c.check_program(program)
}

impl Checker {
    /// A type-mismatch diagnostic with the suggestion users actually need:
    /// annotations are compile-time only, so the fix is either `any` or a
    /// conversion.
    fn is_nullable_or_union(t: &Ty) -> bool {
        matches!(t, Ty::Null | Ty::Nullable(_) | Ty::Union(_))
    }

    fn check_binop_types(
        &self,
        op: BinOp,
        lt: &Ty,
        rt: &Ty,
        span: &Span,
    ) -> Result<(), Diagnostic> {
        if matches!(op, BinOp::Eq | BinOp::Ne) {
            return Ok(());
        }
        if !Self::is_nullable_or_union(lt) && !Self::is_nullable_or_union(rt) {
            return Ok(());
        }
        let ok = match op {
            BinOp::Add => {
                (Self::ty_all_numeric(lt) && Self::ty_all_numeric(rt))
                    || (Self::ty_all_str(lt) && Self::ty_all_str(rt))
                    || (Self::ty_all_list(lt) && Self::ty_all_list(rt))
            }
            BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                Self::ty_all_numeric(lt) && Self::ty_all_numeric(rt)
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                (Self::ty_all_numeric(lt) && Self::ty_all_numeric(rt))
                    || (Self::ty_all_str(lt) && Self::ty_all_str(rt))
            }
            BinOp::Eq | BinOp::Ne => true,
        };
        if !ok {
            let op_s = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Mod => "%",
                BinOp::Lt => "<",
                BinOp::Le => "<=",
                BinOp::Gt => ">",
                BinOp::Ge => ">=",
                BinOp::Eq => "==",
                BinOp::Ne => "!=",
            };
            return Err(self.mismatch(
                span,
                format!(
                    "cannot apply operator '{}' to {} and {}",
                    op_s,
                    lt.detail_name(),
                    rt.detail_name()
                ),
            ));
        }
        Ok(())
    }

    fn ty_all_numeric(t: &Ty) -> bool {
        match t {
            Ty::Int | Ty::Float | Ty::Any => true,
            Ty::Union(ms) => !ms.is_empty() && ms.iter().all(Self::ty_all_numeric),
            _ => false,
        }
    }

    fn ty_all_str(t: &Ty) -> bool {
        match t {
            Ty::Str | Ty::Any => true,
            Ty::Union(ms) => !ms.is_empty() && ms.iter().all(Self::ty_all_str),
            _ => false,
        }
    }

    fn ty_all_list(t: &Ty) -> bool {
        match t {
            Ty::Coll(name, _) if name == "list" => true,
            Ty::Any => true,
            Ty::Union(ms) => !ms.is_empty() && ms.iter().all(Self::ty_all_list),
            _ => false,
        }
    }

    fn mismatch(&self, span: &Span, msg: String) -> Diagnostic {
        self.err(span, msg).with_help(
            "annotations are checked before the program runs; use `any` to opt out, \
             or convert explicitly with string(x) / int(x) / float(x)",
        )
    }

    fn new(is_main: bool, source_file: &str) -> Checker {
        Checker {
            syms: SymInterner::default(),
            classes: FxHashMap::default(),
            interfaces: FxHashMap::default(),
            funcs: FxHashMap::default(),
            globals: FxHashMap::default(),
            globals_open: true,
            ribs: Vec::with_capacity(64),
            rib_marks: Vec::with_capacity(16),
            loop_depth: 0,
            loop_labels: Vec::new(),
            defer_depth: 0,
            fn_depth: 0,
            in_async: false,
            in_main_fn: false,
            current_class: None,
            current_ret: None,
            is_main,
            source_file: source_file.to_string(),
            predeclared: FxHashSet::default(),
            warnings: Vec::new(),
            enums: FxHashMap::default(),
            variant_enum: FxHashMap::default(),
            type_aliases: FxHashMap::default(),
            externals: FxHashSet::default(),
            module_dirs: Vec::new(),
            type_params: Vec::new(),
            unexported_module_names: FxHashMap::default(),
            gui_handler_depth: 0,
            narrowed_ribs: Vec::with_capacity(32),
            narrowed_marks: vec![0],
            imported_funcs: FxHashMap::default(),
            imported_ns_funcs: FxHashMap::default(),
            ancestor_classes: FxHashMap::default(),
            expr_stmt_root: None,
            collect_errors: false,
            errors: Vec::new(),
            scope_slot_counts: vec![0],
            fn_scope_base: Vec::new(),
            parsed_modules: crate::modules::ParsedModuleCache::default(),
            decl_spans: FxHashMap::default(),
            strict_types: false,
        }
    }

    fn check_strict_type_ann(
        &self,
        ty: Option<&TypeExpr>,
        span: &Span,
        what: &str,
    ) -> SpidResult<()> {
        if !self.strict_types {
            return Ok(());
        }
        match ty {
            None => Err(self
                .err(
                    span,
                    format!(
                        "strict-types: {} requires an explicit type annotation",
                        what
                    ),
                )
                .with_help(
                    "add a concrete type annotation (not `any`), or remove @strict/--strict-types",
                )),
            Some(t) => {
                if matches!(self.resolve_type(t), Ty::Any) {
                    Err(self
                        .err(
                            &t.span,
                            format!("strict-types: {} cannot use untyped 'any' annotation", what),
                        )
                        .with_help("replace `any` with a concrete type annotation"))
                } else {
                    Ok(())
                }
            }
        }
    }

    fn func_info_from_proto(f: &FnProto) -> FuncInfo {
        FuncInfo {
            arity: f.params.len(),
            min_arity: f.min_arity(),
            is_variadic: f.is_variadic,
            is_extern: f.is_extern,
            params: f.params.iter().map(|p| p.ty.clone()).collect(),
            param_names: f.params.iter().map(|p| p.name.clone()).collect(),
            ret: f.ret.clone(),
            type_params: f.type_params.clone(),
            type_bounds: f.type_bounds.clone(),
        }
    }
}

const BUILTIN_CONSTRUCTORS: &[&str] = &[
    "list",
    "vec",
    "stack",
    "queue",
    "deque",
    "linked_list",
    "singly_linked_list",
    "doubly_linked_list",
    "map",
    "set",
    "tuple",
    "binary_tree",
    "bst",
    "heap",
    "priority_queue",
    "graph",
    "hash_table",
    "trie",
    "matrix",
    "matrix_from_list",
    "vector",
    "bytes",
    "ring_buffer",
    "bag",
    "ref",
    "weak_map",
    "fixed_array",
    "channel",
    "mutex",
    "rwlock",
    "atomic_int",
    "some",
    "none",
    "ok",
    "err",
];

/// Hand-maintained list of builtin function names accepted by the semantic
/// pass. SEM-04: this must stay in lock-step with `stdlib::builtin_defs()`;
/// `audit_native_registry_tests` asserts both directions so a newly added
/// native cannot be missing from the checker (or linger here after removal).
///
/// SEM-03: names with a `__` prefix are internal implementation fast paths
/// used by the shipped `stdlib/*.matrix` modules (`__http_text`,
/// `__http_json`, `__http_serve_reactor`, `__http_fetch`, `__multipart_parse`,
/// `__multipart_build`). They are not public API and every I/O-bearing one is
/// capability-gated (listed in `embed::Capability::natives()`), so
/// `--sandbox`, `--untrusted`, `security.deny_network` and `Engine::deny`
/// replace them with the same sandbox stub as their public counterparts.
const BUILTIN_FUNCTIONS: &[&str] = &[
    "print",
    "println",
    "assert",
    "assert_eq",
    "weak",
    "deref",
    "eprint",
    "read_line",
    "read_file",
    "write_file",
    "write_file_atomic",
    "file_exists",
    "file_delete",
    "remove_file",
    "rename",
    "copy_file",
    "list_dir",
    "is_dir",
    "is_file",
    "file_size",
    "file_mtime",
    "fs_stat",
    "cwd",
    "chdir",
    "exe_path",
    "env_set",
    "path_join",
    "basename",
    "dirname",
    "path_ext",
    "is_ok",
    "is_err",
    "dir_create",
    "dir_remove",
    "sleep_ms",
    "now",
    "env",
    "args",
    "gui_args",
    "spawn_process",
    "run_payload",
    "run_payload_strict",
    "exec_capture",
    "yield",
    "task_count",
    "len",
    "abs",
    "sqrt",
    "pow",
    "min",
    "max",
    "clamp",
    "floor",
    "ceil",
    "round",
    "trunc",
    "sign",
    "exp",
    "ln",
    "log10",
    "log2",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "is_nan",
    "is_inf",
    "atan2",
    "hypot",
    "float_or",
    "nan",
    "inf",
    "random_float",
    "random_normal",
    "sha256",
    "sha256_bytes",
    "sha384",
    "sha512",
    "ed25519_keypair",
    "ed25519_sign",
    "ed25519_verify",
    "hmac_sha256",
    "hmac_sha256_bytes",
    "hmac_sha512",
    "pbkdf2_sha256",
    "hkdf_sha256",
    "hkdf_sha256_bytes",
    "secure_compare",
    "constant_time_eq",
    "aead_aes256_gcm_seal",
    "aead_aes256_gcm_open",
    "random_bytes",
    "chr",
    "ord",
    "crc32",
    "crc32c",
    "adler32",
    "deflate",
    "inflate",
    "gzip_compress",
    "gunzip",
    "zlib_compress",
    "unzlib",
    "zip_create",
    "zip_read",
    "zip_list",
    "msgpack_encode",
    "msgpack_decode",
    "cbor_encode",
    "cbor_decode",
    "pb_encode",
    "pb_decode",
    "fft",
    "ifft",
    "scrypt",
    "pg_close",
    "pg_exec",
    "pg_query",
    "pg_connect",
    "mysql_close",
    "mysql_exec",
    "mysql_query",
    "mysql_connect",
    "argon2",
    "bcrypt_hash",
    "bcrypt_verify",
    "png_decode",
    "png_encode",
    "wav_decode",
    "wav_encode",
    "pdf_write",
    "pdf_escape",
    "base64_encode",
    "base64_decode",
    "base64_url_encode",
    "base64_url_decode",
    "hex_encode",
    "hex_decode",
    "base32_encode",
    "base32_decode",
    "int",
    "float",
    "string",
    "bool",
    // desugaring targets for the bitwise operators
    "bit_and",
    "bit_or",
    "bit_xor",
    "shl",
    "shr",
    "random_int",
    "json_parse",
    "json_write",
    "spid3rinfo",
    "config_get",
    "config_set",
    "config_reload",
    "type_of",
    "is_failure",
    "gc_collect",
    "gc_live_cells",
    "gc_stats",
    "iobuf",
    "arena_slice",
    // networking (src/stdlib/net.rs)
    // Internal `__`-prefixed fast paths live here too; see the doc comment on
    // BUILTIN_FUNCTIONS (SEM-03) — they are capability-gated, not public API.
    "tcp_listen",
    "tcp_listen_opts",
    "tcp_accept",
    "tcp_accept_timeout",
    "tls_listen",
    "tls_accept",
    "tls_accept_upgrade",
    "tls_connect",
    "tls_upgrade",
    "tls_peer_cert",
    "uds_listen",
    "uds_connect",
    "tcp_connect",
    "tcp_read",
    "tcp_read_bytes",
    "tcp_read_into",
    "tcp_read_exact",
    "tcp_write_bytes",
    "tcp_write",
    "tcp_write_from",
    "tcp_close",
    "tcp_shutdown",
    "tcp_set_nodelay",
    "tcp_local_addr",
    "tcp_peer_addr",
    "tcp_set_timeout",
    "tcp_poll",
    "poller_open",
    "poller_add",
    "poller_mod",
    "poller_del",
    "poller_wait",
    "poller_close",
    "dns_lookup",
    "after_ms",
    "every_ms",
    "timer_cancel",
    "timer_pending",
    "timer_check",
    "event_loop_run",
    "event_loop_stop",
    "on_readable",
    "on_writable",
    "on_timer",
    "event_loop_unwatch",
    "tcp_recv_to_file",
    "tcp_send_file",
    "yamring_open",
    "yamring_submit_poll",
    "yamring_submit_send_iobuf",
    "yamring_submit_recv_iobuf",
    "yamring_submit_pread_iobuf",
    "yamring_submit_pwrite_iobuf",
    "yamring_submit_fsync",
    "yamring_enter",
    "yamring_drain_cqe",
    "yamring_close",
    "ws_connect",
    "ws_accept",
    "ws_send",
    "ws_send_bytes",
    "ws_recv",
    "ws_close",
    "udp_bind",
    "udp_local_addr",
    "udp_send_to",
    "udp_recv_from",
    "udp_recv_bytes",
    "udp_join_multicast",
    "udp_leave_multicast",
    "udp_set_multicast_ttl",
    "udp_set_broadcast",
    "udp_set_timeout",
    "udp_close",
    "http_read_request",
    "http_write_response",
    "http_write_response_chunk",
    "http_respond_json",
    "__http_serve_reactor",
    "__http_text",
    "__http_json",
    "http_fetch",
    "__http_fetch",
    "multipart_parse",
    "__multipart_parse",
    "multipart_build",
    "__multipart_build",
    "shutdown_requested",
    "request_shutdown",
    "reset_shutdown",
    "signal_requested",
    "url_decode",
    "url_encode",
    // binary I/O and npy
    "read_bytes",
    "bytes_concat",
    "write_bytes",
    "save_npy",
    "load_npy",
    "file_open",
    "file_read",
    "file_read_line",
    "file_write",
    "file_pread",
    "file_pwrite",
    "file_seek",
    "file_tell",
    "file_flush",
    "file_fsync",
    "file_fdatasync",
    "file_truncate",
    "dir_fsync",
    "file_lock",
    "file_unlock",
    "file_close",
    "fs_watch",
    "fs_watch_poll",
    "fs_watch_close",
    // csv
    "read_csv",
    "parse_csv",
    "write_csv",
    // regex
    "regex_match",
    "regex_find",
    "regex_find_all",
    "regex_replace",
    "regex_split",
    "regex_captures",
    // datetime
    "unix_time",
    "now_ms",
    "now_us",
    "now_ns",
    "elapsed_ms",
    "unix_ms",
    "datetime_parts",
    "datetime_from_parts",
    "format_datetime",
    // time zones (src/stdlib/tz.rs) and Unicode (src/stdlib/unicode.rs)
    "tz_names",
    "tz_info",
    "tz_parts",
    "tz_from_parts",
    "tz_format",
    "tz_version",
    "unicode_normalize",
    "unicode_is_normalized",
    "unicode_casefold",
    "unicode_strip_marks",
    "unicode_combining_class",
    "unicode_version",
    // sqlite database (src/stdlib/db.rs)
    "db_open",
    // Phase 7 additions (LB-27, LB-37, LB-44, LB-45, LB-57)
    "json_stringify",
    "exec_shell",
    "join",
    "range",
    "view_of",
    "format",
    "to_fixed",
    "to_sci",
    "float_bits",
    "bits_float",
    "float32_bits",
    "bits_float32",
    "log_escape",
    "ansi_strip",
    "os_name",
    "os_arch",
    "os_pid",
    "os_hostname",
    "os_cpu_count",
    "proc_spawn",
    "proc_write",
    "proc_close_stdin",
    "proc_read",
    "proc_read_err",
    "proc_read_line",
    "proc_try_wait",
    "proc_wait",
    "proc_kill",
    "proc_pid",
    "proc_close",
    "proc_resize",
    // Kernel / freestanding hardware intrinsics (`--profile=kernel`)
    "mmio_read8",
    "mmio_read16",
    "mmio_read32",
    "mmio_read64",
    "mmio_write8",
    "mmio_write16",
    "mmio_write32",
    "mmio_write64",
    "port_in8",
    "port_in16",
    "port_in32",
    "port_out8",
    "port_out16",
    "port_out32",
    "rdmsr",
    "wrmsr",
    "cpu_pause",
    "memory_barrier",
];

/// GUI natives known to this build (enabled when `feature = "gui"` or compiling
/// for `wasm32` where `web/spid3r.js` bridges the DOM UI; empty on native
/// headless `--no-default-features` builds).
#[cfg(any(feature = "gui", target_arch = "wasm32"))]
pub fn gui_builtins() -> &'static [&'static str] {
    crate::stdlib::GUI_NATIVE_NAMES
}

#[cfg(not(any(feature = "gui", target_arch = "wasm32")))]
pub fn gui_builtins() -> &'static [&'static str] {
    &[]
}

/// Return type of a handful of builtin functions, used to give call sites a
/// precise static type. Anything not listed returns `Any`.
fn builtin_return_type(name: &str) -> Option<Ty> {
    Some(match name {
        "int" | "len" | "abs" | "random_int" | "now" | "now_ms" | "now_us" | "now_ns"
        | "elapsed_ms" | "unix_time" | "unix_ms" | "float_bits" | "float32_bits" | "os_pid"
        | "os_cpu_count" => Ty::Int,
        // Every 1-arg scalar math builtin (plus the 2-/3-arg float helpers
        // and the random float generators) answers with a float.
        "float" | "sqrt" | "pow" | "clamp" | "floor" | "ceil" | "round" | "trunc" | "sign"
        | "exp" | "ln" | "log10" | "log2" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan"
        | "atan2" | "hypot" | "float_or" | "nan" | "inf" | "random_float" | "random_normal"
        | "bits_float" | "bits_float32" => Ty::Float,
        "is_nan" | "is_inf" | "is_ok" | "is_err" => Ty::Bool,
        "secure_compare" | "constant_time_eq" | "ed25519_verify" => Ty::Bool,
        "string" | "join" | "format" | "to_fixed" | "to_sci" | "json_write" | "json_stringify"
        | "log_escape" | "ansi_strip" | "os_name" | "os_arch" | "os_hostname" => Ty::Str,
        "range" => Ty::Coll("list".to_string(), Some(Box::new(Ty::Int))),
        "bit_and" | "bit_or" | "bit_xor" | "shl" | "shr" => Ty::Int,
        "sha256" | "sha384" | "sha512" | "hmac_sha256" | "hmac_sha512" | "pbkdf2_sha256"
        | "ed25519_sign" => Ty::Str,
        "crc32" | "crc32c" | "adler32" => Ty::Int,
        "scrypt" => Ty::Str,
        "argon2" => Ty::Str,
        "bcrypt_hash" => Ty::Str,
        "bcrypt_verify" => Ty::Bool,
        "chr" => Ty::Str,
        "ord" => Ty::Int,
        "base64_encode" | "base64_url_encode" => Ty::Str,
        "bool" => Ty::Bool,
        "type_of" => Ty::Str,
        "is_failure" => Ty::Bool,
        // LB-04 / LB-09: operational I/O, process, and codec builtins return Result.
        "read_file"
        | "write_file"
        | "write_file_atomic"
        | "read_bytes"
        | "write_bytes"
        | "rename"
        | "copy_file"
        | "file_size"
        | "file_mtime"
        | "fs_stat"
        | "list_dir"
        | "file_delete"
        | "remove_file"
        | "dir_create"
        | "dir_remove"
        | "cwd"
        | "exe_path"
        | "fs_watch"
        | "fs_watch_poll"
        | "fs_watch_close"
        | "file_pread"
        | "file_pwrite"
        | "file_fdatasync"
        | "file_truncate"
        | "dir_fsync"
        | "chdir"
        | "env_set"
        | "spawn_process"
        | "exec_capture"
        | "exec_shell"
        | "proc_spawn"
        | "proc_write"
        | "proc_close_stdin"
        | "proc_read"
        | "proc_read_err"
        | "proc_read_line"
        | "proc_try_wait"
        | "proc_wait"
        | "proc_kill"
        | "proc_pid"
        | "proc_close"
        | "proc_resize"
        | "tcp_read_bytes"
        | "tcp_read_into"
        | "tcp_write_from"
        | "tls_accept_upgrade"
        | "poller_open"
        | "poller_add"
        | "poller_mod"
        | "poller_del"
        | "poller_wait"
        | "poller_close"
        | "tcp_shutdown"
        | "tcp_set_nodelay"
        | "udp_recv_bytes"
        | "udp_set_timeout"
        | "dns_lookup"
        | "tls_peer_cert"
        | "hkdf_sha256"
        | "aead_aes256_gcm_seal"
        | "aead_aes256_gcm_open"
        | "random_bytes"
        | "read_csv"
        | "parse_csv"
        | "inflate"
        | "gunzip"
        | "unzlib"
        | "zip_list"
        | "zip_read"
        | "msgpack_decode"
        | "cbor_decode"
        | "pb_decode"
        | "png_decode"
        | "wav_decode"
        | "tz_info"
        | "jwt_verify"
        | "gui_blob_put"
        | "gui_blob_delete" => Ty::Coll("result".to_string(), None),
        "deflate" | "gzip_compress" | "zlib_compress" | "sha256_bytes" | "hmac_sha256_bytes"
        | "hkdf_sha256_bytes" => Ty::Coll("bytes".to_string(), None),
        // Lookup builtins with an absent outcome return Option.
        "env" => Ty::Coll("option".to_string(), None),
        _ => return None,
    })
}

impl Checker {
    fn collect_pattern_bindings(p: &Pattern, out: &mut Vec<(String, Span)>) {
        match p {
            Pattern::Wild | Pattern::Literal(_) | Pattern::Range { .. } => {}
            Pattern::Bind(name) => {
                if name != "_" {
                    out.push((name.clone(), p.span()));
                }
            }
            Pattern::Variant { args, .. } => {
                for a in args {
                    Self::collect_pattern_bindings(a, out);
                }
            }
            Pattern::List { elems, rest, span } => {
                for e in elems {
                    Self::collect_pattern_bindings(e, out);
                }
                if let Some(r) = rest {
                    if r != "_" {
                        out.push((r.clone(), span.clone()));
                    }
                }
            }
            Pattern::Map { entries, .. } => {
                for (_, ep) in entries {
                    Self::collect_pattern_bindings(ep, out);
                }
            }
            Pattern::At { name, pat, span } => {
                if name != "_" {
                    out.push((name.clone(), span.clone()));
                }
                Self::collect_pattern_bindings(pat, out);
            }
            Pattern::Or { alts, .. } => {
                if let Some(first) = alts.first() {
                    Self::collect_pattern_bindings(first, out);
                }
            }
        }
    }

    fn validate_pattern_only(&mut self, p: &Pattern) -> SpidResult<()> {
        match p {
            Pattern::Wild | Pattern::Bind(_) | Pattern::Literal(_) => Ok(()),
            Pattern::Range { lo, hi, .. } => {
                self.check_expr(lo)?;
                self.check_expr(hi)
            }
            Pattern::Variant { name, args, span } => {
                if !self.variant_enum.contains_key(name) && !self.known(name) {
                    return Err(self.err(
                        span,
                        format!("unknown enum variant '{}' in a match pattern", name),
                    ));
                }
                for a in args {
                    self.validate_pattern_only(a)?;
                }
                Ok(())
            }
            Pattern::List { elems, .. } => {
                for e in elems {
                    self.validate_pattern_only(e)?;
                }
                Ok(())
            }
            Pattern::Map { entries, .. } => {
                for (_, ep) in entries {
                    self.validate_pattern_only(ep)?;
                }
                Ok(())
            }
            Pattern::At { pat, .. } => self.validate_pattern_only(pat),
            Pattern::Or { alts, span } => {
                for a in alts {
                    self.validate_pattern_only(a)?;
                }
                let mut first_names: Vec<String> = Vec::new();
                if let Some(first) = alts.first() {
                    let mut bs = Vec::new();
                    Self::collect_pattern_bindings(first, &mut bs);
                    first_names = bs.into_iter().map(|(n, _)| n).collect();
                    first_names.sort();
                    first_names.dedup();
                }
                for alt in alts.iter().skip(1) {
                    let mut bs = Vec::new();
                    Self::collect_pattern_bindings(alt, &mut bs);
                    let mut names: Vec<String> = bs.into_iter().map(|(n, _)| n).collect();
                    names.sort();
                    names.dedup();
                    if names != first_names {
                        return Err(
                            self.err(span, "or-pattern alternatives must bind the same names")
                        );
                    }
                }
                Ok(())
            }
        }
    }

    /// Declare the names a pattern binds inside the arm's scope.
    fn declare_pattern(&mut self, p: &Pattern) -> SpidResult<()> {
        self.validate_pattern_only(p)?;
        let mut binds = Vec::new();
        Self::collect_pattern_bindings(p, &mut binds);
        for (name, sp) in binds {
            self.declare(
                &name,
                &sp,
                VarInfo {
                    is_const: false,
                    class: None,
                    ty: None,
                    is_import: false,
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    }

    fn pattern_is_catchall(p: &Pattern) -> bool {
        match p {
            Pattern::Wild | Pattern::Bind(_) => true,
            Pattern::At { pat, .. } => Self::pattern_is_catchall(pat),
            Pattern::Or { alts, .. } => alts.iter().any(Self::pattern_is_catchall),
            _ => false,
        }
    }

    fn collect_covered_variants<'a>(
        &'a self,
        p: &'a Pattern,
        scrut_enum: Option<&'a str>,
        owner: &mut Option<&'a str>,
        covered: &mut Vec<&'a str>,
    ) -> bool {
        match p {
            Pattern::Wild | Pattern::Bind(_) => true,
            Pattern::At { pat, .. } => {
                self.collect_covered_variants(pat, scrut_enum, owner, covered)
            }
            Pattern::Or { alts, .. } => {
                for a in alts {
                    if !self.collect_covered_variants(a, scrut_enum, owner, covered) {
                        return false;
                    }
                }
                true
            }
            Pattern::Variant { name, .. } => {
                let Some(e) = self.variant_enum.get(name) else {
                    return scrut_enum.is_some();
                };
                match *owner {
                    None => *owner = Some(e.as_str()),
                    Some(prev) if prev != e.as_str() => {
                        return scrut_enum.is_some();
                    }
                    _ => {}
                }
                if !covered.contains(&name.as_str()) {
                    covered.push(name.as_str());
                }
                true
            }
            Pattern::Literal(_)
            | Pattern::List { .. }
            | Pattern::Map { .. }
            | Pattern::Range { .. } => scrut_enum.is_some(),
        }
    }

    /// Report a match that cannot succeed for every variant of the enum it
    /// covers.
    ///
    /// A dynamic language rarely knows the scrutinee's static type, so the
    /// enum is inferred from the variants the arms mention: if every variant
    /// pattern belongs to one enum and there is no catch-all arm, that enum is
    /// expected to be covered. Anything ambiguous (literals only, variants from
    /// two enums, a `_` or binding arm) is left alone — the runtime reports an
    /// unmatched value instead.
    fn pattern_key(p: &Pattern) -> Option<String> {
        match p {
            Pattern::Wild | Pattern::Bind(_) => Some("_".to_string()),
            Pattern::Literal(e) => match e {
                Expr::Int(v, _) => Some(format!("I:{}", v)),
                Expr::Float(v, _) => Some(format!("F:{}", v.to_bits())),
                Expr::Str(s, _) => Some(format!("S:{}", s)),
                Expr::Bool(b, _) => Some(format!("B:{}", b)),
                Expr::Null(_) => Some("N".to_string()),
                _ => None,
            },
            Pattern::Variant { name, args, .. } => {
                let mut inner = Vec::with_capacity(args.len());
                for a in args {
                    inner.push(Self::pattern_key(a)?);
                }
                Some(format!("V:{}({})", name, inner.join(",")))
            }
            Pattern::List { elems, rest, .. } => {
                let mut inner = Vec::with_capacity(elems.len());
                for e in elems {
                    inner.push(Self::pattern_key(e)?);
                }
                let r = if rest.is_some() { ",..." } else { "" };
                Some(format!("L:[{}{}]", inner.join(","), r))
            }
            Pattern::Map { entries, .. } => {
                let mut inner = Vec::with_capacity(entries.len());
                for (k, ep) in entries {
                    inner.push(format!("{}:{}", k, Self::pattern_key(ep)?));
                }
                inner.sort();
                Some(format!("M:{{{}}}", inner.join(",")))
            }
            Pattern::Range { lo, hi, .. } => Some(format!("R:{:?}..{:?}", lo, hi)),
            Pattern::At { pat, .. } => Self::pattern_key(pat),
            Pattern::Or { alts, .. } => {
                let mut inner = Vec::with_capacity(alts.len());
                for a in alts {
                    inner.push(Self::pattern_key(a)?);
                }
                Some(format!("O:({})", inner.join("|")))
            }
        }
    }

    fn check_unreachable_match_arms(&mut self, arms: &[MatchArm]) {
        let mut seen_catchall = false;
        let mut seen_keys: FxHashSet<String> = FxHashSet::default();
        for arm in arms {
            if seen_catchall {
                self.warnings.push(Diagnostic::warning(
                    Lint::UnreachableCode,
                    arm.span.clone(),
                    "unreachable match arm (previous arm already matches all remaining values)",
                ));
                continue;
            }
            if arm.guard.is_none() {
                if Self::pattern_is_catchall(&arm.pattern) {
                    seen_catchall = true;
                } else if let Some(key) = Self::pattern_key(&arm.pattern) {
                    if !seen_keys.insert(key) {
                        self.warnings.push(Diagnostic::warning(
                            Lint::UnreachableCode,
                            arm.span.clone(),
                            "unreachable match arm: duplicate pattern",
                        ));
                    }
                }
            }
        }
    }

    fn check_exhaustive(&self, scrutinee: &Expr, arms: &[MatchArm], span: &Span) -> SpidResult<()> {
        for arm in arms {
            if Self::pattern_is_catchall(&arm.pattern) {
                // A catch-all (or a guard on one) makes the match total.
                return Ok(());
            }
        }
        // R6.4: when the scrutinee's static type resolves to a known enum,
        // require all of its variants regardless of whether the arms mention
        // any variant of that enum.
        let scrut_ty = Self::non_null_ty(&self.type_of(scrutinee));
        let scrut_enum: Option<&str> = match &scrut_ty {
            Ty::Class(c) if self.enums.contains_key(c) => Some(c.as_str()),
            Ty::Coll(c, _) if self.enums.contains_key(c) => Some(c.as_str()),
            _ => None,
        };

        let mut owner: Option<&str> = scrut_enum;
        let mut covered: Vec<&str> = Vec::new();
        for arm in arms {
            if !self.collect_covered_variants(&arm.pattern, scrut_enum, &mut owner, &mut covered) {
                return Ok(());
            }
        }
        let Some(e) = owner else {
            return Ok(());
        };
        let Some(all) = self.enums.get(e) else {
            return Ok(());
        };
        let missing: Vec<&str> = all
            .iter()
            .map(|v| v.as_str())
            .filter(|v| !covered.contains(v))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(self.err(
            span,
            format!(
                "this match is not exhaustive for enum '{}': missing {} (add an arm or `_`)",
                e,
                missing
                    .iter()
                    .map(|m| format!("'{}'", m))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ))
    }
}

/// Does a block end in something that produces a value?
///
/// A trailing expression does; so does `return`/`throw`, which leave the block
/// before the value is ever read.
fn block_has_value(b: &Block) -> bool {
    match b.stmts.last() {
        Some(Stmt::Expr(_)) | Some(Stmt::Return { .. }) | Some(Stmt::Throw { .. }) => true,
        // A nested block that itself has a value.
        Some(Stmt::Block(inner)) => block_has_value(inner),
        // LANG-F2: a nested `if ... else ...` statement whose branches all
        // produce values (or diverge via return/throw) produces a value when
        // used as the trailing statement of an `if`-expression / `match` arm.
        Some(Stmt::If {
            then,
            elifs,
            els: Some(els),
            ..
        }) => {
            block_has_value(then)
                && elifs.iter().all(|(_, eb)| block_has_value(eb))
                && block_has_value(els)
        }
        _ => false,
    }
}

/// The type of a block used as a value (its last expression).
fn block_value_type(c: &Checker, b: &Block) -> Ty {
    match b.stmts.last() {
        Some(Stmt::Expr(e)) => c.type_of(e),
        Some(Stmt::Block(inner)) => block_value_type(c, inner),
        Some(Stmt::If {
            then,
            elifs,
            els: Some(els),
            ..
        }) => {
            let t = block_value_type(c, then);
            let mut all_same = true;
            for (_, eb) in elifs {
                if block_value_type(c, eb) != t {
                    all_same = false;
                    break;
                }
            }
            if all_same && block_value_type(c, els) == t {
                t
            } else {
                Ty::Any
            }
        }
        _ => Ty::Any,
    }
}

/// The collection a constructor really produces.
///
/// `some`/`none` are `option` constructors and `ok`/`err` are `result`
/// constructors. Normalising the name here is what makes an `option<T>` (or
/// `result<T>`) annotation usable at all — the annotation resolves to
/// `Coll("option")` while `some(5)` used to produce `Coll("some")`, so every
/// annotated binding was a type error.
fn coll_kind(name: &str) -> &str {
    match name {
        "some" | "none" => "option",
        "ok" | "err" => "result",
        other => other,
    }
}

/// The type that can hold both `a` and `b`.
fn common_type(a: Ty, b: Ty) -> Ty {
    if a == b {
        return a;
    }
    match (a, b) {
        (Ty::Any, _) | (_, Ty::Any) => Ty::Any,
        (Ty::Null, other) | (other, Ty::Null) => other,
        (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => Ty::Float,
        _ => Ty::Any,
    }
}

impl Checker {
    fn err(&self, span: &Span, msg: impl Into<String>) -> Diagnostic {
        Diagnostic::at(Phase::Semantic, span.clone(), msg)
    }

    fn levenshtein_bounded(a: &str, b: &str, max_dist: usize) -> Option<usize> {
        let a_chars: Vec<char> = a.chars().collect();
        let b_chars: Vec<char> = b.chars().collect();
        let (n, m) = (a_chars.len(), b_chars.len());
        if n.abs_diff(m) > max_dist {
            return None;
        }
        let mut prev: Vec<usize> = (0..=m).collect();
        let mut curr = vec![0usize; m + 1];
        for (i, &ca) in a_chars.iter().enumerate() {
            curr[0] = i + 1;
            let mut row_min = curr[0];
            for (j, &cb) in b_chars.iter().enumerate() {
                let cost = usize::from(ca != cb);
                let del = prev[j + 1] + 1;
                let ins = curr[j] + 1;
                let sub = prev[j] + cost;
                let v = del.min(ins).min(sub);
                curr[j + 1] = v;
                if v < row_min {
                    row_min = v;
                }
            }
            if row_min > max_dist {
                return None;
            }
            std::mem::swap(&mut prev, &mut curr);
        }
        (prev[m] <= max_dist).then_some(prev[m])
    }

    fn suggest_similar_name(&self, name: &str) -> Option<String> {
        if name.len() < 2 {
            return None;
        }
        let max_dist = if name.len() <= 3 { 1 } else { 2 };
        let mut best: Option<(usize, String)> = None;
        let mut consider = |cand: &str| {
            if cand == name || cand.starts_with("__") {
                return;
            }
            if let Some(d) = Self::levenshtein_bounded(name, cand, max_dist) {
                let better = match &best {
                    None => true,
                    Some((bd, bs)) => d < *bd || (d == *bd && cand < bs.as_str()),
                };
                if better {
                    best = Some((d, cand.to_string()));
                }
            }
        };
        for (sym, _) in self.ribs.iter().rev() {
            consider(self.syms.resolve(*sym));
        }
        if self.globals_open {
            for sym in self.globals.keys() {
                consider(self.syms.resolve(*sym));
            }
        }
        for k in self.funcs.keys() {
            consider(k);
        }
        for k in self.classes.keys() {
            consider(k);
        }
        for k in self.enums.keys() {
            consider(k);
        }
        for k in self.interfaces.keys() {
            consider(k);
        }
        for &k in BUILTIN_FUNCTIONS {
            consider(k);
        }
        for &k in BUILTIN_CONSTRUCTORS {
            consider(k);
        }
        best.map(|(_, s)| s)
    }

    fn unknown_name(&self, span: &Span, name: &str) -> Diagnostic {
        if let Some((mod_display, kind)) = self.unexported_module_names.get(name) {
            self.err(
                span,
                format!(
                    "{} is declared in {} but not exported — mark it `public {}`",
                    name, mod_display, kind
                ),
            )
        } else {
            let mut diag = self.err(span, format!("unknown name '{}'", name));
            if let Some(suggestion) = self.suggest_similar_name(name) {
                diag = diag
                    .with_help(format!("did you mean '{}'?", suggestion))
                    .with_fix(
                        format!("Replace '{}' with '{}'", name, suggestion),
                        span.clone(),
                        suggestion,
                    );
            }
            diag
        }
    }

    fn suggest_class_field(&self, cls: &str, name: &str) -> Option<String> {
        let mut cands: Vec<String> = Vec::new();
        let mut cur = Some(cls.to_string());
        let mut depth = 0usize;
        while let Some(cname) = cur {
            if depth > 64 {
                break;
            }
            depth += 1;
            let Some(ci) = self.class_info(&cname) else {
                break;
            };
            for f in ci.fields.keys() {
                cands.push(f.clone());
            }
            cur = ci.parent.clone();
        }
        crate::diagnostics::suggest_best(name, cands.iter().map(String::as_str))
    }

    fn suggest_class_method(&self, cls: &str, name: &str) -> Option<String> {
        let mut cands: Vec<String> = vec!["class_name".to_string()];
        let mut cur = Some(cls.to_string());
        let mut depth = 0usize;
        while let Some(cname) = cur {
            if depth > 64 {
                break;
            }
            depth += 1;
            let Some(ci) = self.class_info(&cname) else {
                break;
            };
            for m in ci.methods.keys() {
                cands.push(m.clone());
            }
            cur = ci.parent.clone();
        }
        crate::diagnostics::suggest_best(name, cands.iter().map(String::as_str))
    }

    fn dup_decl_err(&self, span: &Span, name: &str, msg: String) -> Diagnostic {
        let mut d = self.err(span, msg);
        if let Some(prev) = self.decl_spans.get(name) {
            d = d.with_label(prev.clone(), format!("'{}' first declared here", name));
        }
        d
    }

    fn check_program(&mut self, program: &Program) -> SpidResult<()> {
        if program.strict_types {
            self.strict_types = true;
        }
        // pass 1: collect top-level names
        let mut seen = HashSet::new();
        for s in &program.stmts {
            match s {
                // An enum's variants are constructors: `Circle(1)` is a call of
                // a function that `crate::lower` emits. Registering them here
                // means a use above the declaration still type-checks.
                Stmt::Enum(e) => {
                    let self_named = e.variants.iter().any(|v| v.name == e.name);
                    if !self_named && !seen.insert(e.name.clone()) {
                        return Err(self.dup_decl_err(
                            &e.span,
                            &e.name,
                            format!("enum '{}' is declared twice", e.name),
                        ));
                    }
                    if !self_named {
                        self.decl_spans
                            .entry(e.name.clone())
                            .or_insert_with(|| e.span.clone());
                    }
                    let mut names = Vec::new();
                    for v in &e.variants {
                        if !seen.insert(v.name.clone()) {
                            return Err(self.dup_decl_err(
                                &v.span,
                                &v.name,
                                format!("'{}' is declared twice", v.name),
                            ));
                        }
                        self.decl_spans
                            .entry(v.name.clone())
                            .or_insert_with(|| v.span.clone());
                        names.push(v.name.clone());
                        self.variant_enum.insert(v.name.clone(), e.name.clone());
                        self.funcs.insert(
                            v.name.clone(),
                            FuncInfo {
                                arity: v.fields.len(),
                                min_arity: v.fields.len(),
                                is_variadic: false,
                                is_extern: false,
                                params: v.fields.iter().map(|_| None).collect(),
                                param_names: v.fields.clone(),
                                ret: Some(Box::new(TypeExpr {
                                    name: e.name.clone(),
                                    args: Vec::new(),
                                    nullable: false,
                                    union: Vec::new(),
                                    span: v.span.clone(),
                                })),
                                type_params: Vec::new(),
                                type_bounds: Vec::new(),
                            },
                        );
                    }
                    self.enums.insert(e.name.clone(), names);
                    if !self_named {
                        self.declare(
                            &e.name,
                            &e.span,
                            VarInfo {
                                is_const: true,
                                class: None,
                                ty: None,
                                is_import: false,
                                ..Default::default()
                            },
                        )?;
                        self.predeclared.insert(e.name.clone());
                    }
                }
                Stmt::Fn(f) => {
                    let name = f.name.clone().unwrap_or_default();
                    if name.is_empty() {
                        return Err(self.err(&f.span, "a top-level function needs a name"));
                    }
                    if !seen.insert(name.clone()) {
                        return Err(self.dup_decl_err(
                            &f.span,
                            &name,
                            format!("'{}' is declared twice", name),
                        ));
                    }
                    self.decl_spans
                        .entry(name.clone())
                        .or_insert_with(|| f.span.clone());
                    if f.params.iter().any(|p| p.name == "self") {
                        return Err(self.err(&f.span, "self is only allowed in methods"));
                    }
                    // A10: `main` is called with no arguments and its result is
                    // the process exit code, so a signature the runtime cannot
                    // honor must fail `check` instead of failing at startup.
                    if self.is_main && name == "main" {
                        if !f.params.is_empty() {
                            return Err(self.err(
                                &f.span,
                                format!(
                                    "fn main must take no parameters (found {}); the runtime \
                                     calls it with none",
                                    f.params.len()
                                ),
                            ));
                        }
                        if let Some(ret) = &f.ret {
                            // Report an unknown type name the standard way
                            // first ("str" vs "string"), then require int.
                            self.check_type_name(&ret.name, &ret.span)?;
                            if !ret.name.eq_ignore_ascii_case("int") {
                                return Err(self.err(
                                    &f.span,
                                    format!(
                                        "fn main must return int (the exit code) or nothing, \
                                         not {}",
                                        ret.name
                                    ),
                                ));
                            }
                        }
                    }
                    self.funcs.insert(
                        name.clone(),
                        FuncInfo {
                            arity: f.params.len(),
                            min_arity: f.min_arity(),
                            is_variadic: f.is_variadic,
                            is_extern: f.is_extern,
                            params: f.params.iter().map(|p| p.ty.clone()).collect(),
                            param_names: f.params.iter().map(|p| p.name.clone()).collect(),
                            ret: f.ret.clone(),
                            type_params: f.type_params.clone(),
                            type_bounds: f.type_bounds.clone(),
                        },
                    );
                    // F12 (REPL direction): an earlier chunk may have imported
                    // this name — catch the collision at the declaration, not
                    // silently at the overwrite. File-mode pass 1 runs before
                    // any import is processed, so scope[0] holds nothing here.
                    if let Some(v) = self.current_scope_get(&name) {
                        if v.is_import {
                            return Err(self.err(
                                &f.span,
                                format!("local '{}' shadows an imported binding", name),
                            ));
                        }
                    }
                    self.declare(
                        &name,
                        &f.span,
                        VarInfo {
                            is_const: false,
                            class: None,
                            // F5: the declaration name carries the function's
                            // signature so `let g = f; g(...)` is checked.
                            ty: Some(self.fn_sig_type(f)),
                            is_import: false,
                            ..Default::default()
                        },
                    )?;
                    self.predeclared.insert(name);
                }
                Stmt::Class(c) => {
                    if !seen.insert(c.name.clone()) {
                        return Err(self.dup_decl_err(
                            &c.span,
                            &c.name,
                            format!("class '{}' is declared twice", c.name),
                        ));
                    }
                    self.decl_spans
                        .entry(c.name.clone())
                        .or_insert_with(|| c.span.clone());
                }
                Stmt::Interface(i) => {
                    if !seen.insert(i.name.clone()) {
                        return Err(self.dup_decl_err(
                            &i.span,
                            &i.name,
                            format!("interface '{}' is declared twice", i.name),
                        ));
                    }
                    self.decl_spans
                        .entry(i.name.clone())
                        .or_insert_with(|| i.span.clone());
                }
                Stmt::TypeAlias(ta) => {
                    if !seen.insert(ta.name.clone()) {
                        return Err(self.dup_decl_err(
                            &ta.span,
                            &ta.name,
                            format!("'{}' is declared twice", ta.name),
                        ));
                    }
                    self.type_aliases
                        .insert(ta.name.clone(), (ta.type_params.clone(), ta.target.clone()));
                }
                Stmt::Let { name, span, .. } | Stmt::Const { name, span, .. } if name != "_" => {
                    if !seen.insert(name.clone()) {
                        return Err(self.dup_decl_err(
                            span,
                            name,
                            format!("'{}' is declared twice", name),
                        ));
                    }
                    self.decl_spans
                        .entry(name.clone())
                        .or_insert_with(|| span.clone());
                }
                _ => {}
            }
        }
        let mut default_iface_methods: FxHashMap<String, Vec<FnProto>> = FxHashMap::default();
        // COMP-01: pre-parse all unique direct imports concurrently so both
        // pass-1 type scanning and pass-2 value binding reuse cached ASTs.
        let import_paths: Vec<std::path::PathBuf> = program
            .stmts
            .iter()
            .filter_map(|s| match s {
                Stmt::Import { path, alias, span } => {
                    let src_file = if self.source_file.is_empty() {
                        span.file.as_ref()
                    } else {
                        self.source_file.as_str()
                    };
                    crate::modules::resolve::resolve_import(
                        src_file,
                        path,
                        alias.as_deref(),
                        span.file.as_ref(),
                        &self.module_dirs,
                    )
                    .ok()
                    .map(|r| r.path)
                }
                _ => None,
            })
            .collect();
        crate::modules::pre_parse_into_cache(&import_paths, &mut self.parsed_modules);
        for s in &program.stmts {
            if let Stmt::Import { path, alias, span } = s {
                let selections = alias
                    .as_deref()
                    .and_then(crate::modules::parse_import_selections);
                let import_types = alias.is_none() || selections.is_some();
                let src_file = if self.source_file.is_empty() {
                    span.file.as_ref()
                } else {
                    self.source_file.as_str()
                };
                let exports_res = crate::modules::module_exports_of_in_cached_with_alias(
                    path,
                    alias.as_deref(),
                    src_file,
                    span,
                    &self.module_dirs,
                    &mut self.parsed_modules,
                );
                if let Err(ref e) = exports_res {
                    if e.message.contains("circular import") {
                        return Err(e.clone());
                    }
                }
                if let Ok(exports) = exports_res {
                    if import_types {
                        for i in exports.interfaces {
                            if seen.contains(&i.name) || self.interfaces.contains_key(&i.name) {
                                continue;
                            }
                            let mut methods = FxHashMap::default();
                            for (mname, params, ret, _) in &i.methods {
                                methods.insert(mname.clone(), (params.len(), ret.clone()));
                            }
                            if !i.default_methods.is_empty() {
                                default_iface_methods
                                    .insert(i.name.clone(), i.default_methods.clone());
                            }
                            if let Some(sel) = &selections {
                                for (exp, loc) in sel {
                                    if exp == &i.name && loc != &i.name && !seen.contains(loc) {
                                        self.interfaces.insert(loc.clone(), methods.clone());
                                        if !i.default_methods.is_empty() {
                                            default_iface_methods
                                                .insert(loc.clone(), i.default_methods.clone());
                                        }
                                    }
                                }
                            }
                            self.interfaces.insert(i.name.clone(), methods);
                        }
                        for c in exports.classes {
                            if seen.contains(&c.name) || self.classes.contains_key(&c.name) {
                                continue;
                            }
                            let ci = Self::class_info_from_decl(&c);
                            if let Some(sel) = &selections {
                                for (exp, loc) in sel {
                                    if exp == &c.name && loc != &c.name && !seen.contains(loc) {
                                        self.classes.insert(loc.clone(), ci.clone());
                                    }
                                }
                            }
                            self.classes.insert(c.name.clone(), ci);
                        }
                        for c in exports.ancestor_classes {
                            if !self.classes.contains_key(&c.name)
                                && !self.ancestor_classes.contains_key(&c.name)
                            {
                                self.ancestor_classes
                                    .insert(c.name.clone(), Self::class_info_from_decl(&c));
                            }
                        }
                    }
                    for ta in exports.type_aliases {
                        if seen.contains(&ta.name) || self.type_aliases.contains_key(&ta.name) {
                            continue;
                        }
                        if let Some(sel) = &selections {
                            for (exp, loc) in sel {
                                if exp == &ta.name && loc != &ta.name && !seen.contains(loc) {
                                    self.type_aliases.insert(
                                        loc.clone(),
                                        (ta.type_params.clone(), ta.target.clone()),
                                    );
                                }
                            }
                        }
                        self.type_aliases
                            .insert(ta.name.clone(), (ta.type_params.clone(), ta.target.clone()));
                    }
                    for e in exports.enums {
                        if seen.contains(&e.name) || self.enums.contains_key(&e.name) {
                            continue;
                        }
                        let mut vnames = Vec::new();
                        for v in &e.variants {
                            self.variant_enum.insert(v.name.clone(), e.name.clone());
                            vnames.push(v.name.clone());
                            if import_types {
                                self.funcs
                                    .entry(v.name.clone())
                                    .or_insert_with(|| FuncInfo {
                                        arity: v.fields.len(),
                                        min_arity: v.fields.len(),
                                        is_variadic: false,
                                        is_extern: false,
                                        params: v.fields.iter().map(|_| None).collect(),
                                        param_names: v.fields.clone(),
                                        ret: Some(Box::new(TypeExpr {
                                            name: e.name.clone(),
                                            args: Vec::new(),
                                            nullable: false,
                                            union: Vec::new(),
                                            span: v.span.clone(),
                                        })),
                                        type_params: Vec::new(),
                                        type_bounds: Vec::new(),
                                    });
                            }
                        }
                        self.enums.insert(e.name.clone(), vnames);
                    }
                }
            }
        }
        // Built-in `Iterator` protocol interface (`fn next(self) -> option`).
        {
            let sp = Span::new(std::sync::Arc::from("<builtin>"), 0, 0, 0);
            let mut it_methods = FxHashMap::default();
            it_methods.insert(
                "next".to_string(),
                (
                    1usize,
                    Some(TypeExpr {
                        name: "option".to_string(),
                        args: Vec::new(),
                        nullable: false,
                        union: Vec::new(),
                        span: sp,
                    }),
                ),
            );
            self.interfaces.insert("Iterator".to_string(), it_methods);
        }
        for s in &program.stmts {
            if let Stmt::Interface(i) = s {
                let mut methods = FxHashMap::default();
                for (name, params, ret, span) in &i.methods {
                    if params.first().map(|p| p.name.as_str()) != Some("self") {
                        return Err(
                            self.err(span, format!("interface method '{}' must take self", name))
                        );
                    }
                    methods.insert(name.clone(), (params.len(), ret.clone()));
                }
                for dm in &i.default_methods {
                    let dm_name = dm.name.clone().unwrap_or_default();
                    if dm.params.first().map(|p| p.name.as_str()) != Some("self") {
                        return Err(self.err(
                            &dm.span,
                            format!("interface method '{}' must take self", dm_name),
                        ));
                    }
                }
                if !i.default_methods.is_empty() {
                    default_iface_methods.insert(i.name.clone(), i.default_methods.clone());
                }
                self.interfaces.insert(i.name.clone(), methods);
            }
        }
        // class registry
        for s in &program.stmts {
            if let Stmt::Class(c) = s {
                let mut fields = FxHashMap::default();
                for f in &c.fields {
                    if fields
                        .insert(f.name.clone(), (f.vis, f.ty.clone()))
                        .is_some()
                    {
                        return Err(self.err(&f.span, format!("field '{}' declared twice", f.name)));
                    }
                }
                let mut methods = FxHashMap::default();
                for m in &c.methods {
                    let name = m.name.clone().unwrap_or_default();
                    if methods
                        .insert(
                            name.clone(),
                            MethodInfo {
                                vis: m.vis,
                                params: m.params.iter().map(|p| p.ty.clone()).collect(),
                                param_names: m.params.iter().map(|p| p.name.clone()).collect(),
                                ret: m.ret.clone(),
                                min_arity: m.min_arity(),
                            },
                        )
                        .is_some()
                    {
                        return Err(self.err(&m.span, format!("method '{}' declared twice", name)));
                    }
                    let is_ctor = name == "new";
                    if !is_ctor && m.params.first().map(|p| p.name.as_str()) != Some("self") {
                        return Err(self.err(
                            &m.span,
                            format!("method '{}' must take self explicitly", name),
                        ));
                    }
                }
                for iface in &c.interfaces {
                    if let Some(defaults) = default_iface_methods.get(iface) {
                        for dm in defaults {
                            let dm_name = dm.name.clone().unwrap_or_default();
                            methods.entry(dm_name).or_insert_with(|| MethodInfo {
                                vis: Vis::Public,
                                params: dm.params.iter().map(|p| p.ty.clone()).collect(),
                                param_names: dm.params.iter().map(|p| p.name.clone()).collect(),
                                ret: dm.ret.clone(),
                                min_arity: dm.min_arity(),
                            });
                        }
                    }
                }
                // Pre-register `@derive(Eq, Display, Json)` synthesized method signatures
                // without overwriting explicit user implementations.
                for d in &c.derives {
                    let mk_ty = |name: &str, sp: &Span| {
                        Some(Box::new(TypeExpr {
                            name: name.to_string(),
                            args: Vec::new(),
                            nullable: false,
                            union: Vec::new(),
                            span: sp.clone(),
                        }))
                    };
                    match d.as_str() {
                        "Eq" => {
                            for mn in ["__eq__", "__ne__"] {
                                methods.entry(mn.to_string()).or_insert_with(|| MethodInfo {
                                    vis: Vis::Public,
                                    params: vec![None, None],
                                    param_names: vec!["self".to_string(), "other".to_string()],
                                    ret: mk_ty("bool", &c.span),
                                    min_arity: 2,
                                });
                            }
                        }
                        "Display" => {
                            for mn in ["__str__", "to_string"] {
                                methods.entry(mn.to_string()).or_insert_with(|| MethodInfo {
                                    vis: Vis::Public,
                                    params: vec![None],
                                    param_names: vec!["self".to_string()],
                                    ret: mk_ty("string", &c.span),
                                    min_arity: 1,
                                });
                            }
                        }
                        "Json" => {
                            methods
                                .entry("to_json".to_string())
                                .or_insert_with(|| MethodInfo {
                                    vis: Vis::Public,
                                    params: vec![None],
                                    param_names: vec!["self".to_string()],
                                    ret: mk_ty("string", &c.span),
                                    min_arity: 1,
                                });
                        }
                        _ => {
                            return Err(self.err(
                                &c.span,
                                format!(
                                    "unknown derive trait '{}'; expected Eq, Display, or Json",
                                    d
                                ),
                            ));
                        }
                    }
                }
                if let Some(parent) = &c.parent {
                    if self.interfaces.contains_key(parent) {
                        return Err(self.err(
                            &c.span,
                            format!(
                                "class '{}' cannot extend interface '{}' (use 'implements {}' instead)",
                                c.name, parent, parent
                            ),
                        ));
                    }
                    if parent != "Object"
                        && !seen.contains(parent)
                        && !self.classes.contains_key(parent)
                    {
                        return Err(self.err(
                            &c.span,
                            format!("parent class '{}' is not declared", parent),
                        ));
                    }
                }
                self.classes.insert(
                    c.name.clone(),
                    ClassInfo {
                        parent: c.parent.clone(),
                        interfaces: c.interfaces.clone(),
                        fields,
                        methods,
                        is_abstract: c.is_abstract,
                        abstracts: c.abstracts.clone(),
                        type_params: c.type_params.clone(),
                        type_bounds: c.type_bounds.clone(),
                    },
                );
            }
        }

        // Abstract contracts: every concrete class must implement the
        // abstract methods it inherits (walking up through intermediate
        // classes, which may implement some of them).
        let mut class_spans: FxHashMap<String, Span> = FxHashMap::default();
        for s in &program.stmts {
            if let Stmt::Class(c) = s {
                class_spans.insert(c.name.clone(), c.span.clone());
            }
        }
        let names: Vec<String> = self.classes.keys().cloned().collect();
        for name in names {
            if !class_spans.contains_key(&name) {
                continue;
            }
            let Some(ci) = self.classes.get(&name).cloned() else {
                continue;
            };
            if ci.is_abstract {
                continue;
            }
            // Required: (declaring class, method) pairs from the ancestors.
            let mut required: Vec<(String, String)> = Vec::new();
            let mut cur = ci.parent.clone();
            while let Some(p) = cur {
                let Some(pc) = self.class_info(&p).cloned() else {
                    break;
                };
                for a in &pc.abstracts {
                    required.push((p.clone(), a.clone()));
                }
                cur = pc.parent.clone();
            }
            for (owner, method) in required {
                let mut found = false;
                let mut walk = Some(name.clone());
                while let Some(cn) = walk {
                    if cn == owner {
                        break;
                    }
                    let Some(cc) = self.class_info(&cn).cloned() else {
                        break;
                    };
                    // A concrete definition (not the abstract declaration).
                    if cc.methods.contains_key(&method) && !cc.abstracts.contains(&method) {
                        found = true;
                        break;
                    }
                    walk = cc.parent.clone();
                }
                if !found {
                    let sp = class_spans
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| Span::new(std::sync::Arc::from("<abstract>"), 0, 0, 0));
                    return Err(self.err(
                        &sp,
                        format!(
                            "class '{}' must implement the abstract method '{}' from '{}'",
                            name, method, owner
                        ),
                    ));
                }
            }
        }
        // Inheritance method override signature validation (BUG-06):
        // check visibility, arity, parameter types, and return type against the
        // nearest ancestor declaring each overridden method (excluding `new`).
        for s in &program.stmts {
            if let Stmt::Class(c) = s {
                if c.parent.is_none() {
                    continue;
                }
                let Some(sub_ci) = self.classes.get(&c.name).cloned() else {
                    continue;
                };
                for (mname, sub_mi) in &sub_ci.methods {
                    if mname == "new" {
                        continue;
                    }
                    let mut cur = c.parent.clone();
                    let mut seen_anc = HashSet::new();
                    while let Some(anc_name) = cur {
                        if !seen_anc.insert(anc_name.clone()) {
                            break;
                        }
                        let Some(anc_ci) = self.class_info(&anc_name).cloned() else {
                            break;
                        };
                        if let Some(anc_mi) = anc_ci.methods.get(mname) {
                            if anc_mi.vis == Vis::Public && sub_mi.vis == Vis::Private {
                                return Err(self.err(
                                    &c.span,
                                    format!(
                                        "method '{}' in class '{}' cannot weaken visibility from public to private (inherited from '{}')",
                                        mname, c.name, anc_name
                                    ),
                                ));
                            }
                            if sub_mi.min_arity > anc_mi.min_arity
                                || sub_mi.arity() < anc_mi.arity()
                            {
                                return Err(self.err(
                                    &c.span,
                                    format!(
                                        "override of method '{}' in class '{}' has incompatible arity (inherited from '{}')",
                                        mname, c.name, anc_name
                                    ),
                                ));
                            }
                            let shared_params = anc_mi.params.len().min(sub_mi.params.len());
                            for i in 1..shared_params {
                                if let (Some(ap), Some(sp)) = (&anc_mi.params[i], &sub_mi.params[i])
                                {
                                    let anc_ty = self.resolve_type(ap);
                                    let sub_ty = self.resolve_type(sp);
                                    if !self.assignable(&anc_ty, &sub_ty) {
                                        return Err(self.mismatch(
                                            &c.span,
                                            format!(
                                                "override of method '{}' in class '{}' has incompatible parameter {} type: expected {}, got {} (inherited from '{}')",
                                                mname,
                                                c.name,
                                                i,
                                                anc_ty.name(),
                                                sub_ty.name(),
                                                anc_name
                                            ),
                                        ));
                                    }
                                }
                            }
                            if let (Some(ar), Some(sr)) = (&anc_mi.ret, &sub_mi.ret) {
                                let anc_ret = self.resolve_type(ar);
                                let sub_ret = self.resolve_type(sr);
                                if !self.assignable(&sub_ret, &anc_ret) {
                                    return Err(self.mismatch(
                                        &c.span,
                                        format!(
                                            "override of method '{}' in class '{}' has incompatible return type: expected {}, got {} (inherited from '{}')",
                                            mname,
                                            c.name,
                                            anc_ret.name(),
                                            sub_ret.name(),
                                            anc_name
                                        ),
                                    ));
                                }
                            }
                            break;
                        }
                        cur = anc_ci.parent.clone();
                    }
                }
            }
        }
        // implements conformance
        for s in &program.stmts {
            if let Stmt::Class(c) = s {
                for iface in &c.interfaces {
                    let methods = match self.interfaces.get(iface) {
                        Some(m) => m,
                        None => {
                            return Err(
                                self.err(&c.span, format!("interface '{}' is not declared", iface))
                            )
                        }
                    };
                    // SEM-01: never unwrap a class lookup by name. In recovery
                    // mode a duplicate/invalid class declaration can be absent
                    // from `self.classes`; skip conformance for it instead of
                    // panicking the compiler (and taking down the LSP).
                    let Some(cls_info) = self.classes.get(&c.name) else {
                        continue;
                    };
                    for (mname, (arity, iface_ret)) in methods {
                        match cls_info.methods.get(mname) {
                            Some(mi) => {
                                if mi.vis != Vis::Public {
                                    return Err(self.err(
                                        &c.span,
                                        format!(
                                            "method '{}' must be public to satisfy interface '{}'",
                                            mname, iface
                                        ),
                                    ));
                                }
                                if mi.arity() != *arity {
                                    return Err(self.err(
                                        &c.span,
                                        format!(
                                            "method '{}' has arity {} but interface '{}' wants {}",
                                            mname,
                                            mi.arity(),
                                            iface,
                                            arity
                                        ),
                                    ));
                                }
                                if let Some(expected_ret) = iface_ret {
                                    let exp_ty = self.resolve_type(expected_ret);
                                    if let Some(act_ret) = &mi.ret {
                                        let act_ty = self.resolve_type(act_ret);
                                        if !self.assignable(&act_ty, &exp_ty) {
                                            return Err(self.err(
                                                &c.span,
                                                format!(
                                                    "method '{}' returns {} but interface '{}' expects {}",
                                                    mname,
                                                    act_ty.name(),
                                                    iface,
                                                    exp_ty.name()
                                                ),
                                            ));
                                        }
                                    }
                                }
                            }
                            None => {
                                return Err(self.err(
                                    &c.span,
                                    format!(
                                        "class '{}' does not implement '{}' required by interface '{}'",
                                        c.name, mname, iface
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
        }
        // Release Pass-1 duplicate-name set before walking bodies (`SRV-PERF1`).
        drop(seen);
        // pass 2: walk bodies
        let has_main = self.funcs.contains_key("main");
        for s in &program.stmts {
            if self.is_main && has_main {
                if let Stmt::Expr(Expr::Call { callee, span, .. }) = s {
                    if let Expr::Ident(name, _) = &**callee {
                        if name == "main" {
                            self.warnings.push(Diagnostic::warning(
                                Lint::UnreachableCode,
                                span.clone(),
                                "explicit call to 'main': main() is invoked automatically; remove this call",
                            ));
                        }
                    }
                }
            }
            if let Err(d) = self.check_stmt(s) {
                if self.collect_errors && self.errors.len() < 50 {
                    self.errors.push(d);
                    // Bind a placeholder `Any` variable when a `let`/`const`
                    // initializer failed so later lines don't cascade into
                    // spurious `unknown name` errors (LB-24).
                    match s {
                        Stmt::Let { name, span, .. } | Stmt::Const { name, span, .. }
                            if self.current_scope_get(name).is_none() =>
                        {
                            let _ = self.declare(
                                name,
                                span,
                                VarInfo {
                                    is_const: matches!(s, Stmt::Const { .. }),
                                    used: true,
                                    ..Default::default()
                                },
                            );
                        }
                        _ => {}
                    }
                } else {
                    return Err(d);
                }
            }
        }
        self.pop_scope();
        Ok(())
    }

    fn alloc_local_slots(&mut self, count: usize, span: &Span) -> SpidResult<()> {
        if let Some(&base) = self.fn_scope_base.last() {
            let live: usize = self
                .scope_slot_counts
                .get(base..)
                .map(|s| s.iter().sum())
                .unwrap_or(0);
            if live + count > 256 {
                return Err(self.err(span, "too many locals in one function (max 255)"));
            }
            if let Some(top) = self.scope_slot_counts.last_mut() {
                *top += count;
            }
        }
        Ok(())
    }

    #[inline]
    fn scope_depth(&self) -> usize {
        (self.globals_open as usize) + self.rib_marks.len()
    }

    #[inline]
    fn current_scope_get(&self, name: &str) -> Option<&VarInfo> {
        let id = self.syms.lookup(name)?;
        if let Some(&mark) = self.rib_marks.last() {
            for (sym, info) in self.ribs[mark..].iter().rev() {
                if *sym == id {
                    return Some(info);
                }
            }
            None
        } else if self.globals_open {
            self.globals.get(&id)
        } else {
            None
        }
    }

    #[inline]
    fn current_scope_insert(&mut self, name: &str, info: VarInfo) {
        let id = self.syms.intern(name);
        if let Some(&mark) = self.rib_marks.last() {
            for (sym, slot) in self.ribs[mark..].iter_mut().rev() {
                if *sym == id {
                    *slot = info;
                    return;
                }
            }
            self.ribs.push((id, info));
        } else if self.globals_open {
            self.globals.insert(id, info);
        }
    }

    fn declare(&mut self, name: &str, span: &Span, mut info: VarInfo) -> SpidResult<()> {
        if name == "_" {
            self.alloc_local_slots(1, span)?;
            return Ok(());
        }
        // The lint needs the declaration site; every caller already has it.
        info.decl = Some(span.clone());
        let id = self.syms.intern(name);
        if let Some(&mark) = self.rib_marks.last() {
            if self.ribs[mark..].iter().any(|(sym, _)| *sym == id) {
                return Err(self.err(
                    span,
                    format!("'{}' is already declared in this scope", name),
                ));
            }
            self.alloc_local_slots(1, span)?;
            self.ribs.push((id, info));
        } else if self.globals_open {
            if self.globals.contains_key(&id) {
                return Err(self.err(
                    span,
                    format!("'{}' is already declared in this scope", name),
                ));
            }
            self.alloc_local_slots(1, span)?;
            self.globals.insert(id, info);
        }
        Ok(())
    }

    #[inline]
    fn lookup(&self, name: &str) -> Option<&VarInfo> {
        let id = self.syms.lookup(name)?;
        for (sym, info) in self.ribs.iter().rev() {
            if *sym == id {
                return Some(info);
            }
        }
        if self.globals_open {
            return self.globals.get(&id);
        }
        None
    }

    /// The `public const` exports of the module an expression names, when the
    /// expression is an import **alias** (`import "m" as mu`).
    fn alias_const_exports(&self, expr: &Expr) -> Option<&[String]> {
        let Expr::Ident(name, _) = expr else {
            return None;
        };
        self.lookup(name).and_then(|v| v.import_consts.as_deref())
    }

    /// A string literal's text, when the expression is one.
    fn string_literal(expr: &Expr) -> Option<&str> {
        match expr {
            Expr::Str(s, _) => Some(s.as_str()),
            _ => None,
        }
    }

    fn is_builtin_name(name: &str) -> bool {
        BUILTIN_CONSTRUCTORS.contains(&name)
            || BUILTIN_FUNCTIONS.contains(&name)
            || matches!(
                name,
                "ffi_callback" | "dl_open" | "dl_sym" | "dl_close" | "dl_call"
            )
            || gui_builtins().contains(&name)
    }

    fn known(&self, name: &str) -> bool {
        // Host-registered names (embedding API) resolve dynamically.
        self.externals.contains(name)
            || self.lookup(name).is_some()
            || self.funcs.contains_key(name)
            || self.classes.contains_key(name)
            || self.interfaces.contains_key(name)
            || name == "Object"
            || name == "none"
            || Self::is_builtin_name(name)
    }

    fn class_info(&self, name: &str) -> Option<&ClassInfo> {
        self.classes
            .get(name)
            .or_else(|| self.ancestor_classes.get(name))
    }

    fn register_derive_methods(
        methods: &mut FxHashMap<String, MethodInfo>,
        derives: &[String],
        span: &Span,
    ) {
        let mk_ty = |name: &str, sp: &Span| {
            Some(Box::new(TypeExpr {
                name: name.to_string(),
                args: Vec::new(),
                nullable: false,
                union: Vec::new(),
                span: sp.clone(),
            }))
        };
        for d in derives {
            match d.as_str() {
                "Eq" => {
                    for mn in ["__eq__", "__ne__"] {
                        methods.entry(mn.to_string()).or_insert_with(|| MethodInfo {
                            vis: Vis::Public,
                            params: vec![None, None],
                            param_names: vec!["self".to_string(), "other".to_string()],
                            ret: mk_ty("bool", span),
                            min_arity: 2,
                        });
                    }
                }
                "Display" => {
                    for mn in ["__str__", "to_string"] {
                        methods.entry(mn.to_string()).or_insert_with(|| MethodInfo {
                            vis: Vis::Public,
                            params: vec![None],
                            param_names: vec!["self".to_string()],
                            ret: mk_ty("string", span),
                            min_arity: 1,
                        });
                    }
                }
                "Json" => {
                    methods
                        .entry("to_json".to_string())
                        .or_insert_with(|| MethodInfo {
                            vis: Vis::Public,
                            params: vec![None],
                            param_names: vec!["self".to_string()],
                            ret: mk_ty("string", span),
                            min_arity: 1,
                        });
                }
                _ => {}
            }
        }
    }

    fn class_info_from_decl(c: &crate::ast::ClassDecl) -> ClassInfo {
        let mut fields = FxHashMap::default();
        for f in &c.fields {
            fields.insert(f.name.clone(), (f.vis, f.ty.clone()));
        }
        let mut methods = FxHashMap::default();
        for m in &c.methods {
            let mname = m.name.clone().unwrap_or_default();
            methods.insert(
                mname,
                MethodInfo {
                    vis: m.vis,
                    params: m.params.iter().map(|p| p.ty.clone()).collect(),
                    param_names: m.params.iter().map(|p| p.name.clone()).collect(),
                    ret: m.ret.clone(),
                    min_arity: m.min_arity(),
                },
            );
        }
        Self::register_derive_methods(&mut methods, &c.derives, &c.span);
        ClassInfo {
            parent: c.parent.clone(),
            interfaces: c.interfaces.clone(),
            fields,
            methods,
            is_abstract: c.is_abstract,
            abstracts: c.abstracts.clone(),
            type_params: c.type_params.clone(),
            type_bounds: c.type_bounds.clone(),
        }
    }

    /// Field visibility and declaring class through the inheritance chain.
    fn field_decl(&self, class: &str, field: &str) -> Option<(Vis, String)> {
        let mut cur = Some(class.to_string());
        let mut seen = HashSet::new();
        while let Some(c) = cur {
            if !seen.insert(c.clone()) {
                return None; // cycle guard
            }
            let info = self.class_info(&c)?;
            if let Some((vis, _)) = info.fields.get(field) {
                return Some((*vis, c));
            }
            cur = info.parent.clone();
        }
        None
    }

    #[allow(dead_code)]
    fn field_vis(&self, class: &str, field: &str) -> Option<Vis> {
        self.field_decl(class, field).map(|(v, _)| v)
    }

    /// Validate a `super` use against the class table.
    ///
    /// `method` is `None` for a parent-constructor call (`super(args)`) and
    /// `Some(name)` for a parent-method call (`super.name(args)`). The
    /// receiver is implicit in both: the current instance is the `self`.
    fn check_super(
        &self,
        span: &Span,
        method: Option<&str>,
        args: &[Expr],
    ) -> Result<(), Diagnostic> {
        let Some(class) = self.current_class.as_deref() else {
            return Err(self.err(span, "super is only allowed inside a class method"));
        };
        let Some(parent) = self.classes.get(class).and_then(|ci| ci.parent.clone()) else {
            return Err(self.err(
                span,
                format!(
                    "class '{}' has no parent class: super is not available here",
                    class
                ),
            ));
        };
        self.check_super_in(&parent, span, method, args)
    }

    /// Validate a `super` use against an explicit parent class.
    fn check_super_in(
        &self,
        parent: &str,
        span: &Span,
        method: Option<&str>,
        args: &[Expr],
    ) -> Result<(), Diagnostic> {
        let parent = parent.to_string();
        let parent = parent.as_str();
        let argc = args.len();
        match method {
            Some(m) => {
                let Some((sig, decl_cls)) = self.method_decl(parent, m) else {
                    return Err(self.err(span, format!("class '{}' has no method '{}'", parent, m)));
                };
                if sig.vis == Vis::Private {
                    return Err(self.err(
                        span,
                        format!("method '{}' of class '{}' is private", m, decl_cls),
                    ));
                }
                if Self::has_named_args(args) {
                    let names: &[String] =
                        if sig.param_names.first().map(|s| s.as_str()) == Some("self") {
                            &sig.param_names[1..]
                        } else {
                            &sig.param_names
                        };
                    let required = sig.min_arity.saturating_sub(1);
                    let label = format!("super.{}", m);
                    self.check_named_args(args, names, required, &label, span)?;
                } else if argc + 1 < sig.min_arity || argc + 1 > sig.arity() {
                    // A method takes `self` explicitly; the call does not.
                    let want = if sig.min_arity == sig.arity() {
                        format!("{} argument(s)", sig.arity() - 1)
                    } else {
                        format!("{} to {} argument(s)", sig.min_arity - 1, sig.arity() - 1)
                    };
                    return Err(self.err(
                        span,
                        format!("method {}::{} expects {}, got {}", parent, m, want, argc),
                    ));
                }
            }
            None => {
                let Some(sig) = self.method_sig(parent, "new") else {
                    return Err(self.err(span, format!("class '{}' has no constructor", parent)));
                };
                if Self::has_named_args(args) {
                    self.check_named_args(args, &sig.param_names, sig.min_arity, "super", span)?;
                } else if argc < sig.min_arity || argc > sig.arity() {
                    // A constructor takes no `self` parameter.
                    let want = if sig.min_arity == sig.arity() {
                        format!("{} argument(s)", sig.arity())
                    } else {
                        format!("{} to {} argument(s)", sig.min_arity, sig.arity())
                    };
                    return Err(self.err(
                        span,
                        format!("constructor {}::new expects {}, got {}", parent, want, argc),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Method (visibility, arity) through the inheritance chain.
    /// Validate a call whose arguments contain named arguments
    /// (`name: value`). The plain count-based arity check is skipped for such
    /// calls; this is the stricter replacement. `names` lists the callee's
    /// parameters in declaration order and `required` how many of the leading
    /// parameters have no default.
    fn check_named_args(
        &self,
        args: &[Expr],
        names: &[String],
        required: usize,
        label: &str,
        span: &Span,
    ) -> SpidResult<()> {
        let mut seen_named = false;
        let mut provided = vec![false; names.len()];
        let mut positional = 0usize;
        for a in args {
            match a {
                Expr::NamedArg {
                    name, span: nsp, ..
                } => {
                    seen_named = true;
                    match names.iter().position(|p| p == name) {
                        Some(i) => {
                            if provided[i] {
                                return Err(
                                    self.err(nsp, format!("duplicate named argument '{}'", name))
                                );
                            }
                            provided[i] = true;
                        }
                        None => {
                            return Err(self.err(
                                nsp,
                                format!("unknown parameter '{}' in the call to {}", name, label),
                            ));
                        }
                    }
                }
                other => {
                    if seen_named {
                        return Err(self.err(
                            other.span(),
                            "a positional argument cannot follow a named one",
                        ));
                    }
                    if positional < names.len() {
                        provided[positional] = true;
                    }
                    positional += 1;
                }
            }
        }
        if positional > names.len() {
            return Err(self.err(
                span,
                format!(
                    "too many positional arguments for {} (at most {})",
                    label,
                    names.len()
                ),
            ));
        }
        for (i, name) in names.iter().enumerate() {
            if !provided[i] && i < required {
                return Err(self.err(
                    span,
                    format!(
                        "missing required parameter '{}' in the call to {}",
                        name, label
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Check one call argument: a named argument checks its VALUE (the name
    /// is validated by `check_named_args` against the callee signature).
    fn check_arg(&mut self, a: &Expr) -> SpidResult<()> {
        match a {
            Expr::NamedArg { value, .. } => self.check_expr(value),
            other => self.check_expr(other),
        }
    }

    /// True when any argument is a named argument.
    fn has_named_args(args: &[Expr]) -> bool {
        args.iter().any(|a| matches!(a, Expr::NamedArg { .. }))
    }

    /// Constant default values only (`= 10`, `= "x"`, `= true`, `= null`,
    /// unary minus over a numeric literal). Expression defaults that reference
    /// earlier parameters are a documented future step — the engines fill
    /// missing arguments from baked constants today.
    fn is_const_default(e: &Expr) -> bool {
        match e {
            Expr::Int(..) | Expr::Float(..) | Expr::Str(..) | Expr::Bool(..) | Expr::Null(_) => {
                true
            }
            Expr::Unary {
                op: UnOp::Neg,
                expr,
                ..
            } => {
                matches!(**expr, Expr::Int(..) | Expr::Float(..))
            }
            Expr::List(items, _) => items.iter().all(Self::is_const_default),
            Expr::Call { callee, args, .. } => {
                matches!(
                    &**callee,
                    Expr::Ident(n, _) if matches!(n.as_str(), "map" | "list" | "set" | "tuple")
                ) && args.iter().all(Self::is_const_default)
            }
            _ => false,
        }
    }

    /// Full method signature and declaring class through the inheritance chain.
    fn method_decl(&self, class: &str, method: &str) -> Option<(&MethodInfo, String)> {
        let mut cur = Some(class.to_string());
        let mut seen = HashSet::new();
        while let Some(c) = cur {
            if !seen.insert(c.clone()) {
                return None; // cycle guard
            }
            let ci = self.class_info(&c)?;
            if let Some(m) = ci.methods.get(method) {
                return Some((m, c));
            }
            cur = ci.parent.clone();
        }
        None
    }

    /// Full method signature through the inheritance chain.
    fn method_sig(&self, class: &str, method: &str) -> Option<&MethodInfo> {
        self.method_decl(class, method).map(|(m, _)| m)
    }

    #[allow(dead_code)]
    fn method_info(&self, class: &str, method: &str) -> Option<(Vis, usize, usize)> {
        self.method_sig(class, method)
            .map(|m| (m.vis, m.arity(), m.min_arity))
    }

    fn push_scope(&mut self) {
        self.rib_marks.push(self.ribs.len());
        self.narrowed_marks.push(self.narrowed_ribs.len());
        self.scope_slot_counts.push(0);
    }

    #[inline]
    fn push_narrowed_layer(&mut self, entries: &[(SymId, Ty)]) {
        self.narrowed_marks.push(self.narrowed_ribs.len());
        if !entries.is_empty() {
            self.narrowed_ribs.extend_from_slice(entries);
        }
    }

    #[inline]
    fn pop_narrowed_layer(&mut self) {
        if let Some(mark) = self.narrowed_marks.pop() {
            self.narrowed_ribs.truncate(mark);
        }
    }

    #[inline]
    fn extend_top_narrowed(&mut self, entries: Vec<(SymId, Ty)>) {
        for (id, ty) in entries {
            self.set_narrowed_id(id, ty);
        }
    }

    #[inline]
    fn lookup_narrowed(&self, name: &str) -> Option<Ty> {
        if self.narrowed_ribs.is_empty() {
            return None;
        }
        let id = self.syms.lookup(name)?;
        for (sym, ty) in self.narrowed_ribs.iter().rev() {
            if *sym == id {
                return Some(ty.clone());
            }
        }
        None
    }

    #[inline]
    fn set_narrowed_id(&mut self, id: SymId, ty: Ty) {
        if let Some(&mark) = self.narrowed_marks.last() {
            for (sym, slot) in self.narrowed_ribs[mark..].iter_mut().rev() {
                if *sym == id {
                    *slot = ty;
                    return;
                }
            }
            self.narrowed_ribs.push((id, ty));
        }
    }

    #[inline]
    fn set_narrowed(&mut self, name: &str, ty: Ty) {
        let id = self.syms.intern(name);
        self.set_narrowed_id(id, ty);
    }

    fn clear_narrowed(&mut self, name: &str) {
        if self.narrowed_ribs.is_empty() {
            return;
        }
        let Some(id) = self.syms.lookup(name) else {
            return;
        };
        for (sym, _) in &mut self.narrowed_ribs {
            if *sym == id {
                *sym = TOMBSTONE_SYM;
            }
        }
    }

    fn invalidate_incompatible_narrowed(&mut self, name: &str, got: &Ty) {
        if self.narrowed_ribs.is_empty() {
            return;
        }
        let Some(id) = self.syms.lookup(name) else {
            return;
        };
        let drop_indices: Vec<usize> = self
            .narrowed_ribs
            .iter()
            .enumerate()
            .filter_map(|(i, (sym, prev))| (*sym == id && !self.assignable(got, prev)).then_some(i))
            .collect();
        for i in drop_indices {
            self.narrowed_ribs[i].0 = TOMBSTONE_SYM;
        }
    }

    /// Strip `Null` from a nullable/union/option/result type (R6.3).
    fn non_null_ty(ty: &Ty) -> Ty {
        match ty {
            Ty::Nullable(inner) => Self::non_null_ty(inner),
            Ty::Union(members) => {
                let mut out = Vec::new();
                for m in members {
                    if *m == Ty::Null {
                        continue;
                    }
                    let u = Self::non_null_ty(m);
                    if !out.contains(&u) {
                        out.push(u);
                    }
                }
                match out.len() {
                    0 => Ty::Any,
                    1 => out.pop().unwrap(),
                    _ => Ty::Union(out),
                }
            }
            Ty::Coll(k, Some(elem))
                if matches!(k.as_str(), "option" | "result" | "some" | "ok") =>
            {
                Self::non_null_ty(elem)
            }
            Ty::Null => Ty::Any,
            other => other.clone(),
        }
    }

    fn declared_or_narrowed_ty(&self, name: &str) -> Ty {
        if let Some(t) = self.lookup_narrowed(name) {
            return t;
        }
        self.lookup(name)
            .and_then(|v| v.ty.clone())
            .unwrap_or(Ty::Any)
    }

    /// Extract `(when_true, when_false)` narrowing maps from a guard condition
    /// (`x != null`, `x == null`, `is_null(x)`, `not ...`, `and`, `or`).
    fn type_of_tag_ty(tag: &str) -> Option<Ty> {
        match tag {
            "int" => Some(Ty::Int),
            "float" => Some(Ty::Float),
            "bool" => Some(Ty::Bool),
            "string" => Some(Ty::Str),
            "null" => Some(Ty::Null),
            "list" => Some(Ty::Coll("list".to_string(), None)),
            "map" => Some(Ty::Coll("map".to_string(), None)),
            "set" => Some(Ty::Coll("set".to_string(), None)),
            "bytes" => Some(Ty::Coll("bytes".to_string(), None)),
            "tuple" => Some(Ty::Coll("tuple".to_string(), None)),
            _ => None,
        }
    }

    fn type_of_arg_ident(e: &Expr) -> Option<&str> {
        if let Expr::Call { callee, args, .. } = e {
            if let Expr::Ident(fname, _) = &**callee {
                if fname == "type_of" && args.len() == 1 {
                    if let Expr::Ident(name, _) = &args[0] {
                        return Some(name.as_str());
                    }
                }
            }
        }
        None
    }

    fn check_index_key_ty(&self, ot: &Ty, it: &Ty, span: &Span) -> SpidResult<()> {
        let needs_int = match ot {
            Ty::Str => true,
            Ty::Coll(kind, _) => {
                matches!(
                    kind.as_str(),
                    "list" | "tuple" | "bytes" | "ring_buffer" | "fixed_array"
                )
            }
            _ => false,
        };
        if needs_int {
            let can_be_int = match it {
                Ty::Any | Ty::Int => true,
                Ty::Union(ms) => ms.iter().any(|m| matches!(m, Ty::Int | Ty::Any)),
                _ => false,
            };
            if !can_be_int {
                return Err(self.mismatch(
                    span,
                    format!(
                        "subscript of {} must be an int, got {}",
                        ot.name(),
                        it.name()
                    ),
                ));
            }
        }
        Ok(())
    }

    fn extract_null_guards(&self, cond: &Expr) -> NarrowGuardPairs {
        match cond {
            Expr::Binary { op, l, r, .. } if matches!(op, BinOp::Ne | BinOp::Eq) => {
                let ident = match (&**l, &**r) {
                    (Expr::Ident(n, _), Expr::Null(_)) | (Expr::Null(_), Expr::Ident(n, _)) => {
                        Some(n.as_str())
                    }
                    _ => None,
                };
                if let Some(name) = ident {
                    if let Some(id) = self.syms.lookup(name) {
                        let base = self.declared_or_narrowed_ty(name);
                        let non_null = Self::non_null_ty(&base);
                        if *op == BinOp::Ne {
                            return (vec![(id, non_null)], vec![(id, Ty::Null)]);
                        } else {
                            return (vec![(id, Ty::Null)], vec![(id, non_null)]);
                        }
                    }
                }
                // LB-56: narrow `type_of(x) == "list"` (and other runtime type tags).
                let tag_guard = match (
                    Self::type_of_arg_ident(l),
                    Self::string_literal(r),
                    Self::type_of_arg_ident(r),
                    Self::string_literal(l),
                ) {
                    (Some(name), Some(tag), _, _) => Some((name, tag)),
                    (_, _, Some(name), Some(tag)) => Some((name, tag)),
                    _ => None,
                };
                if let Some((name, tag)) = tag_guard {
                    let narrow_ty = Self::type_of_tag_ty(tag).or_else(|| {
                        if self.classes.contains_key(tag) || self.ancestor_classes.contains_key(tag)
                        {
                            Some(Ty::Class(tag.to_string()))
                        } else {
                            None
                        }
                    });
                    if let (Some(narrow_ty), Some(id)) = (narrow_ty, self.syms.lookup(name)) {
                        let mut t_map = Vec::with_capacity(1);
                        let mut f_map = Vec::with_capacity(1);
                        if *op == BinOp::Eq {
                            t_map.push((id, narrow_ty.clone()));
                            if narrow_ty == Ty::Null {
                                let base = self.declared_or_narrowed_ty(name);
                                f_map.push((id, Self::non_null_ty(&base)));
                            }
                        } else {
                            f_map.push((id, narrow_ty.clone()));
                            if narrow_ty == Ty::Null {
                                let base = self.declared_or_narrowed_ty(name);
                                t_map.push((id, Self::non_null_ty(&base)));
                            }
                        }
                        return (t_map, f_map);
                    }
                }
                (Vec::new(), Vec::new())
            }
            Expr::Call { callee, args, .. } => {
                if let Expr::Ident(fname, _) = &**callee {
                    if fname == "is_null" && args.len() == 1 {
                        if let Expr::Ident(name, _) = &args[0] {
                            if let Some(id) = self.syms.lookup(name) {
                                let base = self.declared_or_narrowed_ty(name);
                                let non_null = Self::non_null_ty(&base);
                                return (vec![(id, Ty::Null)], vec![(id, non_null)]);
                            }
                        }
                    }
                }
                (Vec::new(), Vec::new())
            }
            Expr::Unary {
                op: UnOp::Not,
                expr,
                ..
            } => {
                let (t_map, f_map) = self.extract_null_guards(expr);
                (f_map, t_map)
            }
            Expr::Logical {
                op: LogOp::And,
                l,
                r,
                ..
            } => {
                let (mut lt, _) = self.extract_null_guards(l);
                let (rt, _) = self.extract_null_guards(r);
                lt.extend(rt);
                (lt, Vec::new())
            }
            Expr::Logical {
                op: LogOp::Or,
                l,
                r,
                ..
            } => {
                let (_, mut lf) = self.extract_null_guards(l);
                let (_, rf) = self.extract_null_guards(r);
                lf.extend(rf);
                (Vec::new(), lf)
            }
            _ => (Vec::new(), Vec::new()),
        }
    }

    fn block_always_diverges(b: &Block) -> bool {
        b.stmts.last().is_some_and(|s| {
            matches!(
                s,
                Stmt::Return { .. }
                    | Stmt::Throw { .. }
                    | Stmt::Break { .. }
                    | Stmt::Continue { .. }
            )
        })
    }

    fn ret_allows_implicit_null(te: &TypeExpr) -> bool {
        te.nullable
            || te.name.eq_ignore_ascii_case("null")
            || te.name.eq_ignore_ascii_case("any")
            || te.union.iter().any(|u| {
                u.nullable
                    || u.name.eq_ignore_ascii_case("null")
                    || u.name.eq_ignore_ascii_case("any")
            })
    }

    fn expr_contains_yield(e: &Expr) -> bool {
        match e {
            Expr::If { then, els, .. } => {
                Self::stmts_contain_yield(&then.stmts)
                    || els
                        .as_ref()
                        .is_some_and(|b| Self::stmts_contain_yield(&b.stmts))
            }
            Expr::Match { arms, .. } => arms
                .iter()
                .any(|a| Self::stmts_contain_yield(&a.body.stmts)),
            Expr::Try { expr, fallback, .. } => {
                Self::expr_contains_yield(expr) || Self::expr_contains_yield(fallback)
            }
            _ => false,
        }
    }

    fn stmts_contain_yield(stmts: &[Stmt]) -> bool {
        for s in stmts {
            let found = match s {
                Stmt::Yield { .. } => true,
                Stmt::Block(b) => Self::stmts_contain_yield(&b.stmts),
                Stmt::Defer { body, .. } => Self::stmts_contain_yield(std::slice::from_ref(body)),
                Stmt::If {
                    then, elifs, els, ..
                } => {
                    Self::stmts_contain_yield(&then.stmts)
                        || elifs
                            .iter()
                            .any(|(_, eb)| Self::stmts_contain_yield(&eb.stmts))
                        || els
                            .as_ref()
                            .is_some_and(|b| Self::stmts_contain_yield(&b.stmts))
                }
                Stmt::While { body, .. } | Stmt::ForIn { body, .. } => {
                    Self::stmts_contain_yield(&body.stmts)
                }
                Stmt::ForC { init, body, .. } => {
                    Self::stmts_contain_yield(std::slice::from_ref(init.as_ref()))
                        || Self::stmts_contain_yield(&body.stmts)
                }
                Stmt::Try {
                    body,
                    catch,
                    finally,
                    ..
                } => {
                    Self::stmts_contain_yield(&body.stmts)
                        || catch
                            .as_ref()
                            .is_some_and(|c| Self::stmts_contain_yield(&c.body.stmts))
                        || finally
                            .as_ref()
                            .is_some_and(|b| Self::stmts_contain_yield(&b.stmts))
                }
                Stmt::Expr(e) => Self::expr_contains_yield(e),
                _ => false,
            };
            if found {
                return true;
            }
        }
        false
    }

    fn stmts_can_break(stmts: &[Stmt]) -> bool {
        for s in stmts {
            let found = match s {
                Stmt::Break { .. } => true,
                Stmt::Block(b) => Self::stmts_can_break(&b.stmts),
                Stmt::Defer { body, .. } => Self::stmts_can_break(std::slice::from_ref(body)),
                Stmt::If {
                    then, elifs, els, ..
                } => {
                    Self::stmts_can_break(&then.stmts)
                        || elifs.iter().any(|(_, eb)| Self::stmts_can_break(&eb.stmts))
                        || els
                            .as_ref()
                            .is_some_and(|b| Self::stmts_can_break(&b.stmts))
                }
                Stmt::Try {
                    body,
                    catch,
                    finally,
                    ..
                } => {
                    Self::stmts_can_break(&body.stmts)
                        || catch
                            .as_ref()
                            .is_some_and(|c| Self::stmts_can_break(&c.body.stmts))
                        || finally
                            .as_ref()
                            .is_some_and(|b| Self::stmts_can_break(&b.stmts))
                }
                Stmt::Expr(Expr::If { then, els, .. }) => {
                    Self::stmts_can_break(&then.stmts)
                        || els
                            .as_ref()
                            .is_some_and(|b| Self::stmts_can_break(&b.stmts))
                }
                Stmt::Expr(Expr::Match { arms, .. }) => {
                    arms.iter().any(|a| Self::stmts_can_break(&a.body.stmts))
                }
                _ => false,
            };
            if found {
                return true;
            }
        }
        false
    }

    fn match_always_returns(&self, arms: &[MatchArm]) -> bool {
        if arms.is_empty() || !arms.iter().all(|a| self.stmts_always_return(&a.body.stmts)) {
            return false;
        }
        let mut has_catch_all = false;
        let mut mixed = false;
        let mut owner: Option<&str> = None;
        let mut covered: Vec<&str> = Vec::new();
        for arm in arms {
            if arm.guard.is_some() {
                continue;
            }
            if Self::pattern_is_catchall(&arm.pattern) {
                has_catch_all = true;
                break;
            }
            if !mixed
                && !self.collect_covered_variants(&arm.pattern, None, &mut owner, &mut covered)
            {
                mixed = true;
            }
        }
        if has_catch_all {
            return true;
        }
        if mixed {
            return false;
        }
        let Some(e) = owner else {
            return false;
        };
        let Some(all) = self.enums.get(e) else {
            return false;
        };
        all.iter().all(|v| covered.contains(&v.as_str()))
    }

    fn stmt_always_returns(&self, s: &Stmt) -> bool {
        match s {
            Stmt::Return { .. } | Stmt::Throw { .. } => true,
            Stmt::Block(b) => self.stmts_always_return(&b.stmts),
            Stmt::If {
                then,
                elifs,
                els: Some(els),
                ..
            } => {
                self.stmts_always_return(&then.stmts)
                    && elifs
                        .iter()
                        .all(|(_, eb)| self.stmts_always_return(&eb.stmts))
                    && self.stmts_always_return(&els.stmts)
            }
            Stmt::While { cond, body, .. } => {
                matches!(cond.as_ref(), Expr::Bool(true, _)) && !Self::stmts_can_break(&body.stmts)
            }
            Stmt::Try {
                body,
                catch,
                finally,
                ..
            } => {
                if finally
                    .as_ref()
                    .is_some_and(|fb| self.stmts_always_return(&fb.stmts))
                {
                    return true;
                }
                if let Some(c) = catch {
                    self.stmts_always_return(&body.stmts) && self.stmts_always_return(&c.body.stmts)
                } else {
                    self.stmts_always_return(&body.stmts)
                }
            }
            Stmt::Expr(Expr::If {
                then,
                els: Some(els),
                ..
            }) => self.stmts_always_return(&then.stmts) && self.stmts_always_return(&els.stmts),
            Stmt::Expr(Expr::Match { arms, .. }) => self.match_always_returns(arms),
            _ => false,
        }
    }

    fn stmts_always_return(&self, stmts: &[Stmt]) -> bool {
        stmts.iter().any(|s| self.stmt_always_returns(s))
    }

    fn check_definite_return(
        &self,
        kind: &str,
        name: &str,
        ret: Option<&TypeExpr>,
        stmts: &[Stmt],
        span: &Span,
    ) -> SpidResult<()> {
        let Some(ret_te) = ret else {
            return Ok(());
        };
        if Self::ret_allows_implicit_null(ret_te) || Self::stmts_contain_yield(stmts) {
            return Ok(());
        }
        if self.stmts_always_return(stmts) {
            return Ok(());
        }
        let resolved = self.resolve_type(ret_te);
        let want_name = if matches!(resolved, Ty::Any) {
            ret_te.name.clone()
        } else {
            resolved.name()
        };
        Err(self
            .err(
                span,
                format!(
                    "{kind} '{name}' declared to return {want_name} does not return a value on all code paths"
                ),
            )
            .with_help(
                "add a `return` statement on every path, or make the return type nullable (e.g. `-> int?`)",
            ))
    }

    fn infer_thrown_type(&self, b: &Block) -> Option<Ty> {
        let mut acc: Option<Ty> = None;
        for s in &b.stmts {
            let sub = match s {
                Stmt::Throw { value, .. } => Some(self.type_of(value)),
                Stmt::If {
                    then, elifs, els, ..
                } => {
                    let mut t = self.infer_thrown_type(then);
                    for (_, eb) in elifs {
                        if let Some(et) = self.infer_thrown_type(eb) {
                            t = Some(match t {
                                Some(prev) => common_type(prev, et),
                                None => et,
                            });
                        }
                    }
                    if let Some(els_b) = els {
                        if let Some(et) = self.infer_thrown_type(els_b) {
                            t = Some(match t {
                                Some(prev) => common_type(prev, et),
                                None => et,
                            });
                        }
                    }
                    t
                }
                Stmt::While { body, .. } | Stmt::ForIn { body, .. } => self.infer_thrown_type(body),
                Stmt::Block(body) => self.infer_thrown_type(body),
                _ => None,
            };
            if let Some(t) = sub {
                acc = Some(match acc {
                    Some(prev) => common_type(prev, t),
                    None => t,
                });
            }
        }
        acc.filter(|t| *t != Ty::Any)
    }

    /// Record that `name` was read, so the unused-* lints stay quiet.
    #[inline]
    fn mark_used(&mut self, name: &str) {
        let Some(id) = self.syms.lookup(name) else {
            return;
        };
        for (sym, info) in self.ribs.iter_mut().rev() {
            if *sym == id {
                info.used = true;
                return;
            }
        }
        if self.globals_open {
            if let Some(v) = self.globals.get_mut(&id) {
                v.used = true;
            }
        }
    }

    #[inline]
    fn mark_initialized(&mut self, name: &str) {
        let Some(id) = self.syms.lookup(name) else {
            return;
        };
        for (sym, info) in self.ribs.iter_mut().rev() {
            if *sym == id {
                info.uninit = false;
                return;
            }
        }
        if self.globals_open {
            if let Some(v) = self.globals.get_mut(&id) {
                v.uninit = false;
            }
        }
    }

    fn snapshot_uninit(&self) -> Vec<bool> {
        self.ribs.iter().map(|(_, v)| v.uninit).collect()
    }

    fn restore_uninit(&mut self, snap: &[bool]) {
        for ((_, var), &val) in self.ribs.iter_mut().zip(snap.iter()) {
            var.uninit = val;
        }
    }

    fn merge_uninit_branches(&mut self, before: &[bool], branch_states: &[Vec<bool>]) {
        if branch_states.is_empty() {
            self.restore_uninit(before);
            return;
        }
        let n = before.len().min(self.ribs.len());
        for i in 0..n {
            let all_init = branch_states.iter().all(|b| i < b.len() && !b[i]);
            self.ribs[i].1.uninit = before[i] && !all_init;
        }
    }

    fn enum_ident_variants(&self, e: &Expr) -> Option<(&str, &Vec<String>)> {
        let Expr::Ident(name, _) = e else {
            return None;
        };
        let (ename, variants) = self.enums.get_key_value(name)?;
        if let Some(id) = self.syms.lookup(name) {
            if self.ribs.iter().rev().any(|(sym, _)| *sym == id) {
                return None;
            }
        }
        Some((ename.as_str(), variants))
    }

    fn emit_unused_warning(&mut self, sym: SymId, info: VarInfo, top_level: bool) {
        let name = self.syms.resolve(sym);
        if info.used || name.starts_with('_') || (info.kind == BindKind::Import && !top_level) {
            return;
        }
        let Some(span) = info.decl else {
            return;
        };
        let (lint, what) = match info.kind {
            BindKind::Param => (Lint::UnusedParameter, "parameter"),
            BindKind::Import => (Lint::UnusedImport, "import"),
            BindKind::Local => (Lint::UnusedVariable, "variable"),
        };
        if top_level && info.kind != BindKind::Import {
            return;
        }
        let msg = format!("unused {} '{}'", what, name);
        self.warnings.push(Diagnostic::warning(lint, span, msg));
    }

    fn pop_scope(&mut self) {
        self.pop_narrowed_layer();
        let _ = self.scope_slot_counts.pop();
        if let Some(mark) = self.rib_marks.pop() {
            let mut idx = mark;
            while idx < self.ribs.len() {
                let sym = self.ribs[idx].0;
                let info = &self.ribs[idx].1;
                if !info.used
                    && info.kind != BindKind::Import
                    && info.decl.is_some()
                    && !self.syms.resolve(sym).starts_with('_')
                {
                    let (lint, what) = match info.kind {
                        BindKind::Param => (Lint::UnusedParameter, "parameter"),
                        BindKind::Import => (Lint::UnusedImport, "import"),
                        BindKind::Local => (Lint::UnusedVariable, "variable"),
                    };
                    let span = info.decl.clone().unwrap();
                    let msg = format!("unused {} '{}'", what, self.syms.resolve(sym));
                    self.warnings.push(Diagnostic::warning(lint, span, msg));
                }
                idx += 1;
            }
            self.ribs.truncate(mark);
        } else if self.globals_open {
            self.globals_open = false;
            let globals = std::mem::take(&mut self.globals);
            for (sym, info) in globals {
                self.emit_unused_warning(sym, info, true);
            }
        }
    }

    fn check_block(&mut self, b: &Block) -> SpidResult<()> {
        self.push_scope();
        let r = self.check_stmts(&b.stmts);
        self.pop_scope();
        r
    }

    fn check_stmts(&mut self, stmts: &[Stmt]) -> SpidResult<()> {
        let mut terminated = false;
        // One report per block: a run of dead statements is one finding.
        let mut dead_reported = false;
        for s in stmts {
            if terminated && !dead_reported {
                self.warnings.push(Diagnostic::warning(
                    Lint::UnreachableCode,
                    s.span().clone(),
                    "unreachable code: this statement follows a `return`, `throw`, \
                     `break`, or `continue`",
                ));
                dead_reported = true;
            }
            if let Err(d) = self.check_stmt(s) {
                if self.collect_errors && self.errors.len() < 50 {
                    self.errors.push(d);
                    // Bind a placeholder `Any` variable when a `let`/`const`
                    // initializer failed so later lines don't cascade into
                    // spurious `unknown name` errors (LB-24).
                    match s {
                        Stmt::Let { name, span, .. } | Stmt::Const { name, span, .. }
                            if self.current_scope_get(name).is_none() =>
                        {
                            let _ = self.declare(
                                name,
                                span,
                                VarInfo {
                                    is_const: matches!(s, Stmt::Const { .. }),
                                    used: true,
                                    ..Default::default()
                                },
                            );
                        }
                        _ => {}
                    }
                } else {
                    return Err(d);
                }
            }
            terminated = matches!(
                s,
                Stmt::Return { .. }
                    | Stmt::Throw { .. }
                    | Stmt::Break { .. }
                    | Stmt::Continue { .. }
            );
        }
        Ok(())
    }

    fn check_stmt(&mut self, s: &Stmt) -> SpidResult<()> {
        match s {
            Stmt::Yield { value, span } => {
                if self.defer_depth > 0 {
                    return Err(self.err(span, "cannot use 'yield' inside a defer statement"));
                }
                if self.in_main_fn {
                    return Err(self.err(span, "fn main cannot be a generator"));
                }
                self.check_expr(value)
            }
            Stmt::Defer { body, .. } => {
                self.defer_depth += 1;
                let r = self.check_stmt(body);
                self.defer_depth -= 1;
                r
            }
            // Variants were registered in pass 1; a variant declaration carries
            // no body to check.
            Stmt::Enum(_) => Ok(()),
            Stmt::LetTuple {
                names, value, span, ..
            } => {
                self.check_expr(value)?;
                let rhs_ty = self.type_of(value);
                let elem_tys: Option<Vec<Ty>> = match rhs_ty {
                    Ty::Tuple(elems) => {
                        if elems.len() != names.len() {
                            return Err(self.mismatch(
                                span,
                                format!(
                                    "tuple destructuring expects {} values, got {}",
                                    names.len(),
                                    elems.len()
                                ),
                            ));
                        }
                        Some(elems)
                    }
                    _ => None,
                };
                for (i, n) in names.iter().enumerate() {
                    let bind_ty = elem_tys.as_ref().and_then(|es| {
                        let t = &es[i];
                        if *t == Ty::Any {
                            None
                        } else {
                            Some(t.clone())
                        }
                    });
                    self.declare(
                        n,
                        span,
                        VarInfo {
                            is_const: false,
                            class: None,
                            ty: bind_ty,
                            is_import: false,
                            ..Default::default()
                        },
                    )?;
                }
                Ok(())
            }
            Stmt::LetPat { pattern, value, .. } => {
                self.check_expr(value)?;
                self.declare_pattern(pattern)
            }
            Stmt::Import { path, alias, span } => {
                let (names, unexported, mod_funcs) =
                    crate::modules::module_info_with_funcs_in_cached_with_alias(
                        path,
                        alias.as_deref(),
                        &self.source_file,
                        span,
                        &self.module_dirs,
                        &mut self.parsed_modules,
                    )?;
                let mut func_map: FxHashMap<String, FuncInfo> = FxHashMap::default();
                for f in &mod_funcs {
                    if let Some(fname) = &f.name {
                        func_map.insert(fname.clone(), Self::func_info_from_proto(f));
                    }
                }
                for (u_name, mod_display, kind) in unexported {
                    self.unexported_module_names
                        .insert(u_name, (mod_display, kind));
                }
                if let Some(selections) = alias
                    .as_deref()
                    .and_then(crate::modules::parse_import_selections)
                {
                    for (export_name, local_name) in selections {
                        if let Some(fi) = func_map.get(&export_name) {
                            self.imported_funcs.insert(local_name.clone(), fi.clone());
                        }
                        let Some((_, is_const)) =
                            names.iter().find(|(n, _)| n == &export_name).cloned()
                        else {
                            if let Some((mod_display, kind)) =
                                self.unexported_module_names.get(&export_name).cloned()
                            {
                                return Err(self.err(
                                    span,
                                    format!(
                                        "{} '{}' in module '{}' is private (add 'public' to export it)",
                                        kind, export_name, mod_display
                                    ),
                                ));
                            }
                            return Err(self.err(
                                span,
                                format!("module '{}' does not export '{}'", path, export_name),
                            ));
                        };
                        let local_here = self
                            .current_scope_get(&local_name)
                            .map(|v| !v.is_import)
                            .unwrap_or(false);
                        if local_here && !self.predeclared.contains(&local_name) {
                            return Err(self.err(
                                span,
                                format!("import '{}' shadows a local binding", local_name),
                            ));
                        }
                        if let Some(v) = self.current_scope_get(&local_name) {
                            if v.is_import {
                                return Err(self.err(
                                    span,
                                    format!(
                                        "import collision: '{}' is imported by multiple modules",
                                        local_name
                                    ),
                                ));
                            }
                        }
                        self.current_scope_insert(
                            &local_name,
                            VarInfo {
                                is_const,
                                class: None,
                                ty: None,
                                is_import: true,
                                kind: BindKind::Import,
                                decl: Some(span.clone()),
                                ..Default::default()
                            },
                        );
                    }
                } else if let Some(alias_name) = alias {
                    let local_here = self
                        .current_scope_get(alias_name)
                        .map(|v| !v.is_import)
                        .unwrap_or(false);
                    if local_here && !self.predeclared.contains(alias_name) {
                        return Err(self.err(
                            span,
                            format!("import '{}' shadows a local binding", alias_name),
                        ));
                    }
                    if let Some(v) = self.current_scope_get(alias_name) {
                        if v.is_import {
                            return Err(self.err(
                                span,
                                format!(
                                    "import collision: '{}' is imported multiple times",
                                    alias_name
                                ),
                            ));
                        }
                    }
                    // The alias is a namespace: remember the module's
                    // `public const` exports so a rebind through it can be
                    // rejected (`mu["VERSION"] = 1`).
                    let consts: Vec<String> = names
                        .iter()
                        .filter(|(_, is_const)| *is_const)
                        .map(|(n, _)| n.clone())
                        .collect();
                    self.current_scope_insert(
                        alias_name,
                        VarInfo {
                            is_const: true,
                            class: None,
                            ty: None,
                            is_import: true,
                            kind: BindKind::Import,
                            decl: Some(span.clone()),
                            import_consts: if consts.is_empty() {
                                None
                            } else {
                                Some(consts)
                            },
                            ..Default::default()
                        },
                    );
                    self.imported_ns_funcs.insert(alias_name.clone(), func_map);
                } else {
                    for (fname, fi) in func_map {
                        self.imported_funcs.insert(fname, fi);
                    }
                    for (n, is_const) in names {
                        // Collision detection against a same-named LOCAL binding
                        // in this scope.
                        let local_here = self
                            .current_scope_get(&n)
                            .map(|v| !v.is_import)
                            .unwrap_or(false);
                        if local_here && !self.predeclared.contains(&n) {
                            return Err(
                                self.err(span, format!("import '{}' shadows a local binding", n))
                            );
                        }
                        // Collision detection against an existing IMPORT binding in this scope.
                        if let Some(v) = self.current_scope_get(&n) {
                            if v.is_import {
                                return Err(self.err(
                                    span,
                                    format!(
                                        "import collision: '{}' is imported by multiple modules",
                                        n
                                    ),
                                ));
                            }
                        }
                        self.current_scope_insert(
                            &n,
                            VarInfo {
                                is_const,
                                class: None,
                                ty: None,
                                is_import: true,
                                kind: BindKind::Import,
                                decl: Some(span.clone()),
                                ..Default::default()
                            },
                        );
                    }
                }
                Ok(())
            }
            Stmt::Fn(f) => {
                // Erased generics: make the parameter names visible to the
                // return-type annotation and the body (so `-> T` resolves).
                for (tp, bound_opt) in f.type_params.iter().zip(f.type_bounds.iter()) {
                    if let Some(bound) = bound_opt {
                        self.check_type_bound(tp, bound, &f.span)?;
                    }
                }
                self.type_params.push(f.type_params.clone());
                if f.params.iter().any(|p| p.name == "self") {
                    return Err(self.err(&f.span, "self is only allowed in methods"));
                }
                if let Some(name) = &f.name {
                    // A local fn may not shadow an imported binding in the
                    // SAME scope: the file-mode case is an import that
                    // overwrote this chunk's pass-1 pre-declaration (probe
                    // p09); the REPL case is caught at pass 1. Ordinary
                    // nested-scope shadowing stays legal, exactly like `let`.
                    if let Some(v) = self.current_scope_get(name) {
                        if v.is_import {
                            return Err(self.err(
                                &f.span,
                                format!("local '{}' shadows an imported binding", name),
                            ));
                        }
                    }
                }
                if self.scope_depth() == 1 {
                    if let Some(name) = &f.name {
                        // BUG-43: exported `public fn` in non-entry library modules
                        // (e.g. `ui.list`, `state.set`) form a namespaced module API
                        // rather than shadowing bare top-level builtins in an entry file.
                        let is_library_export = f.vis == Vis::Public
                            && (!self.is_main || !self.funcs.contains_key("main"));
                        if !is_library_export && Self::is_builtin_name(name) {
                            self.warnings.push(Diagnostic::warning(
                                Lint::BuiltinShadow,
                                f.span.clone(),
                                format!("function '{}' shadows builtin '{}'", name, name),
                            ));
                        }
                    }
                }
                if self.scope_depth() > 1 {
                    if let Some(name) = &f.name {
                        self.declare(
                            name,
                            &f.span,
                            VarInfo {
                                is_const: false,
                                class: None,
                                // F5: nested functions carry their signature.
                                ty: Some(self.fn_sig_type(f)),
                                is_import: false,
                                ..Default::default()
                            },
                        )?;
                    }
                }
                self.fn_depth += 1;
                let was_main_fn = self.in_main_fn;
                if self.is_main && f.name.as_deref() == Some("main") {
                    self.in_main_fn = true;
                }
                let was_async = self.in_async;
                self.in_async = f.is_async;
                // `break`/`continue` are lexically scoped to the loops of the
                // function they appear in: entering a function body starts a
                // fresh loop context (the tree engine raises "break outside a
                // loop" at runtime for this shape; without the reset the
                // checker accepts it and the VM compiler then panics on a
                // `break` bound for an enclosing loop it cannot see).
                let was_loop_depth = std::mem::replace(&mut self.loop_depth, 0);
                let was_loop_labels = std::mem::take(&mut self.loop_labels);
                let was_defer_depth = std::mem::replace(&mut self.defer_depth, 0);
                self.fn_scope_base.push(self.scope_depth());
                self.push_scope();
                let mut names = FxHashSet::default();
                if f.params.len() > 255 {
                    return Err(self.err(&f.span, "too many parameters in one function (max 255)"));
                }
                for p in &f.params {
                    if p.name != "_" && !names.insert(p.name.clone()) {
                        return Err(self.err(&p.span, format!("duplicate parameter '{}'", p.name)));
                    }
                    if let Some(d) = &p.default {
                        if !Self::is_const_default(d) {
                            return Err(self.err(
                                &p.span,
                                format!(
                                    "the default for parameter '{}' must be a constant \
                                     (a literal number, string, bool, or null)",
                                    p.name
                                ),
                            ));
                        }
                    }
                    if let Some(t) = &p.ty {
                        self.check_type_expr(t)?;
                    }
                    if f.vis == Vis::Public && self.scope_depth() == 2 {
                        self.check_strict_type_ann(
                            p.ty.as_deref(),
                            &p.span,
                            &format!(
                                "parameter '{}' of public function '{}'",
                                p.name,
                                f.name.as_deref().unwrap_or("<anonymous>")
                            ),
                        )?;
                    }
                    let class = p.ty.as_ref().and_then(|t| {
                        if self.classes.contains_key(&t.name) {
                            Some(t.name.clone())
                        } else {
                            None
                        }
                    });
                    self.declare(
                        &p.name,
                        &p.span,
                        VarInfo {
                            is_const: false,
                            class,
                            ty: p.ty.as_ref().map(|t| self.resolve_type(t)),
                            is_import: false,
                            kind: BindKind::Param,
                            // BUG-012: body-less `extern fn` prototypes cannot
                            // reference their parameter names.
                            used: f.is_extern,
                            ..Default::default()
                        },
                    )?;
                }
                if let Some(ret) = &f.ret {
                    self.check_type_expr(ret)?;
                }
                if f.vis == Vis::Public && self.scope_depth() == 2 {
                    self.check_strict_type_ann(
                        f.ret.as_deref(),
                        &f.span,
                        &format!(
                            "return type of public function '{}'",
                            f.name.as_deref().unwrap_or("<anonymous>")
                        ),
                    )?;
                }
                let saved_ret = self.current_ret.take();
                self.current_ret = f.ret.as_ref().map(|t| self.resolve_type(t));
                let r = self.check_stmts(&f.body.stmts);
                let ret_check = if r.is_ok() && !f.is_extern {
                    self.check_definite_return(
                        "function",
                        f.name.as_deref().unwrap_or("<anonymous>"),
                        f.ret.as_deref(),
                        &f.body.stmts,
                        &f.span,
                    )
                } else {
                    Ok(())
                };
                self.in_main_fn = was_main_fn;
                self.current_ret = saved_ret;
                self.pop_scope();
                self.fn_scope_base.pop();
                self.in_async = was_async;
                self.loop_depth = was_loop_depth;
                self.loop_labels = was_loop_labels;
                self.defer_depth = was_defer_depth;
                self.fn_depth -= 1;
                self.type_params.pop();
                r?;
                ret_check
            }
            Stmt::Class(c) => {
                // LB-18: base class, implemented interfaces, field types, and
                // method signature types all count as uses of imported names.
                if let Some(p) = &c.parent {
                    self.mark_used(p);
                }
                for iface in &c.interfaces {
                    self.mark_used(iface);
                }
                self.current_class = Some(c.name.clone());
                for (tp, bound_opt) in c.type_params.iter().zip(c.type_bounds.iter()) {
                    if let Some(bound) = bound_opt {
                        self.check_type_bound(tp, bound, &c.span)?;
                    }
                }
                self.type_params.push(c.type_params.clone());
                for f in &c.fields {
                    if let Some(t) = &f.ty {
                        self.check_type_expr(t)?;
                    }
                    if c.vis == Vis::Public && f.vis == Vis::Public {
                        self.check_strict_type_ann(
                            f.ty.as_ref(),
                            &f.span,
                            &format!("public field '{}.{}'", c.name, f.name),
                        )?;
                    }
                }
                // method bodies: self + fields in scope
                for m in &c.methods {
                    self.type_params.push(m.type_params.clone());
                    for p in &m.params {
                        if let Some(t) = &p.ty {
                            self.check_type_expr(t)?;
                        }
                        if c.vis == Vis::Public && m.vis == Vis::Public && p.name != "self" {
                            self.check_strict_type_ann(
                                p.ty.as_deref(),
                                &p.span,
                                &format!(
                                    "parameter '{}' of public method '{}.{}'",
                                    p.name,
                                    c.name,
                                    m.name.as_deref().unwrap_or("<method>")
                                ),
                            )?;
                        }
                    }
                    if let Some(ret) = &m.ret {
                        self.check_type_expr(ret)?;
                    }
                    if c.vis == Vis::Public
                        && m.vis == Vis::Public
                        && m.name.as_deref() != Some("new")
                    {
                        self.check_strict_type_ann(
                            m.ret.as_deref(),
                            &m.span,
                            &format!(
                                "return type of public method '{}.{}'",
                                c.name,
                                m.name.as_deref().unwrap_or("<method>")
                            ),
                        )?;
                    }
                    if m.params.len() > 255 {
                        self.type_params.pop();
                        return Err(
                            self.err(&m.span, "too many parameters in one function (max 255)")
                        );
                    }
                    // `abstract fn m(params);` is a *declaration*: the body is
                    // empty, so binding `self` and the parameters would only
                    // produce an "unused variable 'self'" warning for a method
                    // that has no code to use anything. Check the signature
                    // and move on - a concrete subclass supplies the body.
                    let is_decl = m
                        .name
                        .as_deref()
                        .is_some_and(|n| c.abstracts.iter().any(|a| a == n));
                    if is_decl {
                        self.type_params.pop();
                        continue;
                    }
                    self.fn_depth += 1;
                    let was_async = self.in_async;
                    self.in_async = m.is_async;
                    // Fresh loop context per method body (see Stmt::Fn).
                    let was_loop_depth = std::mem::replace(&mut self.loop_depth, 0);
                    let was_defer_depth = std::mem::replace(&mut self.defer_depth, 0);
                    self.fn_scope_base.push(self.scope_depth());
                    self.push_scope();
                    let is_ctor = m.name.as_deref() == Some("new");
                    if is_ctor {
                        // constructor parameters do not include self, but the
                        // constructor body still sees the instance
                        self.declare(
                            "self",
                            &m.span,
                            VarInfo {
                                is_const: false,
                                class: Some(c.name.clone()),
                                ty: Some(Ty::Class(c.name.clone())),
                                is_import: false,
                                used: true,
                                ..Default::default()
                            },
                        )?;
                        let mut names = HashSet::new();
                        for p in &m.params {
                            if p.name != "_" && !names.insert(p.name.clone()) {
                                return Err(
                                    self.err(&p.span, format!("duplicate parameter '{}'", p.name))
                                );
                            }
                            self.declare(
                                &p.name,
                                &p.span,
                                VarInfo {
                                    is_const: false,
                                    class: None,
                                    ty: p.ty.as_ref().map(|t| self.resolve_type(t)),
                                    is_import: false,
                                    ..Default::default()
                                },
                            )?;
                        }
                    } else {
                        // N25: `self` is mandatory syntax on every method signature, so
                        // stateless methods must not trigger a false-positive `unused variable 'self'`.
                        self.declare(
                            "self",
                            &m.span,
                            VarInfo {
                                is_const: false,
                                class: Some(c.name.clone()),
                                ty: Some(Ty::Class(c.name.clone())),
                                is_import: false,
                                used: true,
                                ..Default::default()
                            },
                        )?;
                        let mut names = HashSet::new();
                        for p in m.params.iter().skip(1) {
                            if p.name != "_" && !names.insert(p.name.clone()) {
                                return Err(
                                    self.err(&p.span, format!("duplicate parameter '{}'", p.name))
                                );
                            }
                            self.declare(
                                &p.name,
                                &p.span,
                                VarInfo {
                                    is_const: false,
                                    class: None,
                                    ty: p.ty.as_ref().map(|t| self.resolve_type(t)),
                                    is_import: false,
                                    ..Default::default()
                                },
                            )?;
                        }
                    }
                    let saved_ret = self.current_ret.take();
                    self.current_ret = m.ret.as_ref().map(|t| self.resolve_type(t));
                    let r = self.check_stmts(&m.body.stmts);
                    let ret_check = if r.is_ok() && !is_ctor {
                        self.check_definite_return(
                            "method",
                            m.name.as_deref().unwrap_or("<method>"),
                            m.ret.as_deref(),
                            &m.body.stmts,
                            &m.span,
                        )
                    } else {
                        Ok(())
                    };
                    self.current_ret = saved_ret;
                    self.pop_scope();
                    self.fn_scope_base.pop();
                    self.type_params.pop();
                    self.in_async = was_async;
                    self.loop_depth = was_loop_depth;
                    self.defer_depth = was_defer_depth;
                    self.fn_depth -= 1;
                    r?;
                    ret_check?;
                }
                self.current_class = None;
                self.type_params.pop();
                Ok(())
            }
            Stmt::Interface(i) => {
                for (_, params, ret, _) in &i.methods {
                    for p in params {
                        if let Some(t) = &p.ty {
                            self.check_type_expr(t)?;
                        }
                    }
                    if let Some(r) = ret {
                        self.check_type_expr(r)?;
                    }
                }
                for dm in &i.default_methods {
                    self.type_params.push(dm.type_params.clone());
                    for p in &dm.params {
                        if let Some(t) = &p.ty {
                            self.check_type_expr(t)?;
                        }
                    }
                    if let Some(r) = &dm.ret {
                        self.check_type_expr(r)?;
                    }
                    self.type_params.pop();
                }
                Ok(())
            }
            Stmt::Let {
                name,
                vis,
                ty,
                value,
                span,
                ..
            } => {
                if let Some(t) = ty {
                    self.check_type_expr(t)?;
                }
                if *vis == Vis::Public && self.scope_depth() == 1 {
                    self.check_strict_type_ann(
                        ty.as_deref(),
                        span,
                        &format!("public let '{}'", name),
                    )?;
                }
                let class = match value {
                    Some(Expr::New { class, .. }) if self.classes.contains_key(class) => {
                        Some(class.clone())
                    }
                    Some(Expr::Call { callee, .. }) => match &**callee {
                        Expr::Ident(class, _)
                            if !self.funcs.contains_key(class)
                                && self.classes.contains_key(class) =>
                        {
                            Some(class.clone())
                        }
                        _ => None,
                    },
                    _ => ty.as_ref().and_then(|t| {
                        if self.classes.contains_key(&t.name) {
                            Some(t.name.clone())
                        } else {
                            None
                        }
                    }),
                };
                // P4-LANG: allow self-recursive `let f = fn(...) { ... f(...) ... }`
                // when `f` is not already bound in an outer scope or top-level function.
                let pre_declared_rec_fn = name != "_"
                    && matches!(value, Some(Expr::Fn(_)))
                    && self.lookup(name).is_none()
                    && !self.funcs.contains_key(name);
                if pre_declared_rec_fn {
                    let pre_ty = ty
                        .as_ref()
                        .map(|t| self.resolve_type(t))
                        .or_else(|| value.as_ref().and_then(|v| self.fn_value_type(v)));
                    self.declare(
                        name,
                        span,
                        VarInfo {
                            is_const: false,
                            class: class.clone(),
                            ty: pre_ty,
                            is_import: false,
                            ..Default::default()
                        },
                    )?;
                }
                if let Some(e) = value {
                    self.check_expr(e)?;
                }
                if let (Some(t), Some(v)) = (ty, value) {
                    let want = self.resolve_type(t);
                    let got = self.type_of(v);
                    if !self.assignable(&got, &want) {
                        return Err(self.mismatch(
                            v.span(),
                            format!(
                                "type mismatch in '{}': expected {}, got {}",
                                name,
                                want.name(),
                                got.name()
                            ),
                        ));
                    }
                }
                // F12: a local binding may not shadow an imported binding in
                // the same scope (the import-then-local direction; the local-
                // then-import direction is diagnosed at the import itself).
                if let Some(v) = self.current_scope_get(name) {
                    if v.is_import {
                        return Err(self
                            .err(
                                span,
                                format!("local '{}' shadows an imported binding", name),
                            )
                            .with_help(
                                "use `import \"mod\" as alias;` or rename the local binding",
                            ));
                    }
                }
                let declared_ty = ty
                    .as_ref()
                    .map(|t| self.resolve_type(t))
                    .or_else(|| value.as_ref().and_then(|v| self.fn_value_type(v)));
                if !pre_declared_rec_fn {
                    self.declare(
                        name,
                        span,
                        VarInfo {
                            is_const: false,
                            class,
                            // F5: an unannotated let keeps the value's function
                            // SIGNATURE when it binds a function value, so calls
                            // through the new name are checked; everything else
                            // stays dynamically typed (Any).
                            ty: declared_ty.clone(),
                            is_import: false,
                            uninit: value.is_none()
                                && ty
                                    .as_deref()
                                    .is_some_and(|t| !Self::ret_allows_implicit_null(t)),
                            ..Default::default()
                        },
                    )?;
                }
                if let Some(v) = value {
                    let vt = self.type_of(v);
                    if ty.is_none() {
                        let infer_narrow = match &vt {
                            Ty::Any => false,
                            Ty::Null => matches!(v, Expr::Method { .. }),
                            Ty::Int | Ty::Float | Ty::Bool | Ty::Str | Ty::Coll(_, _) => true,
                            Ty::Class(en) => {
                                matches!(v, Expr::Propagate(..)) || self.enums.contains_key(en)
                            }
                            _ => matches!(v, Expr::Propagate(..)),
                        };
                        if infer_narrow {
                            self.set_narrowed(name, vt);
                        }
                    } else if let Some(ref dt) = declared_ty {
                        if matches!(dt, Ty::Nullable(_) | Ty::Union(_)) && vt != Ty::Any {
                            self.set_narrowed(name, vt);
                        }
                    }
                }
                Ok(())
            }
            Stmt::Const {
                name,
                vis,
                ty,
                value,
                span,
                ..
            } => {
                if let Some(t) = ty {
                    self.check_type_expr(t)?;
                }
                if *vis == Vis::Public && self.scope_depth() == 1 {
                    self.check_strict_type_ann(
                        ty.as_deref(),
                        span,
                        &format!("public const '{}'", name),
                    )?;
                }
                self.check_expr(value)?;
                if let Some(t) = ty {
                    let want = self.resolve_type(t);
                    let got = self.type_of(value);
                    if !self.assignable(&got, &want) {
                        return Err(self.mismatch(
                            value.span(),
                            format!(
                                "type mismatch in '{}': expected {}, got {}",
                                name,
                                want.name(),
                                got.name()
                            ),
                        ));
                    }
                }
                // F12: same-scope import collision, as in Stmt::Let.
                if let Some(v) = self.current_scope_get(name) {
                    if v.is_import {
                        return Err(self
                            .err(
                                span,
                                format!("local '{}' shadows an imported binding", name),
                            )
                            .with_help(
                                "use `import \"mod\" as alias;` or rename the local binding",
                            ));
                    }
                }
                self.declare(
                    name,
                    span,
                    VarInfo {
                        is_const: true,
                        class: None,
                        // F5: propagate a function signature, as in Stmt::Let.
                        ty: ty
                            .as_ref()
                            .map(|t| self.resolve_type(t))
                            .or_else(|| self.fn_value_type(value)),
                        is_import: false,
                        ..Default::default()
                    },
                )?;
                if ty.is_none() {
                    let vt = self.type_of(value);
                    if matches!(
                        vt,
                        Ty::Int | Ty::Float | Ty::Bool | Ty::Str | Ty::Null | Ty::Coll(_, _)
                    ) {
                        self.set_narrowed(name, vt);
                    }
                }
                Ok(())
            }
            Stmt::If {
                cond,
                then,
                elifs,
                els,
                ..
            } => {
                self.check_expr(cond)?;
                let before_uninit = self.snapshot_uninit();
                let mut branch_states: Vec<Vec<bool>> = Vec::new();
                let (true_map, mut false_map) = self.extract_null_guards(cond);
                self.push_narrowed_layer(&true_map);
                let r_then = self.check_block(then);
                self.pop_narrowed_layer();
                r_then?;
                if !self.stmts_always_return(&then.stmts) {
                    branch_states.push(self.snapshot_uninit());
                }
                for (c, b) in elifs {
                    self.restore_uninit(&before_uninit);
                    self.push_narrowed_layer(&false_map);
                    let r_c = self.check_expr(c);
                    let (c_true, c_false) = self.extract_null_guards(c);
                    self.pop_narrowed_layer();
                    r_c?;
                    let mut branch_map = false_map.clone();
                    branch_map.extend(c_true);
                    self.push_narrowed_layer(&branch_map);
                    let r_b = self.check_block(b);
                    self.pop_narrowed_layer();
                    r_b?;
                    if !self.stmts_always_return(&b.stmts) {
                        branch_states.push(self.snapshot_uninit());
                    }
                    false_map.extend(c_false);
                }
                if let Some(b) = els {
                    self.restore_uninit(&before_uninit);
                    self.push_narrowed_layer(&false_map);
                    let r_els = self.check_block(b);
                    self.pop_narrowed_layer();
                    r_els?;
                    if !self.stmts_always_return(&b.stmts) {
                        branch_states.push(self.snapshot_uninit());
                    }
                    self.merge_uninit_branches(&before_uninit, &branch_states);
                } else {
                    self.restore_uninit(&before_uninit);
                    if Self::block_always_diverges(then) && elifs.is_empty() {
                        self.extend_top_narrowed(false_map);
                    }
                }
                Ok(())
            }
            Stmt::TypeAlias(ta) => {
                let mut visiting = vec![ta.name.clone()];
                self.check_type_alias_cycles(&ta.target, &mut visiting, &ta.span)?;
                self.type_params.push(ta.type_params.clone());
                let r = self.check_type_expr(&ta.target);
                self.type_params.pop();
                r
            }
            Stmt::While {
                label,
                cond,
                body,
                span,
            } => {
                self.check_expr(cond)?;
                if let Some(lbl) = label {
                    if self
                        .loop_labels
                        .iter()
                        .any(|l| l.as_deref() == Some(lbl.as_str()))
                    {
                        return Err(self.err(span, format!("duplicate loop label '{}'", lbl)));
                    }
                }
                let before_uninit = self.snapshot_uninit();
                let (true_map, _) = self.extract_null_guards(cond);
                self.loop_depth += 1;
                self.loop_labels.push(label.clone());
                self.push_narrowed_layer(&true_map);
                let r = self.check_block(body);
                if r.is_ok() {
                    self.check_loop_perf_advisory(cond, body, None);
                }
                self.pop_narrowed_layer();
                self.loop_labels.pop();
                self.loop_depth -= 1;
                self.restore_uninit(&before_uninit);
                r
            }
            Stmt::ForIn {
                label,
                var,
                var2,
                iter,
                body,
                span,
            } => {
                self.check_expr(iter)?;
                if let Some(lbl) = label {
                    if self
                        .loop_labels
                        .iter()
                        .any(|l| l.as_deref() == Some(lbl.as_str()))
                    {
                        return Err(self.err(span, format!("duplicate loop label '{}'", lbl)));
                    }
                }
                let it = self.type_of(iter);
                if matches!(it, Ty::Int | Ty::Float | Ty::Bool | Ty::Null | Ty::Fn(_)) {
                    return Err(self.err(
                        iter.span(),
                        format!(
                            "cannot iterate over non-iterable type '{}' in for-in loop",
                            it.name()
                        ),
                    ));
                }
                self.push_scope();
                // VM allocates 2 hidden iterator slots (`__for_items`, `__for_idx`)
                // alongside the loop variable(s) (N-2).
                self.alloc_local_slots(2, s.span())?;
                self.declare(
                    var,
                    s.span(),
                    VarInfo {
                        is_const: false,
                        class: None,
                        ty: None,
                        is_import: false,
                        ..Default::default()
                    },
                )?;
                // `for (k, v) in m` also binds the value.
                if let Some(v2) = var2 {
                    self.declare(
                        v2,
                        s.span(),
                        VarInfo {
                            is_const: false,
                            class: None,
                            ty: None,
                            is_import: false,
                            ..Default::default()
                        },
                    )?;
                }
                let before_uninit = self.snapshot_uninit();
                self.loop_depth += 1;
                self.loop_labels.push(label.clone());
                let r = self.check_stmts(&body.stmts);
                self.loop_labels.pop();
                self.loop_depth -= 1;
                self.pop_scope();
                self.restore_uninit(&before_uninit);
                r
            }
            Stmt::ForC {
                label,
                init,
                cond,
                post,
                body,
                span,
            } => {
                if let Some(lbl) = label {
                    if self
                        .loop_labels
                        .iter()
                        .any(|l| l.as_deref() == Some(lbl.as_str()))
                    {
                        return Err(self.err(span, format!("duplicate loop label '{}'", lbl)));
                    }
                }
                self.push_scope();
                if let Stmt::Let {
                    name,
                    ty,
                    value,
                    span,
                    ..
                } = &**init
                {
                    if let Some(t) = ty {
                        self.check_type_expr(t)?;
                    }
                    if let Some(e) = value {
                        self.check_expr(e)?;
                    }
                    if let (Some(t), Some(v)) = (ty, value) {
                        let want = self.resolve_type(t);
                        let got = self.type_of(v);
                        if !self.assignable(&got, &want) {
                            return Err(self.mismatch(
                                v.span(),
                                format!(
                                    "type mismatch in '{}': expected {}, got {}",
                                    name,
                                    want.name(),
                                    got.name()
                                ),
                            ));
                        }
                    }
                    let tyo = ty.as_ref().map(|t| self.resolve_type(t));
                    self.declare(
                        name,
                        span,
                        VarInfo {
                            is_const: false,
                            class: None,
                            ty: tyo,
                            is_import: false,
                            ..Default::default()
                        },
                    )?;
                }
                self.check_expr(cond)?;
                self.check_expr(post)?;
                let before_uninit = self.snapshot_uninit();
                self.loop_depth += 1;
                self.loop_labels.push(label.clone());
                let r = self.check_stmts(&body.stmts);
                self.loop_labels.pop();
                self.loop_depth -= 1;
                if r.is_ok() {
                    self.check_loop_perf_advisory(cond, body, Some(post));
                }
                self.pop_scope();
                self.restore_uninit(&before_uninit);
                r
            }
            Stmt::Return { value, span } => {
                if self.defer_depth > 0 {
                    return Err(self.err(span, "cannot use 'return' inside a defer statement"));
                }
                if self.fn_depth == 0 {
                    return Err(self.err(span, "return outside a function"));
                }
                if let Some(e) = value {
                    self.check_expr(e)?;
                }
                if let Some(want) = &self.current_ret {
                    if let Some(e) = value {
                        let got = self.type_of(e);
                        if !self.assignable(&got, want) {
                            return Err(self.mismatch(
                                span,
                                format!(
                                    "return type mismatch: expected {}, got {}",
                                    want.name(),
                                    got.name()
                                ),
                            ));
                        }
                    } else {
                        return Err(self.err(
                            span,
                            format!(
                                "function declared to return {} but returns nothing",
                                want.name()
                            ),
                        ));
                    }
                }
                Ok(())
            }
            Stmt::Break { label, span } => {
                if self.defer_depth > 0 {
                    return Err(self.err(span, "cannot use 'break' inside a defer statement"));
                }
                if self.loop_depth == 0 {
                    return Err(self.err(span, "break outside a loop"));
                }
                if let Some(lbl) = label {
                    if !self
                        .loop_labels
                        .iter()
                        .any(|l| l.as_deref() == Some(lbl.as_str()))
                    {
                        return Err(self.err(span, format!("unknown loop label '{}'", lbl)));
                    }
                }
                Ok(())
            }
            Stmt::Continue { label, span } => {
                if self.defer_depth > 0 {
                    return Err(self.err(span, "cannot use 'continue' inside a defer statement"));
                }
                if self.loop_depth == 0 {
                    return Err(self.err(span, "continue outside a loop"));
                }
                if let Some(lbl) = label {
                    if !self
                        .loop_labels
                        .iter()
                        .any(|l| l.as_deref() == Some(lbl.as_str()))
                    {
                        return Err(self.err(span, format!("unknown loop label '{}'", lbl)));
                    }
                }
                Ok(())
            }
            Stmt::Block(b) => self.check_block(b),
            Stmt::Expr(e) => {
                let prev = self.expr_stmt_root.replace(e.span().clone());
                let r = self.check_expr(e);
                self.expr_stmt_root = prev;
                r
            }
            Stmt::Spawn { callable, .. } => {
                // Any expression that evaluates to a function: the runtime
                // reports a clear error when the value is not callable, and a
                // static check would reject `spawn obj.handler` and
                // `spawn some_closure` for no good reason.
                self.check_spawn_shared_mutations(callable);
                self.check_expr(callable)
            }
            Stmt::Try {
                body,
                catch,
                finally,
                ..
            } => {
                self.check_block(body)?;
                let thrown_ty = self.infer_thrown_type(body);
                if let Some(cc) = catch {
                    self.push_scope();
                    self.declare(
                        &cc.name,
                        &cc.span,
                        VarInfo {
                            is_const: false,
                            class: None,
                            ty: None,
                            is_import: false,
                            ..Default::default()
                        },
                    )?;
                    if let Some(tt) = thrown_ty {
                        self.set_narrowed(&cc.name, tt);
                    }
                    let r = self.check_stmts(&cc.body.stmts);
                    self.pop_scope();
                    r?;
                }
                if let Some(fb) = finally {
                    self.check_block(fb)?;
                }
                Ok(())
            }
            Stmt::Throw { value, .. } => self.check_expr(value),
        }
    }

    /// Resolve a parsed `: Type` annotation into a `Ty`. Unknown-but-validated
    /// names fall back to `Any`; `check_type_name` has already rejected truly
    /// unknown names before this is called.
    fn resolve_single_type_depth(&self, t: &TypeExpr, depth: usize) -> Ty {
        if depth <= 16 && t.union.is_empty() {
            if let Some((params, target)) = self.type_aliases.get(&t.name) {
                let expanded = if params.is_empty() || t.args.is_empty() {
                    target.clone()
                } else {
                    Self::subst_type_expr(target, params, &t.args)
                };
                let mut res = self.resolve_type_depth(&expanded, depth + 1);
                if t.nullable && !matches!(res, Ty::Nullable(_)) {
                    res = Ty::Nullable(Box::new(res));
                }
                return res;
            }
        }
        let lower = t.name.to_ascii_lowercase();
        let base = match lower.as_str() {
            "any" => Ty::Any,
            "int" => Ty::Int,
            "float" => Ty::Float,
            "bool" => Ty::Bool,
            "string" => Ty::Str,
            "null" => Ty::Null,
            // FFI boundary types (SH-7, docs/FFI.md): `usize` is ABI-identical
            // to int and checks like one; `ptr` stays opaque — the runtime
            // marshalling, not the checker, rejects a non-handle argument.
            "usize" => Ty::Int,
            "ptr" => Ty::Any,
            "fn" => {
                if t.args.is_empty() {
                    Ty::Fn(None)
                } else {
                    let ret = self.resolve_type_depth(&t.args[0], depth + 1);
                    let params: Vec<Option<Ty>> = t.args[1..]
                        .iter()
                        .map(|p| Some(self.resolve_type_depth(p, depth + 1)))
                        .collect();
                    Ty::Fn(Some(std::sync::Arc::new(ty::FnSig {
                        arity: params.len(),
                        min_arity: params.len(),
                        params,
                        ret: Some(ret),
                    })))
                }
            }
            "tuple" => {
                if t.args.is_empty() {
                    Ty::Coll("tuple".to_string(), None)
                } else {
                    Ty::Tuple(
                        t.args
                            .iter()
                            .map(|a| self.resolve_type_depth(a, depth + 1))
                            .collect(),
                    )
                }
            }
            "list" | "vec" | "stack" | "queue" | "deque" | "linked_list" | "singly_linked_list"
            | "doubly_linked_list" | "map" | "set" | "binary_tree" | "bst" | "heap"
            | "priority_queue" | "graph" | "hash_table" | "trie" | "matrix" | "vector"
            | "bytes" | "ring_buffer" | "bag" | "ref" | "weak_map" | "fixed_array" | "option"
            | "result" | "task" | "channel" | "mutex" | "rwlock" | "atomic_int" | "some"
            | "none" | "ok" | "err" => {
                let elem = t
                    .args
                    .first()
                    .map(|a| Box::new(self.resolve_type_depth(a, depth + 1)));
                Ty::Coll(lower, elem)
            }
            _ => {
                if self.classes.contains_key(&t.name) || self.enums.contains_key(&t.name) {
                    Ty::Class(t.name.clone())
                } else if self.interfaces.contains_key(&t.name) {
                    Ty::Interface(t.name.clone())
                } else {
                    Ty::Any
                }
            }
        };
        if t.nullable {
            Ty::Nullable(Box::new(base))
        } else {
            base
        }
    }

    fn resolve_type(&self, t: &TypeExpr) -> Ty {
        self.resolve_type_depth(t, 0)
    }

    fn resolve_type_depth(&self, t: &TypeExpr, depth: usize) -> Ty {
        let first = self.resolve_single_type_depth(t, depth);
        if t.union.is_empty() {
            first
        } else {
            let mut members = vec![first];
            for u in &t.union {
                members.push(self.resolve_single_type_depth(u, depth));
            }
            Ty::Union(members)
        }
    }

    fn subst_type_expr(te: &TypeExpr, params: &[String], args: &[TypeExpr]) -> TypeExpr {
        if te.args.is_empty() && te.union.is_empty() {
            if let Some(pos) = params.iter().position(|p| p == &te.name) {
                if let Some(a) = args.get(pos) {
                    let mut out = a.clone();
                    if te.nullable {
                        out.nullable = true;
                    }
                    return out;
                }
            }
        }
        TypeExpr {
            name: te.name.clone(),
            args: te
                .args
                .iter()
                .map(|a| Self::subst_type_expr(a, params, args))
                .collect(),
            nullable: te.nullable,
            union: te
                .union
                .iter()
                .map(|u| Self::subst_type_expr(u, params, args))
                .collect(),
            span: te.span.clone(),
        }
    }

    fn check_type_alias_cycles(
        &self,
        t: &TypeExpr,
        visiting: &mut Vec<String>,
        span: &Span,
    ) -> SpidResult<()> {
        if visiting.iter().any(|v| v == &t.name) {
            return Err(self.err(span, format!("cyclic type alias '{}'", t.name)));
        }
        if let Some((_, target)) = self.type_aliases.get(&t.name) {
            visiting.push(t.name.clone());
            self.check_type_alias_cycles(target, visiting, span)?;
            visiting.pop();
        }
        for a in &t.args {
            self.check_type_alias_cycles(a, visiting, span)?;
        }
        for u in &t.union {
            self.check_type_alias_cycles(u, visiting, span)?;
        }
        Ok(())
    }

    /// Best-effort static type of an expression. Returns `Any` whenever the type
    /// cannot be determined (which keeps unannotated code fully dynamic).
    /// Best-effort static class of a receiver expression (F6): `self` maps to
    /// the class whose member is being checked; a binding contributes its
    /// declared class or class annotation; any other expression falls back to
    /// the gradual type computer.
    fn receiver_class(&self, e: &Expr) -> Option<String> {
        match e {
            Expr::Ident(n, _) if n == "self" => self.current_class.clone(),
            Expr::Ident(n, _) => {
                if let Some(Ty::Class(c)) = self.lookup_narrowed(n) {
                    if self.class_info(&c).is_some() {
                        return Some(c);
                    }
                }
                if let Some(v) = self.lookup(n) {
                    v.class
                        .clone()
                        .or_else(|| match &v.ty {
                            Some(Ty::Class(c)) if self.class_info(c).is_some() => Some(c.clone()),
                            _ => None,
                        })
                        .or_else(|| {
                            if v.is_import && self.classes.contains_key(n) {
                                Some(n.clone())
                            } else {
                                None
                            }
                        })
                } else if self.classes.contains_key(n) {
                    Some(n.clone())
                } else {
                    None
                }
            }
            other => match self.type_of(other) {
                Ty::Class(c) if self.class_info(&c).is_some() => Some(c),
                _ => None,
            },
        }
    }

    /// Single-pass helper returning `(receiver_class, static_type)` without
    /// evaluating `self.type_of(e)` twice on chained receivers (`BUG-37`).
    fn receiver_class_and_type(&self, e: &Expr) -> (Option<String>, Ty) {
        if let Expr::Ident(_, _) = e {
            return (self.receiver_class(e), self.type_of(e));
        }
        let ty = self.type_of(e);
        let cls = match &ty {
            Ty::Class(c) if self.class_info(c).is_some() => Some(c.clone()),
            _ => None,
        };
        (cls, ty)
    }

    /// Static type of a function value. Carries the parameter/return
    /// signature so call checking works through let-bound functions, nested
    /// declarations, and lambdas — not only direct calls (F5).
    fn fn_sig_type(&self, f: &FnProto) -> Ty {
        let params = f
            .params
            .iter()
            .map(|p| p.ty.as_ref().map(|t| self.resolve_type(t)))
            .collect();
        Ty::Fn(Some(std::sync::Arc::new(ty::FnSig {
            arity: f.params.len(),
            min_arity: f.min_arity(),
            params,
            ret: f.ret.as_ref().map(|t| self.resolve_type(t)),
        })))
    }

    /// F5 helper: the propagated type of a let-bound function value, or
    /// `None` for anything that is not a (annotated or not) function.
    fn fn_value_type(&self, e: &Expr) -> Option<Ty> {
        match e {
            Expr::Fn(proto) => Some(self.fn_sig_type(proto)),
            Expr::Ident(n, _) => self.lookup(n).and_then(|v| match &v.ty {
                Some(t @ Ty::Fn(_)) => Some(t.clone()),
                _ => None,
            }),
            _ => None,
        }
    }

    /// F5 helper: validate a call against a propagated signature (arity plus
    /// annotated parameter types), with the same wording as the direct-call
    /// path so diagnostics stay consistent.
    fn check_sig_args(
        &self,
        label: &str,
        sig: &ty::FnSig,
        args: &[Expr],
        span: &Span,
    ) -> SpidResult<()> {
        if Self::has_named_args(args) {
            // FnSig carries no parameter names, so a call through a function
            // VALUE cannot resolve named arguments — reject rather than
            // silently mis-bind.
            return Err(self.err(
                span,
                format!(
                    "named arguments on a call through '{}' are not supported yet \
                     (call the declared function directly)",
                    label
                ),
            ));
        }
        if args.len() < sig.min_arity || args.len() > sig.arity {
            let want = if sig.min_arity == sig.arity {
                format!("{} argument(s)", sig.arity)
            } else {
                format!("{} to {} argument(s)", sig.min_arity, sig.arity)
            };
            return Err(self.err(
                span,
                format!("{} expects {}, got {}", label, want, args.len()),
            ));
        }
        for (i, a) in args.iter().enumerate() {
            if let Some(Some(want)) = sig.params.get(i) {
                let got = self.type_of(a);
                if !self.assignable(&got, want) {
                    return Err(self.err(
                        a.span(),
                        format!(
                            "argument {} of '{}' expects {}, got {}",
                            i + 1,
                            label,
                            want.name(),
                            got.name()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The static type of a value-position `if`: the two branches must agree,
    /// and a missing `else` contributes `null`.
    fn branch_type(&self, cond: &Expr, then: &Block, els: Option<&Block>) -> Ty {
        let (true_map, false_map) = self.extract_null_guards(cond);
        let lookup_guard = |entries: &[(SymId, Ty)], name: &str| -> Option<Ty> {
            let id = self.syms.lookup(name)?;
            entries
                .iter()
                .rev()
                .find(|(s, _)| *s == id)
                .map(|(_, t)| t.clone())
        };
        let a = match then.stmts.last() {
            Some(Stmt::Expr(Expr::Ident(n, _))) => {
                lookup_guard(&true_map, n).unwrap_or_else(|| block_value_type(self, then))
            }
            _ => block_value_type(self, then),
        };
        let b = match els {
            Some(b_blk) => match b_blk.stmts.last() {
                Some(Stmt::Expr(Expr::Ident(n, _))) => {
                    lookup_guard(&false_map, n).unwrap_or_else(|| block_value_type(self, b_blk))
                }
                _ => block_value_type(self, b_blk),
            },
            None => Ty::Null,
        };
        common_type(a, b)
    }

    fn binary_result_type(op: BinOp, a: &Ty, b: &Ty) -> Ty {
        match op {
            BinOp::Add => {
                if *a == Ty::Str && *b == Ty::Str {
                    return Ty::Str;
                }
                if let (Ty::Coll(n1, _), Ty::Coll(n2, _)) = (a, b) {
                    if n1 == "list" && n2 == "list" {
                        return Ty::Coll("list".to_string(), None);
                    }
                }
                if *a == Ty::Int && *b == Ty::Int {
                    return Ty::Int;
                }
                if matches!(a, Ty::Float) || matches!(b, Ty::Float) {
                    return Ty::Float;
                }
                Ty::Any
            }
            BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                if *a == Ty::Int && *b == Ty::Int {
                    Ty::Int
                } else if *a == Ty::Float || *b == Ty::Float {
                    Ty::Float
                } else {
                    Ty::Any
                }
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => Ty::Bool,
        }
    }

    /// SEC-D1: check a binary expression in a single bottom-up O(n) pass using
    /// an explicit left-spine stack so checking `a + b + c + ...` neither
    /// re-traverses `type_of(l)` (which was O(n^2)) nor consumes O(n) call-stack
    /// frames.
    fn check_binary_expr(&mut self, op: BinOp, l: &Expr, r: &Expr, span: &Span) -> SpidResult<Ty> {
        let mut spine: Vec<(BinOp, &Expr, &Span)> = vec![(op, r, span)];
        let mut cur = l;
        while let Expr::Binary {
            op: lop,
            l: ll,
            r: lr,
            span: lspan,
        } = cur
        {
            spine.push((*lop, lr, lspan));
            cur = ll;
        }
        self.check_expr(cur)?;
        let mut lt = self.type_of(cur);
        while let Some((bop, rhs, bspan)) = spine.pop() {
            let rt = match rhs {
                Expr::Binary {
                    op: rop,
                    l: rl,
                    r: rr,
                    span: rspan,
                } => self.check_binary_expr(*rop, rl, rr, rspan)?,
                other => {
                    self.check_expr(other)?;
                    self.type_of(other)
                }
            };
            self.check_binop_types(bop, &lt, &rt, bspan)?;
            // LB-09: concatenating a Result or Option with a string silently formats
            // `"ok(...)"` / `"some(...)"` at runtime (e.g. `cwd() + "/foo"`).
            if matches!(bop, BinOp::Add) {
                let is_res_or_opt = |t: &Ty| match t {
                    Ty::Coll(k, _) if k == "result" => Some("result"),
                    Ty::Coll(k, _) if k == "option" => Some("option"),
                    _ => None,
                };
                let warn_kind = if matches!(lt, Ty::Str) {
                    is_res_or_opt(&rt)
                } else if matches!(rt, Ty::Str) {
                    is_res_or_opt(&lt)
                } else {
                    None
                };
                if let Some(kind) = warn_kind {
                    let (art, lit) = if kind == "result" {
                        ("a", "'ok(...)'/'err(...)'")
                    } else {
                        ("an", "'some(...)'/'none'")
                    };
                    self.warnings.push(Diagnostic::warning(
                        Lint::ResultInString,
                        bspan.clone(),
                        format!(
                            "concatenating {} {} with a string produces {} literally; call .unwrap() or .unwrap_or(...) first",
                            art, kind, lit
                        ),
                    ));
                }
            }
            lt = Self::binary_result_type(bop, &lt, &rt);
        }
        Ok(lt)
    }

    fn type_of_binary(&self, op: BinOp, l: &Expr, r: &Expr) -> Ty {
        if matches!(
            op,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        ) {
            return Ty::Bool;
        }
        let mut spine: Vec<(BinOp, &Expr)> = vec![(op, r)];
        let mut cur = l;
        while let Expr::Binary {
            op: lop,
            l: ll,
            r: lr,
            ..
        } = cur
        {
            spine.push((*lop, lr));
            cur = ll;
        }
        let mut lt = self.type_of(cur);
        while let Some((bop, rhs)) = spine.pop() {
            let rt = match rhs {
                Expr::Binary {
                    op: rop,
                    l: rl,
                    r: rr,
                    ..
                } => self.type_of_binary(*rop, rl, rr),
                other => self.type_of(other),
            };
            lt = Self::binary_result_type(bop, &lt, &rt);
        }
        lt
    }

    fn type_of(&self, e: &Expr) -> Ty {
        match e {
            // A named argument is only legal inside a call's argument list,
            // where the caller checks it against the signature; it has no
            // standalone type.
            Expr::NamedArg { .. } => Ty::Any,
            Expr::Int(_, _) => Ty::Int,
            Expr::Float(_, _) => Ty::Float,
            Expr::Str(_, _) => Ty::Str,
            Expr::Bool(_, _) => Ty::Bool,
            Expr::Null(_) => Ty::Null,
            Expr::If {
                cond, then, els, ..
            } => self.branch_type(cond, then, els.as_deref()),
            Expr::Match { arms, .. } => arms
                .iter()
                .map(|a| block_value_type(self, &a.body))
                .fold(Ty::Null, common_type),
            Expr::Try { expr, fallback, .. } => {
                let et = self.type_of(expr);
                let ft = self.type_of(fallback);
                if et == ft {
                    et
                } else {
                    Ty::Any
                }
            }
            Expr::OptField { object, name, .. } => {
                let obj_ty = self.type_of(object);
                let non_null_obj = Self::non_null_ty(&obj_ty);
                let is_nullable = matches!(obj_ty, Ty::Nullable(_) | Ty::Null)
                    || matches!(&obj_ty, Ty::Union(m) if m.contains(&Ty::Null));
                if let Ty::Class(ref c) = non_null_obj {
                    if let Some(ci) = self.classes.get(c) {
                        if let Some((_, Some(ft))) = ci.fields.get(name) {
                            let fty = self.resolve_type(ft);
                            return if is_nullable {
                                Ty::Nullable(Box::new(fty))
                            } else {
                                fty
                            };
                        }
                    }
                }
                if let Ty::Coll(_, Some(elem)) = non_null_obj {
                    return *elem;
                }
                Ty::Any
            }
            Expr::Propagate(inner, _) => {
                let t = self.type_of(inner);
                match t {
                    Ty::Nullable(b) => Self::non_null_ty(&b),
                    Ty::Coll(ref k, Some(ref elem))
                        if matches!(k.as_str(), "option" | "result" | "some" | "ok") =>
                    {
                        Self::non_null_ty(elem)
                    }
                    Ty::Union(_) => Self::non_null_ty(&t),
                    _ => Ty::Any,
                }
            }
            Expr::Coalesce { l, r, .. } => {
                let lt = self.type_of(l);
                let rt = self.type_of(r);
                let non_null_l = Self::non_null_ty(&lt);
                if non_null_l != Ty::Any && non_null_l != Ty::Null {
                    common_type(non_null_l, rt)
                } else {
                    common_type(lt, rt)
                }
            }
            Expr::Ident(name, _) => {
                if name == "self" {
                    self.current_class.clone().map(Ty::Class).unwrap_or(Ty::Any)
                } else if let Some(nt) = self.lookup_narrowed(name) {
                    nt
                } else {
                    self.lookup(name)
                        .and_then(|v| v.ty.clone())
                        .unwrap_or(Ty::Any)
                }
            }
            Expr::List(items, _) => {
                let mut elem: Option<Ty> = None;
                for it in items {
                    let t = self.type_of(it);
                    match (&elem, &t) {
                        (None, _) => elem = Some(t),
                        (Some(a), b) if a == b => {}
                        _ => {
                            elem = Some(Ty::Any);
                            break;
                        }
                    }
                }
                Ty::Coll("list".to_string(), elem.map(Box::new))
            }
            Expr::Fn(f) => self.fn_sig_type(f),
            Expr::Unary { op, expr, .. } => match op {
                UnOp::Neg => {
                    let t = self.type_of(expr);
                    if t == Ty::Int || t == Ty::Float {
                        t
                    } else {
                        Ty::Any
                    }
                }
                UnOp::Not => Ty::Bool,
            },
            Expr::Binary { op, l, r, .. } => self.type_of_binary(*op, l, r),
            Expr::Logical { .. } => Ty::Bool,
            Expr::Super { .. } | Expr::SuperCall { .. } => Ty::Any,
            Expr::Call {
                callee,
                type_args,
                args,
                ..
            } => {
                if let Expr::Ident(name, _) = &**callee {
                    if let Some(fi) = self.funcs.get(name) {
                        if !type_args.is_empty() && type_args.len() == fi.type_params.len() {
                            let subst: FxHashMap<String, Ty> = fi
                                .type_params
                                .iter()
                                .zip(type_args.iter())
                                .map(|(p, ta)| (p.clone(), self.resolve_type(ta)))
                                .collect();
                            return fi
                                .ret
                                .as_ref()
                                .map(|t| self.resolve_type_with_subst(t, &subst))
                                .unwrap_or(Ty::Any);
                        }
                        return fi
                            .ret
                            .as_ref()
                            .map(|t| self.resolve_type(t))
                            .unwrap_or(Ty::Any);
                    }
                    if name == "tuple" {
                        return Ty::Tuple(args.iter().map(|a| self.type_of(a)).collect());
                    }
                    if BUILTIN_CONSTRUCTORS.contains(&name.as_str()) {
                        if name == "bytes" {
                            return Ty::Coll("bytes".to_string(), None);
                        }
                        let mut elem: Option<Ty> = None;
                        for a in args {
                            let t = self.type_of(a);
                            match (&elem, &t) {
                                (None, _) => elem = Some(t),
                                (Some(x), y) if x == y => {}
                                _ => {
                                    elem = Some(Ty::Any);
                                    break;
                                }
                            }
                        }
                        return Ty::Coll(coll_kind(name).to_string(), elem.map(Box::new));
                    }
                    if let Some(rt) = builtin_return_type(name) {
                        return rt;
                    }
                    // LB-40: calling a known class directly (`B()`) returns `Ty::Class("B")`,
                    // matching `new B()`.
                    if self.classes.contains_key(name) {
                        return Ty::Class(name.clone());
                    }
                    // F5: a signature-carrying function value bound to a name.
                    if let Ty::Fn(Some(sig)) = self
                        .lookup(name)
                        .and_then(|v| v.ty.clone())
                        .unwrap_or(Ty::Any)
                    {
                        return sig.ret.clone().unwrap_or(Ty::Any);
                    }
                } else if let Ty::Fn(Some(sig)) = self.type_of(callee) {
                    return sig.ret.clone().unwrap_or(Ty::Any);
                }
                Ty::Any
            }
            Expr::Method { object, name, .. } => {
                // BUG-37: walk fluent method chains (`a().b().c()...`) iteratively
                // from the root receiver outward in O(n) time and O(1) recursion
                // depth, calling `type_of` on the root receiver ONCE instead of
                // triggering O(2^n) double recursion (`receiver_class` + `type_of`).
                let mut chain: Vec<&str> = vec![name.as_str()];
                let mut root = object.as_ref();
                while let Expr::Method {
                    object: inner,
                    name: mname,
                    ..
                } = root
                {
                    chain.push(mname.as_str());
                    root = inner.as_ref();
                }
                let (mut cur_cls, mut cur_ty) = self.receiver_class_and_type(root);
                while let Some(mname) = chain.pop() {
                    if let Some(c) = cur_cls {
                        if let Some(mi) = self.method_sig(&c, mname) {
                            cur_ty = mi
                                .ret
                                .as_ref()
                                .map(|t| self.resolve_type(t))
                                .unwrap_or(Ty::Any);
                        } else if mname == "class_name" {
                            cur_ty = Ty::Str;
                        } else {
                            cur_ty = Ty::Any;
                        }
                    } else if matches!(
                        cur_ty,
                        Ty::Coll(ref kind, _) if matches!(kind.as_str(), "list" | "vector")
                    ) && matches!(mname, "sort" | "sort_by" | "reverse")
                    {
                        cur_ty = Ty::Null;
                    } else if matches!(mname, "len" | "byte_len") {
                        cur_ty = Ty::Int;
                    } else if matches!(mname, "is_empty" | "has" | "contains") {
                        cur_ty = Ty::Bool;
                    } else {
                        cur_ty = Ty::Any;
                    }
                    cur_cls = match &cur_ty {
                        Ty::Class(c) if self.class_info(c).is_some() => Some(c.clone()),
                        _ => None,
                    };
                }
                cur_ty
            }
            Expr::Index { object, .. } => match self.type_of(object) {
                Ty::Coll(ref kind, _) if kind == "bytes" => Ty::Int,
                Ty::Coll(_, Some(e)) => *e,
                _ => Ty::Any,
            },
            Expr::Field { object, name, .. } => {
                let mut fields: Vec<&str> = vec![name.as_str()];
                let mut cur = object.as_ref();
                while let Expr::Field {
                    object: inner,
                    name: fname,
                    ..
                } = cur
                {
                    fields.push(fname.as_str());
                    cur = inner.as_ref();
                }
                let mut ty = self.type_of(cur);
                while let Some(fname) = fields.pop() {
                    if let Ty::Class(c) = ty {
                        let mut cur_cls = Some(c);
                        let mut seen_cls = HashSet::new();
                        let mut found = None;
                        while let Some(cn) = cur_cls {
                            if !seen_cls.insert(cn.clone()) {
                                break;
                            }
                            if let Some(ci) = self.class_info(&cn) {
                                if let Some((_, Some(ft))) = ci.fields.get(fname) {
                                    found = Some(self.resolve_type(ft));
                                    break;
                                }
                                cur_cls = ci.parent.clone();
                            } else {
                                break;
                            }
                        }
                        if let Some(ft) = found {
                            ty = ft;
                            continue;
                        }
                    }
                    return Ty::Any;
                }
                ty
            }
            Expr::New { class, .. } => {
                if self.classes.contains_key(class) {
                    Ty::Class(class.clone())
                } else {
                    Ty::Any
                }
            }
            Expr::Assign { value, .. } => self.type_of(value),
            Expr::Await(inner, _) => self.type_of(inner),
            Expr::Spawn { .. } => Ty::Any,
        }
    }

    /// Best-effort return type of a callback passed to `mutex.with(cb)` (R9-3).
    /// Returns `Ty::Any` when the return type is unknown or ambiguous so dynamic
    /// callbacks never trigger false-positive warnings.
    fn infer_callback_ret_ty(&self, cb: &Expr) -> Ty {
        match cb {
            Expr::Fn(proto) => {
                if let Some(rt) = &proto.ret {
                    return self.resolve_type(rt);
                }
                let mut rets = Vec::new();
                self.collect_return_tys(&proto.body, &mut rets);
                if rets.is_empty() {
                    // A callback with no `return` statement implicitly returns `null`.
                    return Ty::Null;
                }
                let first = rets[0].clone();
                if matches!(first, Ty::Any) {
                    return Ty::Any;
                }
                if rets.iter().all(|t| t == &first) {
                    first
                } else {
                    Ty::Any
                }
            }
            Expr::Ident(fn_name, _) => {
                if let Some(fi) = self.funcs.get(fn_name) {
                    if let Some(rt) = &fi.ret {
                        return self.resolve_type(rt);
                    }
                }
                if let Some(v) = self.lookup(fn_name) {
                    if let Some(Ty::Fn(Some(sig))) = &v.ty {
                        if let Some(ret) = &sig.ret {
                            return ret.clone();
                        }
                    }
                }
                Ty::Any
            }
            _ => Ty::Any,
        }
    }

    fn collect_return_tys(&self, block: &Block, out: &mut Vec<Ty>) {
        for stmt in &block.stmts {
            match stmt {
                Stmt::Return { value, .. } => {
                    let ty = value.as_ref().map(|e| self.type_of(e)).unwrap_or(Ty::Null);
                    out.push(ty);
                }
                Stmt::If {
                    then, elifs, els, ..
                } => {
                    self.collect_return_tys(then, out);
                    for (_, b) in elifs {
                        self.collect_return_tys(b, out);
                    }
                    if let Some(b) = els {
                        self.collect_return_tys(b, out);
                    }
                }
                Stmt::While { body, .. } | Stmt::ForIn { body, .. } => {
                    self.collect_return_tys(body, out);
                }
                Stmt::Block(b) => self.collect_return_tys(b, out),
                Stmt::Try {
                    body,
                    catch,
                    finally,
                    ..
                } => {
                    self.collect_return_tys(body, out);
                    if let Some(c) = catch {
                        self.collect_return_tys(&c.body, out);
                    }
                    if let Some(f) = finally {
                        self.collect_return_tys(f, out);
                    }
                }
                _ => {}
            }
        }
    }

    /// Gradual assignability: is a value of static type `from` acceptable where
    /// `to` is expected? `Any` is the top type (accepts/is accepted by
    /// anything); `Int` widens to `Float`; classes accept subclasses and the
    /// interfaces they implement.
    fn assignable(&self, from: &Ty, to: &Ty) -> bool {
        if let Ty::Any = to {
            return true;
        }
        if let Ty::Any = from {
            return true;
        }
        if let Ty::Union(members) = from {
            return members.iter().all(|m| self.assignable(m, to));
        }
        if let Ty::Union(members) = to {
            return members.iter().any(|m| self.assignable(from, m));
        }
        if let Ty::Nullable(inner) = from {
            return self.assignable(&Ty::Null, to) && self.assignable(inner, to);
        }
        if let Ty::Nullable(inner) = to {
            return matches!(from, Ty::Null) || self.assignable(from, inner);
        }
        match (from, to) {
            (Ty::Int, Ty::Int)
            | (Ty::Float, Ty::Float)
            | (Ty::Bool, Ty::Bool)
            | (Ty::Str, Ty::Str)
            | (Ty::Null, Ty::Null) => true,
            (Ty::Int, Ty::Float) => true, // numeric widening
            (Ty::Null, Ty::Class(_))
            | (Ty::Null, Ty::Interface(_))
            | (Ty::Null, Ty::Coll(_, _))
            | (Ty::Null, Ty::Tuple(_)) => true,
            (Ty::Tuple(a), Ty::Tuple(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| self.assignable(x, y))
            }
            (Ty::Tuple(elems), Ty::Coll(c, Some(e))) if c == "tuple" => {
                elems.iter().all(|x| self.assignable(x, e))
            }
            (Ty::Tuple(_), Ty::Coll(c, None)) | (Ty::Coll(c, None), Ty::Tuple(_))
                if c == "tuple" =>
            {
                true
            }
            (Ty::Class(c), Ty::Class(p)) => c == p || self.is_subclass(c, p),
            (Ty::Class(c), Ty::Interface(i)) => self.implements(c, i),
            // An enum variant may be inspected as a read-only map, but a plain
            // map must NEVER be assignable to a nominal enum type (`S1`).
            (Ty::Class(c), Ty::Coll(m, _)) if m == "map" && self.enums.contains_key(c) => true,
            (Ty::Coll(a, ea), Ty::Coll(b, eb)) => {
                if a != b {
                    return false;
                }
                if a == "result" {
                    // `result<int>` cannot name the error side, so the element
                    // types are not comparable.
                    return true;
                }
                match (ea, eb) {
                    // An unknown element type (an empty literal, `none()`,
                    // `map()`) is compatible with anything.
                    (Some(x), Some(y)) => self.assignable(x, y) || self.assignable(y, x),
                    _ => true,
                }
            }
            // A10: function types are compared by signature, not treated as
            // interchangeable. `Ty::Fn(None)` is an unannotated function (fully
            // dynamic under gradual typing) and stays permissive; when both
            // sides carry a signature, arity must match, annotated parameters
            // must agree, and the return type must be assignable.
            (Ty::Fn(a), Ty::Fn(b)) => match (a.as_deref(), b.as_deref()) {
                (Some(from), Some(to)) => self.fn_sig_assignable(from, to),
                _ => true,
            },
            _ => false,
        }
    }

    /// Is a function with signature `from` usable where `to` is expected?
    /// Parameters are compared invariantly (a caller may pass either type), and
    /// only where both sides are annotated; the return type follows ordinary
    /// assignability (widening allowed).
    fn fn_sig_assignable(&self, from: &ty::FnSig, to: &ty::FnSig) -> bool {
        if from.arity != to.arity {
            return false;
        }
        for (a, b) in from.params.iter().zip(to.params.iter()) {
            if let (Some(x), Some(y)) = (a, b) {
                if !self.assignable(x, y) && !self.assignable(y, x) {
                    return false;
                }
            }
        }
        match (&from.ret, &to.ret) {
            (Some(x), Some(y)) => self.assignable(x, y),
            _ => true,
        }
    }

    fn is_subclass(&self, child: &str, ancestor: &str) -> bool {
        let mut cur = Some(child.to_string());
        let mut seen = HashSet::new();
        while let Some(c) = cur {
            if c == ancestor {
                return true;
            }
            if !seen.insert(c.clone()) {
                return false;
            }
            cur = self.class_info(&c).and_then(|ci| ci.parent.clone());
        }
        false
    }

    fn implements(&self, class: &str, iface: &str) -> bool {
        let mut cur = Some(class.to_string());
        let mut seen = HashSet::new();
        while let Some(c) = cur {
            if !seen.insert(c.clone()) {
                return false;
            }
            if let Some(ci) = self.class_info(&c) {
                if ci.interfaces.iter().any(|i| i == iface) {
                    return true;
                }
                cur = ci.parent.clone();
            } else {
                return false;
            }
        }
        false
    }

    fn check_type_expr(&mut self, t: &TypeExpr) -> SpidResult<()> {
        self.check_type_name(&t.name, &t.span)?;
        self.mark_used(&t.name);
        for arg in &t.args {
            self.check_type_expr(arg)?;
        }
        for u in &t.union {
            self.check_type_name(&u.name, &u.span)?;
            self.mark_used(&u.name);
            for arg in &u.args {
                self.check_type_expr(arg)?;
            }
        }
        Ok(())
    }

    fn resolve_type_with_subst(&self, t: &TypeExpr, subst: &FxHashMap<String, Ty>) -> Ty {
        self.resolve_type_with_subst_depth(t, subst, 0)
    }

    fn resolve_type_with_subst_depth(
        &self,
        t: &TypeExpr,
        subst: &FxHashMap<String, Ty>,
        depth: usize,
    ) -> Ty {
        if t.union.is_empty() && t.args.is_empty() {
            if let Some(bound_ty) = subst.get(&t.name) {
                return if t.nullable {
                    Ty::Nullable(Box::new(bound_ty.clone()))
                } else {
                    bound_ty.clone()
                };
            }
        }
        if depth <= 16 && t.union.is_empty() {
            if let Some((params, target)) = self.type_aliases.get(&t.name) {
                let expanded = if params.is_empty() || t.args.is_empty() {
                    target.clone()
                } else {
                    Self::subst_type_expr(target, params, &t.args)
                };
                let mut res = self.resolve_type_with_subst_depth(&expanded, subst, depth + 1);
                if t.nullable && !matches!(res, Ty::Nullable(_)) {
                    res = Ty::Nullable(Box::new(res));
                }
                return res;
            }
        }
        if !t.args.is_empty() {
            let lower = t.name.to_ascii_lowercase();
            let base = if lower == "fn" {
                let ret = self.resolve_type_with_subst_depth(&t.args[0], subst, depth + 1);
                let params: Vec<Option<Ty>> = t.args[1..]
                    .iter()
                    .map(|p| Some(self.resolve_type_with_subst_depth(p, subst, depth + 1)))
                    .collect();
                Ty::Fn(Some(std::sync::Arc::new(ty::FnSig {
                    arity: params.len(),
                    min_arity: params.len(),
                    params,
                    ret: Some(ret),
                })))
            } else if lower == "tuple" {
                Ty::Tuple(
                    t.args
                        .iter()
                        .map(|a| self.resolve_type_with_subst_depth(a, subst, depth + 1))
                        .collect(),
                )
            } else {
                let elem =
                    Box::new(self.resolve_type_with_subst_depth(&t.args[0], subst, depth + 1));
                Ty::Coll(lower, Some(elem))
            };
            return if t.nullable {
                Ty::Nullable(Box::new(base))
            } else {
                base
            };
        }
        self.resolve_type(t)
    }

    fn check_type_bound(&self, tp: &str, bound: &str, span: &Span) -> SpidResult<()> {
        if matches!(bound, "Numeric" | "Comparable" | "Printable")
            || self.interfaces.contains_key(bound)
            || self.classes.contains_key(bound)
        {
            return Ok(());
        }
        let mut d = self.err(
            span,
            format!(
                "unknown generic constraint '{}' on type parameter '{}'",
                bound, tp
            ),
        );
        let builtins = ["Numeric", "Comparable", "Printable"];
        let cands = builtins
            .iter()
            .copied()
            .chain(self.interfaces.keys().map(String::as_str))
            .chain(self.classes.keys().map(String::as_str));
        if let Some(s) = crate::diagnostics::suggest_best(bound, cands) {
            d = d.with_help(format!("did you mean constraint '{}'?", s));
        }
        Err(d)
    }

    fn satisfies_type_bound(&self, ty: &Ty, bound: &str) -> bool {
        match bound {
            "Numeric" => matches!(ty, Ty::Int | Ty::Float | Ty::Any),
            "Comparable" => matches!(ty, Ty::Int | Ty::Float | Ty::Str | Ty::Bool | Ty::Any),
            "Printable" => true,
            _ => match ty {
                Ty::Any => true,
                Ty::Class(cls) => self.implements(cls, bound) || self.is_subclass(cls, bound),
                Ty::Interface(iface) => iface == bound,
                _ => false,
            },
        }
    }

    fn unify_generic_param(
        &self,
        name: &str,
        tparams: &[String],
        pt: &TypeExpr,
        got: &Ty,
        subst: &mut FxHashMap<String, Ty>,
        arg_span: &Span,
    ) -> SpidResult<()> {
        if pt.union.is_empty() && pt.args.is_empty() && tparams.iter().any(|p| p == &pt.name) {
            if matches!(got, Ty::Any) || (pt.nullable && matches!(got, Ty::Null)) {
                return Ok(());
            }
            let eff_got = if pt.nullable {
                if let Ty::Nullable(inner) = got {
                    inner.as_ref()
                } else {
                    got
                }
            } else {
                got
            };
            if let Some(prev) = subst.get(&pt.name).cloned() {
                if self.assignable(eff_got, &prev) {
                    return Ok(());
                } else if self.assignable(&prev, eff_got) {
                    subst.insert(pt.name.clone(), eff_got.clone());
                    return Ok(());
                } else {
                    return Err(self.mismatch(
                        arg_span,
                        format!(
                            "conflicting inferred types for generic parameter '{}' of '{}': {} vs {}",
                            pt.name,
                            name,
                            prev.name(),
                            eff_got.name()
                        ),
                    ));
                }
            } else {
                subst.insert(pt.name.clone(), eff_got.clone());
                return Ok(());
            }
        }
        if !pt.args.is_empty() {
            if let Ty::Coll(kind, Some(elem)) = got {
                if pt.name.eq_ignore_ascii_case(kind) {
                    return self.unify_generic_param(
                        name,
                        tparams,
                        &pt.args[0],
                        elem,
                        subst,
                        arg_span,
                    );
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn infer_generic_subst(
        &self,
        name: &str,
        tparams: &[String],
        tbounds: &[Option<String>],
        param_tys: &[Option<Box<TypeExpr>>],
        param_names: &[String],
        args: &[Expr],
        call_span: &Span,
    ) -> SpidResult<FxHashMap<String, Ty>> {
        if tparams.is_empty() {
            return Ok(FxHashMap::default());
        }
        let mut subst = FxHashMap::default();
        for (i, a) in args.iter().enumerate() {
            let (p_idx, val_expr) = match a {
                Expr::NamedArg { name: n, value, .. } => {
                    let Some(pi) = param_names.iter().position(|pn| pn == n) else {
                        continue;
                    };
                    (pi, value.as_ref())
                }
                _ => (i, a),
            };
            if let Some(Some(pt)) = param_tys.get(p_idx) {
                let got = self.type_of(val_expr);
                self.unify_generic_param(name, tparams, pt, &got, &mut subst, val_expr.span())?;
            }
        }
        for (i, tp) in tparams.iter().enumerate() {
            if let (Some(Some(bound)), Some(inferred)) = (tbounds.get(i), subst.get(tp)) {
                if !self.satisfies_type_bound(inferred, bound) {
                    return Err(self.err(
                        call_span,
                        format!(
                            "type argument {} ('{}') for '{}' does not satisfy constraint '{}'",
                            inferred.name(),
                            tp,
                            name,
                            bound
                        ),
                    ));
                }
            }
        }
        Ok(subst)
    }

    fn check_generic_instantiation(
        &mut self,
        kind: &str,
        name: &str,
        tparams: &[String],
        tbounds: &[Option<String>],
        type_args: &[TypeExpr],
        span: &Span,
    ) -> SpidResult<FxHashMap<String, Ty>> {
        for ta in type_args {
            self.check_type_expr(ta)?;
        }
        if type_args.is_empty() {
            return Ok(FxHashMap::default());
        }
        if tparams.len() != type_args.len() {
            return Err(self.err(
                span,
                format!(
                    "{} '{}' expects {} type argument(s), got {}",
                    kind,
                    name,
                    tparams.len(),
                    type_args.len()
                ),
            ));
        }
        let mut subst = FxHashMap::default();
        for (i, (tp, ta)) in tparams.iter().zip(type_args.iter()).enumerate() {
            let resolved = self.resolve_type(ta);
            if let Some(Some(bound)) = tbounds.get(i) {
                if !self.satisfies_type_bound(&resolved, bound) {
                    return Err(self.err(
                        &ta.span,
                        format!(
                            "type argument {} ('{}') for '{}' does not satisfy constraint '{}'",
                            resolved.name(),
                            tp,
                            name,
                            bound
                        ),
                    ));
                }
            }
            subst.insert(tp.clone(), resolved);
        }
        Ok(subst)
    }

    fn check_type_name(&self, name: &str, span: &Span) -> SpidResult<()> {
        const TYPES: &[&str] = &[
            "int",
            "float",
            "bool",
            "string",
            "ptr",
            "usize",
            "null",
            "fn",
            "list",
            "vec",
            "stack",
            "queue",
            "deque",
            "linked_list",
            "singly_linked_list",
            "doubly_linked_list",
            "map",
            "set",
            "tuple",
            "binary_tree",
            "bst",
            "heap",
            "priority_queue",
            "graph",
            "hash_table",
            "trie",
            "matrix",
            "vector",
            "bytes",
            "ring_buffer",
            "bag",
            "ref",
            "weak_map",
            "fixed_array",
            "option",
            "result",
            "task",
            "channel",
            "mutex",
            "rwlock",
            "atomic_int",
            "any",
        ];
        if TYPES.iter().any(|t| t.eq_ignore_ascii_case(name))
            || self.classes.contains_key(name)
            || self.interfaces.contains_key(name)
            || self.enums.contains_key(name)
            || self.type_aliases.contains_key(name)
            // An erased generic parameter is in scope for its own declaration.
            || self.type_params.iter().any(|level| level.iter().any(|p| p == name))
        {
            Ok(())
        } else {
            let mut diag = self.err(span, format!("unknown type '{}'", name));
            let mapped: Option<(&str, &str)> = match name {
                "void" => Some((
                    "omit '-> void' for functions that return nothing, or use 'null'",
                    "null",
                )),
                "boolean" => Some(("Spid3r's boolean type is 'bool'", "bool")),
                "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" | "isize" | "usize"
                | "integer" | "long" | "short" => Some(("Spid3r's integer type is 'int'", "int")),
                "f32" | "f64" | "double" | "number" => {
                    Some(("Spid3r's floating-point type is 'float'", "float"))
                }
                "str" | "String" | "char" => Some(("Spid3r's string type is 'string'", "string")),
                _ => None,
            };
            if let Some((help_msg, replacement)) = mapped {
                diag = diag.with_help(help_msg).with_fix(
                    format!("Replace '{}' with '{}'", name, replacement),
                    span.clone(),
                    replacement,
                );
            } else {
                let cands = TYPES
                    .iter()
                    .copied()
                    .chain(self.classes.keys().map(String::as_str))
                    .chain(self.interfaces.keys().map(String::as_str))
                    .chain(self.enums.keys().map(String::as_str));
                if let Some(suggestion) = crate::diagnostics::suggest_best(name, cands) {
                    diag = diag
                        .with_help(format!("did you mean type '{}'?", suggestion))
                        .with_fix(
                            format!("Replace type '{}' with '{}'", name, suggestion),
                            span.clone(),
                            suggestion,
                        );
                }
            }
            Err(diag)
        }
    }

    fn check_expr(&mut self, e: &Expr) -> SpidResult<()> {
        match e {
            // Named arguments are validated where the call is checked (the
            // callee's signature is known there); a stray one outside a call
            // is a compile error.
            Expr::NamedArg { span, .. } => Err(self.err(
                span,
                "a named argument (name: value) is only valid inside a call",
            )),
            Expr::If {
                cond,
                then,
                els,
                span,
            } => {
                self.check_expr(cond)?;
                for b in std::iter::once(then).chain(els.iter()) {
                    if !block_has_value(b) {
                        return Err(self.err(
                            span,
                            "an if-expression branch must end with an expression (or with \
                             return/throw)",
                        ));
                    }
                }
                let (true_map, false_map) = self.extract_null_guards(cond);
                self.push_narrowed_layer(&true_map);
                let r_then = self.check_block(then);
                self.pop_narrowed_layer();
                r_then?;
                if let Some(b) = els {
                    self.push_narrowed_layer(&false_map);
                    let r_els = self.check_block(b);
                    self.pop_narrowed_layer();
                    r_els?;
                }
                Ok(())
            }
            Expr::OptField { object, .. } => {
                self.check_expr(object)?;
                if let Expr::Ident(name, _) = &**object {
                    let base = self.declared_or_narrowed_ty(name);
                    let nn = Self::non_null_ty(&base);
                    if nn != Ty::Any && nn != base {
                        // Receiver is non-null along the taken field evaluation path.
                    }
                }
                Ok(())
            }
            Expr::Propagate(inner, _) => {
                self.check_expr(inner)?;
                if let Expr::Ident(name, _) = &**inner {
                    let base = self.declared_or_narrowed_ty(name);
                    let nn = Self::non_null_ty(&base);
                    if nn != Ty::Any {
                        self.set_narrowed(name, nn);
                    }
                }
                Ok(())
            }
            Expr::Try {
                expr,
                catch_var,
                fallback,
                span,
            } => {
                self.check_expr(expr)?;
                self.push_scope();
                if let Some(cv) = catch_var {
                    self.declare(
                        cv,
                        span,
                        VarInfo {
                            is_const: false,
                            class: None,
                            ty: None,
                            is_import: false,
                            ..Default::default()
                        },
                    )?;
                }
                let r = self.check_expr(fallback);
                self.pop_scope();
                r
            }
            Expr::Match {
                scrutinee,
                arms,
                span,
            } => {
                self.check_expr(scrutinee)?;
                if arms.is_empty() {
                    return Err(self.err(span, "a match needs at least one arm"));
                }
                for arm in arms {
                    self.push_scope();
                    self.declare_pattern(&arm.pattern)?;
                    let r = (|| {
                        if let Some(g) = &arm.guard {
                            self.check_expr(g)?;
                        }
                        if !block_has_value(&arm.body) {
                            return Err(self.err(
                                &arm.span,
                                "a match arm must end with an expression (or with \
                                 return/throw)",
                            ));
                        }
                        self.check_block(&arm.body)
                    })();
                    self.pop_scope();
                    r?;
                }
                self.check_unreachable_match_arms(arms);
                self.check_exhaustive(scrutinee, arms, span)
            }
            Expr::Coalesce { l, r, .. } => {
                self.check_expr(l)?;
                self.check_expr(r)?;
                Ok(())
            }
            Expr::Int(_, _)
            | Expr::Float(_, _)
            | Expr::Str(_, _)
            | Expr::Bool(_, _)
            | Expr::Null(_) => Ok(()),
            Expr::Ident(name, span) => {
                if name == "_" {
                    return Err(self.err(span, "'_' is a discard pattern and cannot be read"));
                }
                if name == "self" && self.current_class.is_none() {
                    return Err(self.err(span, "self outside a method"));
                }
                if self.known(name) {
                    if let Some(v) = self.lookup(name) {
                        if v.uninit {
                            let ty_name =
                                v.ty.as_ref()
                                    .map(|t| t.name())
                                    .unwrap_or_else(|| "typed".to_string());
                            return Err(self
                                .err(
                                    span,
                                    format!(
                                        "variable '{}' (declared as {}) is used before being initialized",
                                        name, ty_name
                                    ),
                                )
                                .with_help(format!(
                                    "assign an initial value to '{}' before reading it",
                                    name
                                )));
                        }
                    }
                    // BUG-001: `extern fn` declarations have no first-class
                    // function value in AOT codegen; reject reading one
                    // outside direct call callee position instead of letting
                    // it silently evaluate to `null` at runtime.
                    let shadowed_local = self
                        .syms
                        .lookup(name)
                        .is_some_and(|id| self.ribs.iter().any(|(sym, _)| *sym == id));
                    let is_extern_val = !shadowed_local
                        && (self.funcs.get(name).is_some_and(|fi| fi.is_extern)
                            || self.imported_funcs.get(name).is_some_and(|fi| fi.is_extern));
                    if is_extern_val && !self.classes.contains_key(name) {
                        return Err(self.err(
                            span,
                            format!(
                                "extern fn '{}' cannot be used as a first-class value (call it directly or wrap it in a function)",
                                name
                            ),
                        ));
                    }
                    self.mark_used(name);
                    Ok(())
                } else {
                    Err(self.unknown_name(span, name))
                }
            }
            Expr::List(items, _) => {
                for it in items {
                    self.check_expr(it)?;
                }
                Ok(())
            }
            Expr::Fn(f) => {
                self.fn_depth += 1;
                let was_async = self.in_async;
                self.in_async = f.is_async;
                // Fresh loop context: a `break` inside a function literal is
                // never bound to a loop outside the literal (see the Stmt::Fn
                // path for the full rationale).
                let was_loop_depth = std::mem::replace(&mut self.loop_depth, 0);
                let was_loop_labels = std::mem::take(&mut self.loop_labels);
                let was_defer_depth = std::mem::replace(&mut self.defer_depth, 0);
                self.fn_scope_base.push(self.scope_depth());
                self.push_scope();
                self.type_params.push(f.type_params.clone());
                let mut names = FxHashSet::default();
                if f.params.len() > 255 {
                    return Err(self.err(&f.span, "too many parameters in one function (max 255)"));
                }
                for p in &f.params {
                    if p.name != "_" && !names.insert(p.name.clone()) {
                        return Err(self.err(&p.span, format!("duplicate parameter '{}'", p.name)));
                    }
                    if let Some(d) = &p.default {
                        if !Self::is_const_default(d) {
                            return Err(self.err(
                                &p.span,
                                format!(
                                    "the default for parameter '{}' must be a constant \
                                     (a literal number, string, bool, or null)",
                                    p.name
                                ),
                            ));
                        }
                    }
                    if let Some(t) = &p.ty {
                        self.check_type_expr(t)?;
                    }
                    self.declare(
                        &p.name,
                        &p.span,
                        VarInfo {
                            is_const: false,
                            class: None,
                            ty: p.ty.as_ref().map(|t| self.resolve_type(t)),
                            is_import: false,
                            kind: BindKind::Param,
                            // B3: inside a `gui_on` handler the (event,
                            // payload) signature is imposed by the runtime;
                            // a handler that needs neither is not a mistake.
                            used: self.gui_handler_depth > 0,
                            ..Default::default()
                        },
                    )?;
                }
                if let Some(ret) = &f.ret {
                    self.check_type_expr(ret)?;
                }
                let saved_ret = self.current_ret.take();
                self.current_ret = f.ret.as_ref().map(|t| self.resolve_type(t));
                let r = self.check_stmts(&f.body.stmts);
                let ret_check = if r.is_ok() {
                    self.check_definite_return(
                        "closure",
                        f.name.as_deref().unwrap_or("<closure>"),
                        f.ret.as_deref(),
                        &f.body.stmts,
                        &f.span,
                    )
                } else {
                    Ok(())
                };
                self.current_ret = saved_ret;
                self.pop_scope();
                self.type_params.pop();
                self.fn_scope_base.pop();
                self.in_async = was_async;
                self.loop_depth = was_loop_depth;
                self.loop_labels = was_loop_labels;
                self.defer_depth = was_defer_depth;
                self.fn_depth -= 1;
                r?;
                ret_check
            }
            Expr::Unary { op, expr, span } => {
                self.check_expr(expr)?;
                if matches!(op, UnOp::Neg) {
                    let t = self.type_of(expr);
                    if Self::is_nullable_or_union(&t) && !Self::ty_all_numeric(&t) {
                        return Err(self.mismatch(
                            span,
                            format!("cannot apply unary '-' to {}", t.detail_name()),
                        ));
                    }
                }
                Ok(())
            }
            Expr::Binary { op, l, r, span } => {
                self.check_binary_expr(*op, l, r, span)?;
                Ok(())
            }
            Expr::Logical { l, r, .. } => {
                self.check_expr(l)?;
                self.check_expr(r)
            }
            Expr::Assign {
                target,
                op,
                value,
                span,
            } => {
                let compound_op = match op {
                    AssignOp::Assign => None,
                    AssignOp::AddAssign => Some(BinOp::Add),
                    AssignOp::SubAssign => Some(BinOp::Sub),
                    AssignOp::MulAssign => Some(BinOp::Mul),
                    AssignOp::DivAssign => Some(BinOp::Div),
                    AssignOp::ModAssign => Some(BinOp::Mod),
                };
                match &**target {
                    Expr::Ident(name, _) => {
                        let is_const = self.lookup(name).is_some_and(|v| v.is_const);
                        if is_const {
                            return Err(
                                self.err(span, format!("cannot assign to const '{}'", name))
                            );
                        }
                        if self.lookup(name).is_none() && !self.known(name) {
                            return Err(self.unknown_name(span, name));
                        }
                        if compound_op.is_some() {
                            if let Some(v) = self.lookup(name) {
                                if v.uninit {
                                    let ty_name =
                                        v.ty.as_ref()
                                            .map(|t| t.name())
                                            .unwrap_or_else(|| "typed".to_string());
                                    return Err(self
                                        .err(
                                            span,
                                            format!(
                                                "variable '{}' (declared as {}) is used before being initialized",
                                                name, ty_name
                                            ),
                                        )
                                        .with_help(format!(
                                            "assign an initial value to '{}' before reading it",
                                            name
                                        )));
                                }
                            }
                        }
                        self.check_expr(value)?;
                        let declared_ty = self.lookup(name).and_then(|v| v.ty.clone());
                        let got = self.type_of(value);
                        if let Some(binop) = compound_op {
                            let lhs_ty = self.declared_or_narrowed_ty(name);
                            self.check_binop_types(binop, &lhs_ty, &got, span)?;
                        }
                        if let Some(ref t) = declared_ty {
                            if !self.assignable(&got, t) {
                                return Err(self.mismatch(
                                    span,
                                    format!(
                                        "type mismatch assigning to '{}': expected {}, got {}",
                                        name,
                                        t.detail_name(),
                                        got.detail_name()
                                    ),
                                ));
                            }
                            if compound_op.is_none() {
                                self.invalidate_incompatible_narrowed(name, &got);
                                if matches!(t, Ty::Nullable(_) | Ty::Union(_)) && got != Ty::Any {
                                    self.set_narrowed(name, got);
                                } else {
                                    self.clear_narrowed(name);
                                }
                            }
                        } else if compound_op.is_none() {
                            self.clear_narrowed(name);
                        }
                        if compound_op.is_none() {
                            self.mark_initialized(name);
                        }
                        return Ok(());
                    }
                    // A10: the index expression is evaluated at run time
                    // (`a[ghost()] = 1`), so it must be checked statically too.
                    // This arm used to drop it, letting unknown names, arity
                    // errors and privacy violations through `spid3r check`.
                    Expr::Index { object, index, .. } => {
                        self.check_expr(object)?;
                        self.check_expr(index)?;
                        let ot = self.type_of(object);
                        if matches!(ot, Ty::Null | Ty::Nullable(_)) {
                            return Err(self.mismatch(
                                span,
                                format!("cannot index nullable type {}", ot.detail_name()),
                            ));
                        }
                        let it = self.type_of(index);
                        if matches!(it, Ty::Null | Ty::Nullable(_)) {
                            return Err(self.mismatch(
                                span,
                                format!("cannot index with nullable type {}", it.detail_name()),
                            ));
                        }
                        self.check_index_key_ty(&ot, &it, span)?;
                        // A module namespace is a read-only view of the
                        // module: its `public const` exports cannot be
                        // rebound through the alias (`mu["VERSION"] = 1`).
                        if let Some(consts) = self.alias_const_exports(object) {
                            if let Some(key) = Self::string_literal(index) {
                                if consts.iter().any(|c| c == key) {
                                    return Err(self.err(
                                        span,
                                        format!(
                                            "cannot assign to constant '{}' (it is a public const of the module)",
                                            key
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                    Expr::Field { object, name, .. } => {
                        self.check_expr(object)?;
                        // F6: field writes are privacy-checked exactly like
                        // reads, for any statically-typed receiver — this arm
                        // previously had no privacy check at all.
                        if let Some(c) = self.receiver_class(object) {
                            match self.field_decl(&c, name) {
                                Some((vis, decl_c)) => {
                                    if vis == Vis::Private
                                        && self.current_class.as_deref() != Some(&decl_c)
                                    {
                                        return Err(self.err(
                                            span,
                                            format!(
                                                "field '{}' of class '{}' is private",
                                                name, decl_c
                                            ),
                                        ));
                                    }
                                }
                                None => {
                                    let mut d = self.err(
                                        span,
                                        format!("class '{}' has no field '{}'", c, name),
                                    );
                                    if let Some(s) = self.suggest_class_field(&c, name) {
                                        d = d
                                            .with_help(format!("did you mean field '{}'?", s))
                                            .with_fix(
                                                format!("Replace field '{}' with '{}'", name, s),
                                                span.clone(),
                                                s,
                                            );
                                    }
                                    return Err(d);
                                }
                            }
                        }
                        let recv = self.type_of(object);
                        if let Ty::Class(c) = recv {
                            if let Some((_, Some(ft))) = self
                                .field_decl(&c, name)
                                .and_then(|(_, dc)| self.class_info(&dc))
                                .and_then(|ci| ci.fields.get(name))
                            {
                                let want = self.resolve_type(ft);
                                let got = self.type_of(value);
                                if !self.assignable(&got, &want) {
                                    return Err(self.mismatch(
                                        span,
                                        format!(
                                            "type mismatch assigning to field '{}': expected {}, got {}",
                                            name,
                                            want.name(),
                                            got.name()
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                    _ => return Err(self.err(target.span(), "invalid assignment target")),
                }
                self.check_expr(value)
            }
            // A bare `super` is not a value: it must be called.
            Expr::Super { span } => Err(self.err(
                span,
                "super must be called: write super(...) or super.method(...)",
            )),
            // An already-resolved `super` call (produced by `crate::lower`).
            Expr::SuperCall {
                parent,
                method,
                args,
                span,
            } => {
                self.check_super_in(parent, span, method.as_deref(), args)?;
                for a in args {
                    self.check_arg(a)?;
                }
                Ok(())
            }
            Expr::Call {
                callee,
                type_args,
                args,
                span,
            } => {
                // `super(args)` — the parent class's constructor.
                if let Expr::Super { .. } = &**callee {
                    self.check_super(span, None, args)?;
                    for a in args {
                        self.check_arg(a)?;
                    }
                    return Ok(());
                }
                if let Expr::Ident(name, callee_span) = &**callee {
                    // LB-38: `2 ^ 10` desugars in the parser via `bit_call` with
                    // `callee_span == span`; warn when both operands are integer literals.
                    if name == "bit_xor"
                        && args.len() == 2
                        && callee_span == span
                        && matches!(&args[0], Expr::Int(_, _))
                        && matches!(&args[1], Expr::Int(_, _))
                    {
                        self.warnings.push(Diagnostic::warning(
                            Lint::BitwiseXorLiteral,
                            span.clone(),
                            "'^' is bitwise XOR; use pow() for exponentiation",
                        ));
                    }
                    // LB-04: `len(list_dir(d))` fails at runtime because `len` does not unwrap Result.
                    if name == "len"
                        && args.len() == 1
                        && matches!(self.type_of(&args[0]), Ty::Coll(ref k, _) if k == "result")
                    {
                        self.warnings.push(Diagnostic::warning(
                            Lint::ResultInString,
                            span.clone(),
                            "passing a result directly to len() fails at runtime; call .unwrap() or check .is_ok() first",
                        ));
                    }
                    // N24: string interpolation `{res}` desugars to synthetic `string(res)` with
                    // `callee_span == span`; warn when interpolating a Result or Option.
                    if name == "string" && args.len() == 1 && callee_span == span {
                        let warn_kind = match self.type_of(&args[0]) {
                            Ty::Coll(ref k, _) if k == "result" => {
                                Some(("a", "result", "'ok(...)'/'err(...)'"))
                            }
                            Ty::Coll(ref k, _) if k == "option" => {
                                Some(("an", "option", "'some(...)'/'none'"))
                            }
                            _ => None,
                        };
                        if let Some((art, kind, lit)) = warn_kind {
                            self.warnings.push(Diagnostic::warning(
                                Lint::ResultInString,
                                span.clone(),
                                format!(
                                    "interpolating {} {} into a string produces {} literally; call .unwrap() or .unwrap_or(...) first",
                                    art, kind, lit
                                ),
                            ));
                        }
                    }
                    // N24: `println(res)` / `print(res)` prints `ok(...)`/`err(...)` literally.
                    if name == "println" || name == "print" {
                        for a in args {
                            if matches!(self.type_of(a), Ty::Coll(ref k, _) if k == "result") {
                                self.warnings.push(Diagnostic::warning(
                                    Lint::ResultInString,
                                    span.clone(),
                                    format!(
                                        "passing a result directly to {}() prints 'ok(...)'/'err(...)' literally; call .unwrap() or .unwrap_or(...) first",
                                        name
                                    ),
                                ));
                            }
                        }
                    }
                    // V4: warn on structured log-style println/eprintln calls that
                    // pass a non-literal string expression without `log_escape(...)`
                    // or `ansi_strip(...)`.
                    if (name == "println" || name == "eprintln") && !args.is_empty() {
                        fn is_log_prefix_lit(e: &Expr) -> bool {
                            match e {
                                Expr::Str(s, _) => {
                                    let up = s.trim_start().to_ascii_uppercase();
                                    up.starts_with("[INFO]")
                                        || up.starts_with("[WARN]")
                                        || up.starts_with("[ERROR]")
                                        || up.starts_with("[AUTH]")
                                        || up.starts_with("[AUDIT]")
                                        || up.starts_with("USER:")
                                        || up.starts_with("ADMIN:")
                                }
                                Expr::Binary {
                                    op: BinOp::Add, l, ..
                                } => is_log_prefix_lit(l),
                                _ => false,
                            }
                        }
                        fn is_sanitized_log_expr(e: &Expr) -> bool {
                            match e {
                                Expr::Str(_, _)
                                | Expr::Int(_, _)
                                | Expr::Float(_, _)
                                | Expr::Bool(_, _)
                                | Expr::Null(_) => true,
                                Expr::Call { callee, .. } => matches!(
                                    callee.as_ref(),
                                    Expr::Ident(n, _) if n == "log_escape" || n == "ansi_strip"
                                ),
                                Expr::Binary {
                                    op: BinOp::Add,
                                    l,
                                    r,
                                    ..
                                } => is_sanitized_log_expr(l) && is_sanitized_log_expr(r),
                                _ => false,
                            }
                        }
                        if is_log_prefix_lit(&args[0]) {
                            let has_unsanitized = args.iter().any(|a| !is_sanitized_log_expr(a));
                            if has_unsanitized {
                                self.warnings.push(Diagnostic::warning(
                                    Lint::UnsanitizedLogOutput,
                                    span.clone(),
                                    format!(
                                        "{}() emits raw newlines and ANSI escapes verbatim; wrap untrusted values with log_escape(...) or ansi_strip(...) to prevent log/terminal injection",
                                        name
                                    ),
                                ));
                            }
                        }
                    }
                    // A call is a READ of the callee: `f()` uses `f`. Without
                    // this the unused-variable lint fired on every closure held
                    // in a variable and then called.
                    self.mark_used(name);
                    if let Some(fi) = self.funcs.get(name).cloned() {
                        if fi.is_extern
                            && fi.ret.is_none()
                            && self.expr_stmt_root.as_ref() != Some(span)
                        {
                            let mut d = self.err(
                                span,
                                format!("void extern fn '{}' cannot be used as a value", name),
                            );
                            if let Some(decl) = self.decl_spans.get(name) {
                                d = d.with_label(
                                    decl.clone(),
                                    format!("'{}' declared here without a return type", name),
                                );
                            }
                            return Err(d);
                        }
                        let subst = if type_args.is_empty() {
                            self.infer_generic_subst(
                                name,
                                &fi.type_params,
                                &fi.type_bounds,
                                &fi.params,
                                &fi.param_names,
                                args,
                                span,
                            )?
                        } else {
                            self.check_generic_instantiation(
                                "function",
                                name,
                                &fi.type_params,
                                &fi.type_bounds,
                                type_args,
                                span,
                            )?
                        };
                        if Self::has_named_args(args) {
                            self.check_named_args(args, &fi.param_names, fi.min_arity, name, span)?;
                        } else if args.len() < fi.min_arity
                            || (!fi.is_variadic && args.len() > fi.arity)
                        {
                            let want = if fi.is_variadic {
                                format!("at least {} argument(s)", fi.min_arity)
                            } else if fi.min_arity == fi.arity {
                                format!("{} argument(s)", fi.arity)
                            } else {
                                format!("{} to {} argument(s)", fi.min_arity, fi.arity)
                            };
                            let mut d = self.err(
                                span,
                                format!("{} expects {}, got {}", name, want, args.len()),
                            );
                            if let Some(decl) = self.decl_spans.get(name) {
                                d = d.with_label(
                                    decl.clone(),
                                    format!("'{}' defined here with {}", name, want),
                                );
                            }
                            return Err(d);
                        }
                        for (i, a) in args.iter().enumerate() {
                            if let Some(Some(pt)) = fi.params.get(i) {
                                let want = if subst.is_empty() {
                                    self.resolve_type(pt)
                                } else {
                                    self.resolve_type_with_subst(pt, &subst)
                                };
                                let got = self.type_of(a);
                                if !self.assignable(&got, &want) {
                                    let mut d = self.err(
                                        a.span(),
                                        format!(
                                            "argument {} of '{}' expects {}, got {}",
                                            i + 1,
                                            name,
                                            want.name(),
                                            got.name()
                                        ),
                                    );
                                    if let Some(decl) = self.decl_spans.get(name) {
                                        d = d.with_label(
                                            decl.clone(),
                                            format!("'{}' defined here", name),
                                        );
                                    }
                                    return Err(d);
                                }
                            }
                        }
                    } else if let Some(fi) = self
                        .imported_funcs
                        .get(name)
                        .filter(|_| !self.lookup(name).is_some_and(|v| !v.is_import))
                        .cloned()
                    {
                        if fi.is_extern
                            && fi.ret.is_none()
                            && self.expr_stmt_root.as_ref() != Some(span)
                        {
                            return Err(self.err(
                                span,
                                format!("void extern fn '{}' cannot be used as a value", name),
                            ));
                        }
                        if Self::has_named_args(args) {
                            self.check_named_args(args, &fi.param_names, fi.min_arity, name, span)?;
                        } else if args.len() < fi.min_arity
                            || (!fi.is_variadic && args.len() > fi.arity)
                        {
                            let want = if fi.is_variadic {
                                format!("at least {} argument(s)", fi.min_arity)
                            } else if fi.min_arity == fi.arity {
                                format!("{} argument(s)", fi.arity)
                            } else {
                                format!("{} to {} argument(s)", fi.min_arity, fi.arity)
                            };
                            return Err(self.err(
                                span,
                                format!("{} expects {}, got {}", name, want, args.len()),
                            ));
                        }
                    } else if let Some(ci) = self.classes.get(name).cloned() {
                        // LB-40: `ClassName(args)` constructs an instance just
                        // like `new ClassName(args)`, so check generics,
                        // abstractness, and constructor arity/named args here too.
                        self.check_class_ctor_call(name, &ci, type_args, args, span, name)?;
                    } else {
                        // F5: a signature-carrying function value bound to a
                        // name (`let g = f`, a nested fn, an imported fn
                        // value) is checked through its propagated signature
                        // instead of being skipped as a dynamic callee.
                        let sig = self.lookup(name).and_then(|v| match &v.ty {
                            Some(Ty::Fn(Some(s))) => Some(s.clone()),
                            _ => None,
                        });
                        if let Some(sig) = sig {
                            self.check_sig_args(name, &sig, args, span)?;
                        } else if Self::has_named_args(args) {
                            return Err(self.err(
                                span,
                                format!(
                                    "named arguments on a call to '{}' are not supported: \
                                     the callee is not a statically-known function",
                                    name
                                ),
                            ));
                        } else if !self.known(name) {
                            return Err(self.unknown_name(span, name));
                        }
                    }
                } else {
                    self.check_expr(callee)?;
                    // F5: a non-Ident callee whose static type carries a
                    // signature — e.g. a call returning a function value.
                    if let Ty::Fn(Some(sig)) = self.type_of(callee) {
                        self.check_sig_args("<expression>", &sig, args, span)?;
                    } else if Self::has_named_args(args) {
                        return Err(self.err(
                            span,
                            "named arguments on a call through '<expression>' are not supported yet \
                             (call the declared function directly)",
                        ));
                    }
                }
                for a in args {
                    // B3: `gui_on(event, handler)` requires a two-parameter
                    // handler; do not warn about parameters the handler never
                    // reads (the runtime imposes the signature).
                    if matches!(&**callee, Expr::Ident(n, _) if n == "gui_on") {
                        self.gui_handler_depth += 1;
                        self.check_arg(a)?;
                        self.gui_handler_depth -= 1;
                    } else {
                        self.check_arg(a)?;
                    }
                }
                Ok(())
            }
            Expr::Method {
                object,
                name,
                args,
                span,
            } => {
                // `super.m(args)` — the parent class's implementation of `m`.
                if let Expr::Super { .. } = &**object {
                    self.check_super(span, Some(name), args)?;
                    for a in args {
                        self.check_arg(a)?;
                    }
                    return Ok(());
                }
                if name.starts_with("__spid3r_") {
                    return Err(self.err(
                        span,
                        format!("cannot call internal runtime method '{}'", name),
                    ));
                }
                self.check_expr(object)?;
                for a in args {
                    self.check_arg(a)?;
                }
                // `mu.set("VERSION", 1)` on a module namespace would rebind a
                // `public const` export — the same rejection the index form
                // gets.
                if name == "set" {
                    if let Some(consts) = self.alias_const_exports(object) {
                        if let Some(key) = args.first().and_then(|a| Self::string_literal(a)) {
                            if consts.iter().any(|c| c == key) {
                                return Err(self.err(
                                    span,
                                    format!(
                                        "cannot assign to constant '{}' (it is a public const of the module)",
                                        key
                                    ),
                                ));
                            }
                        }
                    }
                }
                if Self::has_named_args(args) {
                    return Err(self.err(
                        span,
                        format!(
                            "named arguments on method calls are not supported yet \
                             (call {} as a function, or pass arguments positionally)",
                            name
                        ),
                    ));
                }
                // When calling through an import namespace alias (`ui.textarea(...)`),
                // check the exported function's arity when known.
                if let Expr::Ident(alias, _) = &**object {
                    if self.lookup(alias).is_some_and(|v| v.is_import) {
                        if let Some(fi) =
                            self.imported_ns_funcs.get(alias).and_then(|m| m.get(name))
                        {
                            if fi.is_extern
                                && fi.ret.is_none()
                                && self.expr_stmt_root.as_ref() != Some(span)
                            {
                                return Err(self.err(
                                    span,
                                    format!("void extern fn '{}' cannot be used as a value", name),
                                ));
                            }
                            if args.len() < fi.min_arity
                                || (!fi.is_variadic && args.len() > fi.arity)
                            {
                                let want = if fi.is_variadic {
                                    format!("at least {} argument(s)", fi.min_arity)
                                } else if fi.min_arity == fi.arity {
                                    format!("{} argument(s)", fi.arity)
                                } else {
                                    format!("{} to {} argument(s)", fi.min_arity, fi.arity)
                                };
                                return Err(self.err(
                                    span,
                                    format!("{} expects {}, got {}", name, want, args.len()),
                                ));
                            }
                        }
                    }
                }
                if let Some((ename, variants)) = self.enum_ident_variants(object) {
                    if !variants.iter().any(|v| v == name) {
                        let mut d =
                            self.err(span, format!("enum '{}' has no variant '{}'", ename, name));
                        if let Some(s) = crate::diagnostics::suggest_best(
                            name,
                            variants.iter().map(String::as_str),
                        ) {
                            d = d
                                .with_help(format!("did you mean variant '{}'?", s))
                                .with_fix(
                                    format!("Replace variant '{}' with '{}'", name, s),
                                    span.clone(),
                                    s,
                                );
                        }
                        return Err(d);
                    }
                    return Ok(());
                }
                // When the receiver class is statically known, check it — for
                // ANY receiver expression (F6), not only bare Idents. Compute
                // `(recv_class, recv_ty)` once so fluent chains stay O(n) (BUG-37).
                let (recv_class, recv_ty) = self.receiver_class_and_type(object);
                if let Some(cls) = recv_class {
                    match self.method_decl(&cls, name) {
                        Some((m, decl_cls)) => {
                            if m.vis == Vis::Private
                                && self.current_class.as_deref() != Some(&decl_cls)
                            {
                                return Err(self.err(
                                    span,
                                    format!("method '{}' of class '{}' is private", name, decl_cls),
                                ));
                            }
                            let (vis, arity, arity_min) = (m.vis, m.arity(), m.min_arity);
                            let _ = vis;
                            if args.len() + 1 < arity_min || args.len() + 1 > arity {
                                let want = if arity_min == arity {
                                    format!("{} argument(s)", arity - 1)
                                } else {
                                    format!("{} to {} argument(s)", arity_min - 1, arity - 1)
                                };
                                return Err(self.err(
                                    span,
                                    format!(
                                        "method '{}' expects {}, got {}",
                                        name,
                                        want,
                                        args.len()
                                    ),
                                ));
                            }
                        }
                        None => {
                            if name == "class_name" {
                                // LB-22: built-in runtime class identity method
                                // available on every class instance.
                                if !args.is_empty() {
                                    return Err(self.err(
                                        span,
                                        format!(
                                            "method 'class_name' expects 0 argument(s), got {}",
                                            args.len()
                                        ),
                                    ));
                                }
                            } else {
                                let mut d = self
                                    .err(span, format!("class '{}' has no method '{}'", cls, name));
                                if let Some(s) = self.suggest_class_method(&cls, name) {
                                    d = d
                                        .with_help(format!("did you mean method '{}'?", s))
                                        .with_fix(
                                            format!("Replace method '{}' with '{}'", name, s),
                                            span.clone(),
                                            s,
                                        );
                                }
                                return Err(d);
                            }
                        }
                    }
                    // argument type checking against the method signature
                    if let Some(msig) = self.method_sig(&cls, name).cloned() {
                        for (i, a) in args.iter().enumerate() {
                            if let Some(Some(pt)) = msig.params.get(i + 1) {
                                let want = self.resolve_type(pt);
                                let got = self.type_of(a);
                                if !self.assignable(&got, &want) {
                                    return Err(self.err(
                                        a.span(),
                                        format!(
                                            "argument {} of method '{}' expects {}, got {}",
                                            i + 1,
                                            name,
                                            want.name(),
                                            got.name()
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                } else {
                    // LB-21: reject method calls on primitive scalars at check time,
                    // matching the runtime error wording.
                    if matches!(recv_ty, Ty::Int | Ty::Float | Ty::Bool | Ty::Null) {
                        return Err(
                            self.err(span, format!("{} values have no methods", recv_ty.name()))
                        );
                    }
                    // LB-41: warn when an in-place mutator (`sort`/`sort_by`/`reverse`)
                    // that always returns `null` is used in a value-producing position.
                    if matches!(
                        recv_ty,
                        Ty::Coll(ref kind, _) if matches!(kind.as_str(), "list" | "vector")
                    ) && matches!(
                        name.as_str(),
                        "sort" | "sort_by" | "sort_by_key" | "reverse"
                    ) && self.expr_stmt_root.as_ref() != Some(span)
                    {
                        let hint = if name == "sort" {
                            " (sort mutates in place; use sorted() for a new list)"
                        } else if name == "sort_by" {
                            " (sort_by mutates in place; use sorted_by() for a new list)"
                        } else if name == "sort_by_key" {
                            " (sort_by_key mutates in place; use sorted_by_key() for a new list)"
                        } else {
                            " (mutates in place)"
                        };
                        self.warnings.push(Diagnostic::warning(
                            Lint::VoidMethodResult,
                            span.clone(),
                            format!("the result of {}() is always null{}", name, hint),
                        ));
                    }
                    // R9-3: `mutex.with(fn)` overwrites the mutex's stored value with
                    // the callback's return value. Warn when the callback returns a
                    // visibly different type than the mutex's tracked element type
                    // (e.g. `m.with(fn(x) { return x.len(); })` on `mutex([...])`),
                    // suggesting read-only `mutex.query(fn)`.
                    if name == "with" && args.len() == 1 {
                        if let Ty::Coll(ref kind, Some(ref inner_ty)) = recv_ty {
                            if kind == "mutex" && !matches!(inner_ty.as_ref(), Ty::Any) {
                                let ret_ty = self.infer_callback_ret_ty(&args[0]);
                                if !matches!(ret_ty, Ty::Any)
                                    && !self.assignable(&ret_ty, inner_ty.as_ref())
                                {
                                    self.warnings.push(Diagnostic::warning(
                                        Lint::MutexWithTypeMismatch,
                                        span.clone(),
                                        format!(
                                            "mutex.with() callback returns {} which will overwrite the mutex's {} value (use mutex.query() for read-only access, or return the updated value)",
                                            ret_ty.name(),
                                            inner_ty.name()
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }
                Ok(())
            }
            Expr::Index {
                object,
                index,
                span,
            } => {
                self.check_expr(object)?;
                self.check_expr(index)?;
                let ot = self.type_of(object);
                if matches!(ot, Ty::Null | Ty::Nullable(_)) {
                    return Err(self.mismatch(
                        span,
                        format!("cannot index nullable type {}", ot.detail_name()),
                    ));
                }
                let it = self.type_of(index);
                if matches!(it, Ty::Null | Ty::Nullable(_)) {
                    return Err(self.mismatch(
                        span,
                        format!("cannot index with nullable type {}", it.detail_name()),
                    ));
                }
                self.check_index_key_ty(&ot, &it, span)?;
                Ok(())
            }
            Expr::Field { object, name, span } => {
                // SEC-D1: walk `.a.b.c...` chains iteratively in O(n) time and
                // O(1) call-stack depth instead of recursing + calling
                // `receiver_class` (O(n^2)) at every segment.
                let mut fields: Vec<(&str, &Span)> = vec![(name.as_str(), span)];
                let mut cur = object.as_ref();
                while let Expr::Field {
                    object: inner,
                    name: fname,
                    span: fspan,
                } = cur
                {
                    fields.push((fname.as_str(), fspan));
                    cur = inner.as_ref();
                }
                self.check_expr(cur)?;
                if let Some((ename, variants)) = self.enum_ident_variants(cur) {
                    if let Some((fname, fspan)) = fields.pop() {
                        if !variants.iter().any(|v| v == fname) {
                            let mut d = self.err(
                                fspan,
                                format!("enum '{}' has no variant '{}'", ename, fname),
                            );
                            if let Some(s) = crate::diagnostics::suggest_best(
                                fname,
                                variants.iter().map(String::as_str),
                            ) {
                                d = d
                                    .with_help(format!("did you mean variant '{}'?", s))
                                    .with_fix(
                                        format!("Replace variant '{}' with '{}'", fname, s),
                                        fspan.clone(),
                                        s,
                                    );
                            }
                            return Err(d);
                        }
                    }
                }
                let mut recv_class = self.receiver_class(cur);
                while let Some((fname, fspan)) = fields.pop() {
                    if let Some(cls) = recv_class {
                        match self.field_decl(&cls, fname) {
                            Some((vis, decl_cls)) => {
                                if vis == Vis::Private
                                    && self.current_class.as_deref() != Some(&decl_cls)
                                {
                                    return Err(self.err(
                                        fspan,
                                        format!(
                                            "field '{}' of class '{}' is private",
                                            fname, decl_cls
                                        ),
                                    ));
                                }
                            }
                            None => {
                                let mut d = self.err(
                                    fspan,
                                    format!("class '{}' has no field '{}'", cls, fname),
                                );
                                if let Some(s) = self.suggest_class_field(&cls, fname) {
                                    d = d
                                        .with_help(format!("did you mean field '{}'?", s))
                                        .with_fix(
                                            format!("Replace field '{}' with '{}'", fname, s),
                                            fspan.clone(),
                                            s,
                                        );
                                }
                                return Err(d);
                            }
                        }
                        recv_class = self
                            .field_decl(&cls, fname)
                            .and_then(|(_, decl_cls)| self.class_info(&decl_cls))
                            .and_then(|ci| ci.fields.get(fname))
                            .and_then(|(_, ft)| ft.as_ref())
                            .and_then(|ft| match self.resolve_type(ft) {
                                Ty::Class(next) if self.class_info(&next).is_some() => Some(next),
                                _ => None,
                            });
                    } else {
                        recv_class = None;
                    }
                }
                Ok(())
            }
            Expr::New {
                class,
                type_args,
                args,
                span,
            } => {
                // LB-18: instantiating an imported class counts as a use.
                self.mark_used(class);
                // An imported public name (e.g. a class re-exported by a
                // module) is in scope as a variable even though its class body
                // is not in this file; accept it as constructible. Locally
                // declared classes still get the constructor-arity check here;
                // imported ones are validated at runtime.
                let known = self.classes.contains_key(class)
                    || class == "Object"
                    || self.lookup(class).is_some();
                if !known {
                    return Err(self.err(span, format!("unknown class '{}'", class)));
                }
                if let Some(ci) = self.classes.get(class).cloned() {
                    let label = format!("new {}", class);
                    self.check_class_ctor_call(class, &ci, type_args, args, span, &label)?;
                } else if class == "Object" && !args.is_empty() {
                    return Err(self.err(
                        span,
                        format!("new Object expects 0 argument(s), got {}", args.len()),
                    ));
                } else if Self::has_named_args(args) {
                    return Err(self.err(
                        span,
                        format!(
                            "named arguments on 'new {}' are not supported: \
                             the class is not declared in this file",
                            class
                        ),
                    ));
                }
                for a in args {
                    self.check_arg(a)?;
                }
                Ok(())
            }
            Expr::Spawn { callable, span } => {
                self.check_spawn_shared_mutations(callable);
                self.check_expr(callable)?;
                if matches!(**callable, Expr::Call { .. }) {
                    let ty = self.type_of(callable);
                    if matches!(
                        ty,
                        Ty::Int | Ty::Float | Ty::Bool | Ty::Str | Ty::Null | Ty::Coll(_, _)
                    ) {
                        return Err(self
                            .err(
                                span,
                                format!("spawn expects a function or closure, got {}", ty.name()),
                            )
                            .with_help("wrap the call in a closure: `spawn fn() { ... }`"));
                    }
                }
                Ok(())
            }
            Expr::Await(inner, span) => {
                if !self.in_async {
                    return Err(self.err(span, "await is only allowed inside an async function"));
                }
                self.check_expr(inner)
            }
        }
    }

    /// R18: Warn when a `spawn` closure mutates an unsynchronized variable
    /// captured from an enclosing scope (e.g. `total = total + 1`, `m["k"] = v`,
    /// or `xs.push(v)`). Container operations are individually mutex-protected
    /// against memory corruption, but multi-step read-modify-write sequences
    /// race across OS threads unless synchronized with `atomic_int()`,
    /// `mutex()`, or `channel()`.
    fn check_spawn_shared_mutations(&mut self, callable: &Expr) {
        let Expr::Fn(proto) = callable else {
            return;
        };
        let mut locals: HashSet<String> = proto.params.iter().map(|p| p.name.clone()).collect();
        let mut mutations: Vec<(String, Span)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        fn collect_block_locals(b: &Block, locals: &mut HashSet<String>) {
            for s in &b.stmts {
                match s {
                    Stmt::Let { name, .. } | Stmt::Const { name, .. } => {
                        locals.insert(name.clone());
                    }
                    Stmt::LetTuple { names, .. } => {
                        for n in names {
                            locals.insert(n.clone());
                        }
                    }
                    Stmt::LetPat { pattern, .. } => {
                        let mut bs = Vec::new();
                        Checker::collect_pattern_bindings(pattern, &mut bs);
                        for (n, _) in bs {
                            locals.insert(n);
                        }
                    }
                    Stmt::Defer { body, .. } => {
                        collect_block_locals(
                            &Block {
                                stmts: vec![(**body).clone()],
                                span: body.span().clone(),
                            },
                            locals,
                        );
                    }
                    Stmt::ForIn {
                        var, var2, body, ..
                    } => {
                        locals.insert(var.clone());
                        if let Some(v2) = var2 {
                            locals.insert(v2.clone());
                        }
                        collect_block_locals(body, locals);
                    }
                    Stmt::ForC { init, body, .. } => {
                        if let Stmt::Let { name, .. } | Stmt::Const { name, .. } = &**init {
                            locals.insert(name.clone());
                        }
                        collect_block_locals(body, locals);
                    }
                    Stmt::If {
                        then, elifs, els, ..
                    } => {
                        collect_block_locals(then, locals);
                        for (_, eb) in elifs {
                            collect_block_locals(eb, locals);
                        }
                        if let Some(el) = els {
                            collect_block_locals(el, locals);
                        }
                    }
                    Stmt::While { body, .. } => collect_block_locals(body, locals),
                    Stmt::Block(inner) => collect_block_locals(inner, locals),
                    Stmt::Try {
                        body,
                        catch,
                        finally,
                        ..
                    } => {
                        collect_block_locals(body, locals);
                        if let Some(c) = catch {
                            locals.insert(c.name.clone());
                            collect_block_locals(&c.body, locals);
                        }
                        if let Some(fb) = finally {
                            collect_block_locals(fb, locals);
                        }
                    }
                    Stmt::Fn(f) => {
                        if let Some(ref n) = f.name {
                            locals.insert(n.clone());
                        }
                    }
                    _ => {}
                }
            }
        }

        fn scan_expr(
            checker: &Checker,
            e: &Expr,
            locals: &HashSet<String>,
            seen: &mut HashSet<String>,
            out: &mut Vec<(String, Span)>,
        ) {
            match e {
                Expr::Assign {
                    target,
                    value,
                    span,
                    ..
                } => {
                    let root_name = match &**target {
                        Expr::Ident(n, _) => Some(n.as_str()),
                        Expr::Index { object, .. } => {
                            if let Expr::Ident(n, _) = &**object {
                                Some(n.as_str())
                            } else {
                                None
                            }
                        }
                        Expr::Field { object, .. } => {
                            if let Expr::Ident(n, _) = &**object {
                                Some(n.as_str())
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    if let Some(n) = root_name {
                        if !locals.contains(n)
                            && checker.lookup(n).is_some()
                            && seen.insert(n.to_string())
                        {
                            out.push((n.to_string(), span.clone()));
                        }
                    }
                    scan_expr(checker, target, locals, seen, out);
                    scan_expr(checker, value, locals, seen, out);
                }
                Expr::Method {
                    object,
                    name,
                    args,
                    span,
                } => {
                    if let Expr::Ident(n, _) = &**object {
                        if !locals.contains(n) && checker.lookup(n).is_some() {
                            let is_unsync_mut = matches!(
                                name.as_str(),
                                "push"
                                    | "pop"
                                    | "remove"
                                    | "delete"
                                    | "clear"
                                    | "insert"
                                    | "append"
                                    | "sort"
                                    | "sort_by"
                                    | "reverse"
                                    | "add"
                            ) || (name == "set"
                                && matches!(
                                    checker.declared_or_narrowed_ty(n),
                                    Ty::Coll(ref k, _)
                                        if matches!(
                                            k.as_str(),
                                            "map"
                                                | "list"
                                                | "vec"
                                                | "set"
                                                | "queue"
                                                | "stack"
                                                | "deque"
                                        )
                                ));
                            if is_unsync_mut && seen.insert(n.clone()) {
                                out.push((n.clone(), span.clone()));
                            }
                        }
                    }
                    scan_expr(checker, object, locals, seen, out);
                    for a in args {
                        scan_expr(checker, a, locals, seen, out);
                    }
                }
                Expr::Call { callee, args, .. } => {
                    scan_expr(checker, callee, locals, seen, out);
                    for a in args {
                        scan_expr(checker, a, locals, seen, out);
                    }
                }
                Expr::Binary { l, r, .. }
                | Expr::Logical { l, r, .. }
                | Expr::Coalesce { l, r, .. } => {
                    scan_expr(checker, l, locals, seen, out);
                    scan_expr(checker, r, locals, seen, out);
                }
                Expr::Unary { expr, .. }
                | Expr::Await(expr, _)
                | Expr::Propagate(expr, _)
                | Expr::Field { object: expr, .. }
                | Expr::OptField { object: expr, .. }
                | Expr::NamedArg { value: expr, .. } => {
                    scan_expr(checker, expr, locals, seen, out);
                }
                Expr::Index { object, index, .. } => {
                    scan_expr(checker, object, locals, seen, out);
                    scan_expr(checker, index, locals, seen, out);
                }
                Expr::List(items, _) => {
                    for it in items {
                        scan_expr(checker, it, locals, seen, out);
                    }
                }
                Expr::If {
                    cond, then, els, ..
                } => {
                    scan_expr(checker, cond, locals, seen, out);
                    scan_block(checker, then, locals, seen, out);
                    if let Some(el) = els {
                        scan_block(checker, el, locals, seen, out);
                    }
                }
                Expr::Match {
                    scrutinee, arms, ..
                } => {
                    scan_expr(checker, scrutinee, locals, seen, out);
                    for arm in arms {
                        if let Some(g) = &arm.guard {
                            scan_expr(checker, g, locals, seen, out);
                        }
                        scan_block(checker, &arm.body, locals, seen, out);
                    }
                }
                Expr::Try { expr, fallback, .. } => {
                    scan_expr(checker, expr, locals, seen, out);
                    scan_expr(checker, fallback, locals, seen, out);
                }
                Expr::New { args, .. } => {
                    for a in args {
                        scan_expr(checker, a, locals, seen, out);
                    }
                }
                _ => {}
            }
        }

        fn scan_block(
            checker: &Checker,
            b: &Block,
            locals: &HashSet<String>,
            seen: &mut HashSet<String>,
            out: &mut Vec<(String, Span)>,
        ) {
            for s in &b.stmts {
                match s {
                    Stmt::Expr(e) => {
                        scan_expr(checker, e, locals, seen, out);
                    }
                    Stmt::Yield { value, .. } => {
                        scan_expr(checker, value, locals, seen, out);
                    }
                    Stmt::Block(inner) => {
                        scan_block(checker, inner, locals, seen, out);
                    }
                    Stmt::Let { value: Some(e), .. }
                    | Stmt::Const { value: e, .. }
                    | Stmt::LetTuple { value: e, .. }
                    | Stmt::LetPat { value: e, .. }
                    | Stmt::Return { value: Some(e), .. }
                    | Stmt::Throw { value: e, .. } => {
                        scan_expr(checker, e, locals, seen, out);
                    }
                    Stmt::Defer { body, .. } => {
                        scan_block(
                            checker,
                            &Block {
                                stmts: vec![(**body).clone()],
                                span: body.span().clone(),
                            },
                            locals,
                            seen,
                            out,
                        );
                    }
                    Stmt::If {
                        cond,
                        then,
                        elifs,
                        els,
                        ..
                    } => {
                        scan_expr(checker, cond, locals, seen, out);
                        scan_block(checker, then, locals, seen, out);
                        for (ec, eb) in elifs {
                            scan_expr(checker, ec, locals, seen, out);
                            scan_block(checker, eb, locals, seen, out);
                        }
                        if let Some(el) = els {
                            scan_block(checker, el, locals, seen, out);
                        }
                    }
                    Stmt::While { cond, body, .. } => {
                        scan_expr(checker, cond, locals, seen, out);
                        scan_block(checker, body, locals, seen, out);
                    }
                    Stmt::ForIn { iter, body, .. } => {
                        scan_expr(checker, iter, locals, seen, out);
                        scan_block(checker, body, locals, seen, out);
                    }
                    Stmt::ForC {
                        init,
                        cond,
                        post,
                        body,
                        ..
                    } => {
                        if let Stmt::Let { value: Some(e), .. } | Stmt::Expr(e) = &**init {
                            scan_expr(checker, e, locals, seen, out);
                        }
                        scan_expr(checker, cond, locals, seen, out);
                        scan_expr(checker, post, locals, seen, out);
                        scan_block(checker, body, locals, seen, out);
                    }
                    Stmt::Try {
                        body,
                        catch,
                        finally,
                        ..
                    } => {
                        scan_block(checker, body, locals, seen, out);
                        if let Some(c) = catch {
                            scan_block(checker, &c.body, locals, seen, out);
                        }
                        if let Some(fb) = finally {
                            scan_block(checker, fb, locals, seen, out);
                        }
                    }
                    Stmt::Spawn { callable, .. } => {
                        scan_expr(checker, callable, locals, seen, out);
                    }
                    _ => {}
                }
            }
        }

        collect_block_locals(&proto.body, &mut locals);
        scan_block(self, &proto.body, &locals, &mut seen, &mut mutations);
        for (name, span) in mutations {
            self.warnings.push(Diagnostic::warning(
                Lint::SharedMutableCapture,
                span,
                format!(
                    "captured variable '{}' is mutated inside 'spawn' without synchronization; \
                     use atomic_int(), mutex(), or channel() to avoid data races",
                    name
                ),
            ));
        }
    }

    /// Shared constructor validation for both `new Class(args)` and `Class(args)` (LB-40).
    fn check_class_ctor_call(
        &mut self,
        class: &str,
        ci: &ClassInfo,
        type_args: &[TypeExpr],
        args: &[Expr],
        span: &Span,
        label: &str,
    ) -> SpidResult<()> {
        let mut subst = self.check_generic_instantiation(
            "class",
            class,
            &ci.type_params,
            &ci.type_bounds,
            type_args,
            span,
        )?;
        if ci.is_abstract {
            return Err(self.err(
                span,
                format!(
                    "cannot instantiate the abstract class '{}' (subclass it and \
                     implement its abstract methods)",
                    class
                ),
            ));
        }
        if let Some(mi) = self.method_sig(class, "new").cloned() {
            if Self::has_named_args(args) {
                self.check_named_args(args, &mi.param_names, mi.min_arity, label, span)?;
            } else if args.len() < mi.min_arity || args.len() > mi.arity() {
                let want = if mi.min_arity == mi.arity() {
                    format!("{} argument(s)", mi.arity())
                } else {
                    format!("{} to {} argument(s)", mi.min_arity, mi.arity())
                };
                return Err(self.err(
                    span,
                    format!("{} expects {}, got {}", label, want, args.len()),
                ));
            }
            if type_args.is_empty() && !ci.type_params.is_empty() && !mi.params.is_empty() {
                subst = self.infer_generic_subst(
                    class,
                    &ci.type_params,
                    &ci.type_bounds,
                    &mi.params,
                    &mi.param_names,
                    args,
                    span,
                )?;
            }
            if !subst.is_empty() {
                for (i, a) in args.iter().enumerate() {
                    let (p_idx, val_expr) = match a {
                        Expr::NamedArg { name: n, value, .. } => {
                            let Some(pi) = mi.param_names.iter().position(|pn| pn == n) else {
                                continue;
                            };
                            (pi, value.as_ref())
                        }
                        _ => (i, a),
                    };
                    if let Some(Some(pt)) = mi.params.get(p_idx) {
                        let want = self.resolve_type_with_subst(pt, &subst);
                        let got = self.type_of(val_expr);
                        if !self.assignable(&got, &want) {
                            return Err(self.err(
                                val_expr.span(),
                                format!(
                                    "argument {} of '{}' expects {}, got {}",
                                    p_idx + 1,
                                    label,
                                    want.name(),
                                    got.name()
                                ),
                            ));
                        }
                    }
                }
            }
        } else if !args.is_empty() {
            return Err(self.err(
                span,
                format!("{} expects 0 argument(s), got {}", label, args.len()),
            ));
        }
        Ok(())
    }

    /// Performance advisory lint (`P6-3`, `Lint::UnhoistedLoopWork`):
    /// warns on invariant `a[idx]` read-modify-write inside a loop and repeated
    /// `len(invariant_str)` inside a loop condition.
    fn check_loop_perf_advisory(&mut self, cond: &Expr, body: &Block, post: Option<&Expr>) {
        if body.stmts.is_empty() {
            return;
        }
        let mut mutated: HashSet<String> = HashSet::new();
        collect_loop_mutations_expr(cond, &mut mutated);
        if let Some(p) = post {
            collect_loop_mutations_expr(p, &mut mutated);
        }
        collect_loop_mutations_block(body, &mut mutated);

        if let Some((span, arr, idx)) = find_unhoisted_index_rmw(body, &mutated) {
            self.warnings.push(Diagnostic::warning(
                Lint::UnhoistedLoopWork,
                span,
                format!(
                    "unhoisted loop indexing '{arr}[{idx}]': both '{arr}' and '{idx}' are loop-invariant; \
                     hoist '{arr}[{idx}]' into a local accumulator before the loop"
                ),
            ));
        }

        if let Some((span, name)) = self.find_invariant_str_len_in_cond(cond, &mutated) {
            self.warnings.push(Diagnostic::warning(
                Lint::UnhoistedLoopWork,
                span,
                format!(
                    "repeated 'len({name})' on invariant string '{name}' in loop condition; \
                     hoist 'let n = len({name});' before the loop"
                ),
            ));
        }
    }

    fn find_invariant_str_len_in_cond(
        &self,
        e: &Expr,
        mutated: &HashSet<String>,
    ) -> Option<(Span, String)> {
        match e {
            Expr::Call {
                callee, args, span, ..
            } => {
                if let Expr::Ident(fn_name, _) = callee.as_ref() {
                    if fn_name == "len" && args.len() == 1 {
                        if let Expr::Ident(arg_name, _) = &args[0] {
                            if !mutated.contains(arg_name)
                                && matches!(self.type_of(&args[0]), Ty::Str)
                            {
                                return Some((span.clone(), arg_name.clone()));
                            }
                        }
                    }
                }
                self.find_invariant_str_len_in_cond(callee, mutated)
                    .or_else(|| {
                        args.iter()
                            .find_map(|a| self.find_invariant_str_len_in_cond(a, mutated))
                    })
            }
            Expr::Unary { expr, .. } | Expr::Await(expr, _) | Expr::Propagate(expr, _) => {
                self.find_invariant_str_len_in_cond(expr, mutated)
            }
            Expr::Binary { l, r, .. }
            | Expr::Logical { l, r, .. }
            | Expr::Coalesce { l, r, .. } => self
                .find_invariant_str_len_in_cond(l, mutated)
                .or_else(|| self.find_invariant_str_len_in_cond(r, mutated)),
            Expr::Index { object, index, .. } => self
                .find_invariant_str_len_in_cond(object, mutated)
                .or_else(|| self.find_invariant_str_len_in_cond(index, mutated)),
            Expr::Field { object, .. } | Expr::OptField { object, .. } => {
                self.find_invariant_str_len_in_cond(object, mutated)
            }
            Expr::Method { object, args, .. } => self
                .find_invariant_str_len_in_cond(object, mutated)
                .or_else(|| {
                    args.iter()
                        .find_map(|a| self.find_invariant_str_len_in_cond(a, mutated))
                }),
            _ => None,
        }
    }
}

fn collect_loop_mutations_block(b: &Block, out: &mut HashSet<String>) {
    for s in &b.stmts {
        collect_loop_mutations_stmt(s, out);
    }
}

fn collect_loop_mutations_stmt(s: &Stmt, out: &mut HashSet<String>) {
    match s {
        Stmt::Let { name, value, .. } => {
            out.insert(name.clone());
            if let Some(v) = value {
                collect_loop_mutations_expr(v, out);
            }
        }
        Stmt::Const { value, .. } => collect_loop_mutations_expr(value, out),
        Stmt::LetTuple { names, value, .. } => {
            for n in names {
                out.insert(n.clone());
            }
            collect_loop_mutations_expr(value, out);
        }
        Stmt::LetPat { pattern, value, .. } => {
            let mut bs = Vec::new();
            Checker::collect_pattern_bindings(pattern, &mut bs);
            for (n, _) in bs {
                out.insert(n);
            }
            collect_loop_mutations_expr(value, out);
        }
        Stmt::Defer { body, .. } => collect_loop_mutations_stmt(body, out),
        Stmt::If {
            cond,
            then,
            elifs,
            els,
            ..
        } => {
            collect_loop_mutations_expr(cond, out);
            collect_loop_mutations_block(then, out);
            for (c, blk) in elifs {
                collect_loop_mutations_expr(c, out);
                collect_loop_mutations_block(blk, out);
            }
            if let Some(blk) = els {
                collect_loop_mutations_block(blk, out);
            }
        }
        Stmt::While { cond, body, .. } => {
            collect_loop_mutations_expr(cond, out);
            collect_loop_mutations_block(body, out);
        }
        Stmt::ForIn {
            var,
            var2,
            iter,
            body,
            ..
        } => {
            out.insert(var.clone());
            if let Some(v2) = var2 {
                out.insert(v2.clone());
            }
            collect_loop_mutations_expr(iter, out);
            collect_loop_mutations_block(body, out);
        }
        Stmt::ForC {
            init,
            cond,
            post,
            body,
            ..
        } => {
            collect_loop_mutations_stmt(init, out);
            collect_loop_mutations_expr(cond, out);
            collect_loop_mutations_expr(post, out);
            collect_loop_mutations_block(body, out);
        }
        Stmt::Block(b) => collect_loop_mutations_block(b, out),
        Stmt::Try {
            body,
            catch,
            finally,
            ..
        } => {
            collect_loop_mutations_block(body, out);
            if let Some(c) = catch {
                out.insert(c.name.clone());
                collect_loop_mutations_block(&c.body, out);
            }
            if let Some(fb) = finally {
                collect_loop_mutations_block(fb, out);
            }
        }
        Stmt::Expr(e) | Stmt::Throw { value: e, .. } | Stmt::Spawn { callable: e, .. } => {
            collect_loop_mutations_expr(e, out)
        }
        Stmt::Yield { value, .. } => collect_loop_mutations_expr(value, out),
        Stmt::Return { value: Some(e), .. } => collect_loop_mutations_expr(e, out),
        Stmt::Fn(_) => {}
        Stmt::Return { value: None, .. }
        | Stmt::Import { .. }
        | Stmt::Class(_)
        | Stmt::Interface(_)
        | Stmt::TypeAlias(_)
        | Stmt::Enum(_)
        | Stmt::Break { .. }
        | Stmt::Continue { .. } => {}
    }
}

fn collect_loop_mutations_expr(e: &Expr, out: &mut HashSet<String>) {
    match e {
        Expr::Assign { target, value, .. } => {
            if let Expr::Ident(name, _) = target.as_ref() {
                out.insert(name.clone());
            } else if let Expr::Field { object, .. } = target.as_ref() {
                if let Expr::Ident(name, _) = object.as_ref() {
                    out.insert(name.clone());
                }
            }
            collect_loop_mutations_expr(target, out);
            collect_loop_mutations_expr(value, out);
        }
        Expr::Method {
            object, name, args, ..
        } => {
            if matches!(
                name.as_str(),
                "push"
                    | "pop"
                    | "set"
                    | "clear"
                    | "remove"
                    | "insert"
                    | "sort"
                    | "reverse"
                    | "append"
                    | "extend"
            ) {
                if let Expr::Ident(obj_name, _) = object.as_ref() {
                    out.insert(obj_name.clone());
                }
            }
            collect_loop_mutations_expr(object, out);
            for a in args {
                // Any bare container passed by reference to a call could be mutated.
                if let Expr::Ident(arg_name, _) = a {
                    out.insert(arg_name.clone());
                }
                collect_loop_mutations_expr(a, out);
            }
        }
        Expr::Call { callee, args, .. } => {
            collect_loop_mutations_expr(callee, out);
            let is_len = matches!(callee.as_ref(), Expr::Ident(n, _) if n == "len");
            for a in args {
                if !is_len {
                    if let Expr::Ident(arg_name, _) = a {
                        out.insert(arg_name.clone());
                    }
                }
                collect_loop_mutations_expr(a, out);
            }
        }
        Expr::Unary { expr, .. } | Expr::Await(expr, _) | Expr::Propagate(expr, _) => {
            collect_loop_mutations_expr(expr, out);
        }
        Expr::Binary { l, r, .. } | Expr::Logical { l, r, .. } | Expr::Coalesce { l, r, .. } => {
            collect_loop_mutations_expr(l, out);
            collect_loop_mutations_expr(r, out);
        }
        Expr::Index { object, index, .. } => {
            collect_loop_mutations_expr(object, out);
            collect_loop_mutations_expr(index, out);
        }
        Expr::Field { object, .. } | Expr::OptField { object, .. } => {
            collect_loop_mutations_expr(object, out);
        }
        Expr::List(items, _) => {
            for it in items {
                collect_loop_mutations_expr(it, out);
            }
        }
        Expr::New { args, .. } | Expr::SuperCall { args, .. } => {
            for a in args {
                collect_loop_mutations_expr(a, out);
            }
        }
        Expr::NamedArg { value, .. } => collect_loop_mutations_expr(value, out),
        Expr::Fn(_) => {}
        _ => {}
    }
}

fn expr_reads_ident_index(e: &Expr, arr: &str, idx: &str) -> bool {
    match e {
        Expr::Index { object, index, .. } => {
            matches!(
                (object.as_ref(), index.as_ref()),
                (Expr::Ident(a, _), Expr::Ident(i, _)) if a == arr && i == idx
            ) || expr_reads_ident_index(object, arr, idx)
                || expr_reads_ident_index(index, arr, idx)
        }
        Expr::Unary { expr, .. } | Expr::Await(expr, _) | Expr::Propagate(expr, _) => {
            expr_reads_ident_index(expr, arr, idx)
        }
        Expr::Binary { l, r, .. } | Expr::Logical { l, r, .. } | Expr::Coalesce { l, r, .. } => {
            expr_reads_ident_index(l, arr, idx) || expr_reads_ident_index(r, arr, idx)
        }
        Expr::Call { callee, args, .. } => {
            expr_reads_ident_index(callee, arr, idx)
                || args.iter().any(|a| expr_reads_ident_index(a, arr, idx))
        }
        Expr::Method { object, args, .. } => {
            expr_reads_ident_index(object, arr, idx)
                || args.iter().any(|a| expr_reads_ident_index(a, arr, idx))
        }
        Expr::Field { object, .. } | Expr::OptField { object, .. } => {
            expr_reads_ident_index(object, arr, idx)
        }
        _ => false,
    }
}

fn find_unhoisted_index_rmw(
    b: &Block,
    mutated: &HashSet<String>,
) -> Option<(Span, String, String)> {
    for s in &b.stmts {
        match s {
            Stmt::Expr(Expr::Assign {
                target,
                op,
                value,
                span,
            }) => {
                if let Expr::Index { object, index, .. } = target.as_ref() {
                    if let (Expr::Ident(arr, _), Expr::Ident(idx, _)) =
                        (object.as_ref(), index.as_ref())
                    {
                        if !mutated.contains(arr) && !mutated.contains(idx) {
                            let is_rmw = *op != crate::ast::AssignOp::Assign
                                || expr_reads_ident_index(value, arr, idx);
                            if is_rmw {
                                return Some((span.clone(), arr.clone(), idx.clone()));
                            }
                        }
                    }
                }
            }
            Stmt::If {
                then, elifs, els, ..
            } => {
                if let Some(hit) = find_unhoisted_index_rmw(then, mutated) {
                    return Some(hit);
                }
                for (_, blk) in elifs {
                    if let Some(hit) = find_unhoisted_index_rmw(blk, mutated) {
                        return Some(hit);
                    }
                }
                if let Some(blk) = els {
                    if let Some(hit) = find_unhoisted_index_rmw(blk, mutated) {
                        return Some(hit);
                    }
                }
            }
            Stmt::Block(blk) => {
                if let Some(hit) = find_unhoisted_index_rmw(blk, mutated) {
                    return Some(hit);
                }
            }
            Stmt::Try {
                body,
                catch,
                finally,
                ..
            } => {
                if let Some(hit) = find_unhoisted_index_rmw(body, mutated) {
                    return Some(hit);
                }
                if let Some(c) = catch {
                    if let Some(hit) = find_unhoisted_index_rmw(&c.body, mutated) {
                        return Some(hit);
                    }
                }
                if let Some(fb) = finally {
                    if let Some(hit) = find_unhoisted_index_rmw(fb, mutated) {
                        return Some(hit);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn comp01_sym_interner_and_flat_rib_scopes_preserve_shadowing_and_lints() {
        let src = r#"
fn helper(used_p: int, unused_p: int) -> int {
    let x: int? = null;
    let total = used_p;
    if (x != null) {
        let shadow = x + 1;
        total = total + shadow;
    } else {
        let dead_local = 42;
        if (total > 0) {
            let total = 99;
            return total;
        }
    }
    x = 7;
    if (x != null) {
        x = null;
    }
    return total;
}
fn main() {
    let _ = helper(1, 2);
}
"#;
        let prog = crate::parser::parse_file(src, Arc::from("comp01_scope.matrix")).unwrap();
        let warnings = check_file_with_warnings(&prog, true, "comp01_scope.matrix").unwrap();
        let msgs: Vec<String> = warnings.iter().map(|w| w.message.clone()).collect();
        assert!(
            msgs.iter()
                .any(|m| m.contains("unused parameter 'unused_p'")),
            "expected unused parameter lint, got: {:?}",
            msgs
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("unused variable 'dead_local'")),
            "expected unused local lint, got: {:?}",
            msgs
        );
        assert!(
            !msgs
                .iter()
                .any(|m| m.contains("'total'") || m.contains("'used_p'")),
            "used bindings must not warn, got: {:?}",
            msgs
        );
    }

    #[test]
    fn comp01_flat_narrowing_clears_and_invalidates_across_assignments() {
        let src = r#"
fn f(x: int?) -> int {
    if (x != null) {
        let a: int = x;
        x = null;
        return a;
    }
    return 0;
}
fn main() { let _ = f(1); }
"#;
        let prog = crate::parser::parse_file(src, Arc::from("comp01_narrow_ok.matrix")).unwrap();
        check(&prog, true).expect("valid narrowed use before reset must pass");

        let bad = r#"
fn f(x: int?) -> int {
    if (x != null) {
        x = null;
        let a: int = x;
        return a;
    }
    return 0;
}
fn main() { let _ = f(1); }
"#;
        let bad_prog =
            crate::parser::parse_file(bad, Arc::from("comp01_narrow_bad.matrix")).unwrap();
        let err =
            check(&bad_prog, true).expect_err("reassignment to null must invalidate narrowing");
        assert!(
            err.message.contains("type mismatch"),
            "unexpected diagnostic: {}",
            err.message
        );
    }

    #[test]
    fn dx01_secondary_labels_fixits_and_suggestions() {
        // 1. Secondary declaration label on duplicate function & arity mismatch
        let dup_src = "fn foo() {}\nfn foo() {}\nfn main() {}\n";
        let dup_prog = crate::parser::parse_file(dup_src, Arc::from("dup.matrix")).unwrap();
        let dup_err = check(&dup_prog, true).unwrap_err();
        assert_eq!(dup_err.labels().len(), 1);
        assert_eq!(dup_err.labels()[0].span.line, 1);
        let dup_json = dup_err.to_json();
        assert!(
            dup_json.contains("\"labels\":[{\"file\":\"dup.matrix\""),
            "{dup_json}"
        );

        let arity_src = "fn add(a: int, b: int) -> int { return a + b; }\nfn main() { add(1); }\n";
        let arity_prog = crate::parser::parse_file(arity_src, Arc::from("arity.matrix")).unwrap();
        let arity_err = check(&arity_prog, true).unwrap_err();
        assert_eq!(arity_err.labels().len(), 1);
        assert_eq!(arity_err.labels()[0].span.line, 1);

        // 2. Edit-distance suggestion + FixIt on unknown identifier, type, field, method
        let id_src = "fn main() { let count = 1; println(cunt); }\n";
        let id_prog = crate::parser::parse_file(id_src, Arc::from("id.matrix")).unwrap();
        let id_err = check(&id_prog, true).unwrap_err();
        assert_eq!(id_err.fix().map(|f| f.replacement.as_str()), Some("count"));
        assert!(id_err.to_json().contains("\"replacement\":\"count\""));

        let ty_src = "fn main() { let s: strng = \"hi\"; }\n";
        let ty_prog = crate::parser::parse_file(ty_src, Arc::from("ty.matrix")).unwrap();
        let ty_err = check(&ty_prog, true).unwrap_err();
        assert_eq!(ty_err.fix().map(|f| f.replacement.as_str()), Some("string"));

        let cls_src = r#"
class Boxed {
    public let value: int;
    fn new(v: int) { self.value = v; }
    public fn compute(self) -> int { return self.value; }
}
fn main() {
    let b = new Boxed(1);
    let _ = b.valu;
}
"#;
        let cls_prog = crate::parser::parse_file(cls_src, Arc::from("cls.matrix")).unwrap();
        let cls_err = check(&cls_prog, true).unwrap_err();
        assert_eq!(cls_err.fix().map(|f| f.replacement.as_str()), Some("value"));

        let m_src = r#"
class Boxed {
    public let value: int;
    fn new(v: int) { self.value = v; }
    public fn compute(self) -> int { return self.value; }
}
fn main() {
    let b = new Boxed(1);
    let _ = b.comput();
}
"#;
        let m_prog = crate::parser::parse_file(m_src, Arc::from("m.matrix")).unwrap();
        let m_err = check(&m_prog, true).unwrap_err();
        assert_eq!(m_err.fix().map(|f| f.replacement.as_str()), Some("compute"));

        // 3. Stdlib module suggestion
        let mod_err =
            crate::modules::resolve::resolve_module("test.matrix", "semvr", &[]).unwrap_err();
        assert!(
            mod_err.help().unwrap_or("").contains("semver"),
            "help was: {:?}",
            mod_err.help()
        );
    }

    #[test]
    fn bug01_rejects_unknown_types_at_all_seven_sites() {
        let invalid = [
            ("top_fn_param", "fn f(x: boolean) -> bool { return x; } fn main() {}"),
            ("async_fn_param", "async fn f(x: FakeType) -> int { return 1; } fn main() {}"),
            ("class_method_param", "class C { public fn m(self, x: FakeType) { println(x); } } fn main() {}"),
            ("class_method_ret", "class C { public fn m(self) -> FakeType { return 1; } } fn main() {}"),
            ("class_field", "class C { public let x: FakeType; fn new() { self.x = 1; } } fn main() {}"),
            ("iface_method", "interface I { fn m(self, x: FakeA) -> FakeB; } fn main() {}"),
            ("iface_default_method", "interface I { fn m(self) -> int { let x: int = 1; return x; } fn bad(self, y: FakeA) -> FakeB { return y; } } fn main() {}"),
            ("closure_param", "fn main() { let f = fn(x: FakeA) -> int { return x; }; println(f); }"),
            ("closure_ret", "fn main() { let f = fn(x: int) -> FakeB { return x; }; println(f); }"),
        ];
        for (label, src) in invalid {
            let prog = crate::parser::parse_file(src, Arc::from("bug01.matrix")).unwrap();
            let err = check(&prog, true)
                .err()
                .unwrap_or_else(|| panic!("{label}: expected error, got Ok(())"));
            assert!(
                err.message.contains("unknown type"),
                "{label}: expected 'unknown type', got: {}",
                err.message
            );
        }

        let valid = [
            ("generic_class_and_fn", "class Box<T> { public let x: T; fn new(v: T) { self.x = v; } public fn get(self) -> T { return self.x; } } fn id<U>(u: U) -> U { return u; } fn main() {}"),
            ("enum_types", "enum Color { Red, Blue } interface Painter { fn paint(self, c: Color) -> Color; } fn use_c(c: Color) -> Color { return c; } fn main() { let f = fn(c: Color) -> Color { return c; }; println(use_c(Color.Red), f); }"),
            ("forward_class_in_iface", "interface Maker { fn make(self) -> Widget; } class Widget {} fn main() {}"),
        ];
        for (label, src) in valid {
            let prog = crate::parser::parse_file(src, Arc::from("bug01_ok.matrix")).unwrap();
            check(&prog, true)
                .unwrap_or_else(|e| panic!("{label} failed unexpectedly: {}", e.message));
        }
    }

    #[test]
    fn bug02_missing_return_rejected_and_exhaustive_accepted() {
        let invalid = [
            ("if_no_else_int", "fn f(b: bool) -> int { if b { return 1; } } fn main() {}"),
            ("empty_float", "fn f() -> float {} fn main() {}"),
            ("empty_bool", "fn f() -> bool { let x = 1; println(x); } fn main() {}"),
            ("method_string", "class C { public fn m(self, b: bool) -> string { if b { return \"ok\"; } } } fn main() {}"),
            ("closure_int", "fn main() { let f = fn(b: bool) -> int { if b { return 1; } }; println(f); }"),
            ("try_catch_partial", "fn f(b: bool) -> int { try { if b { return 1; } } catch (e) { return 2; } } fn main() {}"),
            ("match_non_exhaustive_return", "fn f(x: int) -> int { match (x) { 1 if x > 0 => { return 1; }, _ if false => { return 2; }, } } fn main() {}"),
            ("generic_ret_T", "fn id<T>(b: bool, x: T) -> T { if b { return x; } } fn main() {}"),
        ];
        for (label, src) in invalid {
            let prog = crate::parser::parse_file(src, Arc::from("bug02.matrix")).unwrap();
            let err = check(&prog, true)
                .err()
                .unwrap_or_else(|| panic!("{label}: expected error, got Ok(())"));
            assert!(
                err.message
                    .contains("does not return a value on all code paths"),
                "{label}: expected missing-return diagnostic, got: {}",
                err.message
            );
        }

        let valid = [
            ("if_else", "fn f(b: bool) -> int { if b { return 1; } else { return 2; } } fn main() {}"),
            ("if_elif_else", "fn f(x: int) -> int { if x == 1 { return 1; } elif x == 2 { return 2; } else { return 3; } } fn main() {}"),
            ("try_catch_both", "fn f() -> int { try { return 1; } catch (e) { return 2; } } fn main() {}"),
            ("try_finally", "fn f() -> int { try { println(1); } finally { return 2; } } fn main() {}"),
            ("while_true", "fn f() -> int { while true { return 1; } } fn main() {}"),
            ("match_wild", "fn f(x: int) -> int { match (x) { 1 => { return 10; }, _ => { return 20; }, } } fn main() {}"),
            ("match_enum", "enum Color { Red, Blue } fn f(c: Color) -> int { match (c) { Red() => { return 1; }, Blue() => { return 2; }, } } fn main() {}"),
            ("nullable_int", "fn f(b: bool) -> int? { if b { return 1; } } fn main() {}"),
            ("union_null", "fn f(b: bool) -> int | null { if b { return 1; } } fn main() {}"),
            ("any_ret", "fn f() -> any { println(1); } fn main() {}"),
            ("null_ret", "fn f() -> null { println(1); } fn main() {}"),
            ("unannotated", "fn f(b: bool) { if b { return 1; } } fn main() {}"),
            ("generator_yield", "fn f() -> int { yield 1; yield 2; } fn main() {}"),
            ("extern_decl", "extern fn c_add(a: int, b: int) -> int; fn main() {}"),
        ];
        for (label, src) in valid {
            let prog = crate::parser::parse_file(src, Arc::from("bug02_ok.matrix")).unwrap();
            check(&prog, true)
                .unwrap_or_else(|e| panic!("{label} failed unexpectedly: {}", e.message));
        }
    }

    #[test]
    fn bug05_generic_inferred_bounds_unification_and_unknown_bound() {
        let invalid = [
            (
                "inferred_numeric_fail",
                "fn f<T: Numeric>(x: T) -> T { return x; } fn main() { println(f(\"hi\")); }",
                "does not satisfy constraint 'Numeric'",
            ),
            (
                "inferred_comparable_fail",
                "class Box {} fn cmp<T: Comparable>(a: T) -> T { return a; } fn main() { cmp(new Box()); }",
                "does not satisfy constraint 'Comparable'",
            ),
            (
                "inferred_conflict",
                "fn same<T>(a: T, b: T) -> T { return a; } fn main() { println(same(1, \"hello\")); }",
                "conflicting inferred types",
            ),
            (
                "unknown_fn_bound",
                "fn bad<T: FakeBound>(x: T) -> T { return x; } fn main() {}",
                "unknown generic constraint 'FakeBound'",
            ),
            (
                "unknown_class_bound",
                "class Box<T: FakeBound> { public let x: T; fn new(x: T) { self.x = x; } } fn main() {}",
                "unknown generic constraint 'FakeBound'",
            ),
            (
                "inferred_ctor_bound_fail",
                "class NumBox<T: Numeric> { public let v: T; fn new(v: T) { self.v = v; } } fn main() { let _ = new NumBox(\"hi\"); }",
                "does not satisfy constraint 'Numeric'",
            ),
        ];
        for (label, src, needle) in invalid {
            let prog = crate::parser::parse_file(src, Arc::from("bug05.matrix")).unwrap();
            let err = check(&prog, true)
                .err()
                .unwrap_or_else(|| panic!("{label}: expected error '{needle}', got Ok(())"));
            assert!(
                err.message.contains(needle),
                "{label}: expected '{needle}', got: {}",
                err.message
            );
        }

        let valid = [
            ("numeric_int", "fn f<T: Numeric>(x: T) -> T { return x; } fn main() { println(f(1), f(1.5)); }"),
            ("same_int_float_widen", "fn same<T>(a: T, b: T) -> T { return a; } fn main() { println(same(1, 2.5)); }"),
            ("iface_bound", "interface Named { fn name(self) -> string; } class User implements Named { public fn name(self) -> string { return \"u\"; } } fn show<T: Named>(x: T) -> T { return x; } fn main() { println(show(new User())); }"),
            ("ctor_numeric_ok", "class NumBox<T: Numeric> { public let v: T; fn new(v: T) { self.v = v; } } fn main() { let _ = new NumBox(42); }"),
        ];
        for (label, src) in valid {
            let prog = crate::parser::parse_file(src, Arc::from("bug05_ok.matrix")).unwrap();
            check(&prog, true)
                .unwrap_or_else(|e| panic!("{label} failed unexpectedly: {}", e.message));
        }
    }

    #[test]
    fn bug06_inheritance_method_override_validation() {
        let invalid = [
            (
                "param_mismatch",
                "class A { public fn foo(self, x: int) -> int { return x; } } class B extends A { public fn foo(self, x: string) -> int { return len(x); } } fn main() {}",
                "incompatible parameter 1 type",
            ),
            (
                "ret_mismatch",
                "class A { public fn foo(self, x: int) -> int { return x; } } class B extends A { public fn foo(self, x: int) -> string { return string(x); } } fn main() {}",
                "incompatible return type",
            ),
            (
                "arity_mismatch",
                "class A { public fn foo(self, x: int) -> int { return x; } } class B extends A { public fn foo(self, x: int, y: int) -> int { return x + y; } } fn main() {}",
                "incompatible arity",
            ),
            (
                "vis_weaken",
                "class A { public fn foo(self, x: int) -> int { return x; } } class B extends A { private fn foo(self, x: int) -> int { return x; } } fn main() {}",
                "cannot weaken visibility",
            ),
        ];
        for (label, src, needle) in invalid {
            let prog = crate::parser::parse_file(src, Arc::from("bug06.matrix")).unwrap();
            let err = check(&prog, true)
                .err()
                .unwrap_or_else(|| panic!("{label}: expected error '{needle}', got Ok(())"));
            assert!(
                err.message.contains(needle),
                "{label}: expected '{needle}', got: {}",
                err.message
            );
        }

        let valid = [
            (
                "matching_override",
                "class A { public fn foo(self, x: int) -> int { return x; } } class B extends A { public fn foo(self, x: int) -> int { return x + 1; } } fn main() {}",
            ),
            (
                "covariant_ret_and_default_extra_param",
                "class Animal {} class Dog extends Animal {} class A { public fn pet(self, x: int) -> Animal { return new Animal(); } } class B extends A { public fn pet(self, x: int, extra: int = 0) -> Dog { println(x + extra); return new Dog(); } } fn main() {}",
            ),
            (
                "different_ctor_arity",
                "class A { fn new(x: int) { println(x); } } class B extends A { fn new(x: int, y: int) { super(x + y); } } fn main() {}",
            ),
        ];
        for (label, src) in valid {
            let prog = crate::parser::parse_file(src, Arc::from("bug06_ok.matrix")).unwrap();
            check(&prog, true)
                .unwrap_or_else(|e| panic!("{label} failed unexpectedly: {}", e.message));
        }
    }

    #[test]
    fn bug07_unknown_enum_variant_and_uninit_typed_let() {
        let invalid = [
            (
                "enum_field_missing",
                "enum E { A, B } fn main() { println(E.C); }",
                "enum 'E' has no variant 'C'",
            ),
            (
                "enum_method_missing",
                "enum E { A(x), B } fn main() { println(E.Missing(1)); }",
                "enum 'E' has no variant 'Missing'",
            ),
            (
                "uninit_read",
                "fn main() { let x: int; println(x + 1); }",
                "used before being initialized",
            ),
            (
                "uninit_compound",
                "fn main() { let x: int; x += 1; println(x); }",
                "used before being initialized",
            ),
            (
                "uninit_self_assign",
                "fn main() { let x: int; x = x + 1; println(x); }",
                "used before being initialized",
            ),
            (
                "uninit_if_no_else",
                "fn main() { let x: int; if true { x = 1; } println(x); }",
                "used before being initialized",
            ),
            (
                "uninit_if_else_other_branch",
                "fn main() { let x: int; if true { x = 1; } else { println(x); } }",
                "used before being initialized",
            ),
        ];
        for (label, src, needle) in invalid {
            let prog = crate::parser::parse_file(src, Arc::from("bug07.matrix")).unwrap();
            let err = check(&prog, true)
                .err()
                .unwrap_or_else(|| panic!("{label}: expected error '{needle}', got Ok(())"));
            assert!(
                err.message.contains(needle),
                "{label}: expected '{needle}', got: {}",
                err.message
            );
        }

        let valid = [
            (
                "enum_valid",
                "enum E { A, B(x) } fn main() { println(E.A, E.B(1)); }",
            ),
            (
                "deferred_init",
                "fn main() { let x: int; x = 42; println(x + 1); }",
            ),
            (
                "if_else_both_init",
                "fn main() { let x: int; if true { x = 1; } else { x = 2; } println(x); }",
            ),
            ("nullable_uninit", "fn main() { let x: int?; println(x); }"),
            ("unannotated_uninit", "fn main() { let x; println(x); }"),
        ];
        for (label, src) in valid {
            let prog = crate::parser::parse_file(src, Arc::from("bug07_ok.matrix")).unwrap();
            check(&prog, true)
                .unwrap_or_else(|e| panic!("{label} failed unexpectedly: {}", e.message));
        }
    }
}

/// SEM-04 / SEM-03 cross-checks between the three hand-maintained native
/// lists: the semantic allowlist, the runtime registry, and the capability
/// groups.
#[cfg(test)]
mod audit_native_registry_tests {
    use super::{BUILTIN_CONSTRUCTORS, BUILTIN_FUNCTIONS};
    use std::collections::BTreeSet;

    fn runtime_names() -> BTreeSet<&'static str> {
        crate::stdlib::builtin_defs()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    #[test]
    fn semantic_allowlist_matches_runtime_native_registry() {
        let runtime = runtime_names();
        let allow: BTreeSet<&'static str> = BUILTIN_CONSTRUCTORS
            .iter()
            .chain(BUILTIN_FUNCTIONS.iter())
            .copied()
            .collect();
        let missing: Vec<_> = runtime.difference(&allow).copied().collect();
        assert!(
            missing.is_empty(),
            "runtime natives missing from semantic allowlist: {:?}",
            missing
        );
        // The allowlist is intentionally a superset: `BUILTIN_CONSTRUCTORS`
        // are value/opcode constructors rather than registry natives, and the
        // YamOS kernel intrinsics are lowered directly by the AOT backend
        // (`native/ir.rs`) without a runtime `native_defs()` entry.
        const AOT_ONLY: &[&str] = &[
            "cpu_pause",
            "memory_barrier",
            "mmio_read8",
            "mmio_read16",
            "mmio_read32",
            "mmio_read64",
            "mmio_write8",
            "mmio_write16",
            "mmio_write32",
            "mmio_write64",
            "port_in8",
            "port_in16",
            "port_in32",
            "port_out8",
            "port_out16",
            "port_out32",
            "rdmsr",
            "wrmsr",
        ];
        let stale: Vec<_> = allow
            .difference(&runtime)
            .copied()
            .filter(|n| !BUILTIN_CONSTRUCTORS.contains(n) && !AOT_ONLY.contains(n))
            .collect();
        assert!(
            stale.is_empty(),
            "semantic allowlist names with no runtime native: {:?}",
            stale
        );
    }

    #[test]
    fn every_capability_entry_exists_and_internal_io_natives_are_gated() {
        use crate::embed::Capability;
        let runtime = runtime_names();
        let mut gated: BTreeSet<&'static str> = BTreeSet::new();
        for cap in [
            Capability::FileSystem,
            Capability::Process,
            Capability::Network,
            Capability::Environment,
        ] {
            for &name in cap.natives() {
                assert!(
                    runtime.contains(name),
                    "capability {:?} lists '{}' which is not a runtime native",
                    cap,
                    name
                );
                gated.insert(name);
            }
        }
        // GUI natives live in the optional GUI native table rather than the
        // builtin registry, so `Capability::Gui` is validated against that
        // canonical list (audit GUI-02).
        for &name in Capability::Gui.natives() {
            assert!(
                crate::stdlib::GUI_NATIVE_NAMES.contains(&name),
                "capability Gui lists '{}' which is not a GUI native",
                name
            );
        }
        // Pure parsing/formatting internals have no I/O capability to gate;
        // every other `__`-prefixed native must be covered by a capability.
        let pure_internal = ["__multipart_parse", "__multipart_build"];
        let ungated: Vec<_> = runtime
            .iter()
            .filter(|n| n.starts_with("__") && !pure_internal.contains(n) && !gated.contains(*n))
            .copied()
            .collect();
        assert!(
            ungated.is_empty(),
            "internal `__` natives not covered by any capability group: {:?}",
            ungated
        );
    }

    /// `p5_t1`: 4-way parity across Stage-0 runtime registry, Stage-0 semantic
    /// tables, and `selfhost/{semantic,vmc,lower}.matrix` so missing constructors
    /// or natives (such as `BUG-008`) can never silently drift again.
    #[test]
    fn selfhost_builtins_and_constructors_match_stage0_registry() {
        fn extract_quoted_in_block(
            src: &str,
            start_marker: &str,
            end_marker: &str,
        ) -> BTreeSet<String> {
            let start = src
                .find(start_marker)
                .unwrap_or_else(|| panic!("missing marker `{start_marker}`"));
            let rest = &src[start + start_marker.len()..];
            let end = rest.find(end_marker).unwrap_or_else(|| {
                panic!("missing end marker `{end_marker}` after `{start_marker}`")
            });
            let body = &rest[..end];
            let mut out = BTreeSet::new();
            let bytes = body.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    i += 1;
                    let s = i;
                    while i < bytes.len() && bytes[i] != b'"' {
                        i += 1;
                    }
                    out.insert(body[s..i].to_string());
                }
                i += 1;
            }
            out
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let sh_sem = std::fs::read_to_string(root.join("selfhost/semantic.matrix"))
            .expect("read selfhost/semantic.matrix");
        let sh_vmc = std::fs::read_to_string(root.join("selfhost/vmc.matrix"))
            .expect("read selfhost/vmc.matrix");
        let sh_low = std::fs::read_to_string(root.join("selfhost/lower.matrix"))
            .expect("read selfhost/lower.matrix");

        let sh_cons = extract_quoted_in_block(&sh_sem, "const BUILTIN_CONSTRUCTORS = [", "];");
        let sh_vmc_cons = extract_quoted_in_block(&sh_vmc, "let cons = [", "];");
        let sh_low_cons = extract_quoted_in_block(&sh_low, "fn lower_is_constructor(name) {", "}");

        for &c in BUILTIN_CONSTRUCTORS {
            assert!(
                sh_cons.contains(c),
                "constructor '{c}' missing from selfhost/semantic.matrix BUILTIN_CONSTRUCTORS"
            );
            assert!(
                sh_vmc_cons.contains(c),
                "constructor '{c}' missing from selfhost/vmc.matrix is_constructor_name"
            );
            assert!(
                sh_low_cons.contains(c),
                "constructor '{c}' missing from selfhost/lower.matrix lower_is_constructor"
            );
        }

        let mut sh_fns = extract_quoted_in_block(&sh_sem, "const BUILTIN_FUNCTIONS_1 = [", "];");
        sh_fns.extend(extract_quoted_in_block(
            &sh_sem,
            "const BUILTIN_FUNCTIONS_2 = [",
            "];",
        ));
        let runtime = runtime_names();
        let missing_sh: Vec<_> = runtime
            .iter()
            .filter(|&&n| !sh_fns.contains(n) && !sh_cons.contains(n))
            .copied()
            .collect();
        assert!(
            missing_sh.is_empty(),
            "runtime natives missing from selfhost/semantic.matrix: {:?}",
            missing_sh
        );
    }

    #[test]
    fn p3_t1_t2_t3_callable_tuple_and_strict_types_check() {
        use super::{check_file, check_file_with, Externals};
        // p3_t1: callable type annotation accepts matching fn and rejects mismatch.
        let ok_fn = r#"
public fn apply(f: fn(int) -> int, x: int) -> int {
    return f(x);
}
fn main() -> int {
    return apply(fn(n: int) -> int { return n + 1; }, 41);
}
"#;
        let p_ok = crate::parser::parse_file(ok_fn, std::sync::Arc::from("ok_fn.matrix")).unwrap();
        check_file(&p_ok, true, "ok_fn.matrix").expect("matching callable type must check");

        let bad_fn = r#"
public fn apply(f: fn(int) -> int, x: int) -> int {
    return f(x);
}
fn main() -> int {
    return apply(fn(s: string) -> int { return s.len(); }, 41);
}
"#;
        let p_bad =
            crate::parser::parse_file(bad_fn, std::sync::Arc::from("bad_fn.matrix")).unwrap();
        assert!(
            check_file(&p_bad, true, "bad_fn.matrix").is_err(),
            "mismatched callable param type must fail"
        );

        // p3_t2: tuple type annotation + destructuring arity & element type propagation.
        let ok_tup = r#"
public fn make_pair(n: int, s: string) -> (int, string) {
    return tuple(n, s);
}
fn main() -> int {
    let p: (int, string) = make_pair(7, "hi");
    let (n, s) = p;
    return n + s.len();
}
"#;
        let p_tok =
            crate::parser::parse_file(ok_tup, std::sync::Arc::from("ok_tup.matrix")).unwrap();
        check_file(&p_tok, true, "ok_tup.matrix").expect("matching tuple type must check");

        let bad_tup_arity = r#"
fn main() {
    let p: (int, string) = tuple(1, "a");
    let (a, b, c) = p;
    print(a, b, c);
}
"#;
        let p_tba =
            crate::parser::parse_file(bad_tup_arity, std::sync::Arc::from("bad_tup.matrix"))
                .unwrap();
        assert!(
            check_file(&p_tba, true, "bad_tup.matrix").is_err(),
            "wrong tuple destructuring arity must fail"
        );

        let bad_tup_elem = r#"
fn main() {
    let p: (int, string) = tuple(1, 2);
    print(p);
}
"#;
        let p_tbe =
            crate::parser::parse_file(bad_tup_elem, std::sync::Arc::from("bad_tup_el.matrix"))
                .unwrap();
        assert!(
            check_file(&p_tbe, true, "bad_tup_el.matrix").is_err(),
            "tuple element mismatch must fail"
        );

        // p3_t3: @strict rejects untyped or `any` public declarations, accepts typed ones,
        // and non-strict files keep gradual typing behavior.
        let strict_bad = r#"
@strict
public fn add(a, b: int) -> int {
    return a + b;
}
"#;
        let p_sb = crate::parser::parse_file(strict_bad, std::sync::Arc::from("strict_bad.matrix"))
            .unwrap();
        assert!(
            check_file(&p_sb, false, "strict_bad.matrix").is_err(),
            "@strict must reject untyped public param"
        );

        let strict_any = r#"
@strict
public let x: any = 1;
"#;
        let p_sa = crate::parser::parse_file(strict_any, std::sync::Arc::from("strict_any.matrix"))
            .unwrap();
        assert!(
            check_file(&p_sa, false, "strict_any.matrix").is_err(),
            "@strict must reject `any` public binding"
        );

        let non_strict = r#"
public fn add(a, b) {
    return a + b;
}
"#;
        let p_ns = crate::parser::parse_file(non_strict, std::sync::Arc::from("non_strict.matrix"))
            .unwrap();
        check_file(&p_ns, false, "non_strict.matrix").expect("non-strict file must remain gradual");
        let ext = Externals {
            strict_types: true,
            ..Default::default()
        };
        assert!(
            check_file_with(&p_ns, false, "non_strict.matrix", &ext).is_err(),
            "--strict-types flag must reject untyped public decl"
        );

        let strict_ok = r#"
@strict
public const VERSION: string = "1.7.5";
public class Box {
    public let val: int;
    public fn new(v: int) { self.val = v; }
    public fn get(self) -> int { return self.val; }
}
public fn add(a: int, b: int) -> int {
    return a + b;
}
"#;
        let p_so =
            crate::parser::parse_file(strict_ok, std::sync::Arc::from("strict_ok.matrix")).unwrap();
        check_file(&p_so, false, "strict_ok.matrix").expect("fully typed @strict must pass");

        let strict_no_ret = r#"
@strict
public fn add(a: int, b: int) {
    return a + b;
}
"#;
        let p_snr =
            crate::parser::parse_file(strict_no_ret, std::sync::Arc::from("strict_noret.matrix"))
                .unwrap();
        assert!(
            check_file(&p_snr, false, "strict_noret.matrix").is_err(),
            "@strict must reject missing return type on public fn"
        );
    }
}
