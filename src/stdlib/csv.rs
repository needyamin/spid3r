//! RFC-4180 compliant CSV parser and writer with automatic type inference.
//!
//! Handles quoted fields, embedded newlines, escaped quotes, custom delimiters,
//! header extraction, and type inference for int, float, bool, null, and string.

use crate::value::collections::make_list;
use crate::value::{MapKey, Value};

pub fn parse_csv_text(text: &str, delimiter: char, has_header: bool) -> Result<Value, String> {
    parse_csv_text_opts(text, delimiter, has_header, true)
}

pub fn parse_csv_text_opts(
    text: &str,
    delimiter: char,
    has_header: bool,
    infer_types: bool,
) -> Result<Value, String> {
    // A UTF-8 BOM (EF BB BF) is not part of the first header name. Excel writes
    // one by default, and leaving it in makes `headers[0]` compare unequal to
    // the obvious string ("name" != "\u{feff}name"), so every column lookup by
    // name silently misses.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut raw_rows: Vec<Vec<(String, bool)>> = Vec::new();
    let mut cur_row: Vec<(String, bool)> = Vec::new();
    let mut cur_field = String::new();
    let mut cur_quoted = false;
    let mut in_quotes = false;

    if delimiter.is_ascii() {
        let bytes = text.as_bytes();
        let delim = delimiter as u8;
        let mut pos = 0usize;
        while pos < bytes.len() {
            if in_quotes {
                if let Some(rel) = super::swar::find_byte(&bytes[pos..], b'"') {
                    cur_field.push_str(&text[pos..pos + rel]);
                    pos += rel + 1;
                    if bytes.get(pos) == Some(&b'"') {
                        cur_field.push('"');
                        pos += 1;
                    } else {
                        in_quotes = false;
                    }
                } else {
                    cur_field.push_str(&text[pos..]);
                    pos = bytes.len();
                }
            } else if let Some(rel) = super::swar::find_csv_delim(&bytes[pos..], delim) {
                if rel > 0 {
                    cur_field.push_str(&text[pos..pos + rel]);
                    pos += rel;
                }
                let ch = bytes[pos];
                pos += 1;
                if ch == b'"' {
                    // RFC 4180: a quote may only open a field at the start of
                    // the field. A quote in the middle of an unquoted field is
                    // malformed input, not a silent mode switch.
                    if !cur_field.is_empty() || cur_quoted {
                        return Err("unexpected quote inside an unquoted CSV field".to_string());
                    }
                    in_quotes = true;
                    cur_quoted = true;
                } else if ch == delim {
                    cur_row.push((cur_field, cur_quoted));
                    cur_field = String::new();
                    cur_quoted = false;
                } else if ch == b'\r' {
                    if bytes.get(pos) == Some(&b'\n') {
                        pos += 1;
                    }
                    if cur_row.is_empty() && cur_field.is_empty() && !cur_quoted {
                        continue;
                    }
                    cur_row.push((cur_field, cur_quoted));
                    raw_rows.push(cur_row);
                    cur_row = Vec::new();
                    cur_field = String::new();
                    cur_quoted = false;
                } else {
                    if cur_row.is_empty() && cur_field.is_empty() && !cur_quoted {
                        continue;
                    }
                    cur_row.push((cur_field, cur_quoted));
                    raw_rows.push(cur_row);
                    cur_row = Vec::new();
                    cur_field = String::new();
                    cur_quoted = false;
                }
            } else {
                cur_field.push_str(&text[pos..]);
                pos = bytes.len();
            }
        }
    } else {
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_quotes {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        cur_field.push('"');
                    } else {
                        in_quotes = false;
                    }
                } else {
                    cur_field.push(ch);
                }
            } else if ch == '"' {
                if !cur_field.is_empty() || cur_quoted {
                    return Err("unexpected quote inside an unquoted CSV field".to_string());
                }
                in_quotes = true;
                cur_quoted = true;
            } else if ch == delimiter {
                cur_row.push((cur_field, cur_quoted));
                cur_field = String::new();
                cur_quoted = false;
            } else if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if cur_row.is_empty() && cur_field.is_empty() && !cur_quoted {
                    continue;
                }
                cur_row.push((cur_field, cur_quoted));
                raw_rows.push(cur_row);
                cur_row = Vec::new();
                cur_field = String::new();
                cur_quoted = false;
            } else if ch == '\n' {
                if cur_row.is_empty() && cur_field.is_empty() && !cur_quoted {
                    continue;
                }
                cur_row.push((cur_field, cur_quoted));
                raw_rows.push(cur_row);
                cur_row = Vec::new();
                cur_field = String::new();
                cur_quoted = false;
            } else {
                cur_field.push(ch);
            }
        }
    }

    if in_quotes {
        return Err("unclosed quote in CSV input".to_string());
    }

    if !cur_field.is_empty() || !cur_row.is_empty() || cur_quoted {
        cur_row.push((cur_field, cur_quoted));
        raw_rows.push(cur_row);
    }

    let (headers, data_rows) = if raw_rows.is_empty() {
        (Vec::new(), Vec::new())
    } else if has_header {
        let first = raw_rows.remove(0);
        let headers: Vec<Value> = first
            .into_iter()
            .map(|(s, _)| Value::Str(s.into()))
            .collect();
        (headers, raw_rows)
    } else {
        let max_cols = raw_rows.iter().map(|r| r.len()).max().unwrap_or(0);
        let headers: Vec<Value> = (0..max_cols)
            .map(|i| Value::Str(format!("col_{}", i).into()))
            .collect();
        (headers, raw_rows)
    };

    let rows_val: Vec<Value> = data_rows
        .into_iter()
        .map(|row| {
            let row_vals: Vec<Value> = row
                .into_iter()
                .map(|(f, quoted)| {
                    if !infer_types || quoted {
                        Value::Str(f.into())
                    } else {
                        infer_csv_value(&f)
                    }
                })
                .collect();
            make_list(row_vals)
        })
        .collect();

    let entries = vec![
        (MapKey::Str("headers".into()), make_list(headers)),
        (MapKey::Str("rows".into()), make_list(rows_val)),
    ];

    Ok(Value::ok(Value::Map(
        crate::value::collections::seq::make_map_ref(entries),
    )))
}

