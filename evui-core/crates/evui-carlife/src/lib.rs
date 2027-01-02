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
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

pub const PORT_DISCOVERY_UDP: u16 = 7999;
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
const MSG_HU_INFO: u32 = 0x0001_8003;
const MSG_MD_INFO: u32 = 0x0001_0004;
const MSG_VIDEO_INIT: u32 = 0x0001_8007;
const MSG_VIDEO_READY: u32 = 0x0001_0008;
const MSG_VIDEO_START: u32 = 0x0001_8009;
const MSG_GO_TO_FOREGROUND: u32 = 0x0001_8025;
const MSG_MD_AUTHEN_RESPONSE: u32 = 0x0001_0049;
const MSG_HU_AUTHEN_RESULT: u32 = 0x0001_804A;
const MSG_AUTH_RESULT: u32 = 0x0001_004B;
const MSG_FEATURE_CONFIG_REQUEST: u32 = 0x0001_0051;
const MSG_FEATURE_CONFIG_RESPONSE: u32 = 0x0001_8052;
const MSG_VIDEO_FRAME: u32 = 0x0002_0001;
const MSG_VIDEO_HEARTBEAT: u32 = 0x0002_0002;
const MSG_MEDIA_INIT: u32 = 0x0003_0001;
const MSG_MEDIA_DATA: u32 = 0x0003_0006;
const MSG_TTS_INIT: u32 = 0x0004_0001;
const MSG_TTS_DATA: u32 = 0x0004_0003;
const MSG_TOUCH_ACTION: u32 = 0x0006_8001;
const MSG_HARD_KEY: u32 = 0x0006_8008;

