//! Appended payloads: asset + source files stored inside a built executable.
//!
//! A `spid3r build --embed ...` binary carries its program source and its
//! `ui/` assets after the PE image, so the whole application ships as one
//! file. The Windows loader ignores data past the last section, and `link.exe`
//! has already written everything else by the time we append, so the image
//! stays valid.
//!
//! Layout:
//!
//! ```text
//! [ PE image ][ body ][ magic: 16 bytes ][ body_len: u64 LE ]
//! ```
//!
//! Or, when built with an Ed25519 signing key (`SPID3R_PAYLOAD_SIGN_KEY` /
//! `SPID3R_SIGN_KEY`), an authenticated v2 trailer (audit A-10):
//!
//! ```text
//! [ PE image ][ body ][ pk: 32 bytes ][ sig: 64 bytes ][ MAGIC_V2: 16 bytes ][ body_len: u64 LE ]
//! ```
//!
//! `body` is a flat list of entries:
//!
//! ```text
//! for each entry: name_len u32 LE | name utf8 | data_len u64 LE | data
//! ```
//!
//! The body is XOR-obfuscated. This is **not** encryption: the key ships in
//! the binary, so anyone willing to dump process memory recovers the source.
//! It only stops the source from showing up in `strings` output or a text
//! editor, which is what "no readable source" realistically buys.
//!
//! A v2 signature is verified against the key embedded in the same trailer, so
//! by itself it proves only integrity (the payload is internally consistent),
//! never publisher identity. Authenticity requires a trust pin
//! (`SPID3R_PAYLOAD_TRUST_PK`, or `trust_pks` passed to
//! [`read_filtered_with_trust_pks`]); without one, signed v2 payloads are
//! refused unless `SPID3R_PAYLOAD_ALLOW_UNPINNED=1` opts into integrity-only
//! mode (PKG-01).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Marks the start of the v1 trailer. Also identifies a file as carrying a
/// payload, so a plain executable is never mistaken for a packaged one.
const MAGIC: &[u8; 16] = b"SPID3R-PAYLOAD01";

/// Marks the start of an Ed25519-authenticated v2 payload trailer (audit A-10).
const MAGIC_V2: &[u8; 16] = b"SPID3R-PAYLOAD02";

/// Trailer size (v1): magic followed by the little-endian body length.
const TRAILER_LEN: u64 = 24;

/// Trailer size (v2): 32-byte Ed25519 pubkey + 64-byte signature + 16-byte
/// `MAGIC_V2` + 8-byte `body_len` LE.
const TRAILER_V2_LEN: u64 = 120;

/// One embedded file: its path (forward slashes, relative to the source
/// directory) and its raw contents.
pub type Entry = (String, Vec<u8>);

/// The entry that `spid3r build --bundle-runtime` fills with a copy of the
/// toolchain executable. `run_payload()` looks for exactly this name, so the
/// writer (`build`) and the reader (the runtime) must not drift apart.
pub const RUNTIME_ENTRY: &str = if cfg!(windows) {
    "__spid3r_runtime/spid3r.exe"
} else {
    "__spid3r_runtime/spid3r"
};

/// Prefix of the namespace `--bundle-runtime` owns.
const RUNTIME_PREFIX: &str = "__spid3r_runtime/";

/// Rolling XOR key. Obfuscation only — see the module docs.
const KEY: &[u8; 16] = b"sp1d3r-embed-key";

fn obfuscate(bytes: &mut [u8]) {
    for (i, b) in bytes.iter_mut().enumerate() {
        *b ^= KEY[i % KEY.len()] ^ ((i >> 8) as u8);
    }
}

