//! Diagnostics: spans, phases, and the single error type every phase returns.

use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, OnceLock, RwLock};

/// Compact 4-byte interned source-file reference (`SRV-PERF1`).
///
/// Shrinks `Span` from 32 bytes (`Arc<str>` fat pointer + 3 × `u32`) to 16
/// bytes (`Copy`), eliminating atomic refcount traffic across millions of
/// tokens and AST nodes while preserving `&str` deref and `Display`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FileRef(u32);

struct FileInterner {
    by_id: Vec<&'static str>,
    by_name: HashMap<&'static str, u32>,
}

fn file_interner() -> &'static RwLock<FileInterner> {
    static INTERNER: OnceLock<RwLock<FileInterner>> = OnceLock::new();
    INTERNER.get_or_init(|| {
        let mut by_name = HashMap::new();
        by_name.insert("", 0u32);
        RwLock::new(FileInterner {
            by_id: vec![""],
            by_name,
        })
    })
}

impl FileRef {
    pub fn intern(name: &str) -> Self {
        if name.is_empty() {
            return FileRef(0);
        }
        let lock = file_interner();
        if let Ok(r) = lock.read() {
            if let Some(&id) = r.by_name.get(name) {
                return FileRef(id);
            }
        }
        let mut w = lock.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = w.by_name.get(name) {
            return FileRef(id);
        }
        let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
        let id = w.by_id.len() as u32;
        w.by_id.push(leaked);
        w.by_name.insert(leaked, id);
        FileRef(id)
    }

    #[inline]
    pub fn as_str(self) -> &'static str {
        if self.0 == 0 {
            return "";
        }
        let r = file_interner().read().unwrap_or_else(|e| e.into_inner());
        r.by_id.get(self.0 as usize).copied().unwrap_or("")
    }
}

impl Deref for FileRef {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for FileRef {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for FileRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for FileRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<&str> for FileRef {
    fn from(s: &str) -> Self {
        FileRef::intern(s)
    }
}

impl From<String> for FileRef {
    fn from(s: String) -> Self {
        FileRef::intern(&s)
    }
}

impl From<Arc<str>> for FileRef {
    fn from(s: Arc<str>) -> Self {
        FileRef::intern(&s)
    }
}

impl From<&Arc<str>> for FileRef {
    fn from(s: &Arc<str>) -> Self {
        FileRef::intern(s)
    }
}

impl PartialEq<str> for FileRef {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for FileRef {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for FileRef {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

/// A location in a source file. `col` and `len` are measured in **characters**
/// (not bytes), so a caret lands on the right glyph on a line containing
/// non-ASCII text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub file: FileRef,
    pub line: u32,
    pub col: u32,
    pub len: u32,
}

impl Span {
    pub fn new(file: impl Into<FileRef>, line: u32, col: u32, len: u32) -> Self {
        Span {
            file: file.into(),
            line,
            col,
            len,
        }
    }

    /// End line of this span (1-based).
    pub fn end_line(&self) -> u32 {
        self.line
    }

    /// End column of this span (1-based, exclusive: `col + len`).
    pub fn end_col(&self) -> u32 {
        self.col.saturating_add(self.len)
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.file, self.line, self.col)
    }
}

/// Which compiler phase produced a diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Lexer,
    Parser,
    Semantic,
    Runtime,
    Vm,
    /// Bad command-line usage: exits with code 2, not 1.
    Usage,
    /// Native AOT compilation and link phase.
    Build,
    /// Corrupted runtime artifact / failed SEC-B integrity verification (exit 4).
    Corrupt,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Lexer => "lexer",
            Phase::Parser => "parser",
            Phase::Semantic => "semantic",
            Phase::Runtime => "runtime",
            Phase::Vm => "vm",
            Phase::Usage => "usage",
            Phase::Build => "build",
            Phase::Corrupt => "corrupt",
        }
    }
}

/// One frame of a runtime call stack, used for error traces.
#[derive(Clone, Debug)]
pub struct TraceFrame {
    /// The function's name; `None` for the top-level script.
    pub func: Option<String>,
    /// Where execution was inside that function when the error was raised.
    pub span: Span,
}

impl fmt::Display for TraceFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.func {
            Some(name) => write!(f, "{} ({})", name, self.span),
            None => write!(f, "<script> ({})", self.span),
        }
    }
}

/// How serious a diagnostic is. A warning never fails a build unless
/// `--deny-warnings` is passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Severity {
    #[default]
    Error,
    Warning,
}