fn is_lossless_int_token(s: &str) -> bool {
    if s.is_empty() || s.starts_with('+') {
        return false;
    }
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    // Preserve leading-zero identifiers ("007", "0012") and "-0" as strings.
    if digits.len() > 1 && digits.starts_with('0') {
        return false;
    }
    if s == "-0" {
        return false;
    }
    true
}

fn is_lossless_float_token(s: &str) -> bool {
    if s.is_empty() || s.starts_with('+') || s.contains(['e', 'E']) {
        return false;
    }
    let body = s.strip_prefix('-').unwrap_or(s);
    let Some((int_part, frac_part)) = body.split_once('.') else {
        return false;
    };
    if int_part.is_empty()
        || frac_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    if int_part.len() > 1 && int_part.starts_with('0') {
        return false;
    }
    // Preserve trailing-zero decimal strings like "1.50" and "-0.0".
    if frac_part.ends_with('0') {
        return false;
    }
    true
}

pub fn infer_csv_value(field: &str) -> Value {
    // An empty field is null; surrounding whitespace on a non-empty field is
    // data, not a type marker. Trimming before inference turned " 42 " into the
    // int 42 and silently dropped the spaces on a round-trip, so a field with
    // any leading/trailing whitespace stays a string verbatim.
    if field.is_empty() {
        return Value::Null;
    }
    let trimmed = field.trim();
    if trimmed.is_empty() || trimmed != field {
        return Value::Str(field.to_string().into());
    }
    if trimmed == "NA" || trimmed == "null" || trimmed == "NULL" {
        Value::Null
    } else if is_lossless_int_token(trimmed) {
        if let Ok(i) = trimmed.parse::<i64>() {
            Value::Int(i)
        } else {
            Value::Str(field.to_string().into())
        }
    } else if is_lossless_float_token(trimmed) {
        if let Ok(f) = trimmed.parse::<f64>() {
            if f.is_finite() {
                Value::Float(f)
            } else {
                Value::Str(field.to_string().into())
            }
        } else {
            Value::Str(field.to_string().into())
        }
    } else if trimmed.eq_ignore_ascii_case("true") {
        Value::Bool(true)
    } else if trimmed.eq_ignore_ascii_case("false") {
        Value::Bool(false)
    } else {
        Value::Str(field.to_string().into())
    }
}

