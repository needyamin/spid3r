//! Command line front end for the `spid3r` binary.
//!
//! Exit codes: 0 success, 1 program error (compile or runtime), 2 usage
//! error, 4 invalid bytecode.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ast::Stmt;
use crate::diagnostics::{Diagnostic, Phase};
use crate::interpreter::Interp;
use crate::modules;
use crate::parser;
use crate::semantic;
use crate::vm::bytecode::{deserialize_vmfunc, disassemble, serialize_vmfunc};
use crate::vm::Vm;
use crate::{LANGUAGE_VERSION, VERSION};

pub const EXIT_OK: i32 = 0;
pub const EXIT_USER_ERROR: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
/// A `.matrixc` file that could not be loaded (corrupt or malformed).
pub const EXIT_BYTECODE: i32 = 4;

/// Return true when `p` has a recognized Spid3r source extension (`.matrix` or `.mt`).
#[inline]
fn is_source_path(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|x| x.to_str()),
        Some("matrix") | Some("mt")
    )
}

/// Return true when `p` has a recognized Spid3r source extension (`.matrix` or `.mt`),
/// matching ASCII case-insensitively for CLI shorthand dispatch.
#[inline]
fn is_source_path_ci(p: &Path) -> bool {
    p.extension()
        .and_then(|x| x.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("matrix") || e.eq_ignore_ascii_case("mt"))
}

/// Return true when `p` has the Spid3r bytecode extension (`.matrixc`).
#[inline]
fn is_bytecode_path(p: &Path) -> bool {
    p.extension()
        .and_then(|x| x.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("matrixc"))
}

/// VM-02: a `.matrixc` file is **executable code**, not passive data. The v3
/// container's SHA-256 checksum detects corruption/tampering but anyone can
/// recompute it, so it proves nothing about who built the file. Running a
/// bytecode artifact without `--sandbox` / `--untrusted` grants it the same
/// host capabilities as `spid3r run` (all natives, filesystem, network).
///
/// Warn once per process on stderr unless the caller already opted into a
/// restricted capability set (`--sandbox` / `--untrusted`). Existing stdout
/// and exit-code contracts are unaffected.
fn warn_untrusted_bytecode(file: &str, sandbox: bool, untrusted: bool) {
    if sandbox || untrusted {
        return;
    }
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if WARNED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    eprintln!(
        "note: '{}' is executable bytecode, not passive data; the SHA-256 checksum is integrity-only (not a signature), so it runs with full host capabilities. Pass --untrusted or --sandbox for files you did not build.",
        file
    );
}

/// Which additive CLI front-end persona invoked the Spid3r toolchain.
///
/// All personas execute in-process through the same `run_tool` dispatch with
/// zero wrapper overhead or extra process spawn. On Unix they can be 0-byte
/// symlinks to `spid3r`; on Windows NSIS deduplicates copies via solid LZMA;
/// and Cargo also builds dedicated binaries for `cargo run` / `cargo install`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliTool {
    /// Unified toolchain CLI (`spid3r` / `sp`).
    Spid3r,
    /// Native AOT compiler front end (`yamc`, YamLLVM backend).
    Yamc,
    /// Bytecode compiler front end (`yamcvm`, emits `.matrixc`).
    Yamcvm,
    /// Virtual machine runner & disassembler (`spvm`, `spvm_rt`).
    Spvm,
    /// Package manager & project workflow CLI (`spkg`, `spider.toml`).
    Spkg,
}

impl CliTool {
    /// Infer the CLI persona from `argv[0]` (basename stem, case-insensitive,
    /// stripping `.exe`). Unknown or synthetic names default to `CliTool::Spid3r`.
    pub fn from_argv0(argv0: Option<&str>) -> Self {
        let Some(raw) = argv0 else {
            return Self::Spid3r;
        };
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
        let stem =
            if base.len() >= 4 && base.as_bytes()[base.len() - 4..].eq_ignore_ascii_case(b".exe") {
                &base[..base.len() - 4]
            } else {
                base
            };
        if stem.eq_ignore_ascii_case("yamc") {
            Self::Yamc
        } else if stem.eq_ignore_ascii_case("yamcvm") {
            Self::Yamcvm
        } else if stem.eq_ignore_ascii_case("spvm") {
            Self::Spvm
        } else if stem.eq_ignore_ascii_case("spkg") {
            Self::Spkg
        } else {
            Self::Spid3r
        }
    }

    #[inline]
    fn name(self) -> &'static str {
        match self {
            Self::Spid3r => "spid3r",
            Self::Yamc => "yamc",
            Self::Yamcvm => "yamcvm",
            Self::Spvm => "spvm",
            Self::Spkg => "spkg",
        }
    }
}

const HELP_YAMC: &str = "\
yamc - Spid3r native AOT compiler (YamLLVM backend; alongside spid3r / sp / spid3r-self)

USAGE:
    yamc <file.matrix|.mt> [-o out] [--release] [build options]
    yamc <command> [options]

COMMANDS:
    build <file> [-o out] [--release] ...  Compile to a native executable (default)
    compile <file> [-o out] [--dump]       Emit SHA-256 verified .matrixc bytecode
    check <file> [--json] [--deny-warnings]
                                           Lex, parse, and semantic-check without running
    verify-runtime [PATH]                  Verify spid3r_lang runtime staticlib SHA-256 pin
    bundle <file> [--target wasm|desktop|android] [-o out]
                                           Package a standalone application bundle
    dist [-o out] [--no-opt]               Build project entry from spider.toml
    fmt [--check] [files...]               Format Spid3r source files
    test [--filter SUBSTR] [--list]        Run differential test suite
    tokens <file> [--json]                 Dump deterministic token stream JSON
    parse <file> [--dump-ast-json]         Dump deterministic AST JSON
    version                                Print yamc version
    help                                   Print this help
";

const HELP_YAMCVM: &str = "\
yamcvm - Spid3r bytecode compiler (emits SHA-256 verified .matrixc)

USAGE:
    yamcvm <file.matrix|.mt> [-o out.matrixc] [--dump] [--no-opt] [--json]
    yamcvm <command> [options]

COMMANDS:
    compile <file> [-o out] [--dump] [--no-opt] [--json]
                                           Compile source to .matrixc bytecode (default)
    disasm <file.matrixc>                  Disassemble a .matrixc bytecode file
    check <file> [--json] [--deny-warnings]
                                           Lex, parse, and semantic-check source
    dist [-o out] [--no-opt]               Compile spider.toml entry to target/<pkg>.matrixc
    version                                Print yamcvm version
    help                                   Print this help
";

const HELP_SPVM: &str = "\
spvm - Spid3r virtual machine (spvm_rt / Spid3r Engine)

USAGE:
    spvm <file.matrixc> [--sandbox]
    spvm <file.matrix|.mt> [script args...]
    spvm <command> [options]

COMMANDS:
    exec <file.matrixc> [--sandbox]        Run verified .matrixc bytecode (default for .matrixc)
                                           (.matrixc is executable code: the checksum is
                                           integrity-only; use --untrusted for unknown files)
    run [--engine vm|tree|native] [--sandbox] [--prof] [--budget N] <file> [args...]
                                           Compile and run source (default for .matrix/.mt)
    disasm <file.matrixc>                  Disassemble a .matrixc bytecode file
    repl                                   Interactive read-eval-print loop
    debug <file> [--break L[,L...]]        Line-based VM debugger
    bench [--engine vm|tree] [files...]    Run Spid3r benchmarks
    version                                Print spvm version
    help                                   Print this help
";

const HELP_SPKG: &str = "\
spkg - Spid3r package manager & project workflow tool (spider.toml)

USAGE:
    spkg <command> [options]

COMMANDS:
    init [dir]                             Create spider.toml + src/main.matrix
    install [<pkg>...] [--update] [--frozen] [--offline] [--dev] [--extra E]
                                           Install packages (like pip) or project deps
    add <name>[==V|@V] [--path P | --git URL [--rev R] | --version V]
                                           Declare a dependency and vendor it
    remove <name>...                       Remove dependencies and their vendor/ copies
    uninstall <name>...                    Alias of remove
    list [--json]                          List installed/locked dependencies
    show <name>                            Show metadata, hashes, and FFI info for a package
    outdated [--offline]                   Check registry deps for newer non-yanked versions
    audit [--json] [--offline]             Verify hashes, signatures, advisories, and FFI surface
    freeze [--sbom]                        Export pinned specs or CycloneDX JSON SBOM
    tree                                   Print the dependency tree
    verify                                 Re-hash vendor/ and _native/ against spider.lock
    search [query] [--category C] [--local]
                                           Search registry catalog and vendor/
    publish --to-dir <dir> [--target T]    Write signed release (or target wheel) for a registry
    pack [-o out.tar] [--target T]         Archive spider.toml + src/ (+ native/<target>/)
    unpack <archive> [dir]                 Extract a packed project archive
    cache [dir | list | prune]             Inspect or prune global registry cache
    tool install|list|uninstall ...        Manage global CLI tools declaring [bin]
    dist [-o out] [--no-opt]               Compile project entry into target/<pkg>.matrixc
    modules <file> [--tree]                List imported modules and their origins
    version                                Print spkg version
    help                                   Print this help
";

fn tool_help(tool: CliTool) -> &'static str {
    match tool {
        CliTool::Spid3r => HELP,
        CliTool::Yamc => HELP_YAMC,
        CliTool::Yamcvm => HELP_YAMCVM,
        CliTool::Spvm => HELP_SPVM,
        CliTool::Spkg => HELP_SPKG,
    }
}

fn tool_version_text(tool: CliTool) -> String {
    match tool {
        CliTool::Spid3r => version_text(),
        CliTool::Yamc => format!(
            "yamc {} (Spid3r {} — YamLLVM AOT compiler)",
            VERSION, LANGUAGE_VERSION
        ),
        CliTool::Yamcvm => format!(
            "yamcvm {} (Spid3r {} — bytecode compiler)",
            VERSION, LANGUAGE_VERSION
        ),
        CliTool::Spvm => format!(
            "spvm {} (Spid3r {} — spvm_rt virtual machine)",
            VERSION, LANGUAGE_VERSION
        ),
        CliTool::Spkg => format!(
            "spkg {} (Spid3r {} — package manager)",
            VERSION, LANGUAGE_VERSION
        ),
    }
}

#[inline]
fn is_yamc_build_flag(arg: &str) -> bool {
    matches!(
        arg,
        "-o" | "--release"
            | "--target"
            | "--target-cpu"
            | "--link-lib"
            | "--icon"
            | "--product-name"
            | "--version"
            | "--subsystem"
            | "--allow-gui"
            | "--bundle-runtime"
            | "--allow-dlopen"
            | "--enforce-budget"
            | "--freestanding"
            | "--entry"
            | "--sysroot"
            | "--emit-obj"
            | "--profile"
            | "--bytecode"
            | "--embed"
            | "--staging"
            | "--no-auto-ffi"
    )
}

#[inline]
fn is_yamcvm_compile_flag(arg: &str) -> bool {
    matches!(arg, "-o" | "--dump" | "--no-opt" | "--json")
}

#[inline]
fn is_spvm_run_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--engine"
            | "--native"
            | "--no-opt"
            | "--prof"
            | "--coverage"
            | "--coverage-out"
            | "--sandbox"
            | "--budget"
            | "--max-steps"
            | "--max-call-depth"
    ) || arg.starts_with("--engine=")
        || arg.starts_with("--budget=")
        || arg.starts_with("--max-steps=")
        || arg.starts_with("--max-call-depth=")
        || arg.starts_with("--coverage-out=")
}

/// Return true when `cmd` is a first-class subcommand of `tool`.
#[inline]
fn is_allowed_tool_command(tool: CliTool, cmd: &str) -> bool {
    match tool {
        CliTool::Spid3r => true,
        CliTool::Yamc => matches!(
            cmd,
            "build"
                | "compile"
                | "check"
                | "verify-runtime"
                | "tokens"
                | "parse"
                | "fmt"
                | "test"
                | "dist"
                | "bundle"
        ),
        CliTool::Yamcvm => matches!(cmd, "compile" | "disasm" | "check" | "dist"),
        CliTool::Spvm => matches!(cmd, "exec" | "run" | "disasm" | "repl" | "debug" | "bench"),
        CliTool::Spkg => matches!(
            cmd,
            "init"
                | "add"
                | "remove"
                | "uninstall"
                | "install"
                | "list"
                | "show"
                | "outdated"
                | "audit"
                | "freeze"
                | "cache"
                | "tool"
                | "tree"
                | "verify"
                | "search"
                | "publish"
                | "pack"
                | "unpack"
                | "dist"
                | "modules"
        ),
    }
}

/// Normalize `(cmd, rest)` for an additive component CLI persona (`yamc`,
/// `yamcvm`, `spvm`, `spkg`) into a canonical `spid3r` subcommand + argument list.
/// Returns `Err(exit_code)` when the command is unknown for this persona.
fn normalize_tool_command(
    tool: CliTool,
    cmd: String,
    mut rest: Vec<String>,
) -> Result<(String, Vec<String>), i32> {
    if is_allowed_tool_command(tool, cmd.as_str()) {
        return Ok((cmd, rest));
    }
    match tool {
        CliTool::Spid3r => Ok((cmd, rest)),
        CliTool::Yamc => {
            if is_source_path_ci(Path::new(&cmd)) || is_yamc_build_flag(&cmd) {
                rest.insert(0, cmd);
                return Ok(("build".to_string(), rest));
            }
            eprintln!(
                "error[usage]: unknown {} command '{}' (try `{} --help`)",
                tool.name(),
                cmd,
                tool.name()
            );
            Err(EXIT_USAGE)
        }
        CliTool::Yamcvm => {
            if is_source_path_ci(Path::new(&cmd)) || is_yamcvm_compile_flag(&cmd) {
                rest.insert(0, cmd);
                return Ok(("compile".to_string(), rest));
            }
            eprintln!(
                "error[usage]: unknown {} command '{}' (try `{} --help`)",
                tool.name(),
                cmd,
                tool.name()
            );
            Err(EXIT_USAGE)
        }
        CliTool::Spvm => {
            if is_bytecode_path(Path::new(&cmd)) {
                rest.insert(0, cmd);
                return Ok(("exec".to_string(), rest));
            }
            if cmd == "--sandbox" {
                let first_non_flag = rest.iter().find(|a| !a.starts_with('-'));
                if first_non_flag.is_some_and(|p| is_bytecode_path(Path::new(p))) {
                    rest.insert(0, cmd);
                    return Ok(("exec".to_string(), rest));
                }
                rest.insert(0, cmd);
                return Ok(("run".to_string(), rest));
            }
            if is_source_path_ci(Path::new(&cmd)) || is_spvm_run_flag(&cmd) {
                rest.insert(0, cmd);
                return Ok(("run".to_string(), rest));
            }
            eprintln!(
                "error[usage]: unknown {} command '{}' (try `{} --help`)",
                tool.name(),
                cmd,
                tool.name()
            );
            Err(EXIT_USAGE)
        }
        CliTool::Spkg => {
            eprintln!(
                "error[usage]: unknown {} command '{}' (try `{} --help`)",
                tool.name(),
                cmd,
                tool.name()
            );
            Err(EXIT_USAGE)
        }
    }
}

const HELP: &str = "\
spid3r (alias: sp; component CLIs: yamc, yamcvm, spvm, spkg) - the Spid3r language toolchain (.matrix / .mt)

USAGE:
    spid3r [global options] <command> [options]   (or: sp <command> [options])
      Component CLIs: yamc (AOT/YamLLVM) · yamcvm (bytecode) · spvm (VM) · spkg (packages)

GLOBAL OPTIONS:
    -c, --config <path>                    Pin a trusted host spid3r.ini (full 49-key
                                           authority; fails closed if missing/malformed)
    --no-project-ini                       Disable auto-loading project-root spid3r.ini

