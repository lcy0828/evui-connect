//! AAP binary frame multiplexing: fragmentation (16 KiB chunks) and per-channel reassembly.

use std::collections::HashMap;
use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const FRAME_FIRST: u8 = 1 << 0;
pub const FRAME_LAST: u8 = 1 << 1;
pub const FRAME_BULK: u8 = FRAME_FIRST | FRAME_LAST;
pub const FLAG_CONTROL: u8 = 1 << 2;
pub const FLAG_ENCRYPTED: u8 = 1 << 3;

pub const MAX_FRAME_PAYLOAD: usize = 16 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AapMessage {
    pub channel: u8,
    pub encrypted: bool,
    pub control: bool,
    pub payload: Vec<u8>,
}

/// Reassembles fragmented AAP frames per channel.
#[derive(Default)]
pub struct FrameAssembler {
    in_flight: HashMap<u8, (bool, bool, Vec<u8>)>,
}

impl FrameAssembler {
    pub async fn read_message<R, F>(&mut self, reader: &mut R, mut decrypt: F) -> io::Result<AapMessage>
    where
        R: AsyncRead + Unpin,
        F: FnMut(&[u8]) -> io::Result<Vec<u8>>,
    {
        loop {
            let mut hdr = [0u8; 4];
            reader.read_exact(&mut hdr).await?;
            let channel = hdr[0];
            let flags = hdr[1];
            let frame_type = flags & FRAME_BULK;
            let encrypted = (flags & FLAG_ENCRYPTED) != 0;
            let control = (flags & FLAG_CONTROL) != 0;
            let frame_len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;

            let mut total_hint = frame_len;
            if frame_type == FRAME_FIRST {
                let mut tot = [0u8; 4];
                reader.read_exact(&mut tot).await?;
                total_hint = u32::from_be_bytes(tot) as usize;
                if total_hint > MAX_MESSAGE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("AAP message total size {total_hint} exceeds safety limit"),
                    ));
                }
            }

            let mut raw = vec![0u8; frame_len];
            if frame_len > 0 {
                reader.read_exact(&mut raw).await?;
            }
            let chunk = if encrypted { decrypt(&raw)? } else { raw };

            if frame_type == FRAME_BULK {
                self.in_flight.remove(&channel);
                return Ok(AapMessage {
                    channel,
                    encrypted,
                    control,
                    payload: chunk,
                });
            }

            if frame_type == FRAME_FIRST {
                let mut buf = Vec::with_capacity(total_hint.min(MAX_MESSAGE_BYTES));
                buf.extend_from_slice(&chunk);
                self.in_flight.insert(channel, (encrypted, control, buf));
                continue;
            }

            let Some((enc, ctrl, mut acc)) = self.in_flight.remove(&channel) else {
                // Unexpected continuation without FIRST; ignore stale fragment cleanly.
                continue;
            };
            if acc.len().saturating_add(chunk.len()) > MAX_MESSAGE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "AAP reassembled message exceeds safety limit",
                ));
            }
            acc.extend_from_slice(&chunk);
            if (frame_type & FRAME_LAST) != 0 {
                return Ok(AapMessage {
                    channel,
                    encrypted: enc,
                    control: ctrl,
                    payload: acc,
                });
            }
            self.in_flight.insert(channel, (enc, ctrl, acc));
        }
    }
}

/// Fragments and writes one AAP message, encrypting each chunk when `msg.encrypted` is true.
pub async fn write_message<W, F>(writer: &mut W, msg: &AapMessage, mut encrypt: F) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    F: FnMut(&[u8]) -> io::Result<Vec<u8>>,
{
    let base_flags = (if msg.encrypted { FLAG_ENCRYPTED } else { 0 })
        | (if msg.control { FLAG_CONTROL } else { 0 });

    if msg.payload.len() <= MAX_FRAME_PAYLOAD {
        let body = if msg.encrypted {
            encrypt(&msg.payload)?
        } else {
            msg.payload.clone()
        };
        if body.len() > u16::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "encrypted frame exceeds u16"));
        }
        let mut out = Vec::with_capacity(4 + body.len());
        out.push(msg.channel);
        out.push(base_flags | FRAME_BULK);
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(&body);
        writer.write_all(&out).await?;
        writer.flush().await?;
        return Ok(());
    }

    let total_plain = msg.payload.len() as u32;
    let chunks: Vec<&[u8]> = msg.payload.chunks(MAX_FRAME_PAYLOAD).collect();
    let last_idx = chunks.len().saturating_sub(1);
    for (idx, plain_chunk) in chunks.into_iter().enumerate() {
        let frame_type = if idx == 0 {
            FRAME_FIRST
        } else if idx == last_idx {
            FRAME_LAST
        } else {
            0
        };
        let body = if msg.encrypted {
            encrypt(plain_chunk)?
        } else {
            plain_chunk.to_vec()
        };
        if body.len() > u16::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "encrypted chunk exceeds u16"));
        }
        let mut out = Vec::with_capacity(8 + body.len());
        out.push(msg.channel);
        out.push(base_flags | frame_type);
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        if frame_type == FRAME_FIRST {
            out.extend_from_slice(&total_plain.to_be_bytes());
        }
        out.extend_from_slice(&body);
        writer.write_all(&out).await?;
    }
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fragments_and_reassembles_large_payload() {
        let (mut tx, mut rx) = tokio::io::duplex(64 * 1024);
        let payload: Vec<u8> = (0..(MAX_FRAME_PAYLOAD * 2 + 123)).map(|i| (i % 251) as u8).collect();
        let sent = AapMessage {
            channel: 3,
            encrypted: true,
            control: false,
            payload: payload.clone(),
        };
        let writer = tokio::spawn(async move {
            write_message(&mut tx, &sent, |b| Ok(b.iter().map(|x| x ^ 0x5A).collect())).await.unwrap();
        });
        let mut asm = FrameAssembler::default();
        let got = asm
            .read_message(&mut rx, |b| Ok(b.iter().map(|x| x ^ 0x5A).collect()))
            .await
            .unwrap();
        writer.await.unwrap();
        assert_eq!(got.channel, 3);
        assert!(got.encrypted);
        assert!(!got.control);
        assert_eq!(got.payload, payload);
    }
}
