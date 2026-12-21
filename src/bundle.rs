//! Application packager and cross-platform bundler for Spid3r.
//!
//! Supports bundling Spid3r scripts and applications for:
//! - WebAssembly / Browser (`--target wasm`): Standalone web directory or single-file HTML.
//! - Desktop (`--target desktop`): Precompiled `.matrixc` bytecode and desktop asset bundles.
//! - Mobile (`--target android`): Complete Android Studio WebView application project.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::diagnostics::{Diagnostic, Phase};
use crate::parser;
use crate::semantic;
use crate::vm::compile_program;

const EMBEDDED_WASM_BYTES: &[u8] = include_bytes!("../web/spid3r.wasm");
const EMBEDDED_JS_SDK: &str = include_str!("../web/spid3r.js");

/// Target platform for bundling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleTarget {
    Wasm,
    Desktop,
    Android,
}

impl BundleTarget {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "wasm" | "wasm32" | "spid3r-wasm" | "web" | "browser" => Ok(BundleTarget::Wasm),
            "desktop" | "windows" | "linux" | "macos" => Ok(BundleTarget::Desktop),
            "android" | "mobile" => Ok(BundleTarget::Android),
            other => Err(format!(
                "unsupported target '{}'; valid targets are 'wasm', 'desktop', 'android'",
                other
            )),
        }
    }
}

/// Output packaging format for `--target desktop` (Phase 4, GUI-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BundleFormat {
    /// Loose directory bundle (`run.bat`/`run.sh` + `.matrixc` + assets).
    #[default]
    Dir,
    /// Standalone single-file executable (Windows `.exe` / Unix ELF / macOS Mach-O).
    Exe,
    /// Windows NSIS installer (`.nsi` script + auto `makensis` if on PATH).
    Nsis,
    /// Windows MSIX Store package (`AppxManifest.xml` + tiles + auto `makeappx`).
    Msix,
    /// Portable `.zip` archive of the standalone executable.
    Zip,
    /// macOS `<ProductName>.app` bundle (`Info.plist`, `AppIcon.icns`, `0o755` binary).
    App,
    /// macOS `.dmg` disk image (via `hdiutil` on macOS hosts).
    Dmg,
    /// Debian/Ubuntu `.deb` binary package (pure-Rust `ar` + `control.tar.gz` + `data.tar.gz`).
    Deb,
    /// Portable Linux `AppDir` (`AppRun` `0o755` + `.desktop` + `hicolor` icons).
    AppDir,
    /// Linux `AppImage` (stages `AppDir` + auto `appimagetool` if on PATH).
    AppImage,
    /// Compressed `.tar.gz` archive of the standalone executable and metadata.
    TarGz,
}

impl BundleFormat {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dir" | "directory" => Ok(BundleFormat::Dir),
            "exe" | "single-file" | "bin" => Ok(BundleFormat::Exe),
            "nsis" => Ok(BundleFormat::Nsis),
            "msix" => Ok(BundleFormat::Msix),
            "zip" => Ok(BundleFormat::Zip),
            "app" => Ok(BundleFormat::App),
            "dmg" => Ok(BundleFormat::Dmg),
            "deb" => Ok(BundleFormat::Deb),
            "appdir" => Ok(BundleFormat::AppDir),
            "appimage" => Ok(BundleFormat::AppImage),
            "tar.gz" | "tgz" | "targz" => Ok(BundleFormat::TarGz),
            other => Err(format!(
                "unsupported format '{}'; valid formats are dir, exe, nsis, msix, zip, app, dmg, deb, appdir, appimage, tar.gz",
                other
            )),
        }
    }
}

/// Options parsed from command-line arguments and `spider.toml` `[app]`.
#[derive(Debug, Clone)]
pub struct BundleOptions {
    pub source_file: PathBuf,
    pub target: BundleTarget,
    pub format: BundleFormat,
    pub html_file: Option<PathBuf>,
    pub assets_dir: Option<PathBuf>,
    pub icon_file: Option<PathBuf>,
    pub stub_path: Option<PathBuf>,
    pub output_path: Option<PathBuf>,
    pub single_file: bool,
    /// Desktop bundles only: copy the Spid3r runtime executable into the
    /// bundle and point the launcher at it, so the app runs on a machine
    /// with no `spid3r` on PATH (B4).
    pub self_contained: bool,
    /// Keep raw `.matrix` source in single-file / Android bundles (default: false, bytecode-only).
    pub keep_source: bool,
    /// Emit PWA `manifest.webmanifest` + icons + service worker for `--target wasm`.
    pub pwa: bool,
    /// Optional product display name (`[app] product_name` or `--name`).
    pub product_name: Option<String>,
    /// Optional reverse-DNS identifier (`[app] identifier` or `--id`).
    pub identifier: Option<String>,
    /// Optional semver version (`[package] version` or `--version`).
    pub version: Option<String>,
    /// Optional desktop/store category (`[app] category`).
    pub category: Option<String>,
    /// Optional copyright string (`[app] copyright`).
    pub copyright: Option<String>,
    /// Optional window defaults from `spider.toml` `[app]`.
    pub app_config: Option<crate::pkg::manifest::AppConfig>,
}

impl BundleOptions {
    /// Construct minimal options for programmatic callers/tests.
    pub fn simple(source_file: PathBuf, target: BundleTarget) -> Self {
        Self {
            source_file,
            target,
            format: BundleFormat::Dir,
            html_file: None,
            assets_dir: None,
            icon_file: None,
            stub_path: None,
            output_path: None,
            single_file: false,
            self_contained: false,
            keep_source: false,
            pwa: false,
            product_name: None,
            identifier: None,
            version: None,
            category: None,
            copyright: None,
            app_config: None,
        }
    }
}

/// Helper to base64 encode byte buffers without external dependencies.
pub fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);

        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }

        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Main entry point for `spid3r bundle`.
pub fn bundle(opts: &BundleOptions) -> Result<PathBuf, Diagnostic> {
    if opts.single_file && !matches!(opts.target, BundleTarget::Wasm | BundleTarget::Desktop) {
        return Err(Diagnostic::new(
            Phase::Usage,
            "--single-file applies only to --target wasm or --target desktop",
        ));
    }
    if opts.self_contained && opts.target != BundleTarget::Desktop {
        return Err(Diagnostic::new(
            Phase::Usage,
            "--self-contained applies only to --target desktop",
        ));
    }
    if opts.format != BundleFormat::Dir && opts.target != BundleTarget::Desktop {
        return Err(Diagnostic::new(
            Phase::Usage,
            "--format applies only to --target desktop",
        ));
    }

    if !opts.source_file.is_file() {
        return Err(Diagnostic::new(
            Phase::Semantic,
            format!("source file '{}' not found", opts.source_file.display()),
        ));
    }

    let src = fs::read_to_string(&opts.source_file).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!(
                "failed to read source '{}': {}",
                opts.source_file.display(),
                e
            ),
        )
    })?;

    // Static verify the script
    let file_id: Arc<str> = Arc::from(opts.source_file.to_string_lossy());
    let program = parser::parse_file(&src, file_id.clone())?;
    let has_main = program.stmts.iter().any(|s| match s {
        crate::ast::Stmt::Fn(f) => f.name.as_deref() == Some("main"),
        _ => false,
    });
    semantic::check_file(&program, has_main, &file_id)?;

    match opts.target {
        BundleTarget::Wasm => bundle_wasm(opts, &src),
        BundleTarget::Desktop => bundle_desktop(opts, &program, &src),
        BundleTarget::Android => bundle_android(opts, &program, &src),
    }
}

// ---------------------------------------------------------------- WASM BUNDLER

