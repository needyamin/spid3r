//! Compression: DEFLATE (RFC 1951) with the gzip (RFC 1952) and zlib
//! (RFC 1950) wrappers, written from scratch — the zero-dependency rule means
//! no `flate2`/`miniz` here.
//!
//! The decoder handles every block type (stored, fixed Huffman, dynamic
//! Huffman), because that is what real `.gz` files use. The encoder emits
//! fixed-Huffman blocks over greedy LZ77 matches: valid, interoperable output
//! that any gzip/zlib implementation reads; it does not chase ratio (dynamic
//! Huffman would buy another ~10-20% and is not implemented).
//!
//! Natives: `deflate`/`inflate` (raw), `gzip_compress`/`gunzip`,
//! `zlib_compress`/`unzlib`, plus the checksums `crc32`/`crc32c`/`adler32`.

pub use super::deflate::{
    deflate_raw, inflate_raw, inflate_raw_with_limit, inflate_raw_with_limit_and_hook,
};
use crate::value::{new_ref, NativeCtx, Value};

// ------------------------------------------------------------------ checksums

fn crc_table() -> &'static [u32; 256] {
    use std::sync::OnceLock;
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        let mut n = 0;
        while n < 256 {
            let mut c = n as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[n] = c;
            n += 1;
        }
        t
    })
}

pub fn crc32_bytes(data: &[u8]) -> u32 {
    let t = crc_table();
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn crc32c_table() -> &'static [u32; 256] {
    use std::sync::OnceLock;
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        let mut n = 0;
        while n < 256 {
            let mut c = n as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0x82F6_3B78 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[n] = c;
            n += 1;
        }
        t
    })
}

/// Castagnoli CRC-32C (iSCSI / NVMe / YamFS checksum polynomial `0x82F63B78`).
pub fn crc32c_bytes(data: &[u8]) -> u32 {
    let t = crc32c_table();
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

pub fn adler32_bytes(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

// ------------------------------------------------------------- gzip / zlib

pub fn gzip_compress_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff];
    out.extend_from_slice(&deflate_raw(data));
    out.extend_from_slice(&crc32_bytes(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

pub fn gunzip_bytes(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 18 {
        return Err("gunzip: input is too short to be a gzip stream".to_string());
    }
    if data[0] != 0x1f || data[1] != 0x8b {
        return Err("gunzip: not a gzip stream (bad magic)".to_string());
    }
    if data[2] != 0x08 {
        return Err(format!(
            "gunzip: unsupported compression method {}",
            data[2]
        ));
    }
    let flags = data[3];
    let mut pos = 10usize;
    if flags & 0x04 != 0 {
        // FEXTRA
        if pos + 2 > data.len() {
            return Err("gunzip: truncated FEXTRA".to_string());
        }
        let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2 + xlen;
    }
    for mask in [0x08u8, 0x10u8] {
        // FNAME, FCOMMENT: zero-terminated
        if flags & mask != 0 {
            while pos < data.len() && data[pos] != 0 {
                pos += 1;
            }
            pos += 1;
        }
    }
    if flags & 0x02 != 0 {
        pos += 2; // FHCRC
    }
    if pos > data.len() {
        return Err("gunzip: truncated header".to_string());
    }
    let body = &data[pos..];
    let limit = effective_inflate_limit_for_input(data.len());
    let out =
        inflate_raw_with_limit_and_hook(body, limit, crate::budget::charge_active_budget_bytes)?;
    // Trailer: CRC32 + ISIZE, little endian, last 8 bytes.
    if data.len() >= 8 {
        let tail = &data[data.len() - 8..];
        let want_crc = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
        let want_len = u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]);
        let got_crc = crc32_bytes(&out);
        if got_crc != want_crc {
            return Err(format!(
                "gunzip: CRC mismatch (stored {:08x}, computed {:08x})",
                want_crc, got_crc
            ));
        }
        if (out.len() as u32) != want_len {
            return Err(format!(
                "gunzip: length mismatch (stored {}, got {})",
                want_len,
                out.len()
            ));
        }
    }
    Ok(out)
}

pub fn zlib_compress_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x9c];
    out.extend_from_slice(&deflate_raw(data));
    out.extend_from_slice(&adler32_bytes(data).to_be_bytes());
    out
}

