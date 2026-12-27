//! Clean-room Apple Binary Plist (`bplist00`) encoder & decoder for AirPlay `/info` & RTSP Setup.

use bytes::{BufMut, Bytes, BytesMut};
use thiserror::Error;

#[derive(Clone, Debug, PartialEq)]
pub enum PlistValue {
    Null,
    Bool(bool),
    Uint(u64),
    Int(i64),
    Real(f64),
    Data(Vec<u8>),
    String(String),
    Array(Vec<PlistValue>),
    Dict(Vec<(String, PlistValue)>),
}

#[derive(Debug, Error)]
pub enum BplistError {
    #[error("not a valid bplist00 payload")]
    InvalidHeader,
    #[error("corrupted bplist offset or object table")]
    Corrupted,
    #[error("bplist nesting depth exceeded")]
    DepthExceeded,
}

pub fn encode_bplist(root: &PlistValue) -> Bytes {
    let mut objects = Vec::<Vec<u8>>::new();
    let root_idx = flatten_value(root, &mut objects);

    let num_objects = objects.len();
    let ref_size: u8 = if num_objects <= 0xFF {
        1
    } else if num_objects <= 0xFFFF {
        2
    } else {
        4
    };

    // Re-serialize collections now that `ref_size` is known.
    let mut encoded_objs = Vec::<Vec<u8>>::new();
    encode_tree(root, ref_size, &mut encoded_objs);
    let root_ref = encoded_objs.len() - 1;

    let mut out = BytesMut::new();
    out.put_slice(b"bplist00");
    let mut offsets = Vec::with_capacity(encoded_objs.len());
    for obj in &encoded_objs {
        offsets.push(out.len());
        out.put_slice(obj);
    }

    let offset_table_pos = out.len();
    let max_off = offset_table_pos;
    let offset_size: u8 = if max_off <= 0xFF {
        1
    } else if max_off <= 0xFFFF {
        2
    } else {
        4
    };

    for off in offsets {
        put_sized_uint(&mut out, off as u64, offset_size);
    }

    // 32-byte trailer: 6 unused bytes, offset_size(1), ref_size(1), num_objects(8), top_object(8), offset_table_start(8)
    let _ = root_idx;
    out.put_bytes(0, 6);
    out.put_u8(offset_size);
    out.put_u8(ref_size);
    out.put_u64(encoded_objs.len() as u64);
    out.put_u64(root_ref as u64);
    out.put_u64(offset_table_pos as u64);
    out.freeze()
}

fn flatten_value(v: &PlistValue, out: &mut Vec<Vec<u8>>) -> usize {
    match v {
        PlistValue::Array(items) => {
            for item in items {
                flatten_value(item, out);
            }
        }
        PlistValue::Dict(entries) => {
            for (_, val) in entries {
                flatten_value(val, out);
            }
            for _ in 0..entries.len() {
                out.push(Vec::new());
            }
        }
        _ => {}
    }
    out.push(Vec::new());
    out.len() - 1
}

fn encode_tree(v: &PlistValue, ref_size: u8, out: &mut Vec<Vec<u8>>) -> usize {
    let mut buf = BytesMut::new();
    match v {
        PlistValue::Null => buf.put_u8(0x00),
        PlistValue::Bool(false) => buf.put_u8(0x08),
        PlistValue::Bool(true) => buf.put_u8(0x09),
        PlistValue::Uint(n) => encode_uint_obj(&mut buf, *n),
        PlistValue::Int(n) => {
            buf.put_u8(0x13); // 8-byte signed big-endian integer
            buf.put_i64(*n);
        }
        PlistValue::Real(r) => {
            buf.put_u8(0x23); // 8-byte IEEE 754 float64
            buf.put_f64(*r);
        }
        PlistValue::Data(d) => {
            put_marker_with_len(&mut buf, 0x40, d.len());
            buf.put_slice(d);
        }
        PlistValue::String(s) => {
            if s.is_ascii() {
                put_marker_with_len(&mut buf, 0x50, s.len());
                buf.put_slice(s.as_bytes());
            } else {
                let utf16: Vec<u16> = s.encode_utf16().collect();
                put_marker_with_len(&mut buf, 0x60, utf16.len());
                for ch in utf16 {
                    buf.put_u16(ch);
                }
            }
        }
        PlistValue::Array(items) => {
            let mut refs = Vec::with_capacity(items.len());
            for item in items {
                refs.push(encode_tree(item, ref_size, out));
            }
            put_marker_with_len(&mut buf, 0xA0, refs.len());
            for r in refs {
                put_sized_uint(&mut buf, r as u64, ref_size);
            }
        }
        PlistValue::Dict(entries) => {
            let mut key_refs = Vec::with_capacity(entries.len());
            let mut val_refs = Vec::with_capacity(entries.len());
            for (k, val) in entries {
                key_refs.push(encode_tree(&PlistValue::String(k.clone()), ref_size, out));
                val_refs.push(encode_tree(val, ref_size, out));
            }
            put_marker_with_len(&mut buf, 0xD0, entries.len());
            for kr in key_refs {
                put_sized_uint(&mut buf, kr as u64, ref_size);
            }
            for vr in val_refs {
                put_sized_uint(&mut buf, vr as u64, ref_size);
            }
        }
    }
    out.push(buf.to_vec());
    out.len() - 1
}