fn bundle_wasm(opts: &BundleOptions, src: &str) -> Result<PathBuf, Diagnostic> {
    let stem = opts
        .source_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("app");

    if opts.single_file
        || opts
            .output_path
            .as_ref()
            .map(|p| p.extension().and_then(|e| e.to_str()) == Some("html"))
            .unwrap_or(false)
    {
        let out_html_path = {
            // C-03: a single-file bundle IS an HTML document; without the
            // extension the OS has no reason to open it in a browser and the
            // file renders as text. Respect an explicit extension, append the
            // canonical one when `-o` gave none.
            let p = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{}.html", stem)));
            if p.extension().is_none() {
                PathBuf::from(format!("{}.html", p.to_string_lossy()))
            } else {
                p
            }
        };
        let base64_wasm = base64_encode(EMBEDDED_WASM_BYTES);

        let user_html_custom = if let Some(ref html_p) = opts.html_file {
            fs::read_to_string(html_p).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to read HTML template '{}': {}", html_p.display(), e),
                )
            })?
        } else {
            default_wasm_html_template(stem)
        };

        let single_file_html = format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{}</title>
  <style>
    body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, monospace; margin: 0; padding: 20px; background: #0b0f17; color: #f1f5f9; }}
    h1 {{ color: #38bdf8; font-size: 1.5rem; margin-bottom: 8px; }}
    #terminal {{ background: #05080e; border: 1px solid rgba(255,255,255,0.1); border-radius: 8px; padding: 16px; font-family: monospace; white-space: pre-wrap; min-height: 240px; color: #38bdf8; }}
  </style>
</head>
<body>
  <h1>⚡ Spid3r Standalone Web Bundle</h1>
  <div id="terminal">Initializing Spid3r runtime...</div>

  {}

  <script id="spid3r-source" type="application/spid3r">
{}
  </script>

  <script>
{}
  </script>

  <script>
    (async function() {{
      const term = document.getElementById('terminal');
      try {{
        const b64 = "{}";
        const binStr = atob(b64);
        const len = binStr.length;
        const bytes = new Uint8Array(len);
        for (let i = 0; i < len; i++) {{
          bytes[i] = binStr.charCodeAt(i);
        }}
        const sp = await Spid3r.init(bytes);
        const src = document.getElementById('spid3r-source').textContent.trim();
        const res = sp.eval(src, 'vm');
        term.innerText = res.stdout || (res.ok ? "Program executed cleanly with exit code " + res.exit_code : "Error: " + res.error);
      }} catch (err) {{
        term.innerText = "Fatal execution error: " + err.message;
      }}
    }})();
  </script>
</body>
</html>"#,
            escape_markup(stem),
            user_html_custom,
            // HTML end tags are case-insensitive and tolerate whitespace, so
            // a plain `</script>` replace is not enough to keep the program
            // source inside the <script type="application/spid3r"> element;
            // neutralize every `<` of a closing-tag sequence instead.
            src.replace("</", "<\\/"),
            EMBEDDED_JS_SDK,
            base64_wasm
        );

        // `-o dist/app.html` is the documented invocation, and the directory
        // targets create their output directory — this branch used to write
        // straight to the path, so it failed with "cannot find the path" on a
        // fresh checkout unless `dist/` already existed.
        if let Some(parent) = out_html_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.is_dir() {
                fs::create_dir_all(parent).map_err(|e| {
                    Diagnostic::new(
                        Phase::Semantic,
                        format!("failed to create '{}': {}", parent.display(), e),
                    )
                })?;
            }
        }
        fs::write(&out_html_path, single_file_html).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!(
                    "failed to write HTML bundle '{}': {}",
                    out_html_path.display(),
                    e
                ),
            )
        })?;
        Ok(out_html_path)
    } else {
        let out_dir = opts
            .output_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(format!("{}_web", stem)));
        fs::create_dir_all(&out_dir).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("failed to create output dir '{}': {}", out_dir.display(), e),
            )
        })?;

        // 1. Copy spid3r.wasm
        fs::write(out_dir.join("spid3r.wasm"), EMBEDDED_WASM_BYTES).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("failed to write spid3r.wasm: {}", e),
            )
        })?;

        // 2. Copy spid3r.js
        fs::write(out_dir.join("spid3r.js"), EMBEDDED_JS_SDK).map_err(|e| {
            Diagnostic::new(Phase::Semantic, format!("failed to write spid3r.js: {}", e))
        })?;

        // 3. Copy app source
        fs::write(out_dir.join("app.matrix"), src).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("failed to write app.matrix: {}", e),
            )
        })?;

        // 4. Write index.html (mounts `#spid3r-root` for GUI apps and `#terminal` for console output)
        let product_name = resolved_product_name(opts);
        let pwa_head = if opts.pwa {
            "<link rel=\"manifest\" href=\"manifest.webmanifest\">\n  <meta name=\"theme-color\" content=\"#0b0f17\">"
        } else {
            ""
        };
        let index_html = format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{title}</title>
  {pwa_head}
  <style>
    body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, monospace; margin: 0; padding: 24px; background: #0b0f17; color: #f1f5f9; }}
    h1 {{ color: #38bdf8; font-size: 1.5rem; }}
    #terminal {{ background: #05080e; border: 1px solid rgba(255,255,255,0.1); border-radius: 8px; padding: 16px; font-family: monospace; white-space: pre-wrap; min-height: 120px; color: #38bdf8; margin-top: 16px; }}
  </style>
</head>
<body>
  <div id="spid3r-root"></div>
  <div id="terminal">Loading Spid3r WebAssembly runtime...</div>

  <script src="spid3r.js"></script>
  <script>
    (async function() {{
      const term = document.getElementById('terminal');
      try {{
        const sp = await Spid3r.init("spid3r.wasm");
        const resp = await fetch("app.matrix");
        const code = await resp.text();
        const res = typeof sp.guiStart === "function" ? sp.guiStart(code, "vm") : sp.eval(code, "vm");
        if (document.getElementById('spid3r-root').innerHTML.trim() !== "") {{
          term.style.display = res.stdout ? "block" : "none";
        }}
        term.innerText = res.stdout || (res.ok ? "Program executed cleanly with exit code " + res.exit_code : "Error: " + res.error);
      }} catch (err) {{
        term.innerText = "Fatal execution error: " + err.message;
      }}
    }})();
  </script>
</body>
</html>"#,
            title = escape_markup(&product_name),
            pwa_head = pwa_head,
        );
        fs::write(out_dir.join("index.html"), index_html).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("failed to write index.html: {}", e),
            )
        })?;

        // 5. Optional PWA manifest + icons (`--pwa`)
        if opts.pwa {
            let (rgba, iw, ih) = load_app_icon_rgba(opts)?;
            for sz in [192u32, 512u32] {
                let scaled = crate::icon::resize_rgba_bilinear(&rgba, iw, ih, sz, sz);
                let png = crate::icon::encode_png_rgba(&scaled, sz, sz)
                    .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
                fs::write(out_dir.join(format!("icon-{sz}.png")), png).map_err(|e| {
                    Diagnostic::new(Phase::Semantic, format!("failed to write PWA icon: {}", e))
                })?;
            }
            let webmanifest = format!(
                "{{\n  \"name\": {name},\n  \"short_name\": {name},\n  \"start_url\": \"./index.html\",\n  \"display\": \"standalone\",\n  \"background_color\": \"#0b0f17\",\n  \"theme_color\": \"#0b0f17\",\n  \"icons\": [\n    {{ \"src\": \"icon-192.png\", \"sizes\": \"192x192\", \"type\": \"image/png\" }},\n    {{ \"src\": \"icon-512.png\", \"sizes\": \"512x512\", \"type\": \"image/png\" }}\n  ]\n}}\n",
                name = json_str_lit(&product_name),
            );
            fs::write(out_dir.join("manifest.webmanifest"), webmanifest).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to write manifest.webmanifest: {}", e),
                )
            })?;
        }

        Ok(out_dir)
    }
}

fn default_wasm_html_template(_stem: &str) -> String {
    String::new()
}

/// Escape text interpolated into generated HTML/XML. The source *program* is
/// escaped at its embedding sites; the file stem used to come through raw,
/// which let a POSIX filename containing `<`, `>` or `"` break out of the
/// `<title>` element or the Android `android:label` attribute.
fn escape_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

// ------------------------------------------------------------- DESKTOP BUNDLER

fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_child = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_child)?;
        } else {
            fs::copy(entry.path(), dst_child)?;
        }
    }
    Ok(())
}

