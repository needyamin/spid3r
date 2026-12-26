//! Compile the checked AST into bytecode for the Spid3r virtual machine.
//!
//! Design notes:
//! * The top-level program compiles to one "script" function. Its depth-0
//!   declarations are *globals* (`OpDefineGlobal`); declarations inside blocks
//!   or functions are locals.
//! * Locals and the operand stack share one contiguous per-frame slot vector
//!   (clox style). A local's slot is the index where its initializer sits on
//!   the stack at the point of declaration, so `add_local` records the current
//!   local count (params occupy slots 0..arity and are also tracked).
//! * A local captured by a nested function becomes an upvalue *cell* Ã¢â‚¬â€
//!   a heap `UpvalueCell` shared by the defining frame and every closure over
//!   it. This keeps closures `Send` and correct across tasks.
//! * `try`/`catch`/`finally` compile to one `OpTry` plus an `OpEnterFinally` /
//!   `OpEndTry` pair; the VM owns unwinding via a handler stack.
//! * Class constructors (`new`) do not list `self` in the AST, but methods do.
//!   To keep slot numbering uniform, `new` is compiled with a synthetic `self`
//!   prepended, so every method's frame has `self` at slot 0.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::ast::*;
use crate::diagnostics::{Diagnostic, Phase};
use crate::parser;
use crate::semantic;
use crate::value::collections::is_constructor;
use crate::value::Value;
use crate::vm::bytecode::*;

/// A variable resolved at compile time.
#[derive(Clone, Copy)]
enum Resolved {
    Local(u8),
    Upvalue(u8),
    Global,
}

#[derive(Clone)]
struct Local {
    name: String,
    depth: usize,
    is_captured: bool,
    upvalue_index: Option<u8>,
}

struct LoopInfo {
    break_patches: Vec<usize>,
    continue_patches: Vec<usize>,
    /// `locals.len()` when the loop was entered. `break`/`continue` jump past
    /// the body scope's unwind Pops, so they must pop every local declared
    /// inside the body themselves (otherwise later locals get wrong slots).
    locals_base: usize,
}

#[derive(Clone)]
struct TryInfo {
    loop_depth: usize,
    locals_base: usize,
    scope_depth: usize,
    finally: Option<Block>,
}

struct Compiler {
    chunk: Chunk,
    locals: Vec<Local>,
    /// Local names and live ranges, for the debugger (`spid3r debug`).
    debug_locals: Vec<crate::vm::bytecode::DebugLocal>,
    scope_depth: usize,
    is_global: bool,
    /// Enclosing-frame slot indices for this function's own upvalues, in order.
    upvalues: Vec<u8>,
    /// Count of this function's own locals that are captured.
    own_upvalues: u8,
    /// Public top-level names (only meaningful on the script compiler).
    public: HashSet<String>,
    loops: Vec<LoopInfo>,
    tries: Vec<TryInfo>,
    /// Locals newly marked captured since the last `Closure` was emitted:
    /// `(stack_slot, own_upvalue_index)` pairs whose value must be copied from
    /// the operand stack into their cell before the capturing closure exists.
    pending_syncs: Vec<(usize, u8)>,
    /// This program's `(path, is_synthetic)` import keys mapped to resolved paths.
    /// Only the script compiler's map is populated; `Stmt::Import` emits the
    /// resolved path so every spelling of a module shares one embedded entry.
    import_keys: HashMap<(String, bool), String>,
}

impl Compiler {
    fn new_script() -> Self {
        Compiler {
            chunk: Chunk::new(),
            locals: Vec::new(),
            debug_locals: Vec::new(),
            scope_depth: 0,
            is_global: true,
            upvalues: Vec::new(),
            own_upvalues: 0,
            public: HashSet::new(),
            loops: Vec::new(),
            tries: Vec::new(),
            pending_syncs: Vec::new(),
            import_keys: HashMap::new(),
        }
    }

    fn new_function() -> Self {
        Compiler {
            chunk: Chunk::new(),
            locals: Vec::new(),
            debug_locals: Vec::new(),
            scope_depth: 0,
            is_global: false,
            upvalues: Vec::new(),
            own_upvalues: 0,
            public: HashSet::new(),
            loops: Vec::new(),
            tries: Vec::new(),
            pending_syncs: Vec::new(),
            import_keys: HashMap::new(),
        }
    }

    fn begin_scope(&mut self) {
        self.scope_depth += 1;
    }

    /// Emit the Pops that unwind locals declared inside the innermost loop
    /// body. `break`/`continue` jump past the body scope's own unwind code, so
    /// without these the loop body's locals would leak onto the operand stack
    /// and every later local would be assigned the wrong slot.
    fn emit_loop_body_pops(&mut self) {
        if let Some(info) = self.loops.last() {
            let base = info.locals_base;
            let extra = self.locals.len().saturating_sub(base);
            // `break`/`continue` also skip the body scope's `end_scope`, so any
            // captured local dying here must release its cell routing too,
            // otherwise the raw slot would stay invisible until some later
            // declaration reuses the index and reads the stale cell.
            for i in (base..self.locals.len()).rev() {
                if self.locals[i].is_captured {
                    let slot = i as u8;
                    self.chunk.emit_u8(OpCode::Uncapture, slot);
                }
            }
            for _ in 0..extra {
                self.chunk.emit(OpCode::Pop);
            }
        }
    }

    fn end_scope(&mut self) {
        while let Some(l) = self.locals.last() {
            if l.depth == self.scope_depth {
                let was_captured = l.is_captured;
                let slot = (self.locals.len() - 1) as u8;
                let now = self.chunk.code.len();
                if let Some(d) = self
                    .debug_locals
                    .iter_mut()
                    .rev()
                    .find(|d| d.slot == slot && d.to == usize::MAX)
                {
                    d.to = now;
                }
                self.locals.pop();
                if was_captured {
                    // The scope that owned the binding is gone: stop routing
                    // reads/writes of this slot through the shared cell, so a
                    // later local that reuses the slot index gets clean
                    // storage. The cell itself stays alive for the closures
                    // that captured it.
                    self.chunk.emit_u8(OpCode::Uncapture, slot);
                }
                self.chunk.emit(OpCode::Pop);
            } else {
                break;
            }
        }
        self.scope_depth -= 1;
    }

    /// Reserve a parameter slot. Params occupy slots 0..arity and are tracked
    /// alongside locals so `add_local` slot math stays correct.
    fn add_param(&mut self, name: &str) {
        self.debug_locals.push(crate::vm::bytecode::DebugLocal {
            name: name.to_string(),
            slot: self.locals.len() as u8,
            from: 0,
            to: usize::MAX,
        });
        self.locals.push(Local {
            name: name.to_string(),
            depth: 0,
            is_captured: false,
            upvalue_index: None,
        });
    }

    /// Declare a local; its initializer value is already on the top of the stack.
    /// Returns the slot index assigned.
    fn add_local(&mut self, name: &str) -> Result<u8, Diagnostic> {
        // Slots are encoded in one byte (GetLocal/SetLocal/CaptureSync); reject
        // overflow with a clean diagnostic instead of silently aliasing slots.
        if self.locals.len() >= 256 {
            return Err(Diagnostic::new(
                Phase::Vm,
                "too many locals in one function (max 255)",
            ));
        }
        let slot = self.locals.len() as u8;
        self.debug_locals.push(crate::vm::bytecode::DebugLocal {
            name: name.to_string(),
            slot,
            from: self.chunk.code.len(),
            to: usize::MAX,
        });
        self.locals.push(Local {
            name: name.to_string(),
            depth: self.scope_depth,
            is_captured: false,
            upvalue_index: None,
        });
        Ok(slot)
    }
}

/// Argument counts above 255 cannot be encoded in the 1-byte argc operand of
/// Call/Invoke/Construct; reject with a clean diagnostic instead of silently
/// truncating the count (which corrupts the value stack).
fn check_argc(span: &crate::diagnostics::Span, n: usize) -> Result<(), Diagnostic> {
    if n > u8::MAX as usize {
        return Err(Diagnostic::at(
            Phase::Vm,
            span.clone(),
            format!("too many arguments in call (max 255, got {})", n),
        ));
    }
    Ok(())
}

/// Compile a whole program. Returns the script function and the set of public
/// top-level names (used when the program is imported as a module).
///
/// `importer_file` is the source path of the program being compiled; imports
/// resolve relative to its parent directory first (mirroring the interpreter and
/// VM). `module_dirs` are the additional search directories (SPID3R_PATH etc).
///
/// Every imported module Ã¢â‚¬â€ and all of its transitive imports Ã¢â‚¬â€ is resolved,
/// parsed, semantically checked, and recursively compiled, then embedded into
/// the returned script's `Chunk.modules`. This makes the produced `.matrixc`
/// self-contained: the VM's `exec` path can run it without any `.matrix` source
/// on disk.
pub fn compile_program(
    program: &Program,
    importer_file: &str,
    module_dirs: &[PathBuf],
) -> Result<(crate::value::VmFunc, HashSet<String>), Diagnostic> {
    let (mut func, public) = compile_program_inner(program, importer_file, module_dirs, true)?;
    // Constant folding / peephole / dead-code removal (see vm::opt).
    super::opt::optimize_script(&mut func);
    Ok((func, public))
}

