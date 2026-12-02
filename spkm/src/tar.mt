// tar.mt — ustar archive reader and deterministic writer in pure Spid3r.
//
// Reader: streaming over an in-memory byte buffer, 512-byte header blocks,
// ustar prefix + GNU 'L' long names, fail-closed extraction policy
// (no traversal, no absolute paths, no links/devices, no executable or
// web-asset extensions, size caps).
//
// Writer: byte-deterministic ustar output (sorted entries, mtime 0,
// uid/gid 0) — same layout the registry publish bot produces:
//   spider.toml + src/...

import "hash" as hash;
import "util" as util;

const BLOCK: int = 512;
const MAX_TAR_BYTES: int = 134217728;        // 128 MiB archive
const MAX_TOTAL_UNPACKED: int = 268435456;   // 256 MiB unpacked
const MAX_FILES: int = 10000;
const MAX_FILE_BYTES: int = 134217728;       // 128 MiB single file

// Extensions the registry publish policy rejects; the installer mirrors the
// policy as defense-in-depth (plus executables/scripts).
const REJECTED_EXTS: string = "html,js,mjs,cjs,css,svg,wasm,php,key,exe,dll,so,dylib,msi,bat,cmd,ps1,com,scr,vbs,jar,class,pyc";

fn octal_field(b: bytes, start: int, length: int) -> int {
    // parse octal ASCII digits, skipping leading spaces/NULs
    let value = 0;
    let i = start;
    let seen_digit = false;
    while i < start + length {
        let c = b.get(i);
        if c == 0 or c == 32 {
            if seen_digit {
                break;
            }
            i += 1;
            continue;
        }
        if c < 48 or c > 55 {
            // non-octal terminator
            break;
        }
        seen_digit = true;
        value = value * 8 + (c - 48);
        i += 1;
    }
    return value;
}

fn header_name(b: bytes, start: int) -> string {
    // NUL-terminated name field (0..100)
    let end = 0;
    let i = start;
    while i < start + 100 {
        if b.get(i) == 0 {
            break;
        }
        end += 1;
        i += 1;
    }
    return hash.bytes_to_latin1(b, start, start + end);
}

fn header_prefix(b: bytes, start: int) -> string {
    let end = 0;
    let i = start + 345;
    while i < start + 500 {
        if b.get(i) == 0 {
            break;
        }
        end += 1;
        i += 1;
    }
    return hash.bytes_to_latin1(b, start + 345, start + 345 + end);
}

fn verify_checksum(b: bytes, start: int) -> bool {
    let stored = octal_field(b, start + 148, 8);
    let sum = 0;
    let i = start;
    while i < start + BLOCK {
        if i - start >= 148 and i - start < 156 {
            sum += 32;  // chksum field counts as spaces
        } else {
            sum += b.get(i);
        }
        i += 1;
    }
    return sum == stored;
}

fn is_zero_block(b: bytes, start: int) -> bool {
    let i = start;
    while i < start + BLOCK {
        if b.get(i) != 0 {
            return false;
        }
        i += 1;
    }
    return true;
}

fn normalize_entry_name(raw: string) {
    // reject absolute paths, drive letters, traversal
    let name = string(raw).replace("\\", "/");
    if len(name) == 0 {
        return err("archive entry with empty name");
    }
    if name.starts_with("/") {
        return err("archive entry with absolute path: " + name);
    }
    if len(name) >= 2 {
        let c0 = name.slice(0, 1);
        let c1 = name.slice(1, 2);
        if c1 == ":" {
            if c0 >= "a" and c0 <= "z" {
                return err("archive entry with drive path: " + name);
            }
            if c0 >= "A" and c0 <= "Z" {
                return err("archive entry with drive path: " + name);
            }
        }
    }
    let parts = name.split("/");
    let clean = list();
    let i = 0;
    while i < len(parts) {
        let p = string(parts[i]);
        if len(p) == 0 or p == "." {
            i += 1;
            continue;
        }
        if p == ".." {
            return err("archive entry with path traversal: " + name);
        }
        clean.push(p);
        i += 1;
    }
    if len(clean) == 0 {
        return err("archive entry resolves to empty path: " + name);
    }
    return ok(clean.join("/"));
}

fn extension_rejected(name: string) -> bool {
    let e = util.ext_of(name);
    if len(e) == 0 {
        return false;
    }
    let parts = REJECTED_EXTS.split(",");
    let i = 0;
    while i < len(parts) {
        if e == string(parts[i]) {
            return true;
        }
        i += 1;
    }
    return false;
}

