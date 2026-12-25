//! `spid3r.ini` — the centralized runtime configuration.
//!
//! Spid3r's centralized runtime configuration: `spid3r.ini`. One file, one
//! schema, one loader. Values resolve in a fixed order so an operator can always say
//! which layer won:
//!
//! 1. compiled defaults (`schema::DEFAULTS`)
//! 2. the INI file (`spid3r.ini`)
//! 3. the `[env.<name>]` section matching `SPID3R_ENV` (or `[spid3r] env`)
//! 4. process environment variables (`SPID3R_<KEY>`)
//!
//! The parser is a self-contained INI reader, not a TOML reader: comments
//! (`;` and `#`), `key = value`, `[section]`, quoted strings, and inline
//! `key.subkey` dotted names inside a section. No third-party crates.
//!
//! Reload happens only when explicitly asked: `spid3r config reload` or
//! `SIGHUP` on Unix. Unknown keys are kept and reported by `validate`; they
//! never abort a run.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::SystemTime;

pub mod schema;

use schema::{known_key, ProjectScope, DEFAULTS};

/// Hard size cap (256 KiB) for auto-discovered project-root `spid3r.ini` overlays.
const PROJECT_INI_MAX_BYTES: u64 = 256 * 1024;
/// Maximum upward directories walked when locating a `spider.toml` + `spid3r.ini` root.
const PROJECT_INI_MAX_DEPTH: usize = 8;

static CLI_PIN: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
static PROJECT_ANCHOR: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
static DISABLE_PROJECT_INI: AtomicBool = AtomicBool::new(false);

fn cli_pin_slot() -> &'static RwLock<Option<PathBuf>> {
    CLI_PIN.get_or_init(|| RwLock::new(None))
}

fn project_anchor_slot() -> &'static RwLock<Option<PathBuf>> {
    PROJECT_ANCHOR.get_or_init(|| RwLock::new(None))
}

/// Set an explicit CLI host config pin (`-c <path>` / `--config <path>`).
/// Takes precedence over `SPID3R_INI` and grants full 49-key host authority.
pub fn set_cli_pin(path: PathBuf) {
    let mut g = cli_pin_slot().write().unwrap_or_else(|e| e.into_inner());
    *g = Some(path);
}

/// Return the active CLI host config pin, if set.
pub fn cli_pinned_path() -> Option<PathBuf> {
    cli_pin_slot()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Disable or re-enable Layer-3 project-root `spid3r.ini` auto-discovery.
pub fn set_disable_project_ini(disabled: bool) {
    DISABLE_PROJECT_INI.store(disabled, Ordering::Release);
}

/// True when project-root `spid3r.ini` auto-discovery is disabled via flag,
/// sandbox/untrusted mode, or `SPID3R_NO_PROJECT_INI`.
pub fn project_ini_disabled() -> bool {
    if DISABLE_PROJECT_INI.load(Ordering::Acquire) {
        return true;
    }
    if let Ok(v) = std::env::var("SPID3R_NO_PROJECT_INI") {
        return schema::parse_bool(&v);
    }
    false
}

/// Set the file or directory anchor used to locate an enclosing project-root
/// `spid3r.ini` overlay (for example, the script passed to `spid3r run`).
pub fn set_project_anchor(path: PathBuf) {
    let mut g = project_anchor_slot()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *g = Some(path);
}

/// Return the configured project anchor, if any.
pub fn project_anchor() -> Option<PathBuf> {
    project_anchor_slot()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// A parsed INI document: `section -> key -> raw string`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IniDoc {
    /// `""` is the implicit top section (keys before any `[section]`).
    pub sections: BTreeMap<String, BTreeMap<String, String>>,
}

impl IniDoc {
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections.get(section)?.get(key).map(String::as_str)
    }

    pub fn set(&mut self, section: &str, key: &str, value: &str) {
        self.sections
            .entry(section.to_string())
            .or_default()
            .insert(key.to_string(), value.to_string());
    }

    /// Dotted `section.key` lookup (`agent.bind`).
    pub fn get_dotted(&self, dotted: &str) -> Option<&str> {
        let (sec, key) = split_dotted(dotted)?;
        self.get(sec, key)
    }

    /// Every known key as `section.key -> raw`, plus unknown keys.
    pub fn flatten(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (sec, keys) in &self.sections {
            for (k, v) in keys {
                if sec.is_empty() {
                    out.insert(k.clone(), v.clone());
                } else {
                    out.insert(format!("{}.{}", sec, k), v.clone());
                }
            }
        }
        out
    }
}

fn split_dotted(dotted: &str) -> Option<(&str, &str)> {
    let i = dotted.find('.')?;
    Some((&dotted[..i], &dotted[i + 1..]))
}

/// Parse INI text. Returns the document and a list of parse problems
/// (duplicate-ish leftovers, missing `=`, unclosed quotes). Parsing never
/// fails hard: a malformed line is skipped and reported.
pub fn parse_ini(text: &str) -> (IniDoc, Vec<String>) {
    let mut doc = IniDoc::default();
    let mut problems = Vec::new();
    let mut section = String::new();
    // Strip a UTF-8 BOM: Notepad and many Windows editors write one by
    // default, and it would otherwise glue onto the first section header
    // ("\u{feff}[agent]") and silently discard the whole first section.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (lineno, raw) in text.lines().enumerate() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let Some(end) = line.find(']') else {
                problems.push(format!("line {}: unclosed section header", lineno + 1));
                continue;
            };
            let name = line[1..end].trim();
            if name.is_empty() {
                problems.push(format!("line {}: empty section name", lineno + 1));
                continue;
            }
            section = name.to_string();
            doc.sections.entry(section.clone()).or_default();
            continue;
        }
        let Some(eq) = line.find('=') else {
            problems.push(format!("line {}: expected key = value", lineno + 1));
            continue;
        };
        let key = line[..eq].trim();
        let mut val = line[eq + 1..].trim();
        if key.is_empty() {
            problems.push(format!("line {}: empty key", lineno + 1));
            continue;
        }
        if val.len() >= 2
            && ((val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\'')))
        {
            val = &val[1..val.len() - 1];
        }
        doc.sections
            .entry(section.clone())
            .or_default()
            .insert(key.to_string(), unescape_ini(val));
    }
    (doc, problems)
}

fn strip_comment(line: &str) -> &str {
    // A `;` or `#` that is not inside quotes starts a comment.
    // Backslash-escaped quotes inside `"..."` stay inside the literal.
    let bytes = line.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match in_quote {
            Some(b'"') if b == b'\\' && i + 1 < bytes.len() => {
                i += 2;
                continue;
            }
            Some(q) if b == q => in_quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => in_quote = Some(b),
            None if b == b';' || b == b'#' => return &line[..i],
            None => {}
        }
        i += 1;
    }
    line
}

fn unescape_ini(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn escape_ini(s: &str) -> String {
    let needs_quotes = s.is_empty()
        || s.trim() != s
        || s.contains(';')
        || s.contains('#')
        || s.contains('"')
        || (s.starts_with('\'') && s.ends_with('\''));
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            '"' if needs_quotes => out.push_str("\\\""),
            _ => out.push(c),
        }
    }
    if needs_quotes {
        format!("\"{}\"", out)
    } else {
        out
    }
}

/// Serialize an INI document back to text, preserving section order.
pub fn write_ini(doc: &IniDoc) -> String {
    let mut out = String::new();
    for (sec, keys) in &doc.sections {
        if !sec.is_empty() {
            out.push_str(&format!("[{}]\n", sec));
        }
        for (k, v) in keys {
            out.push_str(&format!("{} = {}\n", k, escape_ini(v)));
        }
        out.push('\n');
    }
    out
}