/// Compile directly from source (bypassing precompiled stdlib bytecode) and
/// run the optimizer. Used by `stdlib_embed::build_precompiled_bundle`.
#[cfg(not(target_arch = "wasm32"))]
pub fn compile_program_from_source(
    program: &Program,
    importer_file: &str,
    module_dirs: &[PathBuf],
) -> Result<(crate::value::VmFunc, HashSet<String>), Diagnostic> {
    let (mut func, public) = compile_program_inner(program, importer_file, module_dirs, false)?;
    super::opt::optimize_script(&mut func);
    Ok((func, public))
}

/// Compile without running the optimizer. Used by `--no-opt` and by the
/// optimizer's own tests (to compare optimised vs plain behaviour).
pub fn compile_program_unoptimized(
    program: &Program,
    importer_file: &str,
    module_dirs: &[PathBuf],
) -> Result<(crate::value::VmFunc, HashSet<String>), Diagnostic> {
    compile_program_inner(program, importer_file, module_dirs, false)
}

fn compile_program_inner(
    program: &Program,
    importer_file: &str,
    module_dirs: &[PathBuf],
    use_precompiled: bool,
) -> Result<(crate::value::VmFunc, HashSet<String>), Diagnostic> {
    // The compiler consumes the lowered AST, like every other backend.
    let lowered = crate::lower::lower(program);
    let program = lowered.as_ref();
    let mut embedded: Vec<EmbeddedModule> = Vec::new();
    let mut keys: HashSet<String> = HashSet::new();
    // A Vec, not a HashSet: the cycle diagnostic prints the chain in order.
    // Import depth is tiny, so `contains` being O(n) does not matter.
    let mut in_progress: Vec<String> = vec![importer_file.to_string()];
    let (func, public) = compile_one(
        program,
        importer_file,
        module_dirs,
        &mut embedded,
        &mut keys,
        &mut in_progress,
        true,
        use_precompiled,
    )?;
    Ok((func, public))
}

/// Recursive core of `compile_program`. Compiles `program` to a script function
/// and, for each `import` it contains, resolves/compiles the target module and
/// appends it (plus all of its transitive imports) to the shared `embedded`
/// table so the final `.matrixc` is fully self-contained.
///
/// `Import` opcodes embed the module's RESOLVED path (canonicalized), not the
/// source literal: `import "lib/util"` and `import "./lib/util"` then share
/// one embedded entry and one runtime instance, and the runtime module cache
/// keys on the same string.
#[allow(clippy::too_many_arguments)]
fn compile_one(
    program: &Program,
    importer_file: &str,
    module_dirs: &[PathBuf],
    embedded: &mut Vec<EmbeddedModule>,
    keys: &mut HashSet<String>,
    in_progress: &mut Vec<String>,
    top: bool,
    use_precompiled: bool,
) -> Result<(crate::value::VmFunc, HashSet<String>), Diagnostic> {
    // Pre-resolve this program's imports: the `Import` ops will carry the
    // resolved path so every spelling of the same module shares one entry.
    let mut import_keys: HashMap<(String, bool), String> = HashMap::new();
    for stmt in &program.stmts {
        if let Stmt::Import { path, alias, span } = stmt {
            let is_synth = crate::modules::resolve::is_synthetic_stdlib_import(
                path,
                alias.as_deref(),
                span.file.as_ref(),
            );
            let k = (path.clone(), is_synth);
            if import_keys.contains_key(&k) {
                continue;
            }
            let resolved = resolve_module_path_for_import(
                importer_file,
                module_dirs,
                path,
                alias.as_deref(),
                span.file.as_ref(),
            )
            .map_err(|mut e| {
                e.span = Some(span.clone());
                e
            })?;
            import_keys.insert(
                k,
                crate::modules::canonical_key(&resolved)
                    .to_string_lossy()
                    .to_string(),
            );
        }
    }
    let mut compilers: Vec<Compiler> = vec![Compiler::new_script()];
    compilers[0].import_keys = import_keys.clone();
    for stmt in &program.stmts {
        compile_stmt(&mut compilers, 0, stmt)?;
    }
    // The script returns null; the VM driver then calls `main`.
    compilers[0].chunk.emit(OpCode::Null);
    compilers[0].chunk.emit(OpCode::Return);
    let c = compilers.pop().unwrap();
    // Same 7-bit upvalue-encoding limit as `compile_function`: the script
    // frame's own captured locals must stay within 128 entries.
    if c.own_upvalues > 128 {
        return Err(Diagnostic::new(
            Phase::Vm,
            format!(
                "too many captured variables in one function (max 128, got {})",
                c.own_upvalues
            ),
        ));
    }
    let public = c.public.clone();
    let own_upvalues = c.own_upvalues;
    let mut chunk = c.chunk;

    // Resolve and embed every import (directly, and transitively via recursion).
    for stmt in &program.stmts {
        if let Stmt::Import { path, alias, span } = stmt {
            let is_synth = crate::modules::resolve::is_synthetic_stdlib_import(
                path,
                alias.as_deref(),
                span.file.as_ref(),
            );
            let rkey = import_keys
                .get(&(path.clone(), is_synth))
                .cloned()
                .unwrap_or_else(|| path.clone());
            if keys.contains(&rkey) {
                continue;
            }
            if in_progress.contains(&rkey) {
                // Same wording as the tree interpreter and the AOT flattener:
                // phase + message are part of the engine contract.
                let chain: Vec<std::path::PathBuf> =
                    in_progress.iter().map(std::path::PathBuf::from).collect();
                let chain = crate::modules::cycle_chain(&chain);
                return Err(Diagnostic::new(
                    Phase::Semantic,
                    crate::modules::circular_import_message(&chain, path),
                ));
            }
            if use_precompiled {
                if let Some(bare) = rkey.strip_prefix(crate::modules::EMBEDDED_PREFIX) {
                    if let Some((mod_func, public_vec, deps)) =
                        crate::stdlib_embed::precompiled_module(bare)
                    {
                        for dep_key in deps {
                            if keys.contains(&dep_key) {
                                continue;
                            }
                            if let Some(dep_bare) =
                                dep_key.strip_prefix(crate::modules::EMBEDDED_PREFIX)
                            {
                                if let Some((df, dpub, _)) =
                                    crate::stdlib_embed::precompiled_module(dep_bare)
                                {
                                    keys.insert(dep_key.clone());
                                    embedded.push(EmbeddedModule {
                                        key: dep_key,
                                        public: dpub,
                                        func: Arc::new(df),
                                        preoptimized: true,
                                    });
                                }
                            }
                        }
                        embedded.push(EmbeddedModule {
                            key: rkey.clone(),
                            public: public_vec,
                            func: Arc::new(mod_func),
                            preoptimized: true,
                        });
                        keys.insert(rkey);
                        continue;
                    }
                }
            }
            let src =
                crate::modules::read_module_source(std::path::Path::new(&rkey)).map_err(|e| {
                    Diagnostic::new(Phase::Semantic, format!("cannot import '{}': {}", path, e))
                })?;
            let file: Arc<str> = Arc::from(rkey.clone());
            let mod_program = parser::parse_file(&src, file.clone())
                .map_err(|e| crate::modules::sanitize_import_parse_err(path, e))?;
            semantic::check_file(&mod_program, false, &rkey)?;
            // An imported module is a program: it goes through the same lowering
            // seam, or an `enum`/`match` inside it reaches the compiler raw.
            let lowered_mod = crate::lower::lower(&mod_program);
            in_progress.push(rkey.clone());
            let (mod_func, mod_public) = compile_one(
                lowered_mod.as_ref(),
                &file,
                module_dirs,
                embedded,
                keys,
                in_progress,
                false,
                use_precompiled,
            )?;
            in_progress.retain(|k| k != &rkey);
            let public_vec: Vec<String> = mod_public.into_iter().collect();
            embedded.push(EmbeddedModule {
                key: rkey.clone(),
                public: public_vec,
                func: Arc::new(mod_func),
                preoptimized: false,
            });
            keys.insert(rkey);
        }
    }
    // Only the top-level script claims the embedded table. A nested (module)
    // compile used to `mem::take` it too, stealing every entry accumulated so
    // far into the module's own chunk: with two import spellings of the same
    // module the first embedded entry vanished from the `.matrixc` and `exec`
    // failed with "module not found". Module chunks never run through
    // `run_compiled`, so their `modules` field stays empty here; the top-level
    // table carries every entry.
    if top {
        chunk.modules = std::mem::take(embedded);
    }
    let func = crate::value::VmFunc {
        globals: None,
        name: None,
        arity: 0,
        min_arity: 0,
        defaults: Vec::new(),
        is_async: false,
        chunk: std::sync::Arc::new(chunk),
        upvalues: Vec::new(),
        own_upvalues,
        debug_locals: Vec::new(),
    };
    Ok((func, public))
}