fn uses_gui_natives_with_imports(
    program: &crate::ast::Program,
    source_file: &Path,
    module_dirs: &[PathBuf],
) -> bool {
    if uses_gui_natives(program) {
        return true;
    }
    let mut visited = std::collections::HashSet::new();
    if let Ok(canon) = source_file.canonicalize() {
        visited.insert(canon);
    }
    let collect_imports = |prog: &crate::ast::Program| -> Vec<String> {
        prog.stmts
            .iter()
            .filter_map(|s| match s {
                crate::ast::Stmt::Import { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect()
    };
    let mut queue: Vec<(String, Vec<String>)> = vec![(
        source_file.to_string_lossy().to_string(),
        collect_imports(program),
    )];

    while let Some((importer, imports)) = queue.pop() {
        for imp in imports {
            let Ok(resolved) =
                crate::modules::resolve::resolve_module(&importer, &imp, module_dirs)
            else {
                continue;
            };
            let canon = resolved
                .path
                .canonicalize()
                .unwrap_or_else(|_| resolved.path.clone());
            if !visited.insert(canon) {
                continue;
            }
            let Ok(src) = crate::modules::read_module_source(&resolved.path) else {
                continue;
            };
            let resolved_str = resolved.path.to_string_lossy().to_string();
            let file: std::sync::Arc<str> = std::sync::Arc::from(resolved_str.as_str());
            let Ok(mod_prog) = crate::parser::parse_file(&src, file) else {
                continue;
            };
            if uses_gui_natives(&mod_prog) {
                return true;
            }
            let mod_imports = collect_imports(&mod_prog);
            if !mod_imports.is_empty() {
                queue.push((resolved_str, mod_imports));
            }
        }
    }
    false
}

fn uses_gui_natives(program: &crate::ast::Program) -> bool {
    fn check_expr(e: &crate::ast::Expr) -> bool {
        match e {
            crate::ast::Expr::Ident(name, _) => {
                crate::stdlib::GUI_NATIVE_NAMES.contains(&name.as_str())
            }
            crate::ast::Expr::Call { callee, args, .. } => {
                check_expr(callee) || args.iter().any(check_expr)
            }
            crate::ast::Expr::Method { object, args, .. } => {
                check_expr(object) || args.iter().any(check_expr)
            }
            crate::ast::Expr::Unary { expr, .. } => check_expr(expr),
            crate::ast::Expr::Binary { l, r, .. } | crate::ast::Expr::Logical { l, r, .. } => {
                check_expr(l) || check_expr(r)
            }
            crate::ast::Expr::Assign { target, value, .. } => {
                check_expr(target) || check_expr(value)
            }
            crate::ast::Expr::List(items, _) => items.iter().any(check_expr),
            crate::ast::Expr::Index { object, index, .. } => {
                check_expr(object) || check_expr(index)
            }
            crate::ast::Expr::Field { object, .. } => check_expr(object),
            crate::ast::Expr::OptField { object, .. } => check_expr(object),
            crate::ast::Expr::New { args, .. } => args.iter().any(check_expr),
            crate::ast::Expr::Await(expr, _) => check_expr(expr),
            crate::ast::Expr::Spawn { callable, .. } => check_expr(callable),
            crate::ast::Expr::Fn(proto) => check_block(&proto.body),
            crate::ast::Expr::NamedArg { value, .. } => check_expr(value),
            crate::ast::Expr::Propagate(expr, _) => check_expr(expr),
            crate::ast::Expr::SuperCall { args, .. } => args.iter().any(check_expr),
            crate::ast::Expr::If {
                cond, then, els, ..
            } => {
                check_expr(cond)
                    || check_block(then)
                    || els.as_deref().map(check_block).unwrap_or(false)
            }
            crate::ast::Expr::Match {
                scrutinee, arms, ..
            } => {
                check_expr(scrutinee)
                    || arms.iter().any(|arm| {
                        arm.guard.as_ref().map(check_expr).unwrap_or(false)
                            || check_block(&arm.body)
                    })
            }
            crate::ast::Expr::Coalesce { l, r, .. } => check_expr(l) || check_expr(r),
            _ => false,
        }
    }
    fn check_block(b: &crate::ast::Block) -> bool {
        b.stmts.iter().any(check_stmt)
    }
    fn check_stmt(s: &crate::ast::Stmt) -> bool {
        match s {
            crate::ast::Stmt::Expr(e) => check_expr(e),
            crate::ast::Stmt::Let { value: Some(e), .. }
            | crate::ast::Stmt::Const { value: e, .. } => check_expr(e),
            crate::ast::Stmt::LetTuple { value, .. } | crate::ast::Stmt::LetPat { value, .. } => {
                check_expr(value)
            }
            crate::ast::Stmt::Defer { body, .. } => check_stmt(body),
            crate::ast::Stmt::If {
                cond,
                then,
                elifs,
                els,
                ..
            } => {
                check_expr(cond)
                    || check_block(then)
                    || elifs.iter().any(|(c, b)| check_expr(c) || check_block(b))
                    || els.as_deref().map(check_block).unwrap_or(false)
            }
            crate::ast::Stmt::While { cond, body, .. } => check_expr(cond) || check_block(body),
            crate::ast::Stmt::ForIn { iter, body, .. } => check_expr(iter) || check_block(body),
            crate::ast::Stmt::ForC {
                init,
                cond,
                post,
                body,
                ..
            } => check_stmt(init) || check_expr(cond) || check_expr(post) || check_block(body),
            crate::ast::Stmt::Return { value: Some(e), .. } => check_expr(e),
            crate::ast::Stmt::Throw { value, .. } => check_expr(value),
            crate::ast::Stmt::Fn(f) => check_block(&f.body),
            crate::ast::Stmt::Class(c) => c.methods.iter().any(|m| check_block(&m.body)),
            crate::ast::Stmt::Block(b) => check_block(b),
            crate::ast::Stmt::Spawn { callable, .. } => check_expr(callable),
            crate::ast::Stmt::Yield { value, .. } => check_expr(value),
            crate::ast::Stmt::Try {
                body,
                catch,
                finally,
                ..
            } => {
                check_block(body)
                    || catch
                        .as_ref()
                        .map(|c| check_block(&c.body))
                        .unwrap_or(false)
                    || finally.as_deref().map(check_block).unwrap_or(false)
            }
            _ => false,
        }
    }
    program.stmts.iter().any(check_stmt)
}

fn bundle_desktop(
    opts: &BundleOptions,
    program: &crate::ast::Program,
    src: &str,
) -> Result<PathBuf, Diagnostic> {
    let eff_format = if opts.format != BundleFormat::Dir {
        opts.format
    } else if opts.single_file {
        BundleFormat::Exe
    } else {
        BundleFormat::Dir
    };

    if eff_format != BundleFormat::Dir {
        return bundle_desktop_packaged(opts, program, src, eff_format);
    }

    let stem = opts
        .source_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("app");

    let out_dir = opts
        .output_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("{}_desktop", stem)));
    fs::create_dir_all(&out_dir).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!(
                "failed to create desktop bundle dir '{}': {}",
                out_dir.display(),
                e
            ),
        )
    })?;

    // 1. Compile bytecode with all modules embedded
    let dirs = crate::modules::default_module_dirs();
    let (vfunc, _public) =
        compile_program(program, opts.source_file.to_string_lossy().as_ref(), &dirs)?;
    let bytecode_bytes = crate::vm::bytecode::serialize_vmfunc(&vfunc);
    let matrixc_path = out_dir.join(format!("{}.matrixc", stem));
    fs::write(&matrixc_path, bytecode_bytes).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write compiled bytecode: {}", e),
        )
    })?;

    // Also copy the source .matrix file so `spid3r gui` can run it
    let matrix_src_path = out_dir.join(format!("{}.matrix", stem));
    let _ = fs::copy(&opts.source_file, &matrix_src_path);

    // 2. If HTML frontend provided, copy it preserving relative asset structure
    let mut html_arg: Option<String> = None;
    if let Some(ref html_p) = opts.html_file {
        let src_dir = opts.source_file.parent().unwrap_or(Path::new("."));
        // Resolve a relative `--html` beside the source file first — the same
        // base `--embed` uses — then against the working directory, so both
        // `spid3r bundle app.matrix --html ui/index.html` and a run from the
        // page's own folder work. A file found in neither place is an error:
        // the old code skipped it silently and emitted a *console* bundle with
        // no UI at all, which looked like a successful build.
        let resolved = if html_p.is_absolute() {
            html_p.clone()
        } else if src_dir.join(html_p).is_file() {
            src_dir.join(html_p)
        } else if html_p.is_file() {
            html_p.clone()
        } else {
            return Err(Diagnostic::new(
                Phase::Semantic,
                format!(
                    "--html '{}': file not found (looked in '{}' and the working directory)",
                    html_p.display(),
                    if src_dir.as_os_str().is_empty() {
                        ".".to_string()
                    } else {
                        src_dir.display().to_string()
                    }
                ),
            ));
        };
        {
            let html_p = &resolved;
            let rel_path = resolved
                .strip_prefix(src_dir)
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|_| PathBuf::from(resolved.file_name().unwrap_or_default()));

            let rel_parent = rel_path.parent().unwrap_or(Path::new(""));
            if !rel_parent.as_os_str().is_empty() && rel_parent != Path::new(".") {
                let actual_src_parent = html_p.parent().unwrap_or(Path::new("."));
                let dest_parent = out_dir.join(rel_parent);
                if actual_src_parent != dest_parent {
                    copy_dir_all(actual_src_parent, &dest_parent).map_err(|e| {
                        Diagnostic::new(
                            Phase::Semantic,
                            format!(
                                "failed to copy asset directory '{}': {}",
                                actual_src_parent.display(),
                                e
                            ),
                        )
                    })?;
                }
            } else {
                let file_name = html_p.file_name().unwrap_or_default();
                let dest_file = out_dir.join(file_name);
                if html_p != &dest_file {
                    let _ = fs::copy(html_p, &dest_file);
                }
                if let Some(src_parent) = opts.source_file.parent() {
                    let ui_dir = src_parent.join("ui");
                    let dest_ui = out_dir.join("ui");
                    if ui_dir.is_dir() && ui_dir != dest_ui {
                        let _ = copy_dir_all(&ui_dir, &dest_ui);
                    }
                }
            }
            html_arg = Some(rel_path.to_string_lossy().replace('\\', "/"));
        }
    }

    let is_gui =
        html_arg.is_some() || uses_gui_natives_with_imports(program, &opts.source_file, &dirs);

    // B4: `--self-contained` copies the runtime executable next to the app
    // and points the launcher at the local copy, so the bundle runs on a
    // clean machine — no global `spid3r` install required.
    let mut runtime_prefix = String::new();
    if opts.self_contained {
        let exe = std::env::current_exe().map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("cannot locate the spid3r runtime to embed: {}", e),
            )
        })?;
        let runtime_name = if cfg!(target_os = "windows") {
            "spid3r.exe"
        } else {
            "spid3r"
        };
        fs::copy(&exe, out_dir.join(runtime_name)).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!(
                    "failed to copy runtime '{}' into the bundle: {}",
                    exe.display(),
                    e
                ),
            )
        })?;
        runtime_prefix = if cfg!(target_os = "windows") {
            ".\\".to_string()
        } else {
            "./".to_string()
        };
    }

    // 3. Write native platform launcher scripts
    // SEC-L1 (audit fix): reject line breaks / NUL in stem and --html path and
    // quote/escape properly so launcher scripts cannot execute injected shell
    // or batch commands.
    validate_launcher_arg(stem, "source file stem")?;
    if let Some(ref h) = html_arg {
        validate_launcher_arg(h, "--html path")?;
    }
    if is_gui {
        #[cfg(target_os = "windows")]
        let html_bat = html_arg
            .as_ref()
            .map(|h| format!(" --html \"{}\"", bat_quote(h)))
            .unwrap_or_default();
        #[cfg(not(target_os = "windows"))]
        let html_sh = html_arg
            .as_ref()
            .map(|h| format!(" --html {}", sh_quote(h)))
            .unwrap_or_default();
        #[cfg(target_os = "windows")]
        {
            // No `pause` for a GUI launcher: the console only exists to show
            // startup errors while the window runs, and holding it open for a
            // keypress after the window closes is noise. A console app keeps
            // it, so a double-clicked run.bat does not vanish with the output.
            let bat = format!(
                "@echo off\r\nsetlocal DisableDelayedExpansion\r\n{}spid3r gui \"{}\"{}\r\n",
                runtime_prefix,
                bat_quote(&format!("{}.matrix", stem)),
                html_bat
            );
            fs::write(out_dir.join("run.bat"), bat).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write run.bat: {}", e))
            })?;
        }
        #[cfg(not(target_os = "windows"))]
        {
            let sh = format!(
                "#!/bin/sh\n{}spid3r gui {}{}\n",
                runtime_prefix,
                sh_quote(&format!("{}.matrix", stem)),
                html_sh
            );
            let sh_path = out_dir.join("run.sh");
            fs::write(&sh_path, sh).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write run.sh: {}", e))
            })?;
            set_executable_mode(&sh_path);
        }
    } else {
        #[cfg(target_os = "windows")]
        {
            let bat = format!(
                "@echo off\r\nsetlocal DisableDelayedExpansion\r\n{}spid3r exec \"{}\"\r\npause\r\n",
                runtime_prefix,
                bat_quote(&format!("{}.matrixc", stem))
            );
            fs::write(out_dir.join("run.bat"), bat).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write run.bat: {}", e))
            })?;
        }
        #[cfg(not(target_os = "windows"))]
        {
            let sh = format!(
                "#!/bin/sh\n{}spid3r exec {}\n",
                runtime_prefix,
                sh_quote(&format!("{}.matrixc", stem))
            );
            let sh_path = out_dir.join("run.sh");
            fs::write(&sh_path, sh).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write run.sh: {}", e))
            })?;
            set_executable_mode(&sh_path);
        }
    }

    Ok(out_dir)
}

#[cfg(unix)]
fn set_executable_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o755);
        let _ = fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
fn set_executable_mode(_path: &Path) {}

/// Resolve the `spid3r-gui` runner stub binary for single-file / native OS packaging.
fn find_gui_stub(explicit: Option<&Path>) -> Result<PathBuf, Diagnostic> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(Diagnostic::new(
            Phase::Usage,
            format!("--stub '{}' does not exist or is not a file", p.display()),
        ));
    }
    if let Ok(env_p) = std::env::var("SPID3R_GUI_STUB") {
        let p = PathBuf::from(env_p);
        if p.is_file() {
            return Ok(p);
        }
    }
    let stub_name = if cfg!(windows) {
        "spid3r-gui.exe"
    } else {
        "spid3r-gui"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(stub_name);
            if sibling.is_file() {
                return Ok(sibling);
            }
            // Cargo integration tests live under `target/debug/deps/`.
            if let Some(parent) = dir.parent() {
                let up = parent.join(stub_name);
                if up.is_file() {
                    return Ok(up);
                }
            }
        }
    }
    for rel in [
        format!("target/release/{stub_name}"),
        format!("target/debug/{stub_name}"),
    ] {
        let p = PathBuf::from(rel);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(Diagnostic::new(
        Phase::Semantic,
        format!(
            "cannot locate '{}' runner stub (build it with `cargo build --release --no-default-features --features gui,tls --bin spid3r-gui` or pass `--stub <path>`)",
            stub_name
        ),
    ))
}

fn load_app_icon_rgba(opts: &BundleOptions) -> Result<(Vec<u8>, u32, u32), Diagnostic> {
    if let Some(ref ic) = opts.icon_file {
        let src_dir = opts.source_file.parent().unwrap_or(Path::new("."));
        let resolved = if ic.is_absolute() || ic.is_file() {
            ic.clone()
        } else if src_dir.join(ic).is_file() {
            src_dir.join(ic)
        } else {
            return Err(Diagnostic::new(
                Phase::Semantic,
                format!("--icon '{}': file not found", ic.display()),
            ));
        };
        let bytes = fs::read(&resolved).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("failed to read icon '{}': {}", resolved.display(), e),
            )
        })?;
        return crate::icon::decode_icon_bytes(&bytes).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("invalid icon '{}': {}", resolved.display(), e),
            )
        });
    }
    Ok(crate::icon::generate_default_icon_rgba(256))
}

fn collect_dir_entries(
    root: &Path,
    prefix: &str,
    entries: &mut Vec<crate::native::payload::Entry>,
) -> Result<(), Diagnostic> {
    let mut read_entries: Vec<PathBuf> = fs::read_dir(root)
        .map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("failed to read directory '{}': {}", root.display(), e),
            )
        })?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    read_entries.sort();
    for path in read_entries {
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let rel = if prefix.is_empty() {
            fname.to_string()
        } else {
            format!("{}/{}", prefix, fname)
        };
        if path.is_dir() {
            collect_dir_entries(&path, &rel, entries)?;
        } else if path.is_file() {
            let bytes = fs::read(&path).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to read asset '{}': {}", path.display(), e),
                )
            })?;
            entries.push((rel, bytes));
        }
    }
    Ok(())
}

fn resolved_product_name(opts: &BundleOptions) -> String {
    if let Some(ref n) = opts.product_name {
        if !n.trim().is_empty() {
            return n.trim().to_string();
        }
    }
    if let Some(ref cfg) = opts.app_config {
        if let Some(ref n) = cfg.product_name {
            if !n.trim().is_empty() {
                return n.trim().to_string();
            }
        }
    }
    opts.source_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Spid3rApp")
        .to_string()
}