/// Parse a ustar archive into a list of regular-file entries:
/// list of map("name", name, "size", size, "data", bytes).
/// Directories are skipped; links/devices/pax raise errors; GNU long names
/// ('L') and ustar prefixes are supported.
public fn read_tar(tar_path: string) {
    if not file_exists(tar_path) {
        return err("archive not found: " + tar_path);
    }
    let size_res = file_size(tar_path);
    if size_res.is_ok() {
        if int(size_res.unwrap()) > MAX_TAR_BYTES {
            return err("archive too large: " + tar_path);
        }
    }
    let raw_res = read_bytes(tar_path);
    if raw_res.is_err() {
        return err("cannot read archive: " + string(raw_res.unwrap_err()));
    }
    let buf = raw_res.unwrap();
    let total = len(buf);

    let entries = list();
    let seen_names = map();
    let long_name = "";
    let offset = 0;
    let files_seen = 0;
    let unpacked = 0;

    while offset + BLOCK <= total {
        if is_zero_block(buf, offset) {
            break;
        }
        if not verify_checksum(buf, offset) {
            return err("corrupt archive: bad header checksum at block " + string(offset / BLOCK));
        }
        let typeflag = buf.get(offset + 156);
        let size = octal_field(buf, offset + 124, 12);
        let data_start = offset + BLOCK;
        let data_end = data_start + size;
        if data_end > total {
            return err("corrupt archive: truncated data block");
        }

        if typeflag == 76 {
            // 'L' GNU long name: data is the name of the NEXT entry
            long_name = hash.bytes_to_latin1(buf, data_start, data_start + size);
            let nl = long_name.index_of("\u{0}");
            if nl > 0 {
                long_name = long_name.slice(0, nl);
            }
            long_name = long_name.trim();
            offset = data_start + ((size + BLOCK - 1) / BLOCK) * BLOCK;
            continue;
        }
        if typeflag == 120 or typeflag == 103 {
            // 'x'/'g' pax extended headers — not produced by the registry bot
            return err("unsupported archive: pax headers not allowed");
        }
        if typeflag == 50 or typeflag == 49 or typeflag == 51 or typeflag == 52 or typeflag == 54 {
            // '2' symlink, '1' hardlink, '3'/'4' char/block devices, '6' fifo
            return err("archive contains link/device entries — rejected by policy");
        }

        let name = header_name(buf, offset);
        let prefix = header_prefix(buf, offset);

        if len(prefix) > 0 {
            if len(name) > 0 {
                name = prefix + "/" + name;
            } else {
                name = prefix;
            }
        }
        if len(long_name) > 0 {
            name = long_name;
            long_name = "";
        }

        if typeflag == 53 {
            // '5' directory — skip (extraction creates dirs implicitly)
            offset = data_start + ((size + BLOCK - 1) / BLOCK) * BLOCK;
            continue;
        }

        // regular file ('0' or NUL)
        let norm = normalize_entry_name(name);
        if norm.is_err() {
            return norm;
        }
        let clean_name = string(norm.unwrap());
        if seen_names.has(clean_name) {
            return err("archive contains duplicate entry: " + clean_name);
        }
        seen_names.set(clean_name, true);
        if extension_rejected(clean_name) {
            return err("archive contains disallowed file type: " + clean_name);
        }
        files_seen += 1;
        if files_seen > MAX_FILES {
            return err("archive exceeds file count limit");
        }
        unpacked += size;
        if unpacked > MAX_TOTAL_UNPACKED {
            return err("archive exceeds total size limit");
        }
        if size > MAX_FILE_BYTES {
            return err("archive file exceeds per-file size limit: " + clean_name);
        }
        entries.push(map(
            "name", clean_name,
            "size", size,
            "data", buf.slice(data_start, data_end)
        ));

        offset = data_start + ((size + BLOCK - 1) / BLOCK) * BLOCK;
    }

    return ok(entries);
}

/// Extract a tar's regular files under dest_dir with an optional strip
/// prefix ("src" strips a leading src/ from entry names, like vendoring).
/// Returns ok(map("files", count, "bytes", total_bytes)).
public fn extract_tar(tar_path: string, dest_dir: string, strip_src: bool) {
    let entries_res = read_tar(tar_path);
    if entries_res.is_err() {
        return entries_res;
    }
    let entries = entries_res.unwrap();
    let made = util.mkdirs(dest_dir);
    if made.is_err() {
        return made;
    }
    let files = 0;
    let total_bytes = 0;
    let i = 0;
    while i < len(entries) {
        let e = entries[i];
        let name = string(e["name"]);
        if strip_src and name.starts_with("src/") {
            name = name.slice(4, len(name));
        }
        if len(name) == 0 {
            i += 1;
            continue;
        }
        let target = dest_dir + "/" + name;
        let parent = dirname(target);
        let md = util.mkdirs(parent);
        if md.is_err() {
            return md;
        }
        let w = write_bytes(target, e["data"]);
        if w.is_err() {
            return err("cannot write " + target + ": " + string(w.unwrap_err()));
        }
        files += 1;
        total_bytes += int(e["size"]);
        i += 1;
    }
    return ok(map("files", files, "bytes", total_bytes));
}

// ---------------------------------------------------------------------------
// deterministic writer
// ---------------------------------------------------------------------------

fn octal_padded(value: int, width: int) -> string {
    // classic tar octal: (width-1) digits + NUL; we assemble with spaces
    // where the format requires, caller handles terminator
    let digits = "";
    let v = value;
    if v == 0 {
        digits = "0";
    }
    while v > 0 {
        digits = string(v % 8) + digits;
        v = v / 8;
    }
    while len(digits) < width {
        digits = "0" + digits;
    }
    return digits;
}