fn encode_uint_obj(buf: &mut BytesMut, n: u64) {
    if n <= 0xFF {
        buf.put_u8(0x10);
        buf.put_u8(n as u8);
    } else if n <= 0xFFFF {
        buf.put_u8(0x11);
        buf.put_u16(n as u16);
    } else if n <= 0xFFFF_FFFF {
        buf.put_u8(0x12);
        buf.put_u32(n as u32);
    } else {
        buf.put_u8(0x13); // 8-byte integer; Note: Apple bplist 0x14 (16-byte) is used for >i64::MAX, 0x13 fits 64-bit masks
        buf.put_u64(n);
    }
}

fn put_marker_with_len(buf: &mut BytesMut, high_nibble: u8, len: usize) {
    if len < 0x0F {
        buf.put_u8(high_nibble | (len as u8));
    } else {
        buf.put_u8(high_nibble | 0x0F);
        encode_uint_obj(buf, len as u64);
    }
}

fn put_sized_uint(buf: &mut BytesMut, val: u64, width: u8) {
    match width {
        1 => buf.put_u8(val as u8),
        2 => buf.put_u16(val as u16),
        4 => buf.put_u32(val as u32),
        _ => buf.put_u64(val),
    }
}

pub fn decode_bplist(data: &[u8]) -> Result<PlistValue, BplistError> {
    if data.len() < 40 || &data[0..8] != b"bplist00" {
        return Err(BplistError::InvalidHeader);
    }
    let tr = &data[data.len() - 32..];
    let offset_size = tr[6] as usize;
    let ref_size = tr[7] as usize;
    if !matches!(offset_size, 1 | 2 | 4 | 8) || !matches!(ref_size, 1 | 2 | 4 | 8) {
        return Err(BplistError::Corrupted);
    }
    let num_objects = u64::from_be_bytes(tr[8..16].try_into().unwrap()) as usize;
    let top_object = u64::from_be_bytes(tr[16..24].try_into().unwrap()) as usize;
    let offset_table_pos = u64::from_be_bytes(tr[24..32].try_into().unwrap()) as usize;

    if num_objects == 0
        || top_object >= num_objects
        || offset_table_pos >= data.len() - 32
        || offset_table_pos + num_objects.saturating_mul(offset_size) > data.len() - 32
    {
        return Err(BplistError::Corrupted);
    }

    let mut offsets = Vec::with_capacity(num_objects);
    for i in 0..num_objects {
        let start = offset_table_pos + i * offset_size;
        let off = read_sized_uint(&data[start..start + offset_size]);
        if off >= offset_table_pos {
            return Err(BplistError::Corrupted);
        }
        offsets.push(off);
    }

    decode_object(data, &offsets, ref_size, top_object, 0)
}

fn read_sized_uint(slice: &[u8]) -> usize {
    let mut v = 0usize;
    for &b in slice {
        v = (v << 8) | usize::from(b);
    }
    v
}

fn read_len(data: &[u8], pos: usize, low_nibble: u8) -> Result<(usize, usize), BplistError> {
    if low_nibble < 0x0F {
        return Ok((usize::from(low_nibble), pos));
    }
    if pos >= data.len() {
        return Err(BplistError::Corrupted);
    }
    let int_marker = data[pos];
    if (int_marker & 0xF0) != 0x10 {
        return Err(BplistError::Corrupted);
    }
    let byte_count = 1usize << (int_marker & 0x0F);
    if byte_count > 8 || pos + 1 + byte_count > data.len() {
        return Err(BplistError::Corrupted);
    }
    Ok((read_sized_uint(&data[pos + 1..pos + 1 + byte_count]), pos + 1 + byte_count))
}