fn resolved_identifier(opts: &BundleOptions, product_name: &str) -> String {
    if let Some(ref id) = opts.identifier {
        if !id.trim().is_empty() {
            return id.trim().to_string();
        }
    }
    if let Some(ref cfg) = opts.app_config {
        if let Some(ref id) = cfg.identifier {
            if !id.trim().is_empty() {
                return id.trim().to_string();
            }
        }
    }
    let slug: String = product_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    format!(
        "com.spid3r.{}",
        if slug.is_empty() {
            "app"
        } else {
            slug.as_str()
        }
    )
}

fn resolved_version(opts: &BundleOptions) -> String {
    opts.version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("1.0.0")
        .to_string()
}

fn resolved_copyright(opts: &BundleOptions, product_name: &str) -> String {
    if let Some(ref c) = opts.copyright {
        if !c.trim().is_empty() {
            return c.trim().to_string();
        }
    }
    if let Some(ref cfg) = opts.app_config {
        if let Some(ref c) = cfg.copyright {
            if !c.trim().is_empty() {
                return c.trim().to_string();
            }
        }
    }
    format!("Copyright (c) {}", product_name)
}

fn resolved_category(opts: &BundleOptions) -> String {
    if let Some(ref c) = opts.category {
        if !c.trim().is_empty() {
            return c.trim().to_string();
        }
    }
    if let Some(ref cfg) = opts.app_config {
        if let Some(ref c) = cfg.category {
            if !c.trim().is_empty() {
                return c.trim().to_string();
            }
        }
    }
    "Utility".to_string()
}

fn json_str_lit(s: &str) -> String {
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

fn build_app_meta_json(
    opts: &BundleOptions,
    product_name: &str,
    identifier: &str,
    icon_entry: Option<&str>,
) -> Vec<u8> {
    let mut fields: Vec<String> = Vec::new();
    fields.push(format!("\"product_name\":{}", json_str_lit(product_name)));
    fields.push(format!("\"identifier\":{}", json_str_lit(identifier)));
    if let Some(ic) = icon_entry {
        fields.push(format!("\"icon_entry\":{}", json_str_lit(ic)));
    }
    if let Some(ref cfg) = opts.app_config {
        if let Some(w) = cfg.width {
            fields.push(format!("\"width\":{}", w));
        }
        if let Some(h) = cfg.height {
            fields.push(format!("\"height\":{}", h));
        }
        if let Some(mw) = cfg.min_width {
            fields.push(format!("\"min_width\":{}", mw));
        }
        if let Some(mh) = cfg.min_height {
            fields.push(format!("\"min_height\":{}", mh));
        }
        if let Some(r) = cfg.resizable {
            fields.push(format!("\"resizable\":{}", r));
        }
        if let Some(d) = cfg.decorations {
            fields.push(format!("\"decorations\":{}", d));
        }
        if let Some(ref t) = cfg.theme {
            fields.push(format!("\"theme\":{}", json_str_lit(t)));
        }
        if let Some(p) = cfg.persist {
            fields.push(format!("\"persist\":{}", p));
        }
    }
    format!("{{{}}}", fields.join(",")).into_bytes()
}

/// Build the single-file standalone binary at `out_bin` (compiled `.matrixc`
/// bytecode + `app_meta.json` + assets + icon, cloned `spid3r-gui` stub,
/// Windows PE resource patching when PE, `0o755` on Unix, appended payload).
fn build_single_file_binary(
    opts: &BundleOptions,
    program: &crate::ast::Program,
    src: &str,
    out_bin: &Path,
    icon_rgba: &([u8; 0], &[u8], u32, u32),
) -> Result<(), Diagnostic> {
    let _ = icon_rgba.0;
    let (rgba, iw, ih) = (icon_rgba.1, icon_rgba.2, icon_rgba.3);
    let product_name = resolved_product_name(opts);
    let identifier = resolved_identifier(opts, &product_name);
    let version = resolved_version(opts);
    let copyright = resolved_copyright(opts, &product_name);

    let dirs = crate::modules::default_module_dirs();
    let (vfunc, _public) =
        compile_program(program, opts.source_file.to_string_lossy().as_ref(), &dirs)?;
    let bytecode_bytes = crate::vm::bytecode::serialize_vmfunc(&vfunc);

    let mut entries: Vec<crate::native::payload::Entry> = Vec::new();
    entries.push(("main.matrixc".to_string(), bytecode_bytes));
    if opts.keep_source {
        entries.push(("main.matrix".to_string(), src.as_bytes().to_vec()));
    }

    // Embedded window icon (PNG in memory so `spid3r-gui` never needs temp files).
    let win_icon_rgba = crate::icon::resize_rgba_bilinear(rgba, iw, ih, 64, 64);
    let win_icon_png = crate::icon::encode_png_rgba(&win_icon_rgba, 64, 64)
        .map_err(|e| Diagnostic::new(Phase::Semantic, format!("icon encode failed: {}", e)))?;
    entries.push(("__spid3r_icon.png".to_string(), win_icon_png));

    let meta_json =
        build_app_meta_json(opts, &product_name, &identifier, Some("__spid3r_icon.png"));
    entries.push(("app_meta.json".to_string(), meta_json));

    // HTML entry + assets directory
    let src_dir = opts.source_file.parent().unwrap_or(Path::new("."));
    let mut seen_names: std::collections::HashSet<String> =
        entries.iter().map(|(k, _)| k.clone()).collect();

    if let Some(ref html_p) = opts.html_file {
        let resolved = if html_p.is_absolute() {
            html_p.clone()
        } else if src_dir.join(html_p).is_file() {
            src_dir.join(html_p)
        } else if html_p.is_file() {
            html_p.clone()
        } else {
            return Err(Diagnostic::new(
                Phase::Semantic,
                format!("--html '{}': file not found", html_p.display()),
            ));
        };
        let html_bytes = fs::read(&resolved).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("failed to read --html '{}': {}", resolved.display(), e),
            )
        })?;
        // Normalize main HTML entry to `ui/index.html` if not already inside a subdir,
        // or preserve relative path under `ui/`.
        let rel = resolved
            .strip_prefix(src_dir)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| "ui/index.html".to_string());
        if seen_names.insert(rel.clone()) {
            entries.push((rel.clone(), html_bytes));
        }
        // Also bundle sibling assets if the HTML sits in a subdirectory (e.g. `ui/`).
        if let Some(html_parent) = resolved.parent() {
            if html_parent != src_dir && html_parent.is_dir() {
                let rel_prefix = html_parent
                    .strip_prefix(src_dir)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|| "ui".to_string());
                let mut dir_entries = Vec::new();
                collect_dir_entries(html_parent, &rel_prefix, &mut dir_entries)?;
                for (k, v) in dir_entries {
                    if seen_names.insert(k.clone()) {
                        entries.push((k, v));
                    }
                }
            }
        }
    }

    if let Some(ref assets) = opts.assets_dir {
        let resolved = if assets.is_absolute() || assets.is_dir() {
            assets.clone()
        } else if src_dir.join(assets).is_dir() {
            src_dir.join(assets)
        } else {
            return Err(Diagnostic::new(
                Phase::Semantic,
                format!("--assets '{}': directory not found", assets.display()),
            ));
        };
        let prefix = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("assets");
        let mut dir_entries = Vec::new();
        collect_dir_entries(&resolved, prefix, &mut dir_entries)?;
        for (k, v) in dir_entries {
            if seen_names.insert(k.clone()) {
                entries.push((k, v));
            }
        }
    }

    let stub = find_gui_stub(opts.stub_path.as_deref())?;
    let mut stub_bytes = fs::read(&stub).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to read GUI stub '{}': {}", stub.display(), e),
        )
    })?;

    // Pure-Rust Windows PE resource patching (BEFORE appending SPID3R-PAYLOAD!).
    if stub_bytes.starts_with(b"MZ") {
        let mut icon_pngs = Vec::with_capacity(crate::icon::WINDOWS_ICO_SIZES.len());
        for &sz in crate::icon::WINDOWS_ICO_SIZES {
            let r = crate::icon::resize_rgba_bilinear(rgba, iw, ih, sz, sz);
            let p = crate::icon::encode_png_rgba(&r, sz, sz).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("icon encode failed: {}", e))
            })?;
            icon_pngs.push((sz, p));
        }
        let orig_fname = out_bin
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("app.exe")
            .to_string();
        let spec = crate::bundle_fmt::PeResourceSpec {
            icon_pngs,
            product_name: product_name.clone(),
            file_description: product_name.clone(),
            original_filename: orig_fname,
            version: version.clone(),
            copyright: copyright.clone(),
        };
        // Only patch if the stub is a valid PE image with room for a `.spres` section
        // (real compiled Windows PE executables always have room in header padding).
        if let Ok(patched) = crate::bundle_fmt::patch_pe_resources(&stub_bytes, &spec) {
            stub_bytes = patched;
        }
    }

    if let Some(parent) = out_bin.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to create '{}': {}", parent.display(), e),
                )
            })?;
        }
    }
    fs::write(out_bin, &stub_bytes).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write '{}': {}", out_bin.display(), e),
        )
    })?;
    set_executable_mode(out_bin);

    // Append payload (signed Ed25519 v2 when SPID3R_PAYLOAD_SIGN_KEY / SPID3R_SIGN_KEY is set).
    let sign_key_env = std::env::var("SPID3R_PAYLOAD_SIGN_KEY")
        .ok()
        .or_else(|| std::env::var("SPID3R_SIGN_KEY").ok())
        .filter(|s| !s.trim().is_empty());
    if let Some(raw_key) = sign_key_env {
        let seed = crate::native::payload::parse_seed_hex(&raw_key, "SPID3R_PAYLOAD_SIGN_KEY")
            .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
        crate::native::payload::append_signed(out_bin, &entries, &seed)
            .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
    } else {
        crate::native::payload::append(out_bin, &entries)
            .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
    }

    Ok(())
}

fn slug_filename(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "spid3r-app".to_string()
    } else {
        trimmed.to_string()
    }
}

fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn bundle_desktop_packaged(
    opts: &BundleOptions,
    program: &crate::ast::Program,
    src: &str,
    format: BundleFormat,
) -> Result<PathBuf, Diagnostic> {
    let product_name = resolved_product_name(opts);
    let identifier = resolved_identifier(opts, &product_name);
    let version = resolved_version(opts);
    let copyright = resolved_copyright(opts, &product_name);
    let category = resolved_category(opts);
    let slug = slug_filename(&product_name);
    let deb_pkg = crate::bundle_fmt::debian_package_name(&product_name);
    let (rgba, iw, ih) = load_app_icon_rgba(opts)?;

    match format {
        BundleFormat::Dir => unreachable!(),

        // ---- Standalone single-file executable (`--single-file` / `--format exe`)
        BundleFormat::Exe => {
            let out_bin = opts.output_path.clone().unwrap_or_else(|| {
                if cfg!(windows) {
                    PathBuf::from(format!("{slug}.exe"))
                } else {
                    PathBuf::from(&slug)
                }
            });
            build_single_file_binary(opts, program, src, &out_bin, &([], &rgba, iw, ih))?;
            Ok(out_bin)
        }

        // ---- Windows Portable ZIP (`--format zip`)
        BundleFormat::Zip => {
            let out_zip = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{slug}-{version}.zip")));
            let tmp_dir =
                std::env::temp_dir().join(format!("spid3r_zip_{}_{}", std::process::id(), slug));
            let _ = fs::create_dir_all(&tmp_dir);
            let exe_name = if cfg!(windows) {
                format!("{slug}.exe")
            } else {
                slug.clone()
            };
            let exe_path = tmp_dir.join(&exe_name);
            build_single_file_binary(opts, program, src, &exe_path, &([], &rgba, iw, ih))?;
            let exe_bytes = fs::read(&exe_path).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to read staged binary: {}", e),
                )
            })?;
            let _ = fs::remove_dir_all(&tmp_dir);
            let zip_bytes =
                crate::stdlib::compress::zip_create(&[crate::stdlib::compress::ZipEntry {
                    name: exe_name,
                    data: exe_bytes,
                }])
                .map_err(|e| Diagnostic::new(Phase::Semantic, format!("zip failed: {}", e)))?;
            if let Some(p) = out_zip.parent() {
                if !p.as_os_str().is_empty() {
                    let _ = fs::create_dir_all(p);
                }
            }
            fs::write(&out_zip, zip_bytes).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to write '{}': {}", out_zip.display(), e),
                )
            })?;
            Ok(out_zip)
        }

        // ---- Windows NSIS installer (`--format nsis`)
        BundleFormat::Nsis => {
            let stage_dir = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{slug}_nsis")));
            fs::create_dir_all(&stage_dir).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to create '{}': {}", stage_dir.display(), e),
                )
            })?;
            let exe_name = format!("{slug}.exe");
            let exe_path = stage_dir.join(&exe_name);
            build_single_file_binary(opts, program, src, &exe_path, &([], &rgba, iw, ih))?;

            let ico_bytes =
                crate::icon::encode_ico_multi(&rgba, iw, ih, crate::icon::WINDOWS_ICO_SIZES)
                    .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
            fs::write(stage_dir.join(format!("{slug}.ico")), ico_bytes).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write .ico: {}", e))
            })?;

            let setup_exe = format!("{slug}-Setup-{version}.exe");
            let nsi = format!(
                "; Auto-generated by `spid3r bundle --format nsis`\r\n\
                 Unicode True\r\n\
                 !define APP_NAME \"{name}\"\r\n\
                 !define APP_VERSION \"{ver}\"\r\n\
                 !define APP_EXE \"{exe}\"\r\n\
                 !define APP_ID \"{id}\"\r\n\
                 Name \"${{APP_NAME}} ${{APP_VERSION}}\"\r\n\
                 OutFile \"{setup}\"\r\n\
                 InstallDir \"$LOCALAPPDATA\\Programs\\{slug}\"\r\n\
                 RequestExecutionLevel user\r\n\
                 Icon \"{slug}.ico\"\r\n\
                 SetCompressor /SOLID lzma\r\n\r\n\
                 Page directory\r\n\
                 Page instfiles\r\n\
                 UninstPage confirm\r\n\
                 UninstPage instfiles\r\n\r\n\
                 Section \"Install\"\r\n\
                   SetOutPath \"$INSTDIR\"\r\n\
                   File \"${{APP_EXE}}\"\r\n\
                   File \"{slug}.ico\"\r\n\
                   WriteUninstaller \"$INSTDIR\\Uninstall.exe\"\r\n\
                   CreateDirectory \"$SMPROGRAMS\\${{APP_NAME}}\"\r\n\
                   CreateShortcut \"$SMPROGRAMS\\${{APP_NAME}}\\${{APP_NAME}}.lnk\" \"$INSTDIR\\${{APP_EXE}}\" \"\" \"$INSTDIR\\{slug}.ico\"\r\n\
                   CreateShortcut \"$DESKTOP\\${{APP_NAME}}.lnk\" \"$INSTDIR\\${{APP_EXE}}\" \"\" \"$INSTDIR\\{slug}.ico\"\r\n\
                   WriteRegStr HKCU \"Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\${{APP_ID}}\" \"DisplayName\" \"${{APP_NAME}}\"\r\n\
                   WriteRegStr HKCU \"Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\${{APP_ID}}\" \"DisplayVersion\" \"${{APP_VERSION}}\"\r\n\
                   WriteRegStr HKCU \"Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\${{APP_ID}}\" \"UninstallString\" '\"$INSTDIR\\Uninstall.exe\"'\r\n\
                 SectionEnd\r\n\r\n\
                 Section \"Uninstall\"\r\n\
                   Delete \"$INSTDIR\\${{APP_EXE}}\"\r\n\
                   Delete \"$INSTDIR\\{slug}.ico\"\r\n\
                   Delete \"$INSTDIR\\Uninstall.exe\"\r\n\
                   RMDir \"$INSTDIR\"\r\n\
                   Delete \"$SMPROGRAMS\\${{APP_NAME}}\\${{APP_NAME}}.lnk\"\r\n\
                   RMDir \"$SMPROGRAMS\\${{APP_NAME}}\"\r\n\
                   Delete \"$DESKTOP\\${{APP_NAME}}.lnk\"\r\n\
                   DeleteRegKey HKCU \"Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\${{APP_ID}}\"\r\n\
                 SectionEnd\r\n",
                name = product_name.replace('"', ""),
                ver = version.replace('"', ""),
                exe = exe_name,
                id = identifier.replace('"', ""),
                setup = setup_exe,
                slug = slug,
            );
            let nsi_path = stage_dir.join(format!("{slug}.nsi"));
            fs::write(&nsi_path, nsi).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write .nsi: {}", e))
            })?;

            if let Some(makensis) = find_on_path(&["makensis.exe", "makensis"]) {
                let status = std::process::Command::new(makensis)
                    .arg("/V2")
                    .arg(&nsi_path)
                    .current_dir(&stage_dir)
                    .status();
                if let Ok(st) = status {
                    if st.success() {
                        let built = stage_dir.join(&setup_exe);
                        if built.is_file() {
                            return Ok(built);
                        }
                    }
                }
            }
            Ok(stage_dir)
        }

        // ---- Windows MSIX Store package (`--format msix`)
        BundleFormat::Msix => {
            let stage_dir = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{slug}_msix")));
            let assets_dir = stage_dir.join("Assets");
            fs::create_dir_all(&assets_dir).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to create '{}': {}", assets_dir.display(), e),
                )
            })?;
            let exe_name = format!("{slug}.exe");
            let exe_path = stage_dir.join(&exe_name);
            build_single_file_binary(opts, program, src, &exe_path, &([], &rgba, iw, ih))?;

            for (tile_name, tw, th) in [
                ("Square44x44Logo.png", 44u32, 44u32),
                ("Square150x150Logo.png", 150, 150),
                ("StoreLogo.png", 50, 50),
                ("Wide310x150Logo.png", 310, 150),
            ] {
                let scaled = crate::icon::resize_rgba_bilinear(&rgba, iw, ih, tw, th);
                let png = crate::icon::encode_png_rgba(&scaled, tw, th)
                    .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
                fs::write(assets_dir.join(tile_name), png).map_err(|e| {
                    Diagnostic::new(Phase::Semantic, format!("failed to write tile: {}", e))
                })?;
            }

            let four_ver = {
                let core = version.split('-').next().unwrap_or("1.0.0");
                let p: Vec<&str> = core.split('.').collect();
                format!(
                    "{}.{}.{}.0",
                    p.first().copied().unwrap_or("1"),
                    p.get(1).copied().unwrap_or("0"),
                    p.get(2).copied().unwrap_or("0")
                )
            };
            let xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
         xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
         xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
         IgnorableNamespaces="uap rescap">
  <Identity Name="{id}" Publisher="CN=Spid3rApp" Version="{ver}" ProcessorArchitecture="x64" />
  <Properties>
    <DisplayName>{name}</DisplayName>
    <PublisherDisplayName>{name}</PublisherDisplayName>
    <Logo>Assets\StoreLogo.png</Logo>
  </Properties>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.19041.0" MaxVersionTested="10.0.26100.0" />
  </Dependencies>
  <Resources>
    <Resource Language="en-us" />
  </Resources>
  <Applications>
    <Application Id="App" Executable="{exe}" EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements DisplayName="{name}" Description="{name}" BackgroundColor="transparent"
                          Square150x150Logo="Assets\Square150x150Logo.png"
                          Square44x44Logo="Assets\Square44x44Logo.png">
        <uap:DefaultTile Wide310x150Logo="Assets\Wide310x150Logo.png" />
      </uap:VisualElements>
    </Application>
  </Applications>
  <Capabilities>
    <rescap:Capability Name="runFullTrust" />
  </Capabilities>
