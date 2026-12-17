//! Binary serialization: MessagePack, CBOR and the protocol-buffers wire
//! format.
//!
//! All three map the same value model (null/bool/int/float/string/bytes/list/
//! map) onto bytes, so one set of helpers does the traversal. There is no
//! `.proto` compiler — `pb_encode`/`pb_decode` speak the wire format directly
//! (field number -> value), which is what a schema-less client needs and what
//! a generated stub would emit anyway.
//!
//! Nesting is capped at `MAX_DEPTH` so a cyclic list is an error, not a hang.

use crate::value::collections::seq::{make_list, MapData};
use crate::value::{MapKey, NativeCtx, Value};

const MAX_DEPTH: usize = 128;

/// FMT-01: budget-checked output buffer. The active step budget is charged in
/// 64 KiB chunks *before* bytes are appended, so an encoder cannot build an
/// output far beyond the remaining budget and only be rejected afterwards.
const BUDGET_CHARGE_CHUNK: usize = 64 * 1024;

struct BudgetBuf {
    buf: Vec<u8>,
    charged: usize,
}

impl BudgetBuf {
    fn new() -> Self {
        BudgetBuf {
            buf: Vec::new(),
            charged: 0,
        }
    }

    #[inline]
    fn charge_for(&mut self, add: usize) -> Result<(), String> {
        let projected = self.buf.len().saturating_add(add);
        if projected >= self.charged.saturating_add(BUDGET_CHARGE_CHUNK) {
            let delta = projected.saturating_sub(self.charged);
            crate::budget::charge_active_budget_bytes(delta)?;
            self.charged = projected;
        }
        Ok(())
    }

    #[inline]
    fn push(&mut self, b: u8) -> Result<(), String> {
        self.charge_for(1)?;
        self.buf.push(b);
        Ok(())
    }

