//! Wireless CarLife+ 2.0 / Xiaomi CarWith 7-channel headunit receiver.
//!
//! Ported and hardened in Rust from EVUI's `CarLifeWire.kt` + `CarLifeReceiver.kt` + `CarLifeAvc.kt`:
//! - `:7240` Command channel (8-byte BE header + protobuf varints: `VERSION 2.0`, `VIDEO_INIT`, `VIDEO_START`)
//! - `:8240` Video channel (12-byte BE header + Annex-B H.264 access unit with automatic SPS/PPS IDR injection)
//! - `:9340` Touch & Hard-Key channel (`0x68001` 1/2-finger touch, `0x68008` Baidu CarLife hard-key codes)
//! - `:9240` Media PCM audio channel (`0x30001` `MEDIA_INIT`, `0x30006` `MEDIA_DATA` -> `AudioChannelRole::Media`)
//! - `:9241` Navigation TTS PCM audio channel (`0x40001` `TTS_INIT`, `0x40003` `TTS_DATA` -> `AudioChannelRole::NavigationTts`)
//! - `:9242, :9440` VR/data auxiliary channels drained cleanly without opening a microphone or stealing BT SCO.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use evui_media_bus::{
    AudioChannelRole, AudioCodecKind, AudioFrame, AudioStreamConfig, EncodedVideoFrame,
    H264AnnexBInjector, NormalizedTouch, ProjectionSink, ProtocolKind, SemanticKey,
    SessionLifecycle, TouchPhase, VideoCodecKind, VideoStreamConfig,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

pub const PORT_COMMAND: u16 = 7240;
pub const PORT_VIDEO: u16 = 8240;
pub const PORT_TOUCH: u16 = 9340;
pub const PORT_AUDIO_MEDIA: u16 = 9240;
pub const PORT_AUDIO_TTS: u16 = 9241;
pub const PORTS_AUXILIARY: [u16; 4] = [9240, 9241, 9242, 9440];
const PORTS_DRAIN_ONLY: [u16; 2] = [9242, 9440];

pub const MAX_CARLIFE_VIDEO_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CARLIFE_AUDIO_BYTES: usize = 512 * 1024;