/// Serialise entries into the on-disk body form.
///
/// Duplicate names are rejected: the reader folds entries into a map, so two
/// entries with one name would make which copy wins depend on iteration order
/// (`--embed ui --embed ui/index.html` produced exactly that).
fn encode_body(entries: &[Entry]) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (name, data) in entries {
        let name = name.replace('\\', "/");
        if !is_safe_entry_name(&name) {
            return Err(format!(
                "embedded path '{}' is not a safe relative path",
                name
            ));
        }
        if is_reserved_runtime_name(&name) {
            return Err(format!(
                "embedded path '{}' is reserved for the bundled runtime; only '{}' may live there",
                name, RUNTIME_ENTRY
            ));
        }
        if !seen.insert(name.clone()) {
            return Err(format!("duplicate embedded path '{}'", name));
        }
        let name_bytes = name.as_bytes();
        let name_len = u32::try_from(name_bytes.len())
            .map_err(|_| format!("embedded path '{}' is too long", name))?;
        body.extend_from_slice(&name_len.to_le_bytes());
        body.extend_from_slice(name_bytes);
        body.extend_from_slice(&(data.len() as u64).to_le_bytes());
        body.extend_from_slice(data);
    }
    Ok(body)
}

/// Parse a decoded body back into entries.
///
/// Every length is attacker-controlled (a payload is just bytes appended to a
/// file), so the arithmetic is checked: `at + name_len + 8` and `at + data_len`
/// would otherwise wrap on a crafted body and turn a malformed file into a
/// slice-index panic instead of a clean error.
fn decode_body(body: &[u8]) -> Result<Vec<Entry>, String> {
    decode_body_filtered(body, |_| true)
}

/// [`decode_body`], copying only the entries `keep` accepts.
///
/// A payload that carries the runtime (`--bundle-runtime`) is dominated by a
/// ~10 MB executable that the GUI side never needs and the launcher never needs
/// anything else from; parsing without copying keeps one copy out of memory.
fn decode_body_filtered(body: &[u8], keep: impl Fn(&str) -> bool) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    let mut at = 0usize;
    while at < body.len() {
        if body.len() - at < 4 {
            return Err("payload is truncated (entry name length)".to_string());
        }
        let name_len = u32::from_le_bytes(body[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        // The name and the 8 byte data length must still fit in what is left.
        name_len
            .checked_add(8)
            .and_then(|n| at.checked_add(n))
            .filter(|end| *end <= body.len())
            .ok_or_else(|| "payload is truncated (entry name)".to_string())?;
        let name = String::from_utf8(body[at..at + name_len].to_vec())
            .map_err(|_| "payload contains a non-UTF-8 path".to_string())?;
        if !is_safe_entry_name(&name) {
            return Err(format!("payload contains an unsafe entry path '{}'", name));
        }
        at += name_len;
        let data_len = u64::from_le_bytes(body[at..at + 8].try_into().unwrap());
        at += 8;
        let data_len = usize::try_from(data_len)
            .map_err(|_| format!("payload entry '{}' is too large for this platform", name))?;
        let end = at
            .checked_add(data_len)
            .filter(|end| *end <= body.len())
            .ok_or_else(|| format!("payload is truncated (contents of '{}')", name))?;
        if keep(&name) {
            entries.push((name, body[at..end].to_vec()));
        }
        at = end;
    }
    Ok(entries)
}

/// Reject entry names that could escape the payload's flat namespace.
///
/// Builds only ever write forward-slash paths relative to the source
/// directory, so anything absolute, containing a `..` segment or a backslash
/// (a Windows separator that would alias two distinct keys) is corruption or
/// tampering, not a payload this tool wrote.
fn is_safe_entry_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('/') || name.contains('\\') {
        return false;
    }
    if name.len() >= 2 && name.as_bytes()[1] == b':' {
        return false; // C:...
    }
    !name.split('/').any(|seg| seg == ".." || seg.is_empty())
}

