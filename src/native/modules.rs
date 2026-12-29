//! AOT module flattening: resolve `import "name";` and inline the module's
//! top-level declarations into one self-contained `Program` before codegen.
//!
//! The bytecode compiler embeds imported modules into `.matrixc` (see
//! [`crate::vm::compiler`]); the AOT backend instead merges them at the AST
//! level, so [`crate::native::ir::build_module`] sees a single module with
//! every dependency present (transitively) and needs no runtime import
//! window. Visibility is already enforced by the semantic pass, which runs
//! before this flattening in the `build` flow, so a program that reaches here
//! only imports public names.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ast::{Block, CatchClause, Expr, FnProto, MatchArm, Pattern, Program, Stmt, Vis};
use crate::diagnostics::{Diagnostic, Phase, Span};

/// Recursively inline the declarations of every imported module into a single
/// program. `Stmt::Import` statements are expanded; all other statements pass
/// through unchanged. Each module is inlined at most once (dedup by canonical
/// path); a cycle is reported like the bytecode path does.
pub fn flatten_imports(program: &Program, importer_file: &str) -> Result<Program, Diagnostic> {
    let mut out: Vec<Stmt> = Vec::new();
    let mut done: HashSet<PathBuf> = HashSet::new();
    let mut aliased_modules: HashMap<PathBuf, (String, OwnTops)> = HashMap::new();
    let mut emitted_bindings: HashSet<(PathBuf, String)> = HashSet::new();
    // A Vec, not a HashSet: the cycle diagnostic prints the chain in order.
    // Import depth is tiny, so `contains` being O(n) does not matter.
    let mut in_progress: Vec<PathBuf> = Vec::new();
    // Seeded unconditionally so element 0 is always the program entry, which
    // is what `cycle_chain` relies on. `canonical_key` falls back to the raw
    // path when the file does not exist (a synthetic payload name).
    in_progress.push(crate::modules::canonical_key(&PathBuf::from(importer_file)));
    let mut parsed_cache = crate::modules::ParsedModuleCache::default();
    let mut priv_counter = 0usize;
    let mut mod_counter = 0usize;
    let mut ns_counter = 0usize;
    let root_renames: HashMap<String, String> = HashMap::new();
    flatten_stmts(
        &program.stmts,
        importer_file,
        &mut out,
        &mut done,
        &mut aliased_modules,
        &mut emitted_bindings,
        &mut in_progress,
        &mut parsed_cache,
        &mut priv_counter,
        &mut mod_counter,
        &mut ns_counter,
        &root_renames,
    )?;
    Ok(Program {
        stmts: out,
        strict_types: program.strict_types,
    })
}

/// Allocate unique program-wide names for every aliased/selective import
/// declared directly inside an imported module so two modules using the same
/// alias name (e.g. `import "a1" as x;` and `import "a2" as x;`) never collide
/// in the flattened AOT program (`BUG-002`). The entry program's own aliases
/// stay unmangled.
fn collect_module_import_renames(
    stmts: &[Stmt],
    ns_counter: &mut usize,
) -> HashMap<String, String> {
    let mut renames = HashMap::new();
    for s in stmts {
        if let Stmt::Import {
            alias: Some(alias_name),
            ..
        } = s
        {
            if let Some(sels) = crate::modules::parse_import_selections(alias_name) {
                for (_, loc) in sels {
                    if !renames.contains_key(&loc) {
                        renames.insert(loc.clone(), format!("__ns_{}_{}", *ns_counter, loc));
                        *ns_counter += 1;
                    }
                }
            } else if !renames.contains_key(alias_name) {
                renames.insert(
                    alias_name.clone(),
                    format!("__ns_{}_{}", *ns_counter, alias_name),
                );
                *ns_counter += 1;
            }
        }
    }
    renames
}