COMMANDS:
    run [--engine tree|vm] [--jit[=off|auto|eager]] [--prof] [--coverage] [--no-opt] [--budget N]
        [--max-steps N] [--max-call-depth N] [--sandbox] <file.matrix>
                                           Compile and run; --jit enables the
                                           optional Tier-1 LLVM ORC v2 JIT (vm);
                                           --prof (vm) prints per-opcode execution
                                           counts; --coverage records line coverage;
                                           --no-opt disables bytecode optimizations
                                           and VM runtime fusion peeks;
                                           --budget caps the work for untrusted
                                           code (--max-steps is its alias);
                                           --max-call-depth caps recursion;
                                           --sandbox denies file-system, network,
                                           process and environment access
    magic [command] [args...]              Execute Spid3r project magic commands
    check <file.matrix> [--json]           Lex, parse, semantic-check; no run.
      [--error-format=<fmt>] [--watch]
      [--strict-types]
      [--deny-warnings] [--allow LINT]     Lints: unused-variable, unused-parameter,
                                           unused-import, unreachable-code,
                                           bitwise-xor-literal, builtin-shadow,
                                           void-method-result, result-in-string,
                                           shared-mutable-capture,
                                           unsanitized-log-output,
                                           mutex-with-type-mismatch,
                                           unhoisted-loop-work
    compile <file.matrix> [-o out] [--dump] [--no-opt]
                                           Write bytecode (.matrixc); --dump prints it;
                                           --no-opt disables bytecode optimizations
    build <file.matrix> [-o out] [--release] [--icon app.ico]
           [--subsystem console|windows] [--allow-gui] [--embed path]
           [--bytecode app.matrixc] [--bundle-runtime]
                                           Compile to a native machine-code executable;
                                           --bytecode ships compiled bytecode instead of
                                           source, --bundle-runtime makes it run without
                                           an installed Spid3r
    gui <file.matrix> [--html page.html] [--engine tree|vm] [--dry-run] [args...]
    gui --payload <app.exe>                Run a program in a GUI webview window
                                           (--payload runs one embedded by `build
                                           --embed`, straight from the exe; .matrixc
                                           payloads run on the VM). Arguments after the
                                           file reach the program's args()
    bundle <file> [--target wasm|desktop|android] [--html page.html] [-o out]
                                           Package into a distribution (add
                                           --self-contained to embed the runtime,
                                           desktop target only)
    exec <file.matrixc> [options]          Run bytecode on the virtual machine
                                           (--sandbox, --untrusted, --budget N,
                                           --max-steps N, --max-call-depth N,
                                           --no-opt, --jit[=MODE]). NOTE: .matrixc
                                           is executable code; its SHA-256
                                           checksum proves integrity only, not
                                           publisher authenticity — run
                                           untrusted bytecode with --untrusted
    disasm <file.matrixc>                  Print the human-readable bytecode
                                           disassembly
    tokens <file.matrix> [--json]          Stage-0 oracle dump: the token stream
                                           as deterministic JSON (SH-5 bootstrap
                                           tooling, docs/selfhost/SELFHOST.md)
    parse <file.matrix> [--dump-ast-json] [--dump-lowered-json]
                                           Stage-0 oracle dump: the AST / lowered
                                           tree as deterministic JSON (same)
    repl                                   Interactive read-eval-print loop
    debug <file.matrix> [--break L[,L…]] [--commands FILE]
                                           Line-based debugger on the VM:
                                           breakpoints, step/next/finish,
                                           backtrace, locals, source listing
    pack [-o out.tar] [--target T]         Archive spider.toml + src/ (+ native/<target>/)
                                           into dist/<name>-<version>[-<T>].tar
    unpack <archive> [dir]                 Extract a packed project
    init [dir]                             Create spider.toml + src/main.matrix
    modules <file.matrix> [--tree]         List every module this file imports,
                                           with the origin of each: disk, vendor,
                                           or embedded. --tree prints the
                                           dependency graph instead
    install [<pkg>...] [--update] [--frozen] [--offline] [--dev] [--extra E]
                                           Install packages (like pip) or vendor deps
                                           into vendor/ and write spider.lock
    dist [-o out] [--no-opt]               Compile the project entry (spider.toml)
                                           into target/<package>.matrixc
    add <name>[==V|@V] [--path P | --git URL [--rev R] | --version V]
                                           Declare a dependency in spider.toml and
                                           vendor it (rolled back if install fails)
    remove | uninstall <name>...           Drop dependencies and their vendor/ copies
    list [--json]                          List installed/locked dependencies
    show <name>                            Show metadata, hashes, and FFI info for a package
    outdated [--offline]                   Check registry deps for newer non-yanked versions
    audit [--json] [--offline]             Verify hashes, signatures, advisories, and FFI surface
    freeze [--sbom]                        Export pinned specs or CycloneDX JSON SBOM
    cache [dir | list | prune]             Inspect or prune global registry cache
    tool install|list|uninstall ...        Manage global CLI tools declaring [bin]
    tree                                   Print the dependency tree
    verify                                 Re-hash vendor/ and _native/ against spider.lock;
                                           exit 1 on drift, naming the package
    verify-runtime [PATH]                  Verify the AOT runtime staticlib
                                           against its SHA-256 pin / manifest
                                           (exit 4 on mismatch or missing pin)
    search [query] [--category C] [--local]
                                           Find packages in registry catalog and vendor/
    publish --to-dir <dir> [--target T]    Write signed release (or target wheel) for a registry
    test [--filter SUBSTR] [--list]        Run every examples/*.matrix file (or
                                           a project's tests/*.matrix) through the
                                           three-engine differential
    bench [--engine tree|vm] [--runs N] [--compare] [--gate] [--no-opt] [files...]
                                           Time benchmarks/*.matrix (best of N);
                                           shipped suite lives in benchmarks/
    fmt [--check] [files...]               Canonical formatting (in place);
                                           --check exits 1 if any file differs
    doc [--json] [--private] [-o PATH] [paths...]
                                           Generate HTML or JSON documentation
                                           from source doc comments
    lsp                                    Language Server over stdio
                                           (JSON-RPC: diagnostics, hover,
                                           go-to-definition, symbols,
                                           completion, formatting)
    info [--json|--html] [--no-redact]     Runtime information (spid3rinfo)
    neofetch [--no-color]                  System and toolchain banner
    config [get KEY | set KEY VALUE | list | path | validate | reload | init [--project]]
                                           Read and write spid3r.ini (safe project-root
                                           spid3r.ini overlays auto-load automatically)
    control [status|safety|ini|config|logs]
                                           Runtime control surface (this machine)
    version                                Print version information
    help                                   Print this help

EXTERNAL COMMANDS:
    spidr-<name> [args...]                 Any executable named `spidr-<name>`
                                           on PATH runs with the remaining
                                           arguments; its exit code becomes
                                           spid3r's. Names may not start with
                                           `-` or contain a path separator.
                                           On Windows only .exe/.com are
                                           dispatched (never .bat/.cmd).

EXIT CODES:
    0                                      Success
    1                                      Program error (compile, runtime, or
                                           broken SPID3R_INI configuration pin)
    2                                      Usage or build-driver error
                                           (`error[usage]`: unknown command,
                                           invalid flags, or missing input file)
    4                                      Invalid, corrupt, or tampered `.matrixc`
                                           bytecode / runtime artifact
";

pub fn version_text() -> String {
    let compiler = if cfg!(feature = "native") {
        "yamc (YamLLVM)"
    } else {
        "yamcvm (Bytecode)"
    };
    format!(
        "\n  ███████╗██████╗ ██╗██████╗ ██████╗ ██████╗         ╱     ╲\n\
         \x20 ██╔════╝██╔══██╗██║██╔══██╗╚════██╗██╔══██╗    ╱╲  ╲ ▄█▄ ╱  ╱╲\n\
         \x20 ███████╗██████╔╝██║██║  ██║ █████╔╝██████╔╝   ╱  ╲──╲▀█▀╱──╱  ╲\n\
         \x20 ╚════██║██╔═══╝ ██║██║  ██║ ╚═══██╗██╔══██╗  ╱  ╱──╱▄███▄╲──╲  ╲\n\
         \x20 ███████║██║     ██║██████╔╝██████╔╝██║  ██║    ╱  ╱ █████ ╲  ╲\n\
         \x20 ╚══════╝╚═╝     ╚═╝╚═════╝ ╚═════╝ ╚═╝  ╚═╝    ╲  ╲ ▀███▀ ╱  ╱\n\n\
         \x20 SPID3R PROGRAMMING LANGUAGE\n\n\
         \x20 Version       {}\n\
         \x20 Language      {}\n\
         \x20 Compiler      {}\n\
         \x20 Engine        Spid3r Engine (spvm)\n\
         \x20 Runtime       spid3r_lang (YamGC)\n\n\
         \x20 Developed by ANSNEW TECH",
        VERSION, LANGUAGE_VERSION, compiler
    )
}

pub fn run(args: Vec<String>) -> i32 {
    let tool = CliTool::from_argv0(args.first().map(String::as_str));
    run_tool(tool, args)
}

/// Extract the first positional script/project path argument for anchoring
/// Layer-3 project-root `spid3r.ini` auto-discovery.
fn find_project_anchor_arg(args: &[String]) -> Option<PathBuf> {
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--" {
            break;
        }
        if matches!(
            a.as_str(),
            "--engine"
                | "--budget"
                | "--max-steps"
                | "--max-call-depth"
                | "--jit"
                | "-o"
                | "--html"
                | "--payload"
                | "--target"
                | "--format"
                | "--icon"
                | "--subsystem"
                | "--embed"
                | "--bytecode"
                | "--allow"
                | "--error-format"
                | "--filter"
                | "--runs"
                | "--jobs"
                | "--assets"
                | "--stub"
                | "--name"
                | "--id"
                | "--version"
                | "--profile"
                | "--arch"
        ) {
            skip_next = true;
            continue;
        }
        if a.starts_with('-') {
            continue;
        }
        let p = PathBuf::from(a);
        if p.exists()
            || matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("matrix") | Some("mt") | Some("matrixc")
            )
        {
            return Some(p);
        }
    }
    None
}

/// Execute the Spid3r CLI under an explicit additive tool persona (`spid3r`,
/// `yamc`, `yamcvm`, `spvm`, or `spkg`) with zero wrapper indirection.
pub fn run_tool(tool: CliTool, args: Vec<String>) -> i32 {
    let mut it = args.into_iter().skip(1).peekable();
    // Peel leading global config options before any config/policy initialization.
    while let Some(flag) = it.peek().map(String::as_str) {
        match flag {
            "-c" | "--config" => {
                let flag_owned = it.next().unwrap();
                let Some(path) = it.next().filter(|s| !s.is_empty()) else {
                    eprintln!("error[usage]: {} requires a path to spid3r.ini", flag_owned);
                    return EXIT_USAGE;
                };
                crate::config::set_cli_pin(PathBuf::from(path));
            }
            s if s.starts_with("--config=") => {
                let raw = it.next().unwrap();
                let val = raw.strip_prefix("--config=").unwrap_or("");
                if val.is_empty() {
                    eprintln!("error[usage]: --config= requires a non-empty path");
                    return EXIT_USAGE;
                }
                crate::config::set_cli_pin(PathBuf::from(val));
            }
            "--no-project-ini" => {
                it.next();
                crate::config::set_disable_project_ini(true);
            }
            _ => break,
        }
    }
    let first = match it.next() {
        Some(c) => c,
        None => {
            eprint!("{}", tool_help(tool));
            return EXIT_USAGE;
        }
    };
    let rest: Vec<String> = it.collect();
    match first.as_str() {
        "version" if rest.iter().any(|a| a == "--help" || a == "-h") => {
            if let Some(help_text) = subcommand_help("version") {
                print!("{}", help_text);
                return EXIT_OK;
            }
            print!("{}", tool_help(tool));
            return EXIT_OK;
        }
        "version" | "-V" => {
            println!("{}", tool_version_text(tool));
            return EXIT_OK;
        }
        "--version" if rest.is_empty() || tool != CliTool::Yamc => {
            println!("{}", tool_version_text(tool));
            return EXIT_OK;
        }
        "--help" | "-h" => {
            print!("{}", tool_help(tool));
            return EXIT_OK;
        }
        "help" if rest.is_empty() => {
            print!("{}", tool_help(tool));
            return EXIT_OK;
        }
        "help" if tool != CliTool::Spid3r => {
            let sub = &rest[0];
            if is_allowed_tool_command(tool, sub.as_str()) {
                print!(
                    "{}",
                    subcommand_help(sub).unwrap_or_else(|| tool_help(tool))
                );
                return EXIT_OK;
            }
            eprintln!(
                "error[usage]: unknown {} command '{}' (try `{} --help`)",
                tool.name(),
                sub,
                tool.name()
            );
            return EXIT_USAGE;
        }
        _ => {}
    }
    let (cmd, mut rest) = match normalize_tool_command(tool, first, rest) {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    crate::config::schema::install_tz_validator(crate::stdlib::tz::check_timezone_setting);
    // Sandbox / untrusted runs never auto-load a project-root spid3r.ini overlay.
    if rest.iter().any(|a| a == "--sandbox" || a == "--untrusted") {
        crate::config::set_disable_project_ini(true);
    }
    // Anchor Layer-3 project-root spid3r.ini discovery on the target program's
    // directory when a source/bytecode path is given (works even when invoked
    // from another directory on a headless server).
    if matches!(
        cmd.as_str(),
        "run"
            | "check"
            | "compile"
            | "build"
            | "gui"
            | "test"
            | "bench"
            | "exec"
            | "disasm"
            | "modules"
            | "tokens"
            | "parse"
            | "fmt"
            | "doc"
    ) {
        if let Some(anchor) = find_project_anchor_arg(&rest) {
            crate::config::set_project_anchor(anchor);
        }
    }
    // Default `args()` to empty for every subcommand; `run` replaces this with
    // the real script arguments. Without this, programs executed via `exec`,
    // `test`, or `dist` would see the interpreter's own argv.
    crate::stdlib::set_script_args(Vec::new());
    // An explicit but broken SPID3R_INI must never silently run code under
    // compiled defaults. Keep diagnostics and repair commands available.
    if matches!(
        cmd.as_str(),
        "run"
            | "magic"
            | "check"
            | "compile"
            | "exec"
            | "test"
            | "bench"
            | "debug"
            | "gui"
            | "repl"
            | "build"
            | "bundle"
            | "disasm"
            | "tokens"
            | "parse"
            | "verify"
            | "tree"
            | "dist"
            | "pack"
            | "unpack"
            | "install"
            | "list"
            | "show"
            | "outdated"
            | "audit"
            | "freeze"
            | "cache"
            | "tool"
            | "publish"
            | "add"
            | "remove"
            | "uninstall"
    ) {
        if let Some(message) = crate::stdlib::fs_policy::execution_refusal() {
            eprintln!("error[config]: {}", message);
            return EXIT_USER_ERROR;
        }
    }
    // `--json` makes the error printer emit one JSON object instead of the
    // human form. It is a *diagnostic* flag, so it is consumed here rather than
    // by a subcommand, and only for commands whose output is diagnostics.
    let json = matches!(cmd.as_str(), "check" | "compile" | "tokens" | "test")
        && rest
            .iter()
            .any(|a| a == "--json" || (cmd == "check" && a == "--error-format=json"));
    if matches!(cmd.as_str(), "check" | "compile") {
        rest.retain(|a| a != "--json");
    }
    // The parser caps expression nesting at MAX_PARSE_DEPTH, but the semantic
    // checker, the tree interpreter, and the VM compiler all recurse per AST
    // level with frames far larger than the parser's; on a 1 MiB default stack
    // (Windows main thread, debug builds) deep-but-valid input aborted the
    // host with STATUS_STACK_OVERFLOW and no diagnostic. Run every subcommand
    // on a dedicated big-stack worker thread so the worst case is a clean
    // error, and join it so exit codes and panics behave exactly as before.
    // `gui` (and `control`) must keep the OS main thread available for
    // `tao::EventLoop` (macOS AppKit and Linux GTK panic if EventLoop is built
    // on a worker thread). `cmd_gui` still runs parse/check/tree Phase 1 on a
    // 512 MiB worker thread and joins before opening the window on main.
    if matches!(cmd.as_str(), "gui" | "control") {
        let log_cmd = cmd.clone();
        let outcome = dispatch(cmd, rest, json);
        crate::sched::shutdown();
        return outcome_code(outcome, json, &log_cmd);
    }
    let cmd_for_thread = cmd.clone();
    let rest_clone = rest.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("spid3r-{}", cmd_for_thread))
        .stack_size(512 * 1024 * 1024)
        .spawn(move || {
            struct CliThreadCleanup;
            impl Drop for CliThreadCleanup {
                fn drop(&mut self) {
                    crate::sched::clear_error_thrown();
                    crate::value::collections::seq::clear_thread_local_pools();
                    crate::value::gc::flush_local_registry();
                }
            }
            let _cleanup = CliThreadCleanup;
            dispatch(cmd_for_thread, rest_clone, json)
        });
    match spawned {
        Ok(handle) => match handle.join() {
            Ok(outcome) => {
                // Deterministic teardown (audit A-3): every program has already
                // drained its tasks; stop the pool and join the worker threads
                // instead of letting process exit kill them mid-write.
                crate::sched::shutdown();
                outcome_code(outcome, json, &cmd)
            }
            Err(panic) => {
                let msg = if let Some(s) = panic.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = panic.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic payload".to_string()
                };
                eprintln!("spid3r: internal panic in '{}': {}", cmd, msg);
                let _ = std::io::Write::flush(&mut std::io::stderr());
                crate::sched::shutdown();
                EXIT_USER_ERROR
            }
        },
        // Thread creation failed (extremely unlikely): run inline as before.
        Err(_) => {
            let log_cmd = cmd.clone();
            let outcome = dispatch(cmd, rest, json);
            crate::sched::shutdown();
            outcome_code(outcome, json, &log_cmd)
        }
    }
}

/// Whether an unknown subcommand may be handed to `spidr-<name>`.
///
/// This is a **security boundary**, not a convenience check. The executable
/// path is built by concatenation (`spidr-` + name), so a name carrying a path
/// separator, a drive/UNC prefix, or a `..` component would let
/// `spidr ../../bin/sh` run an arbitrary program. Only a plain token is
/// accepted, it may not begin with `-` (that is an option, and dispatching
/// `spidr --bogus` to a file named `spidr---bogus` would be a trap), and it
/// may not begin with `.` or contain `..`.
fn is_dispatchable_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    if name.starts_with('-') || name.starts_with('.') || name.contains("..") {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Locate `spidr-<name>` on `PATH`.
///
/// On Windows the `PATHEXT` candidates are tried, but **only `.EXE` and
/// `.COM`**. Batch shims (`.BAT`/`.CMD`) are deliberately excluded: `cmd.exe`
/// re-parses the command line it is handed, so a single argument containing
/// `&` or `|` becomes a second command. A tool such as
/// `spidr lint "$PR_FILE"` would then execute whatever a pull request put in
/// the filename. That is a command injection in the toolchain, and no amount
/// of argument quoting makes batch dispatch safe — so a Windows tool must ship
/// a real executable. (Git for Windows refuses to dispatch to batch files for
/// the same reason.)
///
/// On other platforms the bare name must be a file; the OS decides whether it
/// is executable.
///
/// `PATH` entries are split with [`std::env::split_paths`], so the platform
/// separator is honoured. Empty entries are skipped; a *relative* entry such as
/// `.` is honoured as given, exactly as the shell does — putting `.` on `PATH`
/// is the user's decision, and silently ignoring it would make `spidr` behave
/// differently from every other command they run.
fn find_external_tool(name: &str) -> Option<PathBuf> {
    let stem = format!("spidr-{}", name);
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        // `PATHEXT` minus the batch entries; see the doc comment above.
        let from_env: Vec<String> = std::env::var("PATHEXT")
            .map(|v| {
                v.split(';')
                    .map(|s| s.trim().to_ascii_uppercase())
                    .filter(|s| s == ".EXE" || s == ".COM")
                    .collect()
            })
            .unwrap_or_default();
        if from_env.is_empty() {
            vec![".COM".to_string(), ".EXE".to_string()]
        } else {
            from_env
        }
    } else {
        Vec::new()
    };
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let direct = dir.join(&stem);
        if direct.is_file() {
            return Some(direct);
        }
        for ext in &exts {
            let cand = dir.join(format!("{}{}", stem, ext));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Run `spidr-<name>` with the remaining arguments, returning its exit code.
///
/// `None` means "not an external tool" — the caller then reports the ordinary
/// unknown-command usage error. The child inherits stdin/stdout/stderr, so it
/// behaves exactly as if the user had invoked it directly, and its exit code
/// becomes ours (a death by signal maps to the generic user-error code, since
/// Spid3r's own contract only defines 0/1/2).
fn dispatch_external(name: &str, rest: &[String]) -> Option<i32> {
    if !is_dispatchable_name(name) {
        return None;
    }
    let exe = find_external_tool(name)?;
    match std::process::Command::new(&exe).args(rest).status() {
        Ok(status) => Some(status.code().unwrap_or(EXIT_USER_ERROR)),
        Err(e) => {
            eprintln!("error[usage]: cannot run '{}': {}", exe.display(), e);
            Some(EXIT_USAGE)
        }
    }
}

fn dispatch(cmd: String, rest: Vec<String>, json: bool) -> Result<i32, Diagnostic> {
    let help_stop = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
    let has_nested_sub =
        cmd.as_str() == "control" && rest.first().is_some_and(|a| !a.starts_with('-'));
    if !matches!(cmd.as_str(), "run" | "exec")
        && !has_nested_sub
        && rest[..help_stop].iter().any(|a| a == "--help" || a == "-h")
    {
        if let Some(help_text) = subcommand_help(&cmd) {
            print!("{}", help_text);
            return Ok(EXIT_OK);
        }
    }

    let outcome = match cmd.as_str() {
        "info" => cmd_info(&rest),
        "neofetch" => cmd_neofetch(&rest),
        "config" => cmd_config(&rest),
        #[cfg(not(target_arch = "wasm32"))]
        "control" => Ok(crate::control::cmd_control(&rest)),
        "version" | "--version" | "-V" => {
            println!("{}", version_text());
            return Ok(EXIT_OK);
        }
        "help" => {
            if let Some(target) = rest.first() {
                if matches!(target.as_str(), "help" | "--help" | "-h") {
                    print!("{}", HELP);
                    return Ok(EXIT_OK);
                }
                if let Some(help_text) = subcommand_help(target) {
                    print!("{}", help_text);
                    return Ok(EXIT_OK);
                }
                return Err(usage(&format!(
                    "unknown command '{}' (run 'spid3r --help' for available commands)",
                    target
                )));
            }
            print!("{}", HELP);
            return Ok(EXIT_OK);
        }
        "--help" | "-h" => {
            print!("{}", HELP);
            return Ok(EXIT_OK);
        }
        "run" => cmd_run(&rest),
        "magic" => cmd_magic(&rest),
        "check" => cmd_check_with(&rest, json),
        "compile" => cmd_compile(&rest),
        "build" => cmd_build(&rest),
        "gui" => cmd_gui(&rest),
        "bundle" => cmd_bundle(&rest),
        "exec" => cmd_exec(&rest),
        "disasm" => cmd_disasm(&rest),
        "tokens" => cmd_tokens(&rest),
        "parse" => cmd_parse(&rest),
        "repl" => {
            crate::repl::run();
            Ok(EXIT_OK)
        }
        "test" => cmd_test(&rest),
        "bench" => cmd_bench(&rest),
        "fmt" => cmd_fmt(&rest),
        "doc" => crate::doc::cmd_doc(&rest),
        "lsp" => Ok(crate::lsp::cmd_lsp()),
        "init" => cmd_init(&rest),
        "modules" => cmd_modules(&rest),
        "verify" => cmd_verify(&rest),
        "verify-runtime" => cmd_verify_runtime(&rest),
        "tree" => cmd_tree(&rest),
        "add" => cmd_add(&rest),
        "remove" | "uninstall" => cmd_remove(&rest),
        "search" => cmd_search(&rest),
        "publish" => cmd_publish(&rest),
        "install" => cmd_install(&rest),
        "list" => cmd_list(&rest),
        "show" => cmd_show(&rest),
        "outdated" => cmd_outdated(&rest),
        "audit" => cmd_audit(&rest),
        "freeze" => cmd_freeze(&rest),
        "cache" => cmd_cache(&rest),
        "tool" => cmd_tool(&rest),
        "dist" => cmd_project_build(&rest),
        "pack" => cmd_pack(&rest),
        "unpack" => cmd_unpack(&rest),
        "debug" => cmd_debug(&rest),
        other => {
            // `spidr-<name>` extension tools. Checked before the usage error so
            // an installed external command is indistinguishable from a
            // built-in one; `--help` above already gave the tool its chance.
            if let Some(code) = dispatch_external(other, &rest) {
                return Ok(code);
            }
            eprintln!("error[usage]: unknown command '{}'\n{}", other, HELP);
            return Ok(EXIT_USAGE);
        }
    };
    outcome
}

fn format_json_envelope(ok: bool, diags: &[Diagnostic]) -> String {
    let items: Vec<String> = diags.iter().map(|d| d.to_json()).collect();
    format!("{{\"ok\":{},\"diagnostics\":[{}]}}", ok, items.join(","))
}

fn outcome_code(outcome: Result<i32, Diagnostic>, json: bool, cmd: &str) -> i32 {
    match outcome {
        Ok(code) => code,
        Err(d) => {
            // `gui` is the one command whose output can be invisible: a packaged
            // app is started by a windows-subsystem launcher and the runtime it
            // spawns has no console, so stderr goes nowhere. Every other
            // command runs in a terminal that already shows the diagnostic —
            // logging those too would fill the user's log with ordinary
            // `check` failures.
            if cmd == "gui" {
                crate::logging::record_error(
                    "cli",
                    &format!("{}: {}", d.phase.as_str(), one_line(&d.message)),
                );
            }
            if json {
                // Single JSON envelope for editors, LSP clients, and CI.
                println!("{}", format_json_envelope(false, std::slice::from_ref(&d)));
            } else {
                // `render_stderr` adds the source snippet, help/note lines, and
                // ANSI colors when stderr is a TTY and NO_COLOR is unset.
                eprintln!("{}", d.render_stderr());
                let _ = std::io::Write::flush(&mut std::io::stderr());
            }
            if d.phase == Phase::Usage {
                EXIT_USAGE
            } else if d.phase == Phase::Corrupt {
                EXIT_BYTECODE
            } else {
                // Compile and runtime failures share exit 1 on purpose (the
                // long-standing contract; renumbering would break every
                // script and CI that keys on it). `Phase::Vm` also stays
                // here: source-compile errors ("too many locals", ...) share
                // the phase with bytecode validation, and only the `.matrixc`
                // load sites (exec, disasm) can distinguish those — they exit
                // 4 themselves.
                EXIT_USER_ERROR
            }
        }
    }
}

/// Collapse a multi-line diagnostic so one log entry stays one line.
fn one_line(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut last_space = false;
    for c in message.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if c == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// Per-subcommand `--help` text. This is the **only** copy: `dispatch` answers
/// `--help` here, and `native::link::cmd_build` prints the same string when it
/// is called directly, so the two cannot drift apart.
pub(crate) fn subcommand_help(cmd: &str) -> Option<&'static str> {
    match cmd {
        "magic" => Some("\
spid3r magic - Execute Spid3r project magic commands

USAGE:
    spid3r magic [options] [command] [args...]

OPTIONS:
    --engine <tree|vm>     Execution engine: bytecode VM (default) or the tree-walk oracle
    -h, --help             Print help information
"),
        "run" => Some("\
spid3r run - Compile and run a program

USAGE:
    spid3r run [options] <file.matrix> [args...]

OPTIONS:
    --engine <e>           Execution engine: tree, vm (default), or native
    --native               Compile and run via cached AOT native executable
    --jit[=off|auto|eager] Configure Tier-1 LLVM ORC v2 LLJIT mode on the VM
                           (default: auto / spid3r.ini [jit]; auto-disabled
                           under --sandbox, --prof, --coverage, --no-opt)
    --prof[=MODE]          Profile execution: text (default), flamegraph (HTML/SVG),
                           json (Chrome/Perfetto Trace Event), or folded stacks
    --prof-out <file>      Write profiler output to <file> (default: stdout or
                           spid3r-profile.html for --prof=flamegraph)
    --watch, -w            Watch source files and re-run on change
    --no-opt               Disable bytecode optimizer + VM runtime peeks
                               (VM engine; inline caches stay on)
    --coverage             Enable code coverage tracking
    --coverage-out <file>  Write coverage report to file
    --budget <n>           Stop after roughly N steps with the fatal error
                           'execution budget exhausted' (for untrusted code;
                           not enforced by the AOT backend). --max-steps is
                           an alias for this flag: same behavior, either
                           spelling accepted, not both
    --max-call-depth <n>   Cap the call stack depth (default 1000); exceeding
                           it is a clean stack-overflow runtime error. Applies
                           to the tree and VM engines (not the AOT backend)
    --sandbox              Deny file-system, network, process and environment
                           access from the program: the covered builtins fail
                           with the catchable error 'sandboxed: ... denied'.
                           Also enforces default 512 MiB memory cap and 30 s
                           wall-clock deadline (use --untrusted for strict
                           step/call-depth limits)
    --untrusted            Safe preset for untrusted code: enables --sandbox
                           plus default --budget 10000000 and
                           --max-call-depth 256 (disallows --native)
    -h, --help             Print help information
"),
        "check" => Some("\
spid3r check - Lex, parse, and semantic-check without running

USAGE:
    spid3r check <file.matrix|dir>... [options]

OPTIONS:
    --json                 Emit diagnostics as JSON objects
    --error-format=<fmt>   Diagnostic format: human (default) or json
    --watch, -w            Watch source files and re-check on change
    --strict-types         Require explicit non-`any` type annotations on public APIs
    --deny-warnings        Treat warnings as errors
    --allow <lint>         Silence a specific lint (unused-variable, unused-parameter, unused-import, unreachable-code, bitwise-xor-literal, builtin-shadow, void-method-result, result-in-string, shared-mutable-capture, unsanitized-log-output, mutex-with-type-mismatch, unhoisted-loop-work)
    -h, --help             Print help information
"),
        "compile" => Some("\
spid3r compile - Compile to bytecode (.matrixc)

USAGE:
    spid3r compile <file.matrix> [options]

OPTIONS:
    -o <path>              Output bytecode file path
    --dump                 Disassemble and print bytecode
    --no-opt               Disable bytecode optimizer
    --strict-types         Require explicit non-`any` type annotations on public APIs
    -h, --help             Print help information
"),
        "build" => Some("\
spid3r build - Compile to a native machine-code executable

USAGE:
    spid3r build <file.matrix> [options]

OPTIONS:
    -o <path>              Output executable path (an extensionless path gains the
                           platform suffix: `-o app` writes `app.exe`)
    --target <triple>      Target triple (host triple, or cross target such as
                           x86_64-unknown-yamos with --sysroot or --emit-obj)
    --target-cpu <cpu>     LLVM target CPU: x86-64, x86-64-v2, x86-64-v3, or native
                           (--release defaults to x86-64-v3 on AVX2/BMI2/FMA hosts)
    --sysroot <dir>        Sysroot directory holding lib/libspid3r_lang.a for cross-links
    --emit-obj             Emit target object file + .sha256 without linking
    --profile <mode>       Codegen profile: standard (default) or kernel (Ring-0 zero-GC)
    --freestanding         Minimal freestanding runtime subset
    --entry <sym>          Custom entry point symbol for freestanding builds
    --release              Compile with optimizations
    --strict-types         Require explicit non-`any` type annotations on public APIs
    --icon <path>          Application icon (.ico); a missing or unreadable file is
                           an error, not a silently skipped step
    --subsystem <kind>     Windows subsystem: 'console' (default) or 'windows'
                           ('windows' removes the terminal window; Windows only)
    --link-lib <name|path> Link a C library so `extern fn` declarations resolve
                           (repeatable). A bare name means -l<name> on Unix and
                           <name>.lib under MSVC; a path is passed as given
    --allow-gui            Build even though GUI natives are not linked in AOT
                           builds (they resolve to null at runtime — use this for
                           a launcher that hands off to `spid3r gui`)
    --embed <path>         Embed a file or directory inside the source tree, keeping
                           its path relative to the source file (repeatable;
                           relative paths resolve beside the source; paths outside
                           the source directory are rejected — use --staging). Then
                           `spid3r gui --payload <exe>` runs it from inside the
                           binary, so the app ships as one file
    --staging <path>       Embed an external build/staging file or directory,
                           re-rooting its contents into the payload root
                           (repeatable; e.g. `--staging target/web` embeds
                           `target/web/index.html` as `index.html`)
    --bytecode <file.matrixc>
                           Ship a compiled program instead of its source. The
                           launcher is compiled from a three-line stub, so no
                           application code, symbol names or string literals
                           reach the native image; the payload carries the
                           bytecode and `gui --payload` runs it on the VM. The
                           file is validated here, not at first launch
    --bundle-runtime       Also embed the running spid3r executable, so the
                           built app starts its own runtime copy and runs on a
                           machine with no Spid3r installed (implies a payload;
                           requires a program in it)
    --product-name <name>  Application product name metadata
    --version <version>    Application version string metadata
    -h, --help             Print help information
"),
        "gui" => Some("\
spid3r gui - Run a program in a GUI webview window

USAGE:
    spid3r gui <file.matrix|file.mt> [options] [args...]
    spid3r gui <file.matrixc> [options] [args...]
    spid3r gui --payload <app.exe> [options] [args...]

OPTIONS:
    --html <path>          Load an existing HTML page into the webview window.
                           With an embedded --payload: selects an embedded
                           payload entry name only (disk paths apply only to
                           unembedded loose-file launchers)
    --payload <exe>        Run the program embedded in <exe> by `spid3r build
                           --embed`, serving its assets from memory. If no HTML
                           page is embedded, falls back to the built-in page
    --entry <name>         Select a specific embedded program entry inside
                           `--payload <exe>` (required when multiple programs are
                           embedded and there is no `main.matrixc`/`main.matrix`)
    --icon <path>          Window & taskbar icon (.ico or .png; disk path or
                           embedded payload entry; defaults to embedded app icon)
    --width <px>           Initial window width in logical pixels (default 920)
    --height <px>          Initial window height in logical pixels (default 640)
    --min-size <WxH>       Minimum window size in logical pixels (default 320x200)
    --maximized            Open the window maximized
    --fullscreen           Open the window in borderless fullscreen
    --theme <mode>         Window titlebar theme: light, dark, or system
    --bg-color <#hex>      Webview background color (#RGB, #RRGGBB, #RRGGBBAA)
    --devtools             Enable WebView DevTools (F12 / Inspect) in release builds
    --clipboard            Enable WebView clipboard auto-permission (default on)
    --no-clipboard         Disable WebView clipboard auto-permission
    --media-capture        Enable camera/microphone/display capture in WebView
                           (default off; auto-denied under --sandbox)
    --no-media-capture     Disable WebView media capture permissions (default)
    --zoom                 Enable Ctrl+Plus/Minus webview zoom hotkeys
    --engine <tree|vm>     Engine to run the program on. `vm` is required for
                           .matrixc bytecode and runs the same engine as
                           `spid3r exec`
    --persist              Keep the webview profile on disk. `--payload` is
                           ephemeral by default so embedded assets are never
                           cached; this restores localStorage persistence
    --sandbox              Deny file-system, network, process and environment
                           access from the GUI program
    --budget <n>           Cap execution steps (alias: --max-steps <n>)
    --max-call-depth <n>   Cap the call stack depth
    --dry-run              Replay the GUI bridge and print queued JavaScript
                           without opening a window (arms --sandbox so disk,
                           network, process, and env side effects are denied)
    -h, --help             Print help information

ARGS:
    Arguments after the program file (and after --payload) are passed to the
    program's args(); flags are not.
"),
        "control" => Some("\
spid3r control - Runtime control surface for this machine

USAGE:
    spid3r control [status]              Dashboard: version, spid3r.ini, safety
    spid3r control panel                 Open the Spid3r Control Panel GUI
    spid3r control safety                Capability switches (filesystem /
                                         process / network / environment access)
    spid3r control ini [--init] [--force]
                                         Show the spid3r.ini search order, or
                                         write the commented default file
    spid3r control config ...            Read, set, reset, reload, validate spid3r.ini
    spid3r control logs [--errors|--rotated] [N]
                                         Tail main, error, or rotated log (default 50 lines)
    spid3r control logs rotate           Rotate the active diagnostic log to .log.1
    spid3r control logs clear [--errors|--main|--all]
                                         Clear diagnostic/error log files

OPTIONS:
    -h, --help             Print help information

NOTES:
    The desktop panel (spid3r-control.exe, or `spid3r control panel`) drives
    the same operations.
"),
        "bundle" => Some("\
spid3r bundle - Package into a distribution (add --self-contained to embed the runtime)

USAGE:
    spid3r bundle [file.matrix] [options]
    (reads [package] and [app] from spider.toml automatically when present)

OPTIONS:
    --target <target>      Target platform: wasm, desktop, android (default: wasm, or desktop with [app])
    --format <fmt>         Desktop output format: dir, exe, nsis, msix, zip, app, dmg, deb, appdir, appimage, tar.gz
    --single-file          Emit single-file HTML (wasm) or single-file executable (desktop)
    --self-contained       Embed the spid3r runtime in directory desktop bundles (dir format)
    --html <path>          HTML template or page to package
    --assets <dir>         Extra static UI assets directory to embed
    --icon <path>          Application icon (.png or .ico; auto-scaled to ICO/ICNS/hicolor/mipmap)
    --stub <path>          Override spid3r-gui runner stub binary path
    --keep-source          Include raw .matrix source alongside compiled .matrixc bytecode
    --pwa                  Emit PWA manifest.webmanifest and icons (wasm target)
    --name <product>       Override display/product name
    --id <identifier>      Override reverse-DNS bundle identifier (e.g. com.acme.app)
    --version <semver>     Override package version (default: 1.0.0)
    -o <path>              Output directory or file path
    -h, --help             Print help information
"),
        "exec" => Some("\
spid3r exec - Run bytecode on the virtual machine

USAGE:
    spid3r exec [options] <file.matrixc> [-- args...]
    spid3r exec [options] --payload <app.exe> [-- args...]

OPTIONS:
    --payload <exe>        Execute the compiled .matrixc program embedded in <exe>
                           by `spid3r build --bytecode`
    --sandbox              Deny file-system, network, process and environment
                           access from the program: the covered builtins fail
                           with the catchable error 'sandboxed: ... denied'.
                           Also enforces default 512 MiB memory cap and 30 s
                           wall-clock deadline (use --untrusted for strict
                           step/call-depth limits)
    --untrusted            Safe preset for untrusted bytecode: enables --sandbox
                           plus default --budget 10000000 and
                           --max-call-depth 256
    --budget <n>           Stop after roughly N steps with the fatal error
                           'execution budget exhausted' (--max-steps is an alias)
    --max-steps <n>        Alias for --budget <n>
    --max-call-depth <n>   Cap the call stack depth (default 1000)
    --no-opt               Disable VM runtime peeks and Tier-1 JIT
    --jit[=off|auto|eager] Configure Tier-1 JIT mode (auto-disabled under --sandbox)
    -h, --help             Print help information

NOTE: a .matrixc file is executable code, not passive data. The v3 container
SHA-256 checksum detects corruption/tampering but anyone can recompute it, so
it does NOT prove who built the file. Run bytecode from untrusted sources with
--untrusted (sandbox + step/call-depth limits).
"),
        "disasm" => Some("\
spid3r disasm - Print the human-readable bytecode disassembly

USAGE:
    spid3r disasm <file.matrixc>

OPTIONS:
    -h, --help             Print help information

A corrupt or malformed .matrixc file exits with code 4.
"),
        "repl" => Some("\
spid3r repl - Interactive read-eval-print loop

USAGE:
    spid3r repl

OPTIONS:
    -h, --help             Print help information
"),
        "test" => Some("\
spid3r test - Run differential tests

USAGE:
    spid3r test [options]

OPTIONS:
    --filter <substr>      Run tests matching substring
    --list                 List tests without executing
    --jobs <n>, -j <n>     Run test files in parallel across N workers
    --format <fmt>         Output format: text (default), json, or junit
    --watch, -w            Watch source/test files and re-run on change
    -h, --help             Print help information
"),
        "bench" => Some("\
spid3r bench - Run benchmarks

USAGE:
    spid3r bench [options] [files...]

OPTIONS:
    --engine <tree|vm>     Benchmark tree or vm engine
    --runs <n>             Number of iterations (best of N)
    --compare              Compare tree vs vm (timing + deterministic output)
    --ignore-stdout        Skip stdout comparison between runs/engines
    --no-opt               Disable bytecode optimizer and Tier-1 JIT
    --quick                Fast 3-workload summary (arith, strings, map) with p50/p95
    --gate                 Fail if performance gates regress
    -h, --help             Print help information
"),
        "fmt" => Some("\
spid3r fmt - Canonical formatting

USAGE:
    spid3r fmt [options] [files...]

OPTIONS:
    --check                Exit with code 1 if any file differs without modifying files
    --exclude <glob>       Skip files/directories matching <glob> (repeatable;
                           directory scans also honour .gitignore)
    -h, --help             Print help information
"),
        "lsp" => Some("\
spid3r lsp - Language Server Protocol over stdio

USAGE:
    spid3r lsp

OPTIONS:
    -h, --help             Print help information
"),
        "config" => Some("\
spid3r config - Read and write runtime configuration

USAGE:
    spid3r config [get KEY | set KEY VALUE | list | path | validate | reload | init]
    spid3r config init [--project] [PATH] [--force]

NOTES:
    Host spid3r.ini holds full 49-key authority (-c <path> / SPID3R_INI / exe dir / config dir).
    Project-root spid3r.ini overlays auto-load for Project-scoped and Tighten-Only keys only;
    host-only keys (paths, packages, logging, cache, modules.path, errors.log_file, spid3r.env)
    are ignored with a warning unless explicitly trusted with `spid3r -c <path>`.
    Use `--no-project-ini` (or `SPID3R_NO_PROJECT_INI=1`) to skip project overlay discovery.
    config validate reports value errors and a broken host pin (exit 1).
    Unknown options are usage errors (exit 2).
    config init refuses to overwrite an existing file unless --force is given.
    config init --help prints this help; it does not write a file.
"),
        "verify-runtime" => Some("\
spid3r verify-runtime - Verify the AOT runtime staticlib against its SHA-256 pin

USAGE:
    spid3r verify-runtime [<dir_or_manifest_or_staticlib>]

OPTIONS:
    -h, --help             Print help information

Exits 0 when verified, 2 on missing path or usage error, and 4 on checksum
mismatch, conflicting pins, or missing SHA-256 pin.
"),
        "init" => Some("\
spid3r init - Initialize a new Spid3r project

USAGE:
    spid3r init [dir] [--template <cli|http-api|gui-app|lib>]

OPTIONS:
    --template <name>, -t  Project template: cli (default), http-api, gui-app, lib
    -h, --help             Print help information
"),
        "modules" => Some("\
spid3r modules - List the modules a program imports

USAGE:
    spid3r modules <file.matrix> [--tree]

OPTIONS:
    --tree                 Print the dependency graph instead of a flat list
    -h, --help             Print help information

Each line is `<origin><TAB><path>`. The origin is where the resolver found the
module: `disk` (beside the importer or on the search path), `vendor` (from
vendor/), or `embedded` (the stdlib table compiled into the binary).
A module imported by two others is listed once and marked `(*)` in the tree.
"),
        "install" => Some("\
spid3r install - Install packages or vendor project dependencies

USAGE:
    spid3r install [<pkg>[==V|>=V|^V|@V]...] [options]

OPTIONS:
    --version <constraint> Version constraint for a single package
    --path <dir>           Local path source for a single package
    --git <url>            Git repository URL for a single package
    --rev <rev>            Git revision (branch, tag, or commit)
    --update, -u           Re-resolve and update dependencies
    --frozen, --locked     Fail if spider.lock/hashes drift from spider.toml
    --offline              Resolve strictly from local cache / local registries
    --dev                  Include [dev-dependencies]
    --extra <group>        Include [optional-dependencies.<group>] (repeatable)
    -h, --help             Print help information
"),
        "add" => Some("\
spid3r add - Declare a dependency in spider.toml and vendor it

USAGE:
    spid3r add <pkg>[==V|>=V|^V|@V] [options]

OPTIONS:
    --version <constraint> Version constraint
    --path <dir>           Local path source
    --git <url>            Git repository URL
    --rev <rev>            Git revision (branch, tag, or commit)
    -h, --help             Print help information
"),
        "remove" | "uninstall" => Some("\
spid3r remove (uninstall) - Remove dependencies from spider.toml and vendor/

USAGE:
    spid3r remove <pkg>...

OPTIONS:
    -h, --help             Print help information
"),
        "list" => Some("\
spid3r list - List locked/vendored dependencies

USAGE:
    spid3r list [--json]
"),
        "show" => Some("\
spid3r show - Inspect metadata and hashes for an installed dependency

USAGE:
    spid3r show <pkg>
"),
        "outdated" => Some("\
spid3r outdated - Check registry dependencies for newer non-yanked versions

USAGE:
    spid3r outdated [--offline]
"),
        "audit" => Some("\
spid3r audit - Verify checksums, Ed25519 signatures, advisories, and FFI surface

USAGE:
    spid3r audit [--json] [--offline]
"),
        "freeze" => Some("\
spid3r freeze - Export pinned dependencies or CycloneDX 1.5 JSON SBOM

USAGE:
    spid3r freeze [--sbom]
"),
        "cache" => Some("\
spid3r cache - Inspect or prune the global registry cache

USAGE:
    spid3r cache [dir | list | prune]
"),
        "tree" => Some("\
spid3r tree - Print the dependency graph

USAGE:
    spid3r tree
"),
        "verify" => Some("\
spid3r verify - Re-hash vendor/ and _native/ against spider.lock

USAGE:
    spid3r verify
"),
        "search" => Some("\
spid3r search - Search registry catalogs and vendor/

USAGE:
    spid3r search [query] [--category CAT] [--local]
"),
        "publish" => Some("\
spid3r publish - Publish a signed release or wheel into a registry directory

USAGE:
    spid3r publish --to-dir <dir> [--target TRIPLE]
    spid3r publish --dry-run [--to-dir <dir>] [--target TRIPLE]

OPTIONS:
    --to-dir <dir>         Registry output directory (optional with --dry-run)
    --target <triple>      Publish a prebuilt binary wheel for a target triple
    --dry-run              Validate manifest/tree and diff public API (SemVer) without writing
"),
        "tool" => Some("\
spid3r tool - Manage globally installed CLI tools declaring [bin]

USAGE:
    spid3r tool install <pkg>[==V|@V] [--path P | --git U [--rev R]] [--offline] [--force]
    spid3r tool list
    spid3r tool uninstall <pkg>
"),
        "dist" => Some("\
spid3r dist - Compile project into target package

USAGE:
    spid3r dist [options]

OPTIONS:
    -o <path>              Output artifact path
    --no-opt               Disable bytecode optimization
    -h, --help             Print help information
"),
        "pack" => Some("\
spid3r pack - Archive project

USAGE:
    spid3r pack [-o out.tar] [--target <triple>]

OPTIONS:
    -o <path>              Output archive path
    --target <triple>      Include native artifacts for <triple>
    -h, --help             Print help information
"),
        "unpack" => Some("\
spid3r unpack - Extract a packed project

USAGE:
    spid3r unpack <archive.tar> [dir]

OPTIONS:
    -h, --help             Print help information
"),
        "debug" => Some("\
spid3r debug - Line-based debugger on the VM

USAGE:
    spid3r debug <file.matrix> [options]
    spid3r debug --dap

OPTIONS:
    --break <lines>        Comma-separated breakpoints (e.g. 10,25)
    --commands <file>      Read debugger commands from file
    --dap                  Start a Debug Adapter Protocol (DAP) JSON-RPC server over stdio
    -h, --help             Print help information
"),
        "doc" => Some("\
spid3r doc - Generate documentation from Spid3r source files

USAGE:
    spid3r doc [options] [files_or_dirs...]

OPTIONS:
    --json                 Emit JSON instead of HTML
    --private              Include private declarations
    -o, --out <path>       Write output to file or directory (default: stdout)
    -h, --help             Print help information
"),
        "neofetch" => Some("\
spid3r neofetch - Display system and toolchain banner

USAGE:
    spid3r neofetch [options]

OPTIONS:
    --no-color             Disable ANSI colors
    -h, --help             Print help information
"),
        "tokens" => Some("\
spid3r tokens - Stage-0 lexer oracle dump

USAGE:
    spid3r tokens <file.matrix> [--json]

OPTIONS:
    --json                 Emit deterministic token stream JSON
    -h, --help             Print help information
"),
        "parse" => Some("\
spid3r parse - Stage-0 parser / lowering oracle dump

USAGE:
    spid3r parse <file.matrix> [--dump-ast-json | --dump-lowered-json]

OPTIONS:
    --dump-ast-json        Emit AST as deterministic JSON
    --dump-lowered-json    Emit lowered AST as deterministic JSON
    -h, --help             Print help information
"),
        "version" => Some("\
spid3r version - Print toolchain version and exit

USAGE:
    spid3r version

OPTIONS:
    -h, --help             Print help information
"),
        _ => None,
    }
}

fn usage(msg: &str) -> Diagnostic {
    Diagnostic::new(Phase::Usage, format!("usage error: {}", msg))
}

fn read_source(path: &str) -> Result<(String, Arc<str>), Diagnostic> {
    let p = Path::new(path);
    if !p.is_file() {
        return Err(usage(&format!("'{}' is not a file", path)));
    }
    let src = std::fs::read_to_string(p).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidData {
            Diagnostic::new(
                Phase::Lexer,
                format!("'{}' is not valid UTF-8 source text", path),
            )
        } else {
            usage(&format!("cannot read '{}': {}", path, e))
        }
    })?;
    let file: Arc<str> = Arc::from(path);
    Ok((src, file))
}

fn front_end_source_strict(
    path: &str,
    src: &str,
    file: Arc<str>,
    strict_types: bool,
) -> Result<(crate::ast::Program, Arc<str>), Diagnostic> {
    let program = parser::parse_file(src, file.clone())?;
    let ext = semantic::Externals {
        strict_types,
        ..Default::default()
    };
    if strict_types || program.strict_types {
        semantic::check_file_with(&program, true, path, &ext)?;
    } else {
        let warnings = semantic::check_file_with_warnings(&program, true, path)?;
        for w in &warnings {
            if w.message.contains("explicit call to 'main'") {
                // `errors.level` gates script-visible warnings: `error` suppresses
                // them entirely; `warn`/`info` surface them (default `info`).
                if crate::logging::level_allows(crate::logging::Level::Warn) {
                    eprintln!("{}", w.render());
                }
            }
        }
    }
    Ok((program, file))
}

/// Load and run a program on the reference runner (tree-walk).
///
/// `--budget` (spelled `--max-steps` as an alias) maps onto the statement
/// budget: one unit per statement and per loop iteration. The VM engine
/// charges the same allowance in instruction-poll batches.
/// `--max-call-depth` tightens the interpreter's recursion limit and applies
/// to the tree and VM engines (not the AOT backend).
/// `limits` carries the ini-driven run-time limits (`runtime.
/// wall_clock_limit_ms` / `runtime.memory_limit_mb`); the native AOT backend
/// is not wired to them, matching `--max-call-depth`.
fn run_tree_loaded(
    program: &crate::ast::Program,
    file: Arc<str>,
    budget: Option<u64>,
    max_call_depth: Option<usize>,
    limits: &(
        Option<crate::budget::WallClock>,
        Option<crate::budget::MemLimit>,
    ),
) -> Result<i32, Diagnostic> {
    let dirs = modules::default_module_dirs();
    let mut interp = Interp::new(file, dirs);
    interp.set_budget(budget.map(crate::budget::Budget::new));
    if let Some(n) = max_call_depth {
        interp.set_max_call_depth(n);
    }
    interp.set_wall_clock(limits.0.clone());
    interp.set_mem_limit(limits.1.clone());
    interp.run_program(program)
}

/// `spid3r run` has no webview, so a program that calls the `gui_*`
/// natives would die later with an engine-specific error (`unknown name` on
/// the tree engine, `null is not callable` on the VM). Detect it up front from
/// the token stream (comments and string literals are ignored) and point the
/// user at `spid3r gui` instead.
fn reject_gui_source(path: &str, src: &str, file: Arc<str>) -> Result<(), Diagnostic> {
    if !src.contains("gui_") {
        return Ok(());
    }
    const GUI_FUNCTIONS: &[&str] = &[
        "gui_eval",
        "gui_set_html",
        "gui_on",
        "gui_emit",
        "gui_title",
        "gui_icon",
        "gui_size",
        "gui_min_size",
        "gui_maximize",
        "gui_fullscreen",
        "gui_resizable",
        "gui_decorations",
        "gui_theme",
        "gui_bg_color",
        "gui_devtools",
        "gui_cancel_close",
        "gui_close",
    ];
    let Ok(tokens) = crate::lexer::Lexer::new(src, file).tokenize() else {
        return Ok(()); // lex errors are reported by the normal front end
    };
    for t in &tokens {
        if let crate::lexer::token::TokenKind::Ident(name) = &t.kind {
            if GUI_FUNCTIONS.contains(&name.as_str()) {
                return Err(usage(&format!(
                    "'{}' uses the GUI function `{}` and needs a window; run it with `spid3r gui {}` instead of `spid3r run`",
                    path, name, path
                )));
            }
        }
    }
    Ok(())
}

// ----------------------------------------------------------------- commands

fn cmd_magic(rest: &[String]) -> Result<i32, Diagnostic> {
    let cwd = std::env::current_dir()
        .map_err(|e| usage(&format!("cannot determine current directory: {}", e)))?;

    let mut current: Option<&Path> = Some(&cwd);
    let mut found_dir = None;
    let mut found_target = None;

    while let Some(dir) = current {
        let cand_bare = dir.join("magic");
        if cand_bare.is_file() {
            found_dir = Some(dir.to_path_buf());
            found_target = Some(cand_bare);
            break;
        }
        let cand_matrix = dir.join("magic.matrix");
        if cand_matrix.is_file() {
            found_dir = Some(dir.to_path_buf());
            found_target = Some(cand_matrix);
            break;
        }
        let cand_mt = dir.join("magic.mt");
        if cand_mt.is_file() {
            found_dir = Some(dir.to_path_buf());
            found_target = Some(cand_mt);
            break;
        }
        current = dir.parent();
    }

    let (magic_path, project_dir) = match (found_target, found_dir) {
        (Some(target), Some(dir)) => (target, dir),
        _ => {
            return Err(usage(
                "no 'magic' file found in current directory (or any parent directory). Are you inside a Spid3r project?",
            ));
        }
    };

    if let Err(e) = std::env::set_current_dir(&project_dir) {
        return Err(usage(&format!(
            "cannot change directory to '{}': {}",
            project_dir.display(),
            e
        )));
    }

    let new_spid3r_path = match std::env::var("SPID3R_PATH") {
        Ok(existing) if !existing.is_empty() => {
            let mut paths = vec![project_dir.clone()];
            paths.extend(std::env::split_paths(&existing));
            std::env::join_paths(paths).unwrap_or_else(|_| project_dir.clone().into_os_string())
        }
        _ => project_dir.clone().into_os_string(),
    };
    std::env::set_var("SPID3R_PATH", &new_spid3r_path);

    let mut run_args: Vec<String> = Vec::new();
    let mut rest_iter = rest.iter().peekable();
    let mut script_args: Vec<String> = Vec::new();

    while let Some(arg) = rest_iter.next() {
        match arg.as_str() {
            "--engine" => {
                run_args.push(arg.clone());
                if let Some(val) = rest_iter.next() {
                    run_args.push(val.clone());
                }
            }
            "--coverage-out" => {
                run_args.push(arg.clone());
                if let Some(val) = rest_iter.next() {
                    run_args.push(val.clone());
                }
            }
            "--budget" => {
                run_args.push(arg.clone());
                if let Some(val) = rest_iter.next() {
                    run_args.push(val.clone());
                }
            }
            "--max-steps" | "--max-call-depth" => {
                run_args.push(arg.clone());
                if let Some(val) = rest_iter.next() {
                    run_args.push(val.clone());
                }
            }
            "--sandbox" => {
                run_args.push(arg.clone());
            }
            a if a.starts_with("--engine=") => {
                let val = a.strip_prefix("--engine=").unwrap();
                run_args.push("--engine".to_string());
                run_args.push(val.to_string());
            }
            a if a.starts_with("--budget=") => {
                let val = a.strip_prefix("--budget=").unwrap();
                run_args.push("--budget".to_string());
                run_args.push(val.to_string());
            }
            a if a.starts_with("--max-steps=") => {
                let val = a.strip_prefix("--max-steps=").unwrap();
                run_args.push("--max-steps".to_string());
                run_args.push(val.to_string());
            }
            a if a.starts_with("--max-call-depth=") => {
                let val = a.strip_prefix("--max-call-depth=").unwrap();
                run_args.push("--max-call-depth".to_string());
                run_args.push(val.to_string());
            }
            a if a.starts_with("--coverage-out=") => {
                let val = a.strip_prefix("--coverage-out=").unwrap();
                run_args.push("--coverage-out".to_string());
                run_args.push(val.to_string());
            }
            "--native" | "--prof" | "--coverage" | "--no-opt" => {
                run_args.push(arg.clone());
            }
            _ => {
                script_args.push(arg.clone());
                for trailing in rest_iter {
                    script_args.push(trailing.clone());
                }
                break;
            }
        }
    }

    let magic_file_str = magic_path.to_string_lossy().to_string();
    run_args.push(magic_file_str);
    run_args.extend(script_args);

    cmd_run(&run_args)
}

fn warn_suspicious_ini_keys(cfg: &crate::config::Config) {
    for w in crate::config::suspicious_key_warnings(cfg) {
        eprintln!("{}", w);
    }
}

/// Audit A-1: find the nearest enclosing `spider.lock` for `target_file` (or
/// CWD) and verify `vendor/` against it when present. Emits a stderr warning
/// on drift, or fails closed when `SPID3R_VERIFY_ON_RUN` is truthy.
pub(crate) fn check_vendor_integrity_for(target_file: Option<&str>) -> Result<(), Diagnostic> {
    let start_dir = match target_file {
        Some(f) => {
            let p = Path::new(f);
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else if let Ok(cwd) = std::env::current_dir() {
                cwd.join(p)
            } else {
                p.to_path_buf()
            };
            abs.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        }
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let mut cur = Some(start_dir.as_path());
    let mut root_opt: Option<PathBuf> = None;
    while let Some(dir) = cur {
        if dir.join("spider.lock").is_file() {
            root_opt = Some(dir.to_path_buf());
            break;
        }
        cur = dir.parent();
    }
    let Some(root) = root_opt else {
        return Ok(());
    };
    let strict = std::env::var("SPID3R_VERIFY_ON_RUN").is_ok_and(|v| {
        let t = v.trim();
        t == "1"
            || t.eq_ignore_ascii_case("true")
            || t.eq_ignore_ascii_case("yes")
            || t.eq_ignore_ascii_case("on")
    });
    let vendor_present = std::fs::symlink_metadata(root.join("vendor")).is_ok();
    if !strict && !vendor_present {
        return Ok(());
    }
    let report = match crate::pkg::ops::verify(&root) {
        Ok(r) => r,
        Err(e) => {
            if strict {
                return Err(Diagnostic::new(
                    Phase::Semantic,
                    format!("vendored dependency verification failed: {}", e),
                ));
            }
            eprintln!(
                "warning[pkg]: failed to verify vendored dependencies in '{}': {}",
                root.display(),
                e
            );
            return Ok(());
        }
    };
    if report.issues.is_empty() {
        return Ok(());
    }
    let summary: Vec<String> = report
        .issues
        .iter()
        .take(3)
        .map(|i| format!("{}: {}", i.name, i.kind))
        .collect();
    let msg = format!(
        "vendored dependencies in '{}' do not match spider.lock ({} issue(s): {}); run `spid3r verify` to inspect or set SPID3R_VERIFY_ON_RUN=1 to fail closed",
        root.display(),
        report.issues.len(),
        summary.join(", ")
    );
    if strict {
        return Err(Diagnostic::new(Phase::Semantic, msg));
    }
    eprintln!("warning[pkg]: {}", msg);
    Ok(())
}

/// Safe default step budget, call depth, and heap ceiling applied by
/// `--untrusted` / `--sandbox` when the caller (and `spid3r.ini`) did not
/// supply explicit caps. Normal CLI runs stay unlimited (`0`).
const UNTRUSTED_DEFAULT_BUDGET: u64 = 10_000_000;
const UNTRUSTED_DEFAULT_MAX_CALL_DEPTH: usize = 256;
const SANDBOX_DEFAULT_MEMORY_LIMIT_MB: u64 = 512;
/// TOOL-02: `--sandbox` also gets a default wall-clock deadline so an
/// untrusted script cannot loop forever; an explicit runtime.wall_clock_limit_ms
/// (or --untrusted budget) still takes precedence.
const SANDBOX_DEFAULT_WALL_CLOCK_MS: u64 = 30_000;

/// Returns true if `a` looks like a Spid3r `run` toolchain flag rather than a
/// user script's own CLI argument. Passing these after `<file>` without `--`
/// is almost always a mistake (e.g. `spid3r run prog.matrix --sandbox` would
/// otherwise silently skip sandboxing and pass `--sandbox` into `args()`).
fn is_known_run_option(a: &str) -> bool {
    matches!(
        a,
        "--native"
            | "--no-opt"
            | "--prof"
            | "--prof-out"
            | "--watch"
            | "-w"
            | "--coverage"
            | "--coverage-out"
            | "--sandbox"
            | "--untrusted"
            | "--jit"
            | "--budget"
            | "--max-steps"
            | "--max-call-depth"
            | "--engine"
    ) || a.starts_with("--jit=")
        || a.starts_with("--prof=")
        || a.starts_with("--budget=")
        || a.starts_with("--max-steps=")
        || a.starts_with("--max-call-depth=")
        || a.starts_with("--coverage-out=")
        || a.starts_with("--engine=")
}

/// Collect `(len, mtime_nanos)` for watched source files under `roots`.
/// Skips build/VCS output directories (`target`, `.git`, `node_modules`, `.spid3r`, `dist`).
fn watch_snapshot(roots: &[PathBuf]) -> std::collections::BTreeMap<PathBuf, (u64, u128)> {
    fn visit(path: &Path, out: &mut std::collections::BTreeMap<PathBuf, (u64, u128)>) {
        if path.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let watched_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "spider.toml" || n == "spid3r.ini");
            if watched_name
                || matches!(
                    ext.as_str(),
                    "matrix" | "mt" | "html" | "css" | "js" | "json" | "toml"
                )
            {
                if let Ok(meta) = std::fs::metadata(path) {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    out.insert(path.to_path_buf(), (meta.len(), mtime));
                }
            }
            return;
        }
        if !path.is_dir() {
            return;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if matches!(
                name,
                "target" | ".git" | "node_modules" | ".spid3r" | "dist" | "vendor"
            ) {
                return;
            }
        }
        if let Ok(entries) = std::fs::read_dir(path) {
            for e in entries.flatten() {
                visit(&e.path(), out);
            }
        }
    }
    let mut snap = std::collections::BTreeMap::new();
    for root in roots {
        visit(root, &mut snap);
    }
    snap
}

fn run_watch_loop<F>(label: &str, roots: &[PathBuf], mut run_once: F) -> Result<i32, Diagnostic>
where
    F: FnMut() -> Result<i32, Diagnostic>,
{
    let mut last_code = match run_once() {
        Ok(c) => c,
        Err(d) => {
            eprintln!("{}", d.render_stderr());
            EXIT_USER_ERROR
        }
    };
    let mut prev = watch_snapshot(roots);
    eprintln!(
        "[watch] watching {} file(s) for `{}` (Ctrl+C to stop)...",
        prev.len(),
        label
    );
    while !crate::stdlib::shutdown::is_requested() {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let cur = watch_snapshot(roots);
        if cur != prev {
            // Brief debounce so editors writing temp/rename settle cleanly.
            std::thread::sleep(std::time::Duration::from_millis(100));
            prev = watch_snapshot(roots);
            eprintln!("\n[watch] change detected — re-running `{}`...", label);
            last_code = match run_once() {
                Ok(c) => c,
                Err(d) => {
                    eprintln!("{}", d.render_stderr());
                    EXIT_USER_ERROR
                }
            };
        }
    }
    Ok(last_code)
}

fn cmd_run(args: &[String]) -> Result<i32, Diagnostic> {
    // Check for `--watch` / `-w` before the script positional so we can loop cleanly.
    let mut has_watch = false;
    let mut inner_args: Vec<String> = Vec::with_capacity(args.len());
    let mut seen_file = false;
    let mut skip_next = false;
    let mut watch_file: Option<PathBuf> = None;
    for a in args {
        if skip_next {
            inner_args.push(a.clone());
            skip_next = false;
            continue;
        }
        if !seen_file && matches!(a.as_str(), "--watch" | "-w") {
            has_watch = true;
            continue;
        }
        if !seen_file
            && matches!(
                a.as_str(),
                "--engine"
                    | "--prof-out"
                    | "--coverage-out"
                    | "--budget"
                    | "--max-steps"
                    | "--max-call-depth"
            )
        {
            skip_next = true;
            inner_args.push(a.clone());
            continue;
        }
        if !seen_file && !a.starts_with('-') {
            seen_file = true;
            watch_file = Some(PathBuf::from(a));
        }
        inner_args.push(a.clone());
    }
    if has_watch {
        let mut roots = Vec::new();
        if let Some(f) = watch_file {
            if let Some(p) = f.parent().filter(|p| !p.as_os_str().is_empty()) {
                roots.push(p.to_path_buf());
            } else {
                roots.push(f);
            }
        } else {
            roots.push(PathBuf::from("."));
        }
        return run_watch_loop("run", &roots, || cmd_run(&inner_args));
    }
    // D4.1: the bytecode VM is the default engine. The tree interpreter stays
    // available as the oracle via `--engine tree`; README.md's CLI table has
    // documented `run` as "execute on the VM" since the engine contract
    // (ARC-06), and every differential gate pins the two engines to identical
    // observable behavior, so this flip changes speed, not semantics.
    let mut engine = "vm";
    // An explicit `--engine` wins over the `spid3r.engine` config setting,
    // which (when present) wins over this built-in default — the precedence
    // the config schema documents for the key.
    let mut engine_set = false;
    let mut file: Option<String> = None;
    let mut no_opt = false;
    let mut prof_mode: Option<&str> = None;
    let mut prof_out: Option<String> = None;
    let mut coverage = false;
    let mut coverage_out: Option<String> = None;
    let mut budget: Option<u64> = None;
    let mut max_steps: Option<u64> = None;
    let mut max_call_depth: Option<usize> = None;
    let mut sandbox = false;
    let mut untrusted = false;
    let mut strict_types = false;
    let mut jit_override: Option<crate::vm::JitMode> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut after_double_dash = false;
    let mut i = 0;
    while i < args.len() {
        if file.is_some() {
            if !after_double_dash {
                let a = args[i].as_str();
                if a == "--" {
                    after_double_dash = true;
                    i += 1;
                    continue;
                }
                if matches!(a, "--watch" | "-w") {
                    return Err(usage("option '--watch' must appear before the script file"));
                }
                if is_known_run_option(a) {
                    // TOOL-01: accept a known run option placed after the
                    // script path (e.g. `spid3r run app.matrix --sandbox`)
                    // instead of rejecting the run or forwarding it to the
                    // script's `args()`. Emit a warning and apply the option.
                    eprintln!(
                        "warning: option '{}' appears after the script file; applying it as a spid3r run option (put it before the script path to silence this warning, or pass '--' before script arguments)",
                        a
                    );
                    // Fall through to the option parser below.
                } else {
                    // Positionals and user flags after the script path are the
                    // program's own arguments (installed for `args()` below).
                    script_args.push(args[i].clone());
                    i += 1;
                    continue;
                }
            } else {
                // Everything after `--` belongs to the script.
                script_args.push(args[i].clone());
                i += 1;
                continue;
            }
        }
        match args[i].as_str() {
            "--native" => {
                engine = "native";
                engine_set = true;
            }
            "--no-opt" => no_opt = true,
            "--strict-types" => strict_types = true,
            "--prof" => prof_mode = Some("text"),
            a if a.starts_with("--prof=") => {
                let raw = a.strip_prefix("--prof=").unwrap();
                match raw {
                    "text" | "flamegraph" | "html" | "svg" | "json" | "folded" => {
                        prof_mode = Some(raw);
                    }
                    other => {
                        return Err(usage(&format!(
                            "unknown --prof mode '{}' (expected text, flamegraph, json, or folded)",
                            other
                        )))
                    }
                }
            }
            "--prof-out" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| usage("--prof-out needs a file path"))?;
                prof_out = Some(path.clone());
            }
            "--coverage" => coverage = true,
            "--sandbox" => sandbox = true,
            "--untrusted" => {
                sandbox = true;
                untrusted = true;
            }
            "--jit" => jit_override = Some(crate::vm::JitMode::Auto),
            a if a.starts_with("--jit=") => {
                let raw = a.strip_prefix("--jit=").unwrap();
                match crate::vm::JitMode::parse(raw) {
                    Some(m) => jit_override = Some(m),
                    None => {
                        return Err(usage(&format!(
                            "unknown --jit mode '{}' (expected off, auto, or eager)",
                            raw
                        )))
                    }
                }
            }
            "--help" | "-h" => {
                if let Some(help_text) = subcommand_help("run") {
                    print!("{}", help_text);
                } else {
                    print!("{}", HELP);
                }
                return Ok(EXIT_OK);
            }
            "--max-steps" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<u64>() {
                        Ok(n) => max_steps = Some(n),
                        Err(_) => {
                            return Err(usage(&format!(
                                "--max-steps expects a non-negative step count, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--max-steps needs a step count")),
                }
            }
            a if a.starts_with("--max-steps=") => {
                let v = a.strip_prefix("--max-steps=").unwrap();
                match v.parse::<u64>() {
                    Ok(n) => max_steps = Some(n),
                    Err(_) => {
                        return Err(usage(&format!(
                            "--max-steps expects a non-negative step count, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--max-call-depth" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<usize>() {
                        Ok(n) if n >= 1 => max_call_depth = Some(n),
                        Ok(_) => return Err(usage("--max-call-depth must be at least 1")),
                        Err(_) => {
                            return Err(usage(&format!(
                                "--max-call-depth expects a depth, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--max-call-depth needs a depth")),
                }
            }
            a if a.starts_with("--max-call-depth=") => {
                let v = a.strip_prefix("--max-call-depth=").unwrap();
                match v.parse::<usize>() {
                    Ok(n) if n >= 1 => max_call_depth = Some(n),
                    Ok(_) => return Err(usage("--max-call-depth must be at least 1")),
                    Err(_) => {
                        return Err(usage(&format!(
                            "--max-call-depth expects a depth, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--budget" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<u64>() {
                        Ok(n) => budget = Some(n),
                        Err(_) => {
                            return Err(usage(&format!(
                                "--budget expects a non-negative step count, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--budget needs a step count")),
                }
            }
            a if a.starts_with("--budget=") => {
                let v = a.strip_prefix("--budget=").unwrap();
                match v.parse::<u64>() {
                    Ok(n) => budget = Some(n),
                    Err(_) => {
                        return Err(usage(&format!(
                            "--budget expects a non-negative step count, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--coverage-out" => {
                i += 1;
                match args.get(i) {
                    Some(p) => coverage_out = Some(p.clone()),
                    None => return Err(usage("--coverage-out needs a file path")),
                }
                coverage = true;
            }
            a if a.starts_with("--coverage-out=") => {
                let p = a.strip_prefix("--coverage-out=").unwrap();
                coverage_out = Some(p.to_string());
                coverage = true;
            }
            "--engine" => {
                i += 1;
                match args.get(i) {
                    Some(e) if e == "tree" || e == "vm" || e == "native" => {
                        engine = e;
                        engine_set = true;
                    }
                    Some(e) => return Err(usage(&format!("unknown engine '{}'", e))),
                    None => return Err(usage("--engine needs a value")),
                }
            }
            a if a.starts_with("--engine=") => {
                let e = a.strip_prefix("--engine=").unwrap();
                if e == "tree" || e == "vm" || e == "native" {
                    engine = e;
                    engine_set = true;
                } else {
                    return Err(usage(&format!("unknown engine '{}'", e)));
                }
            }
            a if a.starts_with("--") => return Err(usage(&format!("unknown option '{}'", a))),
            a => {
                file = Some(a.to_string());
            }
        }
        i += 1;
    }
    // Inside a project, `spid3r run` with no file runs the manifest entry.
    let file = match file {
        Some(f) => f,
        None => {
            let manifest = crate::pkg::Manifest::load(Path::new("."))
                .map_err(|e| usage(&e))?
                .ok_or_else(|| usage("run needs a .matrix file"))?;
            if !Path::new(manifest.entry()).is_file() {
                return Err(usage(&format!(
                    "entry '{}' does not exist",
                    manifest.entry()
                )));
            }
            manifest.entry().to_string()
        }
    };
    let is_bytecode = is_bytecode_path(Path::new(&file));
    // `args()` must see the program's arguments, not the interpreter's argv.
    crate::stdlib::set_script_args(script_args.clone());
    // `--max-steps` is a documented alias of `--budget`: one feature, two
    // spellings (the VM poll-batch budget on both engines). Passing both is
    // ambiguous, so it is a usage error.
    if budget.is_some() && max_steps.is_some() {
        return Err(usage("specify only one of --budget and --max-steps"));
    }
    let mut budget = budget.or(max_steps);
    // Arm the sandbox before any engine installs its globals: both engines
    // build their natives from stdlib::native_defs(), so arming here covers
    // the main engine, every imported module and every spawned task. The
    // capability record also blocks plugin functions declared with a denied
    // permission at call time.
    if sandbox {
        crate::stdlib::arm_sandbox();
    }
    // Run-time limits from spid3r.ini / SPID3R_* env (`runtime.
    // wall_clock_limit_ms`, `runtime.memory_limit_mb`): resolved once at run
    // start into Arc-shared handles, so tasks and module interpreters draw
    // the same deadline/cap. Invalid config values fall back to the defaults
    // (unlimited) with a note from the loader.
    let cfg = crate::config::snapshot();
    // "Invalid values are ignored with a note": surface the loader's notes
    // once per run through the shared diagnostic log — never stderr, never
    // fatal (`spid3r config validate` shows the same list on demand).
    for note in &cfg.notes {
        crate::logging::record("config", note);
    }
    warn_suspicious_ini_keys(&cfg);
    check_vendor_integrity_for(Some(&file))?;
    let mut run_limits = crate::budget::run_limits(&cfg);
    if sandbox && run_limits.1.is_none() {
        run_limits.1 = Some(crate::budget::MemLimit::new(
            SANDBOX_DEFAULT_MEMORY_LIMIT_MB,
        ));
    }
    if sandbox && run_limits.0.is_none() {
        run_limits.0 = Some(crate::budget::WallClock::new(SANDBOX_DEFAULT_WALL_CLOCK_MS));
    }
    if untrusted && engine == "native" {
        return Err(usage(
            "--untrusted cannot be combined with --native / --engine native (AOT executables run with full host privileges)",
        ));
    }
    if budget.is_none() {
        budget = crate::budget::configured_max_steps(&cfg);
    }
    if untrusted {
        budget = Some(
            budget
                .map(|n| n.min(UNTRUSTED_DEFAULT_BUDGET))
                .unwrap_or(UNTRUSTED_DEFAULT_BUDGET),
        );
    }
    if max_call_depth.is_none() {
        max_call_depth = crate::budget::configured_max_call_depth(&cfg);
    }
    if untrusted {
        max_call_depth = Some(
            max_call_depth
                .map(|n| n.min(UNTRUSTED_DEFAULT_MAX_CALL_DEPTH))
                .unwrap_or(UNTRUSTED_DEFAULT_MAX_CALL_DEPTH),
        );
    }
    let mut jit_cfg = crate::vm::JitConfig::from_snapshot(&cfg);
    if let Some(m) = jit_override {
        jit_cfg.mode = m;
    }
    if sandbox || no_opt || prof_mode.is_some() || coverage {
        jit_cfg.mode = crate::vm::JitMode::Off;
    }
    if is_bytecode {
        if engine_set && engine != "vm" {
            return Err(usage(
                "cannot run compiled .matrixc bytecode with --engine tree or --native; omit --engine or use --engine vm",
            ));
        }
        let bytes =
            std::fs::read(&file).map_err(|e| usage(&format!("cannot read '{}': {}", file, e)))?;
        let script = match deserialize_vmfunc(&bytes) {
            Ok(s) => s,
            Err(d) => {
                eprintln!("{}", d.render());
                return Ok(EXIT_BYTECODE);
            }
        };
        warn_untrusted_bytecode(&file, sandbox, untrusted);
        let file_name: Arc<str> = Arc::from(file.as_str());
        let dirs = modules::default_module_dirs();
        let mut vm = Vm::new(file_name, dirs);
        if no_opt {
            vm.set_opt_enabled(false);
        }
        vm.set_jit_config(jit_cfg);
        vm.set_budget(budget.map(crate::budget::Budget::new));
        if let Some(n) = max_call_depth {
            vm.set_max_call_depth(n);
        }
        vm.set_wall_clock(run_limits.0.clone());
        vm.set_mem_limit(run_limits.1.clone());
        if prof_mode.is_some() {
            vm.enable_profiling();
        }
        if coverage {
            vm.enable_coverage();
        }
        let result = vm.run_compiled(Arc::new(script));
        if let Some(pmode) = prof_mode {
            match pmode {
                "flamegraph" | "html" | "svg" => {
                    if let Some(snap) = vm.profiling_snapshot(&file) {
                        let out_path = prof_out.as_deref().unwrap_or("spid3r-profile.html");
                        let _ = std::fs::write(
                            out_path,
                            crate::vm::prof_export::render_flamegraph_html(&snap),
                        );
                        eprintln!("flamegraph written to {}", out_path);
                    }
                }
                "json" => {
                    if let Some(snap) = vm.profiling_snapshot(&file) {
                        let out_path = prof_out.as_deref().unwrap_or("spid3r-profile.json");
                        let _ = std::fs::write(
                            out_path,
                            crate::vm::prof_export::render_chrome_trace_json(&snap),
                        );
                        eprintln!("profile JSON written to {}", out_path);
                    }
                }
                "folded" => {
                    if let Some(snap) = vm.profiling_snapshot(&file) {
                        eprint!("{}", crate::vm::prof_export::render_folded(&snap));
                    }
                }
                _ => eprint!("{}", vm.profiling_report()),
            }
            if no_opt {
                eprintln!("optimizer: disabled (--no-opt)");
            } else {
                eprintln!("optimizer: precompiled (.matrixc)");
            }
        }
        if coverage {
            if let Some(c) = vm.coverage() {
                eprint!("{}", c.report());
                if let Some(path) = &coverage_out {
                    if let Err(e) = std::fs::write(path, c.lcov()) {
                        eprintln!("cannot write coverage to '{}': {}", path, e);
                    }
                }
            }
        }
        return result;
    }
    let (src, file_arc) = read_source(&file)?;
    reject_gui_source(&file, &src, file_arc.clone())?;
    // The `spid3r.engine` config key ("Default engine for `spid3r run` when
    // --engine is omitted", per the schema) was historically declared but
    // never read — the CLI used its own default regardless. An explicit
    // `--engine` flag always wins; the config value fills the gap when the
    // flag is absent.
    if !engine_set {
        match cfg.get("spid3r.engine") {
            Some("tree") | Some("vm") => engine = cfg.get("spid3r.engine").unwrap(),
            _ => {}
        }
    }
    match engine {
        "tree" => {
            if prof_mode.is_some() {
                return Err(usage(
                    "--prof is a VM/native feature; rerun with --engine vm or --native",
                ));
            }
            if coverage {
                return Err(usage(
                    "--coverage is a VM-engine feature; rerun with --engine vm",
                ));
            }
            let (program, file) = front_end_source_strict(&file, &src, file_arc, strict_types)?;
            run_tree_loaded(&program, file, budget, max_call_depth, &run_limits)
        }
        "vm" => {
            let dirs = modules::default_module_dirs();
            let (result, report, snapshot, cov) = if no_opt {
                let (program, file_name) =
                    front_end_source_strict(&file, &src, file_arc, strict_types)?;
                let (script, _public) =
                    crate::vm::compile_program_unoptimized(&program, &file, &dirs)?;
                let mut vm = Vm::new(file_name, dirs);
                // `--no-opt` disables the compile-time optimizer AND the
                // Phase 1 runtime superinstruction peeks. Inline caches stay
                // on (they are memoization, not peeks).
                vm.set_opt_enabled(false);
                vm.set_budget(budget.map(crate::budget::Budget::new));
                if let Some(n) = max_call_depth {
                    vm.set_max_call_depth(n);
                }
                vm.set_wall_clock(run_limits.0.clone());
                vm.set_mem_limit(run_limits.1.clone());
                if prof_mode.is_some() {
                    vm.enable_profiling();
                }
                if coverage {
                    vm.enable_coverage();
                }
                let r = vm.run_compiled(Arc::new(script));
                let report = vm.profiling_report();
                let snapshot = vm.profiling_snapshot(&file);
                let cov = vm
                    .coverage()
                    .map(|c| (c.report(), c.lcov()))
                    .unwrap_or_default();
                (r, report, snapshot, cov)
            } else {
                // Bytecode cache (`cache.bytecode_dir`, phase 4): key the
                // compiled container by the SHA-256 of the source bytes. A
                // hit skips the front end and the optimizer; the v3
                // checksum inside the container is verified on load and
                // `run_compiled` validates the chunk, so a corrupt entry
                // can only fall back to a fresh compile. The key is the
                // source hash, so a stale entry is impossible by
                // construction. `--no-opt` bypasses the cache (different
                // compiler output for the same source).
                let (file_name, script) = if prof_mode.is_some() || strict_types {
                    // LB-48: under `--prof`, compile fresh so optimizer stats
                    // (folded/removed/rotated loops) reflect this script.
                    // p3_t3: under `--strict-types`, skip bytecode cache so
                    // strict checks always execute.
                    let (program, file_name) =
                        front_end_source_strict(&file, &src, file_arc, strict_types)?;
                    let (script, _public) = crate::vm::compile_program(&program, &file, &dirs)?;
                    (file_name, script)
                } else {
                    match bytecode_cache_lookup_bytes(&file, src.as_bytes(), &dirs) {
                        Some(hit) => hit,
                        None => {
                            let (program, file_name) =
                                front_end_source_strict(&file, &src, file_arc, strict_types)?;
                            let (script, _public) =
                                crate::vm::compile_program(&program, &file, &dirs)?;
                            bytecode_cache_store_bytes(&file, src.as_bytes(), &dirs, &script);
                            (file_name, script)
                        }
                    }
                };
                let mut vm = Vm::new(file_name, dirs);
                vm.set_jit_config(jit_cfg);
                vm.set_budget(budget.map(crate::budget::Budget::new));
                if let Some(n) = max_call_depth {
                    vm.set_max_call_depth(n);
                }
                vm.set_wall_clock(run_limits.0.clone());
                vm.set_mem_limit(run_limits.1.clone());
                if prof_mode.is_some() {
                    vm.enable_profiling();
                }
                if coverage {
                    vm.enable_coverage();
                }
                let r = vm.run_compiled(Arc::new(script));
                let report = vm.profiling_report();
                let snapshot = vm.profiling_snapshot(&file);
                let cov = vm
                    .coverage()
                    .map(|c| (c.report(), c.lcov()))
                    .unwrap_or_default();
                (r, report, snapshot, cov)
            };
            if let Some(pmode) = prof_mode {
                match pmode {
                    "text" => {
                        eprint!("{}", report);
                    }
                    "flamegraph" | "html" | "svg" => {
                        if let Some(ref snap) = snapshot {
                            let html = crate::vm::prof_export::render_flamegraph_html(snap);
                            let out_path = prof_out.as_deref().unwrap_or("spid3r-profile.html");
                            if let Err(e) = std::fs::write(out_path, html) {
                                eprintln!("cannot write flamegraph to '{}': {}", out_path, e);
                            } else {
                                eprintln!(
                                    "flamegraph written to {} ({} insts, {:.3} ms, {} minor / {} full GC, {:.1}% GC)",
                                    out_path,
                                    snap.total_insts,
                                    (snap.wall_us as f64) / 1000.0,
                                    snap.gc_minor_delta,
                                    snap.gc_full_delta,
                                    snap.gc_share_pct
                                );
                            }
                        }
                    }
                    "json" => {
                        if let Some(ref snap) = snapshot {
                            let json_text = crate::vm::prof_export::render_chrome_trace_json(snap);
                            let out_path = prof_out.as_deref().unwrap_or("spid3r-profile.json");
                            if let Err(e) = std::fs::write(out_path, json_text) {
                                eprintln!("cannot write profile JSON to '{}': {}", out_path, e);
                            } else {
                                eprintln!("profile JSON written to {}", out_path);
                            }
                        }
                    }
                    "folded" => {
                        if let Some(ref snap) = snapshot {
                            let folded = crate::vm::prof_export::render_folded(snap);
                            if let Some(out_path) = prof_out.as_deref() {
                                if let Err(e) = std::fs::write(out_path, folded) {
                                    eprintln!(
                                        "cannot write folded stacks to '{}': {}",
                                        out_path, e
                                    );
                                } else {
                                    eprintln!("folded stacks written to {}", out_path);
                                }
                            } else {
                                eprint!("{}", folded);
                            }
                        }
                    }
                    _ => {}
                }
                if no_opt {
                    eprintln!("optimizer: disabled (--no-opt)");
                } else {
                    let st = crate::vm::last_opt_stats();
                    eprintln!(
                        "optimizer: chunks={} folded={} removed={} rotated_loops={} (consume benchmark results or compare with --no-opt)",
                        st.chunks, st.folded, st.removed, st.rotations
                    );
                }
            }
            if coverage {
                // The table goes to stderr so a program's stdout stays exactly
                // what it would be without the flag (differential tests rely
                // on that).
                eprint!("{}", cov.0);
                if let Some(path) = &coverage_out {
                    if let Err(e) = std::fs::write(path, &cov.1) {
                        eprintln!("cannot write coverage to '{}': {}", path, e);
                    }
                }
            }
            result
        }
        "native" => {
            if sandbox {
                return Err(usage(
                    "--sandbox is not supported with --native (AOT executables run with full host authority; see docs/FFI.md)",
                ));
            }
            if coverage {
                return Err(usage(
                    "--coverage is a VM-engine feature; rerun with --engine vm",
                ));
            }
            let t0 = std::time::Instant::now();
            let res = run_native_cached(&file, &src, file_arc, budget, &script_args);
            if let Some(pmode) = prof_mode {
                let wall_us = t0.elapsed().as_micros() as u64;
                let snap = crate::vm::prof_export::ProfSnapshot {
                    engine: "native-aot".to_string(),
                    script: file.clone(),
                    total_insts: 0,
                    wall_us,
                    folded: vec![(format!("aot;{}", file), 0, wall_us)],
                    funcs: vec![(file.clone(), 1, 0, 0, wall_us)],
                    line_allocs: Vec::new(),
                    trace_events: vec![crate::vm::prof_export::ProfTraceEvent {
                        name: file.clone(),
                        cat: "aot",
                        ts_us: 0,
                        dur_us: wall_us,
                        self_insts: 0,
                    }],
                    ..Default::default()
                };
                match pmode {
                    "flamegraph" | "html" | "svg" => {
                        let out_path = prof_out.as_deref().unwrap_or("spid3r-profile.html");
                        let _ = std::fs::write(
                            out_path,
                            crate::vm::prof_export::render_flamegraph_html(&snap),
                        );
                        eprintln!(
                            "AOT flamegraph written to {} ({:.3} ms)",
                            out_path,
                            (wall_us as f64) / 1000.0
                        );
                    }
                    "json" => {
                        let out_path = prof_out.as_deref().unwrap_or("spid3r-profile.json");
                        let _ = std::fs::write(
                            out_path,
                            crate::vm::prof_export::render_chrome_trace_json(&snap),
                        );
                        eprintln!("AOT profile JSON written to {}", out_path);
                    }
                    "folded" => {
                        eprint!("{}", crate::vm::prof_export::render_folded(&snap));
                    }
                    _ => {
                        eprintln!(
                            "==== native AOT profile ====\nscript: {}\nwall_ms: {:.3}",
                            file,
                            (wall_us as f64) / 1000.0
                        );
                    }
                }
            }
            res
        }
        _ => unreachable!(),
    }
}

#[cfg(not(feature = "native"))]
fn run_native_cached(
    _file: &str,
    _src: &str,
    _file_arc: Arc<str>,
    _budget: Option<u64>,
    _script_args: &[String],
) -> Result<i32, Diagnostic> {
    Err(usage(
        "--native requires a toolchain built with --features native",
    ))
}

#[cfg(feature = "native")]
fn run_native_cached(
    file: &str,
    src: &str,
    file_arc: Arc<str>,
    budget: Option<u64>,
    script_args: &[String],
) -> Result<i32, Diagnostic> {
    let mut key_buf = Vec::with_capacity(src.len() + 256);
    key_buf.extend_from_slice(b"spid3r-aot-cache-v2\0");
    key_buf.extend_from_slice(env!("CARGO_PKG_VERSION").as_bytes());
    key_buf.push(0);
    if let Ok(exe) = std::env::current_exe() {
        key_buf.extend_from_slice(exe.to_string_lossy().as_bytes());
        if let Ok(meta) = std::fs::metadata(&exe) {
            key_buf.extend_from_slice(&meta.len().to_le_bytes());
            if let Ok(mtime) = meta.modified() {
                if let Ok(d) = mtime.duration_since(std::time::UNIX_EPOCH) {
                    key_buf.extend_from_slice(&d.as_nanos().to_le_bytes());
                }
            }
        }
    }
    key_buf.push(0);
    let canon = std::fs::canonicalize(file).unwrap_or_else(|_| PathBuf::from(file));
    key_buf.extend_from_slice(canon.to_string_lossy().as_bytes());
    key_buf.push(0);
    if let Some(b) = budget {
        key_buf.extend_from_slice(&b.to_le_bytes());
    }
    key_buf.push(0);
    key_buf.extend_from_slice(src.as_bytes());
    // LB-46: hash transitive imported modules into the AOT cache key so edits
    // to any imported module invalidate the cached executable.
    if let Ok(graph) = crate::modules::graph::build(Path::new(file), &[]) {
        for node in graph.nodes.iter().skip(1) {
            key_buf.push(0);
            key_buf.extend_from_slice(node.path.to_string_lossy().as_bytes());
            key_buf.push(0);
            if let Ok(mod_src) = crate::modules::read_module_source(&node.path) {
                key_buf.extend_from_slice(mod_src.as_bytes());
            }
        }
    }
    let key = crate::pkg::sha256_hex(&key_buf);

    let cache_dir = std::env::var_os("SPID3R_AOT_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("spid3r-aot-cache"));
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    let cached_exe = cache_dir.join(format!("{key}{suffix}"));
    let sidecar = cache_dir.join(format!("{key}{suffix}.sha256"));

    if cached_exe.is_file() || sidecar.is_file() {
        let exe_bytes = match std::fs::read(&cached_exe) {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "error[bytecode]: cannot read cached AOT binary '{}': {}",
                    cached_exe.display(),
                    e
                );
                return Ok(EXIT_BYTECODE);
            }
        };
        let sidecar_txt = match std::fs::read_to_string(&sidecar) {
            Ok(s) => s,
            Err(_) => {
                eprintln!(
                    "error[bytecode]: missing or unreadable checksum sidecar '{}'",
                    sidecar.display()
                );
                return Ok(EXIT_BYTECODE);
            }
        };
        let expected = sidecar_txt.split_whitespace().next().unwrap_or("");
        let actual = crate::pkg::sha256_hex(&exe_bytes);
        if actual != expected {
            eprintln!(
                "error[bytecode]: cached AOT binary '{}' failed SHA-256 verification",
                cached_exe.display()
            );
            return Ok(EXIT_BYTECODE);
        }
    } else {
        std::fs::create_dir_all(&cache_dir).map_err(|e| {
            Diagnostic::new(
                Phase::Build,
                format!(
                    "cannot create AOT cache dir '{}': {}",
                    cache_dir.display(),
                    e
                ),
            )
        })?;
        let (program, _) = front_end_source_strict(file, src, file_arc, false)?;
        // LB-46: flatten static imports into a single compilation unit, matching `spid3r build`.
        let program = crate::native::modules::flatten_imports(&program, file)?;
        let stem = Path::new(file)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("program");
        let tmp_exe = cache_dir.join(format!("{key}.{}.tmp{suffix}", std::process::id()));
        let enforce = budget.map(|b| i64::try_from(b).unwrap_or(i64::MAX).max(1));
        crate::native::link::build_program_aot(&program, stem, &tmp_exe, true, enforce)?;
        let bytes = std::fs::read(&tmp_exe).map_err(|e| {
            Diagnostic::new(
                Phase::Build,
                format!(
                    "cannot read built AOT binary '{}': {}",
                    tmp_exe.display(),
                    e
                ),
            )
        })?;
        let hex = crate::pkg::sha256_hex(&bytes);
        let fname = cached_exe
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("cached");
        let _ = std::fs::rename(&tmp_exe, &cached_exe);
        if !cached_exe.is_file() {
            std::fs::copy(&tmp_exe, &cached_exe).map_err(|e| {
                Diagnostic::new(
                    Phase::Build,
                    format!(
                        "cannot populate AOT cache '{}': {}",
                        cached_exe.display(),
                        e
                    ),
                )
            })?;
            let _ = std::fs::remove_file(&tmp_exe);
        }
        std::fs::write(&sidecar, format!("{hex}  {fname}\n")).map_err(|e| {
            Diagnostic::new(
                Phase::Build,
                format!(
                    "cannot write AOT cache checksum '{}': {}",
                    sidecar.display(),
                    e
                ),
            )
        })?;
    }

    let mut cmd = std::process::Command::new(&cached_exe);
    cmd.args(script_args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(Diagnostic::new(
            Phase::Runtime,
            format!(
                "cannot exec cached AOT binary '{}': {}",
                cached_exe.display(),
                err
            ),
        ))
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status().map_err(|e| {
            Diagnostic::new(
                Phase::Runtime,
                format!(
                    "cannot run cached AOT binary '{}': {}",
                    cached_exe.display(),
                    e
                ),
            )
        })?;
        Ok(status.code().unwrap_or(EXIT_USER_ERROR))
    }
}

/// Cache directory for compiled bytecode (`cache.bytecode_dir` in
/// spid3r.ini); None when unset or empty. Frozen to remote `config.set`:
/// a peer that could relocate it could feed the host pre-built bytecode.
fn bytecode_cache_dir() -> Option<PathBuf> {
    let dir = crate::config::get("cache.bytecode_dir")?;
    if dir.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(dir))
}

/// Bumped whenever compiler / optimizer output changes for UNCHANGED source.
///
/// The key used to be the SHA-256 of the source alone. That guarantees a
/// stale entry cannot survive a source edit, but it does NOT survive a
/// compiler upgrade: an old `.matrixc` has a valid v3 checksum, loads fine,
/// and simply contains pre-upgrade bytecode. That is semantically safe but
/// means new optimizations never take effect, and an optimized-vs-`--no-opt`
/// A/B run would silently measure stale code. Mixing a fixed epoch into the
/// hash invalidates every entry in one step; the old files are just orphans.
/// Bump this whenever a pass in `src/vm/opt.rs` (or the compiler itself)
/// changes what it emits for unchanged source.
const BYTECODE_CACHE_EPOCH: &[u8] = b"spid3r-bytecode-cache-v3";

/// Maximum total size of cached `.matrixc` entries in `cache.bytecode_dir` (`P6-1`, 128 MiB).
const BYTECODE_CACHE_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Skip leading whitespace, `//` line comments, and `/* ... */` block comments.
fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                return bytes.len();
            }
            continue;
        }
        break;
    }
    i
}

/// Parse a double-quoted string literal at `bytes[i] == b'"'`, returning `(value, next_index)`.
fn scan_quoted_import_spec(bytes: &[u8], mut i: usize) -> Option<(String, usize)> {
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let mut out = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some((out, i + 1));
        }
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'\\' => out.push('\\'),
                b'"' => out.push('"'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                other => {
                    out.push('\\');
                    out.push(other as char);
                }
            }
            i += 1;
            continue;
        }
        if b == b'\n' || b == b'\r' {
            return None;
        }
        if b.is_ascii() {
            out.push(b as char);
            i += 1;
        } else {
            let s = std::str::from_utf8(&bytes[i..]).ok()?;
            let ch = s.chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

/// Fast leading-import scanner for bytecode cache invalidation (`P6-1`): Spid3r
/// requires all `import` statements to precede declarations, so scanning stops
/// at the first non-import top-level token without full parsing.
fn scan_leading_import_specs(src: &str) -> Vec<String> {
    let mut s = src.strip_prefix('\u{FEFF}').unwrap_or(src);
    if s.starts_with("#!") {
        if let Some(nl) = s.find('\n') {
            s = &s[nl + 1..];
        } else {
            return Vec::new();
        }
    }
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut specs = Vec::new();
    loop {
        i = skip_ws_and_comments(bytes, i);
        if i >= bytes.len() || !bytes[i..].starts_with(b"import") {
            break;
        }
        let after_kw = i + b"import".len();
        let next_b = bytes.get(after_kw).copied().unwrap_or(0);
        if !(next_b.is_ascii_whitespace() || next_b == b'{' || next_b == b'/') {
            break;
        }
        i = skip_ws_and_comments(bytes, after_kw);
        if bytes.get(i) == Some(&b'{') {
            i += 1;
            while i < bytes.len() && bytes[i] != b'}' {
                i += 1;
            }
            if bytes.get(i) != Some(&b'}') {
                break;
            }
            i = skip_ws_and_comments(bytes, i + 1);
            if !bytes[i..].starts_with(b"from") {
                break;
            }
            let after_from = i + b"from".len();
            let from_next = bytes.get(after_from).copied().unwrap_or(0);
            if !(from_next.is_ascii_whitespace() || from_next == b'"' || from_next == b'/') {
                break;
            }
            i = skip_ws_and_comments(bytes, after_from);
        }
        let Some((spec, after_str)) = scan_quoted_import_spec(bytes, i) else {
            break;
        };
        specs.push(spec);
        i = after_str;
        while i < bytes.len() && bytes[i] != b';' {
            if bytes[i] == b'\n' {
                // Keep scanning if `as alias\n;` spans lines, unless another token starts.
                let next = skip_ws_and_comments(bytes, i + 1);
                if next >= bytes.len() {
                    i = next;
                    break;
                }
                if bytes[next] != b';' && !bytes[next..].starts_with(b"as") {
                    i = next;
                    break;
                }
            }
            i += 1;
        }
        if bytes.get(i) == Some(&b';') {
            i += 1;
        } else {
            break;
        }
    }
    specs
}

/// Collect sorted `(canonical_path, sha256_hex)` pairs for all transitive disk
/// imports of `(entry_file, entry_src)`. Returns `None` if resolution or reading
/// fails so compilation falls back cleanly to normal frontend error reporting.
fn collect_transitive_import_digests(
    entry_file: &str,
    entry_src: &str,
    dirs: &[PathBuf],
) -> Option<Vec<(String, String)>> {
    let initial_specs = scan_leading_import_specs(entry_src);
    if initial_specs.is_empty() {
        return Some(Vec::new());
    }
    let entry_path = PathBuf::from(entry_file);
    let entry_canon = std::fs::canonicalize(&entry_path).unwrap_or(entry_path);
    let mut visited: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    visited.insert(entry_canon);

    let mut queue: std::collections::VecDeque<(String, Vec<String>)> =
        std::collections::VecDeque::new();
    queue.push_back((entry_file.to_string(), initial_specs));
    let mut deps: Vec<(String, String)> = Vec::new();

    while let Some((importer, specs)) = queue.pop_front() {
        for spec in specs {
            let resolved = crate::modules::resolve::resolve_module(&importer, &spec, dirs).ok()?;
            if resolved.origin == crate::modules::resolve::ModuleOrigin::Embedded {
                continue;
            }
            let canon =
                std::fs::canonicalize(&resolved.path).unwrap_or_else(|_| resolved.path.clone());
            if !visited.insert(canon.clone()) {
                continue;
            }
            let dep_bytes = std::fs::read(&resolved.path).ok()?;
            let digest = crate::pkg::sha256_hex(&dep_bytes);
            deps.push((canon.to_string_lossy().into_owned(), digest));
            if let Ok(dep_src) = std::str::from_utf8(&dep_bytes) {
                let sub_specs = scan_leading_import_specs(dep_src);
                if !sub_specs.is_empty() {
                    queue.push_back((resolved.path.to_string_lossy().into_owned(), sub_specs));
                }
            }
        }
    }
    deps.sort();
    Some(deps)
}

/// Cache key: SHA-256 of the source bytes, compiler epoch, and sorted transitive
/// import `(canonical_path, sha256)` digests (`P6-1`).
fn bytecode_cache_key_with_deps(src: &[u8], deps: &[(String, String)]) -> String {
    let extra: usize = deps.iter().map(|(p, h)| 6 + p.len() + h.len()).sum();
    let mut keyed = Vec::with_capacity(src.len() + BYTECODE_CACHE_EPOCH.len() + extra);
    keyed.extend_from_slice(src);
    keyed.extend_from_slice(BYTECODE_CACHE_EPOCH);
    for (p, h) in deps {
        keyed.extend_from_slice(b"\0dep\0");
        keyed.extend_from_slice(p.as_bytes());
        keyed.push(b'=');
        keyed.extend_from_slice(h.as_bytes());
    }
    crate::pkg::sha256_hex(&keyed)
}

/// Enforce `max_bytes` total size on `.matrixc` entries inside `dir` by evicting
/// oldest-mtime entries (never deleting `keep_path`).
fn evict_bytecode_cache_lru(dir: &Path, keep_path: &Path, max_bytes: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    for ent in rd.flatten() {
        let p = ent.path();
        if p.extension().and_then(|e| e.to_str()) != Some("matrixc") {
            continue;
        }
        let Ok(meta) = ent.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        total = total.saturating_add(len);
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        entries.push((p, len, mtime));
    }
    if total <= max_bytes {
        return;
    }
    entries.sort_by_key(|(_, _, mtime)| *mtime);
    let keep_name = keep_path.file_name();
    for (p, len, _) in entries {
        if total <= max_bytes {
            break;
        }
        if p == keep_path || (keep_name.is_some() && p.file_name() == keep_name) {
            continue;
        }
        if std::fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Look up the compiled container for `file`, keyed by the SHA-256 of the
/// entry source bytes, compiler epoch, and all transitive disk imports (`P6-1`).
/// A corrupt or unverified entry falls back to fresh compilation.
fn bytecode_cache_lookup_bytes(
    file: &str,
    src: &[u8],
    dirs: &[PathBuf],
) -> Option<(Arc<str>, crate::value::VmFunc)> {
    let dir = bytecode_cache_dir()?;
    let src_str = std::str::from_utf8(src).ok()?;
    let deps = collect_transitive_import_digests(file, src_str, dirs)?;
    let key = bytecode_cache_key_with_deps(src, &deps);
    let path = dir.join(format!("{}.matrixc", key));
    let bytes = std::fs::read(&path).ok()?;
    let script = deserialize_vmfunc(&bytes).ok()?;
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    Some((Arc::from(file), script))
}

/// Store the compiled container for `file` keyed by entry + transitive imports
/// and enforce LRU size bounding (`BYTECODE_CACHE_MAX_BYTES`).
fn bytecode_cache_store_bytes(
    file: &str,
    src: &[u8],
    dirs: &[PathBuf],
    script: &crate::value::VmFunc,
) {
    let Some(dir) = bytecode_cache_dir() else {
        return;
    };
    let Ok(src_str) = std::str::from_utf8(src) else {
        return;
    };
    let Some(deps) = collect_transitive_import_digests(file, src_str, dirs) else {
        return;
    };
    let key = bytecode_cache_key_with_deps(src, &deps);
    let path = dir.join(format!("{}.matrixc", key));
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    if std::fs::write(&path, serialize_vmfunc(script)).is_ok() {
        evict_bytecode_cache_lru(&dir, &path, BYTECODE_CACHE_MAX_BYTES);
    }
}

#[cfg(test)]
fn cmd_check(args: &[String]) -> Result<i32, Diagnostic> {
    cmd_check_with(args, false)
}

fn collect_matrix_files_recursive(dir: &Path, out: &mut Vec<String>) -> Result<(), Diagnostic> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| usage(&format!("cannot read '{}': {}", dir.display(), e)))?;
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_matrix_files_recursive(&p, out)?;
        } else if p.is_file() && is_source_path(&p) {
            out.push(p.to_string_lossy().to_string());
        }
    }
    Ok(())
}

fn sort_diagnostics_for_json(diags: &mut [Diagnostic]) {
    diags.sort_by(|a, b| {
        let ka = a
            .span
            .as_ref()
            .map(|s| (s.file.as_ref(), s.line, s.col))
            .unwrap_or(("", u32::MAX, u32::MAX));
        let kb = b
            .span
            .as_ref()
            .map(|s| (s.file.as_ref(), s.line, s.col))
            .unwrap_or(("", u32::MAX, u32::MAX));
        ka.cmp(&kb).then_with(|| a.message.cmp(&b.message))
    });
}

fn check_cache_dir() -> Option<PathBuf> {
    if std::env::var("SPID3R_NO_CHECK_CACHE")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    if let Ok(dir) = std::env::var("SPID3R_CHECK_CACHE_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    Some(std::env::temp_dir().join("spid3r-check-cache-v1"))
}

fn check_cache_key(
    file: &str,
    src: &str,
    deny_warnings: bool,
    strict_types: bool,
    allow: &[String],
) -> Option<String> {
    let dirs = modules::default_module_dirs();
    let deps = collect_transitive_import_digests(file, src, &dirs)?;
    let path = PathBuf::from(file);
    let canon = std::fs::canonicalize(&path).unwrap_or(path);
    let mut payload: Vec<u8> = Vec::with_capacity(src.len() + 256);
    payload.extend_from_slice(b"spid3r-check-v1\0");
    payload.extend_from_slice(crate::VERSION.as_bytes());
    payload.push(0);
    payload.extend_from_slice(canon.to_string_lossy().as_bytes());
    payload.push(0);
    payload.extend_from_slice(&(src.len() as u64).to_le_bytes());
    payload.extend_from_slice(src.as_bytes());
    payload.push(if deny_warnings { 1 } else { 0 });
    payload.push(if strict_types { 1 } else { 0 });
    let mut sorted_allow: Vec<&str> = allow.iter().map(String::as_str).collect();
    sorted_allow.sort_unstable();
    payload.extend_from_slice(&(sorted_allow.len() as u32).to_le_bytes());
    for a in sorted_allow {
        payload.extend_from_slice(a.as_bytes());
        payload.push(0);
    }
    payload.extend_from_slice(&(deps.len() as u32).to_le_bytes());
    for (p, d) in deps {
        payload.extend_from_slice(p.as_bytes());
        payload.push(0);
        payload.extend_from_slice(d.as_bytes());
        payload.push(0);
    }
    Some(crate::pkg::sha256_hex(&payload))
}

#[allow(clippy::too_many_arguments)]
fn check_single_file_collect(
    file: &str,
    json: bool,
    dump: bool,
    dump_registry: bool,
    deny_warnings: bool,
    strict_types: bool,
    allow: &[String],
    diags_out: &mut Vec<Diagnostic>,
) -> Result<i32, Diagnostic> {
    let (src, file_name) = read_source(file)?;
    let cache_entry: Option<PathBuf> = if !dump && !dump_registry {
        check_cache_dir().and_then(|dir| {
            check_cache_key(file, &src, deny_warnings, strict_types, allow)
                .map(|key| dir.join(format!("{}.ok", key)))
        })
    } else {
        None
    };
    if let Some(ref entry) = cache_entry {
        if entry.is_file() {
            return Ok(EXIT_OK);
        }
    }
    let file_name_str = file_name.clone();
    let program = if dump_registry {
        parser::parse_file(&src, file_name)?
    } else {
        let (prog, parse_errors) = parser::parse_file_recovering(&src, file_name);
        if !parse_errors.is_empty() {
            if json {
                diags_out.extend(parse_errors);
            } else {
                let lines: Vec<&str> = src.lines().collect();
                let mut err_out = std::io::BufWriter::new(std::io::stderr().lock());
                for d in &parse_errors {
                    use std::io::Write;
                    let _ = writeln!(
                        err_out,
                        "{}",
                        d.render_stderr_with_lines(&file_name_str, &lines)
                    );
                }
            }
            return Ok(EXIT_USER_ERROR);
        }
        prog
    };
    // a file without fn main is a library module: checked without the main rule
    let has_main = program.stmts.iter().any(|s| match s {
        crate::ast::Stmt::Fn(f) => f.name.as_deref() == Some("main"),
        _ => false,
    });
    // `check` is the only command that surfaces lint warnings; every other
    // entry point keeps using the validity-only API.
    if dump_registry {
        // SH-5 oracle tooling (roadmap 3.1): the declaration registry as
        // deterministic JSON, for the self-host checker's parity harness.
        // The check runs first; a file that does not check errors out here.
        let registry = semantic::registry_json(&program, has_main, file)?;
        print!("{}", registry);
        return Ok(EXIT_OK);
    }
    let warnings = match semantic::check_file_collect_strict(&program, has_main, file, strict_types)
    {
        Ok(w) => w,
        Err(errors) => {
            if json {
                diags_out.extend(errors);
            } else {
                let lines: Vec<&str> = src.lines().collect();
                let mut err_out = std::io::BufWriter::new(std::io::stderr().lock());
                for e in &errors {
                    use std::io::Write;
                    let _ = writeln!(
                        err_out,
                        "{}",
                        e.render_stderr_with_lines(&file_name_str, &lines)
                    );
                }
            }
            return Ok(EXIT_USER_ERROR);
        }
    };
    let mut reported = 0usize;
    if !warnings.is_empty() {
        let lines: Vec<&str> = if json {
            Vec::new()
        } else {
            src.lines().collect()
        };
        let mut err_out = std::io::BufWriter::new(std::io::stderr().lock());
        let mut json_warnings = Vec::new();
        for w in &warnings {
            if allow.iter().any(|a| a == w.lint.as_str()) {
                continue;
            }
            reported += 1;
            if json {
                json_warnings.push(w.clone());
            } else {
                use std::io::Write;
                let _ = writeln!(
                    err_out,
                    "{}",
                    w.render_stderr_with_lines(&file_name_str, &lines)
                );
            }
        }
        if json && !json_warnings.is_empty() {
            sort_diagnostics_for_json(&mut json_warnings);
            diags_out.extend(json_warnings);
        }
    }
    if dump && !json {
        let lowered = crate::lower::lower(&program);
        println!("{:#?}", lowered.as_ref());
    }
    if deny_warnings && reported > 0 {
        let msg = format!(
            "{} warning(s) treated as errors because --deny-warnings was given",
            reported
        );
        if json {
            diags_out.push(Diagnostic::new(Phase::Semantic, msg));
            return Ok(EXIT_USER_ERROR);
        }
        return Err(Diagnostic::new(Phase::Semantic, msg));
    }
    if reported == 0 {
        if let Some(ref entry) = cache_entry {
            if let Some(parent) = entry.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(entry, b"ok");
        }
    }
    Ok(EXIT_OK)
}

fn check_single_file(
    file: &str,
    json: bool,
    dump: bool,
    dump_registry: bool,
    deny_warnings: bool,
    strict_types: bool,
    allow: &[String],
) -> Result<i32, Diagnostic> {
    let mut diags = Vec::new();
    let code = check_single_file_collect(
        file,
        json,
        dump,
        dump_registry,
        deny_warnings,
        strict_types,
        allow,
        &mut diags,
    )?;
    if json && !dump_registry {
        println!("{}", format_json_envelope(code == EXIT_OK, &diags));
    } else if !json && !dump_registry && code == EXIT_OK {
        println!("{}: ok", file);
    }
    Ok(code)
}

fn cmd_check_with(args: &[String], mut json: bool) -> Result<i32, Diagnostic> {
    // `--dump-lowered` prints what the backends actually receive. With an
    // identity lowering pass that is the same tree, but it is the only way to
    // see a desugaring rule's output without reading engine code.
    let mut dump = false;
    let mut dump_registry = false;
    let mut deny_warnings = false;
    let mut strict_types = false;
    let mut watch = false;
    let mut allow: Vec<String> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" | "--error-format=json" => json = true,
            "--error-format=human" => json = false,
            "--error-format" => {
                let fmt = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--error-format needs 'json' or 'human'"))?;
                match fmt.as_str() {
                    "json" => json = true,
                    "human" => json = false,
                    other => {
                        return Err(usage(&format!(
                            "--error-format expects 'json' or 'human', got '{}'",
                            other
                        )))
                    }
                }
                i += 1;
            }
            "--watch" | "-w" => watch = true,
            "--dump-lowered" => dump = true,
            "--dump-registry-json" => dump_registry = true,
            "--deny-warnings" => deny_warnings = true,
            "--strict-types" => strict_types = true,
            "--allow" => {
                let name = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--allow needs a lint name (e.g. unused-variable)"))?;
                allow.push(name.clone());
                i += 1;
            }
            other if other.starts_with("--") => {
                return Err(usage(&format!(
                    "check: unknown flag '{}' (supported: --json, --error-format=json|human, --watch, --dump-lowered, \
                     --dump-registry-json, --deny-warnings, --strict-types, --allow LINT)",
                    other
                )))
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }
    if positional.is_empty() {
        return Err(usage("check needs at least one file or directory"));
    }
    if watch {
        let inner: Vec<String> = args
            .iter()
            .filter(|a| !matches!(a.as_str(), "--watch" | "-w"))
            .cloned()
            .collect();
        let roots: Vec<PathBuf> = positional.iter().map(PathBuf::from).collect();
        return run_watch_loop("check", &roots, || cmd_check_with(&inner, json));
    }
    let mut files: Vec<String> = Vec::new();
    for arg in &positional {
        let path = Path::new(arg);
        if path.is_dir() {
            let before = files.len();
            collect_matrix_files_recursive(path, &mut files)?;
            if files.len() == before {
                return Err(usage(&format!(
                    "no .matrix files found in directory '{}'",
                    arg
                )));
            }
        } else {
            files.push(arg.clone());
        }
    }
    if files.len() > 1 && (dump || dump_registry) {
        return Err(usage(
            "check --dump-lowered and --dump-registry-json accept a single file",
        ));
    }
    if files.len() == 1 {
        return check_single_file(
            &files[0],
            json,
            dump,
            dump_registry,
            deny_warnings,
            strict_types,
            &allow,
        );
    }
    let mut failed = false;
    if json {
        let mut all_diags = Vec::new();
        for file in &files {
            match check_single_file_collect(
                file,
                true,
                false,
                false,
                deny_warnings,
                strict_types,
                &allow,
                &mut all_diags,
            ) {
                Ok(EXIT_OK) => {}
                Ok(_) => failed = true,
                Err(d) => {
                    all_diags.push(d);
                    failed = true;
                }
            }
        }
        println!("{}", format_json_envelope(!failed, &all_diags));
    } else {
        for file in &files {
            match check_single_file(
                file,
                false,
                false,
                false,
                deny_warnings,
                strict_types,
                &allow,
            ) {
                Ok(EXIT_OK) => {}
                Ok(_) => failed = true,
                Err(d) => {
                    eprintln!("{}", d.render_stderr());
                    let _ = std::io::Write::flush(&mut std::io::stderr());
                    failed = true;
                }
            }
        }
    }
    if failed {
        Ok(EXIT_USER_ERROR)
    } else {
        Ok(EXIT_OK)
    }
}

// ------------------------------------------------------------------ build

/// `spid3r build file.matrix [-o out] [--target triple] [--release]`
/// Compile to a native machine-code executable with the LLVM backend.
fn cmd_build(args: &[String]) -> Result<i32, Diagnostic> {
    #[cfg(not(feature = "native"))]
    {
        let _ = args;
        Err(usage(
            "the native backend is not enabled in this build; install LLVM 18.1+ \
             (see docs/BUILDING.md) and rebuild the toolchain with --features native",
        ))
    }
    #[cfg(feature = "native")]
    {
        crate::native::link::cmd_build(args)
    }
}

/// `spid3r gui file.matrix [--html page.html] [--dry-run]`
/// Run a program in a desktop window with an embedded webview.
fn cmd_gui(args: &[String]) -> Result<i32, Diagnostic> {
    #[cfg(not(feature = "gui"))]
    {
        let _ = args;
        Err(usage(
            "the GUI backend is not enabled in this build; rebuild the toolchain \
             with --features gui",
        ))
    }
    #[cfg(feature = "gui")]
    {
        crate::gui::cmd_gui(args)
    }
}

/// `spid3r bundle [file.matrix] [--target wasm|desktop|android] [--format ...] [--single-file] ...`
/// Package a Spid3r application into a standalone cross-platform bundle or native OS installer.
fn cmd_bundle(args: &[String]) -> Result<i32, Diagnostic> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = args;
        Err(usage("bundler is not supported inside WebAssembly runtime"))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut file: Option<PathBuf> = None;
        let mut target: Option<crate::bundle::BundleTarget> = None;
        let mut format = crate::bundle::BundleFormat::Dir;
        let mut format_explicit = false;
        let mut html_file: Option<PathBuf> = None;
        let mut assets_dir: Option<PathBuf> = None;
        let mut icon_file: Option<PathBuf> = None;
        let mut stub_path: Option<PathBuf> = None;
        let mut out: Option<PathBuf> = None;
        let mut single_file = false;
        let mut self_contained = false;
        let mut keep_source = false;
        let mut pwa = false;
        let mut product_name: Option<String> = None;
        let mut identifier: Option<String> = None;
        let mut version: Option<String> = None;

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--target" => {
                    i += 1;
                    let t_str = args.get(i).ok_or_else(|| {
                        usage("--target needs a value (wasm, desktop, or android)")
                    })?;
                    target =
                        Some(crate::bundle::BundleTarget::parse(t_str).map_err(|e| usage(&e))?);
                }
                "--format" => {
                    i += 1;
                    let f_str = args.get(i).ok_or_else(|| {
                        usage("--format needs a value (dir, exe, nsis, msix, zip, app, dmg, deb, appdir, appimage, tar.gz)")
                    })?;
                    format = crate::bundle::BundleFormat::parse(f_str).map_err(|e| usage(&e))?;
                    format_explicit = true;
                }
                "--html" => {
                    i += 1;
                    html_file = Some(PathBuf::from(
                        args.get(i).ok_or_else(|| usage("--html needs a path"))?,
                    ));
                }
                "--assets" => {
                    i += 1;
                    assets_dir = Some(PathBuf::from(
                        args.get(i)
                            .ok_or_else(|| usage("--assets needs a directory path"))?,
                    ));
                }
                "--icon" => {
                    i += 1;
                    icon_file = Some(PathBuf::from(
                        args.get(i)
                            .ok_or_else(|| usage("--icon needs a .png or .ico path"))?,
                    ));
                }
                "--stub" => {
                    i += 1;
                    stub_path = Some(PathBuf::from(
                        args.get(i)
                            .ok_or_else(|| usage("--stub needs a runner binary path"))?,
                    ));
                }
                "--name" => {
                    i += 1;
                    product_name = Some(
                        args.get(i)
                            .cloned()
                            .ok_or_else(|| usage("--name needs a product name"))?,
                    );
                }
                "--id" => {
                    i += 1;
                    let raw = args
                        .get(i)
                        .ok_or_else(|| usage("--id needs an application identifier"))?;
                    let valid = crate::pkg::manifest::validate_app_identifier(raw)
                        .map_err(|e| usage(&e))?;
                    identifier = Some(valid);
                }
                "--version" => {
                    i += 1;
                    version = Some(
                        args.get(i)
                            .cloned()
                            .ok_or_else(|| usage("--version needs a version string"))?,
                    );
                }
                "-o" | "--out" => {
                    i += 1;
                    out = Some(PathBuf::from(
                        args.get(i).ok_or_else(|| usage("-o needs a path"))?,
                    ));
                }
                "--single-file" => single_file = true,
                "--self-contained" => self_contained = true,
                "--keep-source" => keep_source = true,
                "--pwa" => pwa = true,
                a if a.starts_with("--") => return Err(usage(&format!("unknown option '{}'", a))),
                other => {
                    if file.is_some() {
                        return Err(usage(&format!("unexpected extra argument '{}'", other)));
                    }
                    file = Some(PathBuf::from(other));
                }
            }
            i += 1;
        }

        // Auto-load `spider.toml` from CWD (when source file omitted) or from the
        // project directory enclosing the source file.
        let manifest_dir = if let Some(ref f) = file {
            let parent = f.parent().unwrap_or(Path::new("."));
            if parent.join("spider.toml").is_file() {
                Some(parent.to_path_buf())
            } else if parent
                .parent()
                .is_some_and(|p| p.join("spider.toml").is_file())
            {
                parent.parent().map(|p| p.to_path_buf())
            } else {
                None
            }
        } else {
            std::env::current_dir()
                .ok()
                .filter(|d| d.join("spider.toml").is_file())
        };

        let loaded_manifest = match manifest_dir {
            Some(ref d) => crate::pkg::manifest::Manifest::load(d)
                .map_err(|e| Diagnostic::new(Phase::Semantic, e))?
                .map(|m| (d.clone(), m)),
            None => None,
        };

        let mut app_config: Option<crate::pkg::manifest::AppConfig> = None;
        let mut category: Option<String> = None;
        let mut copyright: Option<String> = None;

        if let Some((mdir, m)) = loaded_manifest {
            if file.is_none() {
                file = Some(mdir.join(m.entry()));
            }
            if version.is_none() && !m.version().is_empty() {
                version = Some(m.version().to_string());
            }
            if let Some(app) = m.app {
                if target.is_none() {
                    target = Some(crate::bundle::BundleTarget::Desktop);
                }
                if html_file.is_none() {
                    if let Some(ref h) = app.html {
                        html_file = Some(mdir.join(h));
                    }
                }
                if assets_dir.is_none() {
                    if let Some(ref a) = app.assets {
                        assets_dir = Some(mdir.join(a));
                    }
                }
                if icon_file.is_none() {
                    if let Some(ref ic) = app.icon {
                        icon_file = Some(mdir.join(ic));
                    }
                }
                if product_name.is_none() {
                    product_name = app.product_name.clone();
                }
                if identifier.is_none() {
                    identifier = app.identifier.clone();
                }
                category = app.category.clone();
                copyright = app.copyright.clone();
                app_config = Some(app);
            }
        }

        let source_file = file.ok_or_else(|| {
            usage("bundle needs a source file (or a spider.toml in the current directory): spid3r bundle app.matrix [--target wasm|desktop|android]")
        })?;
        let target = target.unwrap_or(if format_explicit {
            crate::bundle::BundleTarget::Desktop
        } else {
            crate::bundle::BundleTarget::Wasm
        });

        if single_file
            && !matches!(
                target,
                crate::bundle::BundleTarget::Wasm | crate::bundle::BundleTarget::Desktop
            )
        {
            return Err(crate::diagnostics::Diagnostic::new(
                crate::diagnostics::Phase::Usage,
                "--single-file applies only to --target wasm or --target desktop",
            ));
        }
        if self_contained && target != crate::bundle::BundleTarget::Desktop {
            return Err(crate::diagnostics::Diagnostic::new(
                crate::diagnostics::Phase::Usage,
                "--self-contained applies only to --target desktop",
            ));
        }
        if format != crate::bundle::BundleFormat::Dir
            && target != crate::bundle::BundleTarget::Desktop
        {
            return Err(crate::diagnostics::Diagnostic::new(
                crate::diagnostics::Phase::Usage,
                "--format applies only to --target desktop",
            ));
        }
        let opts = crate::bundle::BundleOptions {
            source_file,
            target,
            format,
            html_file,
            assets_dir,
            icon_file,
            stub_path,
            output_path: out,
            single_file,
            self_contained,
            keep_source,
            pwa,
            product_name,
            identifier,
            version,
            category,
            copyright,
            app_config,
        };

        let result_path = crate::bundle::bundle(&opts)?;
        println!("Bundle generated successfully: {}", result_path.display());
        Ok(EXIT_OK)
    }
}

fn cmd_compile(args: &[String]) -> Result<i32, Diagnostic> {
    let mut file: Option<String> = None;
    let mut out: Option<String> = None;
    let mut dump = false;
    let mut no_opt = false;
    let mut strict_types = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                i += 1;
                out = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| usage("-o needs a path"))?,
                );
            }
            "--dump" => dump = true,
            "--no-opt" => no_opt = true,
            "--strict-types" => strict_types = true,
            a if a.starts_with("--") => return Err(usage(&format!("unknown option '{}'", a))),
            a => {
                if file.is_some() {
                    return Err(usage("compile takes exactly one file"));
                }
                file = Some(a.to_string());
            }
        }
        i += 1;
    }
    let file = file.ok_or_else(|| usage("compile needs a .matrix file"))?;
    let cfg = crate::config::snapshot();
    warn_suspicious_ini_keys(&cfg);
    check_vendor_integrity_for(Some(&file))?;
    compile_file(
        &file,
        out.as_deref(),
        CompileOptions {
            dump,
            no_opt,
            entry: false,
            strict_types,
        },
    )
}

/// What `compile`/`build` share: front end -> bytecode -> serialized `.matrixc`.
struct CompileOptions {
    /// `compile --dump`: print the disassembly.
    dump: bool,
    /// `--no-opt`: skip the bytecode optimizer.
    no_opt: bool,
    /// `build`: the file comes from the project manifest; the output defaults
    /// to `target/<package>.matrixc` instead of next to the source.
    entry: bool,
    /// `--strict-types`: require explicit non-`any` type annotations on public APIs.
    strict_types: bool,
}

fn compile_file(file: &str, out: Option<&str>, opts: CompileOptions) -> Result<i32, Diagnostic> {
    let (src, file_name) = read_source(file)?;
    let program = parser::parse_file(&src, file_name)?;
    // A file without `fn main` is a library module: check it without the
    // main-required rule, then still emit its (empty-top-level) bytecode.
    let has_main = program
        .stmts
        .iter()
        .any(|s| matches!(s, Stmt::Fn(f) if f.name.as_deref() == Some("main")));
    let ext = semantic::Externals {
        strict_types: opts.strict_types,
        ..Default::default()
    };
    semantic::check_file_with(&program, has_main, file, &ext)?;
    let dirs = modules::default_module_dirs();
    let (script, _public) = if opts.no_opt {
        crate::vm::compile_program_unoptimized(&program, file, &dirs)?
    } else {
        crate::vm::compile_program(&program, file, &dirs)?
    };
    if opts.dump {
        println!("{}", disassemble(&script.chunk, "<script>"));
    }
    let bytes = serialize_vmfunc(&script);
    let out_path = match out {
        Some(o) => {
            // An extensionless `-o` path used to write an unidentifiable
            // bytecode blob that `exec` and every doc referred to as
            // `.matrixc` (F-2). Respect an explicit extension; add the
            // canonical one when the user gave none.
            if Path::new(o).extension().is_none() {
                format!("{}.matrixc", o)
            } else {
                o.to_string()
            }
        }
        None => {
            if opts.entry {
                // Project build: target/<package>.matrixc.
                let manifest = crate::pkg::Manifest::load(Path::new("."))
                    .map_err(|e| usage(&e))?
                    .ok_or_else(|| usage("no spider.toml in this directory"))?;
                std::fs::create_dir_all("target")
                    .map_err(|e| usage(&format!("cannot create target/: {}", e)))?;
                Path::new("target")
                    .join(format!("{}.matrixc", manifest.name()))
                    .to_string_lossy()
                    .to_string()
            } else {
                default_matrixc(file)
            }
        }
    };
    if let Some(parent) = Path::new(&out_path).parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            std::fs::create_dir_all(parent)
                .map_err(|e| usage(&format!("cannot create '{}': {}", parent.display(), e)))?;
        }
    }
    std::fs::write(&out_path, bytes)
        .map_err(|e| usage(&format!("cannot write '{}': {}", out_path, e)))?;
    println!("wrote {}", out_path);
    Ok(EXIT_OK)
}

/// `spid3r exec <file.matrixc>` — run bytecode on the VM.
///
/// `--sandbox` applies here as well as on `run`: exec is the
/// untrusted-bytecode distribution path, so the same stdlib sandbox arms
/// before the VM installs its globals (one shared gate for both commands).
fn cmd_exec(args: &[String]) -> Result<i32, Diagnostic> {
    let mut sandbox = false;
    let mut untrusted = false;
    let mut no_opt = false;
    let mut budget: Option<u64> = None;
    let mut max_steps: Option<u64> = None;
    let mut max_call_depth: Option<usize> = None;
    let mut jit_override: Option<crate::vm::JitMode> = None;
    let mut file: Option<String> = None;
    let mut payload_exe: Option<String> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if file.is_some() || payload_exe.is_some() {
            match args[i].as_str() {
                "--" => {
                    script_args.extend(args[i + 1..].iter().cloned());
                    break;
                }
                a if a.starts_with("--") => {
                    return Err(usage(&format!(
                        "option '{}' must appear before the bytecode file (or pass '--' before script arguments)",
                        a
                    )));
                }
                _ => return Err(usage("exec takes exactly one file")),
            }
        }
        match args[i].as_str() {
            "--payload" => {
                i += 1;
                let v = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| usage("--payload needs an executable path"))?;
                if v.starts_with("--") {
                    return Err(usage(&format!(
                        "--payload expects an executable path, got flag '{}'",
                        v
                    )));
                }
                payload_exe = Some(v);
            }
            "--sandbox" => sandbox = true,
            "--untrusted" => {
                sandbox = true;
                untrusted = true;
            }
            "--no-opt" => no_opt = true,
            "--budget" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<u64>() {
                        Ok(n) => budget = Some(n),
                        Err(_) => {
                            return Err(usage(&format!(
                                "--budget expects a non-negative step count, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--budget needs a step count")),
                }
            }
            a if a.starts_with("--budget=") => {
                let v = a.strip_prefix("--budget=").unwrap();
                match v.parse::<u64>() {
                    Ok(n) => budget = Some(n),
                    Err(_) => {
                        return Err(usage(&format!(
                            "--budget expects a non-negative step count, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--max-steps" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<u64>() {
                        Ok(n) => max_steps = Some(n),
                        Err(_) => {
                            return Err(usage(&format!(
                                "--max-steps expects a non-negative step count, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--max-steps needs a step count")),
                }
            }
            a if a.starts_with("--max-steps=") => {
                let v = a.strip_prefix("--max-steps=").unwrap();
                match v.parse::<u64>() {
                    Ok(n) => max_steps = Some(n),
                    Err(_) => {
                        return Err(usage(&format!(
                            "--max-steps expects a non-negative step count, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--max-call-depth" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<usize>() {
                        Ok(n) if n >= 1 => max_call_depth = Some(n),
                        Ok(_) => return Err(usage("--max-call-depth must be at least 1")),
                        Err(_) => {
                            return Err(usage(&format!(
                                "--max-call-depth expects a depth, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--max-call-depth needs a depth")),
                }
            }
            a if a.starts_with("--max-call-depth=") => {
                let v = a.strip_prefix("--max-call-depth=").unwrap();
                match v.parse::<usize>() {
                    Ok(n) if n >= 1 => max_call_depth = Some(n),
                    Ok(_) => return Err(usage("--max-call-depth must be at least 1")),
                    Err(_) => {
                        return Err(usage(&format!(
                            "--max-call-depth expects a depth, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--jit" => jit_override = Some(crate::vm::JitMode::Auto),
            a if a.starts_with("--jit=") => {
                let raw = a.strip_prefix("--jit=").unwrap();
                match crate::vm::JitMode::parse(raw) {
                    Some(m) => jit_override = Some(m),
                    None => {
                        return Err(usage(&format!(
                            "unknown --jit mode '{}' (expected off, auto, or eager)",
                            raw
                        )))
                    }
                }
            }
            "--help" | "-h" => {
                println!("{}", subcommand_help("exec").unwrap_or(HELP));
                return Ok(EXIT_OK);
            }
            other if other.starts_with("--") => {
                return Err(usage(&format!("unknown option '{}'", other)));
            }
            other => {
                file = Some(other.to_string());
            }
        }
        i += 1;
    }
    if budget.is_some() && max_steps.is_some() {
        return Err(usage("specify only one of --budget and --max-steps"));
    }
    let mut budget = budget.or(max_steps);
    let is_embedded_payload = payload_exe.is_some();
    let (file, bytes) = match (payload_exe, file) {
        (Some(exe), None) => {
            let entries = match crate::native::payload::read_filtered(Path::new(&exe), |name| {
                name.ends_with(".matrixc")
            }) {
                Ok(Some(e)) => e,
                Ok(None) => {
                    return Err(usage(&format!(
                        "'{}' has no embedded payload (rebuild with `spid3r build --bytecode`)",
                        exe
                    )))
                }
                Err(e) => {
                    eprintln!(
                        "error[corrupt]: embedded payload in '{}' is invalid: {}",
                        exe, e
                    );
                    return Ok(EXIT_BYTECODE);
                }
            };
            let chosen = entries
                .iter()
                .find(|(n, _)| n == "main.matrixc")
                .or_else(|| {
                    if entries.len() == 1 {
                        entries.first()
                    } else {
                        None
                    }
                })
                .ok_or_else(|| {
                    usage(&format!(
                        "'{}' does not contain a unique embedded .matrixc program",
                        exe
                    ))
                })?;
            (format!("{}!{}", exe, chosen.0), chosen.1.clone())
        }
        (None, Some(f)) => {
            let bytes =
                std::fs::read(&f).map_err(|e| usage(&format!("cannot read '{}': {}", f, e)))?;
            (f, bytes)
        }
        (Some(_), Some(_)) => {
            return Err(usage(
                "--payload and a bytecode file are mutually exclusive",
            ));
        }
        (None, None) => {
            return Err(usage("exec needs a file: spid3r exec <file.matrixc>"));
        }
    };
    let script = match deserialize_vmfunc(&bytes) {
        Ok(s) => s,
        Err(d) => {
            eprintln!("{}", d.render());
            return Ok(EXIT_BYTECODE);
        }
    };
    if !is_embedded_payload {
        warn_untrusted_bytecode(&file, sandbox, untrusted);
    }
    crate::stdlib::set_script_args(script_args);
    if sandbox {
        crate::stdlib::arm_sandbox();
    }
    let cfg = crate::config::snapshot();
    warn_suspicious_ini_keys(&cfg);
    check_vendor_integrity_for(Some(&file))?;
    let mut run_limits = crate::budget::run_limits(&cfg);
    if sandbox && run_limits.1.is_none() {
        run_limits.1 = Some(crate::budget::MemLimit::new(
            SANDBOX_DEFAULT_MEMORY_LIMIT_MB,
        ));
    }
    if sandbox && run_limits.0.is_none() {
        run_limits.0 = Some(crate::budget::WallClock::new(SANDBOX_DEFAULT_WALL_CLOCK_MS));
    }
    if budget.is_none() {
        budget = crate::budget::configured_max_steps(&cfg);
    }
    if untrusted {
        budget = Some(
            budget
                .map(|n| n.min(UNTRUSTED_DEFAULT_BUDGET))
                .unwrap_or(UNTRUSTED_DEFAULT_BUDGET),
        );
    }
    if max_call_depth.is_none() {
        max_call_depth = crate::budget::configured_max_call_depth(&cfg);
    }
    if untrusted {
        max_call_depth = Some(
            max_call_depth
                .map(|n| n.min(UNTRUSTED_DEFAULT_MAX_CALL_DEPTH))
                .unwrap_or(UNTRUSTED_DEFAULT_MAX_CALL_DEPTH),
        );
    }
    let file_arc: Arc<str> = Arc::from(file.as_str());
    let dirs = modules::default_module_dirs();
    let mut vm = Vm::new(file_arc, dirs);
    if no_opt {
        vm.set_opt_enabled(false);
    }
    let mut jit_cfg = crate::vm::JitConfig::from_snapshot(&cfg);
    if let Some(m) = jit_override {
        jit_cfg.mode = m;
    }
    if sandbox || no_opt {
        jit_cfg.mode = crate::vm::JitMode::Off;
    }
    vm.set_jit_config(jit_cfg);
    vm.set_budget(budget.map(crate::budget::Budget::new));
    if let Some(n) = max_call_depth {
        vm.set_max_call_depth(n);
    }
    vm.set_wall_clock(run_limits.0.clone());
    vm.set_mem_limit(run_limits.1.clone());
    vm.run_compiled(Arc::new(script))
}

/// `spid3r disasm <file.matrixc>` — print the human-readable disassembly.
/// Nothing is executed; a corrupt or malformed bytecode file exits 4.
fn cmd_disasm(args: &[String]) -> Result<i32, Diagnostic> {
    let file = single_file(args, "disasm")?;
    let bytes =
        std::fs::read(&file).map_err(|e| usage(&format!("cannot read '{}': {}", file, e)))?;
    let script = match deserialize_vmfunc(&bytes) {
        Ok(s) => s,
        Err(d) => {
            eprintln!("{}", d.render());
            return Ok(EXIT_BYTECODE);
        }
    };
    println!("{}", disassemble(&script.chunk, &file));
    Ok(EXIT_OK)
}

/// Default `.matrixc` output path: replace a trailing `.matrix` or `.mt` with
/// `.matrixc`, otherwise append `.matrixc`.
fn default_matrixc(file: &str) -> String {
    if let Some(stripped) = file
        .strip_suffix(".matrix")
        .or_else(|| file.strip_suffix(".mt"))
    {
        format!("{}.matrixc", stripped)
    } else {
        format!("{}.matrixc", file)
    }
}

fn single_file(args: &[String], cmd: &str) -> Result<String, Diagnostic> {
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    if files.len() != 1 {
        return Err(usage(&format!("{} takes exactly one file", cmd)));
    }
    Ok(files[0].clone())
}

/// Output format for `spid3r test`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestFormat {
    Text,
    Json,
    Junit,
}

/// Options for `spid3r test`.
struct TestOpts {
    /// Only run files whose name contains this substring.
    filter: Option<String>,
    /// Print the files that would run, without running them.
    list: bool,
    /// Number of parallel worker threads (`--jobs N`, default CPU count capped at 8).
    jobs: usize,
    /// Output format (`text` | `json` | `junit`).
    format: TestFormat,
    /// Re-run tests automatically on file changes (`--watch` / `-w`).
    watch: bool,
}

fn default_test_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(1)
}

fn parse_test_format(raw: &str) -> Result<TestFormat, Diagnostic> {
    match raw {
        "text" => Ok(TestFormat::Text),
        "json" => Ok(TestFormat::Json),
        "junit" => Ok(TestFormat::Junit),
        other => Err(usage(&format!(
            "test: unknown --format '{}' (expected text, json, or junit)",
            other
        ))),
    }
}

fn parse_test_args(args: &[String]) -> Result<TestOpts, Diagnostic> {
    let mut opts = TestOpts {
        filter: None,
        list: false,
        jobs: default_test_jobs(),
        format: TestFormat::Text,
        watch: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--filter" | "-f" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--filter needs a substring to match"))?;
                opts.filter = Some(v.clone());
                i += 2;
            }
            "--list" => {
                opts.list = true;
                i += 1;
            }
            "--watch" | "-w" => {
                opts.watch = true;
                i += 1;
            }
            "--jobs" | "-j" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--jobs needs a positive integer"))?;
                let n: usize = v
                    .parse()
                    .map_err(|_| usage(&format!("--jobs expects a positive integer, got '{}'", v)))?;
                if n == 0 {
                    return Err(usage("--jobs must be at least 1"));
                }
                opts.jobs = n;
                i += 2;
            }
            a if a.starts_with("--jobs=") => {
                let v = a.strip_prefix("--jobs=").unwrap();
                let n: usize = v
                    .parse()
                    .map_err(|_| usage(&format!("--jobs expects a positive integer, got '{}'", v)))?;
                if n == 0 {
                    return Err(usage("--jobs must be at least 1"));
                }
                opts.jobs = n;
                i += 1;
            }
            "--json" => {
                opts.format = TestFormat::Json;
                i += 1;
            }
            "--format" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--format needs text, json, or junit"))?;
                opts.format = parse_test_format(v)?;
                i += 2;
            }
            a if a.starts_with("--format=") => {
                let v = a.strip_prefix("--format=").unwrap();
                opts.format = parse_test_format(v)?;
                i += 1;
            }
            other => {
                return Err(usage(&format!(
                    "test: unknown argument '{}' (supported: --filter SUBSTR, --list, --jobs N, --json, --format text|json|junit, --watch)",
                    other
                )))
            }
        }
    }
    Ok(opts)
}

#[derive(Clone, Debug)]
struct TestOutcome {
    name: String,
    ok: bool,
    is_program: bool,
    mode_label: &'static str,
    error: Option<String>,
    duration_ms: u64,
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn json_escape_str(s: &str) -> String {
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

fn render_test_outcomes(outcomes: &[TestOutcome], format: TestFormat, total_ms: u64) -> String {
    let passed = outcomes.iter().filter(|o| o.ok).count();
    let failed = outcomes.len() - passed;
    match format {
        TestFormat::Text => {
            let mut out = String::new();
            for o in outcomes {
                if o.ok {
                    out.push_str(&format!("ok   {} {}\n", o.name, o.mode_label));
                } else {
                    out.push_str(&format!(
                        "FAIL {}: {}\n",
                        o.name,
                        o.error.as_deref().unwrap_or("failed")
                    ));
                }
            }
            out.push_str(&format!("{} ok, {} failed\n", passed, failed));
            out
        }
        TestFormat::Json => {
            let mut items = Vec::with_capacity(outcomes.len());
            for o in outcomes {
                let err_field = match &o.error {
                    Some(e) => format!(",\"error\":{}", json_escape_str(e)),
                    None => String::new(),
                };
                items.push(format!(
                    "{{\"name\":{},\"ok\":{},\"is_program\":{},\"duration_ms\":{}{}}}",
                    json_escape_str(&o.name),
                    o.ok,
                    o.is_program,
                    o.duration_ms,
                    err_field
                ));
            }
            format!(
                "{{\"ok\":{},\"passed\":{},\"failed\":{},\"duration_ms\":{},\"tests\":[{}]}}\n",
                failed == 0,
                passed,
                failed,
                total_ms,
                items.join(",")
            )
        }
        TestFormat::Junit => {
            let mut out = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"spid3r\" tests=\"{}\" failures=\"{}\" time=\"{:.3}\">\n",
                outcomes.len(),
                failed,
                total_ms as f64 / 1000.0
            );
            for o in outcomes {
                if o.ok {
                    out.push_str(&format!(
                        "  <testcase name=\"{}\" time=\"{:.3}\" />\n",
                        xml_escape(&o.name),
                        o.duration_ms as f64 / 1000.0
                    ));
                } else {
                    let msg = o.error.as_deref().unwrap_or("failed");
                    out.push_str(&format!(
                        "  <testcase name=\"{}\" time=\"{:.3}\"><failure message=\"test failed\">{}</failure></testcase>\n",
                        xml_escape(&o.name),
                        o.duration_ms as f64 / 1000.0,
                        xml_escape(msg)
                    ));
                }
            }
            out.push_str("</testsuite>\n");
            out
        }
    }
}

/// Run `jobs`-bounded parallel workers over `files` and return outcomes in
/// deterministic input order.
fn run_tests_parallel<F>(files: &[PathBuf], jobs: usize, runner: F) -> Vec<TestOutcome>
where
    F: Fn(&PathBuf) -> TestOutcome + Sync,
{
    if files.is_empty() {
        return Vec::new();
    }
    let worker_count = jobs.max(1).min(files.len());
    if worker_count <= 1 {
        return files.iter().map(&runner).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<TestOutcome>>> = (0..files.len())
        .map(|_| std::sync::Mutex::new(None))
        .collect();
    std::thread::scope(|s| {
        for _ in 0..worker_count {
            s.spawn(|| loop {
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= files.len() {
                    break;
                }
                let outcome = runner(&files[idx]);
                *results[idx].lock().unwrap() = Some(outcome);
            });
        }
    });
    results
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().unwrap())
        .collect()
}

/// Does `path` pass the `--filter` substring?
fn test_selected(opts: &TestOpts, path: &Path) -> bool {
    match &opts.filter {
        None => true,
        Some(needle) => path
            .file_stem()
            .map(|s| s.to_string_lossy().contains(needle.as_str()))
            .unwrap_or(false),
    }
}

/// Shared flag parsing for the two oracle dumps: exactly one optional flag
/// and exactly one file. An unknown flag is a usage error (exit 2).
fn dump_args(args: &[String], cmd: &str, flag: &str) -> Result<(bool, String), Diagnostic> {
    let mut set = false;
    let mut file: Option<String> = None;
    for a in args {
        if a == flag {
            set = true;
        } else if a.starts_with("--") {
            return Err(usage(&format!("unknown option '{}' for {}", a, cmd)));
        } else if file.is_some() {
            return Err(usage(&format!("{} takes exactly one file", cmd)));
        } else {
            file = Some(a.clone());
        }
    }
    let file = file.ok_or_else(|| usage(&format!("{} needs a .matrix file", cmd)))?;
    Ok((set, file))
}

/// `spid3r tokens <file.matrix> [--json]` — the stage-0 oracle dump (SH-5):
/// the lexer's token stream. `--json` prints the deterministic JSON the
/// self-host parity harness diffs against; without it, a one-line summary.
/// Lex errors print in the standard diagnostic form and exit 1.
fn cmd_tokens(args: &[String]) -> Result<i32, Diagnostic> {
    let (json, file) = dump_args(args, "tokens", "--json")?;
    let (src, file_name) = read_source(&file)?;
    let toks = crate::lexer::Lexer::new(&src, file_name.clone()).tokenize()?;
    if json {
        use std::io::Write;
        let stdout = std::io::stdout();
        let mut w = std::io::BufWriter::with_capacity(64 * 1024, stdout.lock());
        let _ = crate::oracle::write_tokens_json(&file_name, &toks, &mut w);
        let _ = w.flush();
    } else {
        println!("{} tokens", toks.len());
    }
    Ok(EXIT_OK)
}

/// `spid3r parse <file.matrix> [--dump-ast-json] [--dump-lowered-json]` —
/// the stage-0 oracle dumps (SH-5): the parse tree, or the tree after
/// `crate::lower` (the form every backend consumes — the Phase-4 parity
/// target). Both print deterministic JSON. Parse errors exit 1; the dumps
/// never run the semantic checker or any engine.
fn cmd_parse(args: &[String]) -> Result<i32, Diagnostic> {
    let mut dump = false;
    let mut dump_lowered = false;
    let mut file: Option<String> = None;
    for a in args {
        match a.as_str() {
            "--dump-ast-json" => dump = true,
            "--dump-lowered-json" => dump_lowered = true,
            other if other.starts_with("--") => {
                return Err(usage(&format!(
                    "unknown option '{}' for parse (supported: --dump-ast-json, --dump-lowered-json)",
                    other
                )));
            }
            other => {
                if file.is_some() {
                    return Err(usage("parse takes exactly one file"));
                }
                file = Some(other.to_string());
            }
        }
    }
    let file = file.ok_or_else(|| usage("parse needs a .matrix file"))?;
    let (src, file_name) = read_source(&file)?;
    let prog = parser::parse_file(&src, file_name.clone())?;
    if dump {
        print!("{}", crate::oracle::program_to_json(&file_name, &prog));
    } else if dump_lowered {
        let lowered = crate::lower::lower(&prog);
        print!(
            "{}",
            crate::oracle::program_to_json(&file_name, lowered.as_ref())
        );
    } else {
        println!("ok: {} top-level statements", prog.stmts.len());
    }
    Ok(EXIT_OK)
}

fn cmd_test(args: &[String]) -> Result<i32, Diagnostic> {
    // Audit: the argument vector used to be discarded (`_args`), so
    // `spid3r test whatever` silently ran everything.
    let opts = parse_test_args(args)?;
    if opts.watch {
        let inner: Vec<String> = args
            .iter()
            .filter(|a| !matches!(a.as_str(), "--watch" | "-w"))
            .cloned()
            .collect();
        let mut roots = Vec::new();
        for cand in ["src", "tests", "examples", "spider.toml"] {
            let p = PathBuf::from(cand);
            if p.exists() {
                roots.push(p);
            }
        }
        if roots.is_empty() {
            roots.push(PathBuf::from("."));
        }
        return run_watch_loop("test", &roots, || cmd_test(&inner));
    }
    let suite_t0 = std::time::Instant::now();
    let root = PathBuf::from("examples");
    if !root.is_dir() {
        if Path::new("spider.toml").is_file() {
            let manifest = crate::pkg::Manifest::load(Path::new("."))
                .map_err(|e| usage(&e))?
                .ok_or_else(|| usage("cannot read spider.toml"))?;
            let mut all_outcomes = Vec::new();
            if manifest.members.is_empty() {
                all_outcomes.extend(project_test_in(Path::new("."), &opts)?);
                if opts.list {
                    return Ok(EXIT_OK);
                }
                let total_failed = all_outcomes.iter().filter(|o| !o.ok).count();
                print!(
                    "{}",
                    render_test_outcomes(
                        &all_outcomes,
                        opts.format,
                        suite_t0.elapsed().as_millis() as u64
                    )
                );
                if total_failed == 0 {
                    return Ok(EXIT_OK);
                }
                return Ok(EXIT_USER_ERROR);
            } else {
                // Workspace: test every member in its own directory.
                for member in &manifest.members {
                    if opts.format == TestFormat::Text && !opts.list {
                        println!("== member {} ==", member);
                    }
                    let mut member_outcomes = project_test_in(Path::new(member), &opts)?;
                    if opts.format == TestFormat::Text && !opts.list {
                        let m_ok = member_outcomes.iter().filter(|o| o.ok).count();
                        let m_fail = member_outcomes.len() - m_ok;
                        for o in &member_outcomes {
                            if o.ok {
                                println!("ok   {} {}", o.name, o.mode_label);
                            } else {
                                println!(
                                    "FAIL {}: {}",
                                    o.name,
                                    o.error.as_deref().unwrap_or("failed")
                                );
                            }
                        }
                        println!("member {}: {} ok, {} failed", member, m_ok, m_fail);
                    }
                    for o in &mut member_outcomes {
                        o.name = format!("{}/{}", member, o.name);
                    }
                    all_outcomes.extend(member_outcomes);
                }
                if opts.list {
                    return Ok(EXIT_OK);
                }
                let total_ok = all_outcomes.iter().filter(|o| o.ok).count();
                let total_failed = all_outcomes.len() - total_ok;
                if opts.format == TestFormat::Text {
                    println!("{} ok, {} failed", total_ok, total_failed);
                } else {
                    print!(
                        "{}",
                        render_test_outcomes(
                            &all_outcomes,
                            opts.format,
                            suite_t0.elapsed().as_millis() as u64
                        )
                    );
                }
                if total_failed == 0 {
                    return Ok(EXIT_OK);
                }
                return Ok(EXIT_USER_ERROR);
            }
        }
        return Err(Diagnostic::new(
            Phase::Parser,
            "no examples/ directory here; run spid3r test from the project root",
        ));
    }
    let bin = std::env::current_exe().map_err(|e| {
        Diagnostic::new(
            Phase::Usage,
            format!("cannot locate the spid3r binary: {}", e),
        )
    })?;
    let mut files: Vec<PathBuf> = std::fs::read_dir(&root)
        .map_err(|e| usage(&format!("cannot read examples/: {}", e)))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_source_path(p))
        .collect();
    files.sort();
    files.retain(|p| test_selected(&opts, p));
    if opts.list {
        for f in &files {
            println!("{}", f.display());
        }
        return Ok(EXIT_OK);
    }
    let outcomes = run_tests_parallel(&files, opts.jobs, |f| {
        let t0 = std::time::Instant::now();
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        let path = f.to_string_lossy().to_string();
        let is_program = has_main_fn(&path);
        let result: Result<(), String> = if is_program {
            let arg = f.to_string_lossy().to_string();
            let tree = run_capture(&bin, &["run", "--engine", "tree", &arg]);
            let vm = run_capture(&bin, &["run", "--engine", "vm", &arg]);
            let tc = std::env::temp_dir().join(format!(
                "spid3r_test_{}_{}.matrixc",
                std::process::id(),
                name.replace('.', "_")
            ));
            let tc_str = tc.to_string_lossy().to_string();
            let compiled = run_capture(&bin, &["compile", &arg, "-o", &tc_str]);
            let exec_out = match &compiled {
                Ok(_) => run_capture(&bin, &["exec", &tc_str]),
                Err(e) => Err(e.clone()),
            };
            let _ = std::fs::remove_file(&tc);
            match (tree, vm, exec_out) {
                (Ok(t), Ok(v), Ok(x)) if t == v && v == x => Ok(()),
                (Ok(t), Ok(v), Ok(x)) => Err(format!(
                    "outputs differ:\n--- tree ---\n{}\n--- vm ---\n{}\n--- exec ---\n{}",
                    t, v, x
                )),
                other => Err(format!(
                    "an engine failed: tree_ok={}, vm_ok={}, exec_ok={}",
                    other.0.is_ok(),
                    other.1.is_ok(),
                    other.2.is_ok()
                )),
            }
        } else {
            run_capture(&bin, &["check", &path]).map(|_| ())
        };
        TestOutcome {
            name,
            ok: result.is_ok(),
            is_program,
            mode_label: if is_program {
                "(tree==vm==exec)"
            } else {
                "(library: checked)"
            },
            error: result.err(),
            duration_ms: t0.elapsed().as_millis() as u64,
        }
    });
    let failed = outcomes.iter().filter(|o| !o.ok).count();
    print!(
        "{}",
        render_test_outcomes(
            &outcomes,
            opts.format,
            suite_t0.elapsed().as_millis() as u64
        )
    );
    if failed == 0 {
        Ok(EXIT_OK)
    } else {
        Ok(EXIT_USER_ERROR)
    }
}

/// Render a tree-vs-vm output divergence for `spid3r test`.
fn differ_report(tree: &str, vm: &str) -> String {
    format!(
        "outputs differ:\n--- tree ---\n{}\n--- vm ---\n{}",
        tree, vm
    )
}

fn project_test_in(dir: &Path, opts: &TestOpts) -> Result<Vec<TestOutcome>, Diagnostic> {
    let tests = dir.join("tests");
    if !tests.is_dir() {
        if opts.format == TestFormat::Text && !opts.list {
            println!("no tests/ directory in this project — nothing to run");
        }
        return Ok(Vec::new());
    }
    let bin = std::env::current_exe().map_err(|e| {
        Diagnostic::new(
            Phase::Usage,
            format!("cannot locate the spid3r binary: {}", e),
        )
    })?;
    let mut files: Vec<PathBuf> = std::fs::read_dir(&tests)
        .map_err(|e| usage(&format!("cannot read tests/: {}", e)))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_source_path(p))
        .collect();
    files.sort();
    files.retain(|p| test_selected(opts, p));
    if opts.list {
        for f in &files {
            println!("{}", f.display());
        }
        return Ok(Vec::new());
    }
    let outcomes = run_tests_parallel(&files, opts.jobs, |f| {
        let t0 = std::time::Instant::now();
        let abs = f.canonicalize().unwrap_or_else(|_| f.clone());
        let path = abs.to_string_lossy().to_string();
        let name = format!("tests/{}", f.file_name().unwrap().to_string_lossy());
        let is_program = has_main_fn(&path);
        let result: Result<(), String> = if is_program {
            let tree = run_capture_in(&bin, &["run", "--engine", "tree", &path], Some(dir));
            let vm = run_capture_in(&bin, &["run", "--engine", "vm", &path], Some(dir));
            match (tree, vm) {
                (Ok(t), Ok(v)) if t == v => Ok(()),
                (Ok(t), Ok(v)) => Err(differ_report(&t, &v)),
                (Err(tree), Err(vm)) => Err(format!(
                    "both engines failed:\n--- tree ---\n{}\n--- vm ---\n{}",
                    tree, vm
                )),
                other => Err(format!(
                    "an engine failed: tree_ok={}, vm_ok={}",
                    other.0.is_ok(),
                    other.1.is_ok()
                )),
            }
        } else {
            run_capture_in(&bin, &["check", &path], Some(dir)).map(|_| ())
        };
        TestOutcome {
            name,
            ok: result.is_ok(),
            is_program,
            mode_label: if is_program {
                "(tree==vm)"
            } else {
                "(library: checked)"
            },
            error: result.err(),
            duration_ms: t0.elapsed().as_millis() as u64,
        }
    });
    Ok(outcomes)
}

/// True when the file's AST defines `fn main`, i.e. it is a runnable program
/// rather than a library module. Uses the parsed AST (not a string search) so a
/// literal `fn main` embedded in a comment or string cannot misclassify it.
fn has_main_fn(path: &str) -> bool {
    match read_source(path) {
        Ok((src, file)) => match parser::parse_file(&src, file) {
            Ok(program) => program
                .stmts
                .iter()
                .any(|s| matches!(s, Stmt::Fn(f) if f.name.as_deref() == Some("main"))),
            Err(_) => false,
        },
        Err(_) => false,
    }
}

// ------------------------------------------------------------------- debug

/// `spid3r debug <file.matrix> [--break LINE[,LINE...]] [--commands FILE]`
///
/// A line-based debugger over the bytecode VM: set breakpoints, step
/// instruction by instruction or line by line, inspect the call stack and the
/// current frame's slots, and list source around the pause point. With
/// `--commands FILE` (or piped stdin) the session is fully scriptable, which is
/// how the debugger is tested; when the command source is exhausted the
/// program runs to completion.
///
/// Exit codes: the program's own exit code, or 3 when the user quits the
/// debugger with `quit`.
fn cmd_debug(args: &[String]) -> Result<i32, Diagnostic> {
    if args.iter().any(|a| a == "--dap") {
        return crate::vm::dap::run_dap_stdio();
    }
    let mut file: Option<String> = None;
    let mut breakpoints: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut commands: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--break" | "-b" => {
                i += 1;
                let spec = args
                    .get(i)
                    .ok_or_else(|| usage("--break needs a line number"))?;
                for part in spec.split(',') {
                    let l = part.trim().parse::<u32>().map_err(|_| {
                        usage(&format!("--break expects line numbers, got '{}'", part))
                    })?;
                    breakpoints.insert(l);
                }
            }
            "--commands" | "-c" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| usage("--commands needs a file"))?;
                let text = std::fs::read_to_string(path)
                    .map_err(|e| usage(&format!("cannot read commands '{}': {}", path, e)))?;
                // Strip a UTF-8 BOM so the first scripted command is not seen
                // as "\u{feff}bt" (the .matrix lexer strips it the same way).
                let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
                commands = text
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .collect();
            }
            a if a.starts_with("--") => return Err(usage(&format!("unknown option '{}'", a))),
            a => {
                if file.is_some() {
                    return Err(usage("debug takes exactly one file"));
                }
                file = Some(a.to_string());
            }
        }
        i += 1;
    }
    if commands.is_empty() && !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        use std::io::Read;
        let mut text = String::new();
        if std::io::stdin().read_to_string(&mut text).is_ok() {
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            commands = text
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect();
        }
    }
    let file = file.ok_or_else(|| usage("debug needs a .matrix file"))?;
    let (src, file_name) = read_source(&file)?;
    let source: Vec<String> = src.lines().map(|l| l.to_string()).collect();
    let program = parser::parse_file(&src, file_name.clone())?;
    semantic::check_file(&program, true, &file)?;

    let cfg = crate::config::snapshot();
    let run_limits = crate::budget::run_limits(&cfg);
    let dirs = modules::default_module_dirs();
    let mut vm = Vm::new(file_name.clone(), dirs);
    vm.set_budget(crate::budget::configured_max_steps(&cfg).map(crate::budget::Budget::new));
    if let Some(n) = crate::budget::configured_max_call_depth(&cfg) {
        vm.set_max_call_depth(n);
    }
    vm.set_wall_clock(run_limits.0.clone());
    vm.set_mem_limit(run_limits.1.clone());
    let state = crate::vm::DebugState::new(source, breakpoints, commands);
    let interactive = state.interactive;
    vm.enable_debug(state);
    if interactive {
        println!(
            "spid3r debug — {} (VM engine). Type 'help' for commands, 'quit' to exit.",
            file
        );
    }
    match vm.debug_bootstrap() {
        Ok(true) => {}
        Ok(false) => return Ok(0),
        Err(_) if vm.debug_quit() => {
            println!("debugger: quit after {} breakpoint hit(s)", vm.debug_hits());
            return Ok(3);
        }
        Err(diag) => return Err(diag),
    }
    let result = vm.run_program(&program);
    if vm.debug_quit() {
        println!("debugger: quit after {} breakpoint hit(s)", vm.debug_hits());
        return Ok(3);
    }
    result
}

/// `spid3r fmt [--check] [files...]`
///
/// `spid3r pack [-o out.tar]` — archive the project (spider.toml + src/) into
/// a deterministic uncompressed tar for distribution.
/// The project root: the working directory, which must hold a `spider.toml`.
fn project_root() -> Result<PathBuf, Diagnostic> {
    let root = std::env::current_dir().map_err(|e| usage(&format!("cannot read cwd: {}", e)))?;
    if !root.join("spider.toml").is_file() {
        return Err(usage(
            "no spider.toml in this directory — run `spidr init` first",
        ));
    }
    Ok(root)
}

/// `spidr verify`: re-hash every vendored dependency against `spider.lock`.
///
/// Exit 1 on any drift, with the offending package named — this is the command
/// a CI job runs after `install` to prove the tree it compiled is the tree the
/// lock file describes.
fn cmd_verify(args: &[String]) -> Result<i32, Diagnostic> {
    if let Some(a) = args.first() {
        return Err(usage(&format!("unknown argument '{}'", a)));
    }
    let root = project_root()?;
    let report = crate::pkg::ops::verify(&root).map_err(|e| usage(&e))?;
    if report.ok() {
        println!(
            "ok: {} vendored package(s) match spider.lock",
            report.checked
        );
        return Ok(EXIT_OK);
    }
    for issue in &report.issues {
        eprintln!("error[verify]: {}: {}", issue.name, issue.detail);
    }
    eprintln!(
        "{} problem(s) across {} checked package(s)",
        report.issues.len(),
        report.checked
    );
    Ok(EXIT_USER_ERROR)
}

fn norm_hex64(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(t.to_ascii_lowercase())
}

fn parse_sha256_sidecar(path: &Path, expected_name: &str) -> Result<String, i32> {
    let text = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => {
            eprintln!(
                "error[corrupt]: cannot read runtime checksum file '{}'",
                path.display()
            );
            return Err(EXIT_BYTECODE);
        }
    };
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut parts = line.split_whitespace();
    let Some(hex) = parts.next().and_then(norm_hex64) else {
        eprintln!(
            "error[corrupt]: invalid SHA-256 digest in '{}'",
            path.display()
        );
        return Err(EXIT_BYTECODE);
    };
    if let Some(fname) = parts.next() {
        let fname = fname.trim_start_matches('*');
        let base = Path::new(fname)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(fname);
        if !base.is_empty() && base != expected_name {
            eprintln!(
                "error[corrupt]: checksum file '{}' names '{}' instead of '{}'",
                path.display(),
                base,
                expected_name
            );
            return Err(EXIT_BYTECODE);
        }
    }
    Ok(hex)
}

struct RuntimeManifestInfo {
    staticlib_name: String,
    sha256: String,
    version: String,
    git_commit: String,
    llvm_version: String,
    target: String,
    sec_b_alg: Option<String>,
    sec_b_pubkey: Option<String>,
    sec_b_payload: Option<String>,
    sec_b_sig: Option<String>,
}

fn load_runtime_manifest(path: &Path) -> Result<RuntimeManifestInfo, i32> {
    let text = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => {
            eprintln!(
                "error[corrupt]: cannot read runtime manifest '{}'",
                path.display()
            );
            return Err(EXIT_BYTECODE);
        }
    };
    let val = match crate::stdlib::json_parse_str(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!(
                "error[corrupt]: invalid JSON in runtime manifest '{}': {}",
                path.display(),
                e
            );
            return Err(EXIT_BYTECODE);
        }
    };
    let crate::value::Value::Map(m) = val else {
        eprintln!(
            "error[corrupt]: runtime manifest '{}' must be a JSON object",
            path.display()
        );
        return Err(EXIT_BYTECODE);
    };
    let get_str = |map: &crate::value::collections::MapData, key: &str| -> Option<String> {
        let idx = map.find(&crate::value::MapKey::Str(key.into()))?;
        match map.get_value_at(idx) {
            Some(crate::value::Value::Str(s)) => Some(s.to_string()),
            _ => None,
        }
    };
    let guard = m.lock().unwrap();
    let staticlib_name = get_str(&guard, "staticlib_name").unwrap_or_default();
    // Release manifests emit `staticlib_sha256` (matching selfhost/link.matrix);
    // keep `sha256` as a legacy fallback for older hand-authored manifests.
    let sha_raw = get_str(&guard, "staticlib_sha256")
        .or_else(|| get_str(&guard, "sha256"))
        .unwrap_or_default();
    let version = get_str(&guard, "version").unwrap_or_default();
    let (git_commit, llvm_version, target) = match guard
        .find(&crate::value::MapKey::Str("provenance".into()))
        .and_then(|i| guard.get_value_at(i))
    {
        Some(crate::value::Value::Map(pm)) => {
            let pg = pm.lock().unwrap();
            (
                get_str(&pg, "git_commit").unwrap_or_default(),
                get_str(&pg, "llvm_version").unwrap_or_default(),
                get_str(&pg, "target").unwrap_or_default(),
            )
        }
        _ => (String::new(), String::new(), String::new()),
    };
    let (sec_b_alg, sec_b_pubkey, sec_b_payload, sec_b_sig) = match guard
        .find(&crate::value::MapKey::Str("sec_b".into()))
        .and_then(|i| guard.get_value_at(i))
    {
        Some(crate::value::Value::Map(sm)) => {
            let sg = sm.lock().unwrap();
            (
                get_str(&sg, "alg"),
                get_str(&sg, "pubkey_hex"),
                get_str(&sg, "payload"),
                get_str(&sg, "sig_hex"),
            )
        }
        _ => (None, None, None, None),
    };
    let Some(sha256) = norm_hex64(&sha_raw) else {
        eprintln!(
            "error[corrupt]: runtime manifest '{}' has invalid sha256",
            path.display()
        );
        return Err(EXIT_BYTECODE);
    };
    if staticlib_name.is_empty() {
        eprintln!(
            "error[corrupt]: runtime manifest '{}' is missing staticlib_name",
            path.display()
        );
        return Err(EXIT_BYTECODE);
    }
    Ok(RuntimeManifestInfo {
        staticlib_name,
        sha256,
        version,
        git_commit,
        llvm_version,
        target,
        sec_b_alg,
        sec_b_pubkey,
        sec_b_payload,
        sec_b_sig,
    })
}

fn trusted_runtime_pubkeys() -> Vec<String> {
    if let Ok(raw) = std::env::var("SPID3R_RUNTIME_TRUST_PK") {
        let mut out = Vec::new();
        for tok in raw.split(',') {
            if let Some(norm) = norm_hex64(tok.trim()) {
                out.push(norm);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    vec![crate::YAMOS_RUNTIME_TRUST_PK_HEX.to_string()]
}

fn verify_sec_b_manifest_info(m: &RuntimeManifestInfo, require_pin: bool) -> Result<(), String> {
    let has_sec_b = m.sec_b_alg.is_some()
        || m.sec_b_pubkey.is_some()
        || m.sec_b_payload.is_some()
        || m.sec_b_sig.is_some();
    if !has_sec_b {
        if require_pin {
            return Err("runtime manifest missing required SEC-B Ed25519 signature block".into());
        }
        return Ok(());
    }
    if m.sec_b_alg.as_deref() != Some("ed25519") {
        return Err(format!(
            "unsupported SEC-B signature algorithm '{:?}' (expected 'ed25519')",
            m.sec_b_alg
        ));
    }
    let pk_hex = m
        .sec_b_pubkey
        .as_deref()
        .and_then(norm_hex64)
        .ok_or_else(|| "runtime manifest SEC-B block has invalid pubkey_hex".to_string())?;
    let trusted = trusted_runtime_pubkeys();
    if !trusted.iter().any(|t| t == &pk_hex) {
        return Err(format!(
            "runtime manifest signed by untrusted Ed25519 key {}",
            pk_hex
        ));
    }
    let payload = m
        .sec_b_payload
        .as_deref()
        .ok_or_else(|| "runtime manifest SEC-B block is missing payload".to_string())?;
    let expected_payload = format!("SPID3R-SEC-B-V1:{}:{}", m.staticlib_name, m.sha256);
    if payload != expected_payload {
        return Err(format!(
            "runtime manifest SEC-B payload mismatch (expected '{}', got '{}')",
            expected_payload, payload
        ));
    }
    let sig_raw = m
        .sec_b_sig
        .as_deref()
        .ok_or_else(|| "runtime manifest SEC-B block is missing sig_hex".to_string())?;
    let sig_bytes = crate::pkg::sha256::hex_decode(sig_raw.trim())
        .filter(|b| b.len() == 64)
        .ok_or_else(|| "runtime manifest SEC-B sig_hex must be 128 hex chars".to_string())?;
    let pk_bytes = crate::pkg::sha256::hex_decode(&pk_hex)
        .filter(|b| b.len() == 32)
        .ok_or_else(|| "runtime manifest SEC-B pubkey decode failed".to_string())?;
    let mut pk_arr = [0u8; 32];
    pk_arr.copy_from_slice(&pk_bytes);
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&sig_bytes);
    if !crate::verify_ed25519_with_os_hook(&pk_arr, payload.as_bytes(), &sig_arr) {
        return Err("runtime manifest SEC-B Ed25519 signature verification failed".to_string());
    }
    Ok(())
}

fn find_default_runtime_staticlib() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SPID3R_RUNTIME_LIB") {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }
    let names: &[&str] = if cfg!(windows) {
        &["spid3r_lang.lib", "libspid3r_lang.a"]
    } else {
        &["libspid3r_lang.a", "spid3r_lang.lib"]
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for n in names {
                let cand = dir.join(n);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    for rel in ["target/release", "target/debug"] {
        for n in names {
            let cand = Path::new(rel).join(n);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// `spid3r verify-runtime [<dir_or_manifest_or_staticlib>]`: verify the AOT
/// runtime staticlib against its SHA-256 manifest/sidecar/env pin.
fn cmd_verify_runtime(args: &[String]) -> Result<i32, Diagnostic> {
    if args.len() > 1 {
        eprintln!("usage: spid3r verify-runtime [<dir_or_manifest_or_staticlib>]");
        return Ok(EXIT_USAGE);
    }
    let mut explicit_manifest: Option<PathBuf> = None;
    let mut explicit_lib: Option<PathBuf> = None;
    if let Some(target) = args.first() {
        let p = Path::new(target);
        if p.is_dir() {
            explicit_manifest = Some(p.join("runtime-manifest.json"));
        } else if target.ends_with(".json") {
            explicit_manifest = Some(p.to_path_buf());
        } else if p.is_file() {
            explicit_lib = Some(p.to_path_buf());
        } else {
            eprintln!(
                "error[usage]: runtime artifact path not found: '{}'",
                target
            );
            return Ok(EXIT_USAGE);
        }
    } else if let Ok(env_m) = std::env::var("SPID3R_RUNTIME_MANIFEST") {
        let trimmed = env_m.trim();
        if !trimmed.is_empty() {
            explicit_manifest = Some(PathBuf::from(trimmed));
        }
    }

    let mut manifest_info: Option<RuntimeManifestInfo> = None;
    let mut expected_hex: Option<String> = None;
    let sl_path: PathBuf;

    if let Some(mpath) = explicit_manifest {
        if !mpath.is_file() {
            eprintln!(
                "error[usage]: runtime manifest '{}' was not found",
                mpath.display()
            );
            return Ok(EXIT_USAGE);
        }
        let info = match load_runtime_manifest(&mpath) {
            Ok(i) => i,
            Err(code) => return Ok(code),
        };
        let lib_path = if let Some(el) = explicit_lib {
            el
        } else if let Ok(env_lib) = std::env::var("SPID3R_RUNTIME_LIB") {
            let t = env_lib.trim();
            if !t.is_empty() {
                PathBuf::from(t)
            } else {
                mpath
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .join(&info.staticlib_name)
            }
        } else {
            mpath
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join(&info.staticlib_name)
        };
        if !lib_path.is_file() {
            eprintln!(
                "error[usage]: pinned runtime staticlib '{}' was not found",
                lib_path.display()
            );
            return Ok(EXIT_USAGE);
        }
        let lib_base = lib_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if lib_base != info.staticlib_name {
            eprintln!(
                "error[corrupt]: runtime staticlib filename '{}' does not match manifest '{}'",
                lib_base, info.staticlib_name
            );
            return Ok(EXIT_BYTECODE);
        }
        expected_hex = Some(info.sha256.clone());
        manifest_info = Some(info);
        sl_path = lib_path;
    } else {
        let Some(found) = explicit_lib.or_else(find_default_runtime_staticlib) else {
            eprintln!("error[build]: the runtime staticlib (spid3r_lang.lib) was not found");
            return Ok(EXIT_USER_ERROR);
        };
        if !found.is_file() {
            eprintln!("error[build]: the runtime staticlib (spid3r_lang.lib) was not found");
            return Ok(EXIT_USER_ERROR);
        }
        let sbase = found.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let sdir = found
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let sidecar_m = PathBuf::from(format!("{}.manifest.json", found.display()));
        let dir_m = sdir.join("runtime-manifest.json");
        if sidecar_m.is_file() {
            let info = match load_runtime_manifest(&sidecar_m) {
                Ok(i) => i,
                Err(code) => return Ok(code),
            };
            if info.staticlib_name != sbase {
                eprintln!(
                    "error[corrupt]: sidecar manifest '{}' names '{}' instead of '{}'",
                    sidecar_m.display(),
                    info.staticlib_name,
                    sbase
                );
                return Ok(EXIT_BYTECODE);
            }
            expected_hex = Some(info.sha256.clone());
            manifest_info = Some(info);
        } else if dir_m.is_file() {
            let info = match load_runtime_manifest(&dir_m) {
                Ok(i) => i,
                Err(code) => return Ok(code),
            };
            if info.staticlib_name == sbase {
                expected_hex = Some(info.sha256.clone());
                manifest_info = Some(info);
            }
        }
        sl_path = found;
    }

    let sl_base = sl_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let sha_sidecar = PathBuf::from(format!("{}.sha256", sl_path.display()));
    if sha_sidecar.is_file() {
        let sidecar_hex = match parse_sha256_sidecar(&sha_sidecar, sl_base) {
            Ok(h) => h,
            Err(code) => return Ok(code),
        };
        if let Some(ref exp) = expected_hex {
            if exp != &sidecar_hex {
                eprintln!(
                    "error[corrupt]: runtime checksum pin conflict between manifest and '{}'",
                    sha_sidecar.display()
                );
                return Ok(EXIT_BYTECODE);
            }
        }
        expected_hex = Some(sidecar_hex);
    }

    if let Ok(env_sha) = std::env::var("SPID3R_RUNTIME_SHA256") {
        let es = env_sha.trim();
        if !es.is_empty() {
            let Some(norm_env) = norm_hex64(es) else {
                eprintln!("error[corrupt]: invalid SPID3R_RUNTIME_SHA256 (expected 64 hex chars)");
                return Ok(EXIT_BYTECODE);
            };
            if let Some(ref exp) = expected_hex {
                if exp != &norm_env {
                    eprintln!(
                        "error[corrupt]: runtime checksum pin conflict with SPID3R_RUNTIME_SHA256"
                    );
                    return Ok(EXIT_BYTECODE);
                }
            }
            expected_hex = Some(norm_env);
        }
    }

    let Some(expected) = expected_hex else {
        eprintln!(
            "error[corrupt]: runtime staticlib '{}' has no SHA-256 pin to verify",
            sl_path.display()
        );
        return Ok(EXIT_BYTECODE);
    };

    let bytes = match std::fs::read(&sl_path) {
        Ok(b) => b,
        Err(_) => {
            eprintln!(
                "error[corrupt]: cannot read runtime staticlib '{}' for integrity check",
                sl_path.display()
            );
            return Ok(EXIT_BYTECODE);
        }
    };
    let actual = crate::pkg::sha256_hex(&bytes);
    if actual != expected {
        eprintln!(
            "error[corrupt]: runtime staticlib integrity check failed for '{}': expected {}, got {}",
            sl_path.display(),
            expected,
            actual
        );
        return Ok(EXIT_BYTECODE);
    }

    if let Some(ref m) = manifest_info {
        let require_sec_b = m.target == "x86_64-unknown-yamos"
            || std::env::var("SPID3R_RUNTIME_REQUIRE_PIN")
                .map(|v| !matches!(v.trim(), "" | "0" | "false" | "FALSE"))
                .unwrap_or(false);
        if let Err(msg) = verify_sec_b_manifest_info(m, require_sec_b) {
            eprintln!("error[corrupt]: {}", msg);
            return Ok(EXIT_BYTECODE);
        }
        println!(
            "verified runtime staticlib: {} (sha256={}, version={}, commit={}, llvm={})",
            sl_path.display(),
            actual,
            m.version,
            m.git_commit,
            m.llvm_version
        );
    } else {
        println!(
            "verified runtime staticlib: {} (sha256={})",
            sl_path.display(),
            actual
        );
    }
    Ok(EXIT_OK)
}

/// `spidr tree`: the declared dependency tree.
fn cmd_tree(args: &[String]) -> Result<i32, Diagnostic> {
    if let Some(a) = args.first() {
        return Err(usage(&format!("unknown argument '{}'", a)));
    }
    let root = project_root()?;
    print!(
        "{}",
        crate::pkg::ops::dep_tree(&root).map_err(|e| usage(&e))?
    );
    Ok(EXIT_OK)
}

/// Parse a pip/npm/cargo style dependency spec:
/// `name`, `name==1.2.3`, `name>=1.2.0`, `name^1.2.0`, or `name@1.2.3`.
fn parse_pkg_spec(raw: &str) -> Result<(String, Option<String>), String> {
    let mut split: Option<(usize, &str)> = None;
    for op in ["==", ">=", "@", "^"] {
        if let Some(idx) = raw.find(op) {
            if split.is_none_or(|(best_idx, _)| idx < best_idx) {
                split = Some((idx, op));
            }
        }
    }
    let (name, constraint) = match split {
        Some((idx, op)) => {
            let name = raw[..idx].trim();
            let rhs = raw[idx + op.len()..].trim();
            if rhs.is_empty() {
                return Err(format!("package spec '{}' is missing a version", raw));
            }
            let c = match op {
                "==" => format!("={}", rhs),
                ">=" => format!(">={}", rhs),
                "^" => format!("^{}", rhs),
                "@" => {
                    if rhs.starts_with('^') || rhs.starts_with(">=") || rhs.starts_with('=') {
                        rhs.to_string()
                    } else {
                        format!("={}", rhs)
                    }
                }
                _ => unreachable!(),
            };
            (name, Some(c))
        }
        None => (raw.trim(), None),
    };
    crate::pkg::valid_pkg_name(name)?;
    if let Some(ref c) = constraint {
        crate::pkg::Constraint::parse(c).map_err(|e| format!("package '{}': {}", name, e))?;
    }
    Ok((name.to_string(), constraint))
}

struct PkgFlagArgs {
    specs: Vec<String>,
    path: Option<String>,
    git: Option<String>,
    rev: Option<String>,
    version: Option<String>,
    update: bool,
    frozen: bool,
    offline: bool,
    include_dev: bool,
    extras: Vec<String>,
}

fn parse_pkg_flag_args(args: &[String], cmd_name: &str) -> Result<PkgFlagArgs, Diagnostic> {
    let mut out = PkgFlagArgs {
        specs: Vec::new(),
        path: None,
        git: None,
        rev: None,
        version: None,
        update: false,
        frozen: false,
        offline: false,
        include_dev: false,
        extras: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let need = |i: usize| -> Result<String, Diagnostic> {
            args.get(i + 1)
                .cloned()
                .ok_or_else(|| usage(&format!("{} needs a value", args[i])))
        };
        match args[i].as_str() {
            "--path" => {
                out.path = Some(need(i)?);
                i += 1;
            }
            "--git" => {
                out.git = Some(need(i)?);
                i += 1;
            }
            "--rev" => {
                out.rev = Some(need(i)?);
                i += 1;
            }
            "--version" => {
                out.version = Some(need(i)?);
                i += 1;
            }
            "--update" | "-u" if cmd_name == "install" => out.update = true,
            "--frozen" | "--locked" if cmd_name == "install" => out.frozen = true,
            "--offline" if cmd_name == "install" => out.offline = true,
            "--dev" if cmd_name == "install" => out.include_dev = true,
            "--extra" if cmd_name == "install" => {
                let extra = need(i)?;
                out.extras.push(extra);
                i += 1;
            }
            a if a.starts_with('-') => {
                return Err(usage(&format!("{}: unknown argument '{}'", cmd_name, a)))
            }
            a => out.specs.push(a.to_string()),
        }
        i += 1;
    }
    Ok(out)
}

fn add_and_install_specs(
    root: &Path,
    parsed: &PkgFlagArgs,
    always_install: bool,
) -> Result<i32, Diagnostic> {
    if parsed.path.is_some() && parsed.git.is_some() {
        return Err(usage("--path and --git are mutually exclusive"));
    }
    if (parsed.path.is_some() || parsed.git.is_some() || parsed.version.is_some())
        && parsed.specs.len() > 1
    {
        return Err(usage(
            "--path, --git, and --version only apply to a single package (use name==ver for multiple)",
        ));
    }

    let manifest_path = root.join("spider.toml");
    let before = std::fs::read(&manifest_path)
        .map_err(|e| usage(&format!("cannot read spider.toml: {}", e)))?;

    let mut added_names: Vec<String> = Vec::new();
    let mut updated_names: Vec<String> = Vec::new();
    let mut skipped_names: Vec<String> = Vec::new();

    for raw in &parsed.specs {
        let (name, inline_ver) = parse_pkg_spec(raw).map_err(|e| usage(&e))?;
        if inline_ver.is_some() && parsed.version.is_some() {
            let _ = std::fs::write(&manifest_path, &before);
            return Err(usage(
                "specify a version either inline (pkg==V) or with --version V, not both",
            ));
        }
        let already_declared = crate::pkg::Manifest::load(root)
            .ok()
            .flatten()
            .is_some_and(|m| m.deps.iter().any(|d| d.name == name));
        let explicit_ver = parsed.version.clone().or(inline_ver);
        let explicit_spec = explicit_ver.is_some() || parsed.path.is_some() || parsed.git.is_some();
        let value = match (&parsed.path, &parsed.git, &explicit_ver) {
            (Some(p), None, _) => {
                format!("{{ path = \"{}\" }}", crate::pkg::toml_escape_string(p))
            }
            (None, Some(url), _) => match &parsed.rev {
                Some(r) => format!(
                    "{{ git = \"{}\", rev = \"{}\" }}",
                    crate::pkg::toml_escape_string(url),
                    crate::pkg::toml_escape_string(r)
                ),
                None => format!("{{ git = \"{}\" }}", crate::pkg::toml_escape_string(url)),
            },
            (None, None, Some(v)) => {
                format!("{{ version = \"{}\" }}", crate::pkg::toml_escape_string(v))
            }
            (None, None, None) => {
                let latest = match crate::pkg::latest_registry_version_opts(
                    root,
                    &name,
                    None,
                    parsed.offline,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = std::fs::write(&manifest_path, &before);
                        return Err(usage(&format!(
                            "cannot add '{}': {}\n(the manifest was left unchanged)",
                            name, e
                        )));
                    }
                };
                format!("{{ version = \"^{}\" }}", latest)
            }
            (Some(_), Some(_), _) => {
                let _ = std::fs::write(&manifest_path, &before);
                return Err(usage("--path and --git are mutually exclusive"));
            }
        };
        let constraint = match (&parsed.path, &parsed.git) {
            (Some(_), _) | (_, Some(_)) => explicit_ver.as_deref(),
            _ => None,
        };
        let changed = match crate::pkg::ops::upsert_dependency(
            root,
            &name,
            &value,
            constraint,
            explicit_spec,
        ) {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::write(&manifest_path, &before);
                return Err(usage(&e));
            }
        };
        if changed {
            if already_declared {
                updated_names.push(name);
            } else {
                added_names.push(name);
            }
        } else {
            skipped_names.push(name);
        }
    }

    if added_names.is_empty() && updated_names.is_empty() && !always_install {
        for name in &skipped_names {
            println!("{} is already declared in spider.toml", name);
        }
        return Ok(EXIT_OK);
    }

    match crate::pkg::install_opts(
        root,
        &crate::pkg::InstallOptions {
            update: parsed.update || !updated_names.is_empty(),
            frozen: parsed.frozen,
            offline: parsed.offline,
            include_dev: parsed.include_dev,
            extras: parsed.extras.clone(),
        },
    ) {
        Ok(report) => {
            for name in &added_names {
                println!("added {}", name);
            }
            for name in &updated_names {
                println!("updated {}", name);
            }
            if !always_install {
                println!(
                    "vendored {} package(s), {} unchanged",
                    report.vendored, report.unchanged
                );
            } else {
                println!(
                    "installed {} dependency(ies), {} file(s) vendored{}",
                    report.deps.len(),
                    report.vendored,
                    if report.unchanged > 0 {
                        ", spider.lock unchanged"
                    } else {
                        ""
                    }
                );
                for d in &report.deps {
                    println!("  {}", d);
                }
            }
            Ok(EXIT_OK)
        }
        Err(e) => {
            // Roll back to the exact previous document: a dependency that does
            // not resolve must not stay in the manifest, and a partial edit
            // (an empty `[dependencies]` header) is still a change.
            let _ = std::fs::write(&manifest_path, &before);
            Err(usage(&format!(
                "cannot add '{}': {}\n(the manifest was left unchanged)",
                parsed.specs.join(", "),
                e
            )))
        }
    }
}

/// `spkg add <name>[==V|@V] [--path P | --git URL [--rev R] | --version V]`.
///
/// The manifest is edited first, then `install` runs. If install fails the
/// manifest edit is rolled back, so a typo cannot leave the project in a state
/// that does not resolve.
fn cmd_add(args: &[String]) -> Result<i32, Diagnostic> {
    let parsed = parse_pkg_flag_args(args, "add")?;
    if parsed.specs.is_empty() {
        return Err(usage("add needs a package name"));
    }
    if parsed.specs.len() > 1 {
        return Err(usage("add takes exactly one package name"));
    }
    let root = project_root()?;
    add_and_install_specs(&root, &parsed, false)
}

/// `spkg remove <name>...` / `spkg uninstall <name>...`: drop declarations and
/// their vendored copies.
fn cmd_remove(args: &[String]) -> Result<i32, Diagnostic> {
    let mut names: Vec<String> = Vec::new();
    for a in args {
        if a.starts_with('-') {
            return Err(usage(&format!("unknown argument '{}'", a)));
        }
        crate::pkg::valid_pkg_name(a).map_err(|e| usage(&e))?;
        names.push(a.clone());
    }
    if names.is_empty() {
        return Err(usage("remove needs at least one package name"));
    }
    let root = project_root()?;
    let mut removed_any = false;
    let mut missing_any = false;
    for name in &names {
        let removed = crate::pkg::ops::remove_dependency(&root, name).map_err(|e| usage(&e))?;
        if !removed {
            eprintln!("warning: '{}' is not declared in spider.toml", name);
            missing_any = true;
            continue;
        }
        removed_any = true;
        // Prune the vendored copy so `verify` does not report it as unlocked.
        let dir = root.join("vendor").join(name);
        if dir.is_dir() {
            std::fs::remove_dir_all(&dir)
                .map_err(|e| usage(&format!("cannot remove {}: {}", dir.display(), e)))?;
        }
        println!("removed {}", name);
    }
    if !removed_any && missing_any {
        return Ok(EXIT_USER_ERROR);
    }
    // Rewrite `spider.lock` without the removed package(s), preferring offline
    // resolution so removals succeed without network access.
    if removed_any {
        let offline_res = crate::pkg::install_opts(
            &root,
            &crate::pkg::InstallOptions {
                offline: true,
                ..Default::default()
            },
        );
        if let Err(_off_err) = offline_res {
            if let Err(e) = crate::pkg::install(&root) {
                let lock_path = root.join("spider.lock");
                if lock_path.is_file() {
                    if let Ok(mut entries) = crate::pkg::lockfile::read_lock(&root) {
                        entries.retain(|en| !names.iter().any(|n| n == &en.name));
                        let manifest_meta = crate::pkg::Manifest::load(&root).ok().flatten();
                        let header = match manifest_meta {
                            Some(m) => format!(
                                "# generated by spid3r install; do not edit\n# package {} {}",
                                m.name(),
                                m.version()
                            ),
                            None => "# generated by spid3r install; do not edit".to_string(),
                        };
                        let text = crate::pkg::lockfile::write_lock_string(&header, &entries);
                        std::fs::write(&lock_path, text).map_err(|werr| {
                            usage(&format!(
                                "could not rewrite spider.lock after removal: {} (and {})",
                                e, werr
                            ))
                        })?;
                        return Ok(EXIT_OK);
                    }
                }
                return Err(usage(&format!("could not rewrite spider.lock: {}", e)));
            }
        }
    }
    Ok(EXIT_OK)
}

/// `spkg search [query] [--category CAT] [--local]`.
fn cmd_search(args: &[String]) -> Result<i32, Diagnostic> {
    let mut local = false;
    let mut category: Option<String> = None;
    let mut query: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--local" => local = true,
            "--category" | "-c" => {
                let val = args
                    .get(i + 1)
                    .cloned()
                    .ok_or_else(|| usage("--category needs a value"))?;
                category = Some(val);
                i += 1;
            }
            s if s.starts_with('-') => {
                return Err(usage(&format!("search: unknown option '{}'", s)))
            }
            s => {
                if query.is_some() {
                    return Err(usage("search accepts at most one query"));
                }
                query = Some(s.to_string());
            }
        }
        i += 1;
    }
    let q = query.unwrap_or_default();
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let found = crate::pkg::ops::search_with_category(&root, &q, category.as_deref(), local)
        .map_err(|e| usage(&e))?;
    if found.is_empty() {
        if q.is_empty() && category.is_none() {
            println!("no packages found");
        } else {
            println!("no packages matching '{}'", q);
        }
        return Ok(EXIT_OK);
    }
    for (name, origin) in found {
        println!("{}\t{}", name, origin);
    }
    Ok(EXIT_OK)
}

/// `spidr publish [--to-dir <dir>] [--target TRIPLE] [--dry-run]`: write a registry-shaped package tree.
fn cmd_publish(args: &[String]) -> Result<i32, Diagnostic> {
    let mut to_dir: Option<String> = None;
    let mut target: Option<String> = None;
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--to-dir" => {
                to_dir = Some(
                    args.get(i + 1)
                        .cloned()
                        .ok_or_else(|| usage("--to-dir needs a path"))?,
                );
                i += 1;
            }
            "--target" => {
                target = Some(
                    args.get(i + 1)
                        .cloned()
                        .ok_or_else(|| usage("--target needs a target triple"))?,
                );
                i += 1;
            }
            "--dry-run" => {
                dry_run = true;
            }
            a => return Err(usage(&format!("unknown argument '{}'", a))),
        }
        i += 1;
    }
    let root = project_root()?;
    if dry_run {
        let reg_path = to_dir.as_deref().map(PathBuf::from);
        let rep = crate::pkg::ops::publish_dry_run(&root, reg_path.as_deref(), target.as_deref())
            .map_err(|e| usage(&e))?;
        println!(
            "dry-run: {} {} ({} public export(s))",
            rep.name,
            rep.version,
            rep.public_exports.len()
        );
        println!("sha256: {}", rep.sha256);
        if let Some(prev) = &rep.previous_version {
            println!(
                "diff vs {}: +{} added, -{} removed",
                prev,
                rep.added.len(),
                rep.removed.len()
            );
            for a in &rep.added {
                println!("  + {}", a);
            }
            for r in &rep.removed {
                println!("  - {}", r);
            }
            if let Some(w) = &rep.breaking_warning {
                eprintln!("warning[pkg]: {}", w);
            }
        }
        return Ok(EXIT_OK);
    }
    let to_dir =
        to_dir.ok_or_else(|| usage("publish needs a destination: spidr publish --to-dir <dir>"))?;
    let (dest, hash) = crate::pkg::ops::publish_to_dir_with_target(
        &root,
        &PathBuf::from(&to_dir),
        target.as_deref(),
    )
    .map_err(|e| usage(&e))?;
    println!("published to {}", dest.display());
    println!("sha256: {}", hash);
    Ok(EXIT_OK)
}

/// `spkg list [--json]`
fn cmd_list(args: &[String]) -> Result<i32, Diagnostic> {
    let mut json = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            other => return Err(usage(&format!("list: unknown argument '{}'", other))),
        }
    }
    let root = project_root()?;
    let items = crate::pkg::ops::list_installed(&root).map_err(|e| usage(&e))?;
    if json {
        print!("[");
        for (idx, it) in items.iter().enumerate() {
            if idx > 0 {
                print!(",");
            }
            print!(
                "\n  {{\"name\": \"{}\", \"version\": \"{}\", \"source\": \"{}\", \"vendored\": {}, \"verified\": {}}}",
                crate::pkg::audit::json_escape(&it.name),
                crate::pkg::audit::json_escape(&it.version),
                crate::pkg::audit::json_escape(&it.source),
                it.vendored,
                it.verified
            );
        }
        if !items.is_empty() {
            println!();
        }
        println!("]");
        return Ok(EXIT_OK);
    }
    if items.is_empty() {
        println!("no dependencies locked");
        return Ok(EXIT_OK);
    }
    for it in items {
        let tgt = it
            .target
            .as_deref()
            .map(|t| format!(" [{}]", t))
            .unwrap_or_default();
        let status = if it.verified {
            "verified"
        } else {
            "UNVERIFIED"
        };
        println!(
            "{}\t{}\t{}{}\t{}",
            it.name, it.version, status, tgt, it.source
        );
    }
    Ok(EXIT_OK)
}

/// `spkg show <name>`
fn cmd_show(args: &[String]) -> Result<i32, Diagnostic> {
    if args.len() != 1 || args[0].starts_with('-') {
        return Err(usage("show needs a package name: spkg show <name>"));
    }
    let root = project_root()?;
    let text = crate::pkg::ops::show_package(&root, &args[0]).map_err(|e| usage(&e))?;
    print!("{}", text);
    Ok(EXIT_OK)
}

/// `spkg outdated [--offline]`
fn cmd_outdated(args: &[String]) -> Result<i32, Diagnostic> {
    let mut offline = false;
    for a in args {
        match a.as_str() {
            "--offline" => offline = true,
            other => return Err(usage(&format!("outdated: unknown argument '{}'", other))),
        }
    }
    let root = project_root()?;
    let list = crate::pkg::ops::outdated_packages(&root, offline).map_err(|e| usage(&e))?;
    if list.is_empty() {
        println!("all registry dependencies are up to date");
        return Ok(EXIT_OK);
    }
    for o in list {
        println!("{}\t{} -> {}", o.name, o.current, o.latest);
    }
    Ok(EXIT_OK)
}

/// `spkg audit [--json] [--offline]`
fn cmd_audit(args: &[String]) -> Result<i32, Diagnostic> {
    let mut json = false;
    let mut offline = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "--offline" => offline = true,
            other => return Err(usage(&format!("audit: unknown argument '{}'", other))),
        }
    }
    let root = project_root()?;
    let report = crate::pkg::audit::audit_project(&root, offline).map_err(|e| usage(&e))?;
    if json {
        print!("{}", crate::pkg::audit::render_audit_json(&report));
    } else if report.findings.is_empty() {
        println!(
            "ok: {} package(s) audited with zero findings",
            report.checked
        );
    } else {
        for f in &report.findings {
            println!("[{}] {}: {} ({})", f.severity, f.package, f.kind, f.detail);
        }
        println!("audited {} package(s)", report.checked);
    }
    if report.has_failures() {
        Ok(EXIT_USER_ERROR)
    } else {
        Ok(EXIT_OK)
    }
}

/// `spkg freeze [--sbom]`
fn cmd_freeze(args: &[String]) -> Result<i32, Diagnostic> {
    let mut sbom = false;
    for a in args {
        match a.as_str() {
            "--sbom" => sbom = true,
            other => return Err(usage(&format!("freeze: unknown argument '{}'", other))),
        }
    }
    let root = project_root()?;
    let out = crate::pkg::audit::freeze_project(&root, sbom).map_err(|e| usage(&e))?;
    print!("{}", out);
    Ok(EXIT_OK)
}

/// `spkg cache [dir | list | prune]`
fn cmd_cache(args: &[String]) -> Result<i32, Diagnostic> {
    let sub = args.first().map(String::as_str).unwrap_or("dir");
    if args.len() > 1 {
        return Err(usage(
            "cache accepts at most one subcommand: dir | list | prune",
        ));
    }
    match sub {
        "dir" => {
            println!("{}", crate::pkg::ops::cache_dir_path().display());
            Ok(EXIT_OK)
        }
        "list" => {
            let items = crate::pkg::ops::cache_list().map_err(|e| usage(&e))?;
            if items.is_empty() {
                println!("cache is empty");
            } else {
                for (name, bytes) in items {
                    println!("{}\t{} bytes", name, bytes);
                }
            }
            Ok(EXIT_OK)
        }
        "prune" => {
            let (removed, freed) = crate::pkg::ops::cache_prune().map_err(|e| usage(&e))?;
            println!("pruned {} cache bucket(s), freed {} bytes", removed, freed);
            Ok(EXIT_OK)
        }
        other => Err(usage(&format!(
            "cache: unknown subcommand '{}' (expected dir, list, or prune)",
            other
        ))),
    }
}

/// `spkg tool <install|list|uninstall> ...`
fn cmd_tool(args: &[String]) -> Result<i32, Diagnostic> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage(
            "tool needs a subcommand: spkg tool <install|list|uninstall>",
        ));
    };
    let rest = &args[1..];
    match sub {
        "list" => {
            if !rest.is_empty() {
                return Err(usage("tool list takes no arguments"));
            }
            let list = crate::pkg::tool::tool_list().map_err(|e| usage(&e))?;
            if list.is_empty() {
                println!("no tools installed");
            } else {
                for t in list {
                    println!("{}\t{}\t[{}]", t.package, t.version, t.bins.join(", "));
                }
            }
            Ok(EXIT_OK)
        }
        "uninstall" | "remove" => {
            if rest.len() != 1 || rest[0].starts_with('-') {
                return Err(usage("tool uninstall needs a package name"));
            }
            let bins = crate::pkg::tool::tool_uninstall(&rest[0]).map_err(|e| usage(&e))?;
            println!("uninstalled {} ({})", rest[0], bins.join(", "));
            Ok(EXIT_OK)
        }
        "install" => {
            let mut spec: Option<String> = None;
            let mut path: Option<String> = None;
            let mut git: Option<String> = None;
            let mut rev: Option<String> = None;
            let mut force = false;
            let mut offline = false;
            let mut i = 0;
            while i < rest.len() {
                let need = |i: usize| -> Result<String, Diagnostic> {
                    rest.get(i + 1)
                        .cloned()
                        .ok_or_else(|| usage(&format!("tool install: {} needs a value", rest[i])))
                };
                match rest[i].as_str() {
                    "--path" => {
                        path = Some(need(i)?);
                        i += 1;
                    }
                    "--git" => {
                        git = Some(need(i)?);
                        i += 1;
                    }
                    "--rev" => {
                        rev = Some(need(i)?);
                        i += 1;
                    }
                    "--force" => force = true,
                    "--offline" => offline = true,
                    a if a.starts_with('-') => {
                        return Err(usage(&format!("tool install: unknown option '{}'", a)))
                    }
                    a => {
                        if spec.is_some() {
                            return Err(usage("tool install accepts one package spec"));
                        }
                        spec = Some(a.to_string());
                    }
                }
                i += 1;
            }
            let spec = spec.ok_or_else(|| usage("tool install needs a package spec"))?;
            let (name, constraint) = parse_pkg_spec(&spec).map_err(|e| usage(&e))?;
            let report = crate::pkg::tool::tool_install_opts(
                &name,
                constraint.as_deref(),
                path.as_deref(),
                git.as_deref(),
                rev.as_deref(),
                force,
                offline,
            )
            .map_err(|e| usage(&e))?;
            println!(
                "installed tool {}@{} -> {} (bins: {})",
                report.package,
                report.version,
                report.bin_dir.display(),
                report.bins.join(", ")
            );
            let on_path = is_dir_on_path(&report.bin_dir, std::env::var_os("PATH").as_deref());
            if !on_path {
                eprintln!(
                    "note: '{}' is not on your PATH; add it to run `{}` directly",
                    report.bin_dir.display(),
                    report
                        .bins
                        .first()
                        .map(String::as_str)
                        .unwrap_or(&report.package)
                );
                if let Some(hint) = state_dir_override_note() {
                    eprintln!("{}", hint);
                }
            }
            Ok(EXIT_OK)
        }
        other => Err(usage(&format!(
            "tool: unknown subcommand '{}' (expected install, list, or uninstall)",
            other
        ))),
    }
}

fn normalize_path_for_cmp(p: &Path) -> String {
    let raw = p.to_string_lossy();
    if cfg!(windows) {
        let mut s = raw.replace('/', "\\");
        if let Some(rest) = s
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| s.strip_prefix(r"\\?\unc\"))
        {
            s = format!(r"\\{}", rest);
        } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
            s = stripped.to_string();
        }
        let is_unc = s.starts_with(r"\\");
        let mut collapsed = String::with_capacity(s.len());
        let mut prev_sep = false;
        for (idx, ch) in s.chars().enumerate() {
            if ch == '\\' {
                if (is_unc && idx < 2) || !prev_sep {
                    collapsed.push('\\');
                }
                prev_sep = true;
            } else {
                collapsed.push(ch);
                prev_sep = false;
            }
        }
        while collapsed.len() > 3 && collapsed.ends_with('\\') {
            collapsed.pop();
        }
        collapsed.to_ascii_lowercase()
    } else {
        let mut collapsed = String::with_capacity(raw.len());
        let mut prev_sep = false;
        for ch in raw.chars() {
            if ch == '/' {
                if !prev_sep {
                    collapsed.push('/');
                }
                prev_sep = true;
            } else {
                collapsed.push(ch);
                prev_sep = false;
            }
        }
        let trimmed = collapsed.trim_end_matches('/');
        if trimmed.is_empty() && !collapsed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

fn is_dir_on_path(dir: &Path, path_env: Option<&std::ffi::OsStr>) -> bool {
    let Some(pv) = path_env else {
        return false;
    };
    let target_norm = normalize_path_for_cmp(dir);
    let target_canon = std::fs::canonicalize(dir).ok();
    std::env::split_paths(pv).any(|entry| {
        if entry.as_os_str().is_empty() {
            return false;
        }
        if normalize_path_for_cmp(&entry) == target_norm {
            return true;
        }
        if let Some(ref tc) = target_canon {
            if let Ok(ec) = std::fs::canonicalize(&entry) {
                return &ec == tc;
            }
        }
        false
    })
}

fn state_dir_override_note() -> Option<String> {
    if std::env::var_os("SPID3R_STATE_DIR").is_some_and(|v| !v.is_empty()) {
        return Some(
            "note: tool directory is overridden by the SPID3R_STATE_DIR environment variable"
                .to_string(),
        );
    }
    if std::env::var_os("SPID3R_PATHS_STATE_DIR").is_some_and(|v| !v.is_empty()) {
        return Some(
            "note: tool directory is overridden by the SPID3R_PATHS_STATE_DIR environment variable"
                .to_string(),
        );
    }
    let cfg = crate::config::snapshot();
    if cfg.get("paths.state_dir").is_some_and(|v| !v.is_empty()) {
        if let Some(ref ini_path) = cfg.path {
            return Some(format!(
                "note: tool directory comes from paths.state_dir in '{}' (run `spid3r control config reset paths.state_dir` to use the default)",
                ini_path.display()
            ));
        }
    }
    None
}

/// `spid3r info [--json|--html] [--no-redact] [--out <path>]`
fn cmd_info(args: &[String]) -> Result<i32, Diagnostic> {
    let mut json = false;
    let mut html = false;
    let mut no_redact = false;
    let mut out: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--html" => html = true,
            "--no-redact" => no_redact = true,
            "--out" => {
                let Some(p) = args.get(i + 1) else {
                    return Err(usage("info: --out needs a file path"));
                };
                out = Some(PathBuf::from(p));
                i += 1;
            }
            "--help" | "-h" => {
                println!("USAGE: spid3r info [--json|--html] [--no-redact] [--out <path>]");
                return Ok(EXIT_OK);
            }
            other => {
                return Err(usage(&format!("info: unknown flag '{}'", other)));
            }
        }
        i += 1;
    }
    if json && html {
        return Err(usage("info: --json and --html are mutually exclusive"));
    }
    match out {
        None => crate::runtime_info::print_for_cli(json, html, no_redact),
        Some(path) => {
            let text = crate::runtime_info::render_for_cli(json, html, no_redact);
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        usage(&format!("info: cannot create {}: {}", parent.display(), e))
                    })?;
                }
            }
            std::fs::write(&path, &text)
                .map_err(|e| usage(&format!("info: cannot write {}: {}", path.display(), e)))?;
            println!("wrote {}", path.display());
        }
    }
    Ok(EXIT_OK)
}

/// `spid3r neofetch [--no-color]`
fn cmd_neofetch(args: &[String]) -> Result<i32, Diagnostic> {
    let mut no_color = false;
    for arg in args {
        match arg.as_str() {
            "--no-color" => no_color = true,
            "--help" | "-h" => {
                if let Some(help_text) = subcommand_help("neofetch") {
                    print!("{}", help_text);
                }
                return Ok(EXIT_OK);
            }
            other => {
                return Err(usage(&format!("neofetch: unknown flag '{}'", other)));
            }
        }
    }
    crate::runtime_info::neofetch::print_for_cli(no_color);
    Ok(EXIT_OK)
}

/// `spid3r config [get KEY | set KEY VALUE | list | path | validate | reload | init]`
fn cmd_config(args: &[String]) -> Result<i32, Diagnostic> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest = if args.is_empty() {
        &args[0..0]
    } else {
        &args[1..]
    };
    match sub {
        "get" => {
            let Some(key) = rest.first() else {
                return Err(usage("config get KEY"));
            };
            let cfg = crate::config::snapshot();
            if matches!(cfg.pin_status, crate::config::PinStatus::Malformed(_, _)) {
                eprintln!(
                    "error[config]: {}",
                    crate::config::pin_problems(&cfg).join("; ")
                );
                return Ok(EXIT_USER_ERROR);
            }
            if crate::config::pin_failed(&cfg) {
                eprintln!(
                    "warning[config]: {}",
                    crate::config::pin_problems(&cfg).join("; ")
                );
            }
            match cfg.get(key) {
                Some(v) => {
                    println!("{}", crate::runtime_info::redact_value(key, v));
                    Ok(EXIT_OK)
                }
                None => {
                    eprintln!("error[config]: unknown key '{}'", key);
                    Ok(EXIT_USER_ERROR)
                }
            }
        }
        "set" => {
            if rest.len() != 2 {
                return Err(usage("config set KEY VALUE"));
            }
            let key = &rest[0];
            let value = &rest[1];
            let before = crate::config::snapshot();
            if crate::config::pin_failed(&before) {
                eprintln!(
                    "warning: repairing broken SPID3R_INI pin ({})",
                    crate::config::pin_problems(&before).join("; ")
                );
            }
            let spec = crate::config::schema::known_key(key)
                .ok_or_else(|| usage(&format!("unknown config key '{}'", key)))?;
            spec.coerce(value).map_err(|e| usage(&e))?;
            crate::config::schema::validate_extra(key, value).map_err(|e| usage(&e))?;
            let path = crate::config::update_ini_keys(None, &[(key.as_str(), value.as_str())])
                .map_err(|e| usage(&e))?;
            println!("{} = {} ({})", key, value, path.display());
            Ok(EXIT_OK)
        }
        "list" => {
            let cfg = crate::config::snapshot();
            if crate::config::pin_failed(&cfg) {
                eprintln!(
                    "error[config]: {}",
                    crate::config::pin_problems(&cfg).join("; ")
                );
                return Ok(EXIT_USER_ERROR);
            }
            // Group keys by their dotted prefix (agent.*, logging.*, ...)
            // and print one organized block per section.
            let mut groups: std::collections::BTreeMap<String, Vec<(String, String)>> =
                std::collections::BTreeMap::new();
            for (k, v) in &cfg.values {
                let (sec, short) = match k.split_once('.') {
                    Some((s, r)) => (s.to_string(), r.to_string()),
                    None => ("general".to_string(), k.clone()),
                };
                let shown = crate::runtime_info::redact_value(k, v);
                groups.entry(sec).or_default().push((short, shown));
            }
            println!("Spid3r configuration ({})", cfg.values.len());
            for (sec, mut rows) in groups {
                rows.sort();
                println!();
                println!("[{}]", sec);
                let width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
                for (k, v) in rows {
                    println!("  {:<width$} = {}", k, v, width = width);
                }
            }
            Ok(EXIT_OK)
        }
        "path" => {
            for p in crate::config::candidate_paths() {
                println!("{}", p.display());
            }
            if let Some(proj) = crate::config::snapshot().project_path {
                println!("project: {}", proj.display());
            }
            Ok(EXIT_OK)
        }
        "validate" => {
            if !rest.is_empty() {
                return Err(usage("config validate"));
            }
            let cfg = crate::config::snapshot();
            let mut problems = crate::config::validate(&cfg);
            problems.extend(crate::config::pin_problems(&cfg));
            for note in crate::config::security_advisories(&cfg) {
                eprintln!("{}", crate::runtime_info::redact_diagnostic(&note));
            }
            for warn in &cfg.project_warnings {
                eprintln!(
                    "warning[config]: {}",
                    crate::runtime_info::redact_diagnostic(warn)
                );
            }
            if problems.is_empty() {
                println!("ok");
                Ok(EXIT_OK)
            } else {
                for p in problems {
                    eprintln!("{}", crate::runtime_info::redact_diagnostic(&p));
                }
                Ok(EXIT_USER_ERROR)
            }
        }
        "reload" => {
            let cfg = crate::config::reload();
            if crate::config::pin_failed(&cfg) {
                eprintln!(
                    "error[config]: {}",
                    crate::config::pin_problems(&cfg).join("; ")
                );
                return Ok(EXIT_USER_ERROR);
            }
            println!(
                "reloaded {}",
                cfg.path
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(defaults)".into())
            );
            Ok(EXIT_OK)
        }
        "init" => {
            let mut force = false;
            let mut project = false;
            let mut path = None;
            for arg in rest {
                if arg == "--force" {
                    force = true;
                } else if arg == "--project" {
                    project = true;
                } else if arg.starts_with('-') || path.is_some() {
                    return Err(usage("config init [--project] [PATH] [--force]"));
                } else {
                    path = Some(PathBuf::from(arg));
                }
            }
            if project {
                let written = crate::config::write_project_ini(path.as_deref(), force)
                    .map_err(|e| usage(&e))?;
                println!("wrote {}", written.display());
                return Ok(EXIT_OK);
            }
            let target = match path {
                Some(p) => Some(p),
                None => Some(crate::config::writable_ini_path().map_err(|e| usage(&e))?),
            };
            if let Some(existing) = target.as_ref().filter(|p| p.exists()) {
                if !force {
                    return Err(usage(&format!(
                        "{} already exists (use --force to overwrite)",
                        existing.display()
                    )));
                }
            }
            let cfg = crate::config::snapshot();
            if crate::config::pin_failed(&cfg) {
                eprintln!(
                    "warning: repairing broken SPID3R_INI pin ({})",
                    crate::config::pin_problems(&cfg).join("; ")
                );
            }
            let written =
                crate::config::write_default_ini(target.as_deref()).map_err(|e| usage(&e))?;
            println!("wrote {}", written.display());
            Ok(EXIT_OK)
        }
        "--help" | "-h" | "help" => {
            print!(
                "{}",
                subcommand_help("config").unwrap_or("USAGE: spid3r config")
            );
            Ok(EXIT_OK)
        }
        other => Err(usage(&format!("config: unknown subcommand '{}'", other))),
    }
}

/// `spidr modules <file> [--tree]`: make the resolver's decisions inspectable.
///
/// Prints every module reachable from `file` with the origin the resolver
/// assigned it. Nothing is executed and nothing is type-checked — this is the
/// command you reach for when a build fails and you need to know which file an
/// `import` actually named.
fn cmd_modules(args: &[String]) -> Result<i32, Diagnostic> {
    let mut tree = false;
    let mut file: Option<String> = None;
    for a in args {
        match a.as_str() {
            "--tree" => tree = true,
            other if other.starts_with('-') => {
                return Err(usage(&format!("unknown argument '{}'", other)))
            }
            other => {
                if file.is_some() {
                    return Err(usage("modules takes exactly one file"));
                }
                file = Some(other.to_string());
            }
        }
    }
    let file = file.ok_or_else(|| usage("modules needs a file: spidr modules <file.matrix>"))?;
    let path = PathBuf::from(&file);
    if !path.is_file() {
        return Err(usage(&format!("'{}' is not a file", file)));
    }

    // No extra dirs: `resolve_module` already searches the documented roots,
    // including `SPID3R_PATH`, `./stdlib`, the shipped stdlib and `vendor/`.
    let graph = crate::modules::graph::build(&path, &[])?;

    if tree {
        print!("{}", crate::modules::graph::render_tree(&graph));
        return Ok(EXIT_OK);
    }
    println!("{}", crate::modules::graph::render_flat(&graph));
    let counts = graph.count_by_origin();
    let summary: Vec<String> = counts
        .iter()
        .map(|(origin, n)| format!("{} {}", n, origin.as_str()))
        .collect();
    println!(
        "{} module(s) ({}); {} import edge(s)",
        graph.nodes.len(),
        summary.join(", "),
        graph.nodes.iter().map(|n| n.imports.len()).sum::<usize>()
    );
    Ok(EXIT_OK)
}

fn cmd_pack(args: &[String]) -> Result<i32, Diagnostic> {
    let mut out: Option<String> = None;
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                i += 1;
                out = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| usage("-o needs a path"))?,
                );
            }
            "--target" => {
                i += 1;
                target = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| usage("--target needs a target triple"))?,
                );
            }
            a => return Err(usage(&format!("unknown argument '{}'", a))),
        }
        i += 1;
    }
    let root = std::env::current_dir().map_err(|e| usage(&format!("cannot read cwd: {}", e)))?;
    let manifest = crate::pkg::Manifest::load(&root)
        .map_err(|e| usage(&e))?
        .ok_or_else(|| usage("no spider.toml in this directory — run `spid3r init` first"))?;
    if manifest.members.is_empty() {
        let (path, files, hash) = crate::pkg::pack_for_target(
            &root,
            out.as_deref().map(PathBuf::from).as_deref(),
            target.as_deref(),
        )
        .map_err(|e| usage(&e))?;
        println!("packed {} file(s) into {}", files, path.display());
        println!("sha256: {}", hash);
        return Ok(EXIT_OK);
    }
    // Workspace root: pack every member into the root's dist/.
    if out.is_some() {
        return Err(usage("-o is not supported for a workspace pack"));
    }
    let archives = crate::pkg::pack_workspace(&root, &manifest).map_err(|e| usage(&e))?;
    for (path, files, hash) in &archives {
        println!("packed {} file(s) into {}", files, path.display());
        println!("sha256: {}", hash);
    }
    println!("{} archive(s)", archives.len());
    Ok(EXIT_OK)
}

/// `spid3r unpack <archive> [dir]` — extract a packed project.
fn cmd_unpack(args: &[String]) -> Result<i32, Diagnostic> {
    if args.is_empty() || args.len() > 2 {
        return Err(usage("unpack takes an archive and an optional directory"));
    }
    let archive = PathBuf::from(&args[0]);
    let dest = match args.get(1) {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(
            archive
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "unpacked".to_string()),
        ),
    };
    let extracted = crate::pkg::unpack(&archive, &dest).map_err(|e| usage(&e))?;
    println!(
        "unpacked {} file(s) into {}",
        extracted.len(),
        dest.display()
    );
    for f in &extracted {
        println!("  {}", f);
    }
    Ok(EXIT_OK)
}

/// `spid3r init [dir] [--template <cli|http-api|gui-app|lib>]` — scaffold a
/// project (never overwrites existing files).
fn cmd_init(args: &[String]) -> Result<i32, Diagnostic> {
    let mut dir: Option<String> = None;
    let mut template = "cli".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--template" | "-t" => {
                let t = args.get(i + 1).ok_or_else(|| {
                    usage("--template needs a name (cli, http-api, gui-app, or lib)")
                })?;
                template = t.clone();
                i += 2;
            }
            a if a.starts_with("--template=") => {
                template = a.strip_prefix("--template=").unwrap().to_string();
                i += 1;
            }
            a if a.starts_with('-') => {
                return Err(usage(&format!(
                    "init: unknown option '{}' (supported: --template <cli|http-api|gui-app|lib>)",
                    a
                )));
            }
            a => {
                if dir.is_some() {
                    return Err(usage("init takes at most one directory"));
                }
                dir = Some(a.to_string());
                i += 1;
            }
        }
    }
    let dir = dir.unwrap_or_else(|| ".".to_string());
    let path = PathBuf::from(&dir);
    // Derive the name from the literal argument: canonicalize() fails on a
    // not-yet-existing directory, which used to force every fresh `init` to
    // the fallback name "app".
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "app".to_string());
    let created = crate::pkg::init_with_template(&path, &name, &template).map_err(|e| usage(&e))?;
    if created.is_empty() {
        println!("{}: already initialised", path.display());
    } else {
        for f in created {
            println!("created {}", path.join(f).display());
        }
    }
    Ok(EXIT_OK)
}

/// `spid3r dist [-o out.matrixc] [--no-opt]` — compile the project entry
/// (from spider.toml) into a self-contained `.matrixc`.
fn cmd_project_build(args: &[String]) -> Result<i32, Diagnostic> {
    let mut out: Option<String> = None;
    let mut no_opt = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                i += 1;
                out = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| usage("-o needs a path"))?,
                );
            }
            "--no-opt" => no_opt = true,
            a => return Err(usage(&format!("unknown argument '{}'", a))),
        }
        i += 1;
    }
    let root = std::env::current_dir().map_err(|e| usage(&format!("cannot read cwd: {}", e)))?;
    let manifest = crate::pkg::Manifest::load(&root)
        .map_err(|e| usage(&e))?
        .ok_or_else(|| usage("no spider.toml in this directory — run `spid3r init` first"))?;
    let entry = root.join(manifest.entry());
    if !entry.is_file() {
        return Err(usage(&format!(
            "entry '{}' does not exist",
            manifest.entry()
        )));
    }
    // Fail early with a helpful message rather than "unknown import".
    if !manifest.deps.is_empty() && crate::modules::find_vendor_dir().is_none() {
        return Err(usage(
            "dependencies are declared but not installed — run `spid3r install` first",
        ));
    }
    compile_file(
        &entry.to_string_lossy(),
        out.as_deref(),
        CompileOptions {
            dump: false,
            no_opt,
            entry: true,
            strict_types: false,
        },
    )
}

/// `spkg install [<pkg>...] [--update]`: install specified packages (auto-init
/// `spider.toml` if missing) or resolve all manifest `[dependencies]` into
/// `vendor/` and lock them.
fn cmd_install(args: &[String]) -> Result<i32, Diagnostic> {
    let parsed = parse_pkg_flag_args(args, "install")?;
    let root = std::env::current_dir().map_err(|e| usage(&format!("cannot read cwd: {}", e)))?;
    if parsed.specs.is_empty() {
        if parsed.path.is_some()
            || parsed.git.is_some()
            || parsed.rev.is_some()
            || parsed.version.is_some()
        {
            return Err(usage(
                "install: --path/--git/--version requires a package name",
            ));
        }
        let report = crate::pkg::install_opts(
            &root,
            &crate::pkg::InstallOptions {
                update: parsed.update,
                frozen: parsed.frozen,
                offline: parsed.offline,
                include_dev: parsed.include_dev,
                extras: parsed.extras.clone(),
            },
        )
        .map_err(|e| usage(&e))?;
        if report.deps.is_empty() {
            println!("no dependencies in spider.toml");
        } else {
            println!(
                "installed {} dependency(ies), {} file(s) vendored{}",
                report.deps.len(),
                report.vendored,
                if report.unchanged > 0 {
                    ", spider.lock unchanged"
                } else {
                    ""
                }
            );
            for d in &report.deps {
                println!("  {}", d);
            }
        }
        return Ok(EXIT_OK);
    }

    if !root.join("spider.toml").is_file() {
        let dir_name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "app".to_string());
        crate::pkg::init(&root, &dir_name).map_err(|e| usage(&e))?;
        println!("initialized spider.toml in {}", root.display());
    }
    add_and_install_specs(&root, &parsed, true)
}

/// Simple glob matcher supporting `*` and `?` (`LB-52`).
fn fmt_glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Check whether a normalized forward-slash relative path matches one glob or
/// `.gitignore` pattern (`LB-52`).
fn fmt_pattern_matches(raw_pat: &str, rel_path: &str) -> bool {
    let pat = raw_pat.trim().replace('\\', "/");
    if pat.is_empty() {
        return false;
    }
    let rel = rel_path.replace('\\', "/");
    let rel = rel.strip_prefix("./").unwrap_or(&rel);

    let dir_only = pat.ends_with('/');
    let pat = pat.trim_end_matches('/');
    let anchored = pat.starts_with('/');
    let pat = pat.trim_start_matches('/');
    if pat.is_empty() {
        return false;
    }

    if dir_only {
        let prefix = format!("{}/", pat);
        if rel == pat || rel.starts_with(&prefix) {
            return true;
        }
        if !anchored && !pat.contains('/') {
            return rel.split('/').any(|seg| fmt_glob_match(pat, seg));
        }
        return false;
    }

    if pat.contains('/') {
        let pat_no_globstar = pat.strip_prefix("**/").unwrap_or(pat);
        if fmt_glob_match(pat, rel) || fmt_glob_match(pat_no_globstar, rel) {
            return true;
        }
        if !anchored {
            // Also match as a suffix after any directory separator.
            let mut rest = rel;
            while let Some((_, tail)) = rest.split_once('/') {
                if fmt_glob_match(pat, tail) || fmt_glob_match(pat_no_globstar, tail) {
                    return true;
                }
                rest = tail;
            }
        }
        return false;
    }

    // Bare pattern without '/': match against basename or any path component.
    if let Some(base) = rel.rsplit('/').next() {
        if fmt_glob_match(pat, base) {
            return true;
        }
    }
    rel.split('/').any(|seg| fmt_glob_match(pat, seg))
}

/// Load `.gitignore` patterns from `dir` (and its nearest enclosing `.gitignore`
/// up to a `.git` / `spider.toml` root), returning `(negated, pattern)` pairs
/// in evaluation order (`LB-52`).
fn fmt_load_gitignore(dir: &Path) -> Vec<(bool, String)> {
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(dir)
    } else {
        dir.to_path_buf()
    };
    let mut gitignores: Vec<PathBuf> = Vec::new();
    let mut cur = Some(abs.as_path());
    while let Some(d) = cur {
        let gi = d.join(".gitignore");
        if gi.is_file() {
            gitignores.push(gi);
        }
        if d.join(".git").exists() || d.join("spider.toml").is_file() {
            break;
        }
        cur = d.parent();
    }
    gitignores.reverse(); // outer first, inner overrides
    let mut rules: Vec<(bool, String)> = Vec::new();
    for gi in gitignores {
        if let Ok(text) = std::fs::read_to_string(&gi) {
            for raw_line in text.lines() {
                let line = raw_line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some(neg) = line.strip_prefix('!') {
                    if !neg.is_empty() {
                        rules.push((true, neg.to_string()));
                    }
                } else {
                    rules.push((false, line.to_string()));
                }
            }
        }
    }
    rules
}

fn fmt_is_ignored_by_rules(rules: &[(bool, String)], rel: &str) -> bool {
    let mut ignored = false;
    for (neg, pat) in rules {
        if fmt_pattern_matches(pat, rel) {
            ignored = !neg;
        }
    }
    ignored
}

fn fmt_is_excluded(excludes: &[String], rel: &str) -> bool {
    excludes.iter().any(|pat| fmt_pattern_matches(pat, rel))
}

/// Rewrite files in canonical form. Without `--check`, files are formatted in
/// place; with `--check`, nothing is written and the command exits 1 when any
/// file is not yet formatted (CI mode). With no files given, formats every
/// `.matrix` file under examples/ and benchmarks/ (the latter when present —
/// the shipped set lives in benchmarks/).
fn cmd_fmt(args: &[String]) -> Result<i32, Diagnostic> {
    let mut check = false;
    let mut excludes: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--check" {
            check = true;
        } else if a == "--exclude" {
            i += 1;
            let pat = args
                .get(i)
                .ok_or_else(|| usage("--exclude needs a glob pattern"))?;
            excludes.push(pat.clone());
        } else if let Some(pat) = a.strip_prefix("--exclude=") {
            if pat.is_empty() {
                return Err(usage("--exclude needs a non-empty glob pattern"));
            }
            excludes.push(pat.to_string());
        } else if a.starts_with("--") {
            return Err(usage(&format!("unknown option '{}'", a)));
        } else {
            files.push(a.to_string());
        }
        i += 1;
    }
    if files.is_empty() {
        let bench_dir = if Path::new("benchmarks/spid3r").is_dir() {
            "benchmarks/spid3r"
        } else {
            "benchmarks"
        };
        for dir in ["examples", bench_dir] {
            let d = PathBuf::from(dir);
            if d.is_dir() {
                let gi_rules = fmt_load_gitignore(&d);
                let mut found: Vec<String> = std::fs::read_dir(&d)
                    .map_err(|e| usage(&format!("cannot read {}/: {}", dir, e)))?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| is_source_path(p))
                    .filter(|p| {
                        let rel = p.to_string_lossy().replace('\\', "/");
                        !fmt_is_ignored_by_rules(&gi_rules, &rel)
                            && !fmt_is_excluded(&excludes, &rel)
                    })
                    .map(|p| p.to_string_lossy().to_string())
                    .collect();
                found.sort();
                files.extend(found);
            }
        }
    }
    if files.is_empty() {
        return Err(usage("fmt needs at least one file"));
    }

    // Expand directory arguments in place: each directory contributes its
    // `*.matrix`/`*.mt` files (sorted by name, non-recursive) filtered by
    // `.gitignore` and `--exclude` (`LB-52`). A directory with zero source
    // files at all is a clean usage error; a directory whose files were all
    // excluded cleanly succeeds with 0 files formatted.
    let mut expanded: Vec<String> = Vec::new();
    let mut any_filtered = false;
    for arg in &files {
        let path = Path::new(arg);
        if path.is_dir() {
            let gi_rules = fmt_load_gitignore(path);
            let mut all_found: Vec<PathBuf> = std::fs::read_dir(path)
                .map_err(|e| usage(&format!("cannot read '{}': {}", arg, e)))?
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|p| p.is_file() && is_source_path(p))
                .collect();
            all_found.sort();
            if all_found.is_empty() {
                return Err(usage(&format!(
                    "no .matrix files found in directory '{}'",
                    arg
                )));
            }
            for p in all_found {
                let rel_under_dir = p
                    .strip_prefix(path)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                let full_str = p.to_string_lossy().replace('\\', "/");
                if fmt_is_ignored_by_rules(&gi_rules, &rel_under_dir)
                    || fmt_is_ignored_by_rules(&gi_rules, &full_str)
                    || fmt_is_excluded(&excludes, &rel_under_dir)
                    || fmt_is_excluded(&excludes, &full_str)
                {
                    any_filtered = true;
                    continue;
                }
                expanded.push(p.to_string_lossy().to_string());
            }
        } else {
            let rel = arg.replace('\\', "/");
            if fmt_is_excluded(&excludes, &rel) {
                any_filtered = true;
                continue;
            }
            expanded.push(arg.clone());
        }
    }
    if expanded.is_empty() && any_filtered {
        return Ok(EXIT_OK);
    }
    let files = expanded;

    let mut changed = 0usize;
    let mut errors = 0usize;
    for f in &files {
        let src = std::fs::read_to_string(f)
            .map_err(|e| usage(&format!("cannot read '{}': {}", f, e)))?;
        let file: Arc<str> = Arc::from(f.as_str());
        let formatted = match crate::fmt::format_source(&src, &file) {
            Ok(t) => t,
            Err(d) => {
                eprintln!("{}", d.render());
                errors += 1;
                continue;
            }
        };
        let src_no_bom = src.strip_prefix('\u{feff}').unwrap_or(&src);
        let src_lf = if src_no_bom.contains('\r') {
            src_no_bom.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            src_no_bom.to_string()
        };
        if formatted == src_lf {
            println!("unchanged {}", f);
            continue;
        }
        changed += 1;
        if check {
            println!("would reformat {}", f);
        } else {
            std::fs::write(f, &formatted)
                .map_err(|e| usage(&format!("cannot write '{}': {}", f, e)))?;
            println!("formatted {}", f);
        }
    }
    if errors > 0 {
        return Ok(EXIT_USER_ERROR);
    }
    if check && changed > 0 {
        return Ok(EXIT_USER_ERROR);
    }
    Ok(EXIT_OK)
}

/// Run the spid3r binary as a subprocess and capture its stdout. Returns an error
/// string on non-zero exit or IO failure (stderr is included in the message).
fn run_capture(bin: &Path, args: &[&str]) -> Result<String, String> {
    run_capture_in(bin, args, None)
}

/// `run_capture` with an optional working directory (workspace tests run in
/// their member's directory so module resolution and relative paths work).
fn run_capture_in(bin: &Path, args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to execute {:?}: {}", bin, e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).to_string())
    }
}

// ------------------------------------------------------------------ bench

/// Outer-iteration counts for the shipped benchmarks, so `spid3r bench` can
/// report iters/sec. Each iteration runs the file's full loop body once; the
/// per-iteration work is documented in the benchmark file itself.
const BENCH_ITERS: &[(&str, u64)] = &[
    ("arith", 2_000_000),
    ("strings", 30_000),
    ("list", 200_000),
    ("map", 40_000),
    ("methods", 200_000),
    ("closures", 40_000),
    ("json", 2_000),
    ("tasks", 2_000),
    ("set", 5_000),
    ("equality", 100_000),
];

fn bench_iters(stem: &str) -> Option<u64> {
    BENCH_ITERS
        .iter()
        .find(|(n, _)| *n == stem)
        .map(|(_, c)| *c)
}

/// Perf-gate floors (CI-01): minimum acceptable iters/sec per benchmark, used
/// by `spid3r bench --gate` (the CI perf job). Calibrated at roughly 1/3 of
/// the WORST single-run rate observed on reference hardware (best-of-5
/// release numbers are several times higher still) — they exist to catch
/// CATASTROPHIC regressions (a 3x+ slowdown) on shared CI runners, not small
/// drift; docs/ROADMAP.md's table is the record for real tuning. A benchmark file
/// added to BENCH_ITERS without a floor simply is not gated.
///
/// Phase 4 re-baseline review (2026-11-11, after the P0-P3 performance
/// program): all 8 floors re-checked against best-of-5 release rates
/// (arith 20.1M / strings 0.99M / list 5.4M / map 1.5M / methods 2.1M /
/// closures 1.9M / json 107K / tasks 128K iters/sec) — every floor passes
/// with a 3.3x-21x margin. Floors are minimums, so the performance program's
/// gains do not invalidate them; all 8 are KEPT unchanged. A future raise
/// should follow docs/ROADMAP.md's tuning table, never this guard.
const BENCH_FLOORS: &[(&str, u64)] = &[
    ("arith", 6_000_000),
    ("strings", 140_000),
    ("list", 800_000),
    ("map", 160_000),
    ("methods", 500_000),
    ("closures", 170_000),
    ("json", 8_000),
    ("tasks", 6_000),
    ("set", 30_000),
    ("equality", 500_000),
];

fn bench_floor(stem: &str) -> Option<u64> {
    BENCH_FLOORS
        .iter()
        .find(|(n, _)| *n == stem)
        .map(|(_, c)| *c)
}

/// `spid3r bench [--engine tree|vm] [--runs N] [--compare] [files...]`
///
/// Built-in fallback micro-benchmark sources embedded in the binary so
/// `spid3r bench` works out of the box on installed builds and standalone
/// executables even outside the source repository (Phase 0 / F9).
const EMBEDDED_BENCHMARKS: &[(&str, &str)] = &[
    (
        "arith.matrix",
        include_str!("../benchmarks/spid3r/arith.matrix"),
    ),
    (
        "closures.matrix",
        include_str!("../benchmarks/spid3r/closures.matrix"),
    ),
    (
        "equality.matrix",
        include_str!("../benchmarks/spid3r/equality.matrix"),
    ),
    (
        "json.matrix",
        include_str!("../benchmarks/spid3r/json.matrix"),
    ),
    (
        "list.matrix",
        include_str!("../benchmarks/spid3r/list.matrix"),
    ),
    (
        "map.matrix",
        include_str!("../benchmarks/spid3r/map.matrix"),
    ),
    (
        "methods.matrix",
        include_str!("../benchmarks/spid3r/methods.matrix"),
    ),
    (
        "set.matrix",
        include_str!("../benchmarks/spid3r/set.matrix"),
    ),
    (
        "strings.matrix",
        include_str!("../benchmarks/spid3r/strings.matrix"),
    ),
    (
        "tasks.matrix",
        include_str!("../benchmarks/spid3r/tasks.matrix"),
    ),
];

/// Strip volatile self-timing lines (e.g. `TIME_US 12345`) when checking
/// output stability across runs and engines so checksum-verified compute
/// benchmarks (`RESULT ...` + `TIME_US ...`) do not false-fail `--compare`.
fn normalize_bench_output(out: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("TIME_US ") {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
        }
        kept.push(line);
    }
    kept.join("\n")
}

struct BenchTempDir(Option<PathBuf>);

impl Drop for BenchTempDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Times each benchmark file by running it in a fresh subprocess (best of N
/// runs), checks the printed checksum is stable across runs, and with
/// `--compare` also verifies tree and vm produce identical output - a
/// performance harness that doubles as a differential test.
fn duration_percentile(samples: &[std::time::Duration], pct: usize) -> std::time::Duration {
    if samples.is_empty() {
        return std::time::Duration::ZERO;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() * pct).saturating_add(99) / 100)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn cmd_bench(args: &[String]) -> Result<i32, Diagnostic> {
    let mut engine = "vm";
    let mut engine_set = false;
    let mut runs: usize = 3;
    let mut runs_set = false;
    let mut compare = false;
    let mut ignore_stdout = false;
    let mut no_opt = false;
    let mut quick = false;
    let mut gate = false;
    let mut files: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                if let Some(help_text) = subcommand_help("bench") {
                    print!("{}", help_text);
                } else {
                    print!("{}", HELP);
                }
                return Ok(EXIT_OK);
            }
            "--engine" => {
                i += 1;
                match args.get(i) {
                    Some(e) if e == "tree" || e == "vm" => {
                        engine = e;
                        engine_set = true;
                    }
                    Some(e) => return Err(usage(&format!("unknown engine '{}'", e))),
                    None => return Err(usage("--engine needs a value")),
                }
            }
            a if a.starts_with("--engine=") => {
                let e = a.strip_prefix("--engine=").unwrap();
                if e == "tree" || e == "vm" {
                    engine = e;
                    engine_set = true;
                } else {
                    return Err(usage(&format!("unknown engine '{}'", e)));
                }
            }
            "--runs" => {
                i += 1;
                let n = args
                    .get(i)
                    .and_then(|v| v.parse::<usize>().ok())
                    .ok_or_else(|| usage("--runs needs a number"))?;
                if n == 0 {
                    return Err(usage("--runs must be at least 1"));
                }
                runs = n;
                runs_set = true;
            }
            a if a.starts_with("--runs=") => {
                let v = a.strip_prefix("--runs=").unwrap();
                let n = v
                    .parse::<usize>()
                    .map_err(|_| usage("--runs needs a number"))?;
                if n == 0 {
                    return Err(usage("--runs must be at least 1"));
                }
                runs = n;
                runs_set = true;
            }
            "--compare" => compare = true,
            "--ignore-stdout" => ignore_stdout = true,
            "--no-opt" => no_opt = true,
            "--quick" => quick = true,
            "--gate" => gate = true,
            a if a.starts_with("--") => return Err(usage(&format!("unknown option '{}'", a))),
            a => files.push(a.to_string()),
        }
        i += 1;
    }
    if quick && !runs_set {
        runs = 5;
    }
    let cfg = crate::config::snapshot();
    if !engine_set {
        match cfg.get("spid3r.engine") {
            Some("tree") => engine = "tree",
            Some("vm") => engine = "vm",
            _ => {}
        }
    }

    let bin = std::env::current_exe().map_err(|e| {
        Diagnostic::new(
            Phase::Usage,
            format!("cannot locate the spid3r binary: {}", e),
        )
    })?;

    let mut _embedded_guard = BenchTempDir(None);
    if files.is_empty() {
        let mut candidates: Vec<PathBuf> = vec![
            PathBuf::from("benchmarks/spid3r"),
            PathBuf::from("benchmarks"),
        ];
        if let Some(exe_dir) = bin.parent() {
            candidates.push(exe_dir.join("benchmarks").join("spid3r"));
            candidates.push(exe_dir.join("benchmarks"));
        }
        let disk_dir = candidates.into_iter().find(|p| {
            p.is_dir()
                && std::fs::read_dir(p)
                    .ok()
                    .map(|rd| rd.filter_map(|e| e.ok()).any(|e| is_source_path(&e.path())))
                    .unwrap_or(false)
        });
        if let Some(dir) = disk_dir {
            let mut found: Vec<String> = std::fs::read_dir(&dir)
                .map_err(|e| usage(&format!("cannot read benchmarks/: {}", e)))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| is_source_path(p))
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            found.sort();
            files = found;
        } else {
            // Standalone / installed fallback: materialize the embedded suite
            // into a private temporary folder cleaned up on exit.
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let tmp =
                std::env::temp_dir().join(format!("spid3r_bench_{}_{}", std::process::id(), nonce));
            std::fs::create_dir_all(&tmp)
                .map_err(|e| usage(&format!("cannot stage embedded benchmarks: {}", e)))?;
            let mut staged = Vec::with_capacity(EMBEDDED_BENCHMARKS.len());
            for (name, src) in EMBEDDED_BENCHMARKS {
                let p = tmp.join(name);
                std::fs::write(&p, src)
                    .map_err(|e| usage(&format!("cannot stage '{}': {}", name, e)))?;
                staged.push(p.to_string_lossy().to_string());
            }
            _embedded_guard = BenchTempDir(Some(tmp));
            files = staged;
        }
    }
    if files.is_empty() {
        return Err(usage("no benchmark files found"));
    }
    if quick {
        const QUICK_STEMS: &[&str] = &["arith", "strings", "map"];
        let selected: Vec<String> = files
            .iter()
            .filter(|f| {
                Path::new(f)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|st| QUICK_STEMS.contains(&st))
            })
            .cloned()
            .collect();
        if !selected.is_empty() {
            files = selected;
        } else if files.len() > 3 {
            files.truncate(3);
        }
        let suite_t0 = std::time::Instant::now();
        println!(
            "spid3r bench --quick - engine {}, {} run{} per workload",
            engine,
            runs,
            if runs == 1 { "" } else { "s" }
        );
        println!(
            "{:<12} {:>6} {:>12} {:>12} {:>12}",
            "benchmark", "runs", "p50", "p95", "best"
        );
        let mut failures = 0;
        for f in &files {
            let stem = Path::new(f)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| f.clone());
            let mut durs: Vec<std::time::Duration> = Vec::with_capacity(runs);
            let mut last_out: Option<String> = None;
            let mut failed: Option<String> = None;
            for _ in 0..runs {
                let t0 = std::time::Instant::now();
                let mut cmd_args = vec!["run", "--engine", engine];
                if no_opt {
                    cmd_args.push("--no-opt");
                }
                cmd_args.push(f);
                match run_capture(&bin, &cmd_args) {
                    Ok(out) => {
                        durs.push(t0.elapsed());
                        if !ignore_stdout {
                            let norm = normalize_bench_output(&out);
                            match &last_out {
                                None => last_out = Some(norm),
                                Some(prev) if prev == &norm => {}
                                Some(_) => {
                                    failed = Some("output differs between runs".to_string());
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
            }
            if let Some(err) = failed {
                println!("{:<12} FAILED: {}", stem, err.trim());
                failures += 1;
                continue;
            }
            let p50 = duration_percentile(&durs, 50);
            let p95 = duration_percentile(&durs, 95);
            let best = durs.iter().copied().min().unwrap_or_default();
            println!(
                "{:<12} {:>6} {:>12} {:>12} {:>12}",
                stem,
                runs,
                format!("{:.3?}", p50),
                format!("{:.3?}", p95),
                format!("{:.3?}", best)
            );
        }
        println!("total elapsed: {:.3?}", suite_t0.elapsed());
        return Ok(if failures > 0 {
            EXIT_USER_ERROR
        } else {
            EXIT_OK
        });
    }

    println!(
        "spid3r bench - engine {}, best of {} run{}{}",
        engine,
        runs,
        if runs == 1 { "" } else { "s" },
        if compare { ", tree vs vm compared" } else { "" }
    );
    println!(
        "{:<12} {:>12} {:>14} {:>10}",
        "benchmark", "iters", "best time", "iters/sec"
    );
    let mut failures = 0;
    let mut rates: Vec<(String, Option<f64>)> = Vec::new();
    let mut cmp_rows: Vec<(String, std::time::Duration, std::time::Duration)> = Vec::new();
    for f in &files {
        let stem = Path::new(f)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| f.clone());
        let run = |eng: &str| -> Result<(std::time::Duration, String), String> {
            let mut best: Option<std::time::Duration> = None;
            let mut last_out: Option<String> = None;
            for _ in 0..runs {
                let t0 = std::time::Instant::now();
                let mut args = vec!["run", "--engine", eng];
                if no_opt {
                    args.push("--no-opt");
                }
                args.push(f);
                let out = run_capture(&bin, &args)?;
                let dt = t0.elapsed();
                if !ignore_stdout {
                    let norm = normalize_bench_output(&out);
                    match &last_out {
                        None => last_out = Some(norm),
                        Some(prev) if prev == &norm => {}
                        Some(_) => {
                            return Err(
                                "output differs between runs (unstable benchmark; pass --ignore-stdout to bypass)"
                                    .to_string(),
                            );
                        }
                    }
                }
                best = Some(match best {
                    Some(b) if b <= dt => b,
                    _ => dt,
                });
            }
            Ok((best.unwrap(), last_out.unwrap_or_default()))
        };
        let (time, out) = match run(engine) {
            Ok(x) => x,
            Err(e) => {
                println!("{:<12} FAILED: {}", stem, e.trim());
                failures += 1;
                continue;
            }
        };
        if compare {
            let other = if engine == "vm" { "tree" } else { "vm" };
            match run(other) {
                Ok((other_time, out2)) if ignore_stdout || out2 == out => {
                    cmp_rows.push((stem.clone(), time, other_time));
                }
                Ok((_, out2)) => {
                    println!(
                        "{:<12} FAILED: {} and {} outputs differ ({} vs {})",
                        stem,
                        engine,
                        other,
                        out.trim(),
                        out2.trim()
                    );
                    failures += 1;
                    continue;
                }
                Err(e) => {
                    println!("{:<12} FAILED on {}: {}", stem, other, e.trim());
                    failures += 1;
                    continue;
                }
            }
        }
        let secs = time.as_secs_f64();
        let rate_val = bench_iters(&stem).map(|iters| iters as f64 / secs);
        rates.push((stem.clone(), rate_val));
        let (time_s, rate) = match rate_val {
            Some(r) => (format!("{:.3?}", time), format!("{:.0}", r)),
            None => (format!("{:.3?}", time), "-".to_string()),
        };
        println!(
            "{:<12} {:>12} {:>14} {:>10}",
            stem,
            bench_iters(&stem)
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".into()),
            time_s,
            rate
        );
    }
    if compare && !cmp_rows.is_empty() {
        let other = if engine == "vm" { "tree" } else { "vm" };
        println!();
        println!("engine comparison ({} vs {}):", engine, other);
        println!(
            "{:<12} {:>14} {:>14} {:>10}",
            "benchmark", engine, other, "ratio"
        );
        for (stem, t1, t2) in &cmp_rows {
            let ratio = if t1.as_secs_f64() > 0.0 {
                t2.as_secs_f64() / t1.as_secs_f64()
            } else {
                1.0
            };
            println!(
                "  {:<10} {:>14} {:>14} {:>9.2}x",
                stem,
                format!("{:.3?}", t1),
                format!("{:.3?}", t2),
                ratio
            );
        }
    }
    if failures > 0 {
        println!("{} benchmark(s) failed", failures);
        return Ok(EXIT_USER_ERROR);
    }
    if gate {
        // CI-01: fail the run when any benchmark falls below its floor.
        println!();
        println!("perf gate (floors catch catastrophic regressions on shared runners):");
        let mut gate_failures = 0;
        for (stem, rate) in &rates {
            match (*rate, bench_floor(stem)) {
                (Some(r), Some(floor)) if r >= floor as f64 => {
                    println!("{:<12} PASS  ({:.0} >= {} iters/sec)", stem, r, floor);
                }
                (Some(r), Some(floor)) => {
                    println!(
                        "{:<12} FAIL  ({:.0} < {} iters/sec — investigate before merging)",
                        stem, r, floor
                    );
                    gate_failures += 1;
                }
                (None, Some(_)) => {
                    println!(
                        "{:<12} FAIL  (no iters/sec — add the file to BENCH_ITERS)",
                        stem
                    );
                    gate_failures += 1;
                }
                (_, None) => {}
            }
        }
        if gate_failures > 0 {
            println!("{} perf gate violation(s)", gate_failures);
            return Ok(EXIT_USER_ERROR);
        }
        println!("perf gate passed");
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        differ_report, is_dir_on_path, is_dispatchable_name, normalize_tool_command, CliTool,
        EXIT_USAGE,
    };

    #[test]
    fn cli_tool_from_argv0_handles_paths_case_and_exe() {
        assert_eq!(CliTool::from_argv0(None), CliTool::Spid3r);
        assert_eq!(CliTool::from_argv0(Some("spid3r")), CliTool::Spid3r);
        assert_eq!(CliTool::from_argv0(Some("sp")), CliTool::Spid3r);
        assert_eq!(
            CliTool::from_argv0(Some("C:\\Spid3r\\sp.exe")),
            CliTool::Spid3r
        );
        assert_eq!(CliTool::from_argv0(Some("yamc")), CliTool::Yamc);
        assert_eq!(
            CliTool::from_argv0(Some("/usr/local/bin/yamc")),
            CliTool::Yamc
        );
        assert_eq!(
            CliTool::from_argv0(Some("C:\\Spid3r\\YAMC.EXE")),
            CliTool::Yamc
        );
        assert_eq!(
            CliTool::from_argv0(Some("C:\\Spid3r\\yamc.Exe")),
            CliTool::Yamc
        );
        assert_eq!(CliTool::from_argv0(Some("yamcvm")), CliTool::Yamcvm);
        assert_eq!(
            CliTool::from_argv0(Some("C:\\Spid3r\\yamcvm.exe")),
            CliTool::Yamcvm
        );
        assert_eq!(CliTool::from_argv0(Some("spvm")), CliTool::Spvm);
        assert_eq!(
            CliTool::from_argv0(Some("/opt/spid3r/bin/spvm")),
            CliTool::Spvm
        );
        assert_eq!(CliTool::from_argv0(Some("Spvm.eXe")), CliTool::Spvm);
        assert_eq!(CliTool::from_argv0(Some("spkg")), CliTool::Spkg);
        assert_eq!(
            CliTool::from_argv0(Some("C:\\Program Files\\Spid3r\\spkg.exe")),
            CliTool::Spkg
        );
        assert_eq!(CliTool::from_argv0(Some("spid3r-self")), CliTool::Spid3r);
        assert_eq!(
            CliTool::from_argv0(Some("/tmp/yamc/spid3r")),
            CliTool::Spid3r
        );
    }

    #[test]
    fn normalize_tool_command_maps_shorthands_and_rejects_unknowns() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        // yamc
        assert_eq!(
            normalize_tool_command(CliTool::Yamc, "app.mt".into(), s(&["-o", "app"])),
            Ok(("build".into(), s(&["app.mt", "-o", "app"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Yamc, "APP.MT".into(), s(&["-o", "app"])),
            Ok(("build".into(), s(&["APP.MT", "-o", "app"])))
        );
        assert_eq!(
            normalize_tool_command(
                CliTool::Yamc,
                "--version".into(),
                s(&["2.0.0", "app.mt", "-o", "app"])
            ),
            Ok((
                "build".into(),
                s(&["--version", "2.0.0", "app.mt", "-o", "app"])
            ))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Yamc, "--release".into(), s(&["app.matrix"])),
            Ok(("build".into(), s(&["--release", "app.matrix"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Yamc, "check".into(), s(&["app.mt"])),
            Ok(("check".into(), s(&["app.mt"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Yamc, "bogus".into(), vec![]),
            Err(EXIT_USAGE)
        );

        // yamcvm
        assert_eq!(
            normalize_tool_command(CliTool::Yamcvm, "app.mt".into(), s(&["--dump"])),
            Ok(("compile".into(), s(&["app.mt", "--dump"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Yamcvm, "--json".into(), s(&["app.mt"])),
            Ok(("compile".into(), s(&["--json", "app.mt"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Yamcvm, "disasm".into(), s(&["app.matrixc"])),
            Ok(("disasm".into(), s(&["app.matrixc"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Yamcvm, "run".into(), s(&["app.mt"])),
            Err(EXIT_USAGE)
        );

        // spvm
        assert_eq!(
            normalize_tool_command(CliTool::Spvm, "app.matrixc".into(), s(&["--sandbox"])),
            Ok(("exec".into(), s(&["app.matrixc", "--sandbox"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Spvm, "--sandbox".into(), s(&["app.matrixc"])),
            Ok(("exec".into(), s(&["--sandbox", "app.matrixc"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Spvm, "--sandbox".into(), s(&["app.mt"])),
            Ok(("run".into(), s(&["--sandbox", "app.mt"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Spvm, "app.mt".into(), s(&["arg1"])),
            Ok(("run".into(), s(&["app.mt", "arg1"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Spvm, "install".into(), vec![]),
            Err(EXIT_USAGE)
        );

        // spkg
        assert_eq!(
            normalize_tool_command(CliTool::Spkg, "init".into(), s(&["demo"])),
            Ok(("init".into(), s(&["demo"])))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Spkg, "verify".into(), vec![]),
            Ok(("verify".into(), vec![]))
        );
        assert_eq!(
            normalize_tool_command(CliTool::Spkg, "build".into(), s(&["app.mt"])),
            Err(EXIT_USAGE)
        );
    }

    /// The dispatch filter is a security boundary, so it is pinned directly:
    /// deleting any clause of `is_dispatchable_name` must fail here.
    #[test]
    fn only_plain_tokens_are_dispatchable() {
        for ok in ["fmt-ext", "lint2", "a_b", "tool.v2", "x"] {
            assert!(is_dispatchable_name(ok), "{ok:?} should be dispatchable");
        }
        for bad in [
            "",        // empty
            "--bogus", // an option, not a subcommand
            "-v",      // short option
            ".hidden", // a hidden file, not a command
            "..",      // traversal
            "../echo", // traversal with a target
            "a/b",     // separator (POSIX)
            "a\\b",    // separator (Windows)
            "C:/x",    // drive prefix
            "a b",     // whitespace would split the argv entry
            "a&b",     // cmd metacharacter
            "a|b",     // cmd metacharacter
            "a$b",     // shell metacharacter
        ] {
            assert!(!is_dispatchable_name(bad), "{bad:?} must be rejected");
        }
        // The length cap keeps the concatenated executable name sane.
        assert!(is_dispatchable_name(&"a".repeat(64)));
        assert!(!is_dispatchable_name(&"a".repeat(65)));
    }

    #[test]
    fn differ_report_is_readable() {
        // The differential message once opened with a literal `//n` instead of
        // a newline, which welded "--- tree ---" onto the first line of tree's
        // output and made the diff unreadable. Assert the layout directly.
        let msg = differ_report("a\nb", "a\nc");
        let lines: Vec<&str> = msg.lines().collect();
        assert_eq!(
            lines,
            vec![
                "outputs differ:",
                "--- tree ---",
                "a",
                "b",
                "--- vm ---",
                "a",
                "c"
            ],
            "unexpected layout: {:?}",
            msg
        );
        assert!(
            !msg.contains("//n"),
            "must not contain a literal //n: {}",
            msg
        );

        // Captured output ends in a newline, so the separator keeps a blank
        // line between the last output line and the next heading.
        let msg = differ_report("a\n", "b\n");
        assert!(
            msg.contains("a\n\n--- vm ---"),
            "no blank separator: {:?}",
            msg
        );
    }

    #[test]
    fn is_dir_on_path_handles_separators_case_and_empty() {
        assert!(!is_dir_on_path(Path::new("/tmp/bin"), None));
        assert!(!is_dir_on_path(
            Path::new("/tmp/bin"),
            Some(std::ffi::OsStr::new(""))
        ));

        if cfg!(windows) {
            let pv = std::env::join_paths([
                Path::new(r"C:\Windows\System32"),
                Path::new(r"C:\Users\Alice\AppData\Local\Spid3r\state\bin\"),
                Path::new(r"\\server\share\tools\bin"),
            ])
            .unwrap();
            assert!(is_dir_on_path(
                Path::new("C:/Users/alice//AppData/Local/Spid3r/state\\bin"),
                Some(pv.as_os_str())
            ));
            assert!(is_dir_on_path(
                Path::new(r"\\?\C:\Users\Alice\AppData\Local\Spid3r\state\bin"),
                Some(pv.as_os_str())
            ));
            assert!(is_dir_on_path(
                Path::new(r"\\?\UNC\server\share\tools\bin\"),
                Some(pv.as_os_str())
            ));
            assert!(!is_dir_on_path(
                Path::new(r"C:\Users\Alice\AppData\Local\Spid3r\bin"),
                Some(pv.as_os_str())
            ));
        } else {
            let pv = std::env::join_paths([
                Path::new("/usr/bin"),
                Path::new("/home/alice/.local/state/spid3r/bin/"),
            ])
            .unwrap();
            assert!(is_dir_on_path(
                Path::new("/home/alice//.local/state/spid3r/bin"),
                Some(pv.as_os_str())
            ));
            assert!(!is_dir_on_path(
                Path::new("/home/alice/.local/state/spid3r"),
                Some(pv.as_os_str())
            ));
        }

        // Canonicalization fallback matches real paths with dot-segments (`..`).
        let tmp = std::env::temp_dir();
        if let Some(parent) = tmp.parent() {
            if let Some(name) = tmp.file_name() {
                let via_dotdot = tmp.join("..").join(name);
                let pv = std::env::join_paths([parent, via_dotdot.as_path()]).unwrap();
                assert!(is_dir_on_path(&tmp, Some(pv.as_os_str())));
            }
        }
    }

    #[test]
    fn run_accepts_matrixc_valid_corrupt_and_rejects_tree() {
        let dir = std::env::temp_dir().join(format!("spid3r_run_matrixc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("app.matrix");
        let bc_path = dir.join("app.matrixc");
        std::fs::write(&src_path, "fn main() { return 0; }\n").unwrap();

        let compile_rc = super::cmd_compile(&[
            src_path.to_string_lossy().into_owned(),
            "-o".to_string(),
            bc_path.to_string_lossy().into_owned(),
        ])
        .unwrap();
        assert_eq!(compile_rc, super::EXIT_OK);

        // Valid .matrixc runs cleanly via `spid3r run`
        let run_rc = super::cmd_run(&[bc_path.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(run_rc, super::EXIT_OK);

        // `--engine tree` on .matrixc fails with usage error
        let tree_err = super::cmd_run(&[
            "--engine".to_string(),
            "tree".to_string(),
            bc_path.to_string_lossy().into_owned(),
        ]);
        assert!(tree_err.is_err());

        // Corrupt .matrixc exits with EXIT_BYTECODE (4)
        let mut raw = std::fs::read(&bc_path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        std::fs::write(&bc_path, &raw).unwrap();
        let corrupt_rc = super::cmd_run(&[bc_path.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(corrupt_rc, super::EXIT_BYTECODE);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dx02_init_templates_watch_snapshot_and_test_formats() {
        let base = std::env::temp_dir().join(format!("spid3r_dx02_cli_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // 1. All 4 init templates scaffold cleanly and pass `spid3r check`.
        for tpl in crate::pkg::INIT_TEMPLATES {
            let dir = base.join(format!("proj_{}", tpl));
            let rc = super::cmd_init(&[
                "--template".to_string(),
                (*tpl).to_string(),
                dir.to_string_lossy().into_owned(),
            ])
            .expect("init template");
            assert_eq!(rc, super::EXIT_OK);
            assert!(
                dir.join("spider.toml").is_file(),
                "missing spider.toml for {tpl}"
            );
            let entry = if *tpl == "lib" {
                dir.join("src/lib.matrix")
            } else {
                dir.join("src/main.matrix")
            };
            assert!(entry.is_file(), "missing entry for {tpl}");
            if *tpl != "gui-app" || cfg!(feature = "gui") {
                let chk = super::cmd_check(&[entry.to_string_lossy().into_owned()])
                    .expect("template passes check");
                assert_eq!(chk, super::EXIT_OK, "template {tpl} failed check");
            }
        }
        assert!(base.join("proj_gui-app/ui/index.html").is_file());
        assert!(super::cmd_init(&["--template".to_string(), "nonexistent".to_string()]).is_err());

        // 2. watch_snapshot detects file edits cleanly.
        let watch_dir = base.join("proj_cli");
        let snap1 = super::watch_snapshot(std::slice::from_ref(&watch_dir));
        assert!(!snap1.is_empty());
        std::fs::write(
            watch_dir.join("src/main.matrix"),
            "fn main() -> int { return 42; }\n",
        )
        .unwrap();
        let snap2 = super::watch_snapshot(std::slice::from_ref(&watch_dir));
        assert_ne!(snap1, snap2);

        // 3. parse_test_args & JSON / JUnit format rendering.
        let opts = super::parse_test_args(&[
            "--jobs=4".to_string(),
            "--format=junit".to_string(),
            "--filter".to_string(),
            "api".to_string(),
            "--watch".to_string(),
        ])
        .unwrap();
        assert_eq!(opts.jobs, 4);
        assert_eq!(opts.format, super::TestFormat::Junit);
        assert_eq!(opts.filter.as_deref(), Some("api"));
        assert!(opts.watch);

        let outcomes = vec![
            super::TestOutcome {
                name: "tests/a.matrix".into(),
                ok: true,
                is_program: true,
                mode_label: "(tree==vm)",
                error: None,
                duration_ms: 12,
            },
            super::TestOutcome {
                name: "tests/b.matrix".into(),
                ok: false,
                is_program: true,
                mode_label: "(tree==vm)",
                error: Some("expected 1 < 2 & ok".into()),
                duration_ms: 7,
            },
        ];
        let json_out = super::render_test_outcomes(&outcomes, super::TestFormat::Json, 19);
        assert!(json_out.contains("\"passed\":1,\"failed\":1"));
        assert!(json_out.contains("\"name\":\"tests/a.matrix\""));
        let junit_out = super::render_test_outcomes(&outcomes, super::TestFormat::Junit, 19);
        assert!(junit_out.contains("<testsuite name=\"spid3r\" tests=\"2\" failures=\"1\""));
        assert!(junit_out.contains("expected 1 &lt; 2 &amp; ok"));

        // 4. Stdlib HTTP helpers (`http_json_ok`, `http_json_error`, `http_serve_static` 200 / 304 / 404 / 403).
        let static_dir = base.join("public");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), "<h1>Hi</h1>").unwrap();
        let http_script = base.join("http_helpers.matrix");
        let root_escaped = static_dir.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &http_script,
            format!(
                concat!(
                    "import \"http\";\n",
                    "fn main() -> int {{\n",
                    "    let r_ok = http_json_ok(map(\"v\", 1));\n",
                    "    assert_eq(r_ok[\"status\"], 200);\n",
                    "    let r_err = http_json_error(400, \"bad input\");\n",
                    "    assert_eq(r_err[\"status\"], 400);\n",
                    "    let r_200 = http_serve_static(\"{root}\", \"/\");\n",
                    "    assert_eq(r_200[\"status\"], 200);\n",
                    "    assert_eq(r_200[\"headers\"][\"content-type\"], \"text/html; charset=utf-8\");\n",
                    "    let etag = r_200[\"headers\"][\"etag\"];\n",
                    "    assert(len(etag) > 10);\n",
                    "    let r_304 = http_serve_static(\"{root}\", \"/index.html\", map(\"if-none-match\", etag));\n",
                    "    assert_eq(r_304[\"status\"], 304);\n",
                    "    let r_404 = http_serve_static(\"{root}\", \"/missing.txt\");\n",
                    "    assert_eq(r_404[\"status\"], 404);\n",
                    "    let r_403 = http_serve_static(\"{root}\", \"/../secret.txt\");\n",
                    "    assert_eq(r_403[\"status\"], 403);\n",
                    "    return 0;\n",
                    "}}\n"
                ),
                root = root_escaped
            ),
        )
        .unwrap();
        let http_rc = super::cmd_run(&[http_script.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(http_rc, super::EXIT_OK);

        // FS-01: a symlink inside the static root that points outside it must
        // be rejected (canonical containment check), not served.
        let secret = base.join("secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        let link = static_dir.join("leak.txt");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&secret, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&secret, &link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let linked = false;
        if linked {
            let escape_script = base.join("http_escape.matrix");
            std::fs::write(
                &escape_script,
                format!(
                    concat!(
                        "import \"http\";\n",
                        "fn main() -> int {{\n",
                        "    let r = http_serve_static(\"{root}\", \"/leak.txt\");\n",
                        "    assert_eq(r[\"status\"], 403);\n",
                        "    return 0;\n",
                        "}}\n"
                    ),
                    root = root_escaped
                ),
            )
            .unwrap();
            let rc = super::cmd_run(&[escape_script.to_string_lossy().into_owned()]).unwrap();
            assert_eq!(rc, super::EXIT_OK);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn p6_1_leading_import_scanner_and_lru_eviction() {
        let src = "#!/usr/bin/env spid3r\n\
            // header comment\n\
            /* block\ncomment */\n\
            import \"math_util\" as mu;\n\
            import { a, b as c } from \"lib/sub\";\n\
            fn main() { import \"ignored\"; return 0; }\n";
        let specs = super::scan_leading_import_specs(src);
        assert_eq!(specs, vec!["math_util", "lib/sub"]);

        let base = std::env::temp_dir().join(format!("spid3r_p6_1_lru_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let old = base.join("aaaa.matrixc");
        let mid = base.join("bbbb.matrixc");
        let newest = base.join("cccc.matrixc");
        std::fs::write(&old, vec![1u8; 64]).unwrap();
        std::fs::write(&mid, vec![2u8; 64]).unwrap();
        std::fs::write(&newest, vec![3u8; 64]).unwrap();
        let now = std::time::SystemTime::now();
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&old) {
            let _ = f.set_modified(now - std::time::Duration::from_secs(30));
        }
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&mid) {
            let _ = f.set_modified(now - std::time::Duration::from_secs(15));
        }
        super::evict_bytecode_cache_lru(&base, &newest, 128);
        assert!(!old.exists(), "oldest cache entry must be evicted first");
        assert!(mid.exists(), "newer entry within cap must remain");
        assert!(newest.exists(), "kept entry must never be evicted");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn p4_5_check_cache_hit_invalidation_and_no_error_cache() {
        let base = std::env::temp_dir().join(format!("spid3r_p4_5_chk_{}", std::process::id()));
        let cache_dir = base.join("cache");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let lib = base.join("helper_mod.matrix");
        let main = base.join("entry.matrix");
        let bad = base.join("bad.matrix");
        std::fs::write(&lib, "public fn v() -> int { return 1; }\n").unwrap();
        std::fs::write(
            &main,
            "import \"helper_mod\" as h;\nfn main() -> int { return h.v(); }\n",
        )
        .unwrap();
        std::fs::write(
            &bad,
            "fn main() -> int { let x: int = \"oops\"; return x; }\n",
        )
        .unwrap();

        let prev_dir = std::env::var_os("SPID3R_CHECK_CACHE_DIR");
        let prev_off = std::env::var_os("SPID3R_NO_CHECK_CACHE");
        std::env::set_var("SPID3R_CHECK_CACHE_DIR", &cache_dir);
        std::env::remove_var("SPID3R_NO_CHECK_CACHE");

        let main_s = main.to_string_lossy().to_string();
        let bad_s = bad.to_string_lossy().to_string();
        let main_src = std::fs::read_to_string(&main).unwrap();
        let key1 = super::check_cache_key(&main_s, &main_src, false, false, &[]).unwrap();
        assert!(!cache_dir.join(format!("{}.ok", key1)).exists());

        let mut diags = Vec::new();
        let rc = super::check_single_file_collect(
            &main_s,
            false,
            false,
            false,
            false,
            false,
            &[],
            &mut diags,
        )
        .unwrap();
        assert_eq!(rc, super::EXIT_OK);
        assert!(cache_dir.join(format!("{}.ok", key1)).is_file());

        // Cache hit returns EXIT_OK immediately.
        let rc_hit = super::check_single_file_collect(
            &main_s,
            false,
            false,
            false,
            false,
            false,
            &[],
            &mut diags,
        )
        .unwrap();
        assert_eq!(rc_hit, super::EXIT_OK);

        // Transitive import edit changes cache key.
        std::fs::write(&lib, "public fn v() -> int { return 2; }\n").unwrap();
        let key2 = super::check_cache_key(&main_s, &main_src, false, false, &[]).unwrap();
        assert_ne!(key1, key2);

        // Error files are never cached.
        let bad_src = std::fs::read_to_string(&bad).unwrap();
        let bad_key = super::check_cache_key(&bad_s, &bad_src, false, false, &[]).unwrap();
        let bad_rc = super::check_single_file_collect(
            &bad_s,
            true,
            false,
            false,
            false,
            false,
            &[],
            &mut diags,
        )
        .unwrap();
        assert_ne!(bad_rc, super::EXIT_OK);
        assert!(!cache_dir.join(format!("{}.ok", bad_key)).exists());

        // Percentile helper check.
        let durs: Vec<std::time::Duration> = [10, 20, 30, 40, 100]
            .into_iter()
            .map(std::time::Duration::from_millis)
            .collect();
        assert_eq!(
            super::duration_percentile(&durs, 50),
            std::time::Duration::from_millis(30)
        );
        assert_eq!(
            super::duration_percentile(&durs, 95),
            std::time::Duration::from_millis(100)
        );

        match prev_dir {
            Some(v) => std::env::set_var("SPID3R_CHECK_CACHE_DIR", v),
            None => std::env::remove_var("SPID3R_CHECK_CACHE_DIR"),
        }
        match prev_off {
            Some(v) => std::env::set_var("SPID3R_NO_CHECK_CACHE", v),
            None => std::env::remove_var("SPID3R_NO_CHECK_CACHE"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