const MSG_VERSION: u32 = 0x0001_8001;
const MSG_VERSION_MATCH: u32 = 0x0001_0002;
const MSG_VIDEO_INIT: u32 = 0x0001_8007;
const MSG_VIDEO_READY: u32 = 0x0001_0008;
const MSG_VIDEO_START: u32 = 0x0001_8009;
const MSG_AUTH_RESULT: u32 = 0x0001_004B;
const MSG_VIDEO_FRAME: u32 = 0x0002_0001;
const MSG_MEDIA_INIT: u32 = 0x0003_0001;
const MSG_MEDIA_DATA: u32 = 0x0003_0006;
const MSG_TTS_INIT: u32 = 0x0004_0001;
const MSG_TTS_DATA: u32 = 0x0004_0003;
const MSG_TOUCH_ACTION: u32 = 0x0006_8001;
const MSG_HARD_KEY: u32 = 0x0006_8008;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarLifeFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Debug, Error)]
pub enum CarLifeError {
    #[error("CarLife I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("CarLife protocol incompatible: {0}")]
    Incompatible(&'static str),
    #[error("CarLife corrupted wire frame: {0}")]
    Corrupted(&'static str),
}

#[derive(Clone, Debug)]
pub enum CarLifeInputCommand {
    /// Single or dual-finger touch coordinates in negotiated pixel space.
    Touch {
        action: u32,
        primary: (u32, u32),
        secondary: Option<(u32, u32)>,
    },
    /// Normalized `[0.0, 1.0]` touch converted using active negotiated `CarLifeFormat`.
    NormalizedTouch(NormalizedTouch),
    SemanticKey(SemanticKey),
    Disconnect,
}

/// Maps protocol-neutral Tesla steering-wheel / cockpit keys to Baidu CarLife `0x68008` hard-key enums.
pub const fn carlife_hard_key_code(key: SemanticKey) -> Option<u32> {
    match key {
        SemanticKey::Home => Some(0x01),
        SemanticKey::CallAccept => Some(0x02),
        SemanticKey::CallReject => Some(0x03),
        SemanticKey::Back => Some(0x0E),
        SemanticKey::MediaPrevious => Some(0x0F),
        SemanticKey::MediaNext => Some(0x10),
        SemanticKey::MediaPlay | SemanticKey::MediaPlayPause => Some(0x20),
        SemanticKey::MediaPause => Some(0x21),
        SemanticKey::VoiceLongAssistant => Some(0x22),
        SemanticKey::VoiceShortNative => None, // Short press stays owned by Tesla native voice
    }
}

/// Encode a CarLife 8-byte header + consecutive non-negative protobuf varint fields.
pub fn encode_varint_message(msg_type: u32, fields: &[u32]) -> Bytes {
    let mut body = BytesMut::with_capacity(fields.len() * 6);
    for (idx, &val) in fields.iter().enumerate() {
        let tag = ((idx as u32 + 1) << 3) as u8; // wire type 0 (varint)
        body.put_u8(tag);
        let mut n = val;
        while n >= 128 {
            body.put_u8(((n & 0x7F) as u8) | 0x80);
            n >>= 7;
        }
        body.put_u8(n as u8);
    }
    let mut out = BytesMut::with_capacity(8 + body.len());
    out.put_u16(body.len() as u16);
    out.put_u16(0); // flags = 0 (plaintext CarLife 2.0)
    out.put_u32(msg_type);
    out.put_slice(&body);
    out.freeze()
}

/// Parse the first three protobuf varint fields with bounded skips for unknown fields.
pub fn decode_first_three_varints(bytes: &[u8]) -> Result<[u32; 3], CarLifeError> {
    let mut pos = 0usize;
    let read_varint64 = |pos: &mut usize| -> Result<u64, CarLifeError> {
        let mut val = 0u64;
        for shift in (0..=63).step_by(7) {
            if *pos >= bytes.len() {
                return Err(CarLifeError::Corrupted("truncated varint"));
            }
            let b = bytes[*pos];
            *pos += 1;
            if shift == 63 && b > 1 {
                return Err(CarLifeError::Corrupted("varint64 overflow"));
            }
            val |= u64::from(b & 0x7F) << shift;
            if b < 0x80 {
                return Ok(val);
            }
        }
        Err(CarLifeError::Corrupted("unterminated varint"))
    };

    let mut out = [0u32; 3];
    while pos < bytes.len() {
        let tag = read_varint64(&mut pos)?;
        if tag == 0 || tag > u64::from(u32::MAX) {
            return Err(CarLifeError::Corrupted("invalid field tag"));
        }
        let field_num = (tag >> 3) as usize;
        if field_num == 0 {
            return Err(CarLifeError::Corrupted("zero field number"));
        }
        let skip = match tag & 7 {
            0 => {
                let v = read_varint64(&mut pos)?;
                if field_num <= 3 {
                    out[field_num - 1] = v as u32;
                }
                0usize
            }
            1 => 8,
            2 => {
                let len = read_varint64(&mut pos)?;
                if len > (bytes.len() - pos) as u64 {
                    return Err(CarLifeError::Corrupted("length-delimited field out of bounds"));
                }
                len as usize
            }
            5 => 4,
            _ => return Err(CarLifeError::Corrupted("unsupported protobuf wire type")),
        };
        if skip > bytes.len() - pos {
            return Err(CarLifeError::Corrupted("fixed field out of bounds"));
        }
        pos += skip;
    }
    Ok(out)
}

pub async fn read_command_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(u32, Vec<u8>), CarLifeError> {
    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr).await?;
    let size = u16::from_be_bytes([hdr[0], hdr[1]]) as usize;
    let flags = u16::from_be_bytes([hdr[2], hdr[3]]);
    let msg_type = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    if flags != 0 {
        return Err(CarLifeError::Incompatible("encrypted CarLife transport flags unsupported"));
    }
    let mut payload = vec![0u8; size];
    if size > 0 {
        reader.read_exact(&mut payload).await?;
    }
    if msg_type == MSG_AUTH_RESULT && decode_first_three_varints(&payload)?[0] != 1 {
        return Err(CarLifeError::Incompatible("phone rejected CarLife authorization"));
    }
    Ok((msg_type, payload))
}

pub async fn negotiate_carlife_2_0<R, W>(
    reader: &mut R,
    writer: &mut W,
    requested: CarLifeFormat,
) -> Result<CarLifeFormat, CarLifeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    writer.write_all(&encode_varint_message(MSG_VERSION, &[2, 0])).await?;
    writer.flush().await?;