</Package>
"#,
                id = escape_markup(&identifier),
                ver = four_ver,
                name = escape_markup(&product_name),
                exe = escape_markup(&exe_name),
            );
            fs::write(stage_dir.join("AppxManifest.xml"), xml).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to write AppxManifest.xml: {}", e),
                )
            })?;

            if let Some(makeappx) = find_on_path(&["makeappx.exe", "makeappx"]) {
                let out_msix = stage_dir
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join(format!("{slug}-{version}.msix"));
                let status = std::process::Command::new(makeappx)
                    .args(["pack", "/o", "/d"])
                    .arg(&stage_dir)
                    .arg("/p")
                    .arg(&out_msix)
                    .status();
                if let Ok(st) = status {
                    if st.success() && out_msix.is_file() {
                        return Ok(out_msix);
                    }
                }
            }
            Ok(stage_dir)
        }

        // ---- macOS `.app` bundle (`--format app`)
        BundleFormat::App => {
            let app_dir = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{product_name}.app")));
            build_macos_app_bundle(
                opts,
                program,
                src,
                &app_dir,
                &product_name,
                &identifier,
                &version,
                &copyright,
                &category,
                &slug,
                (&rgba, iw, ih),
            )?;
            Ok(app_dir)
        }

        // ---- macOS `.dmg` disk image (`--format dmg`)
        BundleFormat::Dmg => {
            if !cfg!(target_os = "macos") {
                return Err(Diagnostic::new(
                    Phase::Semantic,
                    "--format dmg requires macOS `hdiutil` (use --format app or --format tar.gz on non-macOS hosts)",
                ));
            }
            let out_dmg = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{slug}-{version}.dmg")));
            let stage_dir =
                std::env::temp_dir().join(format!("spid3r_dmg_{}_{}", std::process::id(), slug));
            let _ = fs::remove_dir_all(&stage_dir);
            let app_dir = stage_dir.join(format!("{product_name}.app"));
            build_macos_app_bundle(
                opts,
                program,
                src,
                &app_dir,
                &product_name,
                &identifier,
                &version,
                &copyright,
                &category,
                &slug,
                (&rgba, iw, ih),
            )?;
            let status = std::process::Command::new("hdiutil")
                .args(["create", "-volname", &product_name, "-srcfolder"])
                .arg(&stage_dir)
                .args(["-ov", "-format", "UDZO"])
                .arg(&out_dmg)
                .status()
                .map_err(|e| {
                    Diagnostic::new(Phase::Semantic, format!("failed to run hdiutil: {}", e))
                })?;
            let _ = fs::remove_dir_all(&stage_dir);
            if !status.success() {
                return Err(Diagnostic::new(
                    Phase::Semantic,
                    "hdiutil failed to create .dmg image",
                ));
            }
            Ok(out_dmg)
        }

        // ---- Linux `.deb` package (`--format deb`, pure Rust)
        BundleFormat::Deb => {
            let arch = match std::env::consts::ARCH {
                "aarch64" => "arm64",
                _ => "amd64",
            };
            let out_deb = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{deb_pkg}_{version}_{arch}.deb")));
            let tmp_dir =
                std::env::temp_dir().join(format!("spid3r_deb_{}_{}", std::process::id(), deb_pkg));
            let _ = fs::create_dir_all(&tmp_dir);
            let bin_path = tmp_dir.join(&deb_pkg);
            build_single_file_binary(opts, program, src, &bin_path, &([], &rgba, iw, ih))?;
            let bin_bytes = fs::read(&bin_path).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to read staged binary: {}", e),
                )
            })?;
            let _ = fs::remove_dir_all(&tmp_dir);

            let desktop = build_desktop_entry(&product_name, &deb_pkg, &deb_pkg, &category);
            let mut data_entries = vec![
                crate::bundle_fmt::TarEntry {
                    path: "./".to_string(),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                },
                crate::bundle_fmt::TarEntry {
                    path: "./usr/".to_string(),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                },
                crate::bundle_fmt::TarEntry {
                    path: "./usr/bin/".to_string(),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                },
                crate::bundle_fmt::TarEntry {
                    path: format!("./usr/bin/{deb_pkg}"),
                    mode: 0o755,
                    data: bin_bytes,
                    is_dir: false,
                },
                crate::bundle_fmt::TarEntry {
                    path: "./usr/share/".to_string(),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                },
                crate::bundle_fmt::TarEntry {
                    path: "./usr/share/applications/".to_string(),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                },
                crate::bundle_fmt::TarEntry {
                    path: format!("./usr/share/applications/{identifier}.desktop"),
                    mode: 0o644,
                    data: desktop.into_bytes(),
                    is_dir: false,
                },
                crate::bundle_fmt::TarEntry {
                    path: "./usr/share/icons/".to_string(),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                },
                crate::bundle_fmt::TarEntry {
                    path: "./usr/share/icons/hicolor/".to_string(),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                },
            ];
            for &sz in crate::icon::LINUX_HICOLOR_SIZES {
                let scaled = crate::icon::resize_rgba_bilinear(&rgba, iw, ih, sz, sz);
                let png = crate::icon::encode_png_rgba(&scaled, sz, sz)
                    .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
                data_entries.push(crate::bundle_fmt::TarEntry {
                    path: format!("./usr/share/icons/hicolor/{sz}x{sz}/"),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                });
                data_entries.push(crate::bundle_fmt::TarEntry {
                    path: format!("./usr/share/icons/hicolor/{sz}x{sz}/apps/"),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                });
                data_entries.push(crate::bundle_fmt::TarEntry {
                    path: format!("./usr/share/icons/hicolor/{sz}x{sz}/apps/{deb_pkg}.png"),
                    mode: 0o644,
                    data: png,
                    is_dir: false,
                });
            }

            let deb_bytes = crate::bundle_fmt::build_deb(&crate::bundle_fmt::DebSpec {
                package_name: deb_pkg,
                version: version.clone(),
                arch: arch.to_string(),
                maintainer: format!("{} <noreply@spid3r.local>", product_name),
                description: format!("{} (Spid3r desktop application)", product_name),
                section: "utils".to_string(),
                data_entries,
            })
            .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;

            if let Some(p) = out_deb.parent() {
                if !p.as_os_str().is_empty() {
                    let _ = fs::create_dir_all(p);
                }
            }
            fs::write(&out_deb, deb_bytes).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to write '{}': {}", out_deb.display(), e),
                )
            })?;
            Ok(out_deb)
        }

        // ---- Linux AppDir / AppImage (`--format appdir` | `--format appimage`)
        BundleFormat::AppDir | BundleFormat::AppImage => {
            let appdir = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{product_name}.AppDir")));
            let bin_dir = appdir.join("usr").join("bin");
            let icons_root = appdir
                .join("usr")
                .join("share")
                .join("icons")
                .join("hicolor");
            fs::create_dir_all(&bin_dir).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to create '{}': {}", bin_dir.display(), e),
                )
            })?;
            let bin_path = bin_dir.join(&deb_pkg);
            build_single_file_binary(opts, program, src, &bin_path, &([], &rgba, iw, ih))?;

            let apprun = format!(
                "#!/bin/sh\nHERE=\"$(dirname \"$(readlink -f \"$0\")\")\"\nexec \"$HERE/usr/bin/{deb_pkg}\" \"$@\"\n"
            );
            let apprun_path = appdir.join("AppRun");
            fs::write(&apprun_path, apprun).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write AppRun: {}", e))
            })?;
            set_executable_mode(&apprun_path);

            let desktop = build_desktop_entry(&product_name, &deb_pkg, &deb_pkg, &category);
            fs::write(appdir.join(format!("{deb_pkg}.desktop")), &desktop).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write .desktop: {}", e))
            })?;

            let icon256_rgba = crate::icon::resize_rgba_bilinear(&rgba, iw, ih, 256, 256);
            let icon256_png = crate::icon::encode_png_rgba(&icon256_rgba, 256, 256)
                .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
            fs::write(appdir.join(format!("{deb_pkg}.png")), &icon256_png).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to write AppDir icon: {}", e),
                )
            })?;
            fs::write(appdir.join(".DirIcon"), &icon256_png).map_err(|e| {
                Diagnostic::new(Phase::Semantic, format!("failed to write .DirIcon: {}", e))
            })?;
            crate::icon::emit_hicolor_icons(&rgba, iw, ih, &icons_root, &deb_pkg)
                .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;

            if format == BundleFormat::AppImage {
                if let Some(tool) = find_on_path(&["appimagetool", "appimagetool-x86_64.AppImage"])
                {
                    let out_img = appdir
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join(format!("{slug}-{version}.AppImage"));
                    let status = std::process::Command::new(tool)
                        .arg(&appdir)
                        .arg(&out_img)
                        .status();
                    if let Ok(st) = status {
                        if st.success() && out_img.is_file() {
                            return Ok(out_img);
                        }
                    }
                }
            }
            Ok(appdir)
        }

        // ---- Cross-platform `.tar.gz` (`--format tar.gz`)
        BundleFormat::TarGz => {
            let out_tgz = opts
                .output_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("{slug}-{version}.tar.gz")));
            let tmp_dir =
                std::env::temp_dir().join(format!("spid3r_tgz_{}_{}", std::process::id(), slug));
            let _ = fs::create_dir_all(&tmp_dir);
            let bin_path = tmp_dir.join(&deb_pkg);
            build_single_file_binary(opts, program, src, &bin_path, &([], &rgba, iw, ih))?;
            let bin_bytes = fs::read(&bin_path).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to read staged binary: {}", e),
                )
            })?;
            let _ = fs::remove_dir_all(&tmp_dir);

            let desktop = build_desktop_entry(&product_name, &deb_pkg, &deb_pkg, &category);
            let icon_rgba_128 = crate::icon::resize_rgba_bilinear(&rgba, iw, ih, 128, 128);
            let icon_png_128 = crate::icon::encode_png_rgba(&icon_rgba_128, 128, 128)
                .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;

            let root = format!("{slug}-{version}");
            let tgz = crate::bundle_fmt::build_tar_gz(&[
                crate::bundle_fmt::TarEntry {
                    path: format!("{root}/"),
                    mode: 0o755,
                    data: Vec::new(),
                    is_dir: true,
                },
                crate::bundle_fmt::TarEntry {
                    path: format!("{root}/{deb_pkg}"),
                    mode: 0o755,
                    data: bin_bytes,
                    is_dir: false,
                },
                crate::bundle_fmt::TarEntry {
                    path: format!("{root}/{deb_pkg}.desktop"),
                    mode: 0o644,
                    data: desktop.into_bytes(),
                    is_dir: false,
                },
                crate::bundle_fmt::TarEntry {
                    path: format!("{root}/{deb_pkg}.png"),
                    mode: 0o644,
                    data: icon_png_128,
                    is_dir: false,
                },
            ])
            .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;

            if let Some(p) = out_tgz.parent() {
                if !p.as_os_str().is_empty() {
                    let _ = fs::create_dir_all(p);
                }
            }
            fs::write(&out_tgz, tgz).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to write '{}': {}", out_tgz.display(), e),
                )
            })?;
            Ok(out_tgz)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_macos_app_bundle(
    opts: &BundleOptions,
    program: &crate::ast::Program,
    src: &str,
    app_dir: &Path,
    product_name: &str,
    identifier: &str,
    version: &str,
    copyright: &str,
    category: &str,
    exec_name: &str,
    icon: (&[u8], u32, u32),
) -> Result<(), Diagnostic> {
    let contents = app_dir.join("Contents");
    let macos_dir = contents.join("MacOS");
    let resources_dir = contents.join("Resources");
    fs::create_dir_all(&macos_dir).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to create '{}': {}", macos_dir.display(), e),
        )
    })?;
    fs::create_dir_all(&resources_dir).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to create '{}': {}", resources_dir.display(), e),
        )
    })?;

    let bin_path = macos_dir.join(exec_name);
    build_single_file_binary(opts, program, src, &bin_path, &([], icon.0, icon.1, icon.2))?;

    let icns = crate::icon::encode_icns(icon.0, icon.1, icon.2)
        .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;
    fs::write(resources_dir.join("AppIcon.icns"), icns).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write AppIcon.icns: {}", e),
        )
    })?;

    let mac_cat = format!(
        "public.app-category.{}",
        category.to_ascii_lowercase().replace(' ', "-")
    );
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>{name}</string>
  <key>CFBundleDisplayName</key>
  <string>{name}</string>
  <key>CFBundleIdentifier</key>
  <string>{id}</string>
  <key>CFBundleVersion</key>
  <string>{ver}</string>
  <key>CFBundleShortVersionString</key>
  <string>{ver}</string>
  <key>CFBundleExecutable</key>
  <string>{exec}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>LSApplicationCategoryType</key>
  <string>{cat}</string>
  <key>NSHumanReadableCopyright</key>
  <string>{copy}</string>
</dict>
</plist>
"#,
        name = escape_markup(product_name),
        id = escape_markup(identifier),
        ver = escape_markup(version),
        exec = escape_markup(exec_name),
        cat = escape_markup(&mac_cat),
        copy = escape_markup(copyright),
    );
    fs::write(contents.join("Info.plist"), plist).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write Info.plist: {}", e),
        )
    })?;

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("codesign")
            .args(["--force", "--deep", "-s", "-"])
            .arg(app_dir)
            .status();
    }
    Ok(())
}