/// Resolve an import literal for the bytecode compiler.
///
/// Delegates to [`crate::modules::resolve::resolve_module`] — the one
/// resolver — so the compiler, the tree interpreter and the AOT flattener
/// cannot disagree about which file an `import` names, or about which specs
/// are legal. `module_dirs` is the VM's host-supplied extra root list.
fn resolve_module_path_for_import(
    importer_file: &str,
    module_dirs: &[PathBuf],
    path: &str,
    alias: Option<&str>,
    span_file: &str,
) -> Result<PathBuf, Diagnostic> {
    crate::modules::resolve::resolve_import(importer_file, path, alias, span_file, module_dirs)
        .map(|r| r.path)
}

// ------------------------------------------------------------- statements

fn compile_stmt(compilers: &mut Vec<Compiler>, ci: usize, stmt: &Stmt) -> Result<(), Diagnostic> {
    compilers[ci].chunk.set_span(stmt.span().clone());
    match stmt {
        // `crate::lower` rewrites generators; a `yield` here is a pipeline bug.
        Stmt::Yield { span, .. } => {
            return Err(Diagnostic::at(
                Phase::Vm,
                span.clone(),
                "internal error: a `yield` reached the bytecode compiler \
                 without lowering (this is a bug in spid3r)",
            ))
        }
        // `crate::lower` expands these before compilation.
        Stmt::LetTuple { span, .. } | Stmt::LetPat { span, .. } => {
            return Err(Diagnostic::at(
                Phase::Vm,
                span.clone(),
                "internal error: a destructuring `let` reached the bytecode compiler \
                 without lowering (this is a bug in spid3r)",
            ))
        }
        Stmt::Defer { span, .. } => {
            return Err(Diagnostic::at(
                Phase::Vm,
                span.clone(),
                "internal error: a `defer` reached the bytecode compiler \
                 without lowering (this is a bug in spid3r)",
            ))
        }
        Stmt::Enum(e) => {
            return Err(Diagnostic::at(
                Phase::Vm,
                e.span.clone(),
                "internal error: an enum declaration reached the bytecode compiler \
                 without lowering (this is a bug in spid3r)",
            ))
        }
        Stmt::Expr(e) => {
            compile_expr(compilers, ci, e)?;
            compilers[ci].chunk.emit(OpCode::Pop);
        }
        Stmt::Let {
            name, value, vis, ..
        } => {
            if let Some(v) = value {
                compile_expr(compilers, ci, v)?;
            } else {
                compilers[ci].chunk.emit(OpCode::Null);
            }
            define_variable(compilers, ci, name, *vis)?;
        }
        Stmt::Const {
            name, value, vis, ..
        } => {
            compile_expr(compilers, ci, value)?;
            // A top-level `const` is defined with `DefineConst`, so the VM
            // records it as immutable: the binding cannot be rebound, and a
            // module that exports it reports it as a `public const` (the
            // importer then freezes it in the namespace).
            define_const_variable(compilers, ci, name, *vis)?;
        }
        Stmt::Fn(proto) => {
            // `extern fn` is a link-time declaration: only the AOT backend can
            // resolve it. Rejecting here means the bytecode compiler never
            // emits a call to a symbol nothing will define.
            if proto.is_extern {
                return Err(Diagnostic::new(
                    Phase::Usage,
                    format!(
                        "extern fn '{}' needs a native executable: the bytecode VM cannot call C. \
                         Build with `spid3r build`.",
                        proto.name.as_deref().unwrap_or("<anonymous>")
                    ),
                ));
            }
            if compilers[ci].is_global && compilers[ci].scope_depth == 0 {
                let f = compile_function(compilers, ci, proto)?;
                emit_closure_syncs(compilers, ci, &f);
                let idx = compilers[ci].chunk.add_function(f);
                compilers[ci].chunk.emit_u16(OpCode::Closure, idx);
                let vis = proto.vis;
                define_variable(compilers, ci, proto.name.as_deref().unwrap_or(""), vis)?;
            } else {
                let fn_name = proto.name.as_deref().unwrap_or("");
                compilers[ci].chunk.emit(OpCode::Null);
                let slot = compilers[ci].add_local(fn_name)?;
                let f = compile_function(compilers, ci, proto)?;
                emit_closure_syncs(compilers, ci, &f);
                let idx = compilers[ci].chunk.add_function(f);
                compilers[ci].chunk.emit_u16(OpCode::Closure, idx);
                compilers[ci].chunk.emit_u8(OpCode::SetLocal, slot);
                compilers[ci].chunk.emit(OpCode::Pop);
            }
        }
        Stmt::Class(decl) => {
            let c = compile_class(compilers, ci, decl)?;
            emit_pending_syncs(compilers, ci);
            let idx = compilers[ci].chunk.add_class(c);
            compilers[ci].chunk.emit_u16(OpCode::Class, idx);
            define_variable(compilers, ci, &decl.name, decl.vis)?;
        }
        Stmt::Interface(decl) => {
            if compilers[ci].is_global && compilers[ci].scope_depth == 0 && decl.vis == Vis::Public
            {
                compilers[0].public.insert(decl.name.clone());
            }
        }
        Stmt::Return { value, span } => {
            if let Some(v) = value {
                compile_expr(compilers, ci, v)?;
            } else {
                compilers[ci].chunk.emit(OpCode::Null);
            }
            compilers[ci].chunk.set_span(span.clone());
            compilers[ci].chunk.emit(OpCode::Return);
        }
        Stmt::Break { span, .. } => {
            // The semantic checker rejects `break` outside a loop (and scopes
            // the loop context per function body), so this is defense in
            // depth: emit a clean diagnostic instead of panicking on a
            // program that slipped past the checker.
            if compilers[ci].loops.is_empty() {
                return Err(Diagnostic::at(
                    Phase::Vm,
                    span.clone(),
                    "break outside a loop",
                ));
            }
            emit_loop_exit(compilers, ci)?;
            let pos = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
            compilers[ci]
                .loops
                .last_mut()
                .expect("loop stack checked above")
                .break_patches
                .push(pos);
        }
        Stmt::Continue { span, .. } => {
            if compilers[ci].loops.is_empty() {
                return Err(Diagnostic::at(
                    Phase::Vm,
                    span.clone(),
                    "continue outside a loop",
                ));
            }
            emit_loop_exit(compilers, ci)?;
            let pos = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
            compilers[ci]
                .loops
                .last_mut()
                .expect("loop stack checked above")
                .continue_patches
                .push(pos);
        }
        Stmt::Block(b) => compile_block(compilers, ci, &b.stmts)?,
        Stmt::If {
            cond,
            then,
            elifs,
            els,
            ..
        } => compile_if(compilers, ci, cond, then, elifs, els.as_deref())?,
        Stmt::While { cond, body, .. } => compile_while(compilers, ci, cond, body)?,
        Stmt::ForIn {
            var, iter, body, ..
        } => compile_for_in(compilers, ci, var, iter, body)?,
        Stmt::ForC {
            init,
            cond,
            post,
            body,
            ..
        } => {
            compile_stmt(compilers, ci, init)?;
            let start = compilers[ci].chunk.here();
            compile_expr(compilers, ci, cond)?;
            let exit_jump = emit_jump(&mut compilers[ci].chunk, OpCode::JumpIfFalse);
            let locals_base = compilers[ci].locals.len();
            compilers[ci].loops.push(LoopInfo {
                break_patches: Vec::new(),
                continue_patches: Vec::new(),
                locals_base,
            });
            compile_block(compilers, ci, &body.stmts)?;
            let post_pos = compilers[ci].chunk.here();
            compile_expr(compilers, ci, post)?;
            compilers[ci].chunk.emit(OpCode::Pop);
            let loop_jump = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
            let end = compilers[ci].chunk.here();
            patch_jump(&mut compilers[ci].chunk, exit_jump, end)?;
            patch_jump(&mut compilers[ci].chunk, loop_jump, start)?;
            let info = compilers[ci].loops.pop().unwrap();
            for p in info.break_patches {
                patch_jump(&mut compilers[ci].chunk, p, end)?;
            }
            for p in info.continue_patches {
                patch_jump(&mut compilers[ci].chunk, p, post_pos)?;
            }
        }
        Stmt::Try {
            body,
            catch,
            finally,
            ..
        } => compile_try(compilers, ci, body, catch.as_deref(), finally.as_deref())?,
        Stmt::Throw { value, span } => {
            compile_expr(compilers, ci, value)?;
            compilers[ci].chunk.set_span(span.clone());
            compilers[ci].chunk.emit(OpCode::Throw);
        }
        Stmt::Spawn { callable, span } => {
            // `Spawn` pushes the task handle; a bare `spawn ...;` statement
            // discards it, so pop it to keep the operand stack aligned with the
            // local-declaration slots (the clox invariant).
            compile_expr(compilers, ci, callable)?;
            compilers[ci].chunk.set_span(span.clone());
            compilers[ci].chunk.emit(OpCode::Spawn);
            compilers[ci].chunk.emit(OpCode::Pop);
        }
        Stmt::Import { path, alias, span } => {
            // Emit the resolved module path (the embedded table's key), so
            // two spellings of one module share a single entry and instance.
            let is_synth = crate::modules::resolve::is_synthetic_stdlib_import(
                path,
                alias.as_deref(),
                span.file.as_ref(),
            );
            let key = compilers[ci]
                .import_keys
                .get(&(path.clone(), is_synth))
                .cloned()
                .unwrap_or_else(|| path.clone());
            let path_idx = compilers[ci].chunk.emit_str_const(&key);
            if let Some(alias_name) = alias {
                let alias_idx = compilers[ci].chunk.emit_str_const(alias_name);
                compilers[ci]
                    .chunk
                    .emit_u16_u16(OpCode::ImportAs, path_idx, alias_idx);
            } else {
                compilers[ci].chunk.emit_u16(OpCode::Import, path_idx);
            }
        }
        Stmt::TypeAlias(_) => {}
    }
    Ok(())
}