    #[inline]
    fn extend_from_slice(&mut self, s: &[u8]) -> Result<(), String> {
        self.charge_for(s.len())?;
        self.buf.extend_from_slice(s);
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>, String> {
        let rem = self.buf.len().saturating_sub(self.charged);
        if rem >= crate::budget::BUDGET_BYTES_PER_STEP {
            crate::budget::charge_active_budget_bytes(rem)?;
        }
        Ok(self.buf)
    }
}

fn entries_of(m: &crate::value::Ref<MapData>) -> Vec<(MapKey, Value)> {
    crate::value::lock_ref(m).clone_entries()
}

fn build_map(pairs: Vec<(MapKey, Value)>) -> Value {
    Value::Map(crate::value::collections::seq::make_map_ref(pairs))
}

fn too_deep() -> String {
    format!("nesting deeper than {} levels (cyclic data?)", MAX_DEPTH)
}

// ------------------------------------------------------------------ msgpack

fn mp_put_str(out: &mut BudgetBuf, s: &str) -> Result<(), String> {
    let b = s.as_bytes();
    let n = b.len();
    if n < 32 {
        out.push(0xa0 | n as u8)?;
    } else if n < 256 {
        out.push(0xd9)?;
        out.push(n as u8)?;
    } else if n < 65536 {
        out.push(0xda)?;
        out.extend_from_slice(&(n as u16).to_be_bytes())?;
    } else {
        out.push(0xdb)?;
        out.extend_from_slice(&(n as u32).to_be_bytes())?;
    }
    out.extend_from_slice(b)
}

fn mp_put_int(out: &mut BudgetBuf, v: i64) -> Result<(), String> {
    if (0..128).contains(&v) {
        out.push(v as u8)?;
    } else if (-32..0).contains(&v) {
        out.push((v as i8) as u8)?;
    } else if v >= 0 {
        if v <= u8::MAX as i64 {
            out.push(0xcc)?;
            out.push(v as u8)?;
        } else if v <= u16::MAX as i64 {
            out.push(0xcd)?;
            out.extend_from_slice(&(v as u16).to_be_bytes())?;
        } else if v <= u32::MAX as i64 {
            out.push(0xce)?;
            out.extend_from_slice(&(v as u32).to_be_bytes())?;
        } else {
            out.push(0xcf)?;
            out.extend_from_slice(&(v as u64).to_be_bytes())?;
        }
    } else if v >= i8::MIN as i64 {
        out.push(0xd0)?;
        out.push((v as i8) as u8)?;
    } else if v >= i16::MIN as i64 {
        out.push(0xd1)?;
        out.extend_from_slice(&(v as i16).to_be_bytes())?;
    } else if v >= i32::MIN as i64 {
        out.push(0xd2)?;
        out.extend_from_slice(&(v as i32).to_be_bytes())?;
    } else {
        out.push(0xd3)?;
        out.extend_from_slice(&v.to_be_bytes())?;
    }
    Ok(())
}

/// Hidden dunder hooks attached to stdlib numeric maps (`bigint`, `decimal`,
/// `complex`, `rational`) — mirrors `Value::Map` display filtering so those
/// maps serialize cleanly through MsgPack and CBOR.
fn is_hidden_dunder_entry(k: &MapKey, val: &Value) -> bool {
    let MapKey::Str(s) = k else {
        return false;
    };
    let name = s.as_str();
    if name == "__display__" {
        return true;
    }
    name.starts_with("__")
        && name.ends_with("__")
        && matches!(
            val,
            Value::Function(_)
                | Value::VFunc(_)
                | Value::Cfn(_)
                | Value::Native(_)
                | Value::NativeClosure(_)
        )
}

fn msgpack_encode_into(v: &Value, out: &mut BudgetBuf, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    match v {
        Value::Null => out.push(0xc0)?,
        Value::Bool(b) => out.push(if *b { 0xc3 } else { 0xc2 })?,
        Value::Int(i) => mp_put_int(out, *i)?,
        Value::Float(f) => {
            out.push(0xcb)?;
            out.extend_from_slice(&f.to_be_bytes())?;
        }
        Value::Str(s) => mp_put_str(out, s)?,
        Value::Bytes(b) => {
            let b = b.lock().unwrap();
            let n = b.len();
            if n < 256 {
                out.push(0xc4)?;
                out.push(n as u8)?;
            } else if n < 65536 {
                out.push(0xc5)?;
                out.extend_from_slice(&(n as u16).to_be_bytes())?;
            } else {
                out.push(0xc6)?;
                out.extend_from_slice(&(n as u32).to_be_bytes())?;
            }
            out.extend_from_slice(&b)?;
        }
        Value::List(l) | Value::VecDyn(l) => {
            let items = l.lock().unwrap().clone_items();
            let n = items.len();
            if n < 16 {
                out.push(0x90 | n as u8)?;
            } else if n < 65536 {
                out.push(0xdc)?;
                out.extend_from_slice(&(n as u16).to_be_bytes())?;
            } else {
                out.push(0xdd)?;
                out.extend_from_slice(&(n as u32).to_be_bytes())?;
            }
            for it in items.iter() {
                msgpack_encode_into(it, out, depth + 1)?;
            }
        }
        Value::Map(m) => {
            // Skip hidden operator/display dunder hooks (e.g. bigint/decimal/complex maps)
            // so structured numeric stdlib values encode cleanly without failing on function hooks.
            let pairs: Vec<(MapKey, Value)> = entries_of(m)
                .into_iter()
                .filter(|(k, val)| !is_hidden_dunder_entry(k, val))
                .collect();
            let n = pairs.len();
            if n < 16 {
                out.push(0x80 | n as u8)?;
            } else if n < 65536 {
                out.push(0xde)?;
                out.extend_from_slice(&(n as u16).to_be_bytes())?;
            } else {
                out.push(0xdf)?;
                out.extend_from_slice(&(n as u32).to_be_bytes())?;
            }
            for (k, val) in pairs.iter() {
                match k {
                    MapKey::Str(s) => mp_put_str(out, s)?,
                    MapKey::Int(i) => mp_put_int(out, *i)?,
                    MapKey::Bool(b) => out.push(if *b { 0xc3 } else { 0xc2 })?,
                    MapKey::Null => out.push(0xc0)?,
                }
                msgpack_encode_into(val, out, depth + 1)?;
            }
        }
        other => {
            return Err(format!(
                "msgpack_encode: cannot encode a {} value",
                crate::value::type_name(other)
            ))
        }
    }
    Ok(())
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }
    /// Bytes not yet consumed. A container's element count can never exceed
    /// this (every element occupies at least one input byte), so it bounds
    /// any capacity hint derived from a length prefix.
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
    fn byte(&mut self) -> Result<u8, String> {
        if self.pos >= self.data.len() {
            return Err("unexpected end of input".to_string());
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        // `pos + n` must not wrap: a length prefix of 2^64-9 with pos=9 used to
        // wrap to 0, pass the bounds check, and panic on the slice below.
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "length prefix overflows the input size".to_string())?;
        if end > self.data.len() {
            return Err("unexpected end of input".to_string());
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u16be(&mut self) -> Result<u16, String> {
        let s = self.take(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u32be(&mut self) -> Result<u32, String> {
        let s = self.take(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u64be(&mut self) -> Result<u64, String> {
        let s = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(u64::from_be_bytes(a))
    }
}

/// Convert a decoded MessagePack/CBOR map key into the value model's key type.
///
/// FMT-02: the value model only supports null/bool/int/string keys. Other key
/// types (float, bytes, list, map, ...) used to collapse to `MapKey::Null`,
/// so distinct keys collided and the document changed on round-trip; they are
/// now rejected explicitly.
fn mp_key(v: Value, who: &str) -> Result<MapKey, String> {
    match v {
        Value::Null => Ok(MapKey::Null),
        Value::Bool(b) => Ok(MapKey::Bool(b)),
        Value::Int(i) => Ok(MapKey::Int(i)),
        Value::Str(s) => Ok(MapKey::Str(s.into())),
        other => Err(format!(
            "{}: unsupported map key type {} (only null, bool, int and string keys are supported)",
            who,
            crate::value::type_name(&other)
        )),
    }
}

fn msgpack_decode_from(r: &mut Reader, depth: usize) -> Result<Value, String> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    let b = r.byte()?;
    Ok(match b {
        0xc0 => Value::Null,
        0xc2 => Value::Bool(false),
        0xc3 => Value::Bool(true),
        0xc4 => {
            let n = r.byte()? as usize;
            Value::Bytes(crate::value::new_acyclic_ref(r.take(n)?.to_vec()))
        }
        0xc5 => {
            let n = r.u16be()? as usize;
            Value::Bytes(crate::value::new_acyclic_ref(r.take(n)?.to_vec()))
        }
        0xc6 => {
            let n = r.u32be()? as usize;
            Value::Bytes(crate::value::new_acyclic_ref(r.take(n)?.to_vec()))
        }
        0xca => {
            let bits = r.u32be()?;
            Value::Float(f32::from_bits(bits) as f64)
        }
        0xcb => {
            let bits = r.u64be()?;
            Value::Float(f64::from_bits(bits))
        }
        0xcc => Value::Int(r.byte()? as i64),
        0xcd => Value::Int(r.u16be()? as i64),
        0xce => Value::Int(r.u32be()? as i64),
        0xcf => {
            let u = r.u64be()?;
            let i = i64::try_from(u)
                .map_err(|_| format!("msgpack: uint64 {} overflows 64-bit signed int", u))?;
            Value::Int(i)
        }
        0xd0 => Value::Int(r.byte()? as i8 as i64),
        0xd1 => Value::Int(r.u16be()? as i16 as i64),
        0xd2 => Value::Int(r.u32be()? as i32 as i64),
        // 0xd3 is MessagePack `int 64` (signed, big-endian two's complement),
        // unlike 0xcf which is `uint 64`. Reinterpreting the 8 bytes as i64 is
        // the exact inverse of `mp_put_int`'s `v.to_be_bytes()` for negatives,
        // so it must NOT be range-checked like 0xcf (FMT-02).
        0xd3 => Value::Int(r.u64be()? as i64),
        0xd9 => {
            let n = r.byte()? as usize;
            let s = r.take(n)?;
            Value::Str(String::from_utf8_lossy(s).into())
        }
        0xda => {
            let n = r.u16be()? as usize;
            let s = r.take(n)?;
            Value::Str(String::from_utf8_lossy(s).into())
        }
        0xdb => {
            let n = r.u32be()? as usize;
            let s = r.take(n)?;
            Value::Str(String::from_utf8_lossy(s).into())
        }
        0xdc => {
            let n = r.u16be()? as usize;
            let mut items = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                items.push(msgpack_decode_from(r, depth + 1)?);
            }
            make_list(items)
        }
        0xdd => {
            let n = r.u32be()? as usize;
            let mut items = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                items.push(msgpack_decode_from(r, depth + 1)?);
            }
            make_list(items)
        }
        0xde => {
            let n = r.u16be()? as usize;
            let mut pairs = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                let k = mp_key(msgpack_decode_from(r, depth + 1)?, "msgpack_decode")?;
                let v = msgpack_decode_from(r, depth + 1)?;
                pairs.push((k, v));
            }
            build_map(pairs)
        }
        0xdf => {
            let n = r.u32be()? as usize;
            let mut pairs = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                let k = mp_key(msgpack_decode_from(r, depth + 1)?, "msgpack_decode")?;
                let v = msgpack_decode_from(r, depth + 1)?;
                pairs.push((k, v));
            }
            build_map(pairs)
        }
        _ => {
            if b < 0x80 {
                Value::Int(b as i64) // positive fixint
            } else if b >= 0xe0 {
                Value::Int(b as i8 as i64) // negative fixint
            } else if (0x80..0x90).contains(&b) {
                let n = (b & 0x0f) as usize;
                let mut pairs = Vec::with_capacity(n.min(r.remaining()));
                for _ in 0..n {
                    let k = mp_key(msgpack_decode_from(r, depth + 1)?, "msgpack_decode")?;
                    let v = msgpack_decode_from(r, depth + 1)?;
                    pairs.push((k, v));
                }
                build_map(pairs)
            } else if (0x90..0xa0).contains(&b) {
                let n = (b & 0x0f) as usize;
                let mut items = Vec::with_capacity(n.min(r.remaining()));
                for _ in 0..n {
                    items.push(msgpack_decode_from(r, depth + 1)?);
                }
                make_list(items)
            } else if (0xa0..0xc0).contains(&b) {
                let n = (b & 0x1f) as usize;
                let s = r.take(n)?;
                Value::Str(String::from_utf8_lossy(s).into())
            } else {
                return Err(format!("msgpack: unsupported type byte 0x{:02x}", b));
            }
        }
    })
}

// ---------------------------------------------------------------------- cbor

fn cbor_head(out: &mut BudgetBuf, major: u8, value: u64) -> Result<(), String> {
    let m = major << 5;
    if value < 24 {
        out.push(m | value as u8)?;
    } else if value < 256 {
        out.push(m | 24)?;
        out.push(value as u8)?;
    } else if value < 65536 {
        out.push(m | 25)?;
        out.extend_from_slice(&(value as u16).to_be_bytes())?;
    } else if value <= u32::MAX as u64 {
        out.push(m | 26)?;
        out.extend_from_slice(&(value as u32).to_be_bytes())?;
    } else {
        out.push(m | 27)?;
        out.extend_from_slice(&value.to_be_bytes())?;
    }
    Ok(())
}

fn cbor_encode_into(v: &Value, out: &mut BudgetBuf, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    match v {
        Value::Null => out.push(0xf6)?,
        Value::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 })?,
        Value::Int(i) => {
            if *i >= 0 {
                cbor_head(out, 0, *i as u64)?;
            } else {
                // Major type 1 encodes -(n+1), which is bitwise NOT in two's complement.
                cbor_head(out, 1, !(*i as u64))?;
            }
        }
        Value::Float(f) => {
            out.push(0xfb)?;
            out.extend_from_slice(&f.to_be_bytes())?;
        }
        Value::Str(s) => {
            cbor_head(out, 3, s.len() as u64)?;
            out.extend_from_slice(s.as_bytes())?;
        }
        Value::Bytes(b) => {
            let b = b.lock().unwrap();
            cbor_head(out, 2, b.len() as u64)?;
            out.extend_from_slice(&b)?;
        }
        Value::List(l) | Value::VecDyn(l) => {
            let items = l.lock().unwrap().clone_items();
            cbor_head(out, 4, items.len() as u64)?;
            for it in items.iter() {
                cbor_encode_into(it, out, depth + 1)?;
            }
        }
        Value::Map(m) => {
            let pairs: Vec<(MapKey, Value)> = entries_of(m)
                .into_iter()
                .filter(|(k, val)| !is_hidden_dunder_entry(k, val))
                .collect();
            cbor_head(out, 5, pairs.len() as u64)?;
            for (k, val) in pairs.iter() {
                match k {
                    MapKey::Str(s) => {
                        cbor_head(out, 3, s.len() as u64)?;
                        out.extend_from_slice(s.as_bytes())?;
                    }
                    MapKey::Int(i) => {
                        if *i >= 0 {
                            cbor_head(out, 0, *i as u64)?;
                        } else {
                            cbor_head(out, 1, !(*i as u64))?;
                        }
                    }
                    MapKey::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 })?,
                    MapKey::Null => out.push(0xf6)?,
                }
                cbor_encode_into(val, out, depth + 1)?;
            }
        }
        other => {
            return Err(format!(
                "cbor_encode: cannot encode a {} value",
                crate::value::type_name(other)
            ))
        }
    }
    Ok(())
}