/// Which lint produced a warning, so `--allow <name>` can silence one without
/// silencing the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Lint {
    #[default]
    None,
    UnusedVariable,
    UnusedParameter,
    UnusedImport,
    UnreachableCode,
    BitwiseXorLiteral,
    BuiltinShadow,
    VoidMethodResult,
    ResultInString,
    SharedMutableCapture,
    UnsanitizedLogOutput,
    MutexWithTypeMismatch,
    UnhoistedLoopWork,
}

impl Lint {
    /// The name used on the command line (`--allow unused-variable`).
    pub fn as_str(self) -> &'static str {
        match self {
            Lint::None => "",
            Lint::UnusedVariable => "unused-variable",
            Lint::UnusedParameter => "unused-parameter",
            Lint::UnusedImport => "unused-import",
            Lint::UnreachableCode => "unreachable-code",
            Lint::BitwiseXorLiteral => "bitwise-xor-literal",
            Lint::BuiltinShadow => "builtin-shadow",
            Lint::VoidMethodResult => "void-method-result",
            Lint::ResultInString => "result-in-string",
            Lint::SharedMutableCapture => "shared-mutable-capture",
            Lint::UnsanitizedLogOutput => "unsanitized-log-output",
            Lint::MutexWithTypeMismatch => "mutex-with-type-mismatch",
            Lint::UnhoistedLoopWork => "unhoisted-loop-work",
        }
    }
}

/// A Spid3r diagnostic: an error, or a warning from a lint. Ordinary user errors
/// are values of this type; the Rust host never panics because of user code.
#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub phase: Phase,
    /// `Error` unless a lint produced this. It fits in the padding after
    /// `phase`, so the struct does not grow — which matters because it sits in
    /// every `Result` (see `extras`).
    pub severity: Severity,
    /// Which lint produced this, if any.
    pub lint: Lint,
    pub message: String,
    pub span: Option<Span>,
    /// The value a user `throw`ed, when the error came from user code.
    pub thrown: Option<crate::value::Value>,
    /// Runtime call stack at the point the error was raised, most recent
    /// frame first (empty for compile-time diagnostics).
    pub trace: Vec<TraceFrame>,
    /// Help and notes, boxed.
    ///
    /// `Diagnostic` sits in every `Result`, including the recursive bytecode
    /// serializer/deserializer, where its size is multiplied by the nesting
    /// depth. Two inline fields (48 bytes) pushed a 200-level case over a 2 MB
    /// test-thread stack; one boxed pointer does not.
    pub extras: Option<Box<DiagnosticExtras>>,
}

/// A secondary source span attached to a diagnostic (e.g. `"first declared here"`
/// or `"'foo' defined here"` on a redefinition, arity, or type mismatch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecondaryLabel {
    pub span: Span,
    pub message: String,
}

/// A machine-applicable quick-fix edit attached to a diagnostic (surfaced by
/// `--error-format=json` and LSP `textDocument/codeAction`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixIt {
    pub title: String,
    pub span: Span,
    pub replacement: String,
}

/// The optional, rarely-present parts of a [`Diagnostic`].
#[derive(Clone, Debug, Default)]
pub struct DiagnosticExtras {
    /// Optional explicit error code (e.g. `"E1027"`). When set, `render_with`
    /// includes it in the header as `error[E1027][parser]: …`.
    pub code: Option<String>,
    /// An actionable suggestion, rendered as `= help: …`.
    pub help: Option<String>,
    /// Extra context, rendered as `= note: …`.
    pub notes: Vec<String>,
    /// Secondary labeled source locations (e.g. declaration sites).
    pub labels: Vec<SecondaryLabel>,
    /// Optional machine-applicable fix-it replacement.
    pub fix: Option<FixIt>,
}

impl Diagnostic {
    pub fn new(phase: Phase, message: impl Into<String>) -> Self {
        Diagnostic {
            phase,
            severity: Severity::Error,
            lint: Lint::None,
            message: message.into(),
            span: None,
            thrown: None,
            trace: Vec::new(),
            extras: None,
        }
    }

    pub fn at(phase: Phase, span: Span, message: impl Into<String>) -> Self {
        Diagnostic {
            phase,
            severity: Severity::Error,
            lint: Lint::None,
            message: message.into(),
            span: Some(span),
            thrown: None,
            trace: Vec::new(),
            extras: None,
        }
    }