pub fn unzlib_bytes(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 6 {
        return Err("unzlib: input is too short to be a zlib stream".to_string());
    }
    let cmf = data[0];
    let flg = data[1];
    if cmf & 0x0f != 8 {
        return Err(format!(
            "unzlib: unsupported compression method {}",
            cmf & 0x0f
        ));
    }
    if !(((cmf as u16) << 8) | flg as u16).is_multiple_of(31) {
        return Err("unzlib: header checksum failed".to_string());
    }
    if flg & 0x20 != 0 {
        return Err("unzlib: preset dictionaries are not supported".to_string());
    }
    let limit = effective_inflate_limit_for_input(data.len());
    let out = inflate_raw_with_limit_and_hook(
        &data[2..],
        limit,
        crate::budget::charge_active_budget_bytes,
    )?;
    if data.len() >= 4 {
        let tail = &data[data.len() - 4..];
        let want = u32::from_be_bytes([tail[0], tail[1], tail[2], tail[3]]);
        let got = adler32_bytes(&out);
        if got != want {
            return Err(format!(
                "unzlib: Adler-32 mismatch (stored {:08x}, computed {:08x})",
                want, got
            ));
        }
    }
    Ok(out)
}

// ----------------------------------------------------------------------- zip

/// One archive member. `zip_create` takes a list of maps
/// `{name: string, data: string|bytes}` and returns the archive bytes;
/// `zip_read` reverses it into a name -> bytes map.
pub struct ZipEntry {
    pub name: String,
    pub data: Vec<u8>,
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn rd_u16(data: &[u8], at: usize) -> Result<u16, String> {
    let end = at
        .checked_add(2)
        .ok_or_else(|| "zip: offset overflow".to_string())?;
    if end > data.len() {
        return Err("zip: truncated archive".to_string());
    }
    Ok(u16::from_le_bytes([data[at], data[at + 1]]))
}

fn rd_u32(data: &[u8], at: usize) -> Result<u32, String> {
    let end = at
        .checked_add(4)
        .ok_or_else(|| "zip: offset overflow".to_string())?;
    if end > data.len() {
        return Err("zip: truncated archive".to_string());
    }
    Ok(u32::from_le_bytes([
        data[at],
        data[at + 1],
        data[at + 2],
        data[at + 3],
    ]))
}

/// Classic (non-ZIP64) archives store the entry count in 16 bits. `zip_create`
/// rejects larger inputs instead of silently truncating the count.
const ZIP_MAX_ENTRIES: usize = 0xFFFF;

/// Convert a length/offset to the 32-bit field classic ZIP uses, rejecting
/// values that would wrap (ZIP64 is not implemented).
fn zip_u32(v: usize, what: &str) -> Result<u32, String> {
    u32::try_from(v).map_err(|_| {
        format!(
            "zip: {} exceeds the 4 GiB classic ZIP limit (ZIP64 is not supported)",
            what
        )
    })
}

pub fn zip_create(entries: &[ZipEntry]) -> Result<Vec<u8>, String> {
    if entries.len() > ZIP_MAX_ENTRIES {
        return Err(format!(
            "zip: {} entries exceed the {}-entry limit (ZIP64 is not supported)",
            entries.len(),
            ZIP_MAX_ENTRIES
        ));
    }
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for e in entries {
        if e.name.is_empty() {
            return Err("zip: entry name must not be empty".to_string());
        }
        if e.name.len() > 0xFFFF {
            return Err(format!("zip: entry name is too long: {}", e.name));
        }
        let crc = crc32_bytes(&e.data);
        let packed = deflate_raw(&e.data);
        // Store when deflating does not help (tiny or incompressible entries).
        let (method, body): (u16, Vec<u8>) = if packed.len() < e.data.len() {
            (8, packed)
        } else {
            (0, e.data.clone())
        };
        let offset = zip_u32(out.len(), "entry offset")?;
        let packed_len = zip_u32(body.len(), "entry size")?;
        let data_len = zip_u32(e.data.len(), "entry size")?;
        put_u32(&mut out, 0x0403_4b50);
        put_u16(&mut out, 20); // version needed
        put_u16(&mut out, 0); // flags
        put_u16(&mut out, method);
        put_u16(&mut out, 0); // mod time
        put_u16(&mut out, 0x21); // mod date: 1980-01-01
        put_u32(&mut out, crc);
        put_u32(&mut out, packed_len);
        put_u32(&mut out, data_len);
        put_u16(&mut out, e.name.len() as u16);
        put_u16(&mut out, 0); // extra length
        out.extend_from_slice(e.name.as_bytes());
        out.extend_from_slice(&body);

        put_u32(&mut central, 0x0201_4b50);
        put_u16(&mut central, 20); // version made by
        put_u16(&mut central, 20); // version needed
        put_u16(&mut central, 0); // flags
        put_u16(&mut central, method);
        put_u16(&mut central, 0);
        put_u16(&mut central, 0x21);
        put_u32(&mut central, crc);
        put_u32(&mut central, packed_len);
        put_u32(&mut central, data_len);
        put_u16(&mut central, e.name.len() as u16);
        put_u16(&mut central, 0); // extra
        put_u16(&mut central, 0); // comment
        put_u16(&mut central, 0); // disk
        put_u16(&mut central, 0); // internal attrs
        put_u32(&mut central, 0); // external attrs
        put_u32(&mut central, offset);
        central.extend_from_slice(e.name.as_bytes());
    }
    let cd_offset = zip_u32(out.len(), "central directory offset")?;
    let cd_size = zip_u32(central.len(), "central directory size")?;
    let count = entries.len() as u16; // bounded by ZIP_MAX_ENTRIES above
    out.extend_from_slice(&central);
    put_u32(&mut out, 0x0605_4b50);
    put_u16(&mut out, 0);
    put_u16(&mut out, 0);
    put_u16(&mut out, count);
    put_u16(&mut out, count);
    put_u32(&mut out, cd_size);
    put_u32(&mut out, cd_offset);
    put_u16(&mut out, 0); // comment length
    Ok(out)
}

/// SEC-D2 (audit fix): cumulative output ceiling across all entries in a
/// single `zip_read` call. Individual entries are already capped at 256 MB in
/// `deflate::MAX_OUTPUT`; this prevents a multi-entry zip bomb from demanding
/// unbounded memory across entries.
const ZIP_TOTAL_OUTPUT: usize = 1024 * 1024 * 1024;

/// Phase 3 compression-bomb guard: once decompressed output exceeds 1 MiB,
/// reject expansion ratios above 100:1 so 100 MiB zero-bombs fail cleanly
/// without exhausting container RAM while legitimate archives and small test
/// buffers below 1 MiB remain unaffected.
const RATIO_CHECK_MIN_OUTPUT: usize = 1024 * 1024;
const MAX_DECOMPRESS_RATIO: usize = 100;

/// Audit A-7: tie decompression output caps to `memory.allocation_cap_mb` and
/// `runtime.memory_limit_mb`, bounded above by `deflate::MAX_OUTPUT` (256 MiB).
fn effective_inflate_limit() -> usize {
    crate::budget::effective_single_allocation_cap().min(crate::stdlib::deflate::MAX_OUTPUT)
}

fn effective_inflate_limit_for_input(compressed_len: usize) -> usize {
    let ratio_cap = compressed_len
        .saturating_mul(MAX_DECOMPRESS_RATIO)
        .max(RATIO_CHECK_MIN_OUTPUT);
    effective_inflate_limit().min(ratio_cap)
}

pub fn zip_read(data: &[u8]) -> Result<Vec<ZipEntry>, String> {
    let total = ZIP_TOTAL_OUTPUT.min(effective_inflate_limit().saturating_mul(4));
    zip_read_with_limit(data, total)
}

fn zip_read_with_limit(data: &[u8], total_limit: usize) -> Result<Vec<ZipEntry>, String> {
    if data.len() < 22 {
        return Err("zip: input is too short to be an archive".to_string());
    }
    let ratio_cap = data
        .len()
        .saturating_mul(MAX_DECOMPRESS_RATIO)
        .max(RATIO_CHECK_MIN_OUTPUT);
    let effective_total = total_limit.min(ratio_cap);
    // The EOCD is at the end, possibly followed by a comment.
    let mut eocd = None;
    let mut i = data.len() - 22;
    loop {
        if data[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            eocd = Some(i);
            break;
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    let eocd = eocd.ok_or_else(|| "zip: no end-of-central-directory record".to_string())?;
    // EOCD is 22 bytes fixed plus a trailing comment; the declared comment
    // length must fit inside the buffer.
    let comment_len = rd_u16(data, eocd + 20)? as usize;
    let eocd_end = eocd
        .checked_add(22)
        .and_then(|v| v.checked_add(comment_len))
        .ok_or_else(|| "zip: end-of-central-directory offset overflow".to_string())?;
    if eocd_end > data.len() {
        return Err(
            "zip: end-of-central-directory comment runs past the end of the file".to_string(),
        );
    }
    let count = rd_u16(data, eocd + 10)? as usize;
    let cd_size = rd_u32(data, eocd + 12)? as usize;
    let cd_off = rd_u32(data, eocd + 16)? as usize;
    let cd_end = cd_off
        .checked_add(cd_size)
        .ok_or_else(|| "zip: central directory offset overflow".to_string())?;
    if cd_end > data.len() {
        return Err("zip: central directory runs past the end of the file".to_string());
    }
    let mut pos = cd_off;
    let mut out = Vec::with_capacity(count.min(cd_size / 46));
    let mut total_inflated: usize = 0;
    for _ in 0..count {
        // Every central-directory record (46-byte header + name + extra +
        // comment) must stay inside the declared central-directory region.
        let record_end = pos
            .checked_add(46)
            .ok_or_else(|| "zip: central directory offset overflow".to_string())?;
        if record_end > cd_end {
            return Err("zip: central directory entry runs past the central directory".to_string());
        }
        if rd_u32(data, pos)? != 0x0201_4b50 {
            return Err("zip: bad central-directory signature".to_string());
        }
        let method = rd_u16(data, pos + 10)?;
        let crc = rd_u32(data, pos + 16)?;
        let csize = rd_u32(data, pos + 20)? as usize;
        let usize_ = rd_u32(data, pos + 24)? as usize;
        let nlen = rd_u16(data, pos + 28)? as usize;
        let elen = rd_u16(data, pos + 30)? as usize;
        let clen = rd_u16(data, pos + 32)? as usize;
        let loff = rd_u32(data, pos + 42)? as usize;
        let name_start = record_end;
        let name_end = name_start
            .checked_add(nlen)
            .ok_or_else(|| "zip: entry offset overflow".to_string())?;
        if name_end > cd_end {
            return Err("zip: entry name runs past the central directory".to_string());
        }
        let next_pos = name_end
            .checked_add(elen)
            .and_then(|v| v.checked_add(clen))
            .ok_or_else(|| "zip: central directory offset overflow".to_string())?;
        if next_pos > cd_end {
            return Err("zip: entry metadata runs past the central directory".to_string());
        }
        let name = String::from_utf8_lossy(&data[name_start..name_end]).to_string();

        // Pre-check declared uncompressed size against cumulative archive cap
        // and compression-ratio bomb cap before allocating or inflating.
        let projected = total_inflated.saturating_add(usize_);
        if projected > effective_total {
            if projected > ratio_cap && projected <= total_limit {
                return Err(format!(
                    "zip: entry '{}' exceeds {}:1 compression ratio bomb limit ({} bytes from {} byte archive)",
                    name, MAX_DECOMPRESS_RATIO, projected, data.len()
                ));
            }
            return Err(format!(
                "zip: total decompressed size exceeds the {} byte limit",
                total_limit
            ));
        }

        // The local header repeats the name and may add an extra field; the
        // payload starts after both. Bounds-check the local header before
        // reading its fixed fields (no saturating offsets).
        let lh_end = loff
            .checked_add(30)
            .ok_or_else(|| format!("zip: entry '{}' header offset overflow", name))?;
        if lh_end > data.len() {
            return Err(format!(
                "zip: entry '{}' local header runs past the end of the file",
                name
            ));
        }
        if rd_u32(data, loff)? != 0x0403_4b50 {
            return Err(format!(
                "zip: entry '{}' has a bad local header signature",
                name
            ));
        }
        let l_nlen = rd_u16(data, loff + 26)? as usize;
        let l_elen = rd_u16(data, loff + 28)? as usize;
        let start = lh_end
            .checked_add(l_nlen)
            .and_then(|v| v.checked_add(l_elen))
            .ok_or_else(|| format!("zip: entry '{}' header offset overflow", name))?;
        if start.checked_add(csize).is_none_or(|end| end > data.len()) {
            return Err(format!(
                "zip: entry '{}' runs past the end of the file",
                name
            ));
        }
        let body = &data[start..start + csize];
        let entry_limit =
            effective_inflate_limit().min(effective_total.saturating_sub(total_inflated));
        let content = match method {
            0 => {
                if csize != usize_ {
                    return Err(format!(
                        "zip: entry '{}' size mismatch (stored {}, got {})",
                        name, usize_, csize
                    ));
                }
                if csize > entry_limit {
                    return Err(format!(
                        "zip: total decompressed size exceeds the {} byte limit",
                        total_limit
                    ));
                }
                body.to_vec()
            }
            8 => inflate_raw_with_limit_and_hook(
                body,
                entry_limit,
                crate::budget::charge_active_budget_bytes,
            )?,
            other => {
                return Err(format!(
                    "zip: entry '{}' uses unsupported method {}",
                    name, other
                ))
            }
        };
        if content.len() != usize_ {
            return Err(format!(
                "zip: entry '{}' size mismatch (stored {}, got {})",
                name,
                usize_,
                content.len()
            ));
        }
        total_inflated = total_inflated.saturating_add(content.len());
        if total_inflated > effective_total {
            if total_inflated > ratio_cap && total_inflated <= total_limit {
                return Err(format!(
                    "zip: total decompressed size exceeds {}:1 compression ratio bomb limit ({} bytes from {} byte archive)",
                    MAX_DECOMPRESS_RATIO, total_inflated, data.len()
                ));
            }
            return Err(format!(
                "zip: total decompressed size exceeds the {} byte limit",
                total_limit
            ));
        }
        if crc32_bytes(&content) != crc {
            return Err(format!("zip: entry '{}' failed its CRC check", name));
        }
        out.push(ZipEntry {
            name,
            data: content,
        });
        pos = next_pos;
    }
    Ok(out)
}

// ------------------------------------------------------------------- natives

fn input_bytes(v: &Value, who: &str) -> Result<Vec<u8>, String> {
    crate::value::collections::copy_byte_slice(v, None, None, who)
}

fn ok_bytes(data: Vec<u8>) -> Value {
    Value::Bytes(crate::value::new_acyclic_ref(data))
}

fn ok_result(r: Result<Vec<u8>, String>) -> Result<Value, String> {
    match r {
        Ok(d) => Ok(Value::ok(Value::Bytes(crate::value::new_acyclic_ref(d)))),
        Err(e) if crate::budget::is_budget_exhausted_err(&e) => Err(e),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

fn with_slice_args<R>(
    args: &[Value],
    who: &str,
    f: impl FnOnce(&[u8]) -> Result<R, String>,
) -> Result<R, String> {
    if args.is_empty() || args.len() > 3 {
        return Err(format!(
            "{} expects 1 to 3 arguments, got {}",
            who,
            args.len()
        ));
    }
    crate::value::collections::with_byte_slice(&args[0], args.get(1), args.get(2), who, f)
}

fn n_crc32(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    with_slice_args(&args, "crc32", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(Value::Int(crc32_bytes(data) as i64))
    })
}

fn n_crc32c(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    with_slice_args(&args, "crc32c", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(Value::Int(crc32c_bytes(data) as i64))
    })
}

fn n_adler32(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    with_slice_args(&args, "adler32", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(Value::Int(adler32_bytes(data) as i64))
    })
}

fn n_deflate(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let out = with_slice_args(&args, "deflate", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(deflate_raw(data))
    })?;
    crate::budget::charge_active_budget_bytes(out.len())?;
    Ok(ok_bytes(out))
}

fn n_inflate(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let res = with_slice_args(&args, "inflate", |data| {
        Ok(inflate_raw_with_limit_and_hook(
            data,
            effective_inflate_limit(),
            crate::budget::charge_active_budget_bytes,
        ))
    })?;
    ok_result(res)
}

fn n_gzip_compress(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let out = with_slice_args(&args, "gzip_compress", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(gzip_compress_bytes(data))
    })?;
    crate::budget::charge_active_budget_bytes(out.len())?;
    Ok(ok_bytes(out))
}