/// Is `name` inside the namespace `--bundle-runtime` reserves for itself,
/// under a name the launcher will not recognise?
///
/// `run_payload()` extracts and executes exactly [`RUNTIME_ENTRY`], and it
/// does so whether or not `--bundle-runtime` was used. So `--embed
/// __spid3r_runtime/spid3r.exe=some-other-program` would otherwise let a build
/// smuggle an arbitrary executable into the slot the launcher trusts. Only the
/// entry the builder legitimately appends may use that namespace.
fn is_reserved_runtime_name(name: &str) -> bool {
    name.starts_with(RUNTIME_PREFIX) && name != RUNTIME_ENTRY
}

#[derive(Debug, Clone, Copy)]
struct PayloadRange {
    start: u64,
    body_len: u64,
    auth: Option<([u8; 32], [u8; 64])>,
}

/// Domain-separated SHA-256 digest signed by v2 Ed25519 payload trailers.
fn payload_signing_digest(obfuscated_body: &[u8]) -> [u8; 32] {
    let mut h = crate::pkg::sha256::Sha256Hasher::new();
    h.update(b"SPID3R-PAYLOAD02\0");
    h.update(&(obfuscated_body.len() as u64).to_le_bytes());
    h.update(obfuscated_body);
    h.finalize()
}

/// Parse a 32-byte seed (64 hex chars) or 64-byte secret (128 hex chars, using
/// the leading 32-byte seed) into `[u8; 32]`.
pub fn parse_seed_hex(hex_str: &str, label: &str) -> Result<[u8; 32], String> {
    let bytes = crate::pkg::sha256::hex_decode(hex_str.trim())
        .ok_or_else(|| format!("{}: signing key must be valid hex", label))?;
    if bytes.len() != 32 && bytes.len() != 64 {
        return Err(format!(
            "{}: signing key must be 32-byte seed (64 hex chars) or 64-byte secret (128 hex chars), got {} bytes",
            label,
            bytes.len()
        ));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&bytes[..32]);
    Ok(seed)
}

/// Maximum embedded payload body size accepted before allocating (512 MiB).
const MAX_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;

/// Parse comma-separated 64-hex Ed25519 public keys.
/// Fails closed if `raw` is non-empty (trimmed) yet yields zero valid keys.
fn parse_trust_pks_str(raw: &str) -> Result<Vec<[u8; 32]>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bytes = crate::pkg::sha256::hex_decode(trimmed).ok_or_else(|| {
            format!(
                "SPID3R_PAYLOAD_TRUST_PK: invalid hex public key '{}'",
                trimmed
            )
        })?;
        let arr: [u8; 32] = bytes.try_into().map_err(|_| {
            format!(
                "SPID3R_PAYLOAD_TRUST_PK: public key '{}' must decode to 32 bytes",
                trimmed
            )
        })?;
        out.push(arr);
    }
    if out.is_empty() {
        return Err("SPID3R_PAYLOAD_TRUST_PK is set but contains no valid public keys".to_string());
    }
    Ok(out)
}

/// Parse comma-separated 64-hex Ed25519 public keys from `SPID3R_PAYLOAD_TRUST_PK`.
pub fn parse_trust_pks_from_env() -> Result<Vec<[u8; 32]>, String> {
    match std::env::var("SPID3R_PAYLOAD_TRUST_PK") {
        Ok(raw) => parse_trust_pks_str(&raw),
        Err(_) => Ok(Vec::new()),
    }
}