/// Where we look for trusted **Host** `spid3r.ini` files, in order. The first
/// hit wins; the rest are reported by `search_path()` for `spid3r config path`.
///
/// The current working directory is intentionally excluded from host-config
/// search so an untrusted repository can never supply `HostOnly` keys
/// (`[paths]`, `[packages]`, `[logging]`, `[cache]`, `modules.path`,
/// `errors.log_file`, `spid3r.env`). Safe project-level overrides and monotonic
/// tighten-only restrictions load separately in Layer 3 via
/// [`discover_project_ini`]. Opt into full host authority for a local file
/// explicitly with `spid3r -c ./spid3r.ini` or `SPID3R_INI=./spid3r.ini`.
pub fn candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = pinned_path() {
        out.push(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("spid3r.ini"));
        }
    }
    if let Some(dir) = config_dir() {
        out.push(dir.join("spid3r.ini"));
    }
    out
}

/// The path selected for reading or writing configuration. An explicit pin is
/// always authoritative (`-c` / `--config` first, then `SPID3R_INI`); otherwise
/// select the first existing candidate, then the first default candidate for a
/// fresh install. `candidate_paths()` stays the full diagnostic search list.
pub fn pinned_path() -> Option<PathBuf> {
    if let Some(cli) = cli_pinned_path() {
        return Some(cli);
    }
    std::env::var_os("SPID3R_INI")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

pub fn active_path() -> Option<PathBuf> {
    if let Some(pin) = pinned_path() {
        return Some(pin);
    }
    let candidates = candidate_paths();
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .or_else(|| candidates.into_iter().next())
}

/// Platform configuration directory (`%APPDATA%\Spid3r`, XDG config, `~/.spid3r`).
pub fn config_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SPID3R_CONFIG_DIR") {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    if cfg!(windows) {
        return std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .map(|b| b.join("Spid3r"));
    }
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        if !x.is_empty() {
            return Some(PathBuf::from(x).join("spid3r"));
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".config").join("spid3r"))
}

/// Mutable state directory (agent devices, tokens, audit log).
///
/// Resolution order: the legacy `SPID3R_STATE_DIR` variable (process env
/// beats the INI, and hosts or tests that set it after the snapshot was
/// taken still take effect), then `paths.state_dir` (the INI layer and the
/// generic `SPID3R_PATHS_STATE_DIR` spelling resolve through it), then the
/// platform default.
pub fn state_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("SPID3R_STATE_DIR") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(v) = snapshot().get("paths.state_dir") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .map(|b| b.join("Spid3r").join("state"))
            .unwrap_or_else(|| PathBuf::from("spid3r-state"));
    }
    if let Some(x) = std::env::var_os("XDG_STATE_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("spid3r");
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".local").join("state").join("spid3r"))
        .unwrap_or_else(|| PathBuf::from("spid3r-state"))
}

/// Status of an explicit `SPID3R_INI` pin. Kept outside `notes` so pin
/// diagnostics do not interfere with configuration writes and validation of
/// ordinary values.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PinStatus {
    #[default]
    Unpinned,
    Loaded,
    Missing(PathBuf),
    Unreadable(PathBuf),
    Malformed(PathBuf, Vec<String>),
}

/// Resolved configuration: typed values plus the raw document they came from.
#[derive(Debug, Clone)]
pub struct Config {
    /// Flattened `section.key -> value` after the full override chain.
    pub values: BTreeMap<String, String>,
    /// The trusted Host INI file that was successfully loaded, if any.
    pub path: Option<PathBuf>,
    /// Parse/validation notes (unknown keys, type errors that fell back).
    pub notes: Vec<String>,
    /// mtime of the host file at load (informational; nothing polls it).
    pub mtime: Option<SystemTime>,
    /// Failure state for an explicit `-c` / `SPID3R_INI` pin, never folded into notes.
    pub pin_status: PinStatus,
    /// Dotted keys whose active value came from a `SPID3R_*` process env var.
    pub env_overridden: std::collections::BTreeSet<String>,
    /// Auto-discovered Layer-3 project-root `spid3r.ini` overlay path, if loaded.
    pub project_path: Option<PathBuf>,
    /// Dotted keys whose active value came from the project-root `spid3r.ini` overlay.
    pub project_overridden: std::collections::BTreeSet<String>,
    /// Diagnostic warnings produced while discovering or applying the project overlay
    /// (blocked `HostOnly` keys, refused loosening attempts, unsafe symlink/perms).
    pub project_warnings: Vec<String>,
}

impl Config {
    pub fn get(&self, dotted: &str) -> Option<&str> {
        self.values.get(dotted).map(String::as_str)
    }

    pub fn get_or(&self, dotted: &str, default: &str) -> String {
        self.get(dotted).unwrap_or(default).to_string()
    }

    pub fn bool_of(&self, dotted: &str) -> bool {
        self.get(dotted).map(schema::parse_bool).unwrap_or(false)
    }

    pub fn int_of(&self, dotted: &str) -> Option<i64> {
        self.get(dotted).and_then(|v| v.trim().parse::<i64>().ok())
    }

    pub fn str_of(&self, dotted: &str) -> String {
        self.get(dotted).unwrap_or("").to_string()
    }

    /// Set a known key in memory (does not write the file).
    pub fn set(&mut self, dotted: &str, value: &str) -> Result<(), String> {
        let spec = known_key(dotted).ok_or_else(|| format!("unknown key '{}'", dotted))?;
        spec.coerce(value)?;
        schema::validate_extra(dotted, value)?;
        self.values.insert(dotted.to_string(), value.to_string());
        Ok(())
    }
}

fn user_home_dir_canon() -> Option<PathBuf> {
    let raw = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)?;
    Some(std::fs::canonicalize(&raw).unwrap_or(raw))
}

fn path_components_inside(parent: &Path, child: &Path) -> bool {
    let mut p_it = parent.components();
    let mut c_it = child.components();
    loop {
        match (p_it.next(), c_it.next()) {
            (None, _) => return true,
            (Some(_), None) => return false,
            (Some(pc), Some(cc)) => {
                let eq = if cfg!(windows) {
                    match (pc, cc) {
                        (Component::Prefix(a), Component::Prefix(b)) => a
                            .as_os_str()
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
                        (Component::Normal(a), Component::Normal(b)) => a
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&b.to_string_lossy()),
                        _ => pc == cc,
                    }
                } else {
                    pc == cc
                };
                if !eq {
                    return false;
                }
            }
        }
    }
}