fn cbor_read_head(r: &mut Reader) -> Result<(u8, u64), String> {
    let b = r.byte()?;
    let major = b >> 5;
    let info = b & 0x1f;
    let value = match info {
        0..=23 => info as u64,
        24 => r.byte()? as u64,
        25 => r.u16be()? as u64,
        26 => r.u32be()? as u64,
        27 => r.u64be()?,
        31 => {
            return Err("cbor: indefinite-length items are not supported".to_string());
        }
        _ => return Err(format!("cbor: reserved additional info {}", info)),
    };
    Ok((major, value))
}

fn cbor_decode_from(r: &mut Reader, depth: usize) -> Result<Value, String> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    let b = r
        .data
        .get(r.pos)
        .copied()
        .ok_or("unexpected end of input")?;
    // Simple values are not head-encoded.
    if b == 0xf4 {
        r.pos += 1;
        return Ok(Value::Bool(false));
    }
    if b == 0xf5 {
        r.pos += 1;
        return Ok(Value::Bool(true));
    }
    if b == 0xf6 {
        r.pos += 1;
        return Ok(Value::Null);
    }
    if b == 0xf7 {
        // FMT-02: CBOR `undefined` is distinct from `null`; the value model has
        // no undefined, so reject it instead of silently decoding it as null.
        return Err("cbor: undefined (0xf7) has no value-model representation".to_string());
    }
    if b == 0xfb {
        r.pos += 1;
        return Ok(Value::Float(f64::from_bits(r.u64be()?)));
    }
    if b == 0xfa {
        r.pos += 1;
        return Ok(Value::Float(f32::from_bits(r.u32be()?) as f64));
    }
    let (major, value) = cbor_read_head(r)?;
    Ok(match major {
        0 => {
            let i = i64::try_from(value).map_err(|_| {
                format!(
                    "cbor: unsigned integer {} overflows 64-bit signed int",
                    value
                )
            })?;
            Value::Int(i)
        }
        1 => {
            let n = i64::try_from(value)
                .ok()
                .and_then(|n| (-1i64).checked_sub(n))
                .ok_or_else(|| {
                    format!(
                        "cbor: negative integer -1 - {} overflows 64-bit signed int",
                        value
                    )
                })?;
            Value::Int(n)
        }
        2 => {
            let n =
                usize::try_from(value).map_err(|_| "cbor: length overflows usize".to_string())?;
            Value::Bytes(crate::value::new_acyclic_ref(r.take(n)?.to_vec()))
        }
        3 => {
            let n =
                usize::try_from(value).map_err(|_| "cbor: length overflows usize".to_string())?;
            Value::Str(String::from_utf8_lossy(r.take(n)?).into())
        }
        4 => {
            let n =
                usize::try_from(value).map_err(|_| "cbor: length overflows usize".to_string())?;
            let mut items = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                items.push(cbor_decode_from(r, depth + 1)?);
            }
            make_list(items)
        }
        5 => {
            let n =
                usize::try_from(value).map_err(|_| "cbor: length overflows usize".to_string())?;
            let mut pairs = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                let k = mp_key(cbor_decode_from(r, depth + 1)?, "cbor_decode")?;
                let v = cbor_decode_from(r, depth + 1)?;
                pairs.push((k, v));
            }
            build_map(pairs)
        }
        6 => {
            // FMT-02: tagged values (major type 6) are not interpreted; an
            // explicit error beats dropping the tag and returning the payload.
            return Err("cbor: tagged values (major type 6) are not supported".to_string());
        }
        7 => {
            return Err("cbor: unsupported simple/float value".to_string());
        }
        _ => return Err(format!("cbor: unsupported major type {}", major)),
    })
}

