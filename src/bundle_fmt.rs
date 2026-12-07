//! Pure-Rust binary packaging primitives (Phase 4, GUI-02):
//! - Windows PE32/PE32+ `.rsrc` resource patcher (`RT_ICON`, `RT_GROUP_ICON`,
//!   `RT_VERSION` (`VS_VERSIONINFO`), `RT_MANIFEST` PerMonitorV2 DPI-aware)
//! - POSIX USTAR `.tar` and `.tar.gz` archive builder
//! - Debian `.deb` (`ar` + `debian-binary` + `control.tar.gz` + `data.tar.gz`) builder
//!
//! Zero external crates, zero `unsafe`.

use crate::stdlib::compress::gzip_compress_bytes;

// ============================================================================
// 1. Pure-Rust Windows PE Resource Patcher
// ============================================================================

/// Metadata patched into a Windows PE executable's resource section.
#[derive(Clone, Debug)]
pub struct PeResourceSpec {
    /// Multi-size `(pixel_size, png_bytes)` entries for `RT_ICON` / `RT_GROUP_ICON`.
    pub icon_pngs: Vec<(u32, Vec<u8>)>,
    /// Product display name (e.g. `"Acme Notes"`).
    pub product_name: String,
    /// File description shown in Task Manager / Explorer Properties.
    pub file_description: String,
    /// Original executable filename (e.g. `"AcmeNotes.exe"`).
    pub original_filename: String,
    /// Semantic version string (e.g. `"1.2.3"`).
    pub version: String,
    /// Copyright notice.
    pub copyright: String,
}

fn align_up(val: usize, align: usize) -> usize {
    if align <= 1 {
        return val;
    }
    (val + align - 1) & !(align - 1)
}

fn align_up_u32(val: u32, align: u32) -> u32 {
    if align <= 1 {
        return val;
    }
    val.saturating_add(align - 1) & !(align - 1)
}

fn parse_four_part_version(ver: &str) -> [u16; 4] {
    let core = ver.split('-').next().unwrap_or(ver);
    let mut parts = [0u16; 4];
    for (i, seg) in core.split('.').take(4).enumerate() {
        parts[i] = seg.trim().parse::<u16>().unwrap_or(0);
    }
    parts
}