    let mut matched = false;
    loop {
        let (msg_type, payload) = read_command_packet(reader).await?;
        match msg_type {
            MSG_VERSION_MATCH => {
                if decode_first_three_varints(&payload)?[0] != 1 {
                    return Err(CarLifeError::Incompatible("phone rejected CarLife 2.0 version"));
                }
                if !matched {
                    let init = encode_varint_message(
                        MSG_VIDEO_INIT,
                        &[requested.width, requested.height, requested.fps],
                    );
                    writer.write_all(&init).await?;
                    writer.flush().await?;
                    matched = true;
                }
            }
            MSG_VIDEO_READY => {
                if !matched {
                    return Err(CarLifeError::Corrupted("VIDEO_READY received before VERSION_MATCH"));
                }
                let [width, height, fps] = decode_first_three_varints(&payload)?;
                if !(320..=4096).contains(&width)
                    || !(180..=2160).contains(&height)
                    || width % 2 != 0
                    || height % 2 != 0
                    || !(1..=240).contains(&fps)
                {
                    return Err(CarLifeError::Incompatible("invalid negotiated video format"));
                }
                return Ok(CarLifeFormat { width, height, fps });
            }
            _ => {}
        }
    }
}

pub async fn read_video_frame_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Bytes>, CarLifeError> {
    let mut hdr = [0u8; 12];
    reader.read_exact(&mut hdr).await?;
    let size = i32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    // hdr[4..8] is 1-second phone clock (not usable as microsecond PTS).
    let msg_type = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if size < 0 || (size as usize) > MAX_CARLIFE_VIDEO_BYTES {
        return Err(CarLifeError::Corrupted("video packet length out of bounds"));
    }
    let len = size as usize;
    let mut buf = BytesMut::zeroed(len);
    if len > 0 {
        reader.read_exact(&mut buf).await?;
    }
    if msg_type == MSG_VIDEO_FRAME && len > 0 {
        Ok(Some(buf.freeze()))
    } else {
        Ok(None)
    }
}

/// Normalize Android `AudioFormat.CHANNEL_OUT_*` bitmasks (4=mono, 12=stereo) or plain channel counts (1/2).
pub const fn normalize_carlife_channels(channel_config: u32, default_channels: u8) -> u8 {
    match channel_config {
        1 | 4 => 1,
        2 | 12 => 2,
        _ => default_channels,
    }
}

/// Read one 12-byte-framed CarLife Media (`:9240`) or TTS (`:9241`) packet.
pub async fn read_audio_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(u32, Bytes), CarLifeError> {
    let mut hdr = [0u8; 12];
    reader.read_exact(&mut hdr).await?;
    let size = i32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let msg_type = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if size < 0 || (size as usize) > MAX_CARLIFE_AUDIO_BYTES {
        return Err(CarLifeError::Corrupted("audio packet length out of bounds"));
    }
    let len = size as usize;
    let mut buf = BytesMut::zeroed(len);
    if len > 0 {
        reader.read_exact(&mut buf).await?;
    }
    Ok((msg_type, buf.freeze()))
}