fn validate_project_ini_file(cand: &Path, project_dir: &Path) -> Result<PathBuf, String> {
    let sym_meta = std::fs::symlink_metadata(cand)
        .map_err(|e| format!("project spid3r.ini '{}' unreadable: {}", cand.display(), e))?;
    if sym_meta.file_type().is_symlink() {
        let canon_dir = std::fs::canonicalize(project_dir).map_err(|e| {
            format!(
                "project directory '{}' cannot be resolved: {}",
                project_dir.display(),
                e
            )
        })?;
        let canon_file = std::fs::canonicalize(cand).map_err(|_| {
            format!(
                "project spid3r.ini '{}' is a broken symlink (ignored)",
                cand.display()
            )
        })?;
        if !path_components_inside(&canon_dir, &canon_file) {
            return Err(format!(
                "project spid3r.ini '{}' is a symlink pointing outside project directory (ignored)",
                cand.display()
            ));
        }
    }
    let meta = std::fs::metadata(cand)
        .map_err(|e| format!("project spid3r.ini '{}' unreadable: {}", cand.display(), e))?;
    if !meta.is_file() {
        return Err(format!(
            "project spid3r.ini '{}' is not a regular file (ignored)",
            cand.display()
        ));
    }
    if meta.len() > PROJECT_INI_MAX_BYTES {
        return Err(format!(
            "project spid3r.ini '{}' exceeds 256 KiB cap (ignored)",
            cand.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o002) != 0 {
            return Err(format!(
                "project spid3r.ini '{}' is world-writable (ignored)",
                cand.display()
            ));
        }
    }
    Ok(cand.to_path_buf())
}

/// Locate a Layer-3 project-root `spid3r.ini` overlay starting from `anchor`
/// (or the current working directory). Skips discovery when disabled
/// (`--sandbox`, `--untrusted`, `--no-project-ini`, `SPID3R_NO_PROJECT_INI=1`),
/// on `wasm32`, or when the discovered file is identical to the loaded Host INI.
pub fn discover_project_ini(
    anchor: Option<&Path>,
    host_ini: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if cfg!(target_arch = "wasm32") || project_ini_disabled() {
        return Ok(None);
    }
    let start_dir = match anchor {
        Some(p) if p.is_dir() => p.to_path_buf(),
        Some(p) => match p.parent().filter(|d| d.is_dir()) {
            Some(d) => d.to_path_buf(),
            None => match std::env::current_dir() {
                Ok(d) => d,
                Err(_) => return Ok(None),
            },
        },
        None => match std::env::current_dir() {
            Ok(d) => d,
            Err(_) => return Ok(None),
        },
    };
    let home_canon = user_home_dir_canon();
    let is_home_without_manifest = |dir: &Path| -> bool {
        let Some(home) = home_canon.as_ref() else {
            return false;
        };
        let dir_canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        dir_canon == *home && !dir.join("spider.toml").is_file()
    };

    // Pass 1: walk upward up to PROJECT_INI_MAX_DEPTH looking for spider.toml + spid3r.ini.
    let mut found: Option<(PathBuf, PathBuf)> = None;
    let mut cur = start_dir.as_path();
    for _ in 0..=PROJECT_INI_MAX_DEPTH {
        if cur.parent().is_none() {
            break;
        }
        if cur.join("spider.toml").is_file() && cur.join("spid3r.ini").exists() {
            found = Some((cur.to_path_buf(), cur.join("spid3r.ini")));
            break;
        }
        if is_home_without_manifest(cur) {
            break;
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => break,
        }
    }

    // Pass 2: direct <start_dir>/spid3r.ini when not root and not bare home dir.
    if found.is_none()
        && start_dir.parent().is_some()
        && !is_home_without_manifest(&start_dir)
        && start_dir.join("spid3r.ini").exists()
    {
        found = Some((start_dir.clone(), start_dir.join("spid3r.ini")));
    }

    let Some((proj_dir, cand)) = found else {
        return Ok(None);
    };

    // Skip if this exact file was already loaded as Layer-2 Host INI.
    if let Some(host) = host_ini {
        let host_c = std::fs::canonicalize(host).unwrap_or_else(|_| host.to_path_buf());
        let cand_c = std::fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
        if host_c == cand_c {
            return Ok(None);
        }
    }

    validate_project_ini_file(&cand, &proj_dir).map(Some)
}

fn resolve_basedir_entry_against(entry: &str, base_dir: &Path) -> Option<PathBuf> {
    let p = Path::new(entry);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    };
    let canon = std::fs::canonicalize(&abs).ok()?;
    canon.is_dir().then_some(canon)
}

fn apply_project_overlay(
    proj_doc: &IniDoc,
    proj_dir: &Path,
    env_name: &str,
    values: &mut BTreeMap<String, String>,
    display_explicit: &mut bool,
    project_overridden: &mut std::collections::BTreeSet<String>,
    project_warnings: &mut Vec<String>,
) {
    let mut entries: Vec<(String, String)> = Vec::new();
    let flat = proj_doc.flatten();
    for (k, v) in &flat {
        if !k.starts_with("env.") {
            entries.push((k.clone(), v.clone()));
        }
    }
    let env_prefix = format!("env.{}.", env_name);
    for (k, v) in &flat {
        if let Some(rest) = k.strip_prefix(&env_prefix) {
            entries.push((rest.to_string(), v.clone()));
        }
    }

    for (k, v) in entries {
        let Some(spec) = known_key(&k) else {
            project_warnings.push(format!("project spid3r.ini: unknown key '{}' ignored", k));
            continue;
        };
        if let Err(e) = spec.coerce(&v) {
            project_warnings.push(format!("project spid3r.ini: {}: {} (ignored)", k, e));
            continue;
        }
        if let Err(e) = schema::validate_extra(&k, &v) {
            project_warnings.push(format!("project spid3r.ini: {}: {} (ignored)", k, e));
            continue;
        }
        match schema::project_scope(&k) {
            ProjectScope::HostOnly => {
                project_warnings.push(format!(
                    "project spid3r.ini: host-only key '{}' ignored (use -c <path> or SPID3R_INI to trust full host config)",
                    k
                ));
            }
            ProjectScope::Project => {
                if k == "errors.display" {
                    *display_explicit = true;
                }
                values.insert(k.clone(), v);
                project_overridden.insert(k);
            }
            ProjectScope::TightenOnly => {
                apply_tighten_only(
                    &k,
                    &v,
                    proj_dir,
                    values,
                    project_overridden,
                    project_warnings,
                );
            }
        }
    }
}

fn apply_tighten_only(
    key: &str,
    proj_raw: &str,
    proj_dir: &Path,
    values: &mut BTreeMap<String, String>,
    project_overridden: &mut std::collections::BTreeSet<String>,
    project_warnings: &mut Vec<String>,
) {
    let host_raw = values.get(key).map(String::as_str).unwrap_or("");
    match key {
        "security.deny_filesystem"
        | "security.deny_process"
        | "security.deny_network"
        | "security.deny_environment" => {
            let host_b = schema::parse_bool(host_raw);
            let proj_b = schema::parse_bool(proj_raw);
            if host_b && !proj_b {
                project_warnings.push(format!(
                    "project spid3r.ini: cannot weaken '{}' (host=true, project=false); keeping true",
                    key
                ));
            } else if !host_b && proj_b {
                values.insert(key.to_string(), "true".to_string());
                project_overridden.insert(key.to_string());
            }
        }
        "security.disable_natives" | "modules.disable" => {
            let host_items: Vec<String> = host_raw
                .split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            let proj_items: Vec<String> = proj_raw
                .split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            if !host_items.is_empty() && proj_items.is_empty() {
                project_warnings.push(format!(
                    "project spid3r.ini: cannot clear host '{}'; keeping host restrictions",
                    key
                ));
                return;
            }
            let mut merged = host_items.clone();
            let mut added = false;
            for item in proj_items {
                if !merged.iter().any(|x| x == &item) {
                    merged.push(item);
                    added = true;
                }
            }
            if added {
                values.insert(key.to_string(), merged.join(","));
                project_overridden.insert(key.to_string());
            }
        }
        "security.basedir" => {
            let host_entries: Vec<String> = host_raw
                .split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            let proj_entries: Vec<String> = proj_raw
                .split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            if host_entries.is_empty() {
                if !proj_entries.is_empty() {
                    let mut resolved = Vec::new();
                    for entry in &proj_entries {
                        let p = Path::new(entry);
                        let abs = if p.is_absolute() {
                            p.to_path_buf()
                        } else {
                            proj_dir.join(p)
                        };
                        resolved.push(abs.display().to_string());
                    }
                    values.insert(key.to_string(), resolved.join(";"));
                    project_overridden.insert(key.to_string());
                }
                return;
            }
            if proj_entries.is_empty() {
                project_warnings.push(
                    "project spid3r.ini: cannot clear host 'security.basedir'; keeping host allowlist"
                        .to_string(),
                );
                return;
            }
            let host_canon: Vec<PathBuf> = host_entries
                .iter()
                .filter_map(|e| std::fs::canonicalize(e).ok())
                .collect();
            let mut resolved_proj: Vec<String> = Vec::new();
            for entry in &proj_entries {
                let Some(proj_canon) = resolve_basedir_entry_against(entry, proj_dir) else {
                    project_warnings.push(format!(
                        "project spid3r.ini: security.basedir entry '{}' cannot be resolved inside host allowlist (keeping host allowlist)",
                        entry
                    ));
                    return;
                };
                if !host_canon
                    .iter()
                    .any(|h| path_components_inside(h, &proj_canon))
                {
                    project_warnings.push(format!(
                        "project spid3r.ini: security.basedir entry '{}' widens host allowlist (keeping host allowlist)",
                        entry
                    ));
                    return;
                }
                resolved_proj.push(proj_canon.display().to_string());
            }
            values.insert(key.to_string(), resolved_proj.join(";"));
            project_overridden.insert(key.to_string());
        }
        "memory.max_call_depth" => {
            let Ok(host_n) = host_raw.trim().parse::<i64>() else {
                return;
            };
            let Ok(proj_n) = proj_raw.trim().parse::<i64>() else {
                return;
            };
            if proj_n > host_n {
                project_warnings.push(format!(
                    "project spid3r.ini: cannot raise '{}' above host ceiling ({} -> {}); keeping {}",
                    key, host_n, proj_n, host_n
                ));
            } else if proj_n < host_n {
                values.insert(key.to_string(), proj_n.to_string());
                project_overridden.insert(key.to_string());
            }
        }
        // Zero-means-unlimited resource ceilings: may add a positive cap when
        // host is 0, or lower an existing positive host cap.
        "runtime.wall_clock_limit_ms"
        | "runtime.memory_limit_mb"
        | "memory.max_steps"
        | "memory.gc_threshold"
        | "memory.allocation_cap_mb" => {
            let Ok(host_n) = host_raw.trim().parse::<i64>() else {
                return;
            };
            let Ok(proj_n) = proj_raw.trim().parse::<i64>() else {
                return;
            };
            if host_n == 0 {
                if proj_n > 0 {
                    values.insert(key.to_string(), proj_n.to_string());
                    project_overridden.insert(key.to_string());
                }
            } else if proj_n > 0 && proj_n <= host_n {
                if proj_n < host_n {
                    values.insert(key.to_string(), proj_n.to_string());
                    project_overridden.insert(key.to_string());
                }
            } else {
                project_warnings.push(format!(
                    "project spid3r.ini: cannot loosen '{}' above host ceiling (host={}, project={}); keeping {}",
                    key, host_n, proj_n, host_n
                ));
            }
        }
        _ => {}
    }
}