fn compile_block(
    compilers: &mut Vec<Compiler>,
    ci: usize,
    stmts: &[Stmt],
) -> Result<(), Diagnostic> {
    compilers[ci].begin_scope();
    for s in stmts {
        compile_stmt(compilers, ci, s)?;
    }
    compilers[ci].end_scope();
    Ok(())
}

fn compile_if(
    compilers: &mut Vec<Compiler>,
    ci: usize,
    cond: &Expr,
    then: &Block,
    elifs: &[(Expr, Block)],
    els: Option<&Block>,
) -> Result<(), Diagnostic> {
    compile_expr(compilers, ci, cond)?;
    let mut exit_jumps: Vec<usize> = Vec::new();
    let else_jump = emit_jump(&mut compilers[ci].chunk, OpCode::JumpIfFalse);
    compile_block(compilers, ci, &then.stmts)?;
    exit_jumps.push(emit_jump(&mut compilers[ci].chunk, OpCode::Jump));
    let mut next = compilers[ci].chunk.here();
    patch_jump(&mut compilers[ci].chunk, else_jump, next)?;
    for (ec, eb) in elifs {
        compile_expr(compilers, ci, ec)?;
        let ej = emit_jump(&mut compilers[ci].chunk, OpCode::JumpIfFalse);
        compile_block(compilers, ci, &eb.stmts)?;
        exit_jumps.push(emit_jump(&mut compilers[ci].chunk, OpCode::Jump));
        next = compilers[ci].chunk.here();
        patch_jump(&mut compilers[ci].chunk, ej, next)?;
    }
    if let Some(b) = els {
        compile_block(compilers, ci, &b.stmts)?;
    }
    let end = compilers[ci].chunk.here();
    for j in exit_jumps {
        patch_jump(&mut compilers[ci].chunk, j, end)?;
    }
    Ok(())
}

fn compile_while(
    compilers: &mut Vec<Compiler>,
    ci: usize,
    cond: &Expr,
    body: &Block,
) -> Result<(), Diagnostic> {
    let start = compilers[ci].chunk.here();
    compile_expr(compilers, ci, cond)?;
    let exit_jump = emit_jump(&mut compilers[ci].chunk, OpCode::JumpIfFalse);
    let locals_base = compilers[ci].locals.len();
    compilers[ci].loops.push(LoopInfo {
        break_patches: Vec::new(),
        continue_patches: Vec::new(),
        locals_base,
    });
    compile_block(compilers, ci, &body.stmts)?;
    let loop_jump = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
    let end = compilers[ci].chunk.here();
    patch_jump(&mut compilers[ci].chunk, exit_jump, end)?;
    patch_jump(&mut compilers[ci].chunk, loop_jump, start)?;
    let info = compilers[ci].loops.pop().unwrap();
    for p in info.break_patches {
        patch_jump(&mut compilers[ci].chunk, p, end)?;
    }
    for p in info.continue_patches {
        patch_jump(&mut compilers[ci].chunk, p, start)?;
    }
    Ok(())
}

fn compile_for_in(
    compilers: &mut Vec<Compiler>,
    ci: usize,
    var: &str,
    iter: &Expr,
    body: &Block,
) -> Result<(), Diagnostic> {
    // Materialize the iterable into a tuple on the stack, then index it.
    compile_expr(compilers, ci, iter)?;
    compilers[ci].chunk.emit(OpCode::ForEachInit);
    let items_slot = compilers[ci].add_local("__for_items")?;
    // push index 0
    let z = compilers[ci].chunk.emit_const(Value::Int(0));
    compilers[ci].chunk.emit_u16(OpCode::Constant, z);
    let idx_slot = compilers[ci].add_local("__for_idx")?;
    // reserved slot for the loop variable (bound each iteration)
    compilers[ci].chunk.emit(OpCode::Null);
    let var_slot = compilers[ci].add_local(var)?;

    let start = compilers[ci].chunk.here();
    // Release the previous iteration's cell for the loop variable (no-op on
    // the first pass), so this iteration's `CaptureSync` binds a fresh cell
    // and closures created here capture this iteration's value - matching the
    // tree interpreter, which defines a fresh binding per iteration.
    compilers[ci].chunk.emit_u8(OpCode::Uncapture, var_slot);
    // condition: idx < len(items)
    compilers[ci].chunk.emit_u8(OpCode::GetLocal, idx_slot);
    compilers[ci].chunk.emit_u8(OpCode::GetLocal, items_slot);
    compilers[ci].chunk.emit(OpCode::Len);
    compilers[ci].chunk.emit(OpCode::Less);
    let exit_jump = emit_jump(&mut compilers[ci].chunk, OpCode::JumpIfFalse);

    // bind var = items[idx]
    compilers[ci].chunk.emit_u8(OpCode::GetLocal, items_slot);
    compilers[ci].chunk.emit_u8(OpCode::GetLocal, idx_slot);
    compilers[ci].chunk.emit(OpCode::IndexGet);
    compilers[ci].chunk.emit_u8(OpCode::SetLocal, var_slot);
    // `SetLocal` peeks (leaves the bound value on the stack); discard it since
    // this binding is a statement, not an expression that flows into another.
    compilers[ci].chunk.emit(OpCode::Pop);

    let locals_base = compilers[ci].locals.len();
    compilers[ci].loops.push(LoopInfo {
        break_patches: Vec::new(),
        continue_patches: Vec::new(),
        locals_base,
    });
    compile_block(compilers, ci, &body.stmts)?;
    let post = compilers[ci].chunk.here();
    // idx = idx + 1
    compilers[ci].chunk.emit_u8(OpCode::GetLocal, idx_slot);
    let one = compilers[ci].chunk.emit_const(Value::Int(1));
    compilers[ci].chunk.emit_u16(OpCode::Constant, one);
    compilers[ci].chunk.emit(OpCode::Add);
    compilers[ci].chunk.emit_u8(OpCode::SetLocal, idx_slot);
    compilers[ci].chunk.emit(OpCode::Pop);
    let loop_jump = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
    let end = compilers[ci].chunk.here();
    patch_jump(&mut compilers[ci].chunk, exit_jump, end)?;
    patch_jump(&mut compilers[ci].chunk, loop_jump, start)?;
    let info = compilers[ci].loops.pop().unwrap();
    for p in info.break_patches {
        patch_jump(&mut compilers[ci].chunk, p, end)?;
    }
    for p in info.continue_patches {
        patch_jump(&mut compilers[ci].chunk, p, post)?;
    }
    // pop the three for-in locals from both the operand stack and the local
    // table; otherwise later declarations would be assigned the wrong slot.
    // A captured loop variable must also release its cell routing so the
    // recycled slot indices start clean.
    for slot in [items_slot, idx_slot, var_slot] {
        if compilers[ci].locals[slot as usize].is_captured {
            compilers[ci].chunk.emit_u8(OpCode::Uncapture, slot);
        }
    }
    for _ in 0..3 {
        compilers[ci].locals.pop();
        compilers[ci].chunk.emit(OpCode::Pop);
    }
    Ok(())
}