    /// A lint warning: never fails the build unless the caller says so.
    pub fn warning(lint: Lint, span: Span, message: impl Into<String>) -> Self {
        Diagnostic {
            phase: Phase::Semantic,
            severity: Severity::Warning,
            lint,
            message: message.into(),
            span: Some(span),
            thrown: None,
            trace: Vec::new(),
            extras: None,
        }
    }

    pub fn is_warning(&self) -> bool {
        self.severity == Severity::Warning
    }

    pub fn with_span(mut self, span: Span) -> Self {
        self.span = Some(span);
        self
    }

    /// Attach a runtime call stack (most recent frame first).
    pub fn with_trace(mut self, trace: Vec<TraceFrame>) -> Self {
        self.trace = trace;
        self
    }

    fn extras_mut(&mut self) -> &mut DiagnosticExtras {
        self.extras
            .get_or_insert_with(|| Box::new(DiagnosticExtras::default()))
    }

    /// Attach an explicit `E1xxx` error code (`error[E1027][parser]: …`).
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.extras_mut().code = Some(code.into());
        self
    }

    /// Explicit error code if attached via [`Diagnostic::with_code`].
    pub fn explicit_code(&self) -> Option<&str> {
        self.extras.as_ref().and_then(|e| e.code.as_deref())
    }

    /// Canonical `E1xxx` diagnostic code for this phase/diagnostic.
    pub fn code(&self) -> &str {
        if let Some(c) = self.explicit_code() {
            return c;
        }
        match self.phase {
            Phase::Lexer => {
                if self.message.contains("unterminated string") {
                    "E1101"
                } else if self.message.contains("unterminated block comment") {
                    "E1102"
                } else {
                    "E1100"
                }
            }
            Phase::Parser => {
                if self.message.contains("unterminated block") {
                    "E1021"
                } else if self.message.contains("expected an expression") {
                    "E1022"
                } else if self.message.contains("expected an identifier") {
                    "E1023"
                } else if self.message.contains("decorator must precede") {
                    "E1024"
                } else if self.message.contains("import must appear before") {
                    "E1025"
                } else {
                    "E1027"
                }
            }
            Phase::Semantic => match self.lint {
                Lint::UnusedVariable => "E1391",
                Lint::UnusedParameter => "E1392",
                Lint::UnusedImport => "E1393",
                Lint::UnreachableCode => "E1394",
                Lint::BitwiseXorLiteral => "E1395",
                Lint::BuiltinShadow => "E1396",
                Lint::VoidMethodResult => "E1397",
                Lint::ResultInString => "E1398",
                Lint::SharedMutableCapture => "E1399",
                Lint::UnsanitizedLogOutput => "E1400",
                Lint::MutexWithTypeMismatch => "E1401",
                Lint::UnhoistedLoopWork => "E1402",
                Lint::None => {
                    if self.message.contains("unknown name") {
                        "E1301"
                    } else if self.message.contains("type mismatch") {
                        "E1302"
                    } else if self.message.contains("not exhaustive") {
                        "E1303"
                    } else if self.message.contains("unknown type") {
                        "E1304"
                    } else {
                        "E1300"
                    }
                }
            },
            Phase::Runtime => "E1400",
            Phase::Vm => "E1500",
            Phase::Usage => "E1600",
            Phase::Build => "E1700",
            Phase::Corrupt => "E1800",
        }
    }

    /// Attach an actionable suggestion (`= help: …`).
    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.extras_mut().help = Some(help.into());
        self
    }

    /// Attach extra context (`= note: …`).
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.extras_mut().notes.push(note.into());
        self
    }

    /// Attach a secondary labeled span (e.g. `"first declared here"`).
    pub fn with_label(mut self, span: Span, message: impl Into<String>) -> Self {
        self.extras_mut().labels.push(SecondaryLabel {
            span,
            message: message.into(),
        });
        self
    }

    /// Attach a machine-applicable quick-fix replacement.
    pub fn with_fix(
        mut self,
        title: impl Into<String>,
        span: Span,
        replacement: impl Into<String>,
    ) -> Self {
        self.extras_mut().fix = Some(FixIt {
            title: title.into(),
            span,
            replacement: replacement.into(),
        });
        self
    }

    /// The `= help:` line, if any.
    pub fn help(&self) -> Option<&str> {
        self.extras.as_ref().and_then(|e| e.help.as_deref())
    }

    /// The `= note:` lines.
    pub fn notes(&self) -> &[String] {
        match &self.extras {
            Some(e) => &e.notes,
            None => &[],
        }
    }

    /// Secondary labeled source spans, if any.
    pub fn labels(&self) -> &[SecondaryLabel] {
        match &self.extras {
            Some(e) => &e.labels,
            None => &[],
        }
    }

    /// Machine-applicable quick-fix edit, if any.
    pub fn fix(&self) -> Option<&FixIt> {
        self.extras.as_ref().and_then(|e| e.fix.as_ref())
    }

    /// Render the diagnostic the way the CLI prints it: message, `-->` line,
    /// a source snippet with a caret, then any help/notes, then the trace.
    ///
    /// The snippet needs the source text. It is read from the span's file when
    /// that file can still be read (the normal case for `spid3r check`/`run`);
    /// if it cannot — an in-memory source, a deleted file, a `<test>` span — the
    /// output falls back to the plain form instead of guessing.
    pub fn render(&self) -> String {
        self.render_with(None)
    }

    /// Render for terminal stderr: uses ANSI colors when stderr is an
    /// interactive TTY and `NO_COLOR` is not set (CI and piped commands stay
    /// plain-text).
    pub fn render_stderr(&self) -> String {
        self.render_ansi(None, should_color_stderr())
    }

    /// Render for stderr using pre-split lines of `file_path` so rendering many
    /// diagnostics for one file is O(1) per diagnostic with zero disk re-reads (N-3).
    pub fn render_stderr_with_lines(&self, file_path: &str, lines: &[&str]) -> String {
        let color = should_color_stderr();
        let force_code = self.explicit_code().is_some()
            || std::env::var_os("SPID3R_ERROR_CODES").is_some_and(|v| v != "0");
        let restrict_file_quote =
            crate::stdlib::sandbox_armed() || crate::stdlib::fs_policy::policy().deny_filesystem;
        if restrict_file_quote {
            return self.render_full_with_line(None, color, force_code);
        }
        let cached_line = self.span.as_ref().and_then(|sp| {
            if sp.file.as_ref() == file_path && sp.line > 0 {
                lines.get((sp.line as usize) - 1).copied()
            } else {
                None
            }
        });
        if cached_line.is_some() {
            self.render_full_with_line(cached_line, color, force_code)
        } else {
            self.render_full(None, color, force_code)
        }
    }

    /// Like [`Diagnostic::render`], always including the `[E1xxx]` code in the
    /// header (`error[E1027][parser]: …`).
    pub fn render_coded(&self, source: Option<&str>) -> String {
        self.render_full(source, false, true)
    }

    /// Like [`Diagnostic::render`], with the source supplied by the caller
    /// (used by the embedding API and the WASM bridge, which have no file).
    pub fn render_with(&self, source: Option<&str>) -> String {
        let force_code = self.explicit_code().is_some()
            || std::env::var_os("SPID3R_ERROR_CODES").is_some_and(|v| v != "0");
        self.render_full(source, false, force_code)
    }

    /// Render with optional ANSI color codes (respecting `NO_COLOR` when called
    /// via [`Diagnostic::render_stderr`]).
    pub fn render_ansi(&self, source: Option<&str>, color: bool) -> String {
        let force_code = self.explicit_code().is_some()
            || std::env::var_os("SPID3R_ERROR_CODES").is_some_and(|v| v != "0");
        self.render_full(source, color, force_code)
    }

    fn render_full_with_line(&self, line: Option<&str>, color: bool, show_code: bool) -> String {
        let mut out = String::new();
        let kind = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let header = if show_code {
            format!("{}[{}][{}]", kind, self.code(), self.phase.as_str())
        } else {
            format!("{}[{}]", kind, self.phase.as_str())
        };
        if color {
            let ansi = match self.severity {
                Severity::Error => "\x1b[1;31m",
                Severity::Warning => "\x1b[1;33m",
            };
            out.push_str(&format!("{}{}\x1b[0m: {}", ansi, header, self.message));
        } else {
            out.push_str(&format!("{}: {}", header, self.message));
        }
        if let Some(v) = &self.thrown {
            out.push_str(&format!(" (thrown: {})", crate::value::display_value(v)));
        }
        let Some(span) = &self.span else {
            self.push_footer(&mut out);
            return out;
        };
        if color {
            out.push_str(&format!("\n  \x1b[1;34m-->\x1b[0m {}", span));
        } else {
            out.push_str(&format!("\n  --> {}", span));
        }
        if let Some(l) = line {
            if let Some(snippet) = snippet_for_line(l, span) {
                out.push_str(&snippet);
            }
        }
        self.push_footer(&mut out);
        out
    }

    fn render_full(&self, source: Option<&str>, color: bool, show_code: bool) -> String {
        let mut out = String::new();
        let kind = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let header = if show_code {
            format!("{}[{}][{}]", kind, self.code(), self.phase.as_str())
        } else {
            format!("{}[{}]", kind, self.phase.as_str())
        };
        if color {
            let ansi = match self.severity {
                Severity::Error => "\x1b[1;31m",
                Severity::Warning => "\x1b[1;33m",
            };
            out.push_str(&format!("{}{}\x1b[0m: {}", ansi, header, self.message));
        } else {
            out.push_str(&format!("{}: {}", header, self.message));
        }
        if let Some(v) = &self.thrown {
            out.push_str(&format!(" (thrown: {})", crate::value::display_value(v)));
        }
        let Some(span) = &self.span else {
            self.push_footer(&mut out);
            return out;
        };
        if color {
            out.push_str(&format!("\n  \x1b[1;34m-->\x1b[0m {}", span));
        } else {
            out.push_str(&format!("\n  --> {}", span));
        }

        let owned;
        let restrict_file_quote =
            crate::stdlib::sandbox_armed() || crate::stdlib::fs_policy::policy().deny_filesystem;
        let text = match source {
            Some(s) => Some(s),
            None if restrict_file_quote => None,
            None => {
                owned = std::fs::read_to_string(&*span.file).ok();
                owned.as_deref()
            }
        };
        if let Some(text) = text {
            if let Some(snippet) = snippet_for(text, span) {
                out.push_str(&snippet);
            }
        }
        self.push_footer(&mut out);
        out
    }

    fn push_footer(&self, out: &mut String) {
        for lbl in self.labels() {
            out.push_str(&format!("\n  --> {} ({})", lbl.span, lbl.message));
        }
        for n in self.notes() {
            out.push_str(&format!("\n  = note: {}", n));
        }
        if let Some(h) = self.help() {
            out.push_str(&format!("\n  = help: {}", h));
        }
        if !self.trace.is_empty() {
            out.push_str("\n  stack trace (most recent call first):");
            for frame in &self.trace {
                out.push_str(&format!("\n    at {}", frame));
            }
        }
    }

    /// One-line-per-field JSON, for editors and CI (`spid3r check --json` / `--error-format=json`).
    pub fn to_json(&self) -> String {
        let span = match &self.span {
            Some(s) => format!(
                "\"file\":{},\"line\":{},\"col\":{},\"len\":{},\"end_line\":{},\"end_col\":{}",
                json_str(&s.file),
                s.line,
                s.col,
                s.len,
                s.end_line(),
                s.end_col()
            ),
            None => {
                "\"file\":null,\"line\":null,\"col\":null,\"len\":null,\"end_line\":null,\"end_col\":null"
                    .to_string()
            }
        };
        let notes: Vec<String> = self.notes().iter().map(|n| json_str(n)).collect();
        let labels: Vec<String> = self
            .labels()
            .iter()
            .map(|l| {
                format!(
                    "{{\"file\":{},\"line\":{},\"col\":{},\"len\":{},\"message\":{}}}",
                    json_str(&l.span.file),
                    l.span.line,
                    l.span.col,
                    l.span.len,
                    json_str(&l.message)
                )
            })
            .collect();
        let fix_json = match self.fix() {
            Some(f) => format!(
                "{{\"title\":{},\"file\":{},\"line\":{},\"col\":{},\"len\":{},\"replacement\":{}}}",
                json_str(&f.title),
                json_str(&f.span.file),
                f.span.line,
                f.span.col,
                f.span.len,
                json_str(&f.replacement)
            ),
            None => "null".to_string(),
        };
        let trace: Vec<String> = self
            .trace
            .iter()
            .map(|f| {
                format!(
                    "{{\"func\":{},\"line\":{},\"col\":{}}}",
                    match &f.func {
                        Some(n) => json_str(n),
                        None => "null".to_string(),
                    },
                    f.span.line,
                    f.span.col
                )
            })
            .collect();
        format!(
            "{{\"severity\":{},\"code\":{},\"phase\":{},\"lint\":{},\"message\":{},{},\"help\":{},\"notes\":[{}],\"labels\":[{}],\"fix\":{},\"trace\":[{}]}}",
            json_str(match self.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            }),
            json_str(self.code()),
            json_str(self.phase.as_str()),
            match self.lint {
                Lint::None => "null".to_string(),
                l => json_str(l.as_str()),
            },
            json_str(&self.message),
            span,
            match self.help() {
                Some(h) => json_str(h),
                None => "null".to_string(),
            },
            notes.join(","),
            labels.join(","),
            fix_json,
            trace.join(",")
        )
    }
}