/// Pump one CarLife Media (`:9240`) or Navigation TTS (`:9241`) PCM channel into `ProjectionSink`.
/// In `BluetoothSafe` mode the sink drops audio frames safely without touching PipeWire/ALSA, while in
/// `CabinPipeWire` mode navigation prompts duck Tesla native media and enable independent nav-volume scroll.
pub async fn pump_carlife_audio_channel<R: AsyncRead + Unpin>(
    mut reader: R,
    role: AudioChannelRole,
    sink: Arc<dyn ProjectionSink>,
    started: Instant,
) {
    let (init_msg, data_msg, default_rate, default_ch) = match role {
        AudioChannelRole::NavigationTts | AudioChannelRole::VoicePrompt => {
            (MSG_TTS_INIT, MSG_TTS_DATA, 16_000u32, 1u8)
        }
        _ => (MSG_MEDIA_INIT, MSG_MEDIA_DATA, 48_000u32, 2u8),
    };
    let mut sample_rate = default_rate;
    let mut channels = default_ch;
    let mut announced = false;
    let mut sequence = 0u32;

    while let Ok((msg_type, payload)) = read_audio_packet(&mut reader).await {
        if msg_type == init_msg {
            if let Ok([sr, ch, _fmt]) = decode_first_three_varints(&payload) {
                if (8_000..=96_000).contains(&sr) {
                    sample_rate = sr;
                }
                channels = normalize_carlife_channels(ch, default_ch);
            }
            announced = true;
            sink.on_audio_config(AudioStreamConfig {
                protocol: ProtocolKind::CarLife,
                role,
                codec: AudioCodecKind::PcmS16Le,
                sample_rate,
                channels,
            });
        } else if msg_type == data_msg && !payload.is_empty() {
            if !announced {
                announced = true;
                sink.on_audio_config(AudioStreamConfig {
                    protocol: ProtocolKind::CarLife,
                    role,
                    codec: AudioCodecKind::PcmS16Le,
                    sample_rate,
                    channels,
                });
            }
            sink.on_audio_frame(AudioFrame {
                protocol: ProtocolKind::CarLife,
                role,
                codec: AudioCodecKind::PcmS16Le,
                sample_rate,
                channels,
                sequence,
                timestamp_us: started.elapsed().as_micros() as u64,
                payload,
            });
            sequence = sequence.wrapping_add(1);
        }
    }
}

async fn connect_channel_with_retry(ip: IpAddr, port: u16, deadline: Instant) -> Result<TcpStream, CarLifeError> {
    let addr = SocketAddr::new(ip, port);
    loop {
        match tokio::time::timeout(Duration::from_millis(450), TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(e)) if Instant::now() < deadline => {
                tracing::debug!("CarLife port {port} waiting ({e}), retrying...");
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            Ok(Err(e)) => return Err(CarLifeError::Io(e)),
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            Err(_) => {
                return Err(CarLifeError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "CarLife TCP channel connect timeout",
                )));
            }
        }
    }
}