/// Unwind any enclosing `try` blocks inside the current loop (running their
/// `finally` blocks and popping their handlers via `EndTry`), then pop the
/// remaining loop-body locals before a `break` or `continue` jump.
fn emit_loop_exit(compilers: &mut Vec<Compiler>, ci: usize) -> Result<(), Diagnostic> {
    let loop_depth = compilers[ci].loops.len();
    if loop_depth == 0 {
        return Ok(());
    }
    let has_loop_try = compilers[ci]
        .tries
        .last()
        .is_some_and(|t| t.loop_depth == loop_depth);
    if !has_loop_try {
        compilers[ci].emit_loop_body_pops();
        return Ok(());
    }
    let saved_locals = compilers[ci].locals.clone();
    let saved_scope_depth = compilers[ci].scope_depth;
    let saved_tries = compilers[ci].tries.clone();

    while compilers[ci]
        .tries
        .last()
        .is_some_and(|t| t.loop_depth == loop_depth)
    {
        let t = compilers[ci].tries.pop().unwrap();
        let extra = compilers[ci].locals.len().saturating_sub(t.locals_base);
        for i in (t.locals_base..compilers[ci].locals.len()).rev() {
            if compilers[ci].locals[i].is_captured {
                compilers[ci].chunk.emit_u8(OpCode::Uncapture, i as u8);
            }
        }
        for _ in 0..extra {
            compilers[ci].chunk.emit(OpCode::Pop);
        }
        compilers[ci].locals.truncate(t.locals_base);
        compilers[ci].scope_depth = t.scope_depth;
        compilers[ci].chunk.emit(OpCode::EnterFinally);
        if let Some(fb) = &t.finally {
            compilers[ci].begin_scope();
            compile_block(compilers, ci, &fb.stmts)?;
            compilers[ci].end_scope();
        }
        compilers[ci].chunk.emit(OpCode::EndTry);
    }

    compilers[ci].emit_loop_body_pops();

    compilers[ci].locals = saved_locals;
    compilers[ci].scope_depth = saved_scope_depth;
    compilers[ci].tries = saved_tries;
    Ok(())
}

fn compile_try(
    compilers: &mut Vec<Compiler>,
    ci: usize,
    body: &Block,
    catch: Option<&CatchClause>,
    finally: Option<&Block>,
) -> Result<(), Diagnostic> {
    let try_pos = compilers[ci].chunk.here();
    let has_catch = catch.is_some();
    compilers[ci].chunk.emit_try(has_catch, 0, 0, 0);
    let operand_end = try_pos + 7; // opcode + has_catch + slot + 2 + 2

    let try_info = TryInfo {
        loop_depth: compilers[ci].loops.len(),
        locals_base: compilers[ci].locals.len(),
        scope_depth: compilers[ci].scope_depth,
        finally: finally.cloned(),
    };
    compilers[ci].tries.push(try_info);

    compilers[ci].begin_scope();
    compile_block(compilers, ci, &body.stmts)?;
    compilers[ci].end_scope();

    let success_jump = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
    let catch_target = compilers[ci].chunk.here();
    let catch_slot_assigned: u8;
    if let Some(cc) = catch {
        compilers[ci].begin_scope();
        catch_slot_assigned = compilers[ci].add_local(&cc.name)?;
        compile_block(compilers, ci, &cc.body.stmts)?;
        compilers[ci].end_scope();
        compilers[ci].tries.pop();
        let catch_jump = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
        let finally_target = compilers[ci].chunk.here();
        // patch the catch slot back into OpTry
        compilers[ci].chunk.code[try_pos + 2] = catch_slot_assigned;
        compilers[ci].chunk.emit(OpCode::EnterFinally);
        if let Some(fb) = finally {
            compilers[ci].begin_scope();
            compile_block(compilers, ci, &fb.stmts)?;
            compilers[ci].end_scope();
        }
        compilers[ci].chunk.emit(OpCode::EndTry);
        let _ = finally_target;
        let _end = compilers[ci].chunk.here();
        patch_try_offset(
            &mut compilers[ci].chunk,
            try_pos + 3,
            operand_end,
            catch_target,
        )?;
        patch_try_offset(
            &mut compilers[ci].chunk,
            try_pos + 5,
            operand_end,
            finally_target,
        )?;
        patch_jump(&mut compilers[ci].chunk, success_jump, finally_target)?;
        patch_jump(&mut compilers[ci].chunk, catch_jump, finally_target)?;
    } else {
        compilers[ci].tries.pop();
        let finally_target = compilers[ci].chunk.here();
        compilers[ci].chunk.emit(OpCode::EnterFinally);
        if let Some(fb) = finally {
            compilers[ci].begin_scope();
            compile_block(compilers, ci, &fb.stmts)?;
            compilers[ci].end_scope();
        }
        compilers[ci].chunk.emit(OpCode::EndTry);
        let _end = compilers[ci].chunk.here();
        patch_try_offset(
            &mut compilers[ci].chunk,
            try_pos + 3,
            operand_end,
            finally_target,
        )?;
        patch_try_offset(
            &mut compilers[ci].chunk,
            try_pos + 5,
            operand_end,
            finally_target,
        )?;
        patch_jump(&mut compilers[ci].chunk, success_jump, finally_target)?;
    }
    Ok(())
}

// ------------------------------------------------------------- functions

fn compile_function(
    compilers: &mut Vec<Compiler>,
    _ci: usize,
    proto: &FnProto,
) -> Result<VmFuncProto, Diagnostic> {
    compilers.push(Compiler::new_function());
    let sub = compilers.len() - 1;
    for p in &proto.params {
        compilers[sub].add_param(&p.name);
    }
    compilers[sub].begin_scope();
    for s in &proto.body.stmts {
        compile_stmt(compilers, sub, s)?;
    }
    compilers[sub].end_scope();
    // Fall-through return null.
    compilers[sub].chunk.emit(OpCode::Null);
    compilers[sub].chunk.emit(OpCode::Return);
    let c = compilers.pop().unwrap();
    // Upvalue descriptors encode a direct-local capture index in 7 bits (bit 7
    // selects direct-local vs enclosing-upvalue). `own_upvalues` counts this
    // function's captured locals; at 129 the index would wrap to entry 0 and
    // silently alias the first captured cell (the tree engine has no such
    // limit). 128 is the representable maximum; reject beyond it cleanly.
    if c.own_upvalues > 128 {
        return Err(Diagnostic::new(
            Phase::Vm,
            format!(
                "too many captured variables in one function (max 128, got {})",
                c.own_upvalues
            ),
        ));
    }
    // Bake the trailing constant defaults into the prototype as values: the
    // runtime fills omitted arguments from these at frame setup.
    let mut defaults = Vec::new();
    for p in proto.params.iter().rev() {
        match &p.default {
            Some(d) => match const_default_value(d) {
                Some(v) => defaults.push(v),
                None => break, // checker guarantees constants; stop defensively
            },
            None => break,
        }
    }
    defaults.reverse();
    /// Evaluate a checker-validated constant default expression into a `Value`.
    /// The semantic checker guarantees this shape; `None` is a defensive fallback.
    fn const_default_value(e: &Expr) -> Option<Value> {
        match e {
            Expr::Int(v, _) => Some(Value::Int(*v)),
            Expr::Float(v, _) => Some(Value::Float(*v)),
            Expr::Str(s, _) => Some(Value::Str(s.clone().into())),
            Expr::Bool(b, _) => Some(Value::Bool(*b)),
            Expr::Null(_) => Some(Value::Null),
            Expr::Unary {
                op: crate::ast::UnOp::Neg,
                expr,
                ..
            } => match &**expr {
                Expr::Int(v, _) => Some(Value::Int(-v)),
                Expr::Float(v, _) => Some(Value::Float(-v)),
                _ => None,
            },
            _ => None,
        }
    }

    Ok(VmFuncProto {
        name: proto.name.clone(),
        arity: proto.params.len(),
        min_arity: proto.min_arity(),
        defaults,
        is_async: proto.is_async,
        upvalues: c.upvalues,
        own_upvalues: c.own_upvalues,
        debug_locals: c.debug_locals,
        chunk: std::sync::Arc::new(c.chunk),
    })
}