fn n_gunzip(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let res = with_slice_args(&args, "gunzip", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(gunzip_bytes(data))
    })?;
    ok_result(res)
}

fn n_zlib_compress(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let out = with_slice_args(&args, "zlib_compress", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(zlib_compress_bytes(data))
    })?;
    crate::budget::charge_active_budget_bytes(out.len())?;
    Ok(ok_bytes(out))
}

fn n_unzlib(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let res = with_slice_args(&args, "unzlib", |data| {
        crate::budget::charge_active_budget_bytes(data.len())?;
        Ok(unzlib_bytes(data))
    })?;
    ok_result(res)
}

fn map_field(
    m: &crate::value::Ref<crate::value::collections::seq::MapData>,
    key: &str,
) -> Option<Value> {
    m.lock().unwrap().get_str(key).cloned()
}

/// `zip_create([{name, data}, ...])` -> archive bytes.
fn n_zip_create(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("zip_create expects 1 argument, got {}", args.len()));
    }
    let items = match &args[0] {
        Value::List(l) => l.lock().unwrap().clone_items(),
        other => {
            return Err(format!(
                "zip_create expects a list of {{name, data}} maps, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    let mut entries = Vec::with_capacity(items.len());
    for item in items.iter() {
        let m = match item {
            Value::Map(m) => m.clone(),
            other => {
                return Err(format!(
                    "zip_create: each entry must be a map, found {}",
                    crate::value::type_name(other)
                ))
            }
        };
        let name = match map_field(&m, "name") {
            Some(Value::Str(s)) => s.to_string(),
            _ => return Err("zip_create: each entry needs a string 'name'".to_string()),
        };
        let data = match map_field(&m, "data") {
            Some(v) => input_bytes(&v, "zip_create")?,
            None => return Err("zip_create: each entry needs a 'data' value".to_string()),
        };
        crate::budget::charge_active_budget_bytes(data.len())?;
        entries.push(ZipEntry { name, data });
    }
    Ok(ok_bytes(zip_create(&entries)?))
}

/// `zip_read(archive)` -> ok(map name -> bytes) | err(message).
fn n_zip_read(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("zip_read expects 1 argument, got {}", args.len()));
    }
    let data = input_bytes(&args[0], "zip_read")?;
    crate::budget::charge_active_budget_bytes(data.len())?;
    match zip_read(&data) {
        Ok(entries) => {
            let pairs: Vec<(crate::value::MapKey, Value)> = entries
                .into_iter()
                .map(|e| {
                    (
                        crate::value::MapKey::Str(e.name.into()),
                        Value::Bytes(crate::value::new_acyclic_ref(e.data)),
                    )
                })
                .collect();
            Ok(Value::ok(Value::Map(new_ref(
                crate::value::collections::seq::MapData::from_entries(pairs),
            ))))
        }
        Err(e) if crate::budget::is_budget_exhausted_err(&e) => Err(e),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

/// `zip_list(archive)` -> ok([names]) | err(message).
fn n_zip_list(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("zip_list expects 1 argument, got {}", args.len()));
    }
    let data = input_bytes(&args[0], "zip_list")?;
    crate::budget::charge_active_budget_bytes(data.len())?;
    match zip_read(&data) {
        Ok(entries) => {
            let items: Vec<Value> = entries
                .into_iter()
                .map(|e| Value::Str(e.name.into()))
                .collect();
            Ok(Value::ok(crate::value::collections::seq::make_list(items)))
        }
        Err(e) if crate::budget::is_budget_exhausted_err(&e) => Err(e),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

pub fn native_defs() -> Vec<crate::stdlib::NativeDef> {
    vec![
        ("crc32", n_crc32),
        ("crc32c", n_crc32c),
        ("adler32", n_adler32),
        ("deflate", n_deflate),
        ("inflate", n_inflate),
        ("gzip_compress", n_gzip_compress),
        ("gunzip", n_gunzip),
        ("zlib_compress", n_zlib_compress),
        ("unzlib", n_unzlib),
        ("zip_create", n_zip_create),
        ("zip_read", n_zip_read),
        ("zip_list", n_zip_list),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_known_value() {
        // The canonical CRC-32 of "123456789".
        assert_eq!(crc32_bytes(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn crc32c_matches_known_vectors() {
        assert_eq!(crc32c_bytes(b""), 0);
        assert_eq!(crc32c_bytes(b"123456789"), 0xE306_9283);
        let seq: Vec<u8> = (0u8..32).collect();
        assert_eq!(crc32c_bytes(&seq), 0x46DD_794E);
    }

    #[test]
    fn adler32_matches_the_known_value() {
        assert_eq!(adler32_bytes(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn roundtrip_short() {
        for input in [
            &b""[..],
            b"a",
            b"hello hello hello hello",
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            let packed = deflate_raw(input);
            assert_eq!(inflate_raw(&packed).unwrap(), input);
        }
    }

    #[test]
    fn roundtrip_repetitive_is_smaller() {
        let input: Vec<u8> = b"the quick brown fox jumps over the lazy dog. "
            .iter()
            .cycle()
            .take(4000)
            .copied()
            .collect();
        let packed = deflate_raw(&input);
        assert!(packed.len() < input.len() / 2, "packed {}", packed.len());
        assert_eq!(inflate_raw(&packed).unwrap(), input);
    }

    #[test]
    fn gzip_roundtrip_and_checksum() {
        let input = b"spid3r compression test payload";
        let packed = gzip_compress_bytes(input);
        assert_eq!(&packed[..2], &[0x1f, 0x8b]);
        assert_eq!(gunzip_bytes(&packed).unwrap(), input);
    }

    #[test]
    fn zlib_roundtrip_and_checksum() {
        let input = b"spid3r zlib payload";
        let packed = zlib_compress_bytes(input);
        assert_eq!(&packed[..2], &[0x78, 0x9c]);
        assert_eq!(unzlib_bytes(&packed).unwrap(), input);
    }

    /// Deterministic pseudo-random payloads across sizes and alphabets: the
    /// dynamic-block path has many edge cases (single symbol, all 256 symbols,
    /// skewed frequencies) that a fixed-Huffman test would never reach.
    #[test]
    fn roundtrip_pseudo_random() {
        let mut state: u64 = 0x2545F4914F6CDD1D;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for size in [0usize, 1, 2, 3, 17, 64, 255, 256, 1000, 5000, 40000] {
            // Alphabet of 2: long runs -> dynamic codes with few symbols.
            let two: Vec<u8> = (0..size)
                .map(|_| if next() % 2 == 0 { b'a' } else { b'b' })
                .collect();
            let packed = deflate_raw(&two);
            assert_eq!(
                inflate_raw(&packed).unwrap(),
                two,
                "binary alphabet, size {}",
                size
            );

            // Full alphabet: every literal and distance code gets exercised.
            let all: Vec<u8> = (0..size).map(|_| (next() & 0xFF) as u8).collect();
            let packed = deflate_raw(&all);
            assert_eq!(
                inflate_raw(&packed).unwrap(),
                all,
                "full alphabet, size {}",
                size
            );
        }
    }

    /// The encoder must pick dynamic blocks when they win (BTYPE = 10) and
    /// still produce a stream the decoder accepts.
    #[test]
    fn skewed_text_uses_a_dynamic_block() {
        let mut text = String::new();
        for i in 0..2000 {
            text.push_str(["alpha", "beta", "gamma", "delta"][i % 4]);
            text.push(' ');
        }
        let packed = deflate_raw(text.as_bytes());
        assert_eq!(packed[0] & 1, 1, "BFINAL");
        assert_eq!((packed[0] >> 1) & 3, 2, "BTYPE should be dynamic");
        assert_eq!(inflate_raw(&packed).unwrap(), text.as_bytes());
    }

    #[test]
    fn corrupt_input_is_rejected_not_panicked() {
        let mut packed = gzip_compress_bytes(b"hello world hello world");
        let last = packed.len() - 5;
        packed[last] ^= 0xFF;
        assert!(gunzip_bytes(&packed).is_err());
    }

    /// SEC-D2: multi-entry archives whose cumulative decompressed size exceeds
    /// the total output cap must be rejected cleanly.
    #[test]
    fn zip_read_rejects_cumulative_size_over_cap() {
        let entries: Vec<ZipEntry> = (0..5)
            .map(|i| ZipEntry {
                name: format!("f{}.bin", i),
                data: vec![b'A'; 300],
            })
            .collect();
        let archive = zip_create(&entries).unwrap();
        // 5 * 300 = 1500 bytes: allowed at limit 1500, rejected at limit 1000.
        assert_eq!(zip_read_with_limit(&archive, 1500).unwrap().len(), 5);
        let err = match zip_read_with_limit(&archive, 1000) {
            Err(e) => e,
            Ok(_) => panic!("archive over cumulative cap must fail"),
        };
        assert!(
            err.contains("total decompressed size exceeds"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn inflate_with_smaller_limit_rejects_early() {
        let data = vec![b'Z'; 8192];
        let packed = deflate_raw(&data);
        assert_eq!(inflate_raw_with_limit(&packed, 8192).unwrap(), data);
        let err = inflate_raw_with_limit(&packed, 4096).expect_err("limit 4096 must reject 8192");
        assert!(err.contains("4096 byte limit"), "unexpected: {}", err);

        let gz = gzip_compress_bytes(&data);
        assert_eq!(
            inflate_raw_with_limit(&gz[10..gz.len() - 8], 8192).unwrap(),
            data
        );
        assert!(inflate_raw_with_limit(&gz[10..gz.len() - 8], 1024).is_err());
    }

    #[test]
    fn zip_read_rejects_stored_entry_whose_csize_lies_against_usize() {
        // Incompressible payload forces `zip_create` to emit `method = 0` (stored).
        let incompressible: Vec<u8> = (0..64u8).collect();
        let mut archive = zip_create(&[ZipEntry {
            name: "a.bin".to_string(),
            data: incompressible,
        }])
        .unwrap();
        // Zero out `usize_` (offset 24 inside the central directory record) so
        // the pre-check sees `usize_ == 0` while `csize == 64`.
        let cd_pos = archive
            .windows(4)
            .rposition(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        archive[cd_pos + 24..cd_pos + 28].copy_from_slice(&0u32.to_le_bytes());
        let err = match zip_read_with_limit(&archive, 32) {
            Err(e) => e,
            Ok(_) => panic!("stored csize/usize lie must fail"),
        };
        assert!(err.contains("size mismatch"), "unexpected: {err}");
    }

    #[test]
    fn zip_read_and_gunzip_reject_high_ratio_zero_bombs() {
        // Multi-entry zip bomb: 8 x 2 MiB zeros = 16 MiB decompressed from ~16 KiB archive (~1000:1).
        let entries: Vec<ZipEntry> = (0..8)
            .map(|i| ZipEntry {
                name: format!("zero_{i}.bin"),
                data: vec![0u8; 2 * 1024 * 1024],
            })
            .collect();
        let bomb = zip_create(&entries).unwrap();
        assert!(
            bomb.len() < 128 * 1024,
            "expected compact zip bomb, got {} bytes",
            bomb.len()
        );
        let err = match zip_read(&bomb) {
            Err(e) => e,
            Ok(_) => panic!("multi-entry zip bomb must be rejected"),
        };
        assert!(
            err.contains("compression ratio bomb limit"),
            "unexpected zip bomb error: {err}"
        );

        // Single-stream gzip zero bomb: 4 MiB zeros compresses to ~4 KiB (~1000:1).
        let gz_bomb = gzip_compress_bytes(&vec![0u8; 4 * 1024 * 1024]);
        assert!(gunzip_bytes(&gz_bomb).is_err(), "gzip zero bomb must fail");
    }

    #[test]
    fn zip_create_rejects_more_than_16_bit_entry_count() {
        let entries: Vec<ZipEntry> = (0..=ZIP_MAX_ENTRIES)
            .map(|_| ZipEntry {
                name: "a".to_string(),
                data: Vec::new(),
            })
            .collect();
        let err = zip_create(&entries).expect_err("65536 entries must be rejected, not truncated");
        assert!(
            err.contains("entry limit") && err.contains("ZIP64"),
            "unexpected error: {}",
            err
        );
        if let Some(too_big) = (u32::MAX as usize).checked_add(1) {
            let err = zip_u32(too_big, "entry offset").unwrap_err();
            assert!(err.contains("4 GiB"), "unexpected error: {}", err);
        }
    }

    #[test]
    fn zip_read_bounds_checks_eocd_comment_central_directory_and_local_header() {
        let archive = zip_create(&[ZipEntry {
            name: "a.txt".to_string(),
            data: b"hello".to_vec(),
        }])
        .unwrap();
        // Sanity: the untouched archive still reads back.
        assert_eq!(zip_read(&archive).unwrap()[0].data, b"hello");

        let eocd = archive
            .windows(4)
            .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
            .expect("EOCD present");
        let cd = archive
            .windows(4)
            .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
            .expect("central directory record present");

        let err_of = |r: Result<Vec<ZipEntry>, String>| match r {
            Err(e) => e,
            Ok(_) => panic!("malformed archive must fail"),
        };

        // EOCD comment length pointing past the end of the buffer.
        let mut bad_comment = archive.clone();
        bad_comment[eocd + 20..eocd + 22].copy_from_slice(&0xFFFFu16.to_le_bytes());
        let err = err_of(zip_read(&bad_comment));
        assert!(
            err.contains("comment runs past"),
            "unexpected error: {}",
            err
        );

        // Central-directory size too small for its first record.
        let mut short_cd = archive.clone();
        short_cd[eocd + 12..eocd + 16].copy_from_slice(&10u32.to_le_bytes());
        let err = err_of(zip_read(&short_cd));
        assert!(
            err.contains("runs past the central directory"),
            "unexpected error: {}",
            err
        );

        // Local-header offset past the end of the buffer (previously only
        // caught by a truncating read after saturating_add).
        let mut bad_offset = archive.clone();
        let past_end = archive.len() as u32 + 100;
        bad_offset[cd + 42..cd + 46].copy_from_slice(&past_end.to_le_bytes());
        let err = err_of(zip_read(&bad_offset));
        assert!(
            err.contains("local header runs past the end of the file"),
            "unexpected error: {}",
            err
        );

        // Local header signature that is not PK\x03\x04.
        let mut bad_sig = archive.clone();
        bad_sig[0..4].copy_from_slice(&[0, 0, 0, 0]);
        let err = err_of(zip_read(&bad_sig));
        assert!(
            err.contains("bad local header signature"),
            "unexpected error: {}",
            err
        );
    }
}
