// hash.mt — content hashing for spkm.
//
// The registry tree hash covers every file under src/ as:
//   sha256( concat( sorted_rel_path, 0x00, file_bytes, 0x00 ) )
// with "/" separators on all platforms. This scheme was verified byte-exact
// against the live registry (nettools 0.1.2 => 5011ba65...).

import "util" as util;

// ---------------------------------------------------------------------------
// byte helpers
// ---------------------------------------------------------------------------

/// ASCII/Latin-1 decode of a byte range (header fields, names — 0..255 map
/// to the first 256 Unicode code points).
public fn bytes_to_latin1(b: bytes, start: int, end: int) -> string {
    let out = "";
    let i = start;
    while i < end {
        out = out + chr(b.get(i));
        i += 1;
    }
    return out;
}

/// Encode a string (code points 0..255) into bytes.
public fn latin1_to_bytes(s: string) -> bytes {
    let ints = list();
    let i = 0;
    while i < len(s) {
        ints.push(ord(s.slice(i, i + 1)));
        i += 1;
    }
    return bytes(ints);
}

/// UTF-8 text file bytes -> string. For source files pulled from tars.
/// (read_file is used where possible; this handles bytes we already have.)
public fn utf8_decode(b: bytes) -> string {
    // Re-decode via the file system for full UTF-8 correctness: write to a
    // scratch file only when needed. Fast path: pure ASCII.
    let is_ascii = true;
    let n = len(b);
    let i = 0;
    while i < n {
        if b.get(i) > 127 {
            is_ascii = false;
            break;
        }
        i += 1;
    }
    if is_ascii {
        return bytes_to_latin1(b, 0, n);
    }
    return utf8_decode_slow(b);
}

// Scratch file name used for the UTF-8 slow path (single-threaded use).
const UTF8_SCRATCH: string = ".spkm-utf8-scratch.tmp";

fn utf8_decode_slow(b: bytes) -> string {
    try {
        write_bytes(UTF8_SCRATCH, b);
        let res = read_file(UTF8_SCRATCH);
        try {
            file_delete(UTF8_SCRATCH);
        } catch (_e) {}
        if res.is_ok() {
            return string(res.unwrap());
        }
    } catch (_e) {}
    return bytes_to_latin1(b, 0, len(b));
}

/// hex -> bytes
public fn hex_to_bytes(h: string) -> bytes {
    return hex_decode(string(h).trim());
}

// ---------------------------------------------------------------------------
// file hashing
// ---------------------------------------------------------------------------

/// SHA-256 of a file's raw bytes (hex).
public fn sha256_file(path: string) {
    let res = read_bytes(path);
    if res.is_err() {
        return err("cannot read " + path + ": " + string(res.unwrap_err()));
    }
    return ok(sha256(res.unwrap()));
}

/// SHA-256 of a text string (hex).
public fn sha256_text(text: string) -> string {
    return sha256(string(text));
}

// ---------------------------------------------------------------------------
// registry tree hash
// ---------------------------------------------------------------------------

/// Compute the registry tree hash over a list of absolute file paths and
/// their relative names (relative to src/). files is a list of
/// map("abs", absolute_path, "rel", relative_name).
public fn tree_hash(files: list) {
    // entries sorted by rel path
    let rels = list();
    let by_rel = map();
    let i = 0;
    while i < len(files) {
        let f = files[i];
        let rel = string(f["rel"]).replace("\\", "/");
        rels.push(rel);
        by_rel.set(rel, string(f["abs"]));
        i += 1;
    }
    rels.sort();

    try {
        // Accumulate the preimage in a growing byte buffer via push
        // (package sources are small text files; well within limits).
        let buf = bytes(list());
        let i = 0;
        while i < len(rels) {
            let rel = string(rels[i]);
            let content_res = read_bytes(string(by_rel[rel]));
            if content_res.is_err() {
                return err("cannot read " + string(by_rel[rel]) + ": " + string(content_res.unwrap_err()));
            }
            append_bytes(buf, latin1_to_bytes(rel));
            buf.push(0);
            append_bytes(buf, content_res.unwrap());
            buf.push(0);
            i += 1;
        }
        return ok(sha256(buf));
    } catch (e) {
        return err("tree hash failed: " + string(e));
    }
}

/// Compute the registry tree hash directly from in-memory entries:
/// list of map("rel", relative_name, "data", bytes). Avoids temp disk I/O.
public fn tree_hash_entries(entries: list) {
    let rels = list();
    let by_rel = map();
    let i = 0;
    while i < len(entries) {
        let e = entries[i];
        let rel = string(e["rel"]).replace("\\", "/");
        rels.push(rel);
        by_rel.set(rel, e["data"]);
        i += 1;
    }
    rels.sort();
    try {
        let buf = bytes(list());
        let j = 0;
        while j < len(rels) {
            let rel = string(rels[j]);
            append_bytes(buf, latin1_to_bytes(rel));
            buf.push(0);
            append_bytes(buf, by_rel[rel]);
            buf.push(0);
            j += 1;
        }
        return ok(sha256(buf));
    } catch (e) {
        return err("tree hash failed: " + string(e));
    }
}

/// Concatenate bytes objects in place (b = b + x) — spid3r bytes have no
/// concat method, so we extend via the int list.
public fn append_bytes(buf: bytes, more: bytes) {
    let extra = more.to_list();
    let i = 0;
    while i < len(extra) {
        buf.push(int(extra[i]));
        i += 1;
    }
    return true;
}

/// Tree hash over a directory tree (rel paths relative to `root`, which
/// corresponds to the package's src/ directory).
public fn tree_hash_dir(root: string) {
    let wf = util.walk_files(root);
    if wf.is_err() {
        return wf;
    }
    let rels = wf.unwrap();
    let files = list();
    let i = 0;
    while i < len(rels) {
        // direct concat (VM rope-bug workaround; see README known-issues)
        files.push(map("rel", string(rels[i]), "abs", root + "/" + string(rels[i])));
        i += 1;
    }
    return tree_hash(files);
}