fn compile_class(
    compilers: &mut Vec<Compiler>,
    ci: usize,
    decl: &ClassDecl,
) -> Result<VmClassProto, Diagnostic> {
    let mut methods = Vec::new();
    for m in &decl.methods {
        // Constructors do not list `self`; prepend a synthetic one so the
        // ctor frame matches method frames (self at slot 0).
        let proto: FnProto = if m.name.as_deref() == Some("new") {
            let mut p = m.clone();
            p.params.insert(
                0,
                Param {
                    name: "self".to_string(),
                    ty: None,
                    default: None,
                    span: m.span.clone(),
                },
            );
            p
        } else {
            m.clone()
        };
        let f = compile_function(compilers, ci, &proto)?;
        let idx = compilers[ci].chunk.add_function(f);
        methods.push((
            m.name.clone().unwrap_or_default(),
            m.vis,
            idx,
            m.name.as_deref() == Some("new"),
        ));
    }
    Ok(VmClassProto {
        name: decl.name.clone(),
        parent: decl.parent.clone(),
        fields: decl
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.vis))
            .collect(),
        methods,
    })
}

// ------------------------------------------------------------- expressions

fn compile_expr(compilers: &mut Vec<Compiler>, ci: usize, e: &Expr) -> Result<(), Diagnostic> {
    compilers[ci].chunk.set_span(e.span().clone());
    match e {
        // Named arguments are reordered by `crate::lower`; one surviving here
        // is an internal bug, not a program error.
        Expr::NamedArg { span, .. } => {
            return Err(Diagnostic::at(
                Phase::Vm,
                span.clone(),
                "internal error: a named argument reached the compiler without lowering",
            ));
        }
        // Surface-only nodes are removed by `crate::lower` before compilation.
        // (`?.` is a first-class op since F-4 — see the OptField arm below.)
        Expr::If { span, .. }
        | Expr::Coalesce { span, .. }
        | Expr::Match { span, .. }
        | Expr::Propagate(_, span) => {
            return Err(Diagnostic::at(
                Phase::Vm,
                span.clone(),
                "internal error: a surface-only expression reached the bytecode compiler \
                 without lowering (this is a bug in spid3r)",
            ))
        }
        // `obj?.field` — the null-safe dot (F-4): a null receiver and a missing
        // map key read as null; every other failure matches `FieldGet`.
        Expr::OptField { object, name, span } => {
            compile_expr(compilers, ci, object)?;
            compilers[ci].chunk.set_span(span.clone());
            let idx = compilers[ci].chunk.emit_str_const(name);
            compilers[ci].chunk.emit_u16(OpCode::FieldGetSoft, idx);
        }
        Expr::Int(i, _) => {
            let idx = compilers[ci].chunk.emit_const(Value::Int(*i));
            compilers[ci].chunk.emit_u16(OpCode::Constant, idx);
        }
        Expr::Float(f, _) => {
            let idx = compilers[ci].chunk.emit_const(Value::Float(*f));
            compilers[ci].chunk.emit_u16(OpCode::Constant, idx);
        }
        Expr::Str(s, _) => {
            let idx = compilers[ci].chunk.emit_const(Value::Str(s.clone().into()));
            compilers[ci].chunk.emit_u16(OpCode::Constant, idx);
        }
        Expr::Bool(b, _) => {
            compilers[ci]
                .chunk
                .emit(if *b { OpCode::True } else { OpCode::False });
        }
        Expr::Null(_) => compilers[ci].chunk.emit(OpCode::Null),
        Expr::Ident(name, _) => {
            if name == "none" {
                compilers[ci].chunk.emit(OpCode::None);
            } else {
                emit_get(compilers, ci, name);
            }
        }
        Expr::List(items, span) => {
            // The Construct argc operand is one byte; for literals larger than
            // 255 elements, build the first 255 items with `Construct` and
            // append remaining chunks via `Dup` + `Construct` + `Invoke("append", 1)`
            // + `Pop`. Zero new opcodes, exact left-to-right evaluation, O(N) time.
            let list_idx = compilers[ci].chunk.emit_str_const("list");
            if items.len() <= u8::MAX as usize {
                for it in items {
                    compile_expr(compilers, ci, it)?;
                }
                compilers[ci].chunk.set_span(span.clone());
                compilers[ci]
                    .chunk
                    .emit_u16_u8(OpCode::Construct, list_idx, items.len() as u8);
            } else {
                for it in &items[..u8::MAX as usize] {
                    compile_expr(compilers, ci, it)?;
                }
                compilers[ci].chunk.set_span(span.clone());
                compilers[ci]
                    .chunk
                    .emit_u16_u8(OpCode::Construct, list_idx, u8::MAX);
                let append_idx = compilers[ci].chunk.emit_str_const("append");
                for chunk in items[u8::MAX as usize..].chunks(u8::MAX as usize) {
                    compilers[ci].chunk.emit(OpCode::Dup);
                    for it in chunk {
                        compile_expr(compilers, ci, it)?;
                    }
                    compilers[ci].chunk.set_span(span.clone());
                    compilers[ci]
                        .chunk
                        .emit_u16_u8(OpCode::Construct, list_idx, chunk.len() as u8);
                    compilers[ci]
                        .chunk
                        .emit_u16_u8(OpCode::Invoke, append_idx, 1);
                    compilers[ci].chunk.emit(OpCode::Pop);
                }
            }
        }
        Expr::Fn(proto) => {
            let f = compile_function(compilers, ci, proto)?;
            compilers[ci].chunk.set_span(proto.span.clone());
            emit_closure_syncs(compilers, ci, &f);
            let idx = compilers[ci].chunk.add_function(f);
            compilers[ci].chunk.emit_u16(OpCode::Closure, idx);
        }
        Expr::Unary { op, expr, span } => {
            compile_expr(compilers, ci, expr)?;
            compilers[ci].chunk.set_span(span.clone());
            match op {
                UnOp::Neg => compilers[ci].chunk.emit(OpCode::Neg),
                UnOp::Not => compilers[ci].chunk.emit(OpCode::Not),
            }
        }
        Expr::Binary { op, l, r, span } => {
            // SEC-D1: walk left-associative binary spines iteratively so deep
            // chains emit identical bytecode without overflowing a 2 MB stack.
            let mut spine = vec![(*op, r.as_ref(), span)];
            let mut cur = l.as_ref();
            while let Expr::Binary {
                op: lop,
                l: ll,
                r: lr,
                span: lspan,
            } = cur
            {
                spine.push((*lop, lr.as_ref(), lspan));
                cur = ll.as_ref();
            }
            compile_expr(compilers, ci, cur)?;
            while let Some((bop, rhs, bspan)) = spine.pop() {
                compile_expr(compilers, ci, rhs)?;
                compilers[ci].chunk.set_span(bspan.clone());
                let oc = match bop {
                    BinOp::Add => OpCode::Add,
                    BinOp::Sub => OpCode::Sub,
                    BinOp::Mul => OpCode::Mul,
                    BinOp::Div => OpCode::Div,
                    BinOp::Mod => OpCode::Mod,
                    BinOp::Eq => OpCode::Equal,
                    BinOp::Ne => OpCode::NotEqual,
                    BinOp::Lt => OpCode::Less,
                    BinOp::Le => OpCode::LessEq,
                    BinOp::Gt => OpCode::Greater,
                    BinOp::Ge => OpCode::GreaterEq,
                };
                compilers[ci].chunk.emit(oc);
            }
        }
        Expr::Logical { op, l, r, .. } => {
            compile_expr(compilers, ci, l)?;
            match op {
                LogOp::And => {
                    let false_jump = emit_jump(&mut compilers[ci].chunk, OpCode::JumpIfFalse);
                    compile_expr(compilers, ci, r)?;
                    compilers[ci].chunk.emit(OpCode::Truthy);
                    let end_jump = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
                    let f = compilers[ci].chunk.here();
                    patch_jump(&mut compilers[ci].chunk, false_jump, f)?;
                    compilers[ci].chunk.emit(OpCode::False);
                    let end = compilers[ci].chunk.here();
                    patch_jump(&mut compilers[ci].chunk, end_jump, end)?;
                }
                LogOp::Or => {
                    let true_jump = emit_jump(&mut compilers[ci].chunk, OpCode::JumpIfTrue);
                    compile_expr(compilers, ci, r)?;
                    compilers[ci].chunk.emit(OpCode::Truthy);
                    let end_jump = emit_jump(&mut compilers[ci].chunk, OpCode::Jump);
                    let t = compilers[ci].chunk.here();
                    patch_jump(&mut compilers[ci].chunk, true_jump, t)?;
                    compilers[ci].chunk.emit(OpCode::True);
                    let end = compilers[ci].chunk.here();
                    patch_jump(&mut compilers[ci].chunk, end_jump, end)?;
                }
            }
        }
        Expr::Assign {
            target, op, value, ..
        } => compile_assign(compilers, ci, target, *op, value)?,
        // `super(...)` / `super.m(...)`: the parent class's constructor or
        // method, called on the current instance (the frame's `self`).
        Expr::SuperCall {
            parent,
            method,
            args,
            span,
        } => {
            check_argc(span, args.len())?;
            for a in args {
                compile_expr(compilers, ci, a)?;
            }
            compilers[ci].chunk.set_span(span.clone());
            let pidx = compilers[ci].chunk.emit_str_const(parent);
            match method {
                Some(m) => {
                    let midx = compilers[ci].chunk.emit_str_const(m);
                    compilers[ci].chunk.emit_u16_u16_u8(
                        OpCode::SuperMethod,
                        pidx,
                        midx,
                        args.len() as u8,
                    );
                }
                None => {
                    compilers[ci]
                        .chunk
                        .emit_u16_u8(OpCode::SuperCtor, pidx, args.len() as u8);
                }
            }
            return Ok(());
        }
        // A bare `super` is not a value: the checker rejects it.
        Expr::Super { span } => {
            return Err(Diagnostic::at(
                Phase::Semantic,
                span.clone(),
                "super must be called: write super(...) or super.method(...)",
            ));
        }
        Expr::Call {
            callee, args, span, ..
        } => {
            if let Expr::Ident(name, _) = &**callee {
                if matches!(
                    name.as_str(),
                    "ffi_callback" | "dl_open" | "dl_sym" | "dl_close" | "dl_call"
                ) {
                    return Err(Diagnostic::new(
                        Phase::Usage,
                        format!(
                            "'{}' needs a native executable: the bytecode VM cannot call C. \
                             Build with `spid3r build`.",
                            name
                        ),
                    ));
                }
                if is_constructor(name) {
                    check_argc(span, args.len())?;
                    for a in args {
                        compile_expr(compilers, ci, a)?;
                    }
                    compilers[ci].chunk.set_span(span.clone());
                    let idx = compilers[ci].chunk.emit_str_const(name);
                    compilers[ci]
                        .chunk
                        .emit_u16_u8(OpCode::Construct, idx, args.len() as u8);
                    return Ok(());
                }
            }
            compile_expr(compilers, ci, callee)?;
            check_argc(span, args.len())?;
            for a in args {
                compile_expr(compilers, ci, a)?;
            }
            compilers[ci].chunk.set_span(span.clone());
            compilers[ci].chunk.emit_u8(OpCode::Call, args.len() as u8);
        }
        Expr::Method {
            object,
            name,
            args,
            span,
        } => {
            compile_expr(compilers, ci, object)?;
            check_argc(span, args.len())?;
            for a in args {
                compile_expr(compilers, ci, a)?;
            }
            compilers[ci].chunk.set_span(span.clone());
            let idx = compilers[ci].chunk.emit_str_const(name);
            compilers[ci]
                .chunk
                .emit_u16_u8(OpCode::Invoke, idx, args.len() as u8);
        }
        Expr::Index {
            object,
            index,
            span,
        } => {
            compile_expr(compilers, ci, object)?;
            compile_expr(compilers, ci, index)?;
            compilers[ci].chunk.set_span(span.clone());
            compilers[ci].chunk.emit(OpCode::IndexGet);
        }
        Expr::Field { object, name, span } => {
            let mut fields = vec![(name.as_str(), span)];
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
            compile_expr(compilers, ci, cur)?;
            while let Some((fname, fspan)) = fields.pop() {
                compilers[ci].chunk.set_span(fspan.clone());
                let idx = compilers[ci].chunk.emit_str_const(fname);
                compilers[ci].chunk.emit_u16(OpCode::FieldGet, idx);
            }
        }
        Expr::New {
            class, args, span, ..
        } => {
            // `Call` pops the argument(s) first, then the callee, so the class
            // (the callee) must be pushed *before* its arguments.
            emit_get(compilers, ci, class);
            check_argc(span, args.len())?;
            for a in args {
                compile_expr(compilers, ci, a)?;
            }
            compilers[ci].chunk.set_span(span.clone());
            compilers[ci].chunk.emit_u8(OpCode::Call, args.len() as u8);
        }
        Expr::Await(inner, span) => {
            compile_expr(compilers, ci, inner)?;
            compilers[ci].chunk.set_span(span.clone());
            compilers[ci].chunk.emit(OpCode::Await);
        }
        Expr::Spawn { callable, span } => {
            compile_expr(compilers, ci, callable)?;
            compilers[ci].chunk.set_span(span.clone());
            compilers[ci].chunk.emit(OpCode::Spawn);
        }
        Expr::Try { span, .. } => {
            return Err(Diagnostic::at(
                Phase::Vm,
                span.clone(),
                "try expression was not lowered",
            ));
        }
    }
    Ok(())
}