fn put_field(ints: list, start: int, length: int, text: string) {
    let i = 0;
    while i < length {
        ints.push(0);
        i += 1;
    }
    let j = 0;
    while j < len(text) {
        ints[start + j] = ord(text.slice(j, j + 1));
        j += 1;
    }
    return true;
}

fn split_ustar_name(full: string) -> map {
    if len(full) <= 100 {
        return map("ok", true, "prefix", "", "name", full);
    }
    if len(full) > 255 {
        return map("ok", false, "prefix", "", "name", "");
    }
    // Find a '/' split point where prefix <= 155 and name <= 100
    let split_at = -1;
    let i = len(full) - 1;
    while i >= 0 {
        if full.slice(i, i + 1) == "/" {
            let pref_len = i;
            let name_len = len(full) - i - 1;
            if pref_len <= 155 and name_len > 0 and name_len <= 100 {
                split_at = i;
                break;
            }
        }
        i -= 1;
    }
    if split_at < 0 {
        return map("ok", false, "prefix", "", "name", "");
    }
    return map(
        "ok", true,
        "prefix", full.slice(0, split_at),
        "name", full.slice(split_at + 1, len(full))
    );
}

fn build_header(full_name: string, size: int, is_dir: bool) -> bytes {
    let sp = split_ustar_name(full_name);
    if not bool(sp["ok"]) {
        return bytes(list());
    }
    let name = string(sp["name"]);
    let prefix = string(sp["prefix"]);
    let ints = list();
    put_field(ints, 0, 100, name);              // name
    put_field(ints, 100, 8, "0000644" + "\u{0}");   // mode
    put_field(ints, 108, 8, "0000000" + "\u{0}");   // uid
    put_field(ints, 116, 8, "0000000" + "\u{0}");   // gid
    put_field(ints, 124, 12, octal_padded(size, 11) + "\u{0}");  // size
    put_field(ints, 136, 12, octal_padded(0, 11) + "\u{0}");     // mtime
    put_field(ints, 148, 8, "        ");         // chksum placeholder (spaces)
    if is_dir {
        put_field(ints, 156, 1, "5");
    } else {
        put_field(ints, 156, 1, "0");
    }
    put_field(ints, 157, 100, "");               // linkname
    put_field(ints, 257, 8, "ustar\u{0}00");     // magic + version
    put_field(ints, 265, 32, "");                // uname
    put_field(ints, 297, 32, "");                // gname
    put_field(ints, 329, 8, "");                 // devmajor
    put_field(ints, 337, 8, "");                 // devminor
    put_field(ints, 345, 155, prefix);           // prefix
    put_field(ints, 500, 12, "");                // padding

    // checksum over header with chksum bytes as spaces
    let sum = 0;
    let i = 0;
    while i < 512 {
        if i >= 148 and i < 156 {
            sum += 32;
        } else {
            sum += ints[i];
        }
        i += 1;
    }
    let chk = octal_padded(sum, 6) + "\u{0} ";
    let j = 0;
    while j < len(chk) {
        ints[148 + j] = ord(chk.slice(j, j + 1));
        j += 1;
    }
    return bytes(ints);
}

fn pad_blocks(ints: list, size: int) {
    let used = (size + BLOCK - 1) / BLOCK * BLOCK;
    let extra = used - size;
    let i = 0;
    while i < extra {
        ints.push(0);
        i += 1;
    }
    return true;
}

/// Build a deterministic ustar archive from an ordered list of files:
/// files is a list of map("name", relative_name, "bytes", content_bytes).
/// Entries are sorted by name; headers use mtime 0, uid/gid 0.
public fn write_tar(files: list, out_path: string) {
    // sort by name
    let names = list();
    let by_name = map();
    let i = 0;
    while i < len(files) {
        let f = files[i];
        let name = string(f["name"]).replace("\\", "/");
        names.push(name);
        by_name.set(name, f["bytes"]);
        i += 1;
    }
    names.sort();

    let out = list();
    let j = 0;
    while j < len(names) {
        let name = string(names[j]);
        let data = by_name[name];
        let header = build_header(name, len(data), false);
        if len(header) == 0 {
            return err("archive name too long: " + name);
        }
        append_ints(out, header.to_list());
        append_ints(out, data.to_list());
        pad_blocks(out, len(data));
        j += 1;
    }
    // end-of-archive: two zero blocks
    let k = 0;
    while k < BLOCK * 2 {
        out.push(0);
        k += 1;
    }
    let w = write_bytes(out_path, bytes(out));
    if w.is_err() {
        return err("cannot write archive: " + string(w.unwrap_err()));
    }
    return ok(map("entries", len(names), "path", out_path));
}

fn append_ints(target: list, xs: list) {
    let i = 0;
    while i < len(xs) {
        target.push(int(xs[i]));
        i += 1;
    }
    return true;
}