/// Connect all 7 CarLife 2.0 channels to `phone_ip` over wireless LAN (`ve-evui0` 5GHz AP),
/// negotiate resolution, and pump zero-copy Annex-B H.264 frames into `ProjectionSink`.
pub async fn run_wireless_carlife_session(
    phone_ip: IpAddr,
    requested: CarLifeFormat,
    sink: Arc<dyn ProjectionSink>,
    mut input_rx: mpsc::Receiver<CarLifeInputCommand>,
) -> Result<(), CarLifeError> {
    sink.on_lifecycle(ProtocolKind::CarLife, SessionLifecycle::Connecting);
    let deadline = Instant::now() + Duration::from_secs(8);

    let cmd_stream = connect_channel_with_retry(phone_ip, PORT_COMMAND, deadline).await?;
    let mut video_stream = connect_channel_with_retry(phone_ip, PORT_VIDEO, deadline).await?;
    let mut touch_stream = connect_channel_with_retry(phone_ip, PORT_TOUCH, deadline).await?;

    let started = Instant::now();
    // Aborted on drop, so every early return also closes the phone's sockets and lets it accept a reconnect.
    let mut aux_tasks = tokio::task::JoinSet::new();
    for (port, role) in [
        (PORT_AUDIO_MEDIA, AudioChannelRole::Media),
        (PORT_AUDIO_TTS, AudioChannelRole::NavigationTts),
    ] {
        let stream = connect_channel_with_retry(phone_ip, port, deadline).await?;
        let sink_a = sink.clone();
        aux_tasks.spawn(pump_carlife_audio_channel(stream, role, sink_a, started));
    }
    for port in PORTS_DRAIN_ONLY {
        let mut aux = connect_channel_with_retry(phone_ip, port, deadline).await?;
        aux_tasks.spawn(async move {
            let mut trash = [0u8; 8192];
            while let Ok(n) = aux.read(&mut trash).await {
                if n == 0 {
                    break;
                }
            }
        });
    }

    let (mut cmd_rd, mut cmd_wr) = cmd_stream.into_split();
    let format = negotiate_carlife_2_0(&mut cmd_rd, &mut cmd_wr, requested).await?;

    // Send VIDEO_START before draining frames
    cmd_wr.write_all(&encode_varint_message(MSG_VIDEO_START, &[])).await?;
    cmd_wr.flush().await?;

    sink.on_lifecycle(ProtocolKind::CarLife, SessionLifecycle::Streaming);

    let mut annex_b = H264AnnexBInjector::new();
    let mut config_announced = false;
    let mut sequence: u32 = 0;

    // `read_exact` loses already-consumed bytes when a `select!` branch cancels it, which desynchronizes the
    // stream on the first touch that lands mid-frame. Each reader therefore owns its socket in its own task.
    let (cmd_end_tx, mut cmd_end_rx) = mpsc::channel::<CarLifeError>(1);
    aux_tasks.spawn(async move {
        loop {
            if let Err(e) = read_command_packet(&mut cmd_rd).await {
                let _ = cmd_end_tx.send(e).await;
                break;
            }
        }
    });
    let (video_tx, mut video_rx) = mpsc::channel(8);
    aux_tasks.spawn(async move {
        loop {
            let item = read_video_frame_payload(&mut video_stream).await;
            let failed = item.is_err();
            if video_tx.send(item).await.is_err() || failed {
                break;
            }
        }
    });

    let res = loop {
        tokio::select! {
            Some(e) = cmd_end_rx.recv() => break Err(e),
            maybe_input = input_rx.recv() => {
                let Some(ev) = maybe_input else { break Ok(()); };
                match ev {
                    CarLifeInputCommand::Touch { action, primary, secondary } => {
                        let pkt = if let Some((sx, sy)) = secondary {
                            encode_varint_message(MSG_TOUCH_ACTION, &[action, primary.0, primary.1, sx, sy])
                        } else {
                            encode_varint_message(MSG_TOUCH_ACTION, &[action, primary.0, primary.1])
                        };
                        if let Err(e) = touch_stream.write_all(&pkt).await { break Err(e.into()); }
                    }
                    CarLifeInputCommand::NormalizedTouch(t) => {
                        // CarLife touch action codes: ACTION_DOWN=0, ACTION_UP=1, ACTION_MOVE=2
                        let action = match t.phase {
                            TouchPhase::Down => 0,
                            TouchPhase::Up | TouchPhase::Cancel => 1,
                            TouchPhase::Move => 2,
                        };
                        let px = (t.x.clamp(0.0, 1.0) * (format.width.saturating_sub(1) as f32)).round() as u32;
                        let py = (t.y.clamp(0.0, 1.0) * (format.height.saturating_sub(1) as f32)).round() as u32;
                        let pkt = encode_varint_message(MSG_TOUCH_ACTION, &[action, px, py]);
                        if let Err(e) = touch_stream.write_all(&pkt).await { break Err(e.into()); }
                    }
                    CarLifeInputCommand::SemanticKey(k) => {
                        if let Some(code) = carlife_hard_key_code(k) {
                            let pkt = encode_varint_message(MSG_HARD_KEY, &[code]);
                            if let Err(e) = touch_stream.write_all(&pkt).await { break Err(e.into()); }
                        }
                    }
                    CarLifeInputCommand::Disconnect => break Ok(()),
                }
            }
            Some(video_res) = video_rx.recv() => {
                let raw = match video_res {
                    Ok(Some(raw)) => raw,
                    Ok(None) => continue,
                    Err(e) => break Err(e),
                };
                if let Ok(Some((key_frame, payload))) = annex_b.process_access_unit(raw) {
                    if !config_announced {
                        config_announced = true;
                        sink.on_video_config(VideoStreamConfig {
                            protocol: ProtocolKind::CarLife,
                            codec: VideoCodecKind::H264,
                            rfc6381_codec: annex_b.codec_string().unwrap_or("avc1.64002A").to_owned(),
                            width: format.width,
                            height: format.height,
                            fps: format.fps,
                            mirrored: false,
                        });
                    }
                    let pts_us = started.elapsed().as_micros() as u64;
                    sink.on_video_frame(EncodedVideoFrame {
                        protocol: ProtocolKind::CarLife,
                        codec: VideoCodecKind::H264,
                        sequence,
                        timestamp_us: pts_us,
                        key_frame,
                        annex_b: payload,
                    });
                    sequence = sequence.wrapping_add(1);
                }
            }
        }
    };

    drop(aux_tasks);
    sink.on_lifecycle(ProtocolKind::CarLife, SessionLifecycle::Stopped);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_message_roundtrip_matches_carlife_wire() {
        let encoded = encode_varint_message(MSG_VIDEO_INIT, &[1920, 1040, 60]);
        assert_eq!(u32::from_be_bytes([encoded[4], encoded[5], encoded[6], encoded[7]]), MSG_VIDEO_INIT);
        let fields = decode_first_three_varints(&encoded[8..]).unwrap();
        assert_eq!(fields, [1920, 1040, 60]);
    }

    #[tokio::test]
    async fn negotiates_carlife_2_0_handshake() {
        let (mut client, mut phone) = tokio::io::duplex(512);
        let phone_task = tokio::spawn(async move {
            // Read VERSION (2, 0)
            let (t1, p1) = read_command_packet(&mut phone).await.unwrap();
            assert_eq!(t1, MSG_VERSION);
            assert_eq!(decode_first_three_varints(&p1).unwrap(), [2, 0, 0]);
            // Reply VERSION_MATCH = 1
            phone.write_all(&encode_varint_message(MSG_VERSION_MATCH, &[1])).await.unwrap();

            // Read VIDEO_INIT
            let (t2, p2) = read_command_packet(&mut phone).await.unwrap();
            assert_eq!(t2, MSG_VIDEO_INIT);
            assert_eq!(decode_first_three_varints(&p2).unwrap(), [1920, 1040, 60]);

            // Reply VIDEO_READY (1920x1040@60)
            phone.write_all(&encode_varint_message(MSG_VIDEO_READY, &[1920, 1040, 60])).await.unwrap();
        });

        let (mut rd, mut wr) = tokio::io::split(&mut client);
        let fmt = negotiate_carlife_2_0(
            &mut rd,
            &mut wr,
            CarLifeFormat { width: 1920, height: 1040, fps: 60 },
        )
        .await
        .unwrap();
        phone_task.await.unwrap();
        assert_eq!(fmt, CarLifeFormat { width: 1920, height: 1040, fps: 60 });
    }

    #[test]
    fn steering_wheel_keys_map_to_carlife_hard_keys() {
        // Guard against Android KEYCODE_BACK=4 bug (CarLife BACK must be 0x0E)
        assert_eq!(carlife_hard_key_code(SemanticKey::Back), Some(0x0E));
        assert_eq!(carlife_hard_key_code(SemanticKey::MediaPrevious), Some(0x0F));
        assert_eq!(carlife_hard_key_code(SemanticKey::MediaNext), Some(0x10));
        assert_eq!(carlife_hard_key_code(SemanticKey::VoiceLongAssistant), Some(0x22));
        assert_eq!(carlife_hard_key_code(SemanticKey::VoiceShortNative), None);
    }

    #[tokio::test]
    async fn pumps_carlife_media_and_navigation_tts_pcm_channels() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct CaptureSink {
            configs: Mutex<Vec<AudioStreamConfig>>,
            frames: Mutex<Vec<AudioFrame>>,
        }
        impl ProjectionSink for CaptureSink {
            fn on_lifecycle(&self, _: ProtocolKind, _: SessionLifecycle) {}
            fn on_video_config(&self, _: VideoStreamConfig) {}
            fn on_video_frame(&self, _: EncodedVideoFrame) {}
            fn on_audio_config(&self, cfg: AudioStreamConfig) {
                self.configs.lock().unwrap().push(cfg);
            }
            fn on_audio_frame(&self, frame: AudioFrame) {
                self.frames.lock().unwrap().push(frame);
            }
        }

        let make_pkt = |msg_type: u32, payload: &[u8]| {
            let mut b = BytesMut::with_capacity(12 + payload.len());
            b.put_u32(payload.len() as u32);
            b.put_u32(0);
            b.put_u32(msg_type);
            b.put_slice(payload);
            b.freeze()
        };

        // Test Navigation TTS channel: 24 kHz mono (Android CHANNEL_OUT_MONO = 4) + PCM chunk
        let init_pb = encode_varint_message(MSG_TTS_INIT, &[24_000, 4, 16]).slice(8..);
        let mut tts_wire = BytesMut::new();
        tts_wire.extend_from_slice(&make_pkt(MSG_TTS_INIT, &init_pb));
        tts_wire.extend_from_slice(&make_pkt(MSG_TTS_DATA, &[0x11, 0x22, 0x33, 0x44]));

        let sink = Arc::new(CaptureSink::default());
        pump_carlife_audio_channel(
            std::io::Cursor::new(tts_wire.freeze()),
            AudioChannelRole::NavigationTts,
            sink.clone(),
            Instant::now(),
        )
        .await;

        let cfgs = sink.configs.lock().unwrap();
        assert_eq!(cfgs.len(), 1);
        assert_eq!(cfgs[0].role, AudioChannelRole::NavigationTts);
        assert_eq!(cfgs[0].sample_rate, 24_000);
        assert_eq!(cfgs[0].channels, 1);
        let frames = sink.frames.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].payload.as_ref(), &[0x11, 0x22, 0x33, 0x44]);

        // Test Media channel: 44.1 kHz stereo (Android CHANNEL_OUT_STEREO = 12) + PCM chunk
        let media_pb = encode_varint_message(MSG_MEDIA_INIT, &[44_100, 12, 16]).slice(8..);
        let mut media_wire = BytesMut::new();
        media_wire.extend_from_slice(&make_pkt(MSG_MEDIA_INIT, &media_pb));
        media_wire.extend_from_slice(&make_pkt(MSG_MEDIA_DATA, &[0xAA, 0xBB, 0xCC, 0xDD]));

        let sink2 = Arc::new(CaptureSink::default());
        pump_carlife_audio_channel(
            std::io::Cursor::new(media_wire.freeze()),
            AudioChannelRole::Media,
            sink2.clone(),
            Instant::now(),
        )
        .await;
        let cfgs2 = sink2.configs.lock().unwrap();
        assert_eq!((cfgs2[0].role, cfgs2[0].sample_rate, cfgs2[0].channels), (AudioChannelRole::Media, 44_100, 2));
        assert_eq!(sink2.frames.lock().unwrap().len(), 1);
    }
}