#[allow(clippy::too_many_arguments)]
fn flatten_stmts(
    stmts: &[Stmt],
    importer_file: &str,
    out: &mut Vec<Stmt>,
    done: &mut HashSet<PathBuf>,
    aliased_modules: &mut HashMap<PathBuf, (String, OwnTops)>,
    emitted_bindings: &mut HashSet<(PathBuf, String)>,
    in_progress: &mut Vec<PathBuf>,
    parsed_cache: &mut crate::modules::ParsedModuleCache,
    priv_counter: &mut usize,
    mod_counter: &mut usize,
    ns_counter: &mut usize,
    current_renames: &HashMap<String, String>,
) -> Result<(), Diagnostic> {
    // COMP-01: pre-parse sibling imports concurrently before deterministic
    // topological flattening.
    let batch: Vec<PathBuf> = stmts
        .iter()
        .filter_map(|s| match s {
            Stmt::Import { path, alias, span } => crate::modules::resolve::resolve_import(
                importer_file,
                path,
                alias.as_deref(),
                span.file.as_ref(),
                &[],
            )
            .ok()
            .map(|r| r.path),
            _ => None,
        })
        .collect();
    crate::modules::pre_parse_into_cache(&batch, parsed_cache);
    for s in stmts {
        if let Stmt::Import { path, alias, span } = s {
            if let Some(alias_name) = alias {
                // The one resolver, shared with the tree interpreter and
                // both VM paths; see `crate::modules::resolve`.
                let resolved = crate::modules::resolve::resolve_import(
                    importer_file,
                    path,
                    Some(alias_name),
                    span.file.as_ref(),
                    &[],
                )?
                .path;
                let canon = crate::modules::canonical_key(&resolved);
                let selections = crate::modules::parse_import_selections(alias_name);
                if !aliased_modules.contains_key(&canon) {
                    if in_progress.contains(&canon) {
                        // Same phase + message as the tree and the VM.
                        let chain = crate::modules::cycle_chain(in_progress);
                        return Err(Diagnostic::new(
                            Phase::Semantic,
                            crate::modules::circular_import_message(&chain, path),
                        ));
                    }
                    let resolved_str = resolved.to_string_lossy().to_string();
                    let module: Arc<Program> = if let Some(cached) = parsed_cache.get(&canon) {
                        Arc::clone(cached)
                    } else {
                        // `read_module_source`, not `fs::read_to_string`: an embedded
                        // module's path is the synthetic `<stdlib>/name.matrix` marker,
                        // which only this reader understands.
                        let src = crate::modules::read_module_source(&resolved).map_err(|e| {
                            Diagnostic::new(
                                Phase::Semantic,
                                format!("cannot import '{}': {}", path, e),
                            )
                        })?;
                        let file_id: Arc<str> = Arc::from(resolved_str.as_str());
                        let p = Arc::new(crate::parser::parse_file(&src, file_id)?);
                        parsed_cache.insert(canon.clone(), Arc::clone(&p));
                        p
                    };
                    crate::semantic::check_file(&module, false, &resolved_str)?;
                    let lowered = crate::lower::lower(&module);
                    // The namespace's export set is the module's OWN top-level
                    // declarations, collected BEFORE nested flattening: a module
                    // that plain-imports another does not re-export that module's
                    // names (the tree/VM build the namespace from the module's
                    // declared exports, so `mid.LIB_TAG` is an error when `mid_mod`
                    // merely plain-imports `mod_lib`).
                    let own_tops = own_top_decls(&lowered.stmts);
                    // Unique canonical module prefix (BUG-002): never derived from
                    // the caller's alias so two files importing different modules
                    // under the same alias never collide, and one module imported
                    // under two aliases shares a single instance.
                    let mod_prefix = format!("__mod_{}_", *mod_counter);
                    *mod_counter += 1;
                    let child_renames = collect_module_import_renames(&lowered.stmts, ns_counter);
                    in_progress.push(canon.clone());
                    let mut scopes: Vec<HashSet<String>> = Vec::new();
                    for s in &lowered.stmts {
                        if matches!(s, Stmt::Import { .. }) {
                            flatten_stmts(
                                std::slice::from_ref(s),
                                &resolved_str,
                                out,
                                done,
                                aliased_modules,
                                emitted_bindings,
                                in_progress,
                                parsed_cache,
                                priv_counter,
                                mod_counter,
                                ns_counter,
                                &child_renames,
                            )?;
                        } else if let Stmt::Fn(p) = s {
                            if p.is_extern {
                                let rewritten = rewrite_extern_fn(
                                    p,
                                    &mod_prefix,
                                    &own_tops.names,
                                    &child_renames,
                                );
                                out.push(Stmt::Fn(Box::new(rewritten.clone())));
                                if let Some(wrapper) = extern_alias_wrapper(&rewritten, &mod_prefix)
                                {
                                    out.push(Stmt::Fn(Box::new(wrapper)));
                                }
                            } else {
                                out.push(rewrite_top_stmt(
                                    s,
                                    &mod_prefix,
                                    &own_tops.names,
                                    &child_renames,
                                    &mut scopes,
                                ));
                            }
                        } else {
                            out.push(rewrite_top_stmt(
                                s,
                                &mod_prefix,
                                &own_tops.names,
                                &child_renames,
                                &mut scopes,
                            ));
                        }
                    }
                    in_progress.retain(|p| p != &canon);
                    aliased_modules.insert(canon.clone(), (mod_prefix, own_tops));
                }
                let (mod_prefix, own_tops) = aliased_modules.get(&canon).unwrap();
                if let Some(sels) = selections {
                    // `import { a, b as c } from "m";`: bind each selected own
                    // export to its (module-scoped) local name.
                    append_selection_bindings(
                        out,
                        mod_prefix,
                        own_tops,
                        &sels,
                        current_renames,
                        &canon,
                        emitted_bindings,
                        span,
                    );
                } else {
                    let bound_name = current_renames
                        .get(alias_name)
                        .map(String::as_str)
                        .unwrap_or(alias_name.as_str());
                    if emitted_bindings.insert((canon.clone(), bound_name.to_string())) {
                        out.push(build_namespace_const(
                            bound_name, alias_name, mod_prefix, own_tops, span,
                        ));
                    }
                }
                continue;
            }
            let resolved = crate::modules::resolve::resolve_import(
                importer_file,
                path,
                alias.as_deref(),
                span.file.as_ref(),
                &[],
            )?
            .path;
            let canon = crate::modules::canonical_key(&resolved);
            if done.contains(&canon) {
                continue; // already inlined by another importer
            }
            if in_progress.contains(&canon) {
                let chain = crate::modules::cycle_chain(in_progress);
                return Err(Diagnostic::new(
                    Phase::Semantic,
                    crate::modules::circular_import_message(&chain, path),
                ));
            }
            let resolved_str = resolved.to_string_lossy().to_string();
            let module: Arc<Program> = if let Some(cached) = parsed_cache.get(&canon) {
                Arc::clone(cached)
            } else {
                let src = crate::modules::read_module_source(&resolved).map_err(|e| {
                    Diagnostic::new(Phase::Semantic, format!("cannot import '{}': {}", path, e))
                })?;
                let file_id: Arc<str> = Arc::from(resolved_str.as_str());
                let p = Arc::new(crate::parser::parse_file(&src, file_id)?);
                parsed_cache.insert(canon.clone(), Arc::clone(&p));
                p
            };
            crate::semantic::check_file(&module, false, &resolved_str)?;
            // Same seam as the other backends: an imported module is lowered
            // before its statements are flattened into the caller.
            let lowered = crate::lower::lower(&module);
            let priv_names = own_private_decls(&lowered.stmts);
            let child_renames = collect_module_import_renames(&lowered.stmts, ns_counter);
            in_progress.push(canon.clone());
            if priv_names.is_empty() && child_renames.is_empty() {
                flatten_stmts(
                    &lowered.stmts,
                    &resolved_str,
                    out,
                    done,
                    aliased_modules,
                    emitted_bindings,
                    in_progress,
                    parsed_cache,
                    priv_counter,
                    mod_counter,
                    ns_counter,
                    &child_renames,
                )?;
            } else {
                // p2_t4 + BUG-002: mangle private top-level declarations and
                // local import aliases in plain-imported modules so two modules
                // never collide when flattened into one AOT program.
                let prefix = if priv_names.is_empty() {
                    String::new()
                } else {
                    let p = format!("__priv_{}_", *priv_counter);
                    *priv_counter += 1;
                    p
                };
                let mut scopes: Vec<HashSet<String>> = Vec::new();
                for ms in &lowered.stmts {
                    if matches!(ms, Stmt::Import { .. }) {
                        flatten_stmts(
                            std::slice::from_ref(ms),
                            &resolved_str,
                            out,
                            done,
                            aliased_modules,
                            emitted_bindings,
                            in_progress,
                            parsed_cache,
                            priv_counter,
                            mod_counter,
                            ns_counter,
                            &child_renames,
                        )?;
                    } else if let Stmt::Fn(p) = ms {
                        if p.is_extern {
                            let rewritten =
                                rewrite_extern_fn(p, &prefix, &priv_names, &child_renames);
                            out.push(Stmt::Fn(Box::new(rewritten)));
                        } else {
                            out.push(rewrite_top_stmt(
                                ms,
                                &prefix,
                                &priv_names,
                                &child_renames,
                                &mut scopes,
                            ));
                        }
                    } else {
                        out.push(rewrite_top_stmt(
                            ms,
                            &prefix,
                            &priv_names,
                            &child_renames,
                            &mut scopes,
                        ));
                    }
                }
            }
            in_progress.retain(|p| p != &canon);
            done.insert(canon);
        } else {
            out.push(s.clone());
        }
    }
    Ok(())
}