// ------------------------------------------------------------------ protobuf

fn pb_varint(out: &mut BudgetBuf, mut v: u64) -> Result<(), String> {
    while v >= 0x80 {
        out.push((v as u8) | 0x80)?;
        v >>= 7;
    }
    out.push(v as u8)
}

/// FMT-03: valid protobuf field numbers are 1..=2^29-1. Field 0 is illegal
/// and `field << 3` would silently wrap for larger values.
const PB_MAX_FIELD: u64 = 536_870_911;

fn pb_check_field(field: u64) -> Result<(), String> {
    if field == 0 || field > PB_MAX_FIELD {
        return Err(format!(
            "pb_encode: field number {} is out of range (1..={})",
            field, PB_MAX_FIELD
        ));
    }
    Ok(())
}

fn pb_tag(field: u64, wire: u64) -> Result<u64, String> {
    pb_check_field(field)?;
    field
        .checked_shl(3)
        .and_then(|t| t.checked_add(wire))
        .ok_or_else(|| format!("pb_encode: tag overflow for field {}", field))
}

fn pb_encode_field(out: &mut BudgetBuf, field: u64, v: &Value, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    pb_check_field(field)?;
    match v {
        Value::Int(i) => {
            pb_varint(out, pb_tag(field, 0)?)?;
            pb_varint(out, *i as u64)?;
        }
        Value::Bool(b) => {
            pb_varint(out, pb_tag(field, 0)?)?;
            pb_varint(out, if *b { 1 } else { 0 })?;
        }
        Value::Float(f) => {
            pb_varint(out, pb_tag(field, 1)?)?;
            out.extend_from_slice(&f.to_le_bytes())?;
        }
        Value::Str(s) => {
            pb_varint(out, pb_tag(field, 2)?)?;
            pb_varint(out, s.len() as u64)?;
            out.extend_from_slice(s.as_bytes())?;
        }
        Value::Bytes(b) => {
            let b = b.lock().unwrap();
            pb_varint(out, pb_tag(field, 2)?)?;
            pb_varint(out, b.len() as u64)?;
            out.extend_from_slice(&b)?;
        }
        Value::List(l) | Value::VecDyn(l) => {
            // A list becomes repeated occurrences of the field.
            let items = l.lock().unwrap().clone_items();
            for it in items.iter() {
                pb_encode_field(out, field, it, depth + 1)?;
            }
        }
        Value::Map(m) => {
            // A nested map becomes a length-delimited submessage.
            let mut inner = BudgetBuf::new();
            for (k, val) in entries_of(m).iter() {
                let f = match k {
                    MapKey::Int(i) if *i > 0 => *i as u64,
                    MapKey::Str(s) => s
                        .parse::<u64>()
                        .map_err(|_| format!("pb_encode: field name '{}' is not a number", s))?,
                    _ => return Err("pb_encode: field numbers must be positive ints".to_string()),
                };
                pb_check_field(f)?;
                pb_encode_field(&mut inner, f, val, depth + 1)?;
            }
            let inner = inner.finish()?;
            pb_varint(out, pb_tag(field, 2)?)?;
            pb_varint(out, inner.len() as u64)?;
            out.extend_from_slice(&inner)?;
        }
        Value::Null => {}
        other => {
            return Err(format!(
                "pb_encode: cannot encode a {} value",
                crate::value::type_name(other)
            ))
        }
    }
    Ok(())
}