fn push_utf16le_nul(out: &mut Vec<u8>, s: &str) {
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// Build a UTF-16LE `String` block inside `StringTable`.
fn build_ver_string(key: &str, val: &str) -> Vec<u8> {
    let mut b = Vec::new();
    let val_utf16_len = (val.encode_utf16().count() + 1) as u16;
    b.extend_from_slice(&0u16.to_le_bytes()); // wLength (patched)
    b.extend_from_slice(&val_utf16_len.to_le_bytes()); // wValueLength (in UTF-16 code units)
    b.extend_from_slice(&1u16.to_le_bytes()); // wType = 1 (text)
    push_utf16le_nul(&mut b, key);
    pad4(&mut b);
    push_utf16le_nul(&mut b, val);
    let len = b.len() as u16;
    b[0..2].copy_from_slice(&len.to_le_bytes());
    b
}

/// Build a Windows `VS_VERSIONINFO` resource blob (`RT_VERSION`, ID 1).
pub fn build_vs_version_info(spec: &PeResourceSpec) -> Vec<u8> {
    let v = parse_four_part_version(&spec.version);
    let ver_str = format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3]);

    // StringTable ("040904B0" = US English, Unicode)
    let mut st = Vec::new();
    st.extend_from_slice(&0u16.to_le_bytes()); // wLength
    st.extend_from_slice(&0u16.to_le_bytes()); // wValueLength
    st.extend_from_slice(&1u16.to_le_bytes()); // wType
    push_utf16le_nul(&mut st, "040904B0");
    pad4(&mut st);
    for (k, val) in [
        ("FileDescription", spec.file_description.as_str()),
        ("FileVersion", ver_str.as_str()),
        ("InternalName", spec.original_filename.as_str()),
        ("LegalCopyright", spec.copyright.as_str()),
        ("OriginalFilename", spec.original_filename.as_str()),
        ("ProductName", spec.product_name.as_str()),
        ("ProductVersion", spec.version.as_str()),
    ] {
        pad4(&mut st);
        st.extend_from_slice(&build_ver_string(k, val));
    }
    let st_len = st.len() as u16;
    st[0..2].copy_from_slice(&st_len.to_le_bytes());

    // StringFileInfo
    let mut sfi = Vec::new();
    sfi.extend_from_slice(&0u16.to_le_bytes());
    sfi.extend_from_slice(&0u16.to_le_bytes());
    sfi.extend_from_slice(&1u16.to_le_bytes());
    push_utf16le_nul(&mut sfi, "StringFileInfo");
    pad4(&mut sfi);
    sfi.extend_from_slice(&st);
    let sfi_len = sfi.len() as u16;
    sfi[0..2].copy_from_slice(&sfi_len.to_le_bytes());

    // Var ("Translation": 0x0409, 0x04B0)
    let mut var = Vec::new();
    var.extend_from_slice(&0u16.to_le_bytes());
    var.extend_from_slice(&4u16.to_le_bytes()); // 4 bytes
    var.extend_from_slice(&0u16.to_le_bytes()); // binary
    push_utf16le_nul(&mut var, "Translation");
    pad4(&mut var);
    var.extend_from_slice(&0x0409u16.to_le_bytes());
    var.extend_from_slice(&0x04B0u16.to_le_bytes());
    let var_len = var.len() as u16;
    var[0..2].copy_from_slice(&var_len.to_le_bytes());

    // VarFileInfo
    let mut vfi = Vec::new();
    vfi.extend_from_slice(&0u16.to_le_bytes());
    vfi.extend_from_slice(&0u16.to_le_bytes());
    vfi.extend_from_slice(&1u16.to_le_bytes());
    push_utf16le_nul(&mut vfi, "VarFileInfo");
    pad4(&mut vfi);
    vfi.extend_from_slice(&var);
    let vfi_len = vfi.len() as u16;
    vfi[0..2].copy_from_slice(&vfi_len.to_le_bytes());

    // Root VS_VERSIONINFO + VS_FIXEDFILEINFO (52 bytes)
    let mut root = Vec::new();
    root.extend_from_slice(&0u16.to_le_bytes()); // wLength
    root.extend_from_slice(&52u16.to_le_bytes()); // wValueLength = sizeof(VS_FIXEDFILEINFO)
    root.extend_from_slice(&0u16.to_le_bytes()); // wType = 0 (binary)
    push_utf16le_nul(&mut root, "VS_VERSION_INFO");
    pad4(&mut root);

    let ver_ms = ((v[0] as u32) << 16) | (v[1] as u32);
    let ver_ls = ((v[2] as u32) << 16) | (v[3] as u32);
    root.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes()); // dwSignature
    root.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // dwStrucVersion
    root.extend_from_slice(&ver_ms.to_le_bytes()); // dwFileVersionMS
    root.extend_from_slice(&ver_ls.to_le_bytes()); // dwFileVersionLS
    root.extend_from_slice(&ver_ms.to_le_bytes()); // dwProductVersionMS
    root.extend_from_slice(&ver_ls.to_le_bytes()); // dwProductVersionLS
    root.extend_from_slice(&0x0000_003Fu32.to_le_bytes()); // dwFileFlagsMask
    root.extend_from_slice(&0u32.to_le_bytes()); // dwFileFlags
    root.extend_from_slice(&0x0004_0004u32.to_le_bytes()); // dwFileOS (VOS_NT_WINDOWS32)
    root.extend_from_slice(&0x0000_0001u32.to_le_bytes()); // dwFileType (VFT_APP)
    root.extend_from_slice(&0u32.to_le_bytes()); // dwFileSubtype
    root.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateMS
    root.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateLS

    pad4(&mut root);
    root.extend_from_slice(&sfi);
    pad4(&mut root);
    root.extend_from_slice(&vfi);

    let root_len = root.len() as u16;
    root[0..2].copy_from_slice(&root_len.to_le_bytes());
    root
}

/// Build the PerMonitorV2 DPI-aware Windows application manifest XML (`RT_MANIFEST`, ID 1).
pub fn build_windows_manifest_xml(product_name: &str, version: &str) -> Vec<u8> {
    let v = parse_four_part_version(version);
    let safe_name: String = product_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let assembly_name = if safe_name.is_empty() {
        "Spid3rApp"
    } else {
        safe_name.as_str()
    };
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="{}.{}.{}.{}" processorArchitecture="*" name="{}" type="win32"/>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#,
        v[0], v[1], v[2], v[3], assembly_name
    );
    xml.into_bytes()
}