/// The module's OWN top-level declarations — the namespace's export set.
/// Transitively plain-imported names are deliberately absent: the tree/VM
/// build a namespace from the module's declared exports only, so a module that
/// plain-imports another does not re-export that module's names.
struct OwnTops {
    /// Every own top-level name (functions, classes, lets, consts), mangled or
    /// not — the rewrite set for references inside the module's own code.
    names: HashSet<String>,
    /// Own names declared `public` — what the namespace map exposes.
    public_exports: Vec<String>,
    /// Own `public const` names — namespace bindings are frozen like the
    /// module's own constants.
    consts: HashSet<String>,
}

fn own_private_decls(stmts: &[Stmt]) -> HashSet<String> {
    let mut names = HashSet::new();
    for s in stmts {
        match s {
            Stmt::Fn(p) if p.vis == Vis::Private && !p.is_extern => {
                if let Some(name) = &p.name {
                    names.insert(name.clone());
                }
            }
            Stmt::Class(c) if c.vis == Vis::Private => {
                names.insert(c.name.clone());
            }
            Stmt::Let {
                vis: Vis::Private,
                name,
                ..
            }
            | Stmt::Const {
                vis: Vis::Private,
                name,
                ..
            } => {
                names.insert(name.clone());
            }
            _ => {}
        }
    }
    names
}

fn own_top_decls(stmts: &[Stmt]) -> OwnTops {
    let mut names = HashSet::new();
    let mut public_exports = Vec::new();
    let mut consts = HashSet::new();
    for s in stmts {
        match s {
            Stmt::Fn(p) => {
                if let Some(name) = &p.name {
                    // `extern fn` links against verbatim C symbols and must never
                    // be mangled; still export `public extern fn` through aliases
                    // via a prefixed Spid3r wrapper.
                    if !p.is_extern {
                        names.insert(name.clone());
                    }
                    if p.vis == Vis::Public {
                        public_exports.push(name.clone());
                    }
                }
            }
            Stmt::Class(c) => {
                names.insert(c.name.clone());
                if c.vis == Vis::Public {
                    public_exports.push(c.name.clone());
                }
            }
            Stmt::Let { vis, name, .. } => {
                names.insert(name.clone());
                if *vis == Vis::Public {
                    public_exports.push(name.clone());
                }
            }
            Stmt::Const { vis, name, .. } => {
                names.insert(name.clone());
                if *vis == Vis::Public {
                    public_exports.push(name.clone());
                    consts.insert(name.clone());
                }
            }
            // Nested imports are expanded elsewhere; they contribute nothing
            // to this module's export set.
            _ => {}
        }
    }
    OwnTops {
        names,
        public_exports,
        consts,
    }
}

