//! Full Async AirPlay / CarPlay RTSP/1.0 Control Server (`:7000`).
//!
//! Handles the complete real-iPhone CarPlay lifecycle:
//! - `OPTIONS`
//! - `GET /info` (Enhanced CarPlay bplist with `hidDevices`, `modes`, dual `viewAreas`, HEVC, BT passthrough/direct audio)
//! - `POST /auth-setup` (X25519 + SHA-1 AES-KEY/AES-IV + MFi SHA-256 signature + AES-128-CTR)
//! - `POST /pair-setup` (6-step SRP-6a 3072-bit + Ed25519 LTPK persistence via `PairingStore`)
//! - `POST /pair-verify` (4-step Curve25519 + Ed25519 verify + `HapControlCipher` upgrade after M4)
//! - `SETUP` Phase 1 (encrypted reverse `eventPort` with `Events-Salt`, UDP NTP `timingPort`, optional UDP `keepAlivePort`)
//! - `SETUP` Phase 2 (`type=110/111` ChaCha20-Poly1305 screen stream, `type=100/101/102` UDP RTP audio stream)
//! - `RECORD`, `PAUSE`, `POST /feedback`, `POST /command`, single-stream & full-session `TEARDOWN`.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use evui_media_bus::{
    AudioChannelRole, AudioCodecKind, AudioFrame, AudioStreamConfig, HeadunitViewportLayout,
    MicCaptureRequest, MicFrame, NormalizedTouch, PhoneCallState, ProjectionSink, ProtocolKind,
    SemanticKey, SessionLifecycle, VehicleTelemetry,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use crate::airplay_info::{EnhancedCarPlayDisplaySpec, SOURCE_VERSION, build_enhanced_airplay_info_bplist};
use crate::bplist::{PlistValue, decode_bplist, encode_bplist};
use crate::crypto::{
    AccessoryIdentity, AirPlayAudioDecryptor, AirPlayAudioEncryptor, AirPlayScreenDecryptor,
    EphemeralX25519, HapControlCipher, aes128_ctr_apply, sha1,
};
use crate::hid_events::{
    CarPlayTouchTracker, build_force_keyframe_command, build_hid_touch_command,
    build_night_mode_command, build_semantic_key_commands, build_view_area_command,
    wrap_event_rtsp_command,
};
use crate::mfi::MfiAuthenticator;
use crate::pairing::{PairSetupState, PairVerifyState, PairingStore};
use crate::vehicle_telemetry::{CarPlayGpsMode, IAP2_PROJECTION_CLIENT_UUID, run_iap2_projection_tunnel};
use crate::video_stream::run_airplay_screen_stream;

pub const DEFAULT_AIRPLAY_RTSP_PORT: u16 = 7000;

#[derive(Debug, Error)]
pub enum RtspError {
    #[error("RTSP I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed RTSP request header")]
    MalformedRequest,
    #[error("control cipher error: {0}")]
    Cipher(#[from] crate::crypto::CryptoError),
}

#[derive(Clone, Debug)]
pub enum CarPlaySessionCommand {
    Touch(NormalizedTouch),
    Key(SemanticKey),
    SetLayout(HeadunitViewportLayout),
    SetDarkMode(bool),
    MicFrame(MicFrame),
    RequestKeyFrame,
    Disconnect,
}

#[derive(Clone)]
pub struct CarPlayRtspOptions {
    pub pairings: PairingStore,
    pub mfi: Option<Arc<dyn MfiAuthenticator>>,
    /// When set (e.g. `7001..=7019` on Tesla SoftAP), dynamic TCP/UDP ports are bound inside this firewall-allowed range.
    pub port_range: Option<RangeInclusive<u16>>,
    /// Enforce known controller check during `/pair-verify` whenever `pairings` is non-empty.
    pub require_paired_controller: bool,
    /// Optional live vehicle telemetry channel for CarPlay `type=130` iAP2 projection tunnel.
    pub telemetry: Option<watch::Receiver<VehicleTelemetry>>,
    /// Live configurable CarPlay GPS forwarding / China GCJ-02 calibration mode.
    pub gps_mode: Option<watch::Receiver<CarPlayGpsMode>>,
}

impl Default for CarPlayRtspOptions {
    fn default() -> Self {
        Self {
            pairings: PairingStore::in_memory(),
            mfi: None,
            port_range: None,
            require_paired_controller: false,
            telemetry: None,
            gps_mode: None,
        }
    }
}

#[derive(Debug)]
pub struct ParsedRtspRequest {
    pub method: String,
    pub path: String,
    pub cseq: String,
    pub body: Bytes,
}

/// Try extracting one complete RTSP/HTTP request or response from `buf`.
pub fn try_parse_rtsp_request(buf: &mut BytesMut) -> Result<Option<ParsedRtspRequest>, RtspError> {
    while buf.len() >= 2 && &buf[..2] == b"\r\n" {
        buf.advance(2);
    }
    let Some(hdr_end) = find_double_crlf(buf) else {
        if buf.len() > 64 * 1024 {
            return Err(RtspError::MalformedRequest);
        }
        return Ok(None);
    };

    let hdr_str = std::str::from_utf8(&buf[..hdr_end]).map_err(|_| RtspError::MalformedRequest)?;
    let mut lines = hdr_str.split("\r\n");
    let req_line = lines.next().ok_or(RtspError::MalformedRequest)?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or(RtspError::MalformedRequest)?.to_owned();
    let raw_uri = parts.next().ok_or(RtspError::MalformedRequest)?;
    let path = extract_uri_path(raw_uri).to_owned();

    let mut cseq = "0".to_owned();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("CSeq") {
                cseq = val.to_owned();
            } else if key.eq_ignore_ascii_case("Content-Length") {
                content_len = val.parse::<usize>().map_err(|_| RtspError::MalformedRequest)?;
                if content_len > 2 * 1024 * 1024 {
                    return Err(RtspError::MalformedRequest);
                }
            }
        }
    }

    let total_needed = hdr_end + 4 + content_len;
    if buf.len() < total_needed {
        return Ok(None);
    }

    buf.advance(hdr_end + 4);
    let body = buf.split_to(content_len).freeze();
    Ok(Some(ParsedRtspRequest {
        method,
        path,
        cseq,
        body,
    }))
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn extract_uri_path(uri: &str) -> &str {
    if let Some(after_scheme) = uri.split_once("://").map(|(_, r)| r) {
        if let Some(slash) = after_scheme.find('/') {
            return &after_scheme[slash..];
        }
        return "/";
    }
    uri
}

fn build_rtsp_response(
    status: &str,
    cseq: &str,
    content_type: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Bytes {
    let mut head = format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\nServer: AirTunes/{SOURCE_VERSION}\r\n");
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut out = BytesMut::with_capacity(head.len() + body.len());
    out.put_slice(head.as_bytes());
    out.put_slice(body);
    out.freeze()
}

fn dict_find<'a>(entries: &'a [(String, PlistValue)], key: &str) -> Option<&'a PlistValue> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn plist_u64(v: Option<&PlistValue>) -> Option<u64> {
    match v {
        Some(PlistValue::Uint(n)) => Some(*n),
        Some(PlistValue::Int(n)) if *n >= 0 => Some(*n as u64),
        _ => None,
    }
}

/// Read an unsigned 64-bit identifier (e.g. `streamConnectionID`, `seed`), accepting negative two's-complement
/// bit patterns if a peer encodes values with bit 63 set as 8-byte `0x13` instead of 16-byte `0x14`.
fn plist_u64_id(v: Option<&PlistValue>) -> Option<u64> {
    match v {
        Some(PlistValue::Uint(n)) => Some(*n),
        Some(PlistValue::Int(n)) => Some(*n as u64),
        _ => None,
    }
}

fn plist_i64(v: Option<&PlistValue>) -> Option<i64> {
    match v {
        Some(PlistValue::Int(n)) => Some(*n),
        Some(PlistValue::Uint(n)) if *n <= i64::MAX as u64 => Some(*n as i64),
        _ => None,
    }
}

fn plist_f64(v: Option<&PlistValue>) -> Option<f64> {
    match v {
        Some(PlistValue::Real(f)) if f.is_finite() => Some(*f),
        Some(PlistValue::Uint(n)) => Some(*n as f64),
        Some(PlistValue::Int(n)) => Some(*n as f64),
        _ => None,
    }
}

fn plist_bool(v: Option<&PlistValue>) -> bool {
    matches!(v, Some(PlistValue::Bool(true)))
}

/// Tracks CarPlay resource ownership & app states for `POST /command` `changeModes` negotiation.
#[derive(Clone, Debug)]
struct CarPlayModeState {
    /// Owner entity for `resourceID = 1` (Screen): `1` = Controller (iPhone), `2` = Accessory (Car).
    screen_entity: u64,
    /// Owner entity for `resourceID = 2` (MainAudio): `1` = Controller (iPhone), `2` = Accessory (Car).
    main_audio_entity: u64,
    /// `appStateID = 1` (`speechMode`): `-1` = None, `1` = Speaking, `2` = Recognizing.
    speech_mode: i64,
    speech_entity: u64,
    /// `appStateID = 2` (`phoneCall`).
    phone_call: bool,
    /// `appStateID = 3` (`turnByTurn`).
    turn_by_turn: bool,
}

impl Default for CarPlayModeState {
    fn default() -> Self {
        Self {
            screen_entity: 1,
            main_audio_entity: 1,
            speech_mode: -1,
            speech_entity: 1,
            phone_call: false,
            turn_by_turn: false,
        }
    }
}

