//! AirPlay CarPlay Screen Stream (`type = 110 / 111`) TCP Video Receiver & Zero-Transcode Annex-B Extractor.
//!
//! Each AirPlay screen stream packet begins with a 128-byte little-endian header:
//! - `[0..4]`: `payload_size: u32_le`
//! - `[4]`: `opcode` (`0` = ChaCha20-Poly1305 encrypted video frame, `1` = plaintext `avcC`/`hvcC` config)
//! - `[8..16]`: NTP 32.32 timestamp (LE)
//! - `[16..24]`: `width_f32_le`, `height_f32_le` (on config packets)
//! - `[128..128 + payload_size]`: payload bytes

use std::sync::Arc;
use std::time::Instant;

use bytes::{BufMut, Bytes, BytesMut};
use evui_media_bus::{
    EncodedVideoFrame, H264AnnexBInjector, HevcAnnexBInjector, MAX_ANNEX_B_FRAME_BYTES,
    ProjectionSink, ProtocolKind, VideoCodecKind, VideoStreamConfig, find_start_code,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::crypto::AirPlayScreenDecryptor;

pub const SCREEN_STREAM_HEADER_BYTES: usize = 128;

#[derive(Debug, Error)]
pub enum ScreenStreamError {
    #[error("screen stream I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("oversized screen stream packet ({0} bytes)")]
    OversizedPacket(usize),
    #[error("video frame AEAD authentication failed")]
    AuthFailed,
    #[error("malformed video bitstream")]
    MalformedBitstream,
}

/// Convert length-prefixed AVCC/HVCC NAL units (`[len:u32_be][nal...]`) to Annex-B (`00 00 00 01 [nal...]`),
/// or pass through directly if the payload already begins with an Annex-B start code.
pub fn normalize_avcc_or_annex_b(raw: &[u8]) -> Result<Bytes, ScreenStreamError> {
    if find_start_code(raw, 0) == Some(0) {
        return Ok(Bytes::copy_from_slice(raw));
    }
    let mut pos = 0usize;
    let mut out = BytesMut::with_capacity(raw.len() + 16);
    while pos < raw.len() {
        if pos + 4 > raw.len() {
            return Err(ScreenStreamError::MalformedBitstream);
        }
        let nal_len = u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        pos += 4;
        if nal_len == 0 || pos + nal_len > raw.len() {
            return Err(ScreenStreamError::MalformedBitstream);
        }
        out.put_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.put_slice(&raw[pos..pos + nal_len]);
        pos += nal_len;
    }
    if out.is_empty() {
        return Err(ScreenStreamError::MalformedBitstream);
    }
    Ok(out.freeze())
}

/// Locate an `"hvcC"` or `"avcC"` configuration record inside an AirPlay opcode=1 config packet.
pub fn detect_codec_config(body: &[u8]) -> Option<(VideoCodecKind, &[u8])> {
    for i in 0..body.len().saturating_sub(3) {
        if &body[i..i + 4] == b"hvcC" && i + 4 < body.len() {
            return Some((VideoCodecKind::Hevc, &body[i + 4..]));
        }
        if &body[i..i + 4] == b"avcC" && i + 4 < body.len() {
            return Some((VideoCodecKind::H264, &body[i + 4..]));
        }
    }
    // Bare avcC without fourcc wrapper
    if body.len() >= 9 && body[0] == 1 && (body[5] & 0x1F) >= 1 {
        let sps_len = u16::from_be_bytes([body[6], body[7]]) as usize;
        if sps_len > 0 && (body[8] & 0x1F) == 7 {
            return Some((VideoCodecKind::H264, body));
        }
    }
    None
}

enum ActiveInjector {
    H264(H264AnnexBInjector),
    Hevc(HevcAnnexBInjector),
}

impl ActiveInjector {
    fn codec(&self) -> VideoCodecKind {
        match self {
            Self::H264(_) => VideoCodecKind::H264,
            Self::Hevc(_) => VideoCodecKind::Hevc,
        }
    }

    fn process(&mut self, raw: Bytes) -> Option<(bool, Bytes)> {
        match self {
            Self::H264(inj) => inj.process_access_unit(raw).ok().flatten(),
            Self::Hevc(inj) => inj.process_access_unit(raw).ok().flatten(),
        }
    }
}

/// Pump an accepted AirPlay `type=110/111` TCP video data connection into `ProjectionSink`.
pub async fn run_airplay_screen_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    mut decryptor: Option<AirPlayScreenDecryptor>,
    initial_dimensions: (u32, u32),
    sink: Arc<dyn ProjectionSink>,
    on_need_keyframe: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<(), ScreenStreamError> {
    let mut hdr = [0u8; SCREEN_STREAM_HEADER_BYTES];
    let mut injector = ActiveInjector::H264(H264AnnexBInjector::new());
    let started = Instant::now();
    let mut sequence: u32 = 0;
    let mut width = initial_dimensions.0;
    let mut height = initial_dimensions.1;
    let mut active_config_bytes: Vec<u8> = Vec::new();
    let mut last_kf_ask = Instant::now();

    loop {
        if let Err(e) = reader.read_exact(&mut hdr).await {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(());
            }
            return Err(ScreenStreamError::Io(e));
        }

        let payload_len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let opcode = hdr[4];
        if payload_len > MAX_ANNEX_B_FRAME_BYTES {
            return Err(ScreenStreamError::OversizedPacket(payload_len));
        }

        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            reader.read_exact(&mut payload).await?;
        }

        match opcode {
            1 => {
                // Plaintext codec configuration (`avcC` / `hvcC`) + optional geometry change
                let w_f = f32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
                let h_f = f32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
                let mut dims_changed = false;
                if (320.0..=4096.0).contains(&w_f) && (180.0..=2160.0).contains(&h_f) {
                    let nw = w_f.round() as u32;
                    let nh = h_f.round() as u32;
                    if nw != width || nh != height {
                        width = nw;
                        height = nh;
                        dims_changed = true;
                    }
                }
                if let Some((codec, cfg_slice)) = detect_codec_config(&payload) {
                    if !dims_changed && codec == injector.codec() && cfg_slice == active_config_bytes.as_slice() {
                        continue;
                    }
                    let codec_str = match codec {
                        VideoCodecKind::H264 => {
                            let mut inj = H264AnnexBInjector::new();
                            let s = inj.configure_from_avcc(cfg_slice).unwrap_or_else(|_| "avc1.64002A".to_owned());
                            injector = ActiveInjector::H264(inj);
                            s
                        }
                        VideoCodecKind::Hevc => {
                            let mut inj = HevcAnnexBInjector::new();
                            let s = inj.configure_from_hvcc(cfg_slice).unwrap_or_else(|_| "hvc1.1.6.L120.B0".to_owned());
                            injector = ActiveInjector::Hevc(inj);
                            s
                        }
                    };
                    active_config_bytes = cfg_slice.to_vec();
                    sink.on_video_config(VideoStreamConfig {
                        protocol: ProtocolKind::CarPlay,
                        codec,
                        rfc6381_codec: codec_str,
                        width,
                        height,
                        fps: 60,
                        mirrored: false,
                    });
                }
            }
            0 => {
                if payload.is_empty() {
                    continue;
                }
                let plain = if let Some(dec) = decryptor.as_mut() {
                    if payload.len() >= 16 {
                        dec.decrypt_frame(&hdr, &payload)
                            .map_err(|_| ScreenStreamError::AuthFailed)?
                    } else {
                        payload
                    }
                } else {
                    payload
                };
                let Ok(annex_b_raw) = normalize_avcc_or_annex_b(&plain) else {
                    continue;
                };
                match injector.process(annex_b_raw) {
                    Some((key_frame, ready_au)) => {
                        sink.on_video_frame(EncodedVideoFrame {
                            protocol: ProtocolKind::CarPlay,
                            codec: injector.codec(),
                            sequence,
                            timestamp_us: started.elapsed().as_micros() as u64,
                            key_frame,
                            annex_b: ready_au,
                        });
                        sequence = sequence.wrapping_add(1);
                    }
                    None => {
                        if let Some(ask) = &on_need_keyframe
                            && last_kf_ask.elapsed().as_secs() >= 1
                        {
                            last_kf_ask = Instant::now();
                            ask();
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evui_media_bus::{AudioFrame, AudioStreamConfig, SessionLifecycle};
    use std::sync::Mutex;

    struct CaptureSink {
        configs: Mutex<Vec<VideoStreamConfig>>,
        frames: Mutex<Vec<EncodedVideoFrame>>,
    }

    impl ProjectionSink for CaptureSink {
        fn on_lifecycle(&self, _: ProtocolKind, _: SessionLifecycle) {}
        fn on_video_config(&self, cfg: VideoStreamConfig) {
            self.configs.lock().unwrap().push(cfg);
        }
        fn on_video_frame(&self, frame: EncodedVideoFrame) {
            self.frames.lock().unwrap().push(frame);
        }
        fn on_audio_config(&self, _: AudioStreamConfig) {}
        fn on_audio_frame(&self, _: AudioFrame) {}
    }

    #[tokio::test]
    async fn decrypts_airplay_chacha20_screen_stream_avcc_into_annex_b_frames() {
        let secret = [0x33u8; 32];
        let conn_id = 987654321u64;
        let mut sender_enc = AirPlayScreenDecryptor::new(&secret, conn_id);
        let receiver_dec = AirPlayScreenDecryptor::new(&secret, conn_id);

        let mut stream_wire = BytesMut::new();

        // 1. Packet opcode=1: avcC config (1920x1040)
        let avcc = [
            0x01, 0x64, 0x00, 0x2A, 0xFF,
            0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x2A,
            0x01, 0x00, 0x03, 0x68, 0xEE, 0x3C,
        ];
        let mut hdr1 = [0u8; 128];
        hdr1[0..4].copy_from_slice(&(avcc.len() as u32).to_le_bytes());
        hdr1[4] = 1;
        hdr1[16..20].copy_from_slice(&(1920.0f32).to_le_bytes());
        hdr1[20..24].copy_from_slice(&(1040.0f32).to_le_bytes());
        stream_wire.put_slice(&hdr1);
        stream_wire.put_slice(&avcc);

        // 2. Packet opcode=0: ChaCha20-Poly1305 encrypted AVCC IDR slice
        let idr_avcc = vec![0x00, 0x00, 0x00, 0x03, 0x65, 0x88, 0x99];
        let mut hdr2 = [0u8; 128];
        hdr2[0..4].copy_from_slice(&((idr_avcc.len() + 16) as u32).to_le_bytes());
        hdr2[4] = 0;
        let ct = sender_enc.encrypt_frame(&hdr2, &idr_avcc);
        stream_wire.put_slice(&hdr2);
        stream_wire.put_slice(&ct);

        let sink = Arc::new(CaptureSink {
            configs: Mutex::new(Vec::new()),
            frames: Mutex::new(Vec::new()),
        });
        run_airplay_screen_stream(&stream_wire[..], Some(receiver_dec), (1920, 1040), sink.clone(), None)
            .await
            .unwrap();

        let cfgs = sink.configs.lock().unwrap();
        assert_eq!(cfgs.len(), 1);
        assert_eq!((cfgs[0].width, cfgs[0].height), (1920, 1040));
        assert_eq!(cfgs[0].rfc6381_codec, "avc1.64002A");

        let frames = sink.frames.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].key_frame);
        assert!(frames[0].annex_b.starts_with(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A]));
    }
}