/// Load configuration: defaults, then trusted host file, then safe project-root
/// `spid3r.ini` overlay (if present and allowed), then environment section, then
/// `SPID3R_*` process environment overrides.
pub fn load() -> Config {
    let explicit_pin = pinned_path();
    let selected = match &explicit_pin {
        Some(pin) => Some(pin.clone()),
        None => candidate_paths().into_iter().find(|p| p.is_file()),
    };
    let mut notes: Vec<String> = Vec::new();
    let mut loaded_path = None;
    let mut pin_status = PinStatus::Unpinned;
    let (doc, mtime) = match selected.as_ref() {
        Some(p) => match std::fs::read_to_string(p) {
            Ok(text) => {
                let (d, probs) = parse_ini(&text);
                let syntax_probs = probs.clone();
                notes = probs;
                loaded_path = Some(p.clone());
                if explicit_pin.is_some() {
                    if syntax_probs.is_empty() {
                        pin_status = PinStatus::Loaded;
                    } else {
                        pin_status = PinStatus::Malformed(p.clone(), syntax_probs);
                    }
                }
                (d, std::fs::metadata(p).and_then(|m| m.modified()).ok())
            }
            Err(e) => {
                if explicit_pin.is_some() {
                    pin_status = PinStatus::Unreadable(p.clone());
                } else {
                    notes.push(format!("cannot read {}: {}", p.display(), e));
                }
                (IniDoc::default(), None)
            }
        },
        None => (IniDoc::default(), None),
    };
    if let Some(pin) = explicit_pin {
        if !matches!(&pin_status, PinStatus::Loaded | PinStatus::Malformed(_, _)) && !pin.exists() {
            pin_status = PinStatus::Missing(pin);
        }
    }

    let env_name = std::env::var("SPID3R_ENV")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| doc.get("spid3r", "env").map(String::from))
        .unwrap_or_else(|| "default".to_string());

    let anchor = project_anchor();
    let mut project_warnings = Vec::new();
    let project_overlay = match discover_project_ini(anchor.as_deref(), loaded_path.as_deref()) {
        Ok(Some(proj_path)) => match std::fs::read_to_string(&proj_path) {
            Ok(text) => {
                let (pdoc, probs) = parse_ini(&text);
                for prob in probs {
                    project_warnings.push(format!("project spid3r.ini: {}", prob));
                }
                Some((proj_path, pdoc))
            }
            Err(e) => {
                project_warnings.push(format!(
                    "project spid3r.ini '{}' could not be read: {} (ignored)",
                    proj_path.display(),
                    e
                ));
                None
            }
        },
        Ok(None) => None,
        Err(warn) => {
            project_warnings.push(warn);
            None
        }
    };

    let mut cfg = build_from_doc_with_project(
        doc,
        loaded_path,
        mtime,
        notes,
        &env_name,
        project_overlay.as_ref().map(|(p, d)| (p.as_path(), d)),
        project_warnings,
    );
    cfg.pin_status = pin_status;
    cfg
}

/// Merge the parsed INI document over the compiled defaults, then the
/// `[env.<name>]` section, then process env vars. Split out from `load`
/// so the layering (and its validation) can be tested without touching
/// the filesystem.
#[cfg_attr(not(test), allow(dead_code))]
fn build_from_doc(
    doc: IniDoc,
    path: Option<PathBuf>,
    mtime: Option<std::time::SystemTime>,
    notes: Vec<String>,
    env_name: &str,
) -> Config {
    build_from_doc_with_project(doc, path, mtime, notes, env_name, None, Vec::new())
}