impl CarPlayModeState {
    /// Apply a `changeModes` command `params` dictionary and return whether `phoneCall` changed.
    fn apply_change_modes(&mut self, params: &[(String, PlistValue)]) -> Option<bool> {
        let prev_phone = self.phone_call;
        if let Some(PlistValue::Array(resources)) = dict_find(params, "resources") {
            for r in resources {
                let PlistValue::Dict(d) = r else { continue };
                let Some(rid) = plist_u64(dict_find(d, "resourceID")) else { continue };
                let transfer = plist_u64(dict_find(d, "transferType")).unwrap_or(1);
                // transferType 1 = Take, 2 = Untake, 3 = Borrow, 4 = Unborrow.
                let new_entity = match transfer {
                    1 | 3 => 1, // Controller (iPhone) owns or borrows resource
                    2 | 4 => 2, // Returned to Accessory (Car)
                    _ => continue,
                };
                match rid {
                    1 => self.screen_entity = new_entity,
                    2 => self.main_audio_entity = new_entity,
                    _ => {}
                }
            }
        }
        if let Some(PlistValue::Array(states)) = dict_find(params, "appStates") {
            for st in states {
                let PlistValue::Dict(d) = st else { continue };
                let Some(sid) = plist_u64(dict_find(d, "appStateID")) else { continue };
                match sid {
                    1 => {
                        if let Some(sm) = plist_i64(dict_find(d, "speechMode")) {
                            self.speech_mode = sm;
                            self.speech_entity = if sm > 0 { 1 } else { 2 };
                        } else if let Some(PlistValue::Bool(b)) = dict_find(d, "state") {
                            self.speech_mode = if *b { 1 } else { -1 };
                            self.speech_entity = if *b { 1 } else { 2 };
                        }
                    }
                    2 => {
                        if let Some(PlistValue::Bool(b)) = dict_find(d, "state") {
                            self.phone_call = *b;
                        }
                    }
                    3 => {
                        if let Some(PlistValue::Bool(b)) = dict_find(d, "state") {
                            self.turn_by_turn = *b;
                        }
                    }
                    _ => {}
                }
            }
        }
        (self.phone_call != prev_phone).then_some(self.phone_call)
    }

    fn to_modes_plist(&self) -> PlistValue {
        PlistValue::Dict(vec![
            (
                "resources".into(),
                PlistValue::Array(vec![
                    PlistValue::Dict(vec![
                        ("resourceID".into(), PlistValue::Uint(1)),
                        ("entity".into(), PlistValue::Uint(self.screen_entity)),
                    ]),
                    PlistValue::Dict(vec![
                        ("resourceID".into(), PlistValue::Uint(2)),
                        ("entity".into(), PlistValue::Uint(self.main_audio_entity)),
                    ]),
                ]),
            ),
            (
                "appStates".into(),
                PlistValue::Array(vec![
                    PlistValue::Dict(vec![
                        ("appStateID".into(), PlistValue::Uint(1)),
                        ("entity".into(), PlistValue::Uint(self.speech_entity)),
                        ("speechMode".into(), PlistValue::Int(self.speech_mode)),
                    ]),
                    PlistValue::Dict(vec![
                        ("appStateID".into(), PlistValue::Uint(2)),
                        ("entity".into(), PlistValue::Uint(if self.phone_call { 1 } else { 2 })),
                        ("state".into(), PlistValue::Bool(self.phone_call)),
                    ]),
                    PlistValue::Dict(vec![
                        ("appStateID".into(), PlistValue::Uint(3)),
                        ("entity".into(), PlistValue::Uint(if self.turn_by_turn { 1 } else { 2 })),
                        ("state".into(), PlistValue::Bool(self.turn_by_turn)),
                    ]),
                ]),
            ),
        ])
    }
}

/// Tracks authoritative iAP2 `CallStateUpdates` (`0 = None`, `1 = Ringing`, `2 = Active`) so RTSP
/// boolean-only `changeModes(phoneCall=true)` never overwrites `PhoneCallState::Ringing` with `Active`.
struct Iap2CallStateTrackerSink {
    inner: Arc<dyn ProjectionSink>,
    call_state: Arc<AtomicU8>,
}

impl ProjectionSink for Iap2CallStateTrackerSink {
    fn on_lifecycle(&self, protocol: ProtocolKind, state: SessionLifecycle) {
        self.inner.on_lifecycle(protocol, state);
    }
    fn on_video_config(&self, config: evui_media_bus::VideoStreamConfig) {
        self.inner.on_video_config(config);
    }
    fn on_video_frame(&self, frame: evui_media_bus::EncodedVideoFrame) {
        self.inner.on_video_frame(frame);
    }
    fn on_audio_config(&self, config: AudioStreamConfig) {
        self.inner.on_audio_config(config);
    }
    fn on_audio_frame(&self, frame: AudioFrame) {
        self.inner.on_audio_frame(frame);
    }
    fn on_notice(&self, protocol: ProtocolKind, notice: Option<String>) {
        self.inner.on_notice(protocol, notice);
    }
    fn on_phone_muted(&self, protocol: ProtocolKind, muted: bool) {
        self.inner.on_phone_muted(protocol, muted);
    }
    fn on_editor(&self, protocol: ProtocolKind, editor: Option<evui_media_bus::TextEditor>) {
        self.inner.on_editor(protocol, editor);
    }
    fn on_speech(&self, protocol: ProtocolKind, speech: evui_media_bus::Speech) {
        self.inner.on_speech(protocol, speech);
    }
    fn on_link(&self, protocol: ProtocolKind, health: evui_media_bus::LinkHealth) {
        self.inner.on_link(protocol, health);
    }
    fn playback(&self) -> Option<evui_media_bus::Playback> {
        self.inner.playback()
    }
    fn on_request_home(&self, protocol: ProtocolKind) {
        self.inner.on_request_home(protocol);
    }
    fn on_mic_control(&self, protocol: ProtocolKind, req: Option<MicCaptureRequest>) {
        self.inner.on_mic_control(protocol, req);
    }
    fn on_phone_call_state(&self, protocol: ProtocolKind, state: PhoneCallState) {
        let code = match state {
            PhoneCallState::None => 0,
            PhoneCallState::Ringing => 1,
            PhoneCallState::Active => 2,
        };
        self.call_state.store(code, Ordering::Release);
        self.inner.on_phone_call_state(protocol, state);
    }
    fn on_audio_duck(&self, protocol: ProtocolKind, gain_pct: u8, ramp_ms: u16) {
        self.inner.on_audio_duck(protocol, gain_pct, ramp_ms);
    }
    fn on_audio_flush(&self, protocol: ProtocolKind) {
        self.inner.on_audio_flush(protocol);
    }
    fn on_peer_name(&self, protocol: ProtocolKind, name: String) {
        self.inner.on_peer_name(protocol, name);
    }
    fn on_route_guidance(&self, protocol: ProtocolKind, guidance: Option<evui_media_bus::RouteGuidanceSnapshot>) {
        self.inner.on_route_guidance(protocol, guidance);
    }
    fn on_now_playing(&self, protocol: ProtocolKind, now_playing: Option<evui_media_bus::NowPlayingSnapshot>) {
        self.inner.on_now_playing(protocol, now_playing);
    }
}

/// Handle a `POST /command` payload (`changeModes`, `duckAudio`, `unduckAudio`, `requestUI`, `forceKeyFrame`).
fn handle_post_command(
    body: &[u8],
    mode_state: &mut CarPlayModeState,
    event_tx: &mpsc::Sender<PlistValue>,
    sink: &Arc<dyn ProjectionSink>,
    iap2_call_state: &AtomicU8,
) -> Option<Bytes> {
    let Ok(PlistValue::Dict(ref d)) = decode_bplist(body) else {
        return None;
    };
    let Some(PlistValue::String(t)) = dict_find(d, "type") else {
        return None;
    };
    let params = match dict_find(d, "params") {
        Some(PlistValue::Dict(p)) => Some(p.as_slice()),
        _ => None,
    };
    match t.as_str() {
        "forceKeyFrame" => {
            let _ = event_tx.try_send(build_force_keyframe_command());
            None
        }
        "requestUI" => {
            sink.on_request_home(ProtocolKind::CarPlay);
            None
        }
        "changeModes" => {
            if let Some(p) = params
                && let Some(in_call) = mode_state.apply_change_modes(p)
            {
                // Preserve authoritative iAP2 `Ringing` state so steering-wheel Answer isn't flipped to Hangup!
                if !in_call {
                    iap2_call_state.store(0, Ordering::Release);
                    sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::None);
                } else if iap2_call_state.load(Ordering::Acquire) != 1 {
                    sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::Active);
                }
            }
            Some(encode_bplist(&PlistValue::Dict(vec![
                ("status".into(), PlistValue::Int(0)),
                ("modes".into(), mode_state.to_modes_plist()),
            ])))
        }
        "duckAudio" => {
            let ramp_ms = params
                .and_then(|p| plist_u64(dict_find(p, "durationMs")))
                .unwrap_or(250)
                .clamp(20, 3000) as u16;
            let vol = params
                .and_then(|p| plist_f64(dict_find(p, "volume")))
                .unwrap_or(0.22);
            let gain_pct = if vol <= 1.0 {
                (vol * 100.0).round() as i64
            } else {
                vol.round() as i64
            }
            .clamp(5, 80) as u8;
            sink.on_audio_duck(ProtocolKind::CarPlay, gain_pct, ramp_ms);
            None
        }
        "unduckAudio" => {
            let ramp_ms = params
                .and_then(|p| plist_u64(dict_find(p, "durationMs")))
                .unwrap_or(350)
                .clamp(20, 3000) as u16;
            sink.on_audio_duck(ProtocolKind::CarPlay, 100, ramp_ms);
            None
        }
        "disableBluetooth" => None,
        _ => None,
    }
}