const CSV_SCRATCH_CAP_BYTES: usize = 64 * 1024;

thread_local! {
    static CSV_SCRATCH_BUF: std::cell::RefCell<String> =
        const { std::cell::RefCell::new(String::new()) };
}

/// Shrink an oversized thread-local CSV serialization buffer back below 64 KiB (`P6-4`).
#[inline]
fn cap_csv_scratch(buf: &mut String) {
    buf.clear();
    if buf.capacity() > CSV_SCRATCH_CAP_BYTES {
        *buf = String::with_capacity(4096);
    }
}

/// Trim this worker's pooled CSV formatting buffer (`P6-4`).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn trim_csv_scratch_buf() {
    let _ = CSV_SCRATCH_BUF.try_with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            buf.clear();
            buf.shrink_to_fit();
        }
    });
}

#[inline]
fn push_csv_raw(out: &mut String, raw: &str, delimiter: char, sanitize_prefix: bool) {
    let need_san = sanitize_prefix && raw.starts_with(['=', '+', '-', '@', '\t', '\r']);
    let need_quote = raw.contains(delimiter) || raw.contains(['"', '\n', '\r']);
    if !need_quote {
        if need_san {
            out.push('\'');
        }
        out.push_str(raw);
        return;
    }
    out.push('"');
    if need_san {
        out.push('\'');
    }
    let mut first = true;
    for chunk in raw.split('"') {
        if !first {
            out.push_str("\"\"");
        }
        first = false;
        out.push_str(chunk);
    }
    out.push('"');
}

/// Format a CSV cell directly into `out` without temporary per-cell heap strings (`P6-4`).
pub fn write_csv_field_into(out: &mut String, val: &Value, delimiter: char, sanitize: bool) {
    match val {
        Value::Null => {}
        Value::Str(s) => push_csv_raw(out, s.as_ref(), delimiter, sanitize),
        // VAL-01: export the actual UTF-8 text of a bytes cell instead of the
        // `<bytes len=N>` display placeholder; invalid UTF-8 is replaced
        // lossily so the CSV still contains readable content.
        Value::Bytes(b) => {
            let bytes = b.lock().unwrap();
            let s = String::from_utf8_lossy(bytes.as_slice());
            push_csv_raw(out, &s, delimiter, sanitize);
        }
        other => {
            let s = crate::value::display_value(other);
            push_csv_raw(out, &s, delimiter, false);
        }
    }
}

pub fn format_csv_field(val: &Value, delimiter: char) -> String {
    format_csv_field_opts(val, delimiter, false)
}

/// Format a CSV cell with optional formula-injection neutralization (`sanitize = true`,
/// V11): string cells beginning with `=`, `+`, `-`, `@`, `\t`, or `\r` are prefixed
/// with a single quote (`'`) so spreadsheet applications do not evaluate them as
/// formulas. Numeric `Int`/`Float` cells remain unescaped numbers.
pub fn format_csv_field_opts(val: &Value, delimiter: char, sanitize: bool) -> String {
    let mut out = String::new();
    write_csv_field_into(&mut out, val, delimiter, sanitize);
    out
}

pub fn write_csv_file(path: &str, headers: &[Value], rows: &[Value]) -> Result<Value, String> {
    write_csv_file_opts(path, headers, rows, ',', false)
}

fn format_csv_document_into(
    out: &mut String,
    headers: &[Value],
    rows: &[Value],
    delimiter: char,
    sanitize: bool,
) -> Result<(), String> {
    out.clear();
    for (idx, h) in headers.iter().enumerate() {
        if idx > 0 {
            out.push(delimiter);
        }
        write_csv_field_into(out, h, delimiter, sanitize);
    }
    out.push('\n');

    for (row_index, row_val) in rows.iter().enumerate() {
        let row_items = match row_val {
            Value::List(l) | Value::VecDyn(l) => l.lock().unwrap().clone_items(),
            Value::Tuple(t) => t.lock().unwrap().0.clone(),
            other => {
                return Err(format!(
                    "write_csv row expects a list or tuple, found {}",
                    crate::value::type_name(other)
                ));
            }
        };
        if row_items.len() != headers.len() {
            return Err(format!(
                "write_csv: row {} has {} field(s) but the header has {}",
                row_index + 1,
                row_items.len(),
                headers.len()
            ));
        }
        for (idx, cell) in row_items.iter().enumerate() {
            if idx > 0 {
                out.push(delimiter);
            }
            write_csv_field_into(out, cell, delimiter, sanitize);
        }
        out.push('\n');
    }
    Ok(())
}