fn pb_read_varint(r: &mut Reader) -> Result<u64, String> {
    let mut shift = 0u32;
    let mut out = 0u64;
    loop {
        let b = r.byte()?;
        // FMT-02: the 10th byte (shift == 63) can only contribute the top
        // bit; higher payload bits would be silently truncated by the shift.
        if shift == 63 && (b & 0x7f) > 1 {
            return Err("pb_decode: varint overflows 64 bits".to_string());
        }
        out |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(out);
        }
        shift += 7;
        if shift >= 64 {
            return Err("pb_decode: varint is too long".to_string());
        }
    }
}

/// Decode into `{field_number: [values...]}` — repeated fields accumulate,
/// and a nested message comes back as `bytes` (call `pb_decode` again).
fn pb_decode_into(
    r: &mut Reader,
    out: &mut Vec<(MapKey, Value)>,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(too_deep());
    }
    while r.pos < r.data.len() {
        let key = pb_read_varint(r)?;
        let field = key >> 3;
        let wire = (key & 7) as u8;
        if field == 0 {
            return Err("pb_decode: field number 0 is invalid".to_string());
        }
        if field > PB_MAX_FIELD {
            return Err(format!(
                "pb_decode: field number {} exceeds {}",
                field, PB_MAX_FIELD
            ));
        }
        let value = match wire {
            // Wire type 0 carries no signedness: protobuf `int64` negatives are
            // encoded as 10-byte two's-complement varints (matching
            // `pb_encode`'s `*i as u64`), so reinterpreting the 64 bits as i64
            // is the exact inverse and round-trips every Spid3r int. Values
            // with bit 63 set decode as negative, as in protobuf `int64`; a
            // `uint64` above i64::MAX has no representation in the value model.
            0 => Value::Int(pb_read_varint(r)? as i64),
            1 => {
                let s = r.take(8)?;
                let mut a = [0u8; 8];
                a.copy_from_slice(s);
                Value::Float(f64::from_le_bytes(a))
            }
            2 => {
                // FMT-02: reject a length prefix that does not fit in usize
                // instead of truncating it with `as usize`.
                let raw = pb_read_varint(r)?;
                let n = usize::try_from(raw)
                    .map_err(|_| format!("pb_decode: length prefix {} overflows usize", raw))?;
                Value::Bytes(crate::value::new_acyclic_ref(r.take(n)?.to_vec()))
            }
            5 => {
                let s = r.take(4)?;
                Value::Float(f32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f64)
            }
            other => {
                return Err(format!("pb_decode: unsupported wire type {}", other));
            }
        };
        out.push((MapKey::Int(field as i64), value));
    }
    Ok(())
}