async fn bind_tcp_in_range(bind_ip: IpAddr, range: Option<&RangeInclusive<u16>>) -> std::io::Result<TcpListener> {
    if let Some(r) = range {
        for port in r.clone() {
            if let Ok(listener) = TcpListener::bind(SocketAddr::new(bind_ip, port)).await {
                return Ok(listener);
            }
        }
    }
    TcpListener::bind(SocketAddr::new(bind_ip, 0)).await
}

async fn bind_udp_in_range(bind_ip: IpAddr, range: Option<&RangeInclusive<u16>>) -> std::io::Result<UdpSocket> {
    if let Some(r) = range {
        for port in r.clone() {
            if let Ok(sock) = UdpSocket::bind(SocketAddr::new(bind_ip, port)).await {
                return Ok(sock);
            }
        }
    }
    UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await
}

fn ntp_now_u64() -> u64 {
    let dur = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let sec = dur.as_secs() + 2_208_988_800;
    let frac = ((u64::from(dur.subsec_nanos())) << 32) / 1_000_000_000;
    (sec << 32) | frac
}

fn parse_audio_format(bits: u64) -> (AudioCodecKind, u32, u8) {
    const OPUS_48: u64 = 0x4000_0000;
    const OPUS_24: u64 = 0x2000_0000;
    const OPUS_16: u64 = 0x1000_0000;
    const AAC_48: u64 = 0x0080_0000;
    const AAC_44: u64 = 0x0040_0000;
    if (bits & OPUS_48) != 0 {
        return (AudioCodecKind::Opus, 48_000, 1);
    }
    if (bits & OPUS_24) != 0 {
        return (AudioCodecKind::Opus, 24_000, 1);
    }
    if (bits & OPUS_16) != 0 {
        return (AudioCodecKind::Opus, 16_000, 1);
    }
    if (bits & AAC_48) != 0 {
        return (AudioCodecKind::AacLc, 48_000, 2);
    }
    if (bits & AAC_44) != 0 {
        return (AudioCodecKind::AacLc, 44_100, 2);
    }
    for (mask, rate, ch) in [
        (0x8000u64, 48_000u32, 2u8),
        (0x4000, 48_000, 1),
        (0x0800, 44_100, 2),
        (0x0400, 44_100, 1),
        (0x0200, 32_000, 2),
        (0x0100, 32_000, 1),
        (0x0080, 24_000, 2),
        (0x0040, 24_000, 1),
        (0x0020, 16_000, 2),
        (0x0010, 16_000, 1),
        (0x0008, 8_000, 2),
        (0x0004, 8_000, 1),
    ] {
        if (bits & mask) != 0 {
            return (AudioCodecKind::PcmS16Le, rate, ch);
        }
    }
    (AudioCodecKind::PcmS16Le, 48_000, 2)
}

fn parse_stream_audio_format(st_entries: &[(String, PlistValue)], default_bits: u64) -> (AudioCodecKind, u32, u8) {
    if let Some(bits) = plist_u64(dict_find(st_entries, "audioFormat")).filter(|&b| b != 0) {
        return parse_audio_format(bits);
    }
    if let Some(ct) = plist_u64(dict_find(st_entries, "ct")) {
        let sr = plist_u64(dict_find(st_entries, "sr"))
            .or_else(|| plist_u64(dict_find(st_entries, "sampleRate")))
            .filter(|&r| (8_000..=96_000).contains(&r))
            .map_or(44_100, |r| r as u32);
        let ch = plist_u64(dict_find(st_entries, "ch"))
            .or_else(|| plist_u64(dict_find(st_entries, "channels")))
            .filter(|&c| (1..=2).contains(&c))
            .map_or(2, |c| c as u8);
        let codec = match ct {
            4 | 8 => AudioCodecKind::AacLc,
            16 | 32 => AudioCodecKind::Opus,
            _ => AudioCodecKind::PcmS16Le,
        };
        return (codec, sr, ch);
    }
    parse_audio_format(default_bits)
}

fn handle_auth_setup(body: &[u8], mfi: Option<&dyn MfiAuthenticator>) -> Result<Bytes, ()> {
    // Request: [version:1 == 1][phone_x25519_pub:32]
    if body.len() != 33 || body[0] != 1 {
        return Err(());
    }
    let mfi = mfi.ok_or(())?;
    let phone_pub = &body[1..33];

    let eph = EphemeralX25519::generate().map_err(|_| ())?;
    let shared = eph.diffie_hellman(phone_pub).map_err(|_| ())?;

    let derive16 = |label: &[u8]| -> [u8; 16] {
        let mut inp = Vec::with_capacity(label.len() + 32);
        inp.extend_from_slice(label);
        inp.extend_from_slice(&shared);
        let h = sha1(&inp);
        h[..16].try_into().unwrap()
    };
    let aes_key = derive16(b"AES-KEY");
    let aes_iv = derive16(b"AES-IV");

    // digest = SHA256(our_x25519_pub || phone_x25519_pub)
    let mut di = Sha256::new();
    di.update(eph.public);
    di.update(phone_pub);
    let digest: [u8; 32] = di.finalize().into();

    let cert = mfi.certificate_der().map_err(|_| ())?;
    let mut sig = mfi.sign_digest(&digest).map_err(|_| ())?;
    aes128_ctr_apply(&aes_key, &aes_iv, &mut sig);

    // Response: our_pub(32) || BE32(cert_len) || cert || BE32(sig_len) || AES-128-CTR(sig)
    let mut out = BytesMut::with_capacity(32 + 4 + cert.len() + 4 + sig.len());
    out.put_slice(&eph.public);
    out.put_u32(cert.len() as u32);
    out.put_slice(&cert);
    out.put_u32(sig.len() as u32);
    out.put_slice(&sig);
    Ok(out.freeze())
}

/// RAII wrapper guaranteeing spawned child tasks are aborted even if the parent RTSP session is aborted.
struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Ensures stop flag, cabin mic, ducking gain, and session lifecycle always reset on any exit or Tokio abort.
struct SessionCleanupGuard {
    stop_flag: Arc<AtomicBool>,
    had_mic: Arc<AtomicBool>,
    sink: Arc<dyn ProjectionSink>,
}

impl Drop for SessionCleanupGuard {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if self.had_mic.swap(false, Ordering::AcqRel) {
            self.sink.on_mic_control(ProtocolKind::CarPlay, None);
        }
        self.sink.on_audio_duck(ProtocolKind::CarPlay, 100, 100);
        self.sink.on_lifecycle(ProtocolKind::CarPlay, SessionLifecycle::Stopped);
    }
}

struct ActiveStream {
    stream_type: u64,
    scid: u64,
    sample_rate: u32,
    has_mic: bool,
    last_sample: Arc<AtomicU64>,
    last_ntp: Arc<AtomicU64>,
    _task: AbortOnDrop,
}

struct MicUplinkState {
    scid: u64,
    sock: Arc<UdpSocket>,
    peer: SocketAddr,
    encryptor: AirPlayAudioEncryptor,
}

/// 16-bit extended RTP sequence reorder buffer (max jitter window 8 packets ≈ 170 ms).
#[derive(Default)]
struct RtpJitterReorderBuffer {
    initialized: bool,
    next_seq: i64,
    last_raw: u16,
    last_ext: i64,
    pending: BTreeMap<i64, (u32, Vec<u8>)>,
}

impl RtpJitterReorderBuffer {
    const MAX_JITTER: usize = 8;