/// Whether stderr should use ANSI colors: true only when stderr is a terminal,
/// `NO_COLOR` is unset/empty, and `TERM != "dumb"`.
pub fn should_color_stderr() -> bool {
    use std::io::IsTerminal;
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if std::env::var("TERM").as_deref() == Ok("dumb") {
        return false;
    }
    std::io::stderr().is_terminal()
}

/// The caret block for one line of source, or `None` when the span points
/// outside the text (a synthetic span, a stale file).
fn snippet_for(text: &str, span: &Span) -> Option<String> {
    let line_no = span.line as usize;
    if line_no == 0 {
        return None;
    }
    let line = text.lines().nth(line_no - 1)?;
    snippet_for_line(line, span)
}

fn snippet_for_line(line: &str, span: &Span) -> Option<String> {
    let line_no = span.line as usize;
    if line_no == 0 {
        return None;
    }
    // Tabs are expanded so the caret lines up with what a terminal shows.
    let shown: String = line.replace('\t', "    ");
    let col = span.col.max(1) as usize;
    // Display width of the first `col - 1` characters.
    let mut offset = 0usize;
    for (i, ch) in line.chars().enumerate() {
        if i + 1 >= col {
            break;
        }
        offset += if ch == '\t' { 4 } else { 1 };
    }
    let remaining = shown.chars().count().saturating_sub(offset);
    let caret = (span.len.max(1) as usize).min(remaining.max(1));
    let gutter = format!("{}", line_no);
    let pad = " ".repeat(gutter.len());
    Some(format!(
        "\n{pad} |\n{gutter} | {shown}\n{pad} | {}{}",
        " ".repeat(offset),
        "^".repeat(caret)
    ))
}