/// Write `bytes` to `path` atomically: write a sibling temp file, then rename
/// it over the destination, so a crash or concurrent reader never observes a
/// half-written CSV.
fn write_atomic(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let target = std::path::Path::new(path);
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out.csv".to_string());
    let tmp = dir.join(format!(
        ".{}.tmp.{}.{}",
        name,
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, bytes)?;
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn write_csv_file_opts(
    path: &str,
    headers: &[Value],
    rows: &[Value],
    delimiter: char,
    sanitize: bool,
) -> Result<Value, String> {
    if let Err(msg) = super::file::check_reserved_windows_device(path, "write_csv") {
        return Ok(Value::err(Value::Str(msg.into())));
    }
    CSV_SCRATCH_BUF.with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            let fmt_res = format_csv_document_into(&mut buf, headers, rows, delimiter, sanitize);
            if let Err(e) = fmt_res {
                cap_csv_scratch(&mut buf);
                return Err(e);
            }
            let write_res = write_atomic(path, buf.as_bytes());
            cap_csv_scratch(&mut buf);
            match write_res {
                Ok(()) => Ok(Value::ok(Value::Null)),
                Err(e) => Ok(Value::err(Value::Str(
                    format!("cannot write csv to '{}': {}", path, e).into(),
                ))),
            }
        } else {
            let mut out = String::new();
            format_csv_document_into(&mut out, headers, rows, delimiter, sanitize)?;
            match write_atomic(path, out.as_bytes()) {
                Ok(()) => Ok(Value::ok(Value::Null)),
                Err(e) => Ok(Value::err(Value::Str(
                    format!("cannot write csv to '{}': {}", path, e).into(),
                ))),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_csv_basic() {
        let csv = "name,age,score,active\nAlice,30,95.5,true\nBob,25,null,false\n\"Charlie, Jr.\",40,NA,true\n";
        let res = parse_csv_text(csv, ',', true).unwrap();
        if let Value::Result(inner) = res {
            if let Ok(Value::Map(map_ref)) = &inner.0 {
                let map = map_ref.lock().unwrap();
                assert_eq!(map.len(), 2);
            } else {
                panic!("expected map");
            }
        } else {
            panic!("expected ok result");
        }
    }

    #[test]
    fn p6_4_csv_scratch_buffer_formats_and_caps_at_64kib() {
        assert_eq!(
            format_csv_field_opts(&Value::Str("=SUM(A1)".into()), ',', true),
            "'=SUM(A1)"
        );
        assert_eq!(
            format_csv_field_opts(&Value::Str("a, \"b\"".into()), ',', false),
            "\"a, \"\"b\"\"\""
        );
        let dir = std::env::temp_dir().join(format!("spid3r_p6_4_csv_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("burst.csv");
        let headers = vec![Value::Str("col".into()), Value::Str("payload".into())];
        let big = Value::Str("z".repeat(160 * 1024).into());
        let rows = vec![Value::List(crate::value::new_ref(
            crate::value::collections::seq::VecData::from_items(vec![
                Value::Str("=1+1".into()),
                big,
            ]),
        ))];
        let res = write_csv_file_opts(path.to_str().unwrap(), &headers, &rows, ',', true).unwrap();
        assert!(matches!(res, Value::Result(_)));
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with("col,payload\n'=1+1,"));
        CSV_SCRATCH_BUF.with(|cell| {
            let cap = cell.borrow().capacity();
            assert!(
                cap <= CSV_SCRATCH_CAP_BYTES,
                "CSV_SCRATCH_BUF retained {cap} bytes > 64 KiB cap"
            );
        });
        trim_csv_scratch_buf();
        CSV_SCRATCH_BUF.with(|cell| {
            assert_eq!(cell.borrow().capacity(), 0);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