// ------------------------------------------------------------------- natives

fn n_msgpack_encode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "msgpack_encode expects 1 argument, got {}",
            args.len()
        ));
    }
    let mut out = BudgetBuf::new();
    msgpack_encode_into(&args[0], &mut out, 0)?;
    let out = out.finish()?;
    Ok(Value::Bytes(crate::value::new_acyclic_ref(out)))
}

fn n_msgpack_decode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "msgpack_decode expects 1 argument, got {}",
            args.len()
        ));
    }
    let data = bytes_arg(&args[0], "msgpack_decode")?;
    crate::budget::charge_active_budget_bytes(data.len())?;
    let mut r = Reader::new(&data);
    match msgpack_decode_from(&mut r, 0) {
        Ok(v) => Ok(Value::ok(v)),
        Err(e) if crate::budget::is_budget_exhausted_err(&e) => Err(e),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

fn n_cbor_encode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "cbor_encode expects 1 argument, got {}",
            args.len()
        ));
    }
    let mut out = BudgetBuf::new();
    cbor_encode_into(&args[0], &mut out, 0)?;
    let out = out.finish()?;
    Ok(Value::Bytes(crate::value::new_acyclic_ref(out)))
}

fn n_cbor_decode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!(
            "cbor_decode expects 1 argument, got {}",
            args.len()
        ));
    }
    let data = bytes_arg(&args[0], "cbor_decode")?;
    crate::budget::charge_active_budget_bytes(data.len())?;
    let mut r = Reader::new(&data);
    match cbor_decode_from(&mut r, 0) {
        Ok(v) => Ok(Value::ok(v)),
        Err(e) if crate::budget::is_budget_exhausted_err(&e) => Err(e),
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

fn n_pb_encode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("pb_encode expects 1 argument, got {}", args.len()));
    }
    let pairs = match &args[0] {
        Value::Map(m) => entries_of(m),
        other => {
            return Err(format!(
                "pb_encode expects a map of field numbers, found {}",
                crate::value::type_name(other)
            ))
        }
    };
    let mut out = BudgetBuf::new();
    for (k, v) in pairs.iter() {
        let field = match k {
            MapKey::Int(i) if *i > 0 => *i as u64,
            MapKey::Str(s) => s
                .parse::<u64>()
                .map_err(|_| format!("pb_encode: field '{}' is not a number", s))?,
            _ => return Err("pb_encode: field numbers must be positive ints".to_string()),
        };
        pb_encode_field(&mut out, field, v, 0)?;
    }
    let out = out.finish()?;
    Ok(Value::Bytes(crate::value::new_acyclic_ref(out)))
}