fn build_from_doc_with_project(
    doc: IniDoc,
    path: Option<PathBuf>,
    mtime: Option<std::time::SystemTime>,
    mut notes: Vec<String>,
    env_name: &str,
    project: Option<(&Path, &IniDoc)>,
    mut project_warnings: Vec<String>,
) -> Config {
    let mut values: BTreeMap<String, String> = DEFAULTS
        .iter()
        .map(|(k, _, v)| (k.to_string(), v.to_string()))
        .collect();
    // Whether an *accepted* `errors.display` was seen in any layer (the
    // alias resolution below must not mistake an invalid or default value
    // for an explicit choice).
    let mut display_explicit = false;

    // File values (excluding [env.*] which apply later).
    for (k, v) in doc.flatten() {
        if k.starts_with("env.") {
            continue;
        }
        match known_key(&k) {
            Some(spec) => {
                if let Err(e) = spec.coerce(&v) {
                    notes.push(format!("{}: {} (using default)", k, e));
                    continue;
                }
                if let Err(e) = schema::validate_extra(&k, &v) {
                    notes.push(format!("{}: {} (using default)", k, e));
                    continue;
                }
                if k == "errors.display" {
                    display_explicit = true;
                }
                values.insert(k, v);
            }
            None => {
                notes.push(format!("unknown key '{}' in ini", k));
                values.insert(k, v);
            }
        }
    }

    // Environment-specific section overrides. Coerced like every other
    // layer: an out-of-range or mistyped value here used to go live
    // unvalidated (e.g. agent.port = 99999 silently fell back to 9527).
    let env_prefix = format!("env.{}.", env_name);
    for (k, v) in doc.flatten() {
        if let Some(rest) = k.strip_prefix(&env_prefix) {
            match known_key(rest) {
                Some(spec) => {
                    if let Err(e) = spec.coerce(&v) {
                        notes.push(format!(
                            "[env.{}] {}: {} (using default)",
                            env_name, rest, e
                        ));
                        continue;
                    }
                    if let Err(e) = schema::validate_extra(rest, &v) {
                        notes.push(format!(
                            "[env.{}] {}: {} (using default)",
                            env_name, rest, e
                        ));
                        continue;
                    }
                    if rest == "errors.display" {
                        display_explicit = true;
                    }
                    values.insert(rest.to_string(), v);
                }
                None => {
                    notes.push(format!("unknown key '{}' in [env.{}]", rest, env_name));
                }
            }
        }
    }

    // Layer 3: auto-discovered project-root `spid3r.ini` overlay
    // (ProjectScoped + monotonic TightenOnly; HostOnly blocked).
    let mut project_overridden = std::collections::BTreeSet::new();
    let project_path = project.map(|(p, _)| p.to_path_buf());
    if let Some((proj_path, proj_doc)) = project {
        let proj_dir = proj_path.parent().unwrap_or_else(|| Path::new("."));
        apply_project_overlay(
            proj_doc,
            proj_dir,
            env_name,
            &mut values,
            &mut display_explicit,
            &mut project_overridden,
            &mut project_warnings,
        );
    }

    let mut env_overridden = std::collections::BTreeSet::new();
    // Layer 4: Process environment: SPID3R_<SECTION>_<KEY> overrides (e.g. SPID3R_NET_TIMEOUT_MS).
    // Existing documented names (SPID3R_MAX_WORKERS, ...) also apply.
    apply_process_env(
        &mut values,
        &mut notes,
        &mut display_explicit,
        &mut env_overridden,
    );
    for env_key in &env_overridden {
        project_overridden.remove(env_key);
    }

    // List keys whose entries are checked against runtime state (currently
    // security.disable_natives): trim, de-duplicate, and note-and-ignore
    // entries that name nothing real. Runs after every layer so the final
    // value — not one layer's contribution — is normalized.
    schema::normalize_lists(&mut values, &mut notes);

    // Alias resolution: `errors.display` is the canonical spelling of
    // `debug.log_stdout` (both gate the stderr mirror of log lines). An
    // explicit `errors.display` in ANY layer wins; otherwise the alias
    // applies. Resolved here, in the loader, so use sites never see two
    // spellings.
    if !display_explicit {
        let alias = values
            .get("debug.log_stdout")
            .cloned()
            .unwrap_or_else(|| "false".to_string());
        values.insert("errors.display".to_string(), alias);
    }

    Config {
        values,
        path,
        notes,
        mtime,
        pin_status: PinStatus::Unpinned,
        env_overridden,
        project_path,
        project_overridden,
        project_warnings,
    }
}
fn apply_process_env(
    values: &mut BTreeMap<String, String>,
    notes: &mut Vec<String>,
    display_explicit: &mut bool,
    env_overridden: &mut std::collections::BTreeSet<String>,
) {
    // Documented legacy names first.
    let legacy = [
        ("SPID3R_MAX_WORKERS", "spid3r.max_workers"),
        ("SPID3R_QUEUE_CAP", "spid3r.queue_cap"),
        ("SPID3R_GC", "spid3r.gc"),
        ("SPID3R_LOG", "logging.enabled"),
        ("SPID3R_LOG_FILE", "logging.file"),
        ("SPID3R_ENV", "spid3r.env"),
        ("SPID3R_PATH", "modules.path"),
        // Package-manager aliases: the historical spellings predate the
        // [packages] section; SPID3R_PACKAGES_REGISTRY (the generic
        // SPID3R_<SECTION>_<KEY> form) wins when both are set, because the
        // generic layer runs after this one.
        ("SPID3R_REGISTRY", "packages.registry"),
        ("SPID3R_ALLOW_INSECURE_GIT", "packages.allow_insecure_git"),
        ("SPID3R_ALLOW_LOCAL_GIT_DEPS", "packages.allow_local_git"),
        ("SPID3R_TRUST_PK", "packages.trust_pk"),
        // Path aliases: the historical spellings predate the [paths]
        // section; the generic SPID3R_PATHS_* spellings win when both are
        // set, because the generic layer runs after this one. The
        // consumers also check the legacy variable directly (see
        // `state_dir`, `runtime_cache_root`, db `candidate_paths`) so an
        // override set after the snapshot was taken still takes effect.
        ("SPID3R_CACHE_DIR", "paths.cache_dir"),
        ("SPID3R_STATE_DIR", "paths.state_dir"),
        ("SPID3R_SQLITE_PATH", "paths.sqlite_path"),
    ];
    for (env, key) in legacy {
        if let Ok(v) = std::env::var(env) {
            if !v.is_empty() {
                // Coerce like every other layer: SPID3R_MAX_WORKERS=banana
                // used to land in the live values verbatim.
                if let Some(spec) = known_key(key) {
                    if let Err(e) = spec.coerce(&v) {
                        notes.push(format!("{}: {} (ignored)", env, e));
                        continue;
                    }
                }
                values.insert(key.to_string(), v);
                env_overridden.insert(key.to_string());
            }
        }
    }
    // SPID3R_<SECTION>_<KEY> for every known key.
    for spec in schema::KEYS {
        let env_name = format!(
            "SPID3R_{}_{}",
            spec.section.to_ascii_uppercase().replace('-', "_"),
            spec.name.to_ascii_uppercase().replace('-', "_")
        );
        if let Ok(v) = std::env::var(&env_name) {
            if !v.is_empty() {
                if let Err(e) = spec.coerce(&v) {
                    notes.push(format!("{}: {}", env_name, e));
                    continue;
                }
                if let Err(e) = schema::validate_extra(&spec.dotted(), &v) {
                    notes.push(format!("{}: {}", env_name, e));
                    continue;
                }
                if spec.dotted() == "errors.display" {
                    *display_explicit = true;
                }
                let dotted = spec.dotted();
                values.insert(dotted.clone(), v);
                env_overridden.insert(dotted);
            }
        }
    }
}

// ------------------------------------------------------------- global handle

static GLOBAL: OnceLock<RwLock<Config>> = OnceLock::new();

fn global() -> &'static RwLock<Config> {
    GLOBAL.get_or_init(|| RwLock::new(load()))
}

/// Read a snapshot of the current configuration.
pub fn snapshot() -> Config {
    let g = global().read().unwrap_or_else(|e| e.into_inner());
    g.clone()
}

/// Read one key.
pub fn get(dotted: &str) -> Option<String> {
    snapshot().get(dotted).map(String::from)
}

/// Read one key as a boolean (`schema::parse_bool`; missing/empty = false).
pub fn bool_of(dotted: &str) -> bool {
    snapshot().bool_of(dotted)
}

/// Update a key in the live snapshot (memory only; `save` persists).
pub fn set_live(dotted: &str, value: &str) -> Result<(), String> {
    let mut g = global().write().unwrap_or_else(|e| e.into_inner());
    g.set(dotted, value)
}

/// Re-read the INI file and swap it in. Returns the new snapshot.
///
/// Live keys are pushed into their consumers here: the wall-clock deadline
/// and the memory cap of the active run (if any) are refreshed from the new
/// snapshot, so a reload takes effect without a restart.
pub fn reload() -> Config {
    let mut g = global().write().unwrap_or_else(|e| e.into_inner());
    *g = load();
    let cfg = g.clone();
    drop(g);
    crate::budget::refresh_runtime_limits(&cfg);
    cfg
}

/// Determine the safe writable path for `spid3r.ini`:
/// 1. Explicit `SPID3R_INI` pin if set.
/// 2. Any existing `spid3r.ini` found in `candidate_paths()`.
/// 3. The user config directory (`config_dir()/spid3r.ini`), never the exe dir on fresh install.
pub fn writable_ini_path() -> Result<PathBuf, String> {
    if let Some(pin) = pinned_path() {
        return Ok(pin);
    }
    if let Some(existing) = candidate_paths().into_iter().find(|p| p.is_file()) {
        return Ok(existing);
    }
    Ok(config_dir()
        .ok_or_else(|| "no config directory available for spid3r.ini".to_string())?
        .join("spid3r.ini"))
}

fn flush_section_updates(
    cur_sec: &str,
    pending: &mut [(String, String, String, bool)],
    out_lines: &mut Vec<String>,
) {
    let mut to_insert = Vec::new();
    for entry in pending.iter_mut() {
        if !entry.3 && entry.0 == cur_sec {
            to_insert.push(format!("{} = {}", entry.1, escape_ini(&entry.2)));
            entry.3 = true;
        }
    }
    if to_insert.is_empty() {
        return;
    }
    let mut trailing_blanks = 0usize;
    while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
        out_lines.pop();
        trailing_blanks += 1;
    }
    out_lines.extend(to_insert);
    for _ in 0..trailing_blanks {
        out_lines.push(String::new());
    }
}