/// Where the payload body starts, if `exe` carries one.
fn body_range(exe: &Path) -> Result<Option<PayloadRange>, String> {
    let mut file =
        File::open(exe).map_err(|e| format!("cannot open '{}': {}", exe.display(), e))?;
    let len = file
        .metadata()
        .map_err(|e| format!("cannot stat '{}': {}", exe.display(), e))?
        .len();
    if len < TRAILER_LEN {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-(TRAILER_LEN as i64)))
        .map_err(|e| format!("cannot seek in '{}': {}", exe.display(), e))?;
    let mut trailer = [0u8; 24];
    file.read_exact(&mut trailer)
        .map_err(|e| format!("cannot read the trailer of '{}': {}", exe.display(), e))?;
    let body_len = u64::from_le_bytes(trailer[16..24].try_into().unwrap());
    if &trailer[..16] == MAGIC {
        // Checked: a crafted trailer can claim u64::MAX bytes, and
        // `body_len + TRAILER_LEN` would wrap in release builds and pass the
        // guard below, turning a bad file into a wild seek.
        let total = body_len
            .checked_add(TRAILER_LEN)
            .filter(|total| *total <= len)
            .ok_or_else(|| {
                format!(
                    "'{}' claims a {} byte payload but is only {} bytes long",
                    exe.display(),
                    body_len,
                    len
                )
            })?;
        return Ok(Some(PayloadRange {
            start: len - total,
            body_len,
            auth: None,
        }));
    }
    if &trailer[..16] == MAGIC_V2 {
        if len < TRAILER_V2_LEN {
            return Err(format!(
                "'{}' has a truncated v2 payload trailer",
                exe.display()
            ));
        }
        let total = body_len
            .checked_add(TRAILER_V2_LEN)
            .filter(|total| *total <= len)
            .ok_or_else(|| {
                format!(
                    "'{}' claims a {} byte payload but is only {} bytes long",
                    exe.display(),
                    body_len,
                    len
                )
            })?;
        file.seek(SeekFrom::End(-(TRAILER_V2_LEN as i64)))
            .map_err(|e| format!("cannot seek in '{}': {}", exe.display(), e))?;
        let mut pk = [0u8; 32];
        let mut sig = [0u8; 64];
        file.read_exact(&mut pk)
            .map_err(|e| format!("cannot read payload pubkey of '{}': {}", exe.display(), e))?;
        file.read_exact(&mut sig).map_err(|e| {
            format!(
                "cannot read payload signature of '{}': {}",
                exe.display(),
                e
            )
        })?;
        return Ok(Some(PayloadRange {
            start: len - total,
            body_len,
            auth: Some((pk, sig)),
        }));
    }
    Ok(None)
}

/// Append `entries` to the executable at `exe` (v1 integrity-less trailer).
///
/// An existing payload (v1 or v2) is replaced rather than stacked, so rebuilding
/// the same output path does not grow the file on every run.
pub fn append(exe: &Path, entries: &[Entry]) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut body = encode_body(entries)?;
    obfuscate(&mut body);

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(exe)
        .map_err(|e| format!("cannot open '{}' for embedding: {}", exe.display(), e))?;

    // Drop a payload left by an earlier build before writing the new one.
    if let Some(range) = body_range(exe)? {
        file.set_len(range.start)
            .map_err(|e| format!("cannot truncate '{}': {}", exe.display(), e))?;
    }

    file.seek(SeekFrom::End(0))
        .map_err(|e| format!("cannot seek in '{}': {}", exe.display(), e))?;
    file.write_all(&body)
        .map_err(|e| format!("cannot write the payload to '{}': {}", exe.display(), e))?;
    file.write_all(MAGIC)
        .map_err(|e| format!("cannot write the payload to '{}': {}", exe.display(), e))?;
    file.write_all(&(body.len() as u64).to_le_bytes())
        .map_err(|e| format!("cannot write the payload to '{}': {}", exe.display(), e))?;
    file.flush()
        .map_err(|e| format!("cannot flush '{}': {}", exe.display(), e))?;
    Ok(())
}

