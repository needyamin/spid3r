//! Pure-Rust, zero-dependency multi-format icon pipeline (Phase 4, GUI-02 `p4_6`).
//!
//! Decodes `.png` and `.ico` inputs into RGBA pixels, resizes with premultiplied-alpha
//! bilinear filtering, and encodes:
//! - Standard 8-bit RGBA `.png` (using built-in `compress::{zlib_compress_bytes, crc32_bytes}`)
//! - Multi-size Windows `.ico` (PNG-in-ICO: 16, 32, 48, 256 px)
//! - Apple `.icns` (`ic07` 128px, `ic08` 256px, `ic09` 512px, `ic10` 1024px)
//! - Freedesktop `hicolor` icon theme PNGs (`16..512 px`)
//! - Android `mipmap-*` launcher PNGs (`mdpi..xxxhdpi`)
//!
//! Zero external crates, zero `unsafe`, available on all build profiles (including
//! headless `--no-default-features` and `wasm32`).

use std::path::{Path, PathBuf};

use crate::stdlib::compress::{crc32_bytes, unzlib_bytes, zlib_compress_bytes};

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_ICON_DIM: u32 = 2048;

/// Standard Windows multi-size `.ico` pixel sizes.
pub const WINDOWS_ICO_SIZES: &[u32] = &[16, 32, 48, 256];

/// Standard Freedesktop `hicolor` icon sizes.
pub const LINUX_HICOLOR_SIZES: &[u32] = &[16, 32, 48, 128, 256, 512];

/// Standard Android `mipmap-*` launcher icon densities and pixel sizes.
pub const ANDROID_MIPMAPS: &[(&str, u32)] = &[
    ("mipmap-mdpi", 48),
    ("mipmap-hdpi", 72),
    ("mipmap-xhdpi", 96),
    ("mipmap-xxhdpi", 144),
    ("mipmap-xxxhdpi", 192),
];

/// Decode a `.png` or `.ico` byte buffer into `(rgba_pixels, width, height)`.
pub fn decode_icon_bytes(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    if bytes.starts_with(PNG_SIG) {
        decode_png(bytes)
    } else if bytes.len() >= 6
        && u16::from_le_bytes([bytes[0], bytes[1]]) == 0
        && u16::from_le_bytes([bytes[2], bytes[3]]) == 1
    {
        decode_ico(bytes)
    } else {
        Err("unsupported icon format (expected .ico or .png)".to_string())
    }
}

/// Generate a crisp procedural default Spid3r badge icon (`size x size` RGBA)
/// when an app bundle does not provide an explicit `--icon` file.
pub fn generate_default_icon_rgba(size: u32) -> (Vec<u8>, u32, u32) {
    let size = size.clamp(16, 1024);
    let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
    let half = (size as f64) * 0.5;
    let radius = half * 0.88;
    let inner_r = half * 0.48;
    for y in 0..size {
        for x in 0..size {
            let dx = (x as f64 + 0.5) - half;
            let dy = (y as f64 + 0.5) - half;
            let dist = (dx * dx + dy * dy).sqrt();
            let off = ((y * size + x) * 4) as usize;
            if dist <= radius {
                // Dark slate rounded badge with cyan Spid3r ring/web accent.
                let t = (y as f64) / (size as f64);
                let mut r = (11.0 + t * 14.0) as u8;
                let mut g = (18.0 + t * 22.0) as u8;
                let mut b = (32.0 + t * 34.0) as u8;
                let edge_band = (dist - inner_r).abs() <= (size as f64 * 0.065);
                let cross = dist <= inner_r * 1.15
                    && (dx.abs() <= size as f64 * 0.04 || dy.abs() <= size as f64 * 0.04);
                let outer_ring = dist >= radius * 0.88;
                if outer_ring || edge_band || cross {
                    r = 56;
                    g = 189;
                    b = 248;
                }
                let aa = ((radius - dist).clamp(0.0, 1.0) * 255.0).round() as u8;
                rgba[off] = r;
                rgba[off + 1] = g;
                rgba[off + 2] = b;
                rgba[off + 3] = aa;
            }
        }
    }
    (rgba, size, size)
}