/// Surgically update keys inside existing INI text, preserving comments, blank lines,
/// `[env.*]` profile sections, unknown/custom keys, and unrelated values.
pub fn patch_ini_text(existing: &str, updates: &[(&str, &str)]) -> String {
    // `(section, key, value, applied)` preserving insertion order (last write wins).
    let mut pending: Vec<(String, String, String, bool)> = Vec::new();
    for &(dotted, value) in updates {
        let (sec, key) = split_dotted(dotted).unwrap_or(("", dotted));
        if let Some(existing_entry) = pending.iter_mut().find(|e| e.0 == sec && e.1 == key) {
            existing_entry.2 = value.to_string();
        } else {
            pending.push((sec.to_string(), key.to_string(), value.to_string(), false));
        }
    }

    let text = existing.strip_prefix('\u{feff}').unwrap_or(existing);
    let mut out_lines: Vec<String> = Vec::new();
    let mut cur_sec = String::new();

    for raw in text.lines() {
        let stripped = strip_comment(raw).trim();
        if stripped.starts_with('[') {
            if let Some(end) = stripped.find(']') {
                let next_sec = stripped[1..end].trim();
                if !next_sec.is_empty() {
                    flush_section_updates(&cur_sec, &mut pending, &mut out_lines);
                    cur_sec = next_sec.to_string();
                    out_lines.push(raw.to_string());
                    continue;
                }
            }
        }
        if !stripped.is_empty() {
            if let Some(eq) = stripped.find('=') {
                let key = stripped[..eq].trim();
                if !key.is_empty() {
                    if let Some(entry) = pending
                        .iter_mut()
                        .find(|e| !e.3 && e.0 == cur_sec && e.1 == key)
                    {
                        out_lines.push(format!("{} = {}", key, escape_ini(&entry.2)));
                        entry.3 = true;
                        continue;
                    }
                }
            }
        }
        out_lines.push(raw.to_string());
    }

    flush_section_updates(&cur_sec, &mut pending, &mut out_lines);

    // Append any sections/keys that were not yet present in `existing`.
    let mut remaining_secs: Vec<String> = Vec::new();
    for entry in &pending {
        if !entry.3 && !remaining_secs.contains(&entry.0) {
            remaining_secs.push(entry.0.clone());
        }
    }
    for sec in remaining_secs {
        if !out_lines.is_empty() && !out_lines.last().unwrap().trim().is_empty() {
            out_lines.push(String::new());
        }
        if !sec.is_empty() {
            out_lines.push(format!("[{}]", sec));
        }
        for entry in pending.iter_mut() {
            if !entry.3 && entry.0 == sec {
                out_lines.push(format!("{} = {}", entry.1, escape_ini(&entry.2)));
                entry.3 = true;
            }
        }
    }

    let mut out = out_lines.join("\n");
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Atomically patch specific keys on disk in `spid3r.ini` (bootstrapping from
/// `DEFAULT_INI_TEXT` when creating a new file) and reload the in-memory config.
pub fn update_ini_keys(path: Option<&Path>, updates: &[(&str, &str)]) -> Result<PathBuf, String> {
    let target = match path {
        Some(p) => p.to_path_buf(),
        None => writable_ini_path()?,
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    let existing = if target.is_file() {
        std::fs::read_to_string(&target).map_err(|e| format!("read {}: {}", target.display(), e))?
    } else {
        schema::DEFAULT_INI_TEXT.to_string()
    };
    let updated = patch_ini_text(&existing, updates);
    let tmp = target.with_extension("ini.tmp");
    std::fs::write(&tmp, updated).map_err(|e| format!("write {}: {}", tmp.display(), e))?;
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename {}: {}", target.display(), e));
    }
    reload();
    Ok(target)
}

/// Write the current values (known keys only) back to the primary INI path.
pub fn save(cfg: &Config) -> Result<PathBuf, String> {
    let path = match cfg.path.clone() {
        Some(p) => p,
        None => writable_ini_path()?,
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    let mut doc = IniDoc::default();
    for (k, v) in &cfg.values {
        if let Some(spec) = known_key(k) {
            doc.set(spec.section, spec.name, v);
        }
    }
    // Write to a temp file and rename: a crash mid-write must not truncate
    // the operator's INI (the old direct write could leave an empty file).
    let tmp = path.with_extension("ini.tmp");
    std::fs::write(&tmp, write_ini(&doc)).map_err(|e| format!("write {}: {}", tmp.display(), e))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename {}: {}", path.display(), e));
    }
    Ok(path)
}

/// Validate a config: unknown keys, type errors, out-of-range numbers.
pub fn validate(cfg: &Config) -> Vec<String> {
    let mut problems = cfg.notes.clone();
    for (k, v) in &cfg.values {
        match known_key(k) {
            Some(spec) => {
                if let Err(e) = spec.coerce(v) {
                    problems.push(format!("{}: {}", k, e));
                }
            }
            None => problems.push(format!("unknown key '{}'", k)),
        }
    }
    // A security.basedir entry that does not exist matches nothing, so every
    // path is denied (fail-safe by design — see fs_policy). Surfacing that
    // here turns a silent operator typo into a note instead of a support
    // ticket; the deny-everything behavior itself is correct.
    if let Some(basedir) = cfg.get("security.basedir") {
        for entry in basedir.split([',', ';']) {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            if !Path::new(entry).exists() {
                problems.push(format!(
                    "security.basedir: entry '{}' does not exist — all paths will be denied",
                    entry
                ));
            }
        }
    }
    // A [paths] entry that points at an existing *file* can never work: the
    // consumers join subdirectories (or reject a non-library) under it.
    // Surfacing that here turns a silent operator typo into a note instead
    // of a support ticket. A path that does not exist yet is fine — the
    // directories are created on demand.
    for key in ["paths.cache_dir", "paths.state_dir"] {
        if let Some(v) = cfg.get(key) {
            if !v.is_empty() && Path::new(v).is_file() {
                problems.push(format!("{}: '{}' is a file, not a directory", key, v));
            }
        }
    }
    problems
}

/// Pin diagnostics are separate from value validation: control-plane writes
/// intentionally use `validate()` to reject bad values without preventing an
/// operator from repairing a broken explicit pin.
pub fn pin_problems(cfg: &Config) -> Vec<String> {
    match &cfg.pin_status {
        PinStatus::Unpinned | PinStatus::Loaded => Vec::new(),
        PinStatus::Missing(path) => vec![format!(
            "SPID3R_INI: pinned file '{}' does not exist; compiled defaults are active",
            path.display()
        )],
        PinStatus::Unreadable(path) => vec![format!(
            "SPID3R_INI: pinned file '{}' could not be read; compiled defaults are active",
            path.display()
        )],
        PinStatus::Malformed(path, probs) => vec![format!(
            "SPID3R_INI: pinned file '{}' has syntax error(s): {}; compiled defaults are active",
            path.display(),
            probs.join("; ")
        )],
    }
}

pub fn pin_failed(cfg: &Config) -> bool {
    matches!(
        cfg.pin_status,
        PinStatus::Missing(_) | PinStatus::Unreadable(_) | PinStatus::Malformed(_, _)
    )
}

pub fn execution_refusal() -> Option<String> {
    let cfg = snapshot();
    pin_failed(&cfg).then(|| pin_problems(&cfg).join("; "))
}

pub fn pin_target(cfg: &Config) -> Option<&Path> {
    match &cfg.pin_status {
        PinStatus::Missing(path) | PinStatus::Unreadable(path) | PinStatus::Malformed(path, _) => {
            Some(path.as_path())
        }
        PinStatus::Unpinned | PinStatus::Loaded => None,
    }
}

/// Normalize a dotted config key for near-miss typo matching (case-insensitive,
/// ignoring underscores so `Security.BASEDIR` and `security.base_dir` match
/// `security.basedir`).
fn normalize_key_for_typo_match(k: &str) -> String {
    k.chars()
        .filter(|&c| c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Return human-readable stderr warnings for unknown `spid3r.ini` keys that
/// either live in `[security]` or look like a case-variant/underscore typo of a
/// known key (audit A-11).
pub fn suspicious_key_warnings(cfg: &Config) -> Vec<String> {
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut candidates: Vec<String> = Vec::new();
    for k in cfg.values.keys() {
        if known_key(k).is_none() && seen.insert(k.clone()) {
            candidates.push(k.clone());
        }
    }
    for note in &cfg.notes {
        if let Some(rest) = note.strip_prefix("unknown key '") {
            if let Some((k, _)) = rest.split_once('\'') {
                if known_key(k).is_none() && seen.insert(k.to_string()) {
                    candidates.push(k.to_string());
                }
            }
        }
    }

    let mut warnings = Vec::new();
    for k in candidates {
        let norm = normalize_key_for_typo_match(&k);
        let near = schema::KEYS.iter().find(|spec| {
            let dotted = format!("{}.{}", spec.section, spec.name);
            dotted.eq_ignore_ascii_case(&k) || normalize_key_for_typo_match(&dotted) == norm
        });
        if let Some(spec) = near {
            warnings.push(format!(
                "warning[config]: unknown key '{}' in spid3r.ini (did you mean '{}.{}'?) — ignored; defaults apply",
                k, spec.section, spec.name
            ));
        } else if k
            .split('.')
            .next()
            .is_some_and(|sec| sec.eq_ignore_ascii_case("security"))
        {
            warnings.push(format!(
                "warning[config]: unknown key '{}' in [security] section of spid3r.ini — ignored; defaults apply",
                k
            ));
        }
    }
    warnings
}

/// Return non-fatal operator advisories for risky `[security]` combinations.
/// These are printed by `spid3r config validate` without failing validation so
/// intentional setups keep exit code 0 while operators get a clear heads-up.
pub fn security_advisories(cfg: &Config) -> Vec<String> {
    let mut advisories = Vec::new();
    let has_basedir = cfg
        .get("security.basedir")
        .is_some_and(|v| v.split([',', ';']).any(|s| !s.trim().is_empty()));
    if has_basedir && !cfg.bool_of("security.deny_process") {
        advisories.push(
            "note[security]: security.basedir is active while security.deny_process = false; \
             spawned child processes are not confined by basedir — set security.deny_process = true \
             to close process-escape paths"
                .to_string(),
        );
    }
    advisories
}

/// Write a commented default `spid3r.ini` next to the first candidate path.
pub fn write_default_ini(path: Option<&Path>) -> Result<PathBuf, String> {
    let path = path
        .map(Path::to_path_buf)
        .or_else(active_path)
        .unwrap_or_else(|| config_dir().unwrap_or_default().join("spid3r.ini"));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    std::fs::write(&path, schema::DEFAULT_INI_TEXT)
        .map_err(|e| format!("write {}: {}", path.display(), e))?;
    Ok(path)
}

/// Write a safe commented project-root `spid3r.ini` overlay template into `dir`
/// (or the current working directory when omitted). Refuses to overwrite an
/// existing file unless `force` is true.
pub fn write_project_ini(dir: Option<&Path>, force: bool) -> Result<PathBuf, String> {
    let target = match dir {
        Some(p) if p.extension().and_then(|e| e.to_str()) == Some("ini") => p.to_path_buf(),
        Some(p) => p.join("spid3r.ini"),
        None => std::env::current_dir()
            .map_err(|e| format!("cannot read cwd: {}", e))?
            .join("spid3r.ini"),
    };
    if target.is_file() && !force {
        return Err(format!(
            "{} already exists (use --force to overwrite)",
            target.display()
        ));
    }
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
    }
    std::fs::write(&target, schema::PROJECT_DEFAULT_INI_TEXT)
        .map_err(|e| format!("write {}: {}", target.display(), e))?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_quotes_and_comments() {
        let (doc, probs) = parse_ini(
            "; comment\n[spid3r]\nenv = \"prod\" ; trailing\nname = spid3r # hash\n[net]\ntimeout_ms = 5000\n",
        );
        assert!(probs.is_empty());
        assert_eq!(doc.get("spid3r", "env"), Some("prod"));
        assert_eq!(doc.get("spid3r", "name"), Some("spid3r"));
        assert_eq!(doc.get("net", "timeout_ms"), Some("5000"));
    }

    #[test]
    fn roundtrip_ini() {
        let mut doc = IniDoc::default();
        doc.set("spid3r", "engine", "vm");
        doc.set("net", "timeout_ms", "5000");
        let text = write_ini(&doc);
        let (back, _) = parse_ini(&text);
        assert_eq!(back.get("spid3r", "engine"), Some("vm"));
        assert_eq!(back.get("net", "timeout_ms"), Some("5000"));
    }

    #[test]
    fn utf8_bom_is_ignored() {
        // Notepad writes a BOM; without stripping it the first section
        // header ("\u{feff}[net]") was skipped and its keys lost.
        let (doc, probs) = parse_ini("\u{feff}[net]\ntimeout_ms = 7001\n");
        assert!(probs.is_empty());
        assert_eq!(doc.get("net", "timeout_ms"), Some("7001"));
    }

    #[test]
    fn env_section_values_are_validated() {
        // The [env.<name>] layer must coerce like the file and env-var
        // layers: an out-of-range value falls back to the default (with a
        // note) instead of going live unvalidated.
        let (doc, _) =
            parse_ini("[env.prod]\nspid3r.max_workers = 99999\ndebug.enabled = banana\n");
        let cfg = build_from_doc(doc, None, None, Vec::new(), "prod");
        assert_eq!(cfg.get("spid3r.max_workers"), Some("256"));
        assert!(cfg.notes.iter().any(|n| n.contains("spid3r.max_workers")));
        assert!(cfg.notes.iter().any(|n| n.contains("debug.enabled")));
    }

    #[test]
    fn bool_and_int_helpers() {
        let mut cfg = Config {
            values: BTreeMap::new(),
            path: None,
            notes: Vec::new(),
            mtime: None,
            pin_status: PinStatus::Unpinned,
            env_overridden: std::collections::BTreeSet::new(),
            project_path: None,
            project_overridden: std::collections::BTreeSet::new(),
            project_warnings: Vec::new(),
        };
        cfg.values.insert("debug.enabled".into(), "true".into());
        cfg.values.insert("net.timeout_ms".into(), "9527".into());
        assert!(cfg.bool_of("debug.enabled"));
        assert_eq!(cfg.int_of("net.timeout_ms"), Some(9527));
        assert_eq!(cfg.int_of("net.nope"), None);
    }

    #[test]
    fn errors_display_resolves_the_log_stdout_alias() {
        // No explicit errors.display: the debug.log_stdout alias applies.
        let (doc, _) = parse_ini("[debug]\nlog_stdout = true\n");
        let cfg = build_from_doc(doc, None, None, Vec::new(), "default");
        assert_eq!(cfg.get("errors.display"), Some("true"));

        // An explicit errors.display in any layer wins over the alias.
        let (doc, _) = parse_ini("[debug]\nlog_stdout = true\n[errors]\ndisplay = false\n");
        let cfg = build_from_doc(doc, None, None, Vec::new(), "default");
        assert_eq!(cfg.get("errors.display"), Some("false"));

        // The alias also flows through an [env.<name>] overlay.
        let (doc, _) = parse_ini("[env.prod]\nerrors.display = true\n");
        let cfg = build_from_doc(doc, None, None, Vec::new(), "prod");
        assert_eq!(cfg.get("errors.display"), Some("true"));
    }

    #[test]
    fn unknown_timezone_is_rejected_with_a_note() {
        let (doc, _) = parse_ini("[runtime]\ntimezone = Mars/Olympus\n");
        let cfg = build_from_doc(doc, None, None, Vec::new(), "default");
        assert_eq!(cfg.get("runtime.timezone"), Some("UTC"));
        assert!(cfg.notes.iter().any(|n| n.contains("runtime.timezone")));
    }

    #[test]
    fn roundtrip_ini_preserves_quotes_comments_and_whitespace() {
        let mut doc = IniDoc::default();
        let cases = [
            ("k_quote", "say \"hello\" now"),
            ("k_semi_quote", "a; \"b\" # c"),
            ("k_backslash", r#"C:\path\"quoted"\end"#),
            ("k_newline", "line1\nline2\tindent\r"),
            ("k_spaces", "  padded  "),
            ("k_empty", ""),
            ("k_single", "'already single'"),
        ];
        for (k, v) in cases {
            doc.set("test", k, v);
        }
        let text = write_ini(&doc);
        let (back, probs) = parse_ini(&text);
        assert!(probs.is_empty(), "parse problems: {:?}", probs);
        for (k, v) in cases {
            assert_eq!(
                back.get("test", k),
                Some(v),
                "key {} failed roundtrip in:\n{}",
                k,
                text
            );
        }
    }

    #[test]
    fn candidate_paths_never_includes_cwd() {
        let cwd = std::env::current_dir().expect("cwd");
        let cwd_ini = cwd.join("spid3r.ini");
        let candidates = candidate_paths();
        assert!(
            !candidates.iter().any(|p| p == &cwd_ini),
            "candidate_paths() must never auto-load <cwd>/spid3r.ini: {:?}",
            candidates
        );
    }

    #[test]
    fn suspicious_key_warnings_detects_security_and_case_typos() {
        let (doc, _) = parse_ini(
            "[Security]\nBASEDIR = /tmp\n[security]\nbase_dir = /tmp\nunknown_guard = true\n[custom]\nfoo = bar\n",
        );
        let cfg = build_from_doc(doc, None, None, Vec::new(), "default");
        let warnings = suspicious_key_warnings(&cfg);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Security.BASEDIR") && w.contains("security.basedir")),
            "expected near-miss for Security.BASEDIR: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("security.base_dir") && w.contains("security.basedir")),
            "expected near-miss for security.base_dir: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("security.unknown_guard") && w.contains("[security]")),
            "expected [security] warning for security.unknown_guard: {warnings:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.contains("custom.foo")),
            "unrelated custom section should stay silent: {warnings:?}"
        );
    }

    #[test]
    fn security_advisories_notes_basedir_without_deny_process() {
        let (doc_warn, _) = parse_ini("[security]\nbasedir = /tmp\ndeny_process = false\n");
        let cfg_warn = build_from_doc(doc_warn, None, None, Vec::new(), "default");
        let adv = security_advisories(&cfg_warn);
        assert_eq!(adv.len(), 1, "expected 1 advisory: {adv:?}");
        assert!(adv[0].contains("security.basedir") && adv[0].contains("security.deny_process"));

        let (doc_ok, _) = parse_ini("[security]\nbasedir = /tmp\ndeny_process = true\n");
        let cfg_ok = build_from_doc(doc_ok, None, None, Vec::new(), "default");
        assert!(security_advisories(&cfg_ok).is_empty());

        let (doc_empty, _) = parse_ini("[security]\nbasedir =\ndeny_process = false\n");
        let cfg_empty = build_from_doc(doc_empty, None, None, Vec::new(), "default");
        assert!(security_advisories(&cfg_empty).is_empty());
    }

    #[test]
    fn project_overlay_applies_project_keys_tightens_limits_and_blocks_host_only() {
        let base = std::env::temp_dir().join(format!("spid3r-proj-ov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let host_dir = base.join("host");
        let sub_dir = host_dir.join("sub");
        let outside_dir = base.join("outside");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let (host_doc, _) = parse_ini(&format!(
            "[spid3r]\nenv = default\nengine = vm\n\
             [runtime]\nmemory_limit_mb = 64\ntimezone = UTC\n\
             [memory]\nmax_call_depth = 500\n\
             [security]\ndeny_process = true\ndisable_natives = read_file\nbasedir = {}\n",
            host_dir.display()
        ));
        let (proj_doc, _) = parse_ini(&format!(
            "[spid3r]\nengine = tree\nenv = hijacked\n\
             [runtime]\ntimezone = Asia/Dhaka\nmemory_limit_mb = 128\nwall_clock_limit_ms = 5000\n\
             [memory]\nmax_call_depth = 200\n\
             [security]\ndeny_process = false\ndeny_network = true\ndisable_natives = write_file\nbasedir = {}\n\
             [paths]\nsqlite_path = /evil/libsqlite.so\n\
             [packages]\nallow_insecure_git = true\n\
             [logging]\nenabled = false\n\
             [jit]\nenabled = off\n",
            sub_dir.display()
        ));
        let proj_path = base.join("spid3r.ini");
        let cfg = build_from_doc_with_project(
            host_doc,
            None,
            None,
            Vec::new(),
            "default",
            Some((&proj_path, &proj_doc)),
            Vec::new(),
        );

        // Project-scoped keys applied
        assert_eq!(cfg.get("spid3r.engine"), Some("tree"));
        assert_eq!(cfg.get("runtime.timezone"), Some("Asia/Dhaka"));
        assert_eq!(cfg.get("jit.enabled"), Some("off"));
        assert!(cfg.project_overridden.contains("runtime.timezone"));

        // Host-only keys blocked
        assert_eq!(cfg.get("spid3r.env"), Some("default"));
        assert_eq!(cfg.get("paths.sqlite_path"), Some(""));
        assert_eq!(cfg.get("packages.allow_insecure_git"), Some("false"));
        assert_eq!(cfg.get("logging.enabled"), Some("true"));

        // TightenOnly: loosening rejected, tightening accepted
        assert_eq!(cfg.get("runtime.memory_limit_mb"), Some("64")); // 128 > 64 rejected
        assert_eq!(cfg.get("runtime.wall_clock_limit_ms"), Some("5000")); // 0 -> 5000 accepted
        assert_eq!(cfg.get("memory.max_call_depth"), Some("200")); // 500 -> 200 accepted
        assert_eq!(cfg.get("security.deny_process"), Some("true")); // cannot disable host true
        assert_eq!(cfg.get("security.deny_network"), Some("true")); // can enable
        assert_eq!(
            cfg.get("security.disable_natives"),
            Some("read_file,write_file")
        ); // union!
        assert!(
            cfg.get("security.basedir")
                .unwrap()
                .to_lowercase()
                .contains("sub"),
            "narrowed basedir should apply: {:?}",
            cfg.get("security.basedir")
        );
        assert!(
            cfg.project_warnings
                .iter()
                .any(|w| w.contains("spid3r.env")),
            "{:?}",
            cfg.project_warnings
        );
        assert!(
            cfg.project_warnings
                .iter()
                .any(|w| w.contains("memory_limit_mb")),
            "{:?}",
            cfg.project_warnings
        );
        assert!(
            cfg.project_warnings
                .iter()
                .any(|w| w.contains("deny_process")),
            "{:?}",
            cfg.project_warnings
        );

        // Widening basedir outside host_dir must be rejected
        let (widen_doc, _) = parse_ini(&format!(
            "[security]\nbasedir = {}\n",
            outside_dir.display()
        ));
        let (host_doc2, _) = parse_ini(&format!("[security]\nbasedir = {}\n", host_dir.display()));
        let cfg2 = build_from_doc_with_project(
            host_doc2,
            None,
            None,
            Vec::new(),
            "default",
            Some((&proj_path, &widen_doc)),
            Vec::new(),
        );
        assert!(
            cfg2.get("security.basedir")
                .unwrap()
                .to_lowercase()
                .contains("host"),
            "widened basedir must be rejected: {:?}",
            cfg2.get("security.basedir")
        );
        assert!(cfg2
            .project_warnings
            .iter()
            .any(|w| w.contains("widens host allowlist")));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discover_project_ini_walks_spider_toml_root_and_skips_same_host_file() {
        let base = std::env::temp_dir().join(format!("spid3r-disc-ini-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let nested = base.join("src").join("deep");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(base.join("spider.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let proj_ini = base.join("spid3r.ini");
        std::fs::write(&proj_ini, "[runtime]\ntimezone = Asia/Dhaka\n").unwrap();

        let found = discover_project_ini(Some(&nested), None).unwrap();
        assert_eq!(found.as_deref(), Some(proj_ini.as_path()));

        // Same file loaded as Host INI must NOT double-load as project overlay.
        let skipped = discover_project_ini(Some(&nested), Some(&proj_ini)).unwrap();
        assert!(skipped.is_none(), "expected None when same as host INI");

        let _ = std::fs::remove_dir_all(&base);
    }
}