    fn push(&mut self, seq: u16, sample: u32, payload: Vec<u8>) -> Vec<(u16, u32, Vec<u8>)> {
        if !self.initialized {
            self.initialized = true;
            self.next_seq = i64::from(seq);
            self.last_raw = seq;
            self.last_ext = i64::from(seq);
        } else {
            let delta = seq.wrapping_sub(self.last_raw) as i16;
            self.last_ext += i64::from(delta);
            self.last_raw = seq;
        }
        if self.last_ext < self.next_seq {
            return Vec::new();
        }
        self.pending.insert(self.last_ext, (sample, payload));
        let mut ready = Vec::new();
        while let Some(&first_key) = self.pending.keys().next() {
            if first_key == self.next_seq || self.pending.len() > Self::MAX_JITTER {
                if let Some((s, data)) = self.pending.remove(&first_key) {
                    ready.push((first_key as u16, s, data));
                    self.next_seq = first_key + 1;
                }
            } else {
                break;
            }
        }
        ready
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Flush all buffered out-of-order packets after a short idle gap (prevents clipping navigation prompt tails).
    fn flush_all(&mut self) -> Vec<(u16, u32, Vec<u8>)> {
        let mut ready = Vec::with_capacity(self.pending.len());
        while let Some((k, (s, data))) = self.pending.pop_first() {
            ready.push((k as u16, s, data));
            self.next_seq = k + 1;
        }
        ready
    }
}

fn parse_mic_uplink_format(fmt_bits: u64, spf_opt: Option<u64>) -> Option<MicCaptureRequest> {
    let opus = fmt_bits >= 0x1000_0000;
    let rate = match fmt_bits {
        0x0004 => 8_000,
        0x0010 | 0x1000_0000 => 16_000,
        0x0040 | 0x2000_0000 => 24_000,
        0x0100 => 32_000,
        0x4000 | 0x4000_0000 => 48_000,
        _ => return None,
    };
    let spf = spf_opt.unwrap_or_else(|| u64::from(rate) / if opus { 50 } else { 100 });
    if spf == 0 || spf > 2880 || (!opus && spf > 1024) {
        return None;
    }
    Some(MicCaptureRequest {
        sample_rate: rate,
        samples_per_frame: spf as u16,
        opus,
    })
}

fn audio_role_for_stream(st_type: u64, audio_type: Option<&str>) -> AudioChannelRole {
    if st_type == 101 {
        return AudioChannelRole::NavigationTts;
    }
    match audio_type {
        Some("alert") | Some("speechRecognition") => AudioChannelRole::VoicePrompt,
        Some("telephony") => AudioChannelRole::Telephony,
        _ => AudioChannelRole::Media,
    }
}

/// Handle one connected iPhone AirPlay/CarPlay RTSP control session (`:7000`).
pub async fn run_carplay_rtsp_session(
    stream: TcpStream,
    bind_ip: IpAddr,
    identity: AccessoryIdentity,
    display_spec: EnhancedCarPlayDisplaySpec,
    sink: Arc<dyn ProjectionSink>,
    cmd_rx: mpsc::Receiver<CarPlaySessionCommand>,
) -> Result<(), RtspError> {
    run_carplay_rtsp_session_with_options(
        stream,
        bind_ip,
        identity,
        display_spec,
        CarPlayRtspOptions::default(),
        sink,
        cmd_rx,
    )
    .await
}

#[cfg(unix)]
fn enable_tcp_keepalive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            (&raw const one).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        #[cfg(target_os = "linux")]
        {
            let idle: libc::c_int = 10;
            let intvl: libc::c_int = 3;
            let cnt: libc::c_int = 3;
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPIDLE,
                (&raw const idle).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPINTVL,
                (&raw const intvl).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPCNT,
                (&raw const cnt).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

#[cfg(not(unix))]
fn enable_tcp_keepalive(_stream: &TcpStream) {}

/// Maximum silence allowed on the CarPlay RTSP control socket after SETUP completes (iOS sends `/feedback` ~every 2s).
const RTSP_FEEDBACK_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum silence allowed during initial pre-SETUP handshake.
const RTSP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(45);

pub async fn run_carplay_rtsp_session_with_options(
    mut stream: TcpStream,
    bind_ip: IpAddr,
    identity: AccessoryIdentity,
    mut display_spec: EnhancedCarPlayDisplaySpec,
    options: CarPlayRtspOptions,
    sink: Arc<dyn ProjectionSink>,
    mut cmd_rx: mpsc::Receiver<CarPlaySessionCommand>,
) -> Result<(), RtspError> {
    let peer_ip = stream.peer_addr().map(|a| a.ip()).unwrap_or(bind_ip);
    let _ = stream.set_nodelay(true);
    enable_tcp_keepalive(&stream);
    display_spec.device_id = identity.device_id.clone();
    display_spec.pi = identity.accessory_id.clone();
    display_spec.pk_hex = Some(identity.public_key_hex());
    sink.on_lifecycle(ProtocolKind::CarPlay, SessionLifecycle::Connecting);

    let mut pair_setup = PairSetupState::new(identity.clone());
    let mut verifier = PairVerifyState::new(identity);
    let mut shared_secret: Option<[u8; 32]> = None;
    let mut cipher: Option<HapControlCipher> = None;
    let mut plain_rx = BytesMut::with_capacity(8192);
    let mut raw_buf = [0u8; 4096];

    let (event_tx, event_rx_initial) = mpsc::channel::<PlistValue>(128);
    let mut event_rx_slot = Some(event_rx_initial);
    let mut _event_task: Option<AbortOnDrop> = None;
    let mut _ntp_task: Option<AbortOnDrop> = None;
    let mut _keepalive_task: Option<AbortOnDrop> = None;
    let mut active_streams: Vec<ActiveStream> = Vec::new();
    let mut mic_uplink: Option<MicUplinkState> = None;
    let mut mode_state = CarPlayModeState::default();
    let iap2_call_state = Arc::new(AtomicU8::new(0));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let had_mic = Arc::new(AtomicBool::new(false));
    let _cleanup_guard = SessionCleanupGuard {
        stop_flag: stop_flag.clone(),
        had_mic: had_mic.clone(),
        sink: sink.clone(),
    };
    let (init_w, init_h) = display_spec
        .initial_layout
        .dimensions()
        .unwrap_or((display_spec.width, display_spec.height));
    let mut touch_tracker = CarPlayTouchTracker::new(init_w as u16, init_h as u16);
    let mut last_peer_activity = Instant::now();
    let mut setup_established = false;
    let mut idle_check = tokio::time::interval(Duration::from_secs(5));
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    idle_check.tick().await;

    let res = 'session: loop {
        tokio::select! {
            _ = idle_check.tick() => {
                let limit = if setup_established { RTSP_FEEDBACK_TIMEOUT } else { RTSP_HANDSHAKE_TIMEOUT };
                if last_peer_activity.elapsed() >= limit {
                    tracing::warn!(
                        elapsed_s = last_peer_activity.elapsed().as_secs(),
                        setup_established,
                        "CarPlay RTSP peer timed out (missing /feedback or half-open TCP); closing stale session"
                    );
                    break Err(RtspError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "CarPlay RTSP peer timed out",
                    )));
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else { break Ok(()); };
                match cmd {
                    CarPlaySessionCommand::Touch(t) => {
                        let report = touch_tracker.apply_touch(t);
                        let _ = event_tx.try_send(build_hid_touch_command(&report));
                    }
                    CarPlaySessionCommand::Key(k) => {
                        for ev in build_semantic_key_commands(k) {
                            let _ = event_tx.try_send(ev);
                        }
                    }
                    CarPlaySessionCommand::SetLayout(layout) => {
                        if let Some((w, h)) = layout.dimensions() {
                            touch_tracker.set_viewport(w as u16, h as u16);
                        }
                        if let Some(ev) = build_view_area_command(layout) {
                            let _ = event_tx.try_send(ev);
                        }
                    }
                    CarPlaySessionCommand::SetDarkMode(dark) => {
                        let _ = event_tx.try_send(build_night_mode_command(dark));
                    }
                    CarPlaySessionCommand::MicFrame(frame) => {
                        if let Some(mic) = mic_uplink.as_mut() {
                            let pkt = mic.encryptor.encrypt_frame(u32::from(frame.samples), &frame.payload);
                            let _ = mic.sock.try_send_to(&pkt, mic.peer);
                        }
                    }
                    CarPlaySessionCommand::RequestKeyFrame => {
                        let _ = event_tx.try_send(build_force_keyframe_command());
                    }
                    CarPlaySessionCommand::Disconnect => break Ok(()),
                }
            }
            n_res = stream.read(&mut raw_buf) => {
                let n = match n_res {
                    Ok(n) => n,
                    Err(e) => break Err(e.into()),
                };
                if n == 0 {
                    break Ok(());
                }
                last_peer_activity = Instant::now();
                if let Some(c) = cipher.as_mut() {
                    let opened = match c.feed_ciphertext(&raw_buf[..n]) {
                        Ok(o) => o,
                        Err(e) => break Err(e.into()),
                    };
                    plain_rx.extend_from_slice(&opened);
                } else {
                    plain_rx.extend_from_slice(&raw_buf[..n]);
                }

                let mut end_session = false;
                while let Some(req) = match try_parse_rtsp_request(&mut plain_rx) {
                    Ok(r) => r,
                    Err(e) => break 'session Err(e),
                } {
                    let mut arm_cipher_after_reply: Option<[u8; 32]> = None;

                    let resp = match (req.method.as_str(), req.path.as_str()) {
                        ("OPTIONS", _) => build_rtsp_response(
                            "200 OK",
                            &req.cseq,
                            None,
                            &[(
                                "Public",
                                "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER, POST, GET",
                            )],
                            &[],
                        ),
                        ("GET", p) if p.ends_with("/info") => {
                            let info = build_enhanced_airplay_info_bplist(&display_spec);
                            build_rtsp_response("200 OK", &req.cseq, Some("application/x-apple-binary-plist"), &[], &info)
                        }
                        ("POST", p) if p.ends_with("/auth-setup") => {
                            match handle_auth_setup(&req.body, options.mfi.as_deref()) {
                                Ok(body) => build_rtsp_response("200 OK", &req.cseq, Some("application/octet-stream"), &[], &body),
                                Err(()) => {
                                    tracing::warn!("CarPlay /auth-setup rejected (MFi unavailable or invalid request)");
                                    build_rtsp_response("400 Bad Request", &req.cseq, None, &[], &[])
                                }
                            }
                        }
                        ("POST", p) if p.ends_with("/pair-setup") => {
                            sink.on_lifecycle(ProtocolKind::CarPlay, SessionLifecycle::Pairing);
                            match pair_setup.handle_pair_setup(&req.body, &options.pairings) {
                                Ok(tlv_out) => build_rtsp_response("200 OK", &req.cseq, Some("application/pairing+tlv8"), &[], &tlv_out),
                                Err(_) => build_rtsp_response("400 Bad Request", &req.cseq, None, &[], &[]),
                            }
                        }
                        ("POST", p) if p.ends_with("/pair-verify") => {
                            let enforce = options.require_paired_controller;
                            match verifier.handle_pair_verify_checked(&req.body, enforce, |id| options.pairings.lookup(id)) {
                                Ok(tlv_out) => {
                                    if let Some(sec) = verifier.take_completed_shared_secret() {
                                        shared_secret = Some(sec);
                                        arm_cipher_after_reply = Some(sec);
                                    }
                                    build_rtsp_response("200 OK", &req.cseq, Some("application/pairing+tlv8"), &[], &tlv_out)
                                }
                                Err(_) => build_rtsp_response("470 Connection Authorization Required", &req.cseq, None, &[], &[]),
                            }
                        }
                        ("SETUP", _) => {
                            let parsed = if req.body.is_empty() {
                                None
                            } else {
                                match decode_bplist(&req.body) {
                                    Ok(v) => Some(v),
                                    Err(e) => {
                                        tracing::warn!(%e, len = req.body.len(), "failed to decode CarPlay SETUP bplist");
                                        let resp = build_rtsp_response("400 Bad Request", &req.cseq, None, &[], &[]);
                                        let wire_out = if let Some(c) = cipher.as_mut() {
                                            c.encrypt_bytes(&resp)
                                        } else {
                                            resp
                                        };
                                        if let Err(io_e) = stream.write_all(&wire_out).await {
                                            break 'session Err(io_e.into());
                                        }
                                        if let Err(io_e) = stream.flush().await {
                                            break 'session Err(io_e.into());
                                        }
                                        continue;
                                    }
                                }
                            };
                            if let Some(PlistValue::Dict(ref entries)) = parsed
                                && let Some(PlistValue::Array(streams)) = dict_find(entries, "streams")
                            {
                                // Phase 2 SETUP: media stream allocations
                                setup_established = true;
                                let mut reply_streams = Vec::new();
                                for st in streams {
                                    let PlistValue::Dict(st_entries) = st else { continue };
                                    let Some(st_type) = plist_u64(dict_find(st_entries, "type")) else { continue };
                                    let conn_id = plist_u64_id(dict_find(st_entries, "streamConnectionID")).unwrap_or(0);

                                    if st_type == 110 || st_type == 111 {
                                        let Ok(v_listener) = bind_tcp_in_range(bind_ip, options.port_range.as_ref()).await else {
                                            continue;
                                        };
                                        let Ok(v_addr) = v_listener.local_addr() else { continue };
                                        let dec = shared_secret.map(|sec| AirPlayScreenDecryptor::new(&sec, conn_id));
                                        let sink_v = sink.clone();
                                        let init_dims = (display_spec.width, display_spec.height);
                                        let kf_tx = event_tx.clone();
                                        let kf_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                                            let _ = kf_tx.try_send(build_force_keyframe_command());
                                        });
                                        let handle = tokio::spawn(async move {
                                            if let Ok((v_sock, _)) = v_listener.accept().await {
                                                let _ = v_sock.set_nodelay(true);
                                                sink_v.on_lifecycle(ProtocolKind::CarPlay, SessionLifecycle::Streaming);
                                                let _ = run_airplay_screen_stream(v_sock, dec, init_dims, sink_v, Some(kf_cb)).await;
                                            }
                                        });
                                        active_streams.push(ActiveStream {
                                            stream_type: st_type,
                                            scid: conn_id,
                                            sample_rate: 0,
                                            has_mic: false,
                                            last_sample: Arc::new(AtomicU64::new(0)),
                                            last_ntp: Arc::new(AtomicU64::new(0)),
                                            _task: AbortOnDrop(handle.abort_handle()),
                                        });
                                        reply_streams.push(PlistValue::Dict(vec![
                                            ("type".into(), PlistValue::Uint(st_type)),
                                            ("dataPort".into(), PlistValue::Uint(u64::from(v_addr.port()))),
                                        ]));
                                    } else if matches!(st_type, 102 | 103) && !display_spec.bluetooth_audio_passthrough {
                                        // MainHighAudio (102) / BufferedAudio (103): listen on TCP (primary AirPlay 2 buffered
                                        // media framing: 2-byte BE total length + 12B RTP + ciphertext + 16B tag + 8B nonce)
                                        // AND best-effort UDP on the same port number so both iOS transport variants work cleanly.
                                        let Ok(tcp_listener) = bind_tcp_in_range(bind_ip, options.port_range.as_ref()).await else {
                                            continue;
                                        };
                                        let Ok(tcp_addr) = tcp_listener.local_addr() else { continue };
                                        let data_port = tcp_addr.port();
                                        let udp_fallback = UdpSocket::bind(SocketAddr::new(bind_ip, data_port)).await.ok();
                                        let Ok(ctrl_sock) = bind_udp_in_range(bind_ip, options.port_range.as_ref()).await else {
                                            continue;
                                        };
                                        let ctrl_port = ctrl_sock.local_addr().map_or(0, |a| a.port());
                                        let audio_type = match dict_find(st_entries, "audioType") {
                                            Some(PlistValue::String(s)) => Some(s.as_str()),
                                            _ => None,
                                        };
                                        let (codec, sample_rate, channels) = parse_stream_audio_format(st_entries, 0x0080_0000);
                                        let role = audio_role_for_stream(st_type, audio_type);
                                        let dec = shared_secret.map(|sec| AirPlayAudioDecryptor::new(&sec, conn_id));
                                        let sink_a = sink.clone();
                                        let last_sample = Arc::new(AtomicU64::new(0));
                                        let last_ntp = Arc::new(AtomicU64::new(0));
                                        let ls = last_sample.clone();
                                        let ln = last_ntp.clone();
                                        sink_a.on_audio_config(AudioStreamConfig {
                                            protocol: ProtocolKind::CarPlay,
                                            role,
                                            codec,
                                            sample_rate,
                                            channels,
                                        });
                                        let handle = tokio::spawn(run_buffered_audio_stream(
                                            tcp_listener,
                                            udp_fallback,
                                            ctrl_sock,
                                            dec,
                                            role,
                                            codec,
                                            sample_rate,
                                            channels,
                                            sink_a,
                                            ls,
                                            ln,
                                        ));
                                        active_streams.push(ActiveStream {
                                            stream_type: st_type,
                                            scid: conn_id,
                                            sample_rate,
                                            has_mic: false,
                                            last_sample,
                                            last_ntp,
                                            _task: AbortOnDrop(handle.abort_handle()),
                                        });
                                        let mut r = vec![
                                            ("type".into(), PlistValue::Uint(st_type)),
                                            ("dataPort".into(), PlistValue::Uint(u64::from(data_port))),
                                            ("controlPort".into(), PlistValue::Uint(u64::from(ctrl_port))),
                                            ("audioBufferSize".into(), PlistValue::Uint(4_194_304)),
                                        ];
                                        if conn_id != 0 {
                                            r.push(("streamConnectionID".into(), PlistValue::Uint(conn_id)));
                                        }
                                        reply_streams.push(PlistValue::Dict(r));
                                    } else if matches!(st_type, 100 | 101) && !display_spec.bluetooth_audio_passthrough {
                                        let Ok(data_sock) = bind_udp_in_range(bind_ip, options.port_range.as_ref()).await else {
                                            continue;
                                        };
                                        let Ok(ctrl_sock) = bind_udp_in_range(bind_ip, options.port_range.as_ref()).await else {
                                            continue;
                                        };
                                        let data_sock = Arc::new(data_sock);
                                        let data_port = data_sock.local_addr().map_or(0, |a| a.port());
                                        let ctrl_port = ctrl_sock.local_addr().map_or(0, |a| a.port());
                                        let fmt_bits = plist_u64(dict_find(st_entries, "audioFormat")).unwrap_or(0);
                                        let audio_type = match dict_find(st_entries, "audioType") {
                                            Some(PlistValue::String(s)) => Some(s.as_str()),
                                            _ => None,
                                        };
                                        let (codec, sample_rate, channels) = parse_audio_format(fmt_bits);
                                        let role = audio_role_for_stream(st_type, audio_type);
                                        let dec = shared_secret.map(|sec| AirPlayAudioDecryptor::new(&sec, conn_id));
                                        let sink_a = sink.clone();
                                        let last_sample = Arc::new(AtomicU64::new(0));
                                        let last_ntp = Arc::new(AtomicU64::new(0));
                                        let ls = last_sample.clone();
                                        let ln = last_ntp.clone();
                                        sink_a.on_audio_config(AudioStreamConfig {
                                            protocol: ProtocolKind::CarPlay,
                                            role,
                                            codec,
                                            sample_rate,
                                            channels,
                                        });

                                        // Check if iPhone requested cabin microphone uplink (`type=100`, `input=true`)
                                        let want_mic = st_type == 100
                                            && display_spec.supports_microphone
                                            && plist_bool(dict_find(st_entries, "input"));
                                        let mut has_mic = false;
                                        if want_mic
                                            && let Some(sec) = shared_secret
                                            && let Some(peer_port) = plist_u64(dict_find(st_entries, "dataPort"))
                                            && (1024..=65535).contains(&peer_port)
                                            && let Some(mic_req) = parse_mic_uplink_format(fmt_bits, plist_u64(dict_find(st_entries, "spf")))
                                        {
                                            mic_uplink = Some(MicUplinkState {
                                                scid: conn_id,
                                                sock: data_sock.clone(),
                                                peer: SocketAddr::new(peer_ip, peer_port as u16),
                                                encryptor: AirPlayAudioEncryptor::new(&sec, conn_id),
                                            });
                                            had_mic.store(true, Ordering::Release);
                                            sink.on_mic_control(ProtocolKind::CarPlay, Some(mic_req));
                                            has_mic = true;
                                            tracing::info!(scid = conn_id, rate = mic_req.sample_rate, spf = mic_req.samples_per_frame, opus = mic_req.opus, "CarPlay cabin mic uplink armed");
                                        }

                                        let rx_sock = data_sock.clone();
                                        let handle = tokio::spawn(async move {
                                            let _keep_ctrl = ctrl_sock;
                                            let mut pkt = [0u8; 4096];
                                            let mut jitter = RtpJitterReorderBuffer::default();
                                            let emit = |items: Vec<(u16, u32, Vec<u8>)>| {
                                                for (ord_seq, ord_sample, ord_plain) in items {
                                                    ls.store(u64::from(ord_sample), Ordering::Relaxed);
                                                    ln.store(ntp_now_u64(), Ordering::Relaxed);
                                                    sink_a.on_audio_frame(AudioFrame {
                                                        protocol: ProtocolKind::CarPlay,
                                                        role,
                                                        codec,
                                                        sample_rate,
                                                        channels,
                                                        sequence: u32::from(ord_seq),
                                                        timestamp_us: (u64::from(ord_sample) * 1_000_000) / u64::from(sample_rate.max(1)),
                                                        payload: Bytes::from(ord_plain),
                                                    });
                                                }
                                            };
                                            let mut flush_deadline: Option<tokio::time::Instant> = None;
                                            loop {
                                                tokio::select! {
                                                    res = rx_sock.recv(&mut pkt) => {
                                                        let Ok(n) = res else { break };
                                                        let Some(ref d) = dec else { continue };
                                                        let Ok((seq, sample, plain)) = d.decrypt_rtp(&pkt[..n]) else { continue };
                                                        emit(jitter.push(seq, sample, plain));
                                                        if jitter.has_pending() {
                                                            flush_deadline.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_millis(60));
                                                        } else {
                                                            flush_deadline = None;
                                                        }
                                                    }
                                                    () = async {
                                                        if let Some(dl) = flush_deadline {
                                                            tokio::time::sleep_until(dl).await;
                                                        } else {
                                                            std::future::pending::<()>().await;
                                                        }
                                                    }, if flush_deadline.is_some() => {
                                                        emit(jitter.flush_all());
                                                        flush_deadline = None;
                                                    }
                                                }
                                            }
                                            emit(jitter.flush_all());
                                        });
                                        active_streams.push(ActiveStream {
                                            stream_type: st_type,
                                            scid: conn_id,
                                            sample_rate,
                                            has_mic,
                                            last_sample,
                                            last_ntp,
                                            _task: AbortOnDrop(handle.abort_handle()),
                                        });
                                        reply_streams.push(PlistValue::Dict(vec![
                                            ("type".into(), PlistValue::Uint(st_type)),
                                            ("dataPort".into(), PlistValue::Uint(u64::from(data_port))),
                                            ("controlPort".into(), PlistValue::Uint(u64::from(ctrl_port))),
                                            ("streamConnectionID".into(), PlistValue::Uint(conn_id)),
                                        ]));
                                    } else if st_type == 130
                                        && let Some(sec) = shared_secret
                                        && let Some(ref telem_rx) = options.telemetry
                                        && matches!(dict_find(st_entries, "clientTypeUUID"), Some(PlistValue::String(u)) if u.eq_ignore_ascii_case(IAP2_PROJECTION_CLIENT_UUID))
                                        && let Some(seed) = plist_u64_id(dict_find(st_entries, "seed"))
                                        && let Ok(t_listener) = bind_tcp_in_range(bind_ip, options.port_range.as_ref()).await
                                        && let Ok(t_addr) = t_listener.local_addr()
                                    {
                                        let gps_rx = options
                                            .gps_mode
                                            .clone()
                                            .unwrap_or_else(|| watch::channel(CarPlayGpsMode::Auto).1);
                                        let tracked_sink: Arc<dyn ProjectionSink> = Arc::new(Iap2CallStateTrackerSink {
                                            inner: sink.clone(),
                                            call_state: iap2_call_state.clone(),
                                        });
                                        let handle = tokio::spawn(run_iap2_projection_tunnel(
                                            t_listener,
                                            sec,
                                            seed,
                                            display_spec.name.clone(),
                                            options.mfi.clone(),
                                            telem_rx.clone(),
                                            gps_rx,
                                            tracked_sink,
                                            stop_flag.clone(),
                                        ));
                                        active_streams.push(ActiveStream {
                                            stream_type: 130,
                                            scid: conn_id,
                                            sample_rate: 0,
                                            has_mic: false,
                                            last_sample: Arc::new(AtomicU64::new(0)),
                                            last_ntp: Arc::new(AtomicU64::new(0)),
                                            _task: AbortOnDrop(handle.abort_handle()),
                                        });
                                        let mut r = vec![
                                            ("type".into(), PlistValue::Uint(130)),
                                            ("streamID".into(), PlistValue::Uint(1)),
                                            ("dataPort".into(), PlistValue::Uint(u64::from(t_addr.port()))),
                                        ];
                                        if conn_id != 0 {
                                            r.push(("streamConnectionID".into(), PlistValue::Uint(conn_id)));
                                        }
                                        reply_streams.push(PlistValue::Dict(r));
                                    }
                                }
                                let body = encode_bplist(&PlistValue::Dict(vec![
                                    ("streams".into(), PlistValue::Array(reply_streams)),
                                ]));
                                build_rtsp_response("200 OK", &req.cseq, Some("application/x-apple-binary-plist"), &[], &body)
                            } else {
                                // Phase 1 SETUP: extract real iPhone device name if provided
                                setup_established = true;
                                if let Some(PlistValue::Dict(ref e)) = parsed
                                    && let Some(PlistValue::String(raw_name)) = dict_find(e, "name")
                                {
                                    let clean: String = raw_name
                                        .chars()
                                        .filter(|c| !c.is_control())
                                        .take(40)
                                        .collect::<String>()
                                        .trim()
                                        .to_owned();
                                    if !clean.is_empty() {
                                        sink.on_peer_name(ProtocolKind::CarPlay, clean);
                                    }
                                }

                                // Phase 1 SETUP: encrypted reverse `eventPort`, UDP NTP `timingPort`, optional `keepAlivePort`
                                let ev_port = if let Some(ev_rx) = event_rx_slot.take() {
                                    match bind_tcp_in_range(bind_ip, options.port_range.as_ref()).await {
                                        Ok(ev_listener) => {
                                            let p = ev_listener.local_addr().map_or(0, |a| a.port());
                                            let secret = shared_secret;
                                            let stop = stop_flag.clone();
                                            let handle = tokio::spawn(run_event_channel(ev_listener, secret, ev_rx, stop));
                                            _event_task = Some(AbortOnDrop(handle.abort_handle()));
                                            p
                                        }
                                        Err(_) => 0,
                                    }
                                } else {
                                    0
                                };

                                let timing_port = if _ntp_task.is_none() {
                                    match bind_udp_in_range(bind_ip, options.port_range.as_ref()).await {
                                        Ok(sock) => {
                                            let p = sock.local_addr().map_or(0, |a| a.port());
                                            let handle = tokio::spawn(run_ntp_responder(sock));
                                            _ntp_task = Some(AbortOnDrop(handle.abort_handle()));
                                            p
                                        }
                                        Err(_) => 0,
                                    }
                                } else {
                                    0
                                };

                                let want_keepalive = match parsed {
                                    Some(PlistValue::Dict(ref e)) => plist_bool(dict_find(e, "keepAliveLowPower")),
                                    _ => false,
                                };
                                let keepalive_port = if want_keepalive && _keepalive_task.is_none() {
                                    match bind_udp_in_range(bind_ip, options.port_range.as_ref()).await {
                                        Ok(sock) => {
                                            let p = sock.local_addr().map_or(0, |a| a.port());
                                            let handle = tokio::spawn(async move {
                                                let mut buf = [0u8; 512];
                                                while sock.recv(&mut buf).await.is_ok() {}
                                            });
                                            _keepalive_task = Some(AbortOnDrop(handle.abort_handle()));
                                            p
                                        }
                                        Err(_) => 0,
                                    }
                                } else {
                                    0
                                };

                                let mut enabled = vec![PlistValue::String("viewAreas".into())];
                                if let Some(PlistValue::Dict(ref e)) = parsed
                                    && let Some(PlistValue::Array(feats)) = dict_find(e, "features")
                                    && display_spec.supports_hevc
                                    && feats.iter().any(|f| matches!(f, PlistValue::String(s) if s == "hevc"))
                                {
                                    enabled.push(PlistValue::String("hevc".into()));
                                }

                                let mut reply = vec![
                                    ("timingPort".into(), PlistValue::Uint(u64::from(timing_port))),
                                    ("eventPort".into(), PlistValue::Uint(u64::from(ev_port))),
                                    ("enabledFeatures".into(), PlistValue::Array(enabled)),
                                ];
                                if keepalive_port > 0 {
                                    reply.push(("keepAlivePort".into(), PlistValue::Uint(u64::from(keepalive_port))));
                                }
                                let body = encode_bplist(&PlistValue::Dict(reply));
                                build_rtsp_response("200 OK", &req.cseq, Some("application/x-apple-binary-plist"), &[], &body)
                            }
                        }
                        ("POST", p) if p.ends_with("/feedback") => {
                            let audio_entries: Vec<PlistValue> = active_streams
                                .iter()
                                .filter(|s| matches!(s.stream_type, 100 | 101 | 102 | 103))
                                .map(|s| {
                                    let mut d = vec![
                                        ("type".into(), PlistValue::Uint(s.stream_type)),
                                        ("streamConnectionID".into(), PlistValue::Uint(s.scid)),
                                        ("sr".into(), PlistValue::Uint(u64::from(s.sample_rate))),
                                    ];
                                    let ntp = s.last_ntp.load(Ordering::Relaxed);
                                    if ntp != 0 {
                                        d.push(("sampleTime".into(), PlistValue::Uint(s.last_sample.load(Ordering::Relaxed))));
                                        d.push(("timestamp".into(), PlistValue::Uint(ntp)));
                                    }
                                    PlistValue::Dict(d)
                                })
                                .collect();
                            if audio_entries.is_empty() {
                                build_rtsp_response("200 OK", &req.cseq, None, &[], &[])
                            } else {
                                let body = encode_bplist(&PlistValue::Dict(vec![
                                    ("streams".into(), PlistValue::Array(audio_entries)),
                                ]));
                                build_rtsp_response("200 OK", &req.cseq, Some("application/x-apple-binary-plist"), &[], &body)
                            }
                        }
                        ("POST", p) if p.ends_with("/command") => {
                            if let Some(body) = handle_post_command(
                                &req.body,
                                &mut mode_state,
                                &event_tx,
                                &sink,
                                &iap2_call_state,
                            ) {
                                build_rtsp_response("200 OK", &req.cseq, Some("application/x-apple-binary-plist"), &[], &body)
                            } else {
                                build_rtsp_response("200 OK", &req.cseq, None, &[], &[])
                            }
                        }
                        ("FLUSH", _) => {
                            sink.on_audio_flush(ProtocolKind::CarPlay);
                            build_rtsp_response("200 OK", &req.cseq, None, &[], &[])
                        }
                        ("TEARDOWN", _) => {
                            let partial_streams = if !req.body.is_empty() {
                                match decode_bplist(&req.body) {
                                    Ok(PlistValue::Dict(ref d)) => match dict_find(d, "streams") {
                                        Some(PlistValue::Array(arr)) => Some(arr.clone()),
                                        _ => None,
                                    },
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some(list) = partial_streams {
                                for st in &list {
                                    if let PlistValue::Dict(d) = st
                                        && let Some(st_type) = plist_u64(dict_find(&d, "type"))
                                    {
                                        let scid = plist_u64_id(dict_find(&d, "streamConnectionID"));
                                        active_streams.retain(|s| {
                                            let hit = s.stream_type == st_type && (scid.is_none() || scid == Some(s.scid));
                                            if hit {
                                                if s.has_mic && mic_uplink.as_ref().is_some_and(|m| m.scid == s.scid) {
                                                    mic_uplink = None;
                                                    had_mic.store(false, Ordering::Release);
                                                    sink.on_mic_control(ProtocolKind::CarPlay, None);
                                                }
                                                if s.stream_type == 101 {
                                                    sink.on_audio_duck(ProtocolKind::CarPlay, 100, 200);
                                                }
                                            }
                                            !hit
                                        });
                                    }
                                }
                                build_rtsp_response("200 OK", &req.cseq, None, &[], &[])
                            } else {
                                end_session = true;
                                build_rtsp_response("200 OK", &req.cseq, None, &[], &[])
                            }
                        }
                        _ => {
                            // RECORD, PAUSE, FLUSH, ANNOUNCE, GET_PARAMETER, SET_PARAMETER
                            build_rtsp_response("200 OK", &req.cseq, None, &[], &[])
                        }
                    };

                    let wire_out = if let Some(c) = cipher.as_mut() {
                        c.encrypt_bytes(&resp)
                    } else {
                        resp
                    };
                    if let Err(e) = stream.write_all(&wire_out).await {
                        break 'session Err(e.into());
                    }
                    if let Err(e) = stream.flush().await {
                        break 'session Err(e.into());
                    }

                    if let Some(sec) = arm_cipher_after_reply {
                        cipher = Some(HapControlCipher::from_shared_secret(&sec));
                    }
                    if end_session {
                        break 'session Ok(());
                    }
                }
            }
        }
    };

    drop(active_streams);
    drop(_event_task);
    drop(_ntp_task);
    drop(_keepalive_task);
    drop(_cleanup_guard);
    res
}