/// Minimal JSON string escaping (the diagnostic layer has no dependency on the
/// stdlib's JSON writer, which is for script values).
fn json_str(s: &str) -> String {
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

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error[{}]: {}", self.phase.as_str(), self.message)?;
        if let Some(v) = &self.thrown {
            write!(f, " (thrown: {})", crate::value::display_value(v))?;
        }
        if let Some(span) = &self.span {
            write!(f, "\n  --> {}", span)?;
        }
        if !self.trace.is_empty() {
            write!(f, "\n  stack trace (most recent call first):")?;
            for frame in &self.trace {
                write!(f, "\n    at {}", frame)?;
            }
        }
        Ok(())
    }
}

pub type SpidResult<T> = Result<T, Diagnostic>;

/// Shorthand constructors used all over the crate.
pub fn err(phase: Phase, message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(phase, message)
}

pub fn err_at(phase: Phase, span: Span, message: impl Into<String>) -> Diagnostic {
    Diagnostic::at(phase, span, message)
}

/// Bounded Levenshtein edit distance used for "did you mean?" diagnostic hints.
pub fn levenshtein_bounded(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let n = a.len();
    let m = b.len();
    if n.abs_diff(m) > max_dist {
        return None;
    }
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];
    for i in 1..=n {
        curr[0] = i;
        let mut row_min = curr[0];
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let v = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
            curr[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    (prev[m] <= max_dist).then_some(prev[m])
}

/// Return the closest candidate name within bounded edit distance (`<= 1` for
/// short names, `<= 2` otherwise), breaking ties lexicographically.
pub fn suggest_best<'a>(
    name: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    if name.len() < 2 {
        return None;
    }
    let max_dist = if name.len() <= 3 { 1 } else { 2 };
    let mut best: Option<(usize, String)> = None;
    for cand in candidates {
        if cand == name || cand.starts_with("__") {
            continue;
        }
        if let Some(d) = levenshtein_bounded(name, cand, max_dist) {
            let better = match &best {
                None => true,
                Some((bd, bs)) => d < *bd || (d == *bd && cand < bs.as_str()),
            };
            if better {
                best = Some((d, cand.to_string()));
            }
        }
    }
    best.map(|(_, s)| s)
}
