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
    } else if n <= i64::MAX as u64 {
        buf.put_u8(0x13); // 8-byte integer
        buf.put_u64(n);
    } else {
        // Apple bplist00 requires 16-byte integer (0x14) for unsigned 64-bit values > i64::MAX.
        buf.put_u8(0x14);
        buf.put_u64(0);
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

const MAX_BPLIST_OBJECTS: usize = 65_536;
const MAX_BPLIST_NODES: usize = 65_536;
const MAX_BPLIST_DECODED_BYTES: usize = 4 * 1024 * 1024;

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
    let num_objects = usize::try_from(u64::from_be_bytes(tr[8..16].try_into().unwrap()))
        .map_err(|_| BplistError::Corrupted)?;
    let top_object = usize::try_from(u64::from_be_bytes(tr[16..24].try_into().unwrap()))
        .map_err(|_| BplistError::Corrupted)?;
    let offset_table_pos = usize::try_from(u64::from_be_bytes(tr[24..32].try_into().unwrap()))
        .map_err(|_| BplistError::Corrupted)?;

    let body_end = data.len() - 32;
    let table_bytes = num_objects
        .checked_mul(offset_size)
        .ok_or(BplistError::Corrupted)?;
    let table_end = offset_table_pos
        .checked_add(table_bytes)
        .ok_or(BplistError::Corrupted)?;

    if num_objects == 0
        || num_objects > MAX_BPLIST_OBJECTS
        || top_object >= num_objects
        || offset_table_pos < 8
        || offset_table_pos >= body_end
        || table_end > body_end
    {
        return Err(BplistError::Corrupted);
    }

    let mut offsets = Vec::with_capacity(num_objects);
    for i in 0..num_objects {
        let start = offset_table_pos + i * offset_size;
        let off = read_sized_uint(&data[start..start + offset_size])?;
        if off < 8 || off >= offset_table_pos {
            return Err(BplistError::Corrupted);
        }
        offsets.push(off);
    }

    let mut remaining_nodes = MAX_BPLIST_NODES;
    let mut remaining_bytes = MAX_BPLIST_DECODED_BYTES;
    decode_object(
        &data[..offset_table_pos],
        &offsets,
        ref_size,
        top_object,
        0,
        &mut remaining_nodes,
        &mut remaining_bytes,
    )
}

fn read_sized_uint(slice: &[u8]) -> Result<usize, BplistError> {
    let mut v = 0u64;
    for &b in slice {
        v = (v << 8) | u64::from(b);
    }
    usize::try_from(v).map_err(|_| BplistError::Corrupted)
}

fn read_len(data: &[u8], pos: usize, low_nibble: u8) -> Result<(usize, usize), BplistError> {
    if low_nibble < 0x0F {
        return Ok((usize::from(low_nibble), pos));
    }
    let int_marker = *data.get(pos).ok_or(BplistError::Corrupted)?;
    if (int_marker & 0xF0) != 0x10 {
        return Err(BplistError::Corrupted);
    }
    let exp = int_marker & 0x0F;
    if exp > 3 {
        return Err(BplistError::Corrupted);
    }
    let byte_count = 1usize << exp;
    let start = pos.checked_add(1).ok_or(BplistError::Corrupted)?;
    let end = start.checked_add(byte_count).ok_or(BplistError::Corrupted)?;
    if end > data.len() {
        return Err(BplistError::Corrupted);
    }
    Ok((read_sized_uint(&data[start..end])?, end))
}