/// Pump CarPlay `type=102` (`MainHighAudio`) / `type=103` (`BufferedAudio`) over TCP (primary) or UDP fallback.
#[allow(clippy::too_many_arguments)]
async fn run_buffered_audio_stream(
    tcp_listener: TcpListener,
    udp_fallback: Option<UdpSocket>,
    _ctrl_sock: UdpSocket,
    dec: Option<AirPlayAudioDecryptor>,
    role: AudioChannelRole,
    codec: AudioCodecKind,
    sample_rate: u32,
    channels: u8,
    sink: Arc<dyn ProjectionSink>,
    last_sample: Arc<AtomicU64>,
    last_ntp: Arc<AtomicU64>,
) {
    let mut udp_buf = [0u8; 4096];
    let mut jitter = RtpJitterReorderBuffer::default();
    loop {
        tokio::select! {
            accepted = tcp_listener.accept() => {
                let Ok((mut sock, _)) = accepted else { return };
                let _ = sock.set_nodelay(true);
                let mut len_hdr = [0u8; 2];
                while sock.read_exact(&mut len_hdr).await.is_ok() {
                    let pkt_len = usize::from(u16::from_be_bytes(len_hdr));
                    if pkt_len < 2 {
                        // Malformed framing length: close this TCP stream to resync cleanly.
                        break;
                    }
                    if pkt_len < 2 + 12 + 16 + 8 {
                        // Drain tiny keepalive/sync frame cleanly.
                        if pkt_len > 2 {
                            let mut skip = vec![0u8; pkt_len - 2];
                            if sock.read_exact(&mut skip).await.is_err() {
                                break;
                            }
                        }
                        continue;
                    }
                    let mut body = vec![0u8; pkt_len - 2];
                    if sock.read_exact(&mut body).await.is_err() {
                        break;
                    }
                    let Some(ref d) = dec else { continue };
                    let Ok((seq, sample, plain)) = d.decrypt_buffered_packet(&body) else { continue };
                    last_sample.store(u64::from(sample), Ordering::Relaxed);
                    last_ntp.store(ntp_now_u64(), Ordering::Relaxed);
                    sink.on_audio_frame(AudioFrame {
                        protocol: ProtocolKind::CarPlay,
                        role,
                        codec,
                        sample_rate,
                        channels,
                        sequence: u32::from(seq),
                        timestamp_us: (u64::from(sample) * 1_000_000) / u64::from(sample_rate.max(1)),
                        payload: Bytes::from(plain),
                    });
                }
            }
            res = async {
                match udp_fallback.as_ref() {
                    Some(u) => u.recv(&mut udp_buf).await,
                    None => std::future::pending().await,
                }
            } => {
                let Ok(n) = res else { continue };
                let Some(ref d) = dec else { continue };
                let Ok((seq, sample, plain)) = d.decrypt_rtp(&udp_buf[..n]) else { continue };
                for (ord_seq, ord_sample, ord_plain) in jitter.push(seq, sample, plain) {
                    last_sample.store(u64::from(ord_sample), Ordering::Relaxed);
                    last_ntp.store(ntp_now_u64(), Ordering::Relaxed);
                    sink.on_audio_frame(AudioFrame {
                        protocol: ProtocolKind::CarPlay,
                        role,
                        codec,
                        sample_rate,
                        channels,
                        sequence: u32::from(ord_seq),
                        timestamp_us: (u64::from(ord_sample) * 1_000_000) / u64::from(sample_rate.max(1)),
                        payload: Bytes::from(ord_plain),
                    });
                }
            }
        }
    }
}