fn n_pb_decode(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() != 1 {
        return Err(format!("pb_decode expects 1 argument, got {}", args.len()));
    }
    let data = bytes_arg(&args[0], "pb_decode")?;
    crate::budget::charge_active_budget_bytes(data.len())?;
    let mut r = Reader::new(&data);
    let mut pairs: Vec<(MapKey, Value)> = Vec::new();
    match pb_decode_into(&mut r, &mut pairs, 0) {
        Ok(()) => {
            // Group repeated fields into lists, keeping field order.
            let mut grouped: Vec<(MapKey, Value)> = Vec::new();
            let mut order: Vec<i64> = Vec::new();
            for (k, v) in pairs {
                let field = match k {
                    MapKey::Int(i) => i,
                    _ => 0,
                };
                if let Some(pos) = order.iter().position(|f| *f == field) {
                    if let Value::List(l) = &grouped[pos].1 {
                        crate::value::collections::seq::track_if_untracked(&v);
                        let need_track = {
                            let mut g = l.lock().unwrap();
                            let nt = g.needs_track_for(&v);
                            g.push_item(v);
                            nt
                        };
                        if need_track {
                            crate::value::gc::track(l.clone());
                        }
                    }
                } else {
                    order.push(field);
                    grouped.push((MapKey::Int(field), make_list(vec![v])));
                }
            }
            Ok(Value::ok(build_map(grouped)))
        }
        Err(e) => Ok(Value::err(Value::Str(e.into()))),
    }
}

