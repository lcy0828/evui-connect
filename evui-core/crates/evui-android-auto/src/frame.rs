//! AAP binary frame multiplexing: fragmentation (16 KiB chunks) and per-channel reassembly.

use std::collections::HashMap;
use std::io;

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const FRAME_FIRST: u8 = 1 << 0;
pub const FRAME_LAST: u8 = 1 << 1;
pub const FRAME_BULK: u8 = FRAME_FIRST | FRAME_LAST;
pub const FLAG_CONTROL: u8 = 1 << 2;
pub const FLAG_ENCRYPTED: u8 = 1 << 3;

pub const MAX_FRAME_PAYLOAD: usize = 16 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_IN_FLIGHT_STREAMS: usize = 16;
const MAX_TOTAL_IN_FLIGHT_BYTES: usize = 2 * MAX_MESSAGE_BYTES;
const MAX_INITIAL_FRAME_RESERVE: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AapMessage {
    pub channel: u8,
    pub encrypted: bool,
    pub control: bool,
    pub payload: Vec<u8>,
}

/// Reassembles fragmented AAP frames per `(channel, control)` stream with a persistent read buffer so
/// `read_message` is 100% cancel-safe inside `tokio::select!`.
#[derive(Default)]
pub struct FrameAssembler {
    rx_buf: BytesMut,
    in_flight: HashMap<(u8, bool), (bool, Vec<u8>)>,
}

impl FrameAssembler {
    /// Attempts to decode and reassemble one complete AAP message from bytes already buffered.
    fn try_pop_message<F>(&mut self, decrypt: &mut F) -> io::Result<Option<AapMessage>>
    where
        F: FnMut(&[u8]) -> io::Result<Vec<u8>>,
    {
        loop {
            if self.rx_buf.len() < 4 {
                return Ok(None);
            }
            let channel = self.rx_buf[0];
            let flags = self.rx_buf[1];
            let frame_type = flags & FRAME_BULK;
            let encrypted = (flags & FLAG_ENCRYPTED) != 0;
            let control = (flags & FLAG_CONTROL) != 0;
            let frame_len = u16::from_be_bytes([self.rx_buf[2], self.rx_buf[3]]) as usize;

            let (hdr_len, total_hint) = if frame_type == FRAME_FIRST {
                if self.rx_buf.len() < 8 {
                    return Ok(None);
                }
                let tot = u32::from_be_bytes([
                    self.rx_buf[4],
                    self.rx_buf[5],
                    self.rx_buf[6],
                    self.rx_buf[7],
                ]) as usize;
                if tot > MAX_MESSAGE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("AAP message total size {tot} exceeds safety limit"),
                    ));
                }
                (8usize, tot)
            } else {
                (4usize, frame_len)
            };

            let Some(frame_total_bytes) = hdr_len.checked_add(frame_len) else {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "AAP frame length overflow"));
            };
            if self.rx_buf.len() < frame_total_bytes {
                return Ok(None);
            }

            self.rx_buf.advance(hdr_len);
            let raw = self.rx_buf.split_to(frame_len);
            let chunk = if encrypted {
                decrypt(&raw)?
            } else {
                raw.to_vec()
            };

            let stream_key = (channel, control);
            if frame_type == FRAME_BULK {
                self.in_flight.remove(&stream_key);
                return Ok(Some(AapMessage {
                    channel,
                    encrypted,
                    control,
                    payload: chunk,
                }));
            }

            let total_in_flight_bytes = |map: &HashMap<(u8, bool), (bool, Vec<u8>)>| -> usize {
                map.values().map(|(_, v)| v.len()).sum()
            };

            if frame_type == FRAME_FIRST {
                self.in_flight.remove(&stream_key);
                if self.in_flight.len() >= MAX_IN_FLIGHT_STREAMS {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "too many concurrent fragmented AAP streams",
                    ));
                }
                if total_in_flight_bytes(&self.in_flight).saturating_add(chunk.len())
                    > MAX_TOTAL_IN_FLIGHT_BYTES
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "AAP total in-flight bytes exceed safety limit",
                    ));
                }
                let reserve = chunk.len().max(total_hint.min(MAX_INITIAL_FRAME_RESERVE));
                let mut buf = Vec::with_capacity(reserve);
                buf.extend_from_slice(&chunk);
                self.in_flight.insert(stream_key, (encrypted, buf));
                continue;
            }

            let Some((enc, mut acc)) = self.in_flight.remove(&stream_key) else {
                // Unexpected continuation without FIRST; ignore stale fragment cleanly.
                continue;
            };
            if enc != encrypted {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "AAP continuation frame encryption flag mismatch",
                ));
            }
            if acc.len().saturating_add(chunk.len()) > MAX_MESSAGE_BYTES
                || total_in_flight_bytes(&self.in_flight)
                    .saturating_add(acc.len())
                    .saturating_add(chunk.len())
                    > MAX_TOTAL_IN_FLIGHT_BYTES
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "AAP reassembled message exceeds safety limit",
                ));
            }
            acc.extend_from_slice(&chunk);
            if (frame_type & FRAME_LAST) != 0 {
                return Ok(Some(AapMessage {
                    channel,
                    encrypted: enc,
                    control,
                    payload: acc,
                }));
            }
            self.in_flight.insert(stream_key, (enc, acc));
        }
    }

    /// Cancel-safe AAP message reader: safe to race inside `tokio::select!` against timers and outbound writes.
    pub async fn read_message<R, F>(&mut self, reader: &mut R, mut decrypt: F) -> io::Result<AapMessage>
    where
        R: AsyncRead + Unpin,
        F: FnMut(&[u8]) -> io::Result<Vec<u8>>,
    {
        loop {
            if let Some(msg) = self.try_pop_message(&mut decrypt)? {
                return Ok(msg);
            }
            let n = reader.read_buf(&mut self.rx_buf).await?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "AAP stream closed"));
            }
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

    #[tokio::test]
    async fn read_message_is_cancel_safe_across_select_interruptions() {
        let (mut tx, mut rx) = tokio::io::duplex(256);
        let msg = AapMessage {
            channel: 4,
            encrypted: false,
            control: false,
            payload: b"hello-android-auto-cancel-safe-payload".to_vec(),
        };
        let mut wire = Vec::new();
        write_message(&mut wire, &msg, |b| Ok(b.to_vec())).await.unwrap();

        // Drip the wire bytes slowly (3 bytes every 4ms) while a 2ms ticker repeatedly cancels `read_message`.
        let feeder = tokio::spawn(async move {
            for chunk in wire.chunks(3) {
                tx.write_all(chunk).await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(4)).await;
            }
        });

        let mut asm = FrameAssembler::default();
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(2));
        let mut interruptions = 0u32;
        let received = loop {
            tokio::select! {
                res = asm.read_message(&mut rx, |b| Ok(b.to_vec())) => break res.unwrap(),
                _ = tick.tick() => {
                    interruptions += 1;
                }
            }
        };
        feeder.await.unwrap();
        assert!(interruptions > 0, "expected select! to interrupt mid-frame");
        assert_eq!(received, msg);
    }
}