async fn run_event_channel(
    listener: TcpListener,
    shared_secret: Option<[u8; 32]>,
    mut rx: mpsc::Receiver<PlistValue>,
    stop: Arc<AtomicBool>,
) {
    let Ok((mut sock, _)) = listener.accept().await else {
        return;
    };
    let _ = sock.set_nodelay(true);

    let mut cipher = shared_secret.map(|sec| HapControlCipher::for_event_channel(&sec));
    let mut cseq = 0u64;
    let mut raw_buf = [0u8; 4096];
    let mut plain_rx = BytesMut::with_capacity(4096);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        tokio::select! {
            maybe_cmd = rx.recv() => {
                let Some(cmd) = maybe_cmd else { break };
                cseq += 1;
                let plain = wrap_event_rtsp_command(cseq, &cmd);
                let out = match cipher.as_mut() {
                    Some(c) => c.encrypt_bytes(&plain),
                    None => plain,
                };
                if sock.write_all(&out).await.is_err() {
                    break;
                }
            }
            n_res = sock.read(&mut raw_buf) => {
                let Ok(n) = n_res else { break };
                if n == 0 {
                    break;
                }
                if let Some(c) = cipher.as_mut() {
                    let Ok(opened) = c.feed_ciphertext(&raw_buf[..n]) else { break };
                    plain_rx.extend_from_slice(&opened);
                } else {
                    plain_rx.extend_from_slice(&raw_buf[..n]);
                }
                while let Ok(Some(msg)) = try_parse_rtsp_request(&mut plain_rx) {
                    // Replies from iPhone do not receive an ACK; incoming requests must be ACKed with 200 OK.
                    if msg.method.starts_with("RTSP/") || msg.method.starts_with("HTTP/") {
                        continue;
                    }
                    let ack = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\nContent-Length: 0\r\n\r\n", msg.cseq);
                    let out = match cipher.as_mut() {
                        Some(c) => c.encrypt_bytes(ack.as_bytes()),
                        None => Bytes::from(ack),
                    };
                    if sock.write_all(&out).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

async fn run_ntp_responder(sock: UdpSocket) {
    let mut buf = [0u8; 128];
    while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
        let now = ntp_now_u64().to_be_bytes();
        if n >= 48 {
            // Standard 48-byte RFC 5905 NTP timing reply (CarPlay AirPlay 2 `timingProtocol = NTP`)
            let mut resp = [0u8; 48];
            resp[0] = 0x1C; // LI=0, VN=3, Mode=4 (Server)
            resp[24..32].copy_from_slice(&buf[40..48]); // Originate timestamp
            resp[32..40].copy_from_slice(&now); // Receive timestamp
            resp[40..48].copy_from_slice(&now); // Transmit timestamp
            let _ = sock.send_to(&resp, peer).await;
        } else if n >= 32 && buf[1] == 0xD2 {
            // Legacy 32-byte Apple AirPlay RTCP timing reply (PT=0xD2 -> 0xD3)
            let mut resp = [0u8; 32];
            resp[0] = 0x80;
            resp[1] = 0xD3;
            resp[2..4].copy_from_slice(&7u16.to_be_bytes());
            resp[8..16].copy_from_slice(&buf[24..32]);
            resp[16..24].copy_from_slice(&now);
            resp[24..32].copy_from_slice(&now);
            let _ = sock.send_to(&resp, peer).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rtsp_setup_request_with_content_length() {
        let raw = b"SETUP rtsp://192.168.49.1/12345 RTSP/1.0\r\nCSeq: 7\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        let mut buf = BytesMut::from(&raw[..]);
        let parsed = try_parse_rtsp_request(&mut buf).unwrap().unwrap();
        assert_eq!(parsed.method, "SETUP");
        assert_eq!(parsed.path, "/12345");
        assert_eq!(parsed.cseq, "7");
        assert_eq!(&parsed.body[..], b"hello");
        assert_eq!(&buf[..], b"EXTRA");
    }

    #[test]
    fn rtp_jitter_buffer_reorders_out_of_order_packets_and_wraps() {
        let mut jb = RtpJitterReorderBuffer::default();
        assert_eq!(jb.push(65534, 100, vec![1]).len(), 1);
        assert!(jb.push(0, 300, vec![3]).is_empty()); // arrived before 65535
        let out = jb.push(65535, 200, vec![2]);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].0, out[0].1, &out[0].2[..]), (65535, 200, &[2][..]));
        assert_eq!((out[1].0, out[1].1, &out[1].2[..]), (0, 300, &[3][..]));
    }

    #[tokio::test]
    async fn buffered_audio_type102_streams_aac_over_tcp_and_commands_duck_and_change_modes() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct CaptureSink {
            frames: Mutex<Vec<AudioFrame>>,
            ducks: Mutex<Vec<(u8, u16)>>,
            calls: Mutex<Vec<PhoneCallState>>,
        }
        impl ProjectionSink for CaptureSink {
            fn on_lifecycle(&self, _: ProtocolKind, _: SessionLifecycle) {}
            fn on_video_config(&self, _: evui_media_bus::VideoStreamConfig) {}
            fn on_video_frame(&self, _: evui_media_bus::EncodedVideoFrame) {}
            fn on_audio_config(&self, _: AudioStreamConfig) {}
            fn on_audio_frame(&self, frame: AudioFrame) {
                self.frames.lock().unwrap().push(frame);
            }
            fn on_audio_duck(&self, _: ProtocolKind, gain_pct: u8, ramp_ms: u16) {
                self.ducks.lock().unwrap().push((gain_pct, ramp_ms));
            }
            fn on_phone_call_state(&self, _: ProtocolKind, state: PhoneCallState) {
                self.calls.lock().unwrap().push(state);
            }
        }

        // 1. Verify TCP type=102 buffered audio decryption pipeline.
        let secret = [0x77u8; 32];
        let dec = AirPlayAudioDecryptor::new(&secret, 12345);
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp_listener.local_addr().unwrap().port();
        let ctrl_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sink = Arc::new(CaptureSink::default());
        let sink_dyn: Arc<dyn ProjectionSink> = sink.clone();
        let ls = Arc::new(AtomicU64::new(0));
        let ln = Arc::new(AtomicU64::new(0));

        let task = tokio::spawn(run_buffered_audio_stream(
            tcp_listener,
            None,
            ctrl_sock,
            Some(dec.clone()),
            AudioChannelRole::Media,
            AudioCodecKind::AacLc,
            48_000,
            2,
            sink_dyn.clone(),
            ls.clone(),
            ln.clone(),
        ));

        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let framed = dec.encrypt_buffered_frame(7, 96000, 0xCAFEBABE, [9; 8], b"AACFRAME01", false);
        client.write_all(&framed).await.unwrap();
        client.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        task.abort();

        let got = sink.frames.lock().unwrap().clone();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].codec, AudioCodecKind::AacLc);
        assert_eq!(got[0].sequence, 7);
        assert_eq!(&got[0].payload[..], b"AACFRAME01");
        assert_eq!(ls.load(Ordering::Relaxed), 96000);

        // 2. Verify POST /command changeModes + duckAudio + unduckAudio.
        let (ev_tx, _ev_rx) = mpsc::channel(4);
        let mut mode_state = CarPlayModeState::default();
        let iap2_call = AtomicU8::new(0);
        let change_body = encode_bplist(&PlistValue::Dict(vec![
            ("type".into(), PlistValue::String("changeModes".into())),
            (
                "params".into(),
                PlistValue::Dict(vec![
                    (
                        "resources".into(),
                        PlistValue::Array(vec![PlistValue::Dict(vec![
                            ("resourceID".into(), PlistValue::Uint(2)),
                            ("transferType".into(), PlistValue::Uint(1)),
                        ])]),
                    ),
                    (
                        "appStates".into(),
                        PlistValue::Array(vec![PlistValue::Dict(vec![
                            ("appStateID".into(), PlistValue::Uint(2)),
                            ("state".into(), PlistValue::Bool(true)),
                        ])]),
                    ),
                ]),
            ),
        ]));
        let reply = handle_post_command(&change_body, &mut mode_state, &ev_tx, &sink_dyn, &iap2_call)
            .expect("changeModes must return bplist");
        let PlistValue::Dict(entries) = decode_bplist(&reply).unwrap() else {
            panic!("expected dict");
        };
        assert_eq!(plist_i64(dict_find(&entries, "status")), Some(0));
        assert!(dict_find(&entries, "modes").is_some());
        assert_eq!(*sink.calls.lock().unwrap(), vec![PhoneCallState::Active]);

        // Verify changeModes(true) does NOT clobber Ringing reported by iAP2
        let mut ring_modes = CarPlayModeState::default();
        let ring_flag = AtomicU8::new(1);
        sink.calls.lock().unwrap().clear();
        let _ = handle_post_command(&change_body, &mut ring_modes, &ev_tx, &sink_dyn, &ring_flag);
        assert!(sink.calls.lock().unwrap().is_empty(), "must not overwrite Ringing with Active");

        // Verify Opus 16k/24k/48k sample rates
        assert_eq!(parse_audio_format(0x1000_0000), (AudioCodecKind::Opus, 16_000, 1));
        assert_eq!(parse_audio_format(0x2000_0000), (AudioCodecKind::Opus, 24_000, 1));
        assert_eq!(parse_audio_format(0x4000_0000), (AudioCodecKind::Opus, 48_000, 1));

        let duck_body = encode_bplist(&PlistValue::Dict(vec![
            ("type".into(), PlistValue::String("duckAudio".into())),
            (
                "params".into(),
                PlistValue::Dict(vec![
                    ("durationMs".into(), PlistValue::Uint(200)),
                    ("volume".into(), PlistValue::Real(0.25)),
                ]),
            ),
        ]));
        assert!(handle_post_command(&duck_body, &mut mode_state, &ev_tx, &sink_dyn, &iap2_call).is_none());
        let unduck_body = encode_bplist(&PlistValue::Dict(vec![
            ("type".into(), PlistValue::String("unduckAudio".into())),
            ("params".into(), PlistValue::Dict(vec![("durationMs".into(), PlistValue::Uint(300))])),
        ]));
        assert!(handle_post_command(&unduck_body, &mut mode_state, &ev_tx, &sink_dyn, &iap2_call).is_none());
        assert_eq!(*sink.ducks.lock().unwrap(), vec![(25, 200), (100, 300)]);

        // 3. Verify `sr` + `ct` parsing (44.1 kHz AAC-LC) when `audioFormat` is omitted.
        let ct_entries = vec![
            ("ct".into(), PlistValue::Uint(4)),
            ("sr".into(), PlistValue::Uint(44_100)),
            ("ch".into(), PlistValue::Uint(2)),
        ];
        assert_eq!(parse_stream_audio_format(&ct_entries, 0x0080_0000), (AudioCodecKind::AacLc, 44_100, 2));

        // 4. Verify RAII AbortOnDrop & SessionCleanupGuard clean up child tasks even on Tokio task abort.
        let child_aborted = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let had_mic = Arc::new(AtomicBool::new(true));
        let child_done_flag = child_aborted.clone();
        let outer = tokio::spawn({
            let stop = stop_flag.clone();
            let mic = had_mic.clone();
            let sink_c = sink_dyn.clone();
            async move {
                let _guard = SessionCleanupGuard { stop_flag: stop, had_mic: mic, sink: sink_c };
                let child = tokio::spawn(async move {
                    struct FlagOnDrop(Arc<AtomicBool>);
                    impl Drop for FlagOnDrop {
                        fn drop(&mut self) {
                            self.0.store(true, Ordering::Release);
                        }
                    }
                    let _f = FlagOnDrop(child_done_flag);
                    std::future::pending::<()>().await;
                });
                let _holder = AbortOnDrop(child.abort_handle());
                std::future::pending::<()>().await;
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        outer.abort();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(stop_flag.load(Ordering::Acquire));
        assert!(child_aborted.load(Ordering::Acquire));
        assert!(!had_mic.load(Ordering::Acquire));
    }
}