/// Build `GRPICONDIR` + `GRPICONDIRENTRY` (`RT_GROUP_ICON`, ID 1) referencing
/// `RT_ICON` resource IDs `1..=icon_pngs.len()`.
fn build_group_icon_dir(icon_pngs: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = icon_pngs.len() as u16;
    let mut out = Vec::with_capacity(6 + icon_pngs.len() * 14);
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (icon)
    out.extend_from_slice(&count.to_le_bytes());
    for (idx, (sz, png)) in icon_pngs.iter().enumerate() {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim); // bWidth
        out.push(dim); // bHeight
        out.push(0); // bColorCount
        out.push(0); // bReserved
        out.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        out.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        out.extend_from_slice(&(png.len() as u32).to_le_bytes()); // dwBytesInRes
        out.extend_from_slice(&((idx + 1) as u16).to_le_bytes()); // nID (RT_ICON id)
    }
    out
}

type RsrcItem = (u32, Vec<u8>);
type RsrcTypeGroup = (u32, Vec<RsrcItem>);

/// Build a 3-level PE `.rsrc` section image mapped at `section_rva`.
/// `types` must be sorted ascending by `type_id`, and each type's `(res_id, data)`
/// list sorted ascending by `res_id`.
fn build_rsrc_section(section_rva: u32, types: &[RsrcTypeGroup]) -> Vec<u8> {
    const DIR_HDR: usize = 16;
    const DIR_ENT: usize = 8;
    const DATA_ENT: usize = 16;
    const SUBDIR_BIT: u32 = 0x8000_0000;
    const LANG_EN_US: u32 = 0x0409;

    // Layout:
    //   [Type Dir (16 + 8*T)]
    //   [Name/ID Dirs for each type (16 + 8*N_t)]
    //   [Lang Dirs for each resource item (16 + 8*1)]
    //   [Data Entry structs (16 * total_items)]
    //   [4-byte aligned raw payload blobs]
    let total_types = types.len();
    let total_items: usize = types.iter().map(|(_, items)| items.len()).sum();

    let type_dir_size = DIR_HDR + total_types * DIR_ENT;
    let mut name_dir_offsets = Vec::with_capacity(total_types);
    let mut cursor = type_dir_size;
    for (_, items) in types {
        name_dir_offsets.push(cursor);
        cursor += DIR_HDR + items.len() * DIR_ENT;
    }
    let lang_dirs_start = cursor;
    cursor += total_items * (DIR_HDR + DIR_ENT);
    let data_entries_start = cursor;
    cursor += total_items * DATA_ENT;
    cursor = align_up(cursor, 4);

    let mut blob_offsets = Vec::with_capacity(total_items);
    for (_, items) in types {
        for (_, blob) in items {
            cursor = align_up(cursor, 4);
            blob_offsets.push(cursor);
            cursor += blob.len();
        }
    }
    let total_size = align_up(cursor, 4);
    let mut buf = vec![0u8; total_size];

    let write_dir_header = |buf: &mut [u8], off: usize, id_count: usize| {
        buf[off + 14..off + 16].copy_from_slice(&(id_count as u16).to_le_bytes());
    };
    let write_dir_entry = |buf: &mut [u8], off: usize, id: u32, target: u32| {
        buf[off..off + 4].copy_from_slice(&id.to_le_bytes());
        buf[off + 4..off + 8].copy_from_slice(&target.to_le_bytes());
    };

    // Level 1: Type directory
    write_dir_header(&mut buf, 0, total_types);
    for (ti, (type_id, _)) in types.iter().enumerate() {
        write_dir_entry(
            &mut buf,
            DIR_HDR + ti * DIR_ENT,
            *type_id,
            SUBDIR_BIT | (name_dir_offsets[ti] as u32),
        );
    }

    // Level 2 & 3: Name/ID dirs, Language dirs, Data entries, Blobs
    let mut item_idx = 0usize;
    for (ti, (_, items)) in types.iter().enumerate() {
        let name_dir_off = name_dir_offsets[ti];
        write_dir_header(&mut buf, name_dir_off, items.len());
        for (ii, (res_id, blob)) in items.iter().enumerate() {
            let lang_dir_off = lang_dirs_start + item_idx * (DIR_HDR + DIR_ENT);
            let data_ent_off = data_entries_start + item_idx * DATA_ENT;
            let blob_off = blob_offsets[item_idx];

            // Level 2 entry -> Level 3 lang dir
            write_dir_entry(
                &mut buf,
                name_dir_off + DIR_HDR + ii * DIR_ENT,
                *res_id,
                SUBDIR_BIT | (lang_dir_off as u32),
            );
            // Level 3 lang dir -> Data entry
            write_dir_header(&mut buf, lang_dir_off, 1);
            write_dir_entry(
                &mut buf,
                lang_dir_off + DIR_HDR,
                LANG_EN_US,
                data_ent_off as u32,
            );
            // IMAGE_RESOURCE_DATA_ENTRY (RVA, Size, CodePage, Reserved)
            let data_rva = section_rva + (blob_off as u32);
            buf[data_ent_off..data_ent_off + 4].copy_from_slice(&data_rva.to_le_bytes());
            buf[data_ent_off + 4..data_ent_off + 8]
                .copy_from_slice(&(blob.len() as u32).to_le_bytes());
            // Copy raw resource bytes
            buf[blob_off..blob_off + blob.len()].copy_from_slice(blob);

            item_idx += 1;
        }
    }
    buf
}