/// Append `entries` to `exe` with an Ed25519-signed v2 trailer (audit A-10).
/// Returns the 32-byte Ed25519 public key used to sign the payload.
pub fn append_signed(exe: &Path, entries: &[Entry], seed: &[u8; 32]) -> Result<[u8; 32], String> {
    if entries.is_empty() {
        return Err("cannot sign an empty payload".to_string());
    }
    let (pk, sk) = crate::pkg::ed25519::keypair_from_seed(seed);
    let mut body = encode_body(entries)?;
    obfuscate(&mut body);
    let digest = payload_signing_digest(&body);
    let sig = crate::pkg::ed25519::sign(&sk, &digest)?;

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(exe)
        .map_err(|e| format!("cannot open '{}' for embedding: {}", exe.display(), e))?;

    if let Some(range) = body_range(exe)? {
        file.set_len(range.start)
            .map_err(|e| format!("cannot truncate '{}': {}", exe.display(), e))?;
    }

    file.seek(SeekFrom::End(0))
        .map_err(|e| format!("cannot seek in '{}': {}", exe.display(), e))?;
    file.write_all(&body)
        .map_err(|e| format!("cannot write the payload to '{}': {}", exe.display(), e))?;
    file.write_all(&pk)
        .map_err(|e| format!("cannot write payload pubkey to '{}': {}", exe.display(), e))?;
    file.write_all(&sig).map_err(|e| {
        format!(
            "cannot write payload signature to '{}': {}",
            exe.display(),
            e
        )
    })?;
    file.write_all(MAGIC_V2)
        .map_err(|e| format!("cannot write the payload to '{}': {}", exe.display(), e))?;
    file.write_all(&(body.len() as u64).to_le_bytes())
        .map_err(|e| format!("cannot write the payload to '{}': {}", exe.display(), e))?;
    file.flush()
        .map_err(|e| format!("cannot flush '{}': {}", exe.display(), e))?;
    Ok(pk)
}

/// Read every entry embedded in `exe`. `Ok(None)` means the file has no
/// payload at all, which is the normal case for a plain executable.
pub fn read(exe: &Path) -> Result<Option<Vec<Entry>>, String> {
    read_filtered(exe, |_| true)
}

/// Read the payload, keeping only the entries `keep` accepts, honoring
/// `SPID3R_PAYLOAD_TRUST_PK` when set and always verifying v2 signatures.
///
/// The body is parsed in full (so a malformed payload is still reported) but
/// only the kept entries are copied.
///
/// A v2 payload carries its own public key, so an unpinned signature proves
/// integrity only — never publisher identity (PKG-01). With no trust pin
/// configured, a signed v2 payload is refused unless the operator explicitly
/// opts in to integrity-only mode with `SPID3R_PAYLOAD_ALLOW_UNPINNED=1`
/// (local development / self-signed bundles). Unsigned v1 payloads keep
/// working when no pin is configured.
pub fn read_filtered(
    exe: &Path,
    keep: impl Fn(&str) -> bool,
) -> Result<Option<Vec<Entry>>, String> {
    let trust_pks = parse_trust_pks_from_env()?;
    let allow_unpinned_signed = std::env::var("SPID3R_PAYLOAD_ALLOW_UNPINNED")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    read_filtered_policy(exe, keep, &trust_pks, allow_unpinned_signed)
}

/// Read the payload with an explicit list of trusted Ed25519 public keys.
/// When `trust_pks` is non-empty, unsigned v1 payloads and v2 payloads signed
/// by any unlisted key are rejected fail-closed.
///
/// When `trust_pks` is empty this is equivalent to
/// `read_filtered_policy(exe, keep, &[], false)`: unsigned v1 payloads are
/// accepted, but an unpinned signed v2 payload is refused because its embedded
/// key is not an authentication anchor (PKG-01). Use [`read_filtered_policy`]
/// with `allow_unpinned_signed = true` to accept self-signed v2 payloads in
/// integrity-only mode.
pub fn read_filtered_with_trust_pks(
    exe: &Path,
    keep: impl Fn(&str) -> bool,
    trust_pks: &[[u8; 32]],
) -> Result<Option<Vec<Entry>>, String> {
    read_filtered_policy(exe, keep, trust_pks, false)
}