/// The tree interpreter (the oracle) evaluates the RHS before the target's
/// object/index expressions, and the native backend does the same — so for
/// `m[f()] = g()` the observable order is `g()`'s side effects, then `f()`'s.
/// The bytecode must agree: the RHS is compiled first, the target expressions
/// are compiled above it, and the new `Rotate` opcode moves the RHS back to
/// the top (or, for compound assignment, above the old value) so the store
/// opcodes keep their existing stack discipline.
fn compile_assign(
    compilers: &mut Vec<Compiler>,
    ci: usize,
    target: &Expr,
    op: AssignOp,
    value: &Expr,
) -> Result<(), Diagnostic> {
    let value_span = value.span().clone();
    match target {
        Expr::Ident(name, _) => {
            // A bare name has no side effects, so get-then-value (below) is
            // observationally identical to the interpreter's value-then-get.
            if op != AssignOp::Assign {
                emit_get(compilers, ci, name);
                compile_expr(compilers, ci, value)?;
                emit_binop(compilers, ci, op);
            } else {
                compile_expr(compilers, ci, value)?;
            }
            emit_set(compilers, ci, name);
        }
        Expr::Index { object, index, .. } => {
            compile_expr(compilers, ci, value)?;
            compile_expr(compilers, ci, object)?;
            compile_expr(compilers, ci, index)?;
            if op != AssignOp::Assign {
                // Stack: [rhs obj idx]. Duplicate `obj idx` before IndexGet
                // consumes them, so IndexSet still has the target below the
                // old value.
                compilers[ci].chunk.emit(OpCode::Dup2);
                compilers[ci].chunk.emit(OpCode::IndexGet);
                // [rhs obj idx old] -> [obj idx old rhs]: the operator pops
                // rhs first (old op rhs), then IndexSet stores the result.
                compilers[ci].chunk.emit_u8(OpCode::Rotate, 4);
                compilers[ci].chunk.set_span(value_span.clone());
                emit_binop(compilers, ci, op);
            } else {
                // [rhs obj idx] -> [obj idx rhs]: IndexSet's expected order.
                compilers[ci].chunk.emit_u8(OpCode::Rotate, 3);
                compilers[ci].chunk.set_span(value_span.clone());
            }
            compilers[ci].chunk.emit(OpCode::IndexSet);
        }
        Expr::Field { object, name, .. } => {
            compile_expr(compilers, ci, value)?;
            compile_expr(compilers, ci, object)?;
            if op != AssignOp::Assign {
                // Stack: [rhs obj]. Duplicate the object before FieldGet
                // consumes it, so FieldSet still has the target below the old
                // value.
                compilers[ci].chunk.emit(OpCode::Dup);
                let idx = compilers[ci].chunk.emit_str_const(name);
                compilers[ci].chunk.emit_u16(OpCode::FieldGet, idx);
                // [rhs obj old] -> [obj old rhs]: the operator pops rhs first
                // (old op rhs), then FieldSet stores the result.
                compilers[ci].chunk.emit_u8(OpCode::Rotate, 3);
                compilers[ci].chunk.set_span(value_span.clone());
                emit_binop(compilers, ci, op);
            } else {
                // [rhs obj] -> [obj rhs]: FieldSet's expected order.
                compilers[ci].chunk.emit_u8(OpCode::Rotate, 2);
                compilers[ci].chunk.set_span(value_span.clone());
            }
            let idx = compilers[ci].chunk.emit_str_const(name);
            compilers[ci].chunk.emit_u16(OpCode::FieldSet, idx);
        }
        _ => {
            // Invalid target; the semantic pass rejects this. Emit nothing.
        }
    }
    Ok(())
}

fn emit_binop(compilers: &mut [Compiler], ci: usize, op: AssignOp) {
    let oc = match op {
        AssignOp::AddAssign => OpCode::IAdd,
        AssignOp::SubAssign => OpCode::ISub,
        AssignOp::MulAssign => OpCode::IMul,
        AssignOp::DivAssign => OpCode::IDiv,
        AssignOp::ModAssign => OpCode::IMod,
        AssignOp::Assign => return,
    };
    compilers[ci].chunk.emit(oc);
}

// ------------------------------------------------------- name resolution

fn find_local_full(c: &Compiler, name: &str) -> Option<(u8, bool, Option<u8>)> {
    let n = c.locals.len();
    for i in (0..n).rev() {
        if c.locals[i].name == name {
            return Some((i as u8, c.locals[i].is_captured, c.locals[i].upvalue_index));
        }
    }
    None
}