/// The `alias` binding: a frozen namespace map of the module's public exports
/// (`module_namespace` is the shared constructor the tree/VM paths use too),
/// bound as a private const so rebinding the alias is a const violation.
fn build_namespace_const(
    bound_name: &str,
    display_alias: &str,
    mod_prefix: &str,
    own: &OwnTops,
    span: &Span,
) -> Stmt {
    let mut map_args: Vec<Expr> = Vec::with_capacity(own.public_exports.len() * 2 + 2);
    // LB-25: record the user-facing alias name on the namespace map so
    // missing-member diagnostics report `module '<alias>' has no public function '<name>'`.
    map_args.push(Expr::Str("__spid3r_ns__".to_string(), span.clone()));
    map_args.push(Expr::Str(display_alias.to_string(), span.clone()));
    for exp in &own.public_exports {
        map_args.push(Expr::Str(exp.clone(), span.clone()));
        map_args.push(Expr::Ident(format!("{}{}", mod_prefix, exp), span.clone()));
    }
    Stmt::Const {
        vis: Vis::Private,
        name: bound_name.to_string(),
        ty: None,
        value: Expr::Call {
            callee: Box::new(Expr::Ident("module_namespace".to_string(), span.clone())),
            type_args: Vec::new(),
            args: map_args,
            span: span.clone(),
        },
        span: span.clone(),
    }
}

/// `import { a, b as c } from "m";`: bind each selected own export to its
/// (module-scoped) local name. Consts bind as consts (frozen), everything else
/// as lets — mirroring what the plain-import path does with the same names.
#[allow(clippy::too_many_arguments)]
fn append_selection_bindings(
    out: &mut Vec<Stmt>,
    prefix: &str,
    own: &OwnTops,
    selections: &[(String, String)],
    current_renames: &HashMap<String, String>,
    canon: &Path,
    emitted_bindings: &mut HashSet<(PathBuf, String)>,
    span: &Span,
) {
    for (exp, loc) in selections {
        if !own.names.contains(exp) && !own.public_exports.iter().any(|n| n == exp) {
            continue;
        }
        let bound_name = current_renames.get(loc).unwrap_or(loc);
        if !emitted_bindings.insert((canon.to_path_buf(), bound_name.clone())) {
            continue;
        }
        let target = Expr::Ident(format!("{}{}", prefix, exp), span.clone());
        if own.consts.contains(exp) {
            out.push(Stmt::Const {
                vis: Vis::Private,
                name: bound_name.clone(),
                ty: None,
                value: target,
                span: span.clone(),
            });
        } else {
            out.push(Stmt::Let {
                vis: Vis::Private,
                name: bound_name.clone(),
                ty: None,
                value: Some(target),
                span: span.clone(),
            });
        }
    }
}

fn rewrite_type_expr(
    te: &crate::ast::TypeExpr,
    prefix: &str,
    top_names: &HashSet<String>,
    alias_renames: &HashMap<String, String>,
) -> crate::ast::TypeExpr {
    let name = if top_names.contains(&te.name) {
        format!("{}{}", prefix, te.name)
    } else if let Some(renamed) = alias_renames.get(&te.name) {
        renamed.clone()
    } else {
        te.name.clone()
    };
    crate::ast::TypeExpr {
        name,
        args: te
            .args
            .iter()
            .map(|a| rewrite_type_expr(a, prefix, top_names, alias_renames))
            .collect(),
        nullable: te.nullable,
        union: te
            .union
            .iter()
            .map(|u| rewrite_type_expr(u, prefix, top_names, alias_renames))
            .collect(),
        span: te.span.clone(),
    }
}

fn rewrite_extern_fn(
    p: &FnProto,
    prefix: &str,
    top_names: &HashSet<String>,
    alias_renames: &HashMap<String, String>,
) -> FnProto {
    let params = p
        .params
        .iter()
        .map(|param| crate::ast::Param {
            ty: param
                .ty
                .as_ref()
                .map(|t| Box::new(rewrite_type_expr(t, prefix, top_names, alias_renames))),
            ..param.clone()
        })
        .collect();
    let ret = p
        .ret
        .as_ref()
        .map(|t| Box::new(rewrite_type_expr(t, prefix, top_names, alias_renames)));
    FnProto {
        params,
        ret,
        ..p.clone()
    }
}

