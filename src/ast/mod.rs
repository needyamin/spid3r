//! Abstract syntax tree. Every expression carries its own span so runtime
//! errors can point at source.

use crate::diagnostics::Span;

#[derive(Clone, Debug)]
pub struct Program {
    pub stmts: Vec<Stmt>,
    /// True when the source file carries a top-level `@strict` directive
    /// (`p3_t3`), requiring explicit non-`any` type annotations on public APIs.
    pub strict_types: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vis {
    Public,
    Private,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: String,
    pub ty: Option<Box<TypeExpr>>,
    /// A constant default value (`b = 10`), validated by the semantic checker
    /// (literals only, trailing-only parameters). `None` = required parameter.
    pub default: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct TypeExpr {
    pub name: String,
    /// Generic type arguments (`list<int>`, `map<string, int>`, `result<int, string>`).
    pub args: Vec<TypeExpr>,
    pub nullable: bool,
    pub union: Vec<TypeExpr>,
    pub span: Span,
}

/// A function: named declaration, method, constructor (`name == Some("new")`),
/// or anonymous literal (`name == None`).
#[derive(Clone, Debug)]
pub struct FnProto {
    pub vis: Vis,
    pub is_async: bool,
    /// `extern fn name(a: int) -> int;` — a C function the AOT backend links
    /// against. It has no body; the tree and VM backends reject it outright.
    pub is_extern: bool,
    /// `extern fn printf(fmt: string, ...) -> int;` — C varargs (`...` trailing).
    pub is_variadic: bool,
    pub name: Option<String>,
    pub params: Vec<Param>,
    pub ret: Option<Box<TypeExpr>>,
    /// Generic parameter names (`fn first<T>(xs)`).
    pub type_params: Vec<String>,
    /// Optional constraint bounds parallel to `type_params` (`<T: Comparable>`).
    pub type_bounds: Vec<Option<String>>,
    pub body: Block,
    pub span: Span,
}

impl FnProto {
    /// The smallest accepted argument count: required parameters only. With
    /// constant defaults (parser-enforced trailing-only), every parameter
    /// after the last required one may be omitted at a call site.
    pub fn min_arity(&self) -> usize {
        self.params.iter().filter(|p| p.default.is_none()).count()
    }
}

/// A variant of an [`EnumDecl`]: a name plus its payload field names.
#[derive(Clone, Debug)]
pub struct VariantDecl {
    pub name: String,
    /// Empty for a nullary variant (`Empty()`).
    pub fields: Vec<String>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct EnumDecl {
    /// `public` marks the enum's constructors as module exports.
    pub vis: Vis,
    pub name: String,
    /// Compile-time `@derive(...)` trait names (`Eq`, `Display`, `Json`).
    pub derives: Vec<String>,
    pub variants: Vec<VariantDecl>,
    pub span: Span,
}

/// One arm's pattern.
#[derive(Clone, Debug)]
pub enum Pattern {
    /// `_`
    Wild,
    /// `x` — matches anything and binds it.
    Bind(String),
    /// A literal: `1`, `"s"`, `true`, `null`.
    Literal(Expr),
    /// `Circle(r)` / `Empty()` — matches the tag, then the sub-patterns.
    Variant {
        name: String,
        args: Vec<Pattern>,
        span: Span,
    },
    /// `[a, b, ...rest]` — matches a list/tuple element-by-element.
    List {
        elems: Vec<Pattern>,
        rest: Option<String>,
        span: Span,
    },
    /// `{name, age: a}` — matches a map by keys.
    Map {
        entries: Vec<(String, Pattern)>,
        span: Span,
    },
    /// `p1 | p2` — matches if any alternative succeeds.
    Or { alts: Vec<Pattern>, span: Span },
    /// `lo..hi` — matches a numeric value `lo <= v && v < hi`.
    Range {
        lo: Box<Expr>,
        hi: Box<Expr>,
        span: Span,
    },
    /// `name @ pat` — binds the matched value while checking `pat`.
    At {
        name: String,
        pat: Box<Pattern>,
        span: Span,
    },
}

impl Pattern {
    pub fn span(&self) -> Span {
        match self {
            Pattern::Wild => Span::new(std::sync::Arc::from("<match>"), 0, 0, 0),
            Pattern::Bind(_) => Span::new(std::sync::Arc::from("<match>"), 0, 0, 0),
            Pattern::Literal(e) => e.span().clone(),
            Pattern::Variant { span, .. }
            | Pattern::List { span, .. }
            | Pattern::Map { span, .. }
            | Pattern::Or { span, .. }
            | Pattern::Range { span, .. }
            | Pattern::At { span, .. } => span.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MatchArm {
    pub pattern: Pattern,
    /// `if (cond)` — a guard; a failed guard falls through to the next arm.
    pub guard: Option<Expr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct FieldDecl {
    pub name: String,
    pub vis: Vis,
    pub ty: Option<TypeExpr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct ClassDecl {
    /// `public` marks the class as a module export; `private` is the default.
    pub vis: Vis,
    pub name: String,
    /// `abstract class C` - cannot be instantiated directly.
    pub is_abstract: bool,
    /// Names of methods declared `abstract fn m(...);` in this class. A
    /// concrete subclass must implement them (the checker enforces it).
    pub abstracts: Vec<String>,
    pub parent: Option<String>,
    pub interfaces: Vec<String>,
    /// Generic parameter names (`class Box<T>`). See `FnProto`.
    pub type_params: Vec<String>,
    /// Optional constraint bounds parallel to `type_params`.
    pub type_bounds: Vec<Option<String>>,
    /// Compile-time `@derive(...)` trait names (`Eq`, `Display`, `Json`).
    pub derives: Vec<String>,
    pub fields: Vec<FieldDecl>,
    pub methods: Vec<FnProto>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct TypeAliasDecl {
    pub vis: Vis,
    pub name: String,
    pub type_params: Vec<String>,
    pub target: TypeExpr,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct InterfaceDecl {
    /// `public` marks the interface as a module export; `private` is the default.
    pub vis: Vis,
    pub name: String,
    /// Method signatures: name, params, return type. No bodies.
    pub methods: Vec<(String, Vec<Param>, Option<TypeExpr>, Span)>,
    /// Optional default method implementations declared with a `{ ... }` body.
    pub default_methods: Vec<FnProto>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct CatchClause {
    pub name: String,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Import {
        path: String,
        alias: Option<String>,
        span: Span,
    },
    Fn(Box<FnProto>),
    Class(Box<ClassDecl>),
    Interface(Box<InterfaceDecl>),
    TypeAlias(Box<TypeAliasDecl>),
    /// `enum Shape { Empty, Circle(radius), Rect(w, h) }`
    ///
    /// A sum type: the variants are the constructors. `crate::lower` turns the
    /// declaration into one constructor function per variant (a map with a
    /// `__tag` key), so construction is an ordinary call and needs no engine
    /// support.
    Enum(Box<EnumDecl>),
    Let {
        /// `public` marks the binding as a module export.
        vis: Vis,
        name: String,
        ty: Option<Box<TypeExpr>>,
        value: Option<Expr>,
        span: Span,
    },
    Const {
        /// `public` marks the binding as a module export.
        vis: Vis,
        name: String,
        ty: Option<Box<TypeExpr>>,
        value: Expr,
        span: Span,
    },
    /// `let (a, b) = expr;` — bind the elements of a list/tuple.
    ///
    /// Lowered to one `let` per name with a shared temporary, so no backend
    /// needs to know about it.
    LetTuple {
        vis: Vis,
        names: Vec<String>,
        value: Expr,
        span: Span,
    },
    /// `let [head, ...tail] = expr;` / `let {name, age} = expr;` —
    /// destructuring bind using a structural `Pattern`. Lowered to ordinary
    /// statements before execution.
    LetPat {
        vis: Vis,
        pattern: Pattern,
        value: Expr,
        span: Span,
    },
    If {
        cond: Box<Expr>,
        then: Box<Block>,
        elifs: Vec<(Expr, Block)>,
        els: Option<Box<Block>>,
        span: Span,
    },
    While {
        label: Option<String>,
        cond: Box<Expr>,
        body: Box<Block>,
        span: Span,
    },
    ForIn {
        label: Option<String>,
        var: String,
        /// `for (k, v) in map` — the value for each key. Lowered to a lookup in
        /// the body, so the engines still only see a one-variable loop.
        var2: Option<String>,
        iter: Box<Expr>,
        body: Box<Block>,
        span: Span,
    },
    ForC {
        label: Option<String>,
        init: Box<Stmt>,
        cond: Box<Expr>,
        post: Box<Expr>,
        body: Box<Block>,
        span: Span,
    },
    Return {
        value: Option<Expr>,
        span: Span,
    },
    Break {
        label: Option<String>,
        span: Span,
    },
    Continue {
        label: Option<String>,
        span: Span,
    },
    Block(Block),
    Expr(Expr),
    Spawn {
        callable: Expr,
        span: Span,
    },
    /// `yield expr;` - emits one value from a generator. `crate::lower`
    /// rewrites the enclosing function into the stdlib/gen.matrix form, so no
    /// backend ever sees this node.
    Yield {
        value: Box<Expr>,
        span: Span,
    },
    Try {
        body: Box<Block>,
        catch: Option<Box<CatchClause>>,
        finally: Option<Box<Block>>,
        span: Span,
    },
    Throw {
        value: Expr,
        span: Span,
    },
    /// `defer <stmt>;` — lowered to LIFO `try`/`finally` cleanup at scope exit.
    Defer {
        body: Box<Stmt>,
        span: Span,
    },
}

impl Stmt {
    pub fn span(&self) -> &Span {
        match self {
            Stmt::Import { span, .. }
            | Stmt::Let { span, .. }
            | Stmt::Const { span, .. }
            | Stmt::If { span, .. }
            | Stmt::While { span, .. }
            | Stmt::ForIn { span, .. }
            | Stmt::LetTuple { span, .. }
            | Stmt::LetPat { span, .. }
            | Stmt::ForC { span, .. }
            | Stmt::Return { span, .. }
            | Stmt::Break { span, .. }
            | Stmt::Continue { span, .. }
            | Stmt::Spawn { span, .. }
            | Stmt::Yield { span, .. }
            | Stmt::Try { span, .. }
            | Stmt::Throw { span, .. }
            | Stmt::Defer { span, .. } => span,
            Stmt::Fn(f) => &f.span,
            Stmt::Class(c) => &c.span,
            Stmt::Interface(i) => &i.span,
            Stmt::TypeAlias(t) => &t.span,
            Stmt::Enum(e) => &e.span,
            Stmt::Block(b) => &b.span,
            Stmt::Expr(e) => e.span(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Expr {
    Int(i64, Span),
    Float(f64, Span),
    Str(String, Span),
    Bool(bool, Span),
    Null(Span),
    Ident(String, Span),
    List(Vec<Expr>, Span),
    Fn(Box<FnProto>),
    Unary {
        op: UnOp,
        expr: Box<Expr>,
        span: Span,
    },
    Binary {
        op: BinOp,
        l: Box<Expr>,
        r: Box<Expr>,
        span: Span,
    },
    Logical {
        op: LogOp,
        l: Box<Expr>,
        r: Box<Expr>,
        span: Span,
    },
    Assign {
        target: Box<Expr>,
        op: AssignOp,
        value: Box<Expr>,
        span: Span,
    },
    Call {
        callee: Box<Expr>,
        type_args: Vec<TypeExpr>,
        args: Vec<Expr>,
        span: Span,
    },
    Method {
        object: Box<Expr>,
        name: String,
        args: Vec<Expr>,
        span: Span,
    },
    Index {
        object: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },
    Field {
        object: Box<Expr>,
        name: String,
        span: Span,
    },
    New {
        class: String,
        type_args: Vec<TypeExpr>,
        args: Vec<Expr>,
        span: Span,
    },
    Await(Box<Expr>, Span),
    /// A named call argument (`name: value`), legal only inside a call's
    /// argument list. `crate::lower` reorders calls into positional form
    /// against the callee's declared parameters, so engines never see it.
    NamedArg {
        name: String,
        value: Box<Expr>,
        span: Span,
    },
    Spawn {
        callable: Box<Expr>,
        span: Span,
    },
    /// `super` — a reference to the parent class. It is only meaningful as the
    /// callee of a call (`super(args)` — the parent constructor) or as the
    /// receiver of a method call (`super.m(args)` — the parent implementation
    /// of `m`).
    ///
    /// `crate::lower` rewrites both forms into [`Expr::SuperCall`], which
    /// carries the parent class name; the backends only ever see that form.
    Super {
        span: Span,
    },
    /// A resolved `super` call: the parent class's constructor
    /// (`method` is `None`) or one of its methods. Produced by `crate::lower`
    /// from [`Expr::Super`].
    SuperCall {
        /// The parent class name (resolved from the enclosing class's
        /// `extends` clause while lowering).
        parent: String,
        /// The parent method to call; `None` calls the parent constructor.
        method: Option<String>,
        args: Vec<Expr>,
        span: Span,
    },

    // ------------------------------------------------------- surface-only nodes
    //
    // These three cannot be executed by any backend: `crate::lower` rewrites
    // them into a temp plus statements before a backend sees them. They exist as
    // AST nodes only so the checker can report real errors (an unknown field, a
    // branch with no value) against the source the user wrote.
    /// `if (c) { a } else { b }` in value position. Both branches must end with
    /// an expression; the missing `else` yields `null`.
    If {
        cond: Box<Expr>,
        then: Box<Block>,
        els: Option<Box<Block>>,
        span: Span,
    },
    /// `obj?.field` — `null` when `obj` is `null`, otherwise `obj.field`.
    OptField {
        object: Box<Expr>,
        name: String,
        span: Span,
    },
    /// `a ?? b` — `b` is evaluated only when `a` is `null`.
    Coalesce {
        l: Box<Expr>,
        r: Box<Expr>,
        span: Span,
    },
    /// `expr?` — propagate a failure. If the value is `none`/`err`, return it
    /// from the enclosing function; otherwise yield the payload.
    Propagate(Box<Expr>, Span),
    /// `match (value) { Pattern => body, … }` in value position. Arms are tried
    /// top to bottom; the first whose pattern (and guard) succeeds wins.
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
        span: Span,
    },
    /// `try <expr> catch <fallback>` / `try <expr> catch (e) <fallback>`.
    Try {
        expr: Box<Expr>,
        catch_var: Option<String>,
        fallback: Box<Expr>,
        span: Span,
    },
}

impl Expr {
    pub fn span(&self) -> &Span {
        match self {
            Expr::Int(_, s)
            | Expr::Float(_, s)
            | Expr::Str(_, s)
            | Expr::Bool(_, s)
            | Expr::Null(s)
            | Expr::Ident(_, s)
            | Expr::List(_, s)
            | Expr::Super { span: s }
            | Expr::Await(_, s)
            | Expr::NamedArg { span: s, .. } => s,
            Expr::Unary { span, .. }
            | Expr::Binary { span, .. }
            | Expr::Logical { span, .. }
            | Expr::Assign { span, .. }
            | Expr::Call { span, .. }
            | Expr::Method { span, .. }
            | Expr::Index { span, .. }
            | Expr::Field { span, .. }
            | Expr::New { span, .. }
            | Expr::Spawn { span, .. }
            | Expr::If { span, .. }
            | Expr::OptField { span, .. }
            | Expr::Coalesce { span, .. }
            | Expr::Match { span, .. }
            | Expr::Try { span, .. }
            | Expr::SuperCall { span, .. } => span,
            Expr::Propagate(_, span) => span,
            Expr::Fn(f) => &f.span,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogOp {
    And,
    Or,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
    ModAssign,
}