fn find_local_slot(c: &Compiler, name: &str) -> Option<usize> {
    c.locals.iter().rposition(|l| l.name == name)
}

fn capture_local(c: &mut Compiler, slot: usize) -> u8 {
    if let Some(idx) = c.locals[slot].upvalue_index {
        return idx;
    }
    let idx = c.own_upvalues;
    c.own_upvalues = c.own_upvalues.saturating_add(1);
    c.locals[slot].is_captured = true;
    c.locals[slot].upvalue_index = Some(idx);
    // The local's current value lives on the operand stack at `slot`; it must be
    // copied into the newly created cell before the capturing closure runs.
    c.pending_syncs.push((slot, idx));
    idx
}

/// Resolve a name in the enclosing scope of `ci`, returning the upvalue-slot
/// index in `ci` to capture (or `None` if it is a global). Captures the local
/// in the enclosing frame so the cell is shared.
///
/// Upvalue descriptor byte encoding in `VmFuncProto.upvalues`:
/// * Bit 7 == 0 (`0x00..=0x7f`): captures the parent frame's own captured local
///   cell at `own_cells[idx]`.
/// * Bit 7 == 1 (`0x80..=0xff`): captures the parent function's enclosing
///   upvalue cell at `parent.func.upvalues[idx]`, where `idx = byte & 0x7f`.
fn resolve_upvalue(compilers: &mut Vec<Compiler>, ci: usize, name: &str) -> Option<u8> {
    if ci == 0 {
        return None;
    }
    let parent = ci - 1;
    let slot = find_local_slot(&compilers[parent], name);
    if let Some(slot) = slot {
        let up = capture_local(&mut compilers[parent], slot);
        let entry = up & 0x7f;
        if let Some(pos) = compilers[ci].upvalues.iter().position(|&u| u == entry) {
            return Some(pos as u8);
        }
        let my = compilers[ci].upvalues.len() as u8;
        compilers[ci].upvalues.push(entry);
        return Some(my);
    }
    if let Some(grand) = resolve_upvalue(compilers, parent, name) {
        let entry = 0x80 | (grand & 0x7f);
        if let Some(pos) = compilers[ci].upvalues.iter().position(|&u| u == entry) {
            return Some(pos as u8);
        }
        let my = compilers[ci].upvalues.len() as u8;
        compilers[ci].upvalues.push(entry);
        return Some(my);
    }
    None
}

fn resolve_variable(compilers: &mut Vec<Compiler>, ci: usize, name: &str) -> Resolved {
    if let Some((slot, _captured, _upidx)) = find_local_full(&compilers[ci], name) {
        // Always address this frame's own locals via `GetLocal`/`SetLocal`:
        // once a local is captured, `CaptureSync` registers its cell in
        // `frame.captured[slot]` so `GetLocal`/`SetLocal` automatically route
        // through the shared cell while keeping `GetUpvalue`/`SetUpvalue`
        // exclusively for enclosing upvalues (preventing index-space collisions
        // when `own_upvalues` grows after an enclosing upvalue was resolved).
        return Resolved::Local(slot);
    }
    if let Some(up) = resolve_upvalue(compilers, ci, name) {
        return Resolved::Upvalue(up);
    }
    Resolved::Global
}

fn emit_get(compilers: &mut Vec<Compiler>, ci: usize, name: &str) {
    match resolve_variable(compilers, ci, name) {
        Resolved::Local(slot) => compilers[ci].chunk.emit_u8(OpCode::GetLocal, slot),
        Resolved::Upvalue(up) => compilers[ci].chunk.emit_u8(OpCode::GetUpvalue, up),
        Resolved::Global => {
            let idx = compilers[ci].chunk.emit_str_const(name);
            compilers[ci].chunk.emit_u16(OpCode::GetGlobal, idx);
        }
    }
}

fn emit_set(compilers: &mut Vec<Compiler>, ci: usize, name: &str) {
    match resolve_variable(compilers, ci, name) {
        Resolved::Local(slot) => compilers[ci].chunk.emit_u8(OpCode::SetLocal, slot),
        Resolved::Upvalue(up) => compilers[ci].chunk.emit_u8(OpCode::SetUpvalue, up),
        Resolved::Global => {
            let idx = compilers[ci].chunk.emit_str_const(name);
            compilers[ci].chunk.emit_u16(OpCode::SetGlobal, idx);
        }
    }
}

fn define_variable(
    compilers: &mut [Compiler],
    ci: usize,
    name: &str,
    vis: Vis,
) -> Result<(), Diagnostic> {
    if compilers[ci].is_global && compilers[ci].scope_depth == 0 {
        let idx = compilers[ci].chunk.emit_str_const(name);
        compilers[ci].chunk.emit_u16(OpCode::DefineGlobal, idx);
        if vis == Vis::Public {
            compilers[0].public.insert(name.to_string());
        }
    } else {
        compilers[ci].add_local(name)?;
    }
    Ok(())
}

/// Define a **constant** binding. A top-level `const` becomes a global that
/// the VM records as immutable; a local `const` is an ordinary local (the
/// checker already rejects a rebind at compile time).
fn define_const_variable(
    compilers: &mut [Compiler],
    ci: usize,
    name: &str,
    vis: Vis,
) -> Result<(), Diagnostic> {
    if compilers[ci].is_global && compilers[ci].scope_depth == 0 {
        let idx = compilers[ci].chunk.emit_str_const(name);
        compilers[ci].chunk.emit_u16(OpCode::DefineConst, idx);
        if vis == Vis::Public {
            compilers[0].public.insert(name.to_string());
        }
    } else {
        compilers[ci].add_local(name)?;
    }
    Ok(())
}

/// Emit `CaptureSync` for any newly captured locals in `ci`, plus any direct
/// local captures referenced by `f.upvalues` (so that even if an earlier closure
/// in an untaken `if` branch drained `pending_syncs`, this closure still ensures
/// its captured local cells are initialized before `OpCode::Closure`).
fn emit_closure_syncs(compilers: &mut [Compiler], ci: usize, f: &VmFuncProto) {
    let mut emitted = std::collections::HashSet::new();
    let syncs = std::mem::take(&mut compilers[ci].pending_syncs);
    for (slot, idx) in syncs {
        emitted.insert((slot as u8, idx));
        compilers[ci]
            .chunk
            .emit_u8_u8(OpCode::CaptureSync, slot as u8, idx);
    }
    for &u in &f.upvalues {
        if (u & 0x80) == 0 {
            let idx = u & 0x7f;
            if let Some(slot) = compilers[ci]
                .locals
                .iter()
                .rposition(|l| l.upvalue_index == Some(idx))
            {
                let pair = (slot as u8, idx);
                if emitted.insert(pair) {
                    compilers[ci]
                        .chunk
                        .emit_u8_u8(OpCode::CaptureSync, slot as u8, idx);
                }
            }
        }
    }
}

fn emit_pending_syncs(compilers: &mut [Compiler], ci: usize) {
    let syncs = std::mem::take(&mut compilers[ci].pending_syncs);
    for (slot, idx) in syncs {
        compilers[ci]
            .chunk
            .emit_u8_u8(OpCode::CaptureSync, slot as u8, idx);
    }
}

// --------------------------------------------------------------- jump util

fn emit_jump(chunk: &mut Chunk, op: OpCode) -> usize {
    chunk.emit(op);
    chunk.code.push(0);
    chunk.code.push(0);
    chunk.code.len() - 2
}

fn patch_jump(chunk: &mut Chunk, operand_pos: usize, target: usize) -> Result<(), Diagnostic> {
    let diff = target as i64 - (operand_pos as i64 + 2);
    // Jump offsets are 2-byte i16 operands; a function body larger than 32 KiB
    // would previously wrap silently and produce a mis-jumping chunk.
    let off = i16::try_from(diff).map_err(|_| {
        Diagnostic::new(
            Phase::Vm,
            "function body too large: bytecode exceeds the 32 KiB jump range (split the function)",
        )
    })?;
    chunk.patch_i16(operand_pos, off);
    Ok(())
}

/// Same range guarantee as `patch_jump`, for the try/catch/finally handler
/// offsets (also 2-byte i16 operands): a try body larger than 32 KiB used to
/// wrap the offset silently and route the handler to a corrupt target.
fn patch_try_offset(
    chunk: &mut Chunk,
    operand_pos: usize,
    from: usize,
    target: usize,
) -> Result<(), Diagnostic> {
    let diff = target as i64 - from as i64;
    let off = i16::try_from(diff).map_err(|_| {
        Diagnostic::new(
            Phase::Vm,
            "function body too large: bytecode exceeds the 32 KiB jump range (split the function)",
        )
    })?;
    chunk.patch_i16(operand_pos, off);
    Ok(())
}