/// For `public extern fn foo(...)`, emit a prefixed Spid3r wrapper so
/// `alias.foo(...)` and selective imports call the unmangled C symbol cleanly.
fn extern_alias_wrapper(p: &FnProto, prefix: &str) -> Option<FnProto> {
    if p.vis != Vis::Public || p.is_variadic {
        return None;
    }
    let orig_name = p.name.as_ref()?;
    let sp = p.span.clone();
    let arg_exprs: Vec<Expr> = p
        .params
        .iter()
        .map(|param| Expr::Ident(param.name.clone(), sp.clone()))
        .collect();
    let call = Expr::Call {
        callee: Box::new(Expr::Ident(orig_name.clone(), sp.clone())),
        type_args: Vec::new(),
        args: arg_exprs,
        span: sp.clone(),
    };
    let body_stmt = if p.ret.is_some() {
        Stmt::Return {
            value: Some(call),
            span: sp.clone(),
        }
    } else {
        Stmt::Expr(call)
    };
    Some(FnProto {
        vis: Vis::Private,
        is_async: false,
        is_extern: false,
        is_variadic: false,
        name: Some(format!("{}{}", prefix, orig_name)),
        params: p.params.clone(),
        ret: p.ret.clone(),
        type_params: Vec::new(),
        type_bounds: Vec::new(),
        body: Block {
            stmts: vec![body_stmt],
            span: sp.clone(),
        },
        span: sp,
    })
}

fn is_shadowed(name: &str, scopes: &[HashSet<String>]) -> bool {
    scopes.iter().any(|s| s.contains(name))
}

fn rewrite_top_stmt(
    s: &Stmt,
    prefix: &str,
    top_names: &HashSet<String>,
    alias_renames: &HashMap<String, String>,
    scopes: &mut Vec<HashSet<String>>,
) -> Stmt {
    match s {
        Stmt::Fn(p) => {
            let mut p2 = rewrite_fn_proto(p, prefix, top_names, alias_renames, scopes);
            if let Some(name) = &p.name {
                if top_names.contains(name) {
                    p2.name = Some(format!("{}{}", prefix, name));
                }
            }
            Stmt::Fn(Box::new(p2))
        }
        Stmt::Let {
            vis,
            name,
            ty,
            value,
            span,
        } => Stmt::Let {
            vis: *vis,
            name: if top_names.contains(name) {
                format!("{}{}", prefix, name)
            } else {
                name.clone()
            },
            ty: ty.clone(),
            value: value
                .as_ref()
                .map(|v| rewrite_expr(v, prefix, top_names, alias_renames, scopes)),
            span: span.clone(),
        },
        Stmt::Const {
            vis,
            name,
            ty,
            value,
            span,
        } => Stmt::Const {
            vis: *vis,
            name: if top_names.contains(name) {
                format!("{}{}", prefix, name)
            } else {
                name.clone()
            },
            ty: ty.clone(),
            value: rewrite_expr(value, prefix, top_names, alias_renames, scopes),
            span: span.clone(),
        },
        Stmt::Class(c) => {
            let mut c2 = c.clone();
            if top_names.contains(&c.name) {
                c2.name = format!("{}{}", prefix, c.name);
            }
            if let Some(parent) = &c.parent {
                if top_names.contains(parent) {
                    c2.parent = Some(format!("{}{}", prefix, parent));
                } else if let Some(renamed) = alias_renames.get(parent) {
                    c2.parent = Some(renamed.clone());
                }
            }
            c2.methods = c
                .methods
                .iter()
                .map(|m| rewrite_fn_proto(m, prefix, top_names, alias_renames, scopes))
                .collect();
            Stmt::Class(c2)
        }
        other => rewrite_stmt_in_scope(other, prefix, top_names, alias_renames, scopes),
    }
}

fn rewrite_fn_proto(
    p: &FnProto,
    prefix: &str,
    top_names: &HashSet<String>,
    alias_renames: &HashMap<String, String>,
    scopes: &mut Vec<HashSet<String>>,
) -> FnProto {
    let mut param_scope = HashSet::new();
    let params = p
        .params
        .iter()
        .map(|param| {
            let default = param
                .default
                .as_ref()
                .map(|d| Box::new(rewrite_expr(d, prefix, top_names, alias_renames, scopes)));
            param_scope.insert(param.name.clone());
            crate::ast::Param {
                default,
                ..param.clone()
            }
        })
        .collect();
    scopes.push(param_scope);
    let body = rewrite_block(&p.body, prefix, top_names, alias_renames, scopes);
    scopes.pop();
    FnProto {
        params,
        body,
        ..p.clone()
    }
}

fn rewrite_block(
    b: &Block,
    prefix: &str,
    top_names: &HashSet<String>,
    alias_renames: &HashMap<String, String>,
    scopes: &mut Vec<HashSet<String>>,
) -> Block {
    scopes.push(HashSet::new());
    let mut stmts = Vec::with_capacity(b.stmts.len());
    for s in &b.stmts {
        stmts.push(rewrite_stmt_in_scope(
            s,
            prefix,
            top_names,
            alias_renames,
            scopes,
        ));
    }
    scopes.pop();
    Block {
        stmts,
        span: b.span.clone(),
    }
}