fn build_desktop_entry(name: &str, exec: &str, icon: &str, category: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={name}\n\
         Exec={exec}\n\
         Icon={icon}\n\
         Terminal=false\n\
         Categories={category};\n",
        name = name.replace(['\r', '\n'], " "),
        exec = exec.replace(['\r', '\n'], ""),
        icon = icon.replace(['\r', '\n'], ""),
        category = category.replace(['\r', '\n'], ""),
    )
}

fn validate_launcher_arg(s: &str, label: &str) -> Result<(), Diagnostic> {
    if s.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
        return Err(Diagnostic::new(
            Phase::Semantic,
            format!(
                "bundle: {} contains control characters (CR/LF/NUL) unsafe for launcher scripts",
                label
            ),
        ));
    }
    Ok(())
}

/// POSIX-sh single-quote: inside single quotes every byte is literal except
/// `'` itself, spelled `'\''`.
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// cmd.exe + Windows `CommandLineToArgvW` double-quoted-argument escaping:
/// - `%%` for `%` so `%VAR%` cannot expand at run time.
/// - `2*k` backslashes + `""` for `k` backslashes followed by `"` so cmd.exe
///   keeps every character inside quotes (paired toggle) AND `CommandLineToArgvW`
///   / Rust's Windows argv parser cannot treat `\"` as an escaped quote that
///   splits the argument.
/// - `2*k` backslashes for `k` trailing backslashes so a final `\` cannot
///   escape the surrounding closing `"`.
///
/// Paired with `setlocal DisableDelayedExpansion` in `run.bat` so `!VAR!`
/// stays literal even if delayed expansion is enabled in the caller's shell.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn bat_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut backslashes = 0usize;
    for c in s.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 {
                    out.push('\\');
                }
                backslashes = 0;
                out.push_str("\"\"");
            }
            '%' => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push_str("%%");
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(other);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out
}

// ------------------------------------------------------------- ANDROID BUNDLER

fn bundle_android(
    opts: &BundleOptions,
    program: &crate::ast::Program,
    src: &str,
) -> Result<PathBuf, Diagnostic> {
    let stem = opts
        .source_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("app");
    let product_name = resolved_product_name(opts);
    let version = resolved_version(opts);

    let raw_name = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect::<String>();
    let is_jvm_kw = matches!(
        raw_name.as_str(),
        "abstract"
            | "as"
            | "assert"
            | "boolean"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "class"
            | "const"
            | "continue"
            | "default"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "extends"
            | "false"
            | "final"
            | "finally"
            | "float"
            | "for"
            | "fun"
            | "goto"
            | "if"
            | "implements"
            | "import"
            | "in"
            | "instanceof"
            | "int"
            | "interface"
            | "is"
            | "long"
            | "native"
            | "new"
            | "null"
            | "object"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "short"
            | "static"
            | "strictfp"
            | "super"
            | "switch"
            | "synchronized"
            | "this"
            | "throw"
            | "throws"
            | "transient"
            | "true"
            | "try"
            | "typealias"
            | "typeof"
            | "val"
            | "var"
            | "void"
            | "volatile"
            | "when"
            | "while"
    );
    let app_name = if raw_name.is_empty()
        || is_jvm_kw
        || raw_name
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
    {
        format!("app{}", raw_name)
    } else {
        raw_name
    };
    let out_dir = opts
        .output_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("{}_android", stem)));
    let main_dir = out_dir.join("app").join("src").join("main");
    let assets_dir = main_dir.join("assets");
    let res_dir = main_dir.join("res");
    let java_dir = main_dir
        .join("java")
        .join("com")
        .join("spid3r")
        .join(&app_name);

    fs::create_dir_all(&assets_dir).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to create android assets dir: {}", e),
        )
    })?;
    fs::create_dir_all(&java_dir).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to create android java dir: {}", e),
        )
    })?;

    // 1. Compile bytecode (`app.matrixc`) — no raw `.matrix` source shipped unless `--keep-source`.
    let dirs = crate::modules::default_module_dirs();
    let (vfunc, _public) =
        compile_program(program, opts.source_file.to_string_lossy().as_ref(), &dirs)?;
    let bytecode_bytes = crate::vm::bytecode::serialize_vmfunc(&vfunc);
    fs::write(assets_dir.join("app.matrixc"), &bytecode_bytes).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write app.matrixc: {}", e),
        )
    })?;
    if opts.keep_source {
        fs::write(assets_dir.join("app.matrix"), src).map_err(|e| {
            Diagnostic::new(
                Phase::Semantic,
                format!("failed to write app.matrix: {}", e),
            )
        })?;
    }

    // 2. Copy spid3r.wasm & spid3r.js + optional custom `ui/` assets
    fs::write(assets_dir.join("spid3r.wasm"), EMBEDDED_WASM_BYTES).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write spid3r.wasm: {}", e),
        )
    })?;
    fs::write(assets_dir.join("spid3r.js"), EMBEDDED_JS_SDK).map_err(|e| {
        Diagnostic::new(Phase::Semantic, format!("failed to write spid3r.js: {}", e))
    })?;

    let src_dir = opts.source_file.parent().unwrap_or(Path::new("."));
    if let Some(ref custom_assets) = opts.assets_dir {
        let resolved = if custom_assets.is_absolute() || custom_assets.is_dir() {
            custom_assets.clone()
        } else {
            src_dir.join(custom_assets)
        };
        if resolved.is_dir() {
            let dest = assets_dir.join(
                resolved
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("ui"),
            );
            copy_dir_all(&resolved, &dest).map_err(|e| {
                Diagnostic::new(
                    Phase::Semantic,
                    format!("failed to copy android assets: {}", e),
                )
            })?;
        }
    }

    // 3. Generate `mipmap-*` launcher icons
    let (rgba, iw, ih) = load_app_icon_rgba(opts)?;
    crate::icon::emit_android_mipmaps(&rgba, iw, ih, &res_dir)
        .map_err(|e| Diagnostic::new(Phase::Semantic, e))?;

    // 4. Write index.html (boots `app.matrixc` directly via `sp.guiStartBytecode(...)` + WebView bridge)
    let custom_body = if let Some(ref html_p) = opts.html_file {
        let resolved = if html_p.is_absolute() || html_p.is_file() {
            html_p.clone()
        } else {
            src_dir.join(html_p)
        };
        if resolved.is_file() {
            fs::read_to_string(&resolved).unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let index_html = format!(
        r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{title}</title>
  <style>
    body {{ background: #0b0f17; color: #f1f5f9; font-family: sans-serif; padding: 16px; margin: 0; }}
    pre {{ background: #05080e; border: 1px solid rgba(255,255,255,0.1); border-radius: 8px; padding: 12px; font-family: monospace; white-space: pre-wrap; color: #38bdf8; }}
  </style>
</head>
<body>
  <div id="spid3r-root">{custom_body}</div>
  <pre id="output">Loading Spid3r runtime...</pre>
  <script src="spid3r.js"></script>
  <script>
    (async function() {{
      const out = document.getElementById('output');
      try {{
        const sp = await Spid3r.init("spid3r.wasm");
        const resp = await fetch("app.matrixc");
        const buf = new Uint8Array(await resp.arrayBuffer());
        const res = sp.guiStartBytecode(buf);
        if (document.getElementById('spid3r-root').innerHTML.trim() !== "") {{
          out.style.display = res.stdout ? "block" : "none";
        }}
        out.innerText = res.stdout || (res.ok ? "Success (exit code " + res.exit_code + ")" : "Error: " + res.error);
      }} catch (err) {{
        out.innerText = "Fatal: " + err.message;
      }}
    }})();
  </script>
</body>
</html>"#,
        title = escape_markup(&product_name),
        custom_body = custom_body,
    );
    fs::write(assets_dir.join("index.html"), index_html).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write android index.html: {}", e),
        )
    })?;

    // 5. AndroidManifest.xml (wires generated `@mipmap/ic_launcher` icon)
    let manifest = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android"
    package="com.spid3r.{app_name}">
    <uses-permission android:name="android.permission.INTERNET" />
    <application
        android:allowBackup="true"
        android:icon="@mipmap/ic_launcher"
        android:label="{label}"
        android:theme="@android:style/Theme.NoTitleBar.Fullscreen">
        <activity
            android:name=".MainActivity"
            android:exported="true">
            <intent-filter>
                <action android:name="android.intent.action.MAIN" />
                <category android:name="android.intent.category.LAUNCHER" />
            </intent-filter>
        </activity>
    </application>
</manifest>"#,
        app_name = app_name,
        label = escape_markup(&product_name)
    );
    fs::write(main_dir.join("AndroidManifest.xml"), manifest).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write AndroidManifest.xml: {}", e),
        )
    })?;

    // 6. MainActivity.kt (with WebView JS bridge + local asset serving)
    let kt = format!(
        r#"package com.spid3r.{app_name}

import android.annotation.SuppressLint
import android.app.Activity
import android.os.Bundle
import android.webkit.JavascriptInterface
import android.webkit.WebView
import android.webkit.WebViewClient

class MainActivity : Activity() {{
    class Spid3rAndroidBridge {{
        @JavascriptInterface
        fun platform(): String = "android"
    }}

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {{
        super.onCreate(savedInstanceState)
        val webView = WebView(this)
        webView.settings.javaScriptEnabled = true
        webView.settings.allowFileAccess = true
        webView.settings.allowFileAccessFromFileURLs = true
        webView.settings.allowUniversalAccessFromFileURLs = true
        webView.settings.domStorageEnabled = true
        webView.addJavascriptInterface(Spid3rAndroidBridge(), "Spid3rAndroid")
        webView.webViewClient = WebViewClient()
        webView.loadUrl("file:///android_asset/index.html")
        setContentView(webView)
    }}
}}"#,
        app_name = app_name
    );
    fs::write(java_dir.join("MainActivity.kt"), kt).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write MainActivity.kt: {}", e),
        )
    })?;

    // 7. `settings.gradle.kts` + `app/build.gradle.kts`
    let settings_gradle = format!(
        "pluginManagement {{\n    repositories {{\n        google()\n        mavenCentral()\n        gradlePluginPortal()\n    }}\n}}\n\
         dependencyResolutionManagement {{\n    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)\n    repositories {{\n        google()\n        mavenCentral()\n    }}\n}}\n\
         rootProject.name = {name}\ninclude(\":app\")\n",
        name = json_str_lit(&product_name),
    );
    fs::write(out_dir.join("settings.gradle.kts"), settings_gradle).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write settings.gradle.kts: {}", e),
        )
    })?;

    let gradle = format!(
        r#"plugins {{
    id("com.android.application") version "8.2.0"
    id("org.jetbrains.kotlin.android") version "1.9.20"
}}

android {{
    namespace = "com.spid3r.{app_name}"
    compileSdk = 34

    defaultConfig {{
        applicationId = "com.spid3r.{app_name}"
        minSdk = 24
        targetSdk = 34
        versionCode = 1
        versionName = "{ver}"
    }}
}}
"#,
        app_name = app_name,
        ver = version.replace('"', ""),
    );
    fs::write(out_dir.join("app").join("build.gradle.kts"), gradle).map_err(|e| {
        Diagnostic::new(
            Phase::Semantic,
            format!("failed to write build.gradle.kts: {}", e),
        )
    })?;

    Ok(out_dir)
}