/// Patch a Windows PE32/PE32+ executable buffer in-memory by appending a clean
/// `.spres` resource section containing icons (`RT_ICON` / `RT_GROUP_ICON`),
/// `VS_VERSIONINFO` (`RT_VERSION`), and PerMonitorV2 `RT_MANIFEST`.
///
/// Must be called **before** appending a `SPID3R-PAYLOAD` trailer.
pub fn patch_pe_resources(pe_bytes: &[u8], spec: &PeResourceSpec) -> Result<Vec<u8>, String> {
    if pe_bytes.len() < 0x40 || &pe_bytes[0..2] != b"MZ" {
        return Err("not a Windows PE executable (missing MZ header)".to_string());
    }
    let e_lfanew = u32::from_le_bytes([
        pe_bytes[0x3C],
        pe_bytes[0x3D],
        pe_bytes[0x3E],
        pe_bytes[0x3F],
    ]) as usize;
    if e_lfanew + 24 > pe_bytes.len() || &pe_bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return Err("invalid PE signature".to_string());
    }
    let coff_off = e_lfanew + 4;
    let num_sections =
        u16::from_le_bytes([pe_bytes[coff_off + 2], pe_bytes[coff_off + 3]]) as usize;
    let opt_size = u16::from_le_bytes([pe_bytes[coff_off + 16], pe_bytes[coff_off + 17]]) as usize;
    let opt_off = coff_off + 20;
    let sec_table_off = opt_off + opt_size;
    if sec_table_off + num_sections * 40 > pe_bytes.len() || opt_size < 0x70 {
        return Err("truncated PE optional header or section table".to_string());
    }

    let opt_magic = u16::from_le_bytes([pe_bytes[opt_off], pe_bytes[opt_off + 1]]);
    let (data_dir_off, num_rva_off) = match opt_magic {
        0x010B => (opt_off + 96, opt_off + 92),   // PE32
        0x020B => (opt_off + 112, opt_off + 108), // PE32+
        other => return Err(format!("unsupported PE optional magic 0x{:04x}", other)),
    };
    if data_dir_off + 24 > opt_off + opt_size {
        return Err("PE optional header too small for Resource DataDirectory".to_string());
    }
    let num_rva = u32::from_le_bytes([
        pe_bytes[num_rva_off],
        pe_bytes[num_rva_off + 1],
        pe_bytes[num_rva_off + 2],
        pe_bytes[num_rva_off + 3],
    ]);
    if num_rva < 3 {
        return Err("PE image lacks Resource DataDirectory slot".to_string());
    }

    let section_align = u32::from_le_bytes([
        pe_bytes[opt_off + 32],
        pe_bytes[opt_off + 33],
        pe_bytes[opt_off + 34],
        pe_bytes[opt_off + 35],
    ]);
    let file_align = u32::from_le_bytes([
        pe_bytes[opt_off + 36],
        pe_bytes[opt_off + 37],
        pe_bytes[opt_off + 38],
        pe_bytes[opt_off + 39],
    ]);
    if section_align == 0 || file_align == 0 {
        return Err("invalid zero PE alignment".to_string());
    }

    // Find min PointerToRawData (must leave room for one more 40-byte section header)
    // and max VirtualAddress/PointerToRawData ends across existing sections.
    let mut min_raw_ptr = usize::MAX;
    let mut max_virt_end = 0u32;
    let mut max_raw_end = 0usize;
    for s in 0..num_sections {
        let sh = sec_table_off + s * 40;
        let virt_size = u32::from_le_bytes([
            pe_bytes[sh + 8],
            pe_bytes[sh + 9],
            pe_bytes[sh + 10],
            pe_bytes[sh + 11],
        ]);
        let virt_addr = u32::from_le_bytes([
            pe_bytes[sh + 12],
            pe_bytes[sh + 13],
            pe_bytes[sh + 14],
            pe_bytes[sh + 15],
        ]);
        let raw_size = u32::from_le_bytes([
            pe_bytes[sh + 16],
            pe_bytes[sh + 17],
            pe_bytes[sh + 18],
            pe_bytes[sh + 19],
        ]);
        let raw_ptr = u32::from_le_bytes([
            pe_bytes[sh + 20],
            pe_bytes[sh + 21],
            pe_bytes[sh + 22],
            pe_bytes[sh + 23],
        ]) as usize;
        if raw_ptr > 0 {
            min_raw_ptr = min_raw_ptr.min(raw_ptr);
        }
        let span = virt_size.max(raw_size);
        max_virt_end = max_virt_end.max(virt_addr.saturating_add(span));
        max_raw_end = max_raw_end.max(raw_ptr.saturating_add(raw_size as usize));
    }

    let new_sh_off = sec_table_off + num_sections * 40;
    if new_sh_off + 40 > min_raw_ptr || new_sh_off + 40 > pe_bytes.len() {
        return Err("insufficient PE header padding for new resource section".to_string());
    }

    let new_rva = align_up_u32(max_virt_end, section_align);
    let new_raw_ptr = align_up(max_raw_end.max(pe_bytes.len()), file_align as usize);

    // Assemble sorted resource types: 3 (RT_ICON), 14 (RT_GROUP_ICON), 16 (RT_VERSION), 24 (RT_MANIFEST)
    let mut types: Vec<RsrcTypeGroup> = Vec::new();
    if !spec.icon_pngs.is_empty() {
        let icons: Vec<(u32, Vec<u8>)> = spec
            .icon_pngs
            .iter()
            .enumerate()
            .map(|(i, (_, png))| ((i + 1) as u32, png.clone()))
            .collect();
        types.push((3, icons));
        types.push((14, vec![(1, build_group_icon_dir(&spec.icon_pngs))]));
    }
    types.push((16, vec![(1, build_vs_version_info(spec))]));
    types.push((
        24,
        vec![(
            1,
            build_windows_manifest_xml(&spec.product_name, &spec.version),
        )],
    ));

    let rsrc_blob = build_rsrc_section(new_rva, &types);
    let rsrc_virt_size = rsrc_blob.len() as u32;
    let rsrc_raw_size = align_up_u32(rsrc_virt_size, file_align);
    let new_size_of_image = align_up_u32(new_rva.saturating_add(rsrc_virt_size), section_align);

    let mut out = pe_bytes.to_vec();
    if out.len() < new_raw_ptr {
        out.resize(new_raw_ptr, 0);
    }
    out.extend_from_slice(&rsrc_blob);
    let padded_end = new_raw_ptr + (rsrc_raw_size as usize);
    if out.len() < padded_end {
        out.resize(padded_end, 0);
    }

    // Write new 40-byte IMAGE_SECTION_HEADER (`.spres`)
    out[new_sh_off..new_sh_off + 8].copy_from_slice(b".spres\0\0");
    out[new_sh_off + 8..new_sh_off + 12].copy_from_slice(&rsrc_virt_size.to_le_bytes());
    out[new_sh_off + 12..new_sh_off + 16].copy_from_slice(&new_rva.to_le_bytes());
    out[new_sh_off + 16..new_sh_off + 20].copy_from_slice(&rsrc_raw_size.to_le_bytes());
    out[new_sh_off + 20..new_sh_off + 24].copy_from_slice(&(new_raw_ptr as u32).to_le_bytes());
    // PointerToRelocations, PointerToLinenumbers, NumberOfRelocations, NumberOfLinenumbers = 0
    out[new_sh_off + 24..new_sh_off + 36].fill(0);
    // Characteristics: IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ
    out[new_sh_off + 36..new_sh_off + 40].copy_from_slice(&0x4000_0040u32.to_le_bytes());

    // Update COFF NumberOfSections
    let new_sec_count = (num_sections + 1) as u16;
    out[coff_off + 2..coff_off + 4].copy_from_slice(&new_sec_count.to_le_bytes());
    // Update Optional Header SizeOfImage & zero CheckSum
    out[opt_off + 56..opt_off + 60].copy_from_slice(&new_size_of_image.to_le_bytes());
    out[opt_off + 64..opt_off + 68].fill(0);
    // Update Resource DataDirectory[2] (offset +16 inside DataDirectory array)
    let res_dd_off = data_dir_off + 2 * 8;
    out[res_dd_off..res_dd_off + 4].copy_from_slice(&new_rva.to_le_bytes());
    out[res_dd_off + 4..res_dd_off + 8].copy_from_slice(&rsrc_virt_size.to_le_bytes());

    Ok(out)
}