fn rewrite_stmt_in_scope(
    s: &Stmt,
    prefix: &str,
    top_names: &HashSet<String>,
    alias_renames: &HashMap<String, String>,
    scopes: &mut Vec<HashSet<String>>,
) -> Stmt {
    match s {
        Stmt::Fn(p) => {
            if let Some(name) = &p.name {
                if let Some(cur) = scopes.last_mut() {
                    cur.insert(name.clone());
                }
            }
            Stmt::Fn(Box::new(rewrite_fn_proto(
                p,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )))
        }
        Stmt::Let {
            vis,
            name,
            ty,
            value,
            span,
        } => {
            let value = value
                .as_ref()
                .map(|v| rewrite_expr(v, prefix, top_names, alias_renames, scopes));
            if let Some(cur) = scopes.last_mut() {
                cur.insert(name.clone());
            }
            Stmt::Let {
                vis: *vis,
                name: name.clone(),
                ty: ty.clone(),
                value,
                span: span.clone(),
            }
        }
        Stmt::Const {
            vis,
            name,
            ty,
            value,
            span,
        } => {
            let value = rewrite_expr(value, prefix, top_names, alias_renames, scopes);
            if let Some(cur) = scopes.last_mut() {
                cur.insert(name.clone());
            }
            Stmt::Const {
                vis: *vis,
                name: name.clone(),
                ty: ty.clone(),
                value,
                span: span.clone(),
            }
        }
        Stmt::If {
            cond,
            then,
            elifs,
            els,
            span,
        } => Stmt::If {
            cond: Box::new(rewrite_expr(cond, prefix, top_names, alias_renames, scopes)),
            then: Box::new(rewrite_block(
                then,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            elifs: elifs
                .iter()
                .map(|(c, b)| {
                    (
                        rewrite_expr(c, prefix, top_names, alias_renames, scopes),
                        rewrite_block(b, prefix, top_names, alias_renames, scopes),
                    )
                })
                .collect(),
            els: els
                .as_ref()
                .map(|b| Box::new(rewrite_block(b, prefix, top_names, alias_renames, scopes))),
            span: span.clone(),
        },
        Stmt::While {
            label,
            cond,
            body,
            span,
        } => Stmt::While {
            label: label.clone(),
            cond: Box::new(rewrite_expr(cond, prefix, top_names, alias_renames, scopes)),
            body: Box::new(rewrite_block(
                body,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            span: span.clone(),
        },
        Stmt::ForIn {
            label,
            var,
            var2,
            iter,
            body,
            span,
        } => {
            let iter = rewrite_expr(iter, prefix, top_names, alias_renames, scopes);
            let mut loop_scope = HashSet::new();
            loop_scope.insert(var.clone());
            if let Some(v2) = var2 {
                loop_scope.insert(v2.clone());
            }
            scopes.push(loop_scope);
            let body = rewrite_block(body, prefix, top_names, alias_renames, scopes);
            scopes.pop();
            Stmt::ForIn {
                label: label.clone(),
                var: var.clone(),
                var2: var2.clone(),
                iter: Box::new(iter),
                body: Box::new(body),
                span: span.clone(),
            }
        }
        Stmt::ForC {
            label,
            init,
            cond,
            post,
            body,
            span,
        } => {
            scopes.push(HashSet::new());
            let init = Box::new(rewrite_stmt_in_scope(
                init,
                prefix,
                top_names,
                alias_renames,
                scopes,
            ));
            let cond = rewrite_expr(cond, prefix, top_names, alias_renames, scopes);
            let post = rewrite_expr(post, prefix, top_names, alias_renames, scopes);
            let body = rewrite_block(body, prefix, top_names, alias_renames, scopes);
            scopes.pop();
            Stmt::ForC {
                label: label.clone(),
                init,
                cond: Box::new(cond),
                post: Box::new(post),
                body: Box::new(body),
                span: span.clone(),
            }
        }
        Stmt::Return { value, span } => Stmt::Return {
            value: value
                .as_ref()
                .map(|v| rewrite_expr(v, prefix, top_names, alias_renames, scopes)),
            span: span.clone(),
        },
        Stmt::Block(b) => Stmt::Block(rewrite_block(b, prefix, top_names, alias_renames, scopes)),
        Stmt::Expr(e) => Stmt::Expr(rewrite_expr(e, prefix, top_names, alias_renames, scopes)),
        Stmt::Spawn { callable, span } => Stmt::Spawn {
            callable: rewrite_expr(callable, prefix, top_names, alias_renames, scopes),
            span: span.clone(),
        },
        Stmt::Try {
            body,
            catch,
            finally,
            span,
        } => {
            let body = rewrite_block(body, prefix, top_names, alias_renames, scopes);
            let catch = catch.as_ref().map(|c| {
                let mut catch_scope = HashSet::new();
                catch_scope.insert(c.name.clone());
                scopes.push(catch_scope);
                let cbody = rewrite_block(&c.body, prefix, top_names, alias_renames, scopes);
                scopes.pop();
                CatchClause {
                    name: c.name.clone(),
                    body: cbody,
                    span: c.span.clone(),
                }
            });
            let finally = finally
                .as_ref()
                .map(|f| rewrite_block(f, prefix, top_names, alias_renames, scopes));
            Stmt::Try {
                body: Box::new(body),
                catch: catch.map(Box::new),
                finally: finally.map(Box::new),
                span: span.clone(),
            }
        }
        Stmt::Throw { value, span } => Stmt::Throw {
            value: rewrite_expr(value, prefix, top_names, alias_renames, scopes),
            span: span.clone(),
        },
        other => other.clone(),
    }
}

fn rewrite_expr(
    e: &Expr,
    prefix: &str,
    top_names: &HashSet<String>,
    alias_renames: &HashMap<String, String>,
    scopes: &mut Vec<HashSet<String>>,
) -> Expr {
    match e {
        Expr::Ident(name, sp) => {
            if !is_shadowed(name, scopes) {
                if top_names.contains(name) {
                    return Expr::Ident(format!("{}{}", prefix, name), sp.clone());
                }
                if let Some(renamed) = alias_renames.get(name) {
                    return Expr::Ident(renamed.clone(), sp.clone());
                }
            }
            e.clone()
        }
        Expr::List(items, sp) => Expr::List(
            items
                .iter()
                .map(|it| rewrite_expr(it, prefix, top_names, alias_renames, scopes))
                .collect(),
            sp.clone(),
        ),
        Expr::Fn(p) => Expr::Fn(Box::new(rewrite_fn_proto(
            p,
            prefix,
            top_names,
            alias_renames,
            scopes,
        ))),
        Expr::Unary { op, expr, span } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_expr(expr, prefix, top_names, alias_renames, scopes)),
            span: span.clone(),
        },
        Expr::Binary { op, l, r, span } => Expr::Binary {
            op: *op,
            l: Box::new(rewrite_expr(l, prefix, top_names, alias_renames, scopes)),
            r: Box::new(rewrite_expr(r, prefix, top_names, alias_renames, scopes)),
            span: span.clone(),
        },
        Expr::Logical { op, l, r, span } => Expr::Logical {
            op: *op,
            l: Box::new(rewrite_expr(l, prefix, top_names, alias_renames, scopes)),
            r: Box::new(rewrite_expr(r, prefix, top_names, alias_renames, scopes)),
            span: span.clone(),
        },
        Expr::Assign {
            target,
            op,
            value,
            span,
        } => Expr::Assign {
            target: Box::new(rewrite_expr(
                target,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            op: *op,
            value: Box::new(rewrite_expr(
                value,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            span: span.clone(),
        },
        Expr::Call {
            callee,
            type_args,
            args,
            span,
        } => {
            let callee = match callee.as_ref() {
                Expr::Ident(name, _) if crate::value::collections::is_constructor(name) => {
                    callee.clone()
                }
                other => Box::new(rewrite_expr(
                    other,
                    prefix,
                    top_names,
                    alias_renames,
                    scopes,
                )),
            };
            Expr::Call {
                callee,
                type_args: type_args.clone(),
                args: args
                    .iter()
                    .map(|a| rewrite_expr(a, prefix, top_names, alias_renames, scopes))
                    .collect(),
                span: span.clone(),
            }
        }
        Expr::Method {
            object,
            name,
            args,
            span,
        } => Expr::Method {
            object: Box::new(rewrite_expr(
                object,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            name: name.clone(),
            args: args
                .iter()
                .map(|a| rewrite_expr(a, prefix, top_names, alias_renames, scopes))
                .collect(),
            span: span.clone(),
        },
        Expr::Index {
            object,
            index,
            span,
        } => Expr::Index {
            object: Box::new(rewrite_expr(
                object,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            index: Box::new(rewrite_expr(
                index,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            span: span.clone(),
        },
        Expr::Field { object, name, span } => Expr::Field {
            object: Box::new(rewrite_expr(
                object,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            name: name.clone(),
            span: span.clone(),
        },
        Expr::New {
            class,
            type_args,
            args,
            span,
        } => {
            let class = if !is_shadowed(class, scopes) {
                if top_names.contains(class) {
                    format!("{}{}", prefix, class)
                } else if let Some(renamed) = alias_renames.get(class) {
                    renamed.clone()
                } else {
                    class.clone()
                }
            } else {
                class.clone()
            };
            Expr::New {
                class,
                type_args: type_args.clone(),
                args: args
                    .iter()
                    .map(|a| rewrite_expr(a, prefix, top_names, alias_renames, scopes))
                    .collect(),
                span: span.clone(),
            }
        }
        Expr::Await(inner, sp) => Expr::Await(
            Box::new(rewrite_expr(
                inner,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            sp.clone(),
        ),
        Expr::Spawn { callable, span } => Expr::Spawn {
            callable: Box::new(rewrite_expr(
                callable,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            span: span.clone(),
        },
        Expr::SuperCall {
            parent,
            method,
            args,
            span,
        } => {
            let parent = if top_names.contains(parent) {
                format!("{}{}", prefix, parent)
            } else if let Some(renamed) = alias_renames.get(parent) {
                renamed.clone()
            } else {
                parent.clone()
            };
            Expr::SuperCall {
                parent,
                method: method.clone(),
                args: args
                    .iter()
                    .map(|a| rewrite_expr(a, prefix, top_names, alias_renames, scopes))
                    .collect(),
                span: span.clone(),
            }
        }
        Expr::OptField { object, name, span } => Expr::OptField {
            object: Box::new(rewrite_expr(
                object,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            name: name.clone(),
            span: span.clone(),
        },
        Expr::Coalesce { l, r, span } => Expr::Coalesce {
            l: Box::new(rewrite_expr(l, prefix, top_names, alias_renames, scopes)),
            r: Box::new(rewrite_expr(r, prefix, top_names, alias_renames, scopes)),
            span: span.clone(),
        },
        Expr::Propagate(inner, span) => Expr::Propagate(
            Box::new(rewrite_expr(
                inner,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            span.clone(),
        ),
        Expr::NamedArg { name, value, span } => Expr::NamedArg {
            name: name.clone(),
            value: Box::new(rewrite_expr(
                value,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            span: span.clone(),
        },
        Expr::If {
            cond,
            then,
            els,
            span,
        } => Expr::If {
            cond: Box::new(rewrite_expr(cond, prefix, top_names, alias_renames, scopes)),
            then: Box::new(rewrite_block(
                then,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            els: els
                .as_ref()
                .map(|b| Box::new(rewrite_block(b, prefix, top_names, alias_renames, scopes))),
            span: span.clone(),
        },
        Expr::Match {
            scrutinee,
            arms,
            span,
        } => Expr::Match {
            scrutinee: Box::new(rewrite_expr(
                scrutinee,
                prefix,
                top_names,
                alias_renames,
                scopes,
            )),
            arms: arms
                .iter()
                .map(|arm| {
                    let mut arm_scope = HashSet::new();
                    collect_pattern_bindings(&arm.pattern, &mut arm_scope);
                    scopes.push(arm_scope);
                    let guard = arm
                        .guard
                        .as_ref()
                        .map(|g| rewrite_expr(g, prefix, top_names, alias_renames, scopes));
                    let body = rewrite_block(&arm.body, prefix, top_names, alias_renames, scopes);
                    scopes.pop();
                    MatchArm {
                        pattern: arm.pattern.clone(),
                        guard,
                        body,
                        span: arm.span.clone(),
                    }
                })
                .collect(),
            span: span.clone(),
        },
        other => other.clone(),
    }
}

fn collect_pattern_bindings(p: &Pattern, out: &mut HashSet<String>) {
    match p {
        Pattern::Bind(name) => {
            out.insert(name.clone());
        }
        Pattern::Variant { args, .. } => {
            for a in args {
                collect_pattern_bindings(a, out);
            }
        }
        Pattern::List { elems, rest, .. } => {
            for e in elems {
                collect_pattern_bindings(e, out);
            }
            if let Some(r) = rest {
                out.insert(r.clone());
            }
        }
        Pattern::Map { entries, .. } => {
            for (_, ep) in entries {
                collect_pattern_bindings(ep, out);
            }
        }
        Pattern::Or { alts, .. } => {
            for a in alts {
                collect_pattern_bindings(a, out);
            }
        }
        Pattern::At { name, pat, .. } => {
            out.insert(name.clone());
            collect_pattern_bindings(pat, out);
        }
        Pattern::Wild | Pattern::Literal(_) | Pattern::Range { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_imports_passthrough() {
        let program =
            crate::parser::parse_file("fn main() { return 0; }", std::sync::Arc::from("m"))
                .expect("parse");
        let flat = flatten_imports(&program, "m").expect("flatten");
        assert_eq!(flat.stmts.len(), program.stmts.len());
    }

    #[test]
    fn missing_module_errors() {
        let program = crate::parser::parse_file(
            "import \"nope\";\nfn main() { return 0; }",
            std::sync::Arc::from("m"),
        )
        .expect("parse");
        let e = flatten_imports(&program, "m").unwrap_err();
        assert!(e.message.contains("not found"), "got: {}", e.message);
    }

    #[test]
    fn p2_t4_plain_imports_mangle_colliding_private_decls() {
        let dir = std::env::temp_dir().join(format!(
            "spid3r_p2_t4_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let a_path = dir.join("mod_a.matrix");
        let b_path = dir.join("mod_b.matrix");
        let main_path = dir.join("main.matrix");
        std::fs::write(
            &a_path,
            "fn helper() -> int { return 10; }\npublic fn from_a() -> int { return helper() + 1; }\n",
        )
        .unwrap();
        std::fs::write(
            &b_path,
            "fn helper() -> int { return 20; }\npublic fn from_b() -> int { return helper() + 2; }\n",
        )
        .unwrap();
        let src = "import \"mod_a\";\nimport \"mod_b\";\nfn main() -> int { return from_a() + from_b(); }\n";
        std::fs::write(&main_path, src).unwrap();

        let main_str = main_path.to_string_lossy().to_string();
        let program =
            crate::parser::parse_file(src, std::sync::Arc::from(main_str.as_str())).unwrap();
        let flat = flatten_imports(&program, &main_str).expect("flatten must succeed");
        let helper_names: Vec<String> = flat
            .stmts
            .iter()
            .filter_map(|s| match s {
                Stmt::Fn(f) => f.name.clone(),
                _ => None,
            })
            .filter(|n| n.ends_with("helper"))
            .collect();
        assert_eq!(helper_names.len(), 2, "both private helpers must survive");
        assert_ne!(
            helper_names[0], helper_names[1],
            "private helpers must be uniquely mangled: {:?}",
            helper_names
        );
        assert!(helper_names[0].starts_with("__priv_"));
        assert!(helper_names[1].starts_with("__priv_"));
        let fn_names: Vec<String> = flat
            .stmts
            .iter()
            .filter_map(|s| match s {
                Stmt::Fn(f) => f.name.clone(),
                _ => None,
            })
            .collect();
        assert!(
            fn_names.iter().any(|n| n == "from_a"),
            "public fn from_a must remain unmangled: {:?}",
            fn_names
        );
        assert!(
            fn_names.iter().any(|n| n == "from_b"),
            "public fn from_b must remain unmangled: {:?}",
            fn_names
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