#[cfg(test)]
mod launcher_quote_tests {
    use super::*;

    #[test]
    fn sh_and_bat_quoting_neutralizes_injection() {
        assert_eq!(sh_quote("app.matrix"), "'app.matrix'");
        assert_eq!(
            sh_quote(r#"a";rm -rf ~;'$(id)'"#),
            r#"'a";rm -rf ~;'\''$(id)'\'''"#
        );
        assert_eq!(
            bat_quote("%USERPROFILE%\"&calc"),
            "%%USERPROFILE%%\"\"&calc"
        );
        // Backslashes before quotes and at end of string must be doubled so
        // CommandLineToArgvW / Rust argv parsing cannot split arguments on `\"`
        // or swallow the closing quote on a trailing `\`.
        assert_eq!(bat_quote(r#"a\" --evil"#), r#"a\\"" --evil"#);
        assert_eq!(bat_quote(r#"a\\""#), r#"a\\\\"""#);
        assert_eq!(bat_quote(r#"trail\"#), r#"trail\\"#);
        assert_eq!(bat_quote(r#"a\b\c"#), r#"a\b\c"#);
        assert_eq!(bat_quote(r#"\"%VAR%\"#), r#"\\""%%VAR%%\\"#);
        assert_eq!(bat_quote("!PATH!"), "!PATH!");
        assert!(validate_launcher_arg("normal_app", "stem").is_ok());
        assert!(validate_launcher_arg("bad\ncalc", "stem").is_err());
        assert!(validate_launcher_arg("bad\rcalc", "stem").is_err());
        assert!(validate_launcher_arg("bad\0arg", "stem").is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_run_bat_disables_delayed_expansion_and_quotes_safely() {
        let dir = std::env::temp_dir().join(format!(
            "spid3r_bundle_bat_sec_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src = dir.join("app!PATH!.matrix");
        fs::write(&src, "fn main() { return 0; }\n").unwrap();
        let html = dir.join("page!TEMP!.html");
        fs::write(&html, "<html></html>").unwrap();

        let out_console = dir.join("out_console");
        let mut o_console = BundleOptions::simple(src.clone(), BundleTarget::Desktop);
        o_console.output_path = Some(out_console.clone());
        bundle(&o_console).unwrap();
        let console_bat = fs::read_to_string(out_console.join("run.bat")).unwrap();
        assert!(
            console_bat.contains("setlocal DisableDelayedExpansion\r\n"),
            "{console_bat}"
        );

        let out_gui = dir.join("out_gui");
        let mut o_gui = BundleOptions::simple(src, BundleTarget::Desktop);
        o_gui.html_file = Some(html);
        o_gui.output_path = Some(out_gui.clone());
        bundle(&o_gui).unwrap();
        let gui_bat = fs::read_to_string(out_gui.join("run.bat")).unwrap();
        assert!(
            gui_bat.contains("setlocal DisableDelayedExpansion\r\n"),
            "{gui_bat}"
        );

        // Verify cmd.exe with delayed expansion forced ON (/V:ON) preserves
        // `!PATH!`, `%USERPROFILE%`, and `\"` without expanding or splitting.
        let check_bat = dir.join("check_args.bat");
        let a1 = bat_quote(r#"a\" --evil"#);
        let a2 = bat_quote(r#"a\"&echo PWNED"#);
        let a3 = bat_quote("!PATH!");
        let a4 = bat_quote("%USERPROFILE%");
        let a5 = bat_quote(r#"trail\"#);
        let script = format!(
            "@echo off\r\nsetlocal DisableDelayedExpansion\r\nfor %%A in (\"{a1}\" \"{a2}\" \"{a3}\" \"{a4}\" \"{a5}\") do echo [%%~A]\r\n"
        );
        fs::write(&check_bat, script).unwrap();
        let output = std::process::Command::new("cmd")
            .args(["/V:ON", "/C", check_bat.to_str().unwrap()])
            .output()
            .expect("run cmd.exe");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.contains("PWNED\r\n"), "command injected: {stdout}");
        assert!(
            stdout.contains("[!PATH!]"),
            "delayed expansion leaked PATH: {stdout}"
        );
        assert!(
            stdout.contains("[%USERPROFILE%]"),
            "percent expansion leaked USERPROFILE: {stdout}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundle_target_parse_accepts_spid3r_wasm_aliases() {
        for alias in ["wasm", "wasm32", "spid3r-wasm", "web", "browser", "WASM32"] {
            assert_eq!(BundleTarget::parse(alias), Ok(BundleTarget::Wasm));
        }
        assert!(BundleTarget::parse("invalid-target").is_err());
    }

    #[test]
    fn desktop_single_file_and_native_packagers_emit_valid_artifacts() {
        let dir = std::env::temp_dir().join(format!("spid3r_p4_packagers_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src = dir.join("notes.matrix");
        fs::write(
            &src,
            "fn main() -> int {\n    println(\"ok\");\n    return 0;\n}\n",
        )
        .unwrap();
        let stub = dir.join("fake_stub.bin");
        fs::write(&stub, b"STUB-BIN-PAYLOAD-TEST").unwrap();

        let make_opts = |fmt: BundleFormat, out: PathBuf| {
            let mut o = BundleOptions::simple(src.clone(), BundleTarget::Desktop);
            o.format = fmt;
            o.stub_path = Some(stub.clone());
            o.output_path = Some(out);
            o.product_name = Some("Acme Notes".to_string());
            o.identifier = Some("com.acme.notes".to_string());
            o.version = Some("2.1.0".to_string());
            o
        };

        // 1. Single-file executable: bytecode-only (no raw .matrix unless --keep-source) + app_meta.json + icon
        let exe_out = bundle(&make_opts(BundleFormat::Exe, dir.join("AcmeNotes.bin")))
            .expect("single-file exe");
        assert!(exe_out.is_file());
        let entries = crate::native::payload::read(&exe_out)
            .expect("read payload")
            .expect("has payload");
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"main.matrixc"), "entries: {:?}", names);
        assert!(names.contains(&"app_meta.json"), "entries: {:?}", names);
        assert!(names.contains(&"__spid3r_icon.png"), "entries: {:?}", names);
        assert!(
            !names.contains(&"main.matrix"),
            "source leaked without --keep-source"
        );

        // 2. macOS .app bundle
        let app_out =
            bundle(&make_opts(BundleFormat::App, dir.join("AcmeNotes.app"))).expect("macos .app");
        assert!(app_out.join("Contents/Info.plist").is_file());
        assert!(app_out.join("Contents/Resources/AppIcon.icns").is_file());
        let plist = fs::read_to_string(app_out.join("Contents/Info.plist")).unwrap();
        assert!(plist.contains("<string>com.acme.notes</string>"));
        assert!(plist.contains("<string>2.1.0</string>"));
        let icns = fs::read(app_out.join("Contents/Resources/AppIcon.icns")).unwrap();
        assert!(icns.starts_with(b"icns"));

        // 3. Linux .deb package
        let deb_out =
            bundle(&make_opts(BundleFormat::Deb, dir.join("acme.deb"))).expect("linux .deb");
        let deb_bytes = fs::read(&deb_out).unwrap();
        assert!(deb_bytes.starts_with(b"!<arch>\n"));
        assert!(deb_bytes.windows(13).any(|w| w == b"debian-binary"));

        // 4. Linux AppDir
        let appdir_out = bundle(&make_opts(BundleFormat::AppDir, dir.join("Acme.AppDir")))
            .expect("linux AppDir");
        assert!(appdir_out.join("AppRun").is_file());
        assert!(appdir_out.join(".DirIcon").is_file());
        assert!(appdir_out.join("acme-notes.desktop").is_file());
        assert!(appdir_out
            .join("usr/share/icons/hicolor/256x256/apps/acme-notes.png")
            .is_file());

        // 5. Portable .zip and .tar.gz
        let zip_out = bundle(&make_opts(BundleFormat::Zip, dir.join("acme.zip"))).expect("zip");
        let zip_bytes = fs::read(&zip_out).unwrap();
        assert!(zip_bytes.starts_with(b"PK\x03\x04"));
        let tgz_out =
            bundle(&make_opts(BundleFormat::TarGz, dir.join("acme.tar.gz"))).expect("tar.gz");
        let tgz_bytes = fs::read(&tgz_out).unwrap();
        assert!(tgz_bytes.starts_with(&[0x1F, 0x8B]));

        // 6. Windows NSIS & MSIX staging (note: if makensis/makeappx exist on PATH they produce final installer too)
        let nsis_dir = dir.join("nsis_stage");
        let nsis_out = bundle(&make_opts(BundleFormat::Nsis, nsis_dir.clone())).expect("nsis");
        assert!(nsis_out.exists());
        assert!(nsis_dir.join("Acme-Notes.nsi").is_file());
        assert!(nsis_dir.join("Acme-Notes.ico").is_file());

        let msix_dir = dir.join("msix_stage");
        let msix_out = bundle(&make_opts(BundleFormat::Msix, msix_dir.clone())).expect("msix");
        assert!(msix_out.exists());
        assert!(msix_dir.join("AppxManifest.xml").is_file());
        assert!(msix_dir.join("Assets/Square150x150Logo.png").is_file());

        // 7. Web PWA (`--target wasm --pwa`)
        let mut pwa_opts = BundleOptions::simple(src.clone(), BundleTarget::Wasm);
        pwa_opts.pwa = true;
        pwa_opts.product_name = Some("Acme Notes".to_string());
        pwa_opts.output_path = Some(dir.join("web_pwa"));
        let pwa_out = bundle(&pwa_opts).expect("wasm pwa");
        assert!(pwa_out.join("manifest.webmanifest").is_file());
        assert!(pwa_out.join("icon-192.png").is_file());
        assert!(pwa_out.join("icon-512.png").is_file());
        let pwa_html = fs::read_to_string(pwa_out.join("index.html")).unwrap();
        assert!(pwa_html.contains("id=\"spid3r-root\""));
        assert!(pwa_html.contains("manifest.webmanifest"));

        // 8. Android bytecode + mipmap + settings.gradle.kts (`--target android`)
        let mut and_opts = BundleOptions::simple(src.clone(), BundleTarget::Android);
        and_opts.product_name = Some("Acme Notes".to_string());
        and_opts.version = Some("2.1.0".to_string());
        and_opts.output_path = Some(dir.join("android_out"));
        let and_out = bundle(&and_opts).expect("android");
        assert!(and_out.join("settings.gradle.kts").is_file());
        assert!(and_out.join("app/src/main/assets/app.matrixc").is_file());
        assert!(
            !and_out.join("app/src/main/assets/app.matrix").exists(),
            "Android bundle must ship bytecode only unless --keep-source"
        );
        assert!(and_out
            .join("app/src/main/res/mipmap-xxxhdpi/ic_launcher.png")
            .is_file());
        let kt =
            fs::read_to_string(and_out.join("app/src/main/java/com/spid3r/notes/MainActivity.kt"))
                .unwrap();
        assert!(kt.contains("Spid3rAndroid"));

        let _ = fs::remove_dir_all(&dir);
    }
}
