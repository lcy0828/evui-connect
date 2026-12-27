//! TLV8 encoder & decoder with automatic >255-byte fragmentation/reassembly.

use bytes::{BufMut, Bytes, BytesMut};

pub fn encode_tlv8(items: &[(u8, &[u8])]) -> Bytes {
    let mut out = BytesMut::new();
    for &(tag, data) in items {
        if data.is_empty() {
            out.put_u8(tag);
            out.put_u8(0);
            continue;
        }
        for chunk in data.chunks(255) {
            out.put_u8(tag);
            out.put_u8(chunk.len() as u8);
            out.put_slice(chunk);
        }
    }
    out.freeze()
}

pub fn decode_tlv8(mut raw: &[u8]) -> Result<Vec<(u8, Vec<u8>)>, &'static str> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    while !raw.is_empty() {
        if raw.len() < 2 {
            return Err("truncated TLV8 header");
        }
        let tag = raw[0];
        let len = usize::from(raw[1]);
        raw = &raw[2..];
        if raw.len() < len {
            return Err("truncated TLV8 value");
        }
        let slice = &raw[..len];
        raw = &raw[len..];
        if let Some((last_tag, last_buf)) = out.last_mut()
            && *last_tag == tag
        {
            last_buf.extend_from_slice(slice);
        } else {
            out.push((tag, slice.to_vec()));
        }
    }
    Ok(out)
}