fn decode_object(
    data: &[u8],
    offsets: &[usize],
    ref_size: usize,
    idx: usize,
    depth: usize,
    remaining_nodes: &mut usize,
    remaining_bytes: &mut usize,
) -> Result<PlistValue, BplistError> {
    if depth > 32 {
        return Err(BplistError::DepthExceeded);
    }
    if *remaining_nodes == 0 {
        return Err(BplistError::Corrupted);
    }
    *remaining_nodes -= 1;

    let charge_bytes = |rem: &mut usize, n: usize| -> Result<(), BplistError> {
        *rem = rem.checked_sub(n).ok_or(BplistError::Corrupted)?;
        Ok(())
    };

    let &pos = offsets.get(idx).ok_or(BplistError::Corrupted)?;
    let marker = *data.get(pos).ok_or(BplistError::Corrupted)?;
    let high = marker & 0xF0;
    let low = marker & 0x0F;
    let payload_start = pos.checked_add(1).ok_or(BplistError::Corrupted)?;

    match high {
        0x00 => match low {
            0x00 => Ok(PlistValue::Null),
            0x08 => Ok(PlistValue::Bool(false)),
            0x09 => Ok(PlistValue::Bool(true)),
            _ => Err(BplistError::Corrupted),
        },
        0x10 => {
            if low > 4 {
                return Err(BplistError::Corrupted);
            }
            let nbytes = 1usize << low;
            let end = payload_start.checked_add(nbytes).ok_or(BplistError::Corrupted)?;
            if end > data.len() {
                return Err(BplistError::Corrupted);
            }
            let raw = &data[payload_start..end];
            match nbytes {
                1 | 2 | 4 => {
                    let mut val = 0u64;
                    for &b in raw {
                        val = (val << 8) | u64::from(b);
                    }
                    Ok(PlistValue::Uint(val))
                }
                8 => {
                    // Apple bplist00 8-byte integer (`0x13`) is two's-complement signed i64 (e.g. `-1` for speechMode).
                    let signed = i64::from_be_bytes(raw.try_into().unwrap());
                    if signed < 0 {
                        Ok(PlistValue::Int(signed))
                    } else {
                        Ok(PlistValue::Uint(signed as u64))
                    }
                }
                16 => {
                    // Apple bplist00 16-byte integer (`0x14`) encodes u64 > i64::MAX (upper 8B == 0) or signed i128.
                    let hi = u64::from_be_bytes(raw[0..8].try_into().unwrap());
                    let lo = u64::from_be_bytes(raw[8..16].try_into().unwrap());
                    if hi == 0 {
                        Ok(PlistValue::Uint(lo))
                    } else if hi == u64::MAX && (lo as i64) < 0 {
                        Ok(PlistValue::Int(lo as i64))
                    } else {
                        Err(BplistError::Corrupted)
                    }
                }
                _ => Err(BplistError::Corrupted),
            }
        }
        0x20 => match low {
            2 => {
                let end = payload_start.checked_add(4).ok_or(BplistError::Corrupted)?;
                if end > data.len() {
                    return Err(BplistError::Corrupted);
                }
                let bits = u32::from_be_bytes(data[payload_start..end].try_into().unwrap());
                Ok(PlistValue::Real(f64::from(f32::from_bits(bits))))
            }
            3 => {
                let end = payload_start.checked_add(8).ok_or(BplistError::Corrupted)?;
                if end > data.len() {
                    return Err(BplistError::Corrupted);
                }
                let bits = u64::from_be_bytes(data[payload_start..end].try_into().unwrap());
                Ok(PlistValue::Real(f64::from_bits(bits)))
            }
            _ => Err(BplistError::Corrupted),
        },
        0x30 => {
            if low != 3 {
                return Err(BplistError::Corrupted);
            }
            let end = payload_start.checked_add(8).ok_or(BplistError::Corrupted)?;
            if end > data.len() {
                return Err(BplistError::Corrupted);
            }
            let bits = u64::from_be_bytes(data[payload_start..end].try_into().unwrap());
            Ok(PlistValue::Real(f64::from_bits(bits)))
        }
        0x40 => {
            let (len, start) = read_len(data, payload_start, low)?;
            let end = start.checked_add(len).ok_or(BplistError::Corrupted)?;
            if end > data.len() {
                return Err(BplistError::Corrupted);
            }
            charge_bytes(remaining_bytes, len)?;
            Ok(PlistValue::Data(data[start..end].to_vec()))
        }
        0x50 => {
            let (len, start) = read_len(data, payload_start, low)?;
            let end = start.checked_add(len).ok_or(BplistError::Corrupted)?;
            if end > data.len() {
                return Err(BplistError::Corrupted);
            }
            charge_bytes(remaining_bytes, len)?;
            let s = std::str::from_utf8(&data[start..end]).map_err(|_| BplistError::Corrupted)?;
            Ok(PlistValue::String(s.to_owned()))
        }
        0x60 => {
            let (chars, start) = read_len(data, payload_start, low)?;
            let byte_len = chars.checked_mul(2).ok_or(BplistError::Corrupted)?;
            let end = start.checked_add(byte_len).ok_or(BplistError::Corrupted)?;
            if end > data.len() {
                return Err(BplistError::Corrupted);
            }
            charge_bytes(remaining_bytes, byte_len)?;
            let mut u16s = Vec::with_capacity(chars);
            for c in data[start..end].chunks_exact(2) {
                u16s.push(u16::from_be_bytes([c[0], c[1]]));
            }
            let s = String::from_utf16(&u16s).map_err(|_| BplistError::Corrupted)?;
            Ok(PlistValue::String(s))
        }
        0x80 => {
            let nbytes = usize::from(low) + 1;
            if nbytes > 8 {
                return Err(BplistError::Corrupted);
            }
            let end = payload_start.checked_add(nbytes).ok_or(BplistError::Corrupted)?;
            if end > data.len() {
                return Err(BplistError::Corrupted);
            }
            let mut val = 0u64;
            for &b in &data[payload_start..end] {
                val = (val << 8) | u64::from(b);
            }
            Ok(PlistValue::Uint(val))
        }
        0xA0 => {
            let (count, start) = read_len(data, payload_start, low)?;
            let table_bytes = count.checked_mul(ref_size).ok_or(BplistError::Corrupted)?;
            let end = start.checked_add(table_bytes).ok_or(BplistError::Corrupted)?;
            if end > data.len() || count > *remaining_nodes {
                return Err(BplistError::Corrupted);
            }
            charge_bytes(remaining_bytes, count.saturating_mul(16))?;
            let mut arr = Vec::with_capacity(count);
            for i in 0..count {
                let rpos = start + i * ref_size;
                let obj_idx = read_sized_uint(&data[rpos..rpos + ref_size])?;
                arr.push(decode_object(
                    data,
                    offsets,
                    ref_size,
                    obj_idx,
                    depth + 1,
                    remaining_nodes,
                    remaining_bytes,
                )?);
            }
            Ok(PlistValue::Array(arr))
        }
        0xD0 => {
            let (count, start) = read_len(data, payload_start, low)?;
            let half = count.checked_mul(ref_size).ok_or(BplistError::Corrupted)?;
            let total = half.checked_mul(2).ok_or(BplistError::Corrupted)?;
            let end = start.checked_add(total).ok_or(BplistError::Corrupted)?;
            if end > data.len() || count.saturating_mul(2) > *remaining_nodes {
                return Err(BplistError::Corrupted);
            }
            charge_bytes(remaining_bytes, count.saturating_mul(32))?;
            let mut entries = Vec::with_capacity(count);
            for i in 0..count {
                let kpos = start + i * ref_size;
                let vpos = start + half + i * ref_size;
                let k_idx = read_sized_uint(&data[kpos..kpos + ref_size])?;
                let v_idx = read_sized_uint(&data[vpos..vpos + ref_size])?;
                let k_val = decode_object(
                    data,
                    offsets,
                    ref_size,
                    k_idx,
                    depth + 1,
                    remaining_nodes,
                    remaining_bytes,
                )?;
                let PlistValue::String(key) = k_val else {
                    return Err(BplistError::Corrupted);
                };
                let val = decode_object(
                    data,
                    offsets,
                    ref_size,
                    v_idx,
                    depth + 1,
                    remaining_nodes,
                    remaining_bytes,
                )?;
                entries.push((key, val));
            }
            Ok(PlistValue::Dict(entries))
        }
        _ => Err(BplistError::Corrupted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_obj_bplist(obj: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"bplist00");
        out.extend_from_slice(obj);
        let off_pos = out.len() as u64;
        out.push(8); // offset of object 0
        out.extend_from_slice(&[0u8; 6]);
        out.push(1); // offset_size
        out.push(1); // ref_size
        out.extend_from_slice(&1u64.to_be_bytes()); // num_objects
        out.extend_from_slice(&0u64.to_be_bytes()); // top_object
        out.extend_from_slice(&off_pos.to_be_bytes()); // offset_table_pos
        out
    }

    #[test]
    fn decodes_apple_16byte_u64_negative_i64_and_f32() {
        // 16-byte u64 with bit 63 set (typical random CarPlay streamConnectionID / seed)
        let scid = 0xD123_4567_89AB_CDEFu64;
        let encoded = encode_bplist(&PlistValue::Uint(scid));
        assert_eq!(decode_bplist(&encoded).unwrap(), PlistValue::Uint(scid));

        // Signed -1 (speechMode = -1 when Siri ends)
        let neg = encode_bplist(&PlistValue::Int(-1));
        assert_eq!(decode_bplist(&neg).unwrap(), PlistValue::Int(-1));

        // IEEE-754 float32 (marker 0x22)
        let mut f32_obj = vec![0x22u8];
        f32_obj.extend_from_slice(&0.25f32.to_be_bytes());
        assert_eq!(decode_bplist(&single_obj_bplist(&f32_obj)).unwrap(), PlistValue::Real(0.25));
    }

    #[test]
    fn rejects_malformed_overflow_and_aliasing_bomb() {
        // Oversized length in string marker must error without panicking
        let mut bad = vec![0x5Fu8, 0x13];
        bad.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(decode_bplist(&single_obj_bplist(&bad)).is_err());

        // Exponential DAG bomb: each array references the next array twice (2^25 > MAX_BPLIST_NODES)
        let depth = 25usize;
        let mut out = Vec::new();
        out.extend_from_slice(b"bplist00");
        let mut offsets = Vec::new();
        for i in 0..depth {
            offsets.push(out.len() as u16);
            out.extend_from_slice(&[0xA2, (i + 1) as u8, (i + 1) as u8]);
        }
        offsets.push(out.len() as u16);
        out.push(0x00); // leaf Null
        let off_pos = out.len() as u64;
        for o in &offsets {
            out.extend_from_slice(&o.to_be_bytes());
        }
        out.extend_from_slice(&[0u8; 6]);
        out.push(2); // offset_size
        out.push(1); // ref_size
        out.extend_from_slice(&(offsets.len() as u64).to_be_bytes());
        out.extend_from_slice(&0u64.to_be_bytes());
        out.extend_from_slice(&off_pos.to_be_bytes());
        assert!(decode_bplist(&out).is_err());

        // Byte-amplification aliasing bomb: 1 x 32 KiB Data referenced 200 times (~6.4 MiB > 4 MiB budget)
        let mut amp = Vec::new();
        amp.extend_from_slice(b"bplist00");
        let arr_off = amp.len() as u32;
        amp.extend_from_slice(&[0xAF, 0x10, 200]); // Array of 200 elements
        amp.extend(std::iter::repeat_n(1u8, 200)); // all point to object 1
        let data_off = amp.len() as u32;
        amp.push(0x4F);
        amp.push(0x11);
        amp.extend_from_slice(&32768u16.to_be_bytes());
        amp.extend(std::iter::repeat_n(0xAAu8, 32768));
        let off_pos = amp.len() as u64;
        amp.extend_from_slice(&arr_off.to_be_bytes());
        amp.extend_from_slice(&data_off.to_be_bytes());
        amp.extend_from_slice(&[0u8; 6]);
        amp.push(4); // offset_size
        amp.push(1); // ref_size
        amp.extend_from_slice(&2u64.to_be_bytes());
        amp.extend_from_slice(&0u64.to_be_bytes());
        amp.extend_from_slice(&off_pos.to_be_bytes());
        assert!(decode_bplist(&amp).is_err());
    }
}