/// Returns true if a UDP `:7999` broadcast packet is a Wireless CarLife / CarWith discovery beacon
/// (standard payload is ASCII `"CarlifeHost"`).
pub fn is_carlife_discovery_beacon(packet: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"carlife";
    packet.len() >= NEEDLE.len()
        && packet.len() <= 512
        && packet.windows(NEEDLE.len()).any(|w| w.eq_ignore_ascii_case(NEEDLE))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarLifeFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl CarLifeFormat {
    /// Selects a 16-macroblock-aligned H.264 encoder resolution matching the exact Tesla projection
    /// viewport aspect ratio so Qualcomm/MTK AVC encoders (`c2.qti.avc.encoder`) in Xiaomi CarWith
    /// and Baidu CarLife render crisp, zero-letterbox frames:
    /// - `FullWidth`   (`1920×1040`) -> `1920×1040` (exact 1:1 native pixel match, zero scaling blur)
    /// - `SideCluster` (`1730×1040`) -> `1728×1040` (0.1% diff, zero black bars)
    /// - `RightSplit`  (`1180×1040`) -> `1184×1040` (0.3% diff, fills split pane cleanly)
    pub const fn for_headunit_viewport(viewport_w: u32, viewport_h: u32, fps: u32) -> Self {
        if viewport_w <= 800 || viewport_h < 360 {
            return Self { width: 1280, height: 720, fps };
        }
        let w = (viewport_w + 8) & !15;
        let h = (viewport_h + 8) & !15;
        let w = if w < 640 { 640 } else if w > 1920 { 1920 } else { w };
        let h = if h < 360 { 360 } else if h > 1200 { 1200 } else { h };
        Self { width: w, height: h, fps }
    }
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
    /// Request a new 16-aligned viewport resolution when the headunit switches between split and fullscreen.
    SetViewport { width: u32, height: u32 },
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

fn put_pb_varint(buf: &mut BytesMut, mut n: u64) {
    while n >= 128 {
        buf.put_u8(((n & 0x7F) as u8) | 0x80);
        n >>= 7;
    }
    buf.put_u8(n as u8);
}

fn put_pb_string(buf: &mut BytesMut, field_num: u32, val: &str) {
    if val.is_empty() {
        return;
    }
    put_pb_varint(buf, u64::from((field_num << 3) | 2));
    put_pb_varint(buf, val.len() as u64);
    buf.put_slice(val.as_bytes());
}

/// Encode `MSG_CMD_HU_INFO` (`0x00018003`, `CarlifeDeviceInfo`) expected by wireless CarLife / CarWith clients.
pub fn encode_hu_info_message(display: &str) -> Bytes {
    let mut body = BytesMut::with_capacity(160);
    put_pb_string(&mut body, 1, "Linux");          // os
    put_pb_string(&mut body, 2, "Tesla");          // board
    put_pb_string(&mut body, 3, "1.0");            // bootloader
    put_pb_string(&mut body, 4, "EVUI");           // brand
    put_pb_string(&mut body, 5, "x86_64");         // cpu_abi
    put_pb_string(&mut body, 7, "EvuiOS");         // device
    put_pb_string(&mut body, 8, display);          // display
    put_pb_string(&mut body, 10, "amd");           // hardware
    put_pb_string(&mut body, 13, "EVUI");          // manufacturer
    put_pb_string(&mut body, 14, "EVUI Connect");  // model
    put_pb_string(&mut body, 15, "evui_connect");  // product
    put_pb_string(&mut body, 19, "12");            // release
    put_pb_string(&mut body, 20, "31");            // sdk
    put_pb_varint(&mut body, 21 << 3);             // sdk_int = 31
    put_pb_varint(&mut body, 31);

    let mut out = BytesMut::with_capacity(8 + body.len());
    out.put_u16(body.len() as u16);
    out.put_u16(0);
    out.put_u32(MSG_HU_INFO);
    out.put_slice(&body);
    out.freeze()
}

/// Extract human-readable phone display name (`btname`, or `brand + model`) from `MSG_CMD_MD_INFO` (`0x00010004`).
pub fn decode_md_peer_name(bytes: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    let read_varint = |pos: &mut usize| -> Option<u64> {
        let mut val = 0u64;
        for shift in (0..=63).step_by(7) {
            let b = *bytes.get(*pos)?;
            *pos += 1;
            if shift == 63 && b > 1 {
                return None;
            }
            val |= u64::from(b & 0x7F) << shift;
            if b < 0x80 {
                return Some(val);
            }
        }
        None
    };

    let mut brand = String::new();
    let mut manufacturer = String::new();
    let mut model = String::new();
    let mut btname = String::new();

    while pos < bytes.len() {
        let tag = read_varint(&mut pos)?;
        let field_num = (tag >> 3) as u32;
        match tag & 7 {
            0 => {
                read_varint(&mut pos)?;
            }
            1 => {
                pos = pos.checked_add(8)?;
                if pos > bytes.len() {
                    return None;
                }
            }
            2 => {
                let len = usize::try_from(read_varint(&mut pos)?).ok()?;
                let end = pos.checked_add(len)?;
                let slice = bytes.get(pos..end)?;
                pos = end;
                if matches!(field_num, 4 | 13 | 14 | 24)
                    && let Ok(s) = std::str::from_utf8(slice)
                {
                    let clean: String = s.chars().filter(|c| !c.is_control()).take(40).collect();
                    let trimmed = clean.trim();
                    if !trimmed.is_empty() {
                        match field_num {
                            4 => brand = trimmed.to_owned(),
                            13 => manufacturer = trimmed.to_owned(),
                            14 => model = trimmed.to_owned(),
                            24 => btname = trimmed.to_owned(),
                            _ => {}
                        }
                    }
                }
            }
            5 => {
                pos = pos.checked_add(4)?;
                if pos > bytes.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }

    if !btname.is_empty() {
        return Some(btname);
    }
    let maker = if !brand.is_empty() { brand } else { manufacturer };
    match (maker.is_empty(), model.is_empty()) {
        (true, true) => None,
        (false, true) => Some(maker),
        (true, false) => Some(model),
        (false, false) => {
            if model.to_ascii_lowercase().starts_with(&maker.to_ascii_lowercase()) {
                Some(model)
            } else {
                Some(format!("{maker} {model}"))
            }
        }
    }
}

/// Encode `MSG_FEATURE_CONFIG_RESPONSE` (`0x00010052`, `CarlifeFeatureConfigList`) so Xiaomi CarWith
/// and Baidu CarLife receive explicit HD/focus/audio capability flags instead of an empty payload.
///
/// `AUDIO_TRANSMISSION_MODE`: `0` = CarLife independent TCP audio (`:9240`/`:9241`), `1` = keep audio on Bluetooth.
fn encode_feature_config_response(cabin_audio: bool) -> Bytes {
    let entries: [(&str, u32); 4] = [
        ("FOCUS_UI", 1),
        ("CONTENT_ENCRYPTION", 0),
        ("AUDIO_TRANSMISSION_MODE", if cabin_audio { 0 } else { 1 }),
        ("MEDIA_SAMPLE_RATE", 48_000),
    ];
    let mut list = BytesMut::with_capacity(128);
    // field 1: int32 cnt = entries.len()
    put_pb_varint(&mut list, 1 << 3);
    put_pb_varint(&mut list, entries.len() as u64);
    for (key, val) in entries {
        let mut entry = BytesMut::with_capacity(32);
        put_pb_string(&mut entry, 1, key);
        put_pb_varint(&mut entry, 2 << 3);
        put_pb_varint(&mut entry, u64::from(val));
        // field 2: repeated CarlifeFeatureConfig featureConfig
        put_pb_varint(&mut list, (2 << 3) | 2);
        put_pb_varint(&mut list, entry.len() as u64);
        list.put_slice(&entry);
    }
    let mut out = BytesMut::with_capacity(8 + list.len());
    out.put_u16(list.len() as u16);
    out.put_u16(0);
    out.put_u32(MSG_FEATURE_CONFIG_RESPONSE);
    out.put_slice(&list);
    out.freeze()
}

/// Generates automatic HU replies for wireless CarLife control packets (`MD_AUTHEN_RESPONSE`,
/// `FEATURE_CONFIG_REQUEST`, `VIDEO_HEARTBEAT`).
fn auto_command_reply(msg_type: u32, cabin_audio: bool) -> Option<Bytes> {
    match msg_type {
        MSG_MD_AUTHEN_RESPONSE => Some(encode_varint_message(MSG_HU_AUTHEN_RESULT, &[1])),
        MSG_FEATURE_CONFIG_REQUEST => Some(encode_feature_config_response(cabin_audio)),
        MSG_VIDEO_HEARTBEAT => Some(encode_varint_message(MSG_VIDEO_HEARTBEAT, &[])),
        _ => None,
    }
}

/// Stateful 2-finger touch translator for Baidu CarLife / Xiaomi CarWith `0x68001` (`CarlifeTouchAction`).
///
/// Tracks active pointers by `pointer_id` in insertion order so two-finger map pinch-to-zoom emits valid
/// Android `MotionEvent` codes (`ACTION_POINTER_DOWN = 5 | (idx << 8)`, `ACTION_POINTER_UP = 6 | (idx << 8)`)
/// and `TouchPhase::Cancel` emits `ACTION_CANCEL = 3` instead of clicking the phone UI with `ACTION_UP`.
#[derive(Default)]
struct CarLifeTouchTracker {
    pointers: Vec<(u8, u32, u32)>,
}

impl CarLifeTouchTracker {
    fn apply(&mut self, t: NormalizedTouch, fmt: CarLifeFormat) -> Option<(bool, Bytes)> {
        let px = (t.x.clamp(0.0, 1.0) * (fmt.width.saturating_sub(1) as f32)).round() as u32;
        let py = (t.y.clamp(0.0, 1.0) * (fmt.height.saturating_sub(1) as f32)).round() as u32;
        match t.phase {
            TouchPhase::Down => {
                if let Some(pos) = self.pointers.iter().position(|(id, _, _)| *id == t.pointer_id) {
                    self.pointers[pos] = (t.pointer_id, px, py);
                    return Some((true, self.encode(2))); // Duplicate Down on active pointer -> ACTION_MOVE
                }
                if self.pointers.len() >= 2 {
                    return None;
                }
                let pos = self.pointers.len();
                self.pointers.push((t.pointer_id, px, py));
                let action = if self.pointers.len() == 1 {
                    0u32 // ACTION_DOWN
                } else {
                    5u32 | ((pos as u32) << 8) // ACTION_POINTER_DOWN
                };
                Some((false, self.encode(action)))
            }
            TouchPhase::Move => {
                let pos = self.pointers.iter().position(|(id, _, _)| *id == t.pointer_id)?;
                self.pointers[pos] = (t.pointer_id, px, py);
                Some((true, self.encode(2))) // ACTION_MOVE
            }
            TouchPhase::Up => {
                let pos = self.pointers.iter().position(|(id, _, _)| *id == t.pointer_id)?;
                self.pointers[pos] = (t.pointer_id, px, py);
                let action = if self.pointers.len() > 1 {
                    6u32 | ((pos as u32) << 8) // ACTION_POINTER_UP
                } else {
                    1u32 // ACTION_UP
                };
                let pkt = self.encode(action);
                self.pointers.remove(pos);
                Some((false, pkt))
            }
            TouchPhase::Cancel => {
                if self.pointers.is_empty() {
                    return None;
                }
                let pkt = self.encode(3); // ACTION_CANCEL
                self.pointers.clear();
                Some((false, pkt))
            }
        }
    }

    fn encode(&self, action: u32) -> Bytes {
        let p0 = self.pointers[0];
        if let Some(p1) = self.pointers.get(1) {
            encode_varint_message(MSG_TOUCH_ACTION, &[action, p0.1, p0.2, p1.1, p1.2])
        } else {
            encode_varint_message(MSG_TOUCH_ACTION, &[action, p0.1, p0.2])
        }
    }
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
    let (fmt, _) = negotiate_carlife_2_0_with_peer(reader, writer, requested).await?;
    Ok(fmt)
}

pub async fn negotiate_carlife_2_0_with_peer<R, W>(
    reader: &mut R,
    writer: &mut W,
    requested: CarLifeFormat,
) -> Result<(CarLifeFormat, Option<String>), CarLifeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    negotiate_carlife_2_0_with_peer_audio(reader, writer, requested, true).await
}

pub async fn negotiate_carlife_2_0_with_peer_audio<R, W>(
    reader: &mut R,
    writer: &mut W,
    requested: CarLifeFormat,
    cabin_audio: bool,
) -> Result<(CarLifeFormat, Option<String>), CarLifeError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    writer.write_all(&encode_varint_message(MSG_VERSION, &[2, 0])).await?;
    writer.flush().await?;

    let mut matched = false;
    let mut peer_name: Option<String> = None;
    loop {
        let (msg_type, payload) = read_command_packet(reader).await?;
        match msg_type {
            MSG_VERSION_MATCH => {
                if decode_first_three_varints(&payload)?[0] != 1 {
                    return Err(CarLifeError::Incompatible("phone rejected CarLife 2.0 version"));
                }
                if !matched {
                    let display = format!("{}x{}", requested.width, requested.height);
                    writer.write_all(&encode_hu_info_message(&display)).await?;
                    let init = encode_varint_message(
                        MSG_VIDEO_INIT,
                        &[requested.width, requested.height, requested.fps],
                    );
                    writer.write_all(&init).await?;
                    writer.flush().await?;
                    matched = true;
                }
            }
            MSG_MD_INFO => {
                if let Some(name) = decode_md_peer_name(&payload) {
                    peer_name = Some(name);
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
                return Ok((CarLifeFormat { width, height, fps }, peer_name));
            }
            other => {
                if let Some(reply) = auto_command_reply(other, cabin_audio) {
                    writer.write_all(&reply).await?;
                    writer.flush().await?;
                }
            }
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
    input_rx: mpsc::Receiver<CarLifeInputCommand>,
) -> Result<(), CarLifeError> {
    run_wireless_carlife_session_with_cmd(phone_ip, requested, sink, input_rx, None).await
}

/// Same as [`run_wireless_carlife_session`], optionally reusing a pre-connected `:7240` command socket
/// so TCP fallback discovery never opens-and-drops `:7240` before the real handshake begins.
pub async fn run_wireless_carlife_session_with_cmd(
    phone_ip: IpAddr,
    requested: CarLifeFormat,
    sink: Arc<dyn ProjectionSink>,
    input_rx: mpsc::Receiver<CarLifeInputCommand>,
    preconnected_cmd: Option<TcpStream>,
) -> Result<(), CarLifeError> {
    run_wireless_carlife_session_with_options(phone_ip, requested, sink, input_rx, preconnected_cmd, true).await
}

/// Full wireless CarLife 2.0 session entry point with explicit `cabin_audio` audio-routing negotiation.
pub async fn run_wireless_carlife_session_with_options(
    phone_ip: IpAddr,
    requested: CarLifeFormat,
    sink: Arc<dyn ProjectionSink>,
    mut input_rx: mpsc::Receiver<CarLifeInputCommand>,
    preconnected_cmd: Option<TcpStream>,
    cabin_audio: bool,
) -> Result<(), CarLifeError> {
    sink.on_lifecycle(ProtocolKind::CarLife, SessionLifecycle::Connecting);
    let deadline = Instant::now() + Duration::from_secs(10);

    let cmd_stream = match preconnected_cmd {
        Some(s) => {
            let _ = s.set_nodelay(true);
            s
        }
        None => connect_channel_with_retry(phone_ip, PORT_COMMAND, deadline).await?,
    };
    let (mut cmd_rd, mut cmd_wr) = cmd_stream.into_split();

    // Connect critical video (`:8240`) and touch (`:9340`) channels in parallel with `:7240` negotiation.
    // Spawn audio (`:9240`, `:9241`) and VR/data drain (`:9242`, `:9440`) channels asynchronously so
    // CarWith / HyperOS builds that delay or omit auxiliary ports never block video startup for 10s.
    let started = Instant::now();
    let sink_for_aux = sink.clone();
    let connect_critical = async move {
        let (video_stream, touch_stream) = tokio::try_join!(
            connect_channel_with_retry(phone_ip, PORT_VIDEO, deadline),
            connect_channel_with_retry(phone_ip, PORT_TOUCH, deadline),
        )?;
        let mut aux_tasks = tokio::task::JoinSet::new();
        for (port, role) in [
            (PORT_AUDIO_MEDIA, AudioChannelRole::Media),
            (PORT_AUDIO_TTS, AudioChannelRole::NavigationTts),
        ] {
            let sink_a = sink_for_aux.clone();
            aux_tasks.spawn(async move {
                if let Ok(stream) = connect_channel_with_retry(phone_ip, port, deadline).await {
                    pump_carlife_audio_channel(stream, role, sink_a, started).await;
                }
            });
        }
        for port in PORTS_DRAIN_ONLY {
            aux_tasks.spawn(async move {
                if let Ok(mut aux) = connect_channel_with_retry(phone_ip, port, deadline).await {
                    let mut trash = [0u8; 8192];
                    while let Ok(n) = aux.read(&mut trash).await {
                        if n == 0 {
                            break;
                        }
                    }
                }
            });
        }
        Ok::<_, CarLifeError>((video_stream, touch_stream, aux_tasks))
    };

    let ((video_stream, mut touch_stream, mut aux_tasks), (format, initial_peer)) = tokio::try_join!(
        connect_critical,
        async {
            match tokio::time::timeout(
                Duration::from_secs(10),
                negotiate_carlife_2_0_with_peer_audio(&mut cmd_rd, &mut cmd_wr, requested, cabin_audio),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(CarLifeError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "CarLife 2.0 handshake timed out",
                ))),
            }
        },
    )?;

    if let Some(name) = initial_peer {
        sink.on_peer_name(ProtocolKind::CarLife, name);
    }
    tracing::info!(
        requested_w = requested.width,
        requested_h = requested.height,
        requested_fps = requested.fps,
        negotiated_w = format.width,
        negotiated_h = format.height,
        negotiated_fps = format.fps,
        "CarLife video format negotiated"
    );

    // Send VIDEO_START + GO_TO_FOREGROUND before draining frames so both Baidu CarLife and
    // Xiaomi `com.baidu.carlife.xiaomi` transition their virtual display encoder into active output.
    cmd_wr.write_all(&encode_varint_message(MSG_VIDEO_START, &[])).await?;
    cmd_wr.write_all(&encode_varint_message(MSG_GO_TO_FOREGROUND, &[])).await?;
    cmd_wr.flush().await?;

    sink.on_lifecycle(ProtocolKind::CarLife, SessionLifecycle::Streaming);

    let mut active_format = format;
    let mut annex_b = H264AnnexBInjector::new();
    let mut announced_format: Option<CarLifeFormat> = None;
    let mut sequence: u32 = 0;
    let mut touch_tracker = CarLifeTouchTracker::default();

    // `read_exact` loses already-consumed bytes when a `select!` branch cancels it, which desynchronizes the
    // stream on the first touch that lands mid-frame. Keep `:7240` reader + auto-responder in its own task
    // so late `MD_AUTHEN_RESPONSE`, `FEATURE_CONFIG_REQUEST`, `MD_INFO`, dynamic `VIDEO_READY`, and heartbeats
    // are handled promptly while also accepting outbound viewport resize requests.
    let (cmd_end_tx, mut cmd_end_rx) = mpsc::channel::<CarLifeError>(1);
    let (cmd_out_tx, mut cmd_out_rx) = mpsc::channel::<Bytes>(16);
    let (fmt_tx, mut fmt_rx) = mpsc::channel::<CarLifeFormat>(4);
    let cmd_end_wr = cmd_end_tx.clone();
    aux_tasks.spawn(async move {
        while let Some(pkt) = cmd_out_rx.recv().await {
            if cmd_wr.write_all(&pkt).await.is_err() || cmd_wr.flush().await.is_err() {
                let _ = cmd_end_wr
                    .send(CarLifeError::Io(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "CarLife command write closed",
                    )))
                    .await;
                break;
            }
        }
    });
    let sink_cmd = sink.clone();
    let cmd_out_reply = cmd_out_tx.clone();
    let cmd_end_rd = cmd_end_tx.clone();
    aux_tasks.spawn(async move {
        loop {
            match read_command_packet(&mut cmd_rd).await {
                Ok((MSG_MD_INFO, payload)) => {
                    if let Some(name) = decode_md_peer_name(&payload) {
                        sink_cmd.on_peer_name(ProtocolKind::CarLife, name);
                    }
                }
                Ok((MSG_VIDEO_READY, payload)) => {
                    if let Ok([width, height, fps]) = decode_first_three_varints(&payload)
                        && (320..=4096).contains(&width)
                        && (180..=2160).contains(&height)
                        && width % 2 == 0
                        && height % 2 == 0
                        && (1..=240).contains(&fps)
                    {
                        let _ = fmt_tx.send(CarLifeFormat { width, height, fps }).await;
                    }
                }
                Ok((msg_type, _)) => {
                    if let Some(reply) = auto_command_reply(msg_type, cabin_audio)
                        && cmd_out_reply.send(reply).await.is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    let _ = cmd_end_rd.send(e).await;
                    break;
                }
            }
        }
    });
    let (video_tx, mut video_rx) = mpsc::channel(16);
    aux_tasks.spawn(async move {
        let mut video_rd = BufReader::with_capacity(64 * 1024, video_stream);
        loop {
            let item = read_video_frame_payload(&mut video_rd).await;
            let failed = item.is_err();
            if video_tx.send(item).await.is_err() || failed {
                break;
            }
        }
    });

    // Dedicated touch/key writer task so wireless TCP backpressure on `:9340` never stalls `:8240` video reads.
    let (touch_tx, mut touch_rx) = mpsc::channel::<(bool, Bytes)>(32);
    let touch_end_tx = cmd_end_tx.clone();
    aux_tasks.spawn(async move {
        while let Some((is_move, mut pkt)) = touch_rx.recv().await {
            // If multiple MOVE packets queued while TCP was busy, coalesce to the latest MOVE (never drop DOWN/UP/KEY).
            if is_move {
                let mut trailing: Option<Bytes> = None;
                while let Ok((next_move, next_pkt)) = touch_rx.try_recv() {
                    if next_move {
                        pkt = next_pkt;
                    } else {
                        trailing = Some(next_pkt);
                        break;
                    }
                }
                if let Err(e) = touch_stream.write_all(&pkt).await {
                    let _ = touch_end_tx.send(e.into()).await;
                    break;
                }
                if let Some(non_move) = trailing
                    && let Err(e) = touch_stream.write_all(&non_move).await
                {
                    let _ = touch_end_tx.send(e.into()).await;
                    break;
                }
            } else if let Err(e) = touch_stream.write_all(&pkt).await {
                let _ = touch_end_tx.send(e.into()).await;
                break;
            }
        }
    });

    let mut last_requested = requested;
    let res = loop {
        tokio::select! {
            Some(e) = cmd_end_rx.recv() => break Err(e),
            Some(next_fmt) = fmt_rx.recv() => {
                if next_fmt != active_format {
                    tracing::info!(prev = ?active_format, next = ?next_fmt, "CarLife video format updated mid-session; resetting H.264 sync");
                    active_format = next_fmt;
                    // Reset H.264 parameter-set synchronization without blindly draining `video_rx`:
                    // stale old-resolution P-frames are dropped automatically (`synchronized == false`),
                    // already-queued new SPS/PPS+IDR frames are preserved, and `:8240` errors are never swallowed.
                    annex_b = H264AnnexBInjector::new();
                    announced_format = None;
                    if cmd_out_tx
                        .send(encode_varint_message(MSG_VIDEO_START, &[]))
                        .await
                        .is_err()
                    {
                        break Err(CarLifeError::Io(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "CarLife command writer closed",
                        )));
                    }
                }
            }
            maybe_input = input_rx.recv() => {
                let Some(ev) = maybe_input else { break Ok(()); };
                match ev {
                    CarLifeInputCommand::Touch { action, primary, secondary } => {
                        let pkt = if let Some((sx, sy)) = secondary {
                            encode_varint_message(MSG_TOUCH_ACTION, &[action, primary.0, primary.1, sx, sy])
                        } else {
                            encode_varint_message(MSG_TOUCH_ACTION, &[action, primary.0, primary.1])
                        };
                        let is_move = action == 2;
                        if is_move {
                            let _ = touch_tx.try_send((true, pkt));
                        } else if touch_tx.send((false, pkt)).await.is_err() {
                            break Err(CarLifeError::Io(std::io::Error::new(
                                std::io::ErrorKind::BrokenPipe,
                                "CarLife touch writer closed",
                            )));
                        }
                    }
                    CarLifeInputCommand::NormalizedTouch(t) => {
                        if let Some((is_move, pkt)) = touch_tracker.apply(t, active_format) {
                            if is_move {
                                let _ = touch_tx.try_send((true, pkt));
                            } else if touch_tx.send((false, pkt)).await.is_err() {
                                break Err(CarLifeError::Io(std::io::Error::new(
                                    std::io::ErrorKind::BrokenPipe,
                                    "CarLife touch writer closed",
                                )));
                            }
                        }
                    }
                    CarLifeInputCommand::SetViewport { width, height } => {
                        let next_req = CarLifeFormat::for_headunit_viewport(width, height, last_requested.fps);
                        if next_req != last_requested {
                            last_requested = next_req;
                            let display = format!("{}x{}", next_req.width, next_req.height);
                            let _ = cmd_out_tx.try_send(encode_hu_info_message(&display));
                            let _ = cmd_out_tx.try_send(encode_varint_message(
                                MSG_VIDEO_INIT,
                                &[next_req.width, next_req.height, next_req.fps],
                            ));
                        }
                    }
                    CarLifeInputCommand::SemanticKey(k) => {
                        if let Some(code) = carlife_hard_key_code(k) {
                            let pkt = encode_varint_message(MSG_HARD_KEY, &[code]);
                            if touch_tx.send((false, pkt)).await.is_err() {
                                break Err(CarLifeError::Io(std::io::Error::new(
                                    std::io::ErrorKind::BrokenPipe,
                                    "CarLife touch writer closed",
                                )));
                            }
                        }
                    }
                    CarLifeInputCommand::Disconnect => break Ok(()),
                }
            }
            video_res = video_rx.recv() => {
                let Some(video_res) = video_res else {
                    break Err(CarLifeError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "CarLife video channel closed",
                    )));
                };
                let raw = match video_res {
                    Ok(Some(raw)) => raw,
                    Ok(None) => continue,
                    Err(e) => break Err(e),
                };
                if let Ok(Some((key_frame, payload))) = annex_b.process_access_unit(raw) {
                    if announced_format != Some(active_format) {
                        announced_format = Some(active_format);
                        sink.on_video_config(VideoStreamConfig {
                            protocol: ProtocolKind::CarLife,
                            codec: VideoCodecKind::H264,
                            rfc6381_codec: annex_b.codec_string().unwrap_or("avc1.64002A").to_owned(),
                            width: active_format.width,
                            height: active_format.height,
                            fps: active_format.fps,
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

            // Read HU_INFO + VIDEO_INIT
            let (t_info, p_info) = read_command_packet(&mut phone).await.unwrap();
            assert_eq!(t_info, MSG_HU_INFO);
            assert_eq!(decode_md_peer_name(&p_info).as_deref(), Some("EVUI Connect"));

            let (t2, p2) = read_command_packet(&mut phone).await.unwrap();
            assert_eq!(t2, MSG_VIDEO_INIT);
            assert_eq!(decode_first_three_varints(&p2).unwrap(), [1728, 1040, 60]);

            // Send wireless MD_INFO + MD_AUTHEN_RESPONSE + FEATURE_CONFIG_REQUEST before VIDEO_READY
            let mut md_info = BytesMut::new();
            put_pb_string(&mut md_info, 4, "Xiaomi");
            put_pb_string(&mut md_info, 14, "2509FPN0BC");
            let mut md_pkt = BytesMut::with_capacity(8 + md_info.len());
            md_pkt.put_u16(md_info.len() as u16);
            md_pkt.put_u16(0);
            md_pkt.put_u32(MSG_MD_INFO);
            md_pkt.put_slice(&md_info);
            phone.write_all(&md_pkt).await.unwrap();

            phone.write_all(&encode_varint_message(MSG_MD_AUTHEN_RESPONSE, &[1])).await.unwrap();
            let (t_auth, p_auth) = read_command_packet(&mut phone).await.unwrap();
            assert_eq!(t_auth, MSG_HU_AUTHEN_RESULT);
            assert_eq!(decode_first_three_varints(&p_auth).unwrap()[0], 1);

            phone.write_all(&encode_varint_message(MSG_FEATURE_CONFIG_REQUEST, &[])).await.unwrap();
            let (t_feat, _) = read_command_packet(&mut phone).await.unwrap();
            assert_eq!(t_feat, MSG_FEATURE_CONFIG_RESPONSE);

            // Reply VIDEO_READY (1280x720@60, typical Xiaomi CarWith negotiated size)
            phone.write_all(&encode_varint_message(MSG_VIDEO_READY, &[1280, 720, 60])).await.unwrap();
        });

        let (mut rd, mut wr) = tokio::io::split(&mut client);
        let req = CarLifeFormat::for_headunit_viewport(1730, 1040, 60);
        assert_eq!(req, CarLifeFormat { width: 1728, height: 1040, fps: 60 });
        assert_eq!(
            CarLifeFormat::for_headunit_viewport(1920, 1040, 60),
            CarLifeFormat { width: 1920, height: 1040, fps: 60 }
        );
        assert_eq!(
            CarLifeFormat::for_headunit_viewport(1180, 1040, 60),
            CarLifeFormat { width: 1184, height: 1040, fps: 60 }
        );
        assert_eq!(
            CarLifeFormat::for_headunit_viewport(800, 480, 60),
            CarLifeFormat { width: 1280, height: 720, fps: 60 }
        );
        let (fmt, peer) = negotiate_carlife_2_0_with_peer(&mut rd, &mut wr, req).await.unwrap();
        phone_task.await.unwrap();
        assert_eq!(fmt, CarLifeFormat { width: 1280, height: 720, fps: 60 });
        assert_eq!(peer.as_deref(), Some("Xiaomi 2509FPN0BC"));
        assert!(is_carlife_discovery_beacon(b"CarlifeHost"));
        assert!(is_carlife_discovery_beacon(b"CarlifeHost\0"));
        assert!(!is_carlife_discovery_beacon(b"hello"));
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

    #[test]
    fn carlife_touch_tracker_supports_two_finger_pinch_and_cancel() {
        let mut tracker = CarLifeTouchTracker::default();
        let fmt = CarLifeFormat { width: 1001, height: 1001, fps: 60 };
        let t = |phase, pointer_id, x, y| NormalizedTouch { phase, pointer_id, x, y, timestamp_ms: 0 };

        // Finger 0 down -> ACTION_DOWN (0)
        let (is_mv, p0) = tracker.apply(t(TouchPhase::Down, 0, 0.2, 0.3), fmt).unwrap();
        assert!(!is_mv);
        assert_eq!(decode_first_three_varints(&p0[8..]).unwrap(), [0, 200, 300]);

        // Finger 1 down -> ACTION_POINTER_DOWN (0x0105) with 5 fields (action, x0, y0, x1, y1)
        let (_, p1) = tracker.apply(t(TouchPhase::Down, 1, 0.8, 0.7), fmt).unwrap();
        assert_eq!(decode_first_three_varints(&p1[8..]).unwrap()[0], 5 | (1 << 8));

        // Finger 0 up while finger 1 still down -> ACTION_POINTER_UP (0x0006)
        let (_, p2) = tracker.apply(t(TouchPhase::Up, 0, 0.2, 0.3), fmt).unwrap();
        assert_eq!(decode_first_three_varints(&p2[8..]).unwrap()[0], 6);

        // Cancel remaining finger -> ACTION_CANCEL (3), NOT ACTION_UP (1)
        let (_, p3) = tracker.apply(t(TouchPhase::Cancel, 1, 0.8, 0.7), fmt).unwrap();
        assert_eq!(decode_first_three_varints(&p3[8..]).unwrap()[0], 3);
        assert!(tracker.apply(t(TouchPhase::Cancel, 1, 0.8, 0.7), fmt).is_none());
    }

    #[test]
    fn feature_config_respects_bluetooth_safe_audio_mode() {
        let bt_pkt = encode_feature_config_response(false);
        let tcp_pkt = encode_feature_config_response(true);
        // Locate AUDIO_TRANSMISSION_MODE value byte right after the string + field tag 0x10
        let find_mode = |pkt: &[u8]| -> u8 {
            let needle = b"AUDIO_TRANSMISSION_MODE";
            let pos = pkt.windows(needle.len()).position(|w| w == needle).unwrap() + needle.len();
            assert_eq!(pkt[pos], 0x10);
            pkt[pos + 1]
        };
        assert_eq!(find_mode(&bt_pkt), 1);
        assert_eq!(find_mode(&tcp_pkt), 0);
    }
}