fn bytes_arg(v: &Value, who: &str) -> Result<Vec<u8>, String> {
    match v {
        Value::Str(s) => Ok(s.as_bytes().to_vec()),
        Value::Bytes(b) => Ok(b.lock().unwrap().clone()),
        other => Err(format!(
            "{} expects a string or bytes, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

pub fn native_defs() -> Vec<crate::stdlib::NativeDef> {
    vec![
        ("msgpack_encode", n_msgpack_encode),
        ("msgpack_decode", n_msgpack_decode),
        ("cbor_encode", n_cbor_encode),
        ("cbor_decode", n_cbor_decode),
        ("pb_encode", n_pb_encode),
        ("pb_decode", n_pb_decode),
    ]
}

/// Fuzzing entry point for binary decoders (msgpack, CBOR, protobuf) (R12.2).
pub fn fuzz_decode_all(data: &[u8]) {
    let mut r1 = Reader::new(data);
    let _ = msgpack_decode_from(&mut r1, 0);
    let mut r2 = Reader::new(data);
    let _ = cbor_decode_from(&mut r2, 0);
    let mut r3 = Reader::new(data);
    let mut pb_out = Vec::new();
    let _ = pb_decode_into(&mut r3, &mut pb_out, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msgpack_fixed_encodings() {
        // Spec examples: 0x00 -> 0, 0xcc 0x80 -> 128, 0xa3 'a' 'b' 'c' -> "abc".
        let mut out = BudgetBuf::new();
        msgpack_encode_into(&Value::Int(0), &mut out, 0).unwrap();
        assert_eq!(out.finish().unwrap(), vec![0x00]);

        let mut out = BudgetBuf::new();
        msgpack_encode_into(&Value::Int(128), &mut out, 0).unwrap();
        assert_eq!(out.finish().unwrap(), vec![0xcc, 0x80]);

        let mut out = BudgetBuf::new();
        msgpack_encode_into(&Value::Str("abc".into()), &mut out, 0).unwrap();
        assert_eq!(out.finish().unwrap(), vec![0xa3, b'a', b'b', b'c']);
    }

    #[test]
    fn cbor_fixed_encodings() {
        // RFC 8949 examples: 0 -> 0x00, 23 -> 0x17, 24 -> 0x18 0x18.
        let mut out = BudgetBuf::new();
        cbor_encode_into(&Value::Int(0), &mut out, 0).unwrap();
        assert_eq!(out.finish().unwrap(), vec![0x00]);
        let mut out = BudgetBuf::new();
        cbor_encode_into(&Value::Int(23), &mut out, 0).unwrap();
        assert_eq!(out.finish().unwrap(), vec![0x17]);
        let mut out = BudgetBuf::new();
        cbor_encode_into(&Value::Int(24), &mut out, 0).unwrap();
        assert_eq!(out.finish().unwrap(), vec![0x18, 0x18]);
        // -1 -> 0x20
        let mut out = BudgetBuf::new();
        cbor_encode_into(&Value::Int(-1), &mut out, 0).unwrap();
        assert_eq!(out.finish().unwrap(), vec![0x20]);
    }

    #[test]
    fn pb_varint_roundtrip() {
        for v in [0u64, 1, 127, 128, 300, 16384, u32::MAX as u64, u64::MAX] {
            let mut out = BudgetBuf::new();
            pb_varint(&mut out, v).unwrap();
            let out = out.finish().unwrap();
            let mut r = Reader::new(&out);
            assert_eq!(pb_read_varint(&mut r).unwrap(), v);
        }
    }

    // -----------------------------------------------------------------
    // FMT-02: decoders must not silently change types/keys.
    // -----------------------------------------------------------------

    #[test]
    fn msgpack_rejects_unsupported_map_key_types() {
        // fixmap(1) { 0.0 (float64 key): 1 }
        let mut bytes = vec![0x81, 0xcb];
        bytes.extend_from_slice(&0.0f64.to_be_bytes());
        bytes.push(0x01);
        let mut r = Reader::new(&bytes);
        let e = msgpack_decode_from(&mut r, 0).unwrap_err();
        assert!(e.contains("unsupported map key type"), "got: {e}");
        assert!(e.contains("float"), "got: {e}");

        // Supported keys still decode: { "a": 1, 2: 3, true: 4, null: 5 }
        let bytes = vec![0x84, 0xa1, b'a', 0x01, 0x02, 0x03, 0xc3, 0x04, 0xc0, 0x05];
        let mut r = Reader::new(&bytes);
        let v = msgpack_decode_from(&mut r, 0).unwrap();
        match v {
            Value::Map(m) => assert_eq!(entries_of(&m).len(), 4),
            other => panic!("expected map, got {:?}", other),
        }
    }

    #[test]
    fn msgpack_int64_keeps_signed_two_complement_roundtrip() {
        for v in [i64::MIN, i64::MAX, -1, -1234567890123] {
            let mut out = BudgetBuf::new();
            msgpack_encode_into(&Value::Int(v), &mut out, 0).unwrap();
            let bytes = out.finish().unwrap();
            let mut r = Reader::new(&bytes);
            match msgpack_decode_from(&mut r, 0).unwrap() {
                Value::Int(i) => assert_eq!(i, v),
                other => panic!("expected int, got {:?}", other),
            }
        }
        // 0xcf is uint64 and stays range-checked.
        let mut bytes = vec![0xcf];
        bytes.extend_from_slice(&u64::MAX.to_be_bytes());
        let mut r = Reader::new(&bytes);
        let e = msgpack_decode_from(&mut r, 0).unwrap_err();
        assert!(e.contains("overflows"), "got: {e}");
    }

    #[test]
    fn cbor_rejects_undefined_tags_and_bad_map_keys() {
        // undefined (0xf7) is not null.
        let mut r = Reader::new(&[0xf7]);
        let e = cbor_decode_from(&mut r, 0).unwrap_err();
        assert!(e.contains("undefined"), "got: {e}");
        // null (0xf6) still decodes to Value::Null.
        let mut r = Reader::new(&[0xf6]);
        assert!(matches!(cbor_decode_from(&mut r, 0).unwrap(), Value::Null));
        // Tag 0 around 0: 0xc0 0x00.
        let mut r = Reader::new(&[0xc0, 0x00]);
        let e = cbor_decode_from(&mut r, 0).unwrap_err();
        assert!(e.contains("tagged values"), "got: {e}");
        // Map { h'a' (bytes key): 1 } — bytes keys have no MapKey variant.
        let mut r = Reader::new(&[0xa1, 0x41, b'a', 0x01]);
        let e = cbor_decode_from(&mut r, 0).unwrap_err();
        assert!(e.contains("unsupported map key type"), "got: {e}");
        assert!(e.contains("cbor_decode"), "got: {e}");
        // String-keyed map still decodes.
        let mut r = Reader::new(&[0xa1, 0x61, b'a', 0x01]);
        match cbor_decode_from(&mut r, 0).unwrap() {
            Value::Map(m) => assert_eq!(entries_of(&m).len(), 1),
            other => panic!("expected map, got {:?}", other),
        }
    }

    #[test]
    fn pb_varint_rejects_overflow_and_truncated_ten_byte_encodings() {
        // 10th byte with payload bits above bit 0 would be truncated.
        let bad = [0x80u8, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02];
        let mut r = Reader::new(&bad);
        let e = pb_read_varint(&mut r).unwrap_err();
        assert!(e.contains("overflows 64 bits"), "got: {e}");
        // 10th byte with continuation bit set is too long.
        let bad = [
            0x80u8, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x81, 0x00,
        ];
        let mut r = Reader::new(&bad);
        let e = pb_read_varint(&mut r).unwrap_err();
        assert!(e.contains("too long"), "got: {e}");
        // u64::MAX is valid (9 x 0xff, then 0x01).
        let good = [0xffu8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        let mut r = Reader::new(&good);
        assert_eq!(pb_read_varint(&mut r).unwrap(), u64::MAX);
    }

    #[test]
    fn pb_decode_negative_int_roundtrips() {
        let mut out = BudgetBuf::new();
        pb_encode_field(&mut out, 1, &Value::Int(-1), 0).unwrap();
        let bytes = out.finish().unwrap();
        let mut r = Reader::new(&bytes);
        let mut decoded = Vec::new();
        pb_decode_into(&mut r, &mut decoded, 0).unwrap();
        assert_eq!(decoded.len(), 1);
        match &decoded[0].1 {
            Value::Int(i) => assert_eq!(*i, -1),
            other => panic!("expected int, got {:?}", other),
        }
    }
}