fn decode_object(
    data: &[u8],
    offsets: &[usize],
    ref_size: usize,
    idx: usize,
    depth: usize,
) -> Result<PlistValue, BplistError> {
    if depth > 32 {
        return Err(BplistError::DepthExceeded);
    }
    let &pos = offsets.get(idx).ok_or(BplistError::Corrupted)?;
    let marker = *data.get(pos).ok_or(BplistError::Corrupted)?;
    let high = marker & 0xF0;
    let low = marker & 0x0F;

    match high {
        0x00 => match low {
            0x00 => Ok(PlistValue::Null),
            0x08 => Ok(PlistValue::Bool(false)),
            0x09 => Ok(PlistValue::Bool(true)),
            _ => Err(BplistError::Corrupted),
        },
        0x10 => {
            let nbytes = 1usize << low;
            if nbytes > 8 || pos + 1 + nbytes > data.len() {
                return Err(BplistError::Corrupted);
            }
            let raw = &data[pos + 1..pos + 1 + nbytes];
            let mut val = 0u64;
            for &b in raw {
                val = (val << 8) | u64::from(b);
            }
            Ok(PlistValue::Uint(val))
        }
        0x20 => {
            if low != 3 || pos + 9 > data.len() {
                return Err(BplistError::Corrupted);
            }
            let bits = u64::from_be_bytes(data[pos + 1..pos + 9].try_into().unwrap());
            Ok(PlistValue::Real(f64::from_bits(bits)))
        }
        0x40 => {
            let (len, start) = read_len(data, pos + 1, low)?;
            if start + len > data.len() {
                return Err(BplistError::Corrupted);
            }
            Ok(PlistValue::Data(data[start..start + len].to_vec()))
        }
        0x50 => {
            let (len, start) = read_len(data, pos + 1, low)?;
            if start + len > data.len() {
                return Err(BplistError::Corrupted);
            }
            let s = std::str::from_utf8(&data[start..start + len]).map_err(|_| BplistError::Corrupted)?;
            Ok(PlistValue::String(s.to_owned()))
        }
        0x60 => {
            let (chars, start) = read_len(data, pos + 1, low)?;
            let byte_len = chars.checked_mul(2).ok_or(BplistError::Corrupted)?;
            if start + byte_len > data.len() {
                return Err(BplistError::Corrupted);
            }
            let mut u16s = Vec::with_capacity(chars);
            for c in data[start..start + byte_len].chunks_exact(2) {
                u16s.push(u16::from_be_bytes([c[0], c[1]]));
            }
            let s = String::from_utf16(&u16s).map_err(|_| BplistError::Corrupted)?;
            Ok(PlistValue::String(s))
        }
        0xA0 => {
            let (count, start) = read_len(data, pos + 1, low)?;
            let table_bytes = count.checked_mul(ref_size).ok_or(BplistError::Corrupted)?;
            if start + table_bytes > data.len() {
                return Err(BplistError::Corrupted);
            }
            let mut arr = Vec::with_capacity(count);
            for i in 0..count {
                let rpos = start + i * ref_size;
                let obj_idx = read_sized_uint(&data[rpos..rpos + ref_size]);
                arr.push(decode_object(data, offsets, ref_size, obj_idx, depth + 1)?);
            }
            Ok(PlistValue::Array(arr))
        }
        0xD0 => {
            let (count, start) = read_len(data, pos + 1, low)?;
            let half = count.checked_mul(ref_size).ok_or(BplistError::Corrupted)?;
            let total = half.checked_mul(2).ok_or(BplistError::Corrupted)?;
            if start + total > data.len() {
                return Err(BplistError::Corrupted);
            }
            let mut entries = Vec::with_capacity(count);
            for i in 0..count {
                let kpos = start + i * ref_size;
                let vpos = start + half + i * ref_size;
                let k_val = decode_object(
                    data,
                    offsets,
                    ref_size,
                    read_sized_uint(&data[kpos..kpos + ref_size]),
                    depth + 1,
                )?;
                let PlistValue::String(key) = k_val else {
                    return Err(BplistError::Corrupted);
                };
                let val = decode_object(
                    data,
                    offsets,
                    ref_size,
                    read_sized_uint(&data[vpos..vpos + ref_size]),
                    depth + 1,
                )?;
                entries.push((key, val));
            }
            Ok(PlistValue::Dict(entries))
        }
        _ => Err(BplistError::Corrupted),
    }
}