/// Resize an RGBA8 image using premultiplied-alpha bilinear filtering.
pub fn resize_rgba_bilinear(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return Vec::new();
    }
    if sw == dw && sh == dh && src.len() >= (sw as usize) * (sh as usize) * 4 {
        return src[..(sw as usize) * (sh as usize) * 4].to_vec();
    }
    let mut dst = vec![0u8; (dw as usize) * (dh as usize) * 4];
    let sw_f = sw as f64;
    let sh_f = sh as f64;
    let dw_f = dw as f64;
    let dh_f = dh as f64;

    let sample = |x: u32, y: u32| -> [f64; 4] {
        let idx = ((y * sw + x) * 4) as usize;
        if idx + 3 >= src.len() {
            return [0.0; 4];
        }
        let a = src[idx + 3] as f64 / 255.0;
        [
            (src[idx] as f64) * a,
            (src[idx + 1] as f64) * a,
            (src[idx + 2] as f64) * a,
            a,
        ]
    };

    for dy in 0..dh {
        let sy = ((dy as f64 + 0.5) * sh_f / dh_f - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = sy.floor() as u32;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - (y0 as f64);
        for dx in 0..dw {
            let sx = ((dx as f64 + 0.5) * sw_f / dw_f - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = sx.floor() as u32;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - (x0 as f64);

            let p00 = sample(x0, y0);
            let p10 = sample(x1, y0);
            let p01 = sample(x0, y1);
            let p11 = sample(x1, y1);

            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;

            let pr = p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11;
            let pg = p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11;
            let pb = p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11;
            let pa = (p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11).clamp(0.0, 1.0);

            let out = ((dy * dw + dx) * 4) as usize;
            if pa > 1e-6 {
                dst[out] = (pr / pa).round().clamp(0.0, 255.0) as u8;
                dst[out + 1] = (pg / pa).round().clamp(0.0, 255.0) as u8;
                dst[out + 2] = (pb / pa).round().clamp(0.0, 255.0) as u8;
                dst[out + 3] = (pa * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_buf = Vec::with_capacity(4 + data.len());
    crc_buf.extend_from_slice(kind);
    crc_buf.extend_from_slice(data);
    let crc = crc32_bytes(&crc_buf);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Encode RGBA8 pixels (`w * h * 4` bytes) into a standards-compliant 8-bit RGBA PNG.
pub fn encode_png_rgba(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || w > MAX_ICON_DIM || h > MAX_ICON_DIM {
        return Err(format!("invalid PNG dimensions {}x{}", w, h));
    }
    let stride = (w as usize) * 4;
    let expected = stride
        .checked_mul(h as usize)
        .ok_or("PNG pixel buffer overflow")?;
    if rgba.len() < expected {
        return Err("RGBA buffer shorter than width * height * 4".to_string());
    }

    let mut raw = Vec::with_capacity((stride + 1) * (h as usize));
    for y in 0..h as usize {
        raw.push(0); // filter type 0 (None)
        raw.extend_from_slice(&rgba[y * stride..(y + 1) * stride]);
    }
    let compressed = zlib_compress_bytes(&raw);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type RGBA
    ihdr[10] = 0; // compression deflate
    ihdr[11] = 0; // filter adaptive
    ihdr[12] = 0; // non-interlaced

    let mut out = Vec::with_capacity(64 + compressed.len());
    out.extend_from_slice(PNG_SIG);
    push_png_chunk(&mut out, b"IHDR", &ihdr);
    push_png_chunk(&mut out, b"IDAT", &compressed);
    push_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Encode an RGBA source image into a multi-resolution Windows PNG-in-ICO file.
/// Typical `sizes`: `&[16, 32, 48, 256]`.
pub fn encode_ico_multi(rgba: &[u8], w: u32, h: u32, sizes: &[u32]) -> Result<Vec<u8>, String> {
    if sizes.is_empty() {
        return Err("ICO requires at least one size".to_string());
    }
    let mut entries: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let clamped = sz.clamp(1, 256);
        let resized = resize_rgba_bilinear(rgba, w, h, clamped, clamped);
        let png = encode_png_rgba(&resized, clamped, clamped)?;
        entries.push((clamped, png));
    }
    encode_ico_from_pngs(&entries)
}

/// Assemble a Windows `.ico` file from pre-encoded `(size, png_bytes)` entries.
pub fn encode_ico_from_pngs(entries: &[(u32, Vec<u8>)]) -> Result<Vec<u8>, String> {
    let count = u16::try_from(entries.len()).map_err(|_| "too many ICO entries".to_string())?;
    let header_len = 6usize + (entries.len() * 16);
    let total_png: usize = entries.iter().map(|(_, p)| p.len()).sum();
    let mut out = Vec::with_capacity(header_len + total_png);
    // ICONDIR: reserved=0, type=1 (icon), count
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_len as u32;
    for (sz, png) in entries {
        let dim_byte: u8 = if *sz >= 256 { 0 } else { *sz as u8 };
        out.push(dim_byte); // width
        out.push(dim_byte); // height
        out.push(0); // palette color count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset = offset
            .checked_add(png.len() as u32)
            .ok_or("ICO file exceeds 4 GiB")?;
    }
    for (_, png) in entries {
        out.extend_from_slice(png);
    }
    Ok(out)
}

/// Encode an RGBA source image into an Apple `.icns` icon bundle containing
/// `ic07` (128x128), `ic08` (256x256), `ic09` (512x512), and `ic10` (1024x1024)
/// PNG chunks.
pub fn encode_icns(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    const SPECS: &[(&[u8; 4], u32)] = &[
        (b"ic07", 128),
        (b"ic08", 256),
        (b"ic09", 512),
        (b"ic10", 1024),
    ];
    let mut body = Vec::new();
    for &(tag, sz) in SPECS {
        let resized = resize_rgba_bilinear(rgba, w, h, sz, sz);
        let png = encode_png_rgba(&resized, sz, sz)?;
        let chunk_len = (8usize + png.len()) as u32;
        body.extend_from_slice(tag);
        body.extend_from_slice(&chunk_len.to_be_bytes());
        body.extend_from_slice(&png);
    }
    let total_len = (8usize + body.len()) as u32;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Generate Freedesktop `hicolor` PNG icons (`16x16`..`512x512`) under
/// `icons_root/<size>x<size>/apps/<icon_name>.png`.
pub fn emit_hicolor_icons(
    rgba: &[u8],
    w: u32,
    h: u32,
    icons_root: &Path,
    icon_name: &str,
) -> Result<Vec<PathBuf>, String> {
    let mut written = Vec::with_capacity(LINUX_HICOLOR_SIZES.len());
    for &sz in LINUX_HICOLOR_SIZES {
        let dir = icons_root.join(format!("{sz}x{sz}")).join("apps");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create '{}': {}", dir.display(), e))?;
        let resized = resize_rgba_bilinear(rgba, w, h, sz, sz);
        let png = encode_png_rgba(&resized, sz, sz)?;
        let path = dir.join(format!("{icon_name}.png"));
        std::fs::write(&path, png)
            .map_err(|e| format!("failed to write '{}': {}", path.display(), e))?;
        written.push(path);
    }
    Ok(written)
}

/// Generate Android `mipmap-*/ic_launcher.png` icons under `res_dir`.
pub fn emit_android_mipmaps(
    rgba: &[u8],
    w: u32,
    h: u32,
    res_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut written = Vec::with_capacity(ANDROID_MIPMAPS.len());
    for &(folder, sz) in ANDROID_MIPMAPS {
        let dir = res_dir.join(folder);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create '{}': {}", dir.display(), e))?;
        let resized = resize_rgba_bilinear(rgba, w, h, sz, sz);
        let png = encode_png_rgba(&resized, sz, sz)?;
        let path = dir.join("ic_launcher.png");
        std::fs::write(&path, png)
            .map_err(|e| format!("failed to write '{}': {}", path.display(), e))?;
        written.push(path);
    }
    Ok(written)
}

fn decode_ico(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    if bytes.len() < 6 {
        return Err("truncated .ico header".to_string());
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if count == 0 {
        return Err(".ico contains no images".to_string());
    }
    let dir_end = 6usize
        .checked_add(count.checked_mul(16).ok_or("ico entry count overflow")?)
        .ok_or("ico header overflow")?;
    if bytes.len() < dir_end {
        return Err("truncated .ico directory".to_string());
    }

    // Pick the best entry: prefer largest dimension up to 256px and highest bpp.
    let mut best: Option<(u32, u16, usize, usize)> = None;
    for idx in 0..count {
        let off = 6 + idx * 16;
        let w = match bytes[off] {
            0 => 256u32,
            n => n as u32,
        };
        let h = match bytes[off + 1] {
            0 => 256u32,
            n => n as u32,
        };
        let bpp = u16::from_le_bytes([bytes[off + 6], bytes[off + 7]]);
        let size = u32::from_le_bytes([
            bytes[off + 8],
            bytes[off + 9],
            bytes[off + 10],
            bytes[off + 11],
        ]) as usize;
        let data_off = u32::from_le_bytes([
            bytes[off + 12],
            bytes[off + 13],
            bytes[off + 14],
            bytes[off + 15],
        ]) as usize;
        let Some(end) = data_off.checked_add(size) else {
            continue;
        };
        if end > bytes.len() || size == 0 {
            continue;
        }
        let area = w.saturating_mul(h);
        // PNG entries in ICO directories frequently record bpp == 0 (color depth
        // lives inside the PNG IHDR), so treat 0 as 32-bit when ranking.
        let eff_bpp = if bpp == 0 { 32 } else { bpp };
        let better = match best {
            None => true,
            Some((best_area, best_bpp, _, _)) => {
                area > best_area || (area == best_area && eff_bpp > best_bpp)
            }
        };
        if better {
            best = Some((area, eff_bpp, data_off, end));
        }
    }

    let (_, _, start, end) = best.ok_or_else(|| "no valid image entry in .ico".to_string())?;
    let entry = &bytes[start..end];
    if entry.starts_with(PNG_SIG) {
        return decode_png(entry);
    }
    decode_ico_bmp_dib(entry)
}

fn decode_ico_bmp_dib(dib: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    if dib.len() < 40 {
        return Err("truncated BMP DIB in .ico".to_string());
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if header_size < 40 || header_size > dib.len() {
        return Err("invalid BMP DIB header size in .ico".to_string());
    }
    let width = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let height_raw = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    let bpp = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    if compression != 0 {
        return Err(format!(
            "unsupported compressed BMP DIB ({compression}) in .ico"
        ));
    }
    let top_down = height_raw < 0;
    let height = (height_raw.unsigned_abs()) / 2;
    if width <= 0 || height == 0 || (width as u32) > MAX_ICON_DIM || height > MAX_ICON_DIM {
        return Err("invalid BMP DIB dimensions in .ico".to_string());
    }
    let w = width as u32;
    let h = height;
    let pixels = &dib[header_size..];

    match bpp {
        32 => {
            let row_bytes = (w as usize) * 4;
            let needed = row_bytes
                .checked_mul(h as usize)
                .ok_or("ico pixel size overflow")?;
            if pixels.len() < needed {
                return Err("truncated 32-bit BMP DIB pixels in .ico".to_string());
            }
            let mut rgba = vec![0u8; needed];
            for y in 0..h as usize {
                let src_y = if top_down { y } else { (h as usize - 1) - y };
                let src_row = &pixels[src_y * row_bytes..(src_y + 1) * row_bytes];
                let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                for x in 0..w as usize {
                    let s = x * 4;
                    dst_row[s] = src_row[s + 2];
                    dst_row[s + 1] = src_row[s + 1];
                    dst_row[s + 2] = src_row[s];
                    dst_row[s + 3] = src_row[s + 3];
                }
            }
            Ok((rgba, w, h))
        }
        24 => {
            let xor_stride = ((w as usize * 3) + 3) & !3;
            let xor_size = xor_stride
                .checked_mul(h as usize)
                .ok_or("ico 24-bit size overflow")?;
            if pixels.len() < xor_size {
                return Err("truncated 24-bit BMP DIB pixels in .ico".to_string());
            }
            let and_stride = (w as usize).div_ceil(32) * 4;
            let and_mask = pixels.get(xor_size..xor_size + and_stride * h as usize);
            let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
            for y in 0..h as usize {
                let src_y = if top_down { y } else { (h as usize - 1) - y };
                let src_row = &pixels[src_y * xor_stride..(src_y + 1) * xor_stride];
                for x in 0..w as usize {
                    let d = (y * w as usize + x) * 4;
                    let s = x * 3;
                    rgba[d] = src_row[s + 2];
                    rgba[d + 1] = src_row[s + 1];
                    rgba[d + 2] = src_row[s];
                    let alpha = if let Some(mask) = and_mask {
                        let byte = mask[src_y * and_stride + (x / 8)];
                        if (byte & (0x80 >> (x % 8))) != 0 {
                            0
                        } else {
                            255
                        }
                    } else {
                        255
                    };
                    rgba[d + 3] = alpha;
                }
            }
            Ok((rgba, w, h))
        }
        other => Err(format!("unsupported {other}-bit BMP DIB in .ico")),
    }
}

fn decode_png(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    if bytes.len() < 8 || !bytes.starts_with(PNG_SIG) {
        return Err("invalid PNG signature".to_string());
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut color_type = 0u8;
    let mut have_ihdr = false;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            return Err("PNG chunk length overflow".to_string());
        };
        let Some(next_pos) = data_end.checked_add(4) else {
            return Err("PNG chunk CRC overflow".to_string());
        };
        if next_pos > bytes.len() {
            return Err("truncated PNG chunk".to_string());
        }
        let chunk = &bytes[data_start..data_end];
        match kind {
            b"IHDR" => {
                if chunk.len() != 13 {
                    return Err("invalid PNG IHDR length".to_string());
                }
                width = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                height = u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                let bit_depth = chunk[8];
                color_type = chunk[9];
                let compression = chunk[10];
                let filter = chunk[11];
                let interlace = chunk[12];
                if width == 0 || height == 0 || width > MAX_ICON_DIM || height > MAX_ICON_DIM {
                    return Err("invalid PNG dimensions".to_string());
                }
                if compression != 0 || filter != 0 || interlace != 0 {
                    return Err("unsupported PNG compression/filter/interlace mode".to_string());
                }
                if bit_depth != 8 {
                    return Err(format!(
                        "unsupported PNG bit depth {bit_depth} (expected 8)"
                    ));
                }
                have_ihdr = true;
            }
            b"PLTE" => {
                palette.clear();
                for rgb in chunk.as_chunks::<3>().0 {
                    palette.push(*rgb);
                }
            }
            b"tRNS" => {
                trns = chunk.to_vec();
            }
            b"IDAT" => {
                idat.extend_from_slice(chunk);
            }
            b"IEND" => break,
            _ => {}
        }
        pos = next_pos;
    }

    if !have_ihdr {
        return Err("PNG missing IHDR".to_string());
    }
    let bpp: usize = match color_type {
        0 | 3 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        other => return Err(format!("unsupported PNG color type {other}")),
    };
    let raw = unzlib_bytes(&idat).map_err(|e| format!("PNG inflate failed: {e}"))?;
    let stride = (width as usize) * bpp;
    let expected = (stride + 1)
        .checked_mul(height as usize)
        .ok_or("PNG image size overflow")?;
    if raw.len() < expected {
        return Err("truncated PNG pixel data".to_string());
    }

    let mut prev = vec![0u8; stride];
    let mut cur = vec![0u8; stride];
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);

    for y in 0..height as usize {
        let row_in = &raw[y * (stride + 1)..(y + 1) * (stride + 1)];
        let filter = row_in[0];
        let scan = &row_in[1..];
        for i in 0..stride {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            cur[i] = match filter {
                0 => scan[i],
                1 => scan[i].wrapping_add(a),
                2 => scan[i].wrapping_add(b),
                3 => scan[i].wrapping_add(((a as u16 + b as u16) >> 1) as u8),
                4 => scan[i].wrapping_add(paeth(a, b, c)),
                other => return Err(format!("unsupported PNG filter {other}")),
            };
        }
        match color_type {
            0 => {
                for &g in &cur {
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
            }
            2 => {
                for px in cur.as_chunks::<3>().0 {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            3 => {
                for &idx in &cur {
                    let rgb = palette.get(idx as usize).copied().unwrap_or([0, 0, 0]);
                    let a = trns.get(idx as usize).copied().unwrap_or(255);
                    rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], a]);
                }
            }
            4 => {
                for px in cur.as_chunks::<2>().0 {
                    rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            6 => {
                rgba.extend_from_slice(&cur);
            }
            _ => unreachable!(),
        }
        std::mem::swap(&mut prev, &mut cur);
    }

    Ok((rgba, width, height))
}

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a = a as i32;
    let b = b as i32;
    let c = c as i32;
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_shipped_spid3r_ico() {
        let path = std::path::Path::new("packaging/nsis/assets/spid3r.ico");
        if path.is_file() {
            let bytes = std::fs::read(path).expect("read spid3r.ico");
            let (rgba, w, h) = decode_icon_bytes(&bytes).expect("decode spid3r.ico");
            assert!(w > 0 && h > 0);
            assert_eq!(rgba.len(), (w * h * 4) as usize);
        }
    }

    #[test]
    fn rejects_invalid_icon_bytes() {
        assert!(decode_icon_bytes(b"not an icon").is_err());
    }

    #[test]
    fn roundtrip_png_ico_and_icns_from_rgba() {
        let (rgba, w, h) = generate_default_icon_rgba(64);
        let png = encode_png_rgba(&rgba, w, h).expect("encode png");
        assert!(png.starts_with(PNG_SIG));
        let (dec_rgba, dw, dh) = decode_icon_bytes(&png).expect("decode png");
        assert_eq!((dw, dh), (64, 64));
        assert_eq!(dec_rgba, rgba);

        // Multi-size Windows ICO round-trip.
        let ico = encode_ico_multi(&rgba, w, h, WINDOWS_ICO_SIZES).expect("encode ico");
        assert_eq!(u16::from_le_bytes([ico[0], ico[1]]), 0);
        assert_eq!(u16::from_le_bytes([ico[2], ico[3]]), 1);
        assert_eq!(u16::from_le_bytes([ico[4], ico[5]]), 4);
        let (ico_rgba, iw, ih) = decode_icon_bytes(&ico).expect("decode generated ico");
        assert_eq!((iw, ih), (256, 256));
        assert_eq!(ico_rgba.len(), 256 * 256 * 4);

        // Apple .icns verification: magic + ic07/ic08/ic09/ic10 PNG chunks.
        let icns = encode_icns(&rgba, w, h).expect("encode icns");
        assert_eq!(&icns[0..4], b"icns");
        let total = u32::from_be_bytes([icns[4], icns[5], icns[6], icns[7]]) as usize;
        assert_eq!(total, icns.len());
        let mut pos = 8usize;
        let mut tags = Vec::new();
        while pos + 8 <= icns.len() {
            let tag = &icns[pos..pos + 4];
            let clen =
                u32::from_be_bytes([icns[pos + 4], icns[pos + 5], icns[pos + 6], icns[pos + 7]])
                    as usize;
            assert!(clen >= 8 && pos + clen <= icns.len());
            assert!(icns[pos + 8..pos + clen].starts_with(PNG_SIG));
            tags.push(tag.to_vec());
            pos += clen;
        }
        assert_eq!(
            tags,
            vec![
                b"ic07".to_vec(),
                b"ic08".to_vec(),
                b"ic09".to_vec(),
                b"ic10".to_vec()
            ]
        );
    }
}