// ============================================================================
// 2. Pure-Rust POSIX USTAR `.tar` and `.tar.gz` Archive Builder
// ============================================================================

/// One file or directory entry to write into a USTAR `.tar` archive.
pub struct TarEntry {
    pub path: String,
    pub mode: u32,
    pub data: Vec<u8>,
    pub is_dir: bool,
}

fn write_octal(dst: &mut [u8], val: u64) {
    let width = dst.len().saturating_sub(1);
    let s = format!("{:0width$o}", val, width = width);
    let bytes = s.as_bytes();
    let start = bytes.len().saturating_sub(width);
    let slice = &bytes[start..];
    for b in dst.iter_mut() {
        *b = b'0';
    }
    let off = width.saturating_sub(slice.len());
    dst[off..off + slice.len()].copy_from_slice(slice);
    if let Some(last) = dst.last_mut() {
        *last = 0;
    }
}

/// Build an uncompressed POSIX USTAR `.tar` byte stream.
pub fn build_ustar(entries: &[TarEntry]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for entry in entries {
        let mut norm = entry.path.replace('\\', "/");
        if entry.is_dir && !norm.ends_with('/') {
            norm.push('/');
        }
        let (prefix, name) = if norm.len() <= 100 {
            ("", norm.as_str())
        } else if let Some(split) = norm[..norm.len().min(155)].rfind('/') {
            let p = &norm[..split];
            let n = &norm[split + 1..];
            if p.len() <= 155 && n.len() <= 100 {
                (p, n)
            } else {
                return Err(format!("tar path too long for USTAR: '{}'", norm));
            }
        } else {
            return Err(format!("tar path too long for USTAR: '{}'", norm));
        };

        let mut hdr = [0u8; 512];
        hdr[0..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut hdr[100..108], entry.mode as u64);
        write_octal(&mut hdr[108..116], 0); // uid
        write_octal(&mut hdr[116..124], 0); // gid
        let size = if entry.is_dir {
            0
        } else {
            entry.data.len() as u64
        };
        write_octal(&mut hdr[124..136], size);
        write_octal(&mut hdr[136..148], 1_700_000_000); // deterministic mtime
        hdr[148..156].fill(b' '); // checksum field filled with spaces during sum
        hdr[156] = if entry.is_dir { b'5' } else { b'0' };
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        hdr[265..269].copy_from_slice(b"root");
        hdr[297..301].copy_from_slice(b"root");
        if !prefix.is_empty() {
            hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        }
        let chksum: u64 = hdr.iter().map(|&b| b as u64).sum();
        let chk_str = format!("{:06o}\0 ", chksum);
        hdr[148..156].copy_from_slice(chk_str.as_bytes());

        out.extend_from_slice(&hdr);
        if !entry.is_dir && !entry.data.is_empty() {
            out.extend_from_slice(&entry.data);
            let rem = entry.data.len() % 512;
            if rem != 0 {
                out.resize(out.len() + (512 - rem), 0);
            }
        }
    }
    // End-of-archive: two 512-byte zero blocks.
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

/// Build a gzip-compressed `.tar.gz` byte stream.
pub fn build_tar_gz(entries: &[TarEntry]) -> Result<Vec<u8>, String> {
    let tar = build_ustar(entries)?;
    Ok(gzip_compress_bytes(&tar))
}

// ============================================================================
// 3. Pure-Rust Debian `.deb` (`ar`) Package Builder
// ============================================================================

/// Metadata and file contents for a Debian `.deb` package.
pub struct DebSpec {
    pub package_name: String,
    pub version: String,
    pub arch: String,
    pub maintainer: String,
    pub description: String,
    pub section: String,
    pub data_entries: Vec<TarEntry>,
}

fn push_ar_member(out: &mut Vec<u8>, name: &str, data: &[u8]) -> Result<(), String> {
    if name.len() > 16 {
        return Err(format!("ar member name '{}' exceeds 16 bytes", name));
    }
    let header = format!(
        "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        name,
        "1700000000",
        "0",
        "0",
        "100644",
        data.len()
    );
    debug_assert_eq!(header.len(), 60);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(data);
    if !data.len().is_multiple_of(2) {
        out.push(b'\n');
    }
    Ok(())
}

/// Sanitize a string into a valid Debian package name (`[a-z0-9][a-z0-9+.-]+`).
pub fn debian_package_name(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| {
            let lc = c.to_ascii_lowercase();
            if lc.is_ascii_alphanumeric() || matches!(lc, '-' | '.' | '+') {
                lc
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s = s
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string();
    if s.len() < 2 {
        format!("spid3r-{}", if s.is_empty() { "app" } else { s.as_str() })
    } else {
        s
    }
}

/// Build a valid Debian `.deb` binary package installable by `dpkg` / `apt`.
pub fn build_deb(spec: &DebSpec) -> Result<Vec<u8>, String> {
    let pkg_name = debian_package_name(&spec.package_name);
    let installed_bytes: usize = spec.data_entries.iter().map(|e| e.data.len()).sum();
    let installed_kb = installed_bytes.div_ceil(1024).max(1);
    let ver = if spec.version.trim().is_empty() {
        "1.0.0"
    } else {
        spec.version.trim()
    };
    let desc_line = spec
        .description
        .lines()
        .next()
        .unwrap_or("Spid3r desktop application")
        .trim();
    let desc = if desc_line.is_empty() {
        "Spid3r desktop application"
    } else {
        desc_line
    };
    let control_text = format!(
        "Package: {pkg}\n\
         Version: {ver}\n\
         Section: {sec}\n\
         Priority: optional\n\
         Architecture: {arch}\n\
         Installed-Size: {kb}\n\
         Maintainer: {maint}\n\
         Depends: libwebkit2gtk-4.1-0 | libwebkit2gtk-4.0-37, libgtk-3-0\n\
         Description: {desc}\n",
        pkg = pkg_name,
        ver = ver,
        sec = spec.section,
        arch = spec.arch,
        kb = installed_kb,
        maint = spec.maintainer,
        desc = desc,
    );

    let control_entries = vec![
        TarEntry {
            path: "./".to_string(),
            mode: 0o755,
            data: Vec::new(),
            is_dir: true,
        },
        TarEntry {
            path: "./control".to_string(),
            mode: 0o644,
            data: control_text.into_bytes(),
            is_dir: false,
        },
    ];
    let control_tar_gz = build_tar_gz(&control_entries)?;
    let data_tar_gz = build_tar_gz(&spec.data_entries)?;

    let mut deb = Vec::new();
    deb.extend_from_slice(b"!<arch>\n");
    push_ar_member(&mut deb, "debian-binary", b"2.0\n")?;
    push_ar_member(&mut deb, "control.tar.gz", &control_tar_gz)?;
    push_ar_member(&mut deb, "data.tar.gz", &data_tar_gz)?;
    Ok(deb)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_minimal_pe64() -> Vec<u8> {
        let mut pe = vec![0u8; 0x600];
        // DOS header
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        // PE signature + COFF header at 0x80
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        let coff = 0x84;
        pe[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
        pe[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes()); // 1 section
        pe[coff + 16..coff + 18].copy_from_slice(&0xF0u16.to_le_bytes()); // OptionalHeader size = 240
                                                                          // Optional header PE32+ at 0x98
        let opt = coff + 20;
        pe[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes()); // PE32+
        pe[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes()); // SectionAlignment
        pe[opt + 36..opt + 40].copy_from_slice(&0x0200u32.to_le_bytes()); // FileAlignment
        pe[opt + 56..opt + 60].copy_from_slice(&0x2000u32.to_le_bytes()); // SizeOfImage
        pe[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
                                                                        // First section header (.text) at opt + 240 = 0x188
        let sh = opt + 0xF0;
        pe[sh..sh + 8].copy_from_slice(b".text\0\0\0");
        pe[sh + 8..sh + 12].copy_from_slice(&0x100u32.to_le_bytes()); // VirtualSize
        pe[sh + 12..sh + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
        pe[sh + 16..sh + 20].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfRawData
        pe[sh + 20..sh + 24].copy_from_slice(&0x400u32.to_le_bytes()); // PointerToRawData
        pe
    }

    #[test]
    fn patches_pe_resources_and_preserves_valid_rsrc_tree() {
        let base = synthetic_minimal_pe64();
        let (rgba, w, h) = crate::icon::generate_default_icon_rgba(32);
        let png = crate::icon::encode_png_rgba(&rgba, w, h).unwrap();
        let spec = PeResourceSpec {
            icon_pngs: vec![(32, png)],
            product_name: "Acme Notes".to_string(),
            file_description: "Acme Notes App".to_string(),
            original_filename: "AcmeNotes.exe".to_string(),
            version: "1.2.3".to_string(),
            copyright: "Copyright (c) 2026 Acme".to_string(),
        };
        let patched = patch_pe_resources(&base, &spec).expect("patch PE");
        assert!(patched.len() > base.len());
        // NumberOfSections bumped from 1 -> 2
        assert_eq!(u16::from_le_bytes([patched[0x86], patched[0x87]]), 2);
        // Resource DataDirectory[2] at opt + 112 + 16 = 0x98 + 128 = 0x118
        let res_rva = u32::from_le_bytes([
            patched[0x118],
            patched[0x119],
            patched[0x11A],
            patched[0x11B],
        ]);
        let res_size = u32::from_le_bytes([
            patched[0x11C],
            patched[0x11D],
            patched[0x11E],
            patched[0x11F],
        ]);
        assert_eq!(res_rva, 0x2000);
        assert!(res_size > 200);
        // Second section header at 0x188 + 40 = 0x1B0 named `.spres`
        assert_eq!(&patched[0x1B0..0x1B8], b".spres\0\0");
        let raw_ptr = u32::from_le_bytes([
            patched[0x1B0 + 20],
            patched[0x1B0 + 21],
            patched[0x1B0 + 22],
            patched[0x1B0 + 23],
        ]) as usize;
        // Root resource directory has 4 ID entries (RT_ICON=3, RT_GROUP_ICON=14, RT_VERSION=16, RT_MANIFEST=24)
        let type_count = u16::from_le_bytes([patched[raw_ptr + 14], patched[raw_ptr + 15]]);
        assert_eq!(type_count, 4);
        let ids: Vec<u32> = (0..4)
            .map(|i| {
                let off = raw_ptr + 16 + i * 8;
                u32::from_le_bytes([
                    patched[off],
                    patched[off + 1],
                    patched[off + 2],
                    patched[off + 3],
                ])
            })
            .collect();
        assert_eq!(ids, vec![3, 14, 16, 24]);
    }

    #[test]
    fn builds_valid_deb_and_tar_gz_archives() {
        let deb = build_deb(&DebSpec {
            package_name: "Acme Notes".to_string(),
            version: "1.2.3".to_string(),
            arch: "amd64".to_string(),
            maintainer: "Acme <dev@acme.example>".to_string(),
            description: "Desktop note taking app".to_string(),
            section: "utils".to_string(),
            data_entries: vec![
                TarEntry {
                    path: "./usr/bin/acme-notes".to_string(),
                    mode: 0o755,
                    data: b"#!/bin/sh\necho hi\n".to_vec(),
                    is_dir: false,
                },
                TarEntry {
                    path: "./usr/share/applications/com.acme.notes.desktop".to_string(),
                    mode: 0o644,
                    data: b"[Desktop Entry]\nName=Acme Notes\n".to_vec(),
                    is_dir: false,
                },
            ],
        })
        .expect("build deb");
        assert!(deb.starts_with(b"!<arch>\n"));
        assert!(deb.windows(13).any(|w| w == b"debian-binary"));
        assert!(deb.windows(14).any(|w| w == b"control.tar.gz"));
        assert!(deb.windows(11).any(|w| w == b"data.tar.gz"));
    }
}