/// Core payload reader.
///
/// * `trust_pks` non-empty — payload must be a v2 signature by one of these
///   keys; unsigned v1 and unlisted signers fail closed.
/// * `trust_pks` empty + `allow_unpinned_signed == false` — unsigned v1 is
///   accepted (dev mode), a signed v2 payload is refused (no trust anchor).
/// * `trust_pks` empty + `allow_unpinned_signed == true` — unsigned v1 and
///   self-signed v2 are accepted; the v2 signature is still verified so
///   corrupted payloads are rejected, but it only proves integrity.
pub fn read_filtered_policy(
    exe: &Path,
    keep: impl Fn(&str) -> bool,
    trust_pks: &[[u8; 32]],
    allow_unpinned_signed: bool,
) -> Result<Option<Vec<Entry>>, String> {
    let Some(range) = body_range(exe)? else {
        return Ok(None);
    };
    let len_usize = usize::try_from(range.body_len)
        .ok()
        .filter(|&n| n <= MAX_PAYLOAD_BYTES)
        .ok_or_else(|| {
            format!(
                "payload of '{}' ({} bytes) exceeds the {} byte limit",
                exe.display(),
                range.body_len,
                MAX_PAYLOAD_BYTES
            )
        })?;
    let mut file =
        File::open(exe).map_err(|e| format!("cannot open '{}': {}", exe.display(), e))?;
    file.seek(SeekFrom::Start(range.start))
        .map_err(|e| format!("cannot seek in '{}': {}", exe.display(), e))?;
    let mut body = vec![0u8; len_usize];
    file.read_exact(&mut body)
        .map_err(|e| format!("cannot read the payload of '{}': {}", exe.display(), e))?;

    match range.auth {
        Some((pk, sig)) => {
            if trust_pks.is_empty() {
                if !allow_unpinned_signed {
                    return Err(format!(
                        "payload of '{}' is signed by {} but no trust pin is configured; \
                         set SPID3R_PAYLOAD_TRUST_PK to the expected Ed25519 public key \
                         (or SPID3R_PAYLOAD_ALLOW_UNPINNED=1 for an integrity-only local run)",
                        exe.display(),
                        crate::pkg::sha256::hex_encode(&pk)
                    ));
                }
            } else if !trust_pks.iter().any(|t| t == &pk) {
                return Err(format!(
                    "payload of '{}' is signed by untrusted Ed25519 key {}",
                    exe.display(),
                    crate::pkg::sha256::hex_encode(&pk)
                ));
            }
            let digest = payload_signing_digest(&body);
            if !crate::pkg::ed25519::verify(&pk, &digest, &sig) {
                return Err(format!(
                    "payload of '{}' failed Ed25519 signature verification",
                    exe.display()
                ));
            }
        }
        None => {
            if !trust_pks.is_empty() {
                return Err(format!(
                    "unsigned v1 payload in '{}' refused: SPID3R_PAYLOAD_TRUST_PK requires a signed v2 payload",
                    exe.display()
                ));
            }
        }
    }

    obfuscate(&mut body);
    decode_body_filtered(&body, keep).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<(String, Vec<u8>)> {
        vec![
            (
                "app.matrix".to_string(),
                b"fn main() { return 0; }".to_vec(),
            ),
            ("ui/index.html".to_string(), b"<html></html>".to_vec()),
            ("ui/app.js".to_string(), b"console.log(1)".to_vec()),
        ]
    }

    #[test]
    fn body_round_trips() {
        let entries = sample();
        let body = encode_body(&entries).unwrap();
        assert_eq!(decode_body(&body).unwrap(), entries);
    }

    #[test]
    fn obfuscation_is_reversible_and_hides_text() {
        let mut bytes = b"study_planner.matrix".to_vec();
        let original = bytes.clone();
        obfuscate(&mut bytes);
        assert_ne!(bytes, original);
        assert!(
            !bytes.windows(7).any(|w| w == b"planner"),
            "obfuscated bytes still contain readable text"
        );
        obfuscate(&mut bytes);
        assert_eq!(bytes, original);
    }

    #[test]
    fn decode_rejects_truncation() {
        let entries = sample();
        let body = encode_body(&entries).unwrap();
        assert!(decode_body(&body[..body.len() - 3]).is_err());
    }

    /// A payload is just bytes appended to a file, so every length field is
    /// attacker-controlled. A huge `data_len` used to wrap `at + data_len` and
    /// panic on the slice index; it must be a clean error.
    #[test]
    fn decode_rejects_impossible_lengths_without_panicking() {
        let mut body = Vec::new();
        body.extend_from_slice(&4u32.to_le_bytes());
        body.extend_from_slice(b"a.js");
        body.extend_from_slice(&u64::MAX.to_le_bytes());
        let err = decode_body(&body).expect_err("u64::MAX length must be rejected");
        assert!(
            err.contains("truncated") || err.contains("too large"),
            "{}",
            err
        );

        // name_len larger than the buffer
        let mut body = Vec::new();
        body.extend_from_slice(&u32::MAX.to_le_bytes());
        body.extend_from_slice(b"x");
        assert!(decode_body(&body).is_err());
    }

    #[test]
    fn decode_rejects_paths_that_escape_the_payload() {
        for bad in [
            "../evil.js",
            "ui/../../evil.js",
            "/etc/passwd",
            "C:/x.js",
            "ui\\x.js",
            "",
        ] {
            let mut body = Vec::new();
            body.extend_from_slice(&(bad.len() as u32).to_le_bytes());
            body.extend_from_slice(bad.as_bytes());
            body.extend_from_slice(&1u64.to_le_bytes());
            body.push(b'x');
            assert!(
                decode_body(&body).is_err(),
                "entry name {:?} must be rejected",
                bad
            );
        }
    }

    #[test]
    fn encode_rejects_duplicate_names() {
        let dup = vec![
            ("ui/index.html".to_string(), b"a".to_vec()),
            ("ui/index.html".to_string(), b"b".to_vec()),
        ];
        let err = encode_body(&dup).expect_err("duplicates must be rejected");
        assert!(err.contains("duplicate"), "{}", err);
    }

    /// `--bundle-runtime` owns `__spid3r_runtime/` because the launcher
    /// extracts and executes whatever sits at [`RUNTIME_ENTRY`]. A build must
    /// not be able to point that slot at an arbitrary file with `--embed`.
    #[test]
    fn encode_rejects_foreign_entries_in_the_runtime_namespace() {
        let smuggled = vec![(
            "__spid3r_runtime/some-other-program".to_string(),
            b"payload".to_vec(),
        )];
        let err = encode_body(&smuggled).expect_err("the runtime namespace is reserved");
        assert!(err.contains("reserved"), "{}", err);

        // The real runtime entry stays valid: that is what `--bundle-runtime`
        // appends.
        let real = vec![(RUNTIME_ENTRY.to_string(), b"runtime".to_vec())];
        assert_eq!(decode_body(&encode_body(&real).unwrap()).unwrap(), real);

        // A file that merely shares the prefix is not in the namespace.
        let neighbour = vec![("__spid3r_runtime_notes.md".to_string(), b"x".to_vec())];
        assert!(encode_body(&neighbour).is_ok());
    }

    /// A trailer that claims more bytes than the file holds must be a clean
    /// error, not an arithmetic wrap followed by a wild seek.
    #[test]
    fn trailer_with_impossible_length_is_rejected() {
        let dir = std::env::temp_dir().join(format!("spid3r_payload_len_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("bad.exe");
        let mut bytes = vec![0u8; 64];
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&u64::MAX.to_le_bytes());
        std::fs::write(&exe, &bytes).unwrap();
        assert!(read(&exe).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_file_has_no_payload() {
        let dir = std::env::temp_dir().join(format!("spid3r_payload_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain.bin");
        std::fs::write(&plain, vec![0u8; 512]).unwrap();
        assert!(read(&plain).unwrap().is_none());

        let short = dir.join("short.bin");
        std::fs::write(&short, b"hi").unwrap();
        assert!(read(&short).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_read_and_replace() {
        let dir = std::env::temp_dir().join(format!("spid3r_payload_rw_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("app.exe");
        std::fs::write(&exe, vec![0x4d, 0x5a, 0x90, 0x00]).unwrap();

        append(&exe, &sample()).unwrap();
        assert_eq!(read(&exe).unwrap().unwrap(), sample());

        let second = vec![("only.matrix".to_string(), b"x".to_vec())];
        append(&exe, &second).unwrap();
        assert_eq!(read(&exe).unwrap().unwrap(), second);

        // The original image must survive at the front of the file.
        let bytes = std::fs::read(&exe).unwrap();
        assert_eq!(&bytes[..4], &[0x4d, 0x5a, 0x90, 0x00]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signed_v2_roundtrip_tamper_and_trust_pk_enforcement() {
        let dir = std::env::temp_dir().join(format!("spid3r_payload_v2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("app.exe");
        std::fs::write(&exe, vec![0x4d, 0x5a, 0x90, 0x00]).unwrap();

        let seed = [0x42u8; 32];
        let other_pk = [0x99u8; 32];

        // 1. Start with unsigned v1; trust_pks non-empty must refuse it.
        append(&exe, &sample()).unwrap();
        assert!(read_filtered_with_trust_pks(&exe, |_| true, &[]).is_ok());
        let err_v1 = read_filtered_with_trust_pks(&exe, |_| true, &[other_pk])
            .expect_err("unsigned v1 must be refused when trust_pks is non-empty");
        assert!(err_v1.contains("unsigned v1"), "{err_v1}");

        // 2. Replace with signed v2. PKG-01: an unpinned signed payload is
        //    refused because its embedded key is not a trust anchor; it only
        //    runs with a matching trust pin or an explicit integrity-only
        //    opt-in.
        let pk = append_signed(&exe, &sample(), &seed).unwrap();
        let err_unpinned = read_filtered_with_trust_pks(&exe, |_| true, &[])
            .expect_err("unpinned signed v2 payload must be refused");
        assert!(err_unpinned.contains("no trust pin"), "{err_unpinned}");
        assert_eq!(
            read_filtered_policy(&exe, |_| true, &[], true)
                .unwrap()
                .unwrap(),
            sample(),
            "explicit integrity-only opt-in still runs self-signed payloads"
        );
        assert_eq!(
            read_filtered_with_trust_pks(&exe, |_| true, &[pk])
                .unwrap()
                .unwrap(),
            sample()
        );

        // 3. Untrusted signer key must fail closed.
        let err_untrusted = read_filtered_with_trust_pks(&exe, |_| true, &[other_pk])
            .expect_err("untrusted signer key must fail");
        assert!(err_untrusted.contains("untrusted"), "{err_untrusted}");

        // 4. Flipping one byte inside the payload body must fail Ed25519 verification.
        let mut raw = std::fs::read(&exe).unwrap();
        raw[5] ^= 0x01;
        std::fs::write(&exe, &raw).unwrap();
        let err_tamper = read_filtered_with_trust_pks(&exe, |_| true, &[pk])
            .expect_err("tampered v2 payload must fail signature verification");
        assert!(
            err_tamper.contains("Ed25519 signature verification"),
            "{err_tamper}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trust_pk_parser_fails_closed_on_comma_only_input() {
        assert!(parse_trust_pks_str("").unwrap().is_empty());
        assert!(parse_trust_pks_str("   ").unwrap().is_empty());
        let err = parse_trust_pks_str(",,,").expect_err("comma-only trust_pk must fail closed");
        assert!(err.contains("no valid public keys"), "{err}");
    }
}
