//! Bit-exact Rust implementation of EVUI Protocol v1 (`@evui/protocol` 0.1.47).
//!
//! Handles `:8786/api/discovery` manifest validation, `:8787/ws/signal` handshake
//! (`hello`, `pair-approval-request`, `pair-resume`), `0x52445631` 24-byte video packets,
//! `0x52444131` 16-byte PCM audio packets, 10-finger touch, keys, and `display-preference`.

mod rest;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{BufMut, Bytes, BytesMut};
use evui_media_bus::{
    LinkHealth,
    AudioChannelRole, AudioCodecKind, AudioFrame, AudioStreamConfig, EncodedVideoFrame,
    H264AnnexBInjector, NormalizedTouch, ProjectionSink, ProtocolKind, SessionLifecycle,
    Speech, TextEditor, TouchPhase, VideoCodecKind, VideoStreamConfig,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};

pub const PROTOCOL_VERSION: u8 = 1;
pub const PRODUCT_VERSION: &str = "0.1.47";

pub const MEDIA_PACKET_MAGIC: u32 = 0x5244_5631; // "RDV1"
pub const MEDIA_PACKET_HEADER_BYTES: usize = 24;
pub const MAX_MEDIA_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

pub const AUDIO_PACKET_MAGIC: u32 = 0x5244_4131; // "RDA1"
pub const AUDIO_PACKET_HEADER_BYTES: usize = 16;
pub const MAX_AUDIO_PAYLOAD_BYTES: usize = 16 * 1024;

#[derive(Debug, Error)]
pub enum EvuiProtoError {
    #[error("invalid binary video packet: {0}")]
    InvalidVideoPacket(&'static str),
    #[error("invalid binary audio packet: {0}")]
    InvalidAudioPacket(&'static str),
    #[error("websocket transport error: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("pairing rejected: {reason}")]
    PairingRejected { reason: String, trust_revoked: bool },
    #[error("手机没有响应")]
    ConnectTimeout,
    #[error("与手机的连接已中断")]
    LinkStalled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspacePane {
    Primary,
    Secondary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedVideoPacket {
    pub pane: WorkspacePane,
    pub sequence: u32,
    pub timestamp_us: u64,
    pub key_frame: bool,
    pub payload: Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedAudioPacket {
    pub sequence: u32,
    pub sample_rate: u16,
    pub channels: u8,
    pub frame_count: u16,
    pub payload: Bytes,
}

pub fn encode_video_packet(pkt: &DecodedVideoPacket) -> Result<Bytes, EvuiProtoError> {
    if pkt.payload.is_empty() || pkt.payload.len() > MAX_MEDIA_PAYLOAD_BYTES {
        return Err(EvuiProtoError::InvalidVideoPacket("payload out of bounds"));
    }
    let mut buf = BytesMut::with_capacity(MEDIA_PACKET_HEADER_BYTES + pkt.payload.len());
    buf.put_u32(MEDIA_PACKET_MAGIC);
    buf.put_u8(PROTOCOL_VERSION);
    buf.put_u8(1);
    buf.put_u8(u8::from(pkt.key_frame));
    buf.put_u8(match pkt.pane {
        WorkspacePane::Primary => 0,
        WorkspacePane::Secondary => 1,
    });
    buf.put_u32(pkt.sequence);
    buf.put_u64(pkt.timestamp_us);
    buf.put_u32(pkt.payload.len() as u32);
    buf.put_slice(&pkt.payload);
    Ok(buf.freeze())
}

pub fn decode_video_packet(raw: Bytes) -> Result<DecodedVideoPacket, EvuiProtoError> {
    if raw.len() < MEDIA_PACKET_HEADER_BYTES {
        return Err(EvuiProtoError::InvalidVideoPacket("shorter than 24-byte header"));
    }
    let magic = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if magic != MEDIA_PACKET_MAGIC {
        return Err(EvuiProtoError::InvalidVideoPacket("bad magic"));
    }
    if raw[4] != PROTOCOL_VERSION || raw[5] != 1 {
        return Err(EvuiProtoError::InvalidVideoPacket("unsupported version"));
    }
    let flags = raw[6];
    if (flags & !1) != 0 {
        return Err(EvuiProtoError::InvalidVideoPacket("reserved flag bit set"));
    }
    let pane = match raw[7] {
        0 => WorkspacePane::Primary,
        1 => WorkspacePane::Secondary,
        _ => return Err(EvuiProtoError::InvalidVideoPacket("invalid pane id")),
    };
    let sequence = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let timestamp_us = u64::from_be_bytes([
        raw[12], raw[13], raw[14], raw[15], raw[16], raw[17], raw[18], raw[19],
    ]);
    let payload_len = u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]) as usize;
    if payload_len == 0 || payload_len > MAX_MEDIA_PAYLOAD_BYTES {
        return Err(EvuiProtoError::InvalidVideoPacket("invalid payload length"));
    }
    if raw.len() != MEDIA_PACKET_HEADER_BYTES + payload_len {
        return Err(EvuiProtoError::InvalidVideoPacket("frame size mismatch"));
    }
    Ok(DecodedVideoPacket {
        pane,
        sequence,
        timestamp_us,
        key_frame: (flags & 1) != 0,
        payload: raw.slice(MEDIA_PACKET_HEADER_BYTES..),
    })
}

pub fn decode_audio_packet(raw: Bytes) -> Result<DecodedAudioPacket, EvuiProtoError> {
    if raw.len() < AUDIO_PACKET_HEADER_BYTES {
        return Err(EvuiProtoError::InvalidAudioPacket("shorter than 16-byte header"));
    }
    let magic = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if magic != AUDIO_PACKET_MAGIC || raw[4] != PROTOCOL_VERSION {
        return Err(EvuiProtoError::InvalidAudioPacket("bad magic or version"));
    }
    let reserved = u16::from_be_bytes([raw[14], raw[15]]);
    if reserved != 0 {
        return Err(EvuiProtoError::InvalidAudioPacket("non-zero reserved field"));
    }
    let channels = raw[5];
    let sample_rate = u16::from_be_bytes([raw[6], raw[7]]);
    let sequence = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let frame_count = u16::from_be_bytes([raw[12], raw[13]]);
    if !(1..=2).contains(&channels) || sample_rate < 8_000 || !(1..=4_096).contains(&frame_count) {
        return Err(EvuiProtoError::InvalidAudioPacket("audio parameters out of range"));
    }
    let payload_len = usize::from(frame_count) * usize::from(channels) * 2;
    if payload_len > MAX_AUDIO_PAYLOAD_BYTES || raw.len() != AUDIO_PACKET_HEADER_BYTES + payload_len {
        return Err(EvuiProtoError::InvalidAudioPacket("audio payload size mismatch"));
    }
    Ok(DecodedAudioPacket {
        sequence,
        sample_rate,
        channels,
        frame_count,
        payload: raw.slice(AUDIO_PACKET_HEADER_BYTES..),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentManifest {
    pub component: String,
    pub component_version: String,
    pub minimum_protocol_version: u16,
    pub maximum_protocol_version: u16,
    pub capabilities: Vec<String>,
}

impl ComponentManifest {
    pub fn tesla_native() -> Self {
        Self {
            component: "tesla-native".to_owned(),
            component_version: PRODUCT_VERSION.to_owned(),
            minimum_protocol_version: 1,
            maximum_protocol_version: 1,
            capabilities: vec![
                // Advertises raw WebSocket AVC stream capability so BridgeServer feeds LocalAvcStreamer directly
                "local-webcodecs".to_owned(),
                "touch".to_owned(),
                "multitouch-10".to_owned(),
                "key".to_owned(),
                // The phone hands typing over to the car only when this is offered.
                "floating-ime-v1".to_owned(),
                "voice-input-v1".to_owned(),
                "scroll".to_owned(),
                "receiver-stats-v1".to_owned(),
                "adaptive-display".to_owned(),
                "display-forms-v1".to_owned(),
                "native-workspace-shell-v1".to_owned(),
                "stream-state-v1".to_owned(),
                "audio-output-state-v1".to_owned(),
                "display-appearance-v1".to_owned(),
                "phone-confirmation-v1".to_owned(),
            ],
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDiscoveryManifest {
    pub product: String,
    pub schema_version: u8,
    pub device_id: String,
    pub device_name: String,
    pub protocol_version: u8,
    pub endpoint: String,
    pub web_url: String,
    pub pairing_mode: Option<String>,
    pub casting_enabled: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum OutboundControlMessage {
    #[serde(rename_all = "camelCase")]
    Hello {
        protocol_version: u8,
        client_id: String,
        component: ComponentManifest,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    PairApprovalRequest {
        protocol_version: u8,
        client_id: String,
        client_name: String,
        component: ComponentManifest,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    PairResume {
        protocol_version: u8,
        client_id: String,
        session_token: String,
        client_name: String,
        component: ComponentManifest,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    DisplayPreference {
        protocol_version: u8,
        pixel_width: u32,
        pixel_height: u32,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    DisplayAppearance {
        protocol_version: u8,
        dark_mode: bool,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    RequestKeyFrame {
        protocol_version: u8,
        #[serde(skip_serializing_if = "Option::is_none")]
        pane: Option<WorkspacePane>,
    },
    #[serde(rename_all = "camelCase")]
    Touch {
        protocol_version: u8,
        action: &'static str,
        pointer_id: u8,
        normalized_x: f32,
        normalized_y: f32,
        sent_at_ms: u64,
        pane: WorkspacePane,
    },
    #[serde(rename_all = "camelCase")]
    Key {
        protocol_version: u8,
        key_code: u16,
        sent_at_ms: u64,
        pane: WorkspacePane,
    },
    #[serde(rename_all = "camelCase")]
    ImeCommit {
        protocol_version: u8,
        text: String,
        perform_action: bool,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    ImeComposing {
        protocol_version: u8,
        text: String,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    ImeAction {
        protocol_version: u8,
        action: &'static str,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    VoiceStart {
        protocol_version: u8,
        session_id: String,
        target: &'static str,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    VoiceStop {
        protocol_version: u8,
        session_id: String,
        cancel: bool,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    Ping {
        protocol_version: u8,
        id: u32,
        sent_at_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    Pong {
        protocol_version: u8,
        id: u32,
        sent_at_ms: u64,
    },
    /// What the phone lowers its frame rate by. A value that is missing is not measured, never zero.
    #[serde(rename_all = "camelCase")]
    ReceiverStats {
        protocol_version: u8,
        transport: &'static str,
        fps: f64,
        fps_source: &'static str,
        decoded_fps: f64,
        target_fps: f64,
        bitrate_kbps: f64,
        decode_queue_size: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        decode_time_ms: Option<f64>,
        dropped_frame_percent: f64,
        recovery_count: u64,
        width: u32,
        height: u32,
        codec: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        round_trip_time_ms: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        jitter_ms: Option<f64>,
        stalled: bool,
        sent_at_ms: u64,
    },
    /// What the phone lowers its bit rate by. Once it has had one it expects them to go on.
    #[serde(rename_all = "camelCase")]
    NetworkQuality {
        protocol_version: u8,
        round_trip_time_ms: f64,
        jitter_ms: f64,
        stalled: bool,
        sent_at_ms: u64,
    },
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PhoneComponent {
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum InboundControlMessage {
    #[serde(rename_all = "camelCase")]
    PairPending {
        request_id: String,
        expires_in_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    PairResult {
        accepted: bool,
        session_token: Option<String>,
        reason: Option<String>,
        trust_revoked: Option<bool>,
        #[serde(default)]
        component: PhoneComponent,
    },
    #[serde(rename_all = "camelCase")]
    StreamConfig {
        codec: String,
        width: u32,
        height: u32,
        fps: f32,
        #[serde(default)]
        display_form: String,
        pane: Option<WorkspacePane>,
    },
    #[serde(rename_all = "camelCase")]
    StreamState {
        state: String,
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    AudioOutputState {
        output: String,
        enabled: bool,
    },
    #[serde(rename_all = "camelCase")]
    ImeState {
        visible: bool,
        input_kind: Option<String>,
        action: Option<String>,
        hint: Option<String>,
        package_name: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    VoiceState {
        session_id: String,
        phase: String,
        level: Option<f32>,
        text: Option<String>,
        detail: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Ping {
        id: u32,
    },
    Pong {
        id: u32,
    },
    #[serde(other)]
    Other,
}

/// Typing into the field the phone reported through `ProjectionSink::on_editor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImeCommand {
    /// Finished text; `then_action` presses the field's enter key right after it.
    Commit { text: String, then_action: bool },
    /// Shown underlined in the field until it is replaced. A commit keeps it, so clear it first.
    Composing(String),
    /// backspace, clear, enter, search, send, go, done, next or dismiss.
    Action(&'static str),
    /// The phone listens until the driver pauses. Only if the field said that the phone `hears`: an older one hangs up.
    Listen,
    StopListening { cancel: bool },
}

#[derive(Clone, Debug)]
pub enum EvuiClientCommand {
    Touch(NormalizedTouch),
    AndroidKeyCode(u16),
    Typing(ImeCommand),
    SetViewport { width: u32, height: u32 },
    SetDarkMode(bool),
    RequestKeyFrame,
    Disconnect,
}

#[derive(Clone, Debug)]
pub struct EvuiSessionConfig {
    pub ws_url: String,
    pub client_id: String,
    pub client_name: String,
    pub remembered_token: Option<String>,
    pub initial_viewport: (u32, u32),
    /// Phone wall clock minus car wall clock. The phone drops pairing and input messages stamped more than
    /// 10 s behind its own clock, and the car's clock drifts when it has been offline.
    pub clock_offset_ms: i64,
}

/// Close codes `BridgeServer.kt` uses when the phone side ended the session on purpose.
pub const CLOSE_DISCONNECTED_ON_PHONE: u16 = 4005;
pub const CLOSE_PAGE_REPLACED: u16 = 4006;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvuiSessionEnd {
    /// The driver pressed disconnect on the car screen.
    LocalRequest,
    /// The phone user disconnected, or another receiver took over: do not reconnect by itself.
    EndedByPhone,
    /// The transport dropped; reconnecting is appropriate.
    LinkLost,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);
/// Pings are answered every second, so this much silence is not a quiet moment.
const SILENT_AFTER: Duration = Duration::from_millis(2500);
const STALL_TIMEOUT: Duration = Duration::from_secs(12);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(70);

/// Round trips of the last few pings.
#[derive(Default)]
struct Echo {
    pending: std::collections::VecDeque<(u32, tokio::time::Instant)>,
    recent: std::collections::VecDeque<f64>,
    weak: bool,
}

impl Echo {
    fn sent(&mut self, id: u32) {
        self.pending.push_back((id, tokio::time::Instant::now()));
        if self.pending.len() > 15 {
            self.pending.pop_front();
        }
    }

    fn answered(&mut self, id: u32) {
        let Some(at) = self.pending.iter().position(|(sent, _)| *sent == id) else { return };
        let (_, sent) = self.pending[at];
        self.pending.drain(..=at); // Answers come in order; the ones before got lost with an older connection state.
        self.recent.push_back(sent.elapsed().as_secs_f64() * 1000.0);
        if self.recent.len() > 6 {
            self.recent.pop_front();
        }
    }

    /// The last round trip, and how much they differ.
    fn round_trip(&self) -> Option<(f64, f64)> {
        let last = *self.recent.back()?;
        let most = self.recent.iter().copied().fold(f64::MIN, f64::max);
        let least = self.recent.iter().copied().fold(f64::MAX, f64::min);
        Some((last, most - least))
    }

    fn stalled(&self) -> bool {
        self.pending.front().is_some_and(|(_, sent)| sent.elapsed() > Duration::from_secs(5))
    }

    /// The middle of the last round trips, so that one slow answer does not count. Weak ends well below where it starts.
    fn health(&mut self) -> LinkHealth {
        let mut sorted: Vec<f64> = self.recent.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        if let (true, Some(middle)) = (sorted.len() >= 4, sorted.get(sorted.len() / 2)) {
            self.weak = *middle > if self.weak { 100.0 } else { 180.0 };
        }
        if self.weak { LinkHealth::Weak } else { LinkHealth::Good }
    }
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The phone's wall clock. Counted on from the start of the session instead of read from the car's clock every time: the
/// car corrects its own clock once it is online, and the phone would then drop every touch as too old.
struct PhoneClock {
    start_ms: u64,
    since: tokio::time::Instant,
}

impl PhoneClock {
    fn new(car_now_ms: u64, offset_ms: i64) -> Self {
        Self { start_ms: car_now_ms.saturating_add_signed(offset_ms), since: tokio::time::Instant::now() }
    }

    fn now_ms(&self) -> u64 {
        self.start_ms + self.since.elapsed().as_millis() as u64
    }
}

/// Connect to an EVUI Android phone (`ws://<phone>:8787/ws/signal`), complete pairing or
/// token resume, and stream zero-copy Annex-B H.264/HEVC + 48kHz PCM into `ProjectionSink`.
pub async fn run_evui_session(
    cfg: EvuiSessionConfig,
    sink: Arc<dyn ProjectionSink>,
    mut cmd_rx: mpsc::Receiver<EvuiClientCommand>,
    mut on_new_token: impl FnMut(String) + Send,
) -> Result<EvuiSessionEnd, EvuiProtoError> {
    sink.on_lifecycle(ProtocolKind::Evui, SessionLifecycle::Connecting);
    let clock = PhoneClock::new(now_epoch_ms(), cfg.clock_offset_ms);
    let phone_now_ms = || clock.now_ms();
    // Nagle would hold back small touch packets behind unacknowledged ones.
    let (ws_stream, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async_with_config(&cfg.ws_url, None, true))
        .await
        .map_err(|_| EvuiProtoError::ConnectTimeout)??;
    let (mut write, mut read) = ws_stream.split();

    let manifest = ComponentManifest::tesla_native();
    let hello = OutboundControlMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_id: cfg.client_id.clone(),
        component: manifest.clone(),
        sent_at_ms: phone_now_ms(),
    };
    write.send(Message::Text(serde_json::to_string(&hello)?.into())).await?;

    let auth_msg = if let Some(token) = cfg.remembered_token.clone() {
        OutboundControlMessage::PairResume {
            protocol_version: PROTOCOL_VERSION,
            client_id: cfg.client_id.clone(),
            session_token: token,
            client_name: cfg.client_name.clone(),
            component: manifest,
            sent_at_ms: phone_now_ms(),
        }
    } else {
        sink.on_lifecycle(ProtocolKind::Evui, SessionLifecycle::Pairing);
        OutboundControlMessage::PairApprovalRequest {
            protocol_version: PROTOCOL_VERSION,
            client_id: cfg.client_id.clone(),
            client_name: cfg.client_name.clone(),
            component: manifest,
            sent_at_ms: phone_now_ms(),
        }
    };
    write.send(Message::Text(serde_json::to_string(&auth_msg)?.into())).await?;

    let mut h264_injector = H264AnnexBInjector::new();
    let mut hevc_injector = evui_media_bus::HevcAnnexBInjector::new();
    let mut active_codec = VideoCodecKind::H264;
    let mut audio_announced = false;
    let mut paired = false;
    let mut hears = false;
    let mut takes_appearance = false;
    let mut pending_dark_mode: Option<bool> = None;
    let mut listening = String::new();
    let mut end = EvuiSessionEnd::LinkLost;
    let mut last_received = tokio::time::Instant::now();
    let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ping_id = 0u32;
    let mut echo = Echo::default();
    let mut health = LinkHealth::Good;
    let mut takes_stats = false;
    let mut format: Option<VideoStreamConfig> = None;
    let mut rest = rest::Rest::new(tokio::time::Instant::now());
    // Fingers that went down on an old picture. Sent, they would all count at once when the phone is back.
    let mut too_late = [false; 10];

    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                // A phone that walks out of Wi-Fi range never closes the socket; only silence shows it.
                // Before pairing the phone ignores pings, and its own 60 s deadline closes the socket.
                let limit = if paired { STALL_TIMEOUT } else { APPROVAL_TIMEOUT };
                if last_received.elapsed() > limit {
                    return Err(EvuiProtoError::LinkStalled);
                }
                if paired {
                    ping_id = ping_id.wrapping_add(1);
                    let ping = OutboundControlMessage::Ping {
                        protocol_version: PROTOCOL_VERSION,
                        id: ping_id,
                        sent_at_ms: phone_now_ms(),
                    };
                    write.send(Message::Text(serde_json::to_string(&ping)?.into())).await?;
                    echo.sent(ping_id);
                    let now = if last_received.elapsed() > SILENT_AFTER { LinkHealth::Silent } else { echo.health() };
                    if std::mem::replace(&mut health, now) != now {
                        sink.on_link(ProtocolKind::Evui, now);
                    }
                    // Asked in any case: the numbers are for the time since the last question.
                    let playback = sink.playback();
                    if let Some(p) = &playback && ping_id.is_multiple_of(30) {
                        tracing::info!(
                            shown_fps = p.shown_fps.round(),
                            decoded_fps = p.decoded_fps.round(),
                            asked_fps = format.as_ref().map(|f| f.fps),
                            in_car_ms = p.latency_ms.map(f64::round),
                            waiting = p.waiting,
                            dropped_percent = p.dropped_percent.round(),
                            recoveries = p.recoveries,
                            kbit_per_s = p.kbit_per_s.round(),
                            round_trip_ms = echo.round_trip().map(|(last, _)| last.round()),
                            "picture, over the last second"
                        );
                    }
                    if takes_stats {
                        let (round_trip, stalled) = (echo.round_trip(), echo.stalled());
                        if let (Some(p), Some(f)) = (playback, &format) {
                            let stats = OutboundControlMessage::ReceiverStats {
                                protocol_version: PROTOCOL_VERSION,
                                transport: "websocket",
                                fps: p.shown_fps.min(240.0),
                                fps_source: "presented",
                                decoded_fps: p.decoded_fps.min(240.0),
                                target_fps: f64::from(f.fps.min(240)),
                                bitrate_kbps: p.kbit_per_s.min(1_000_000.0),
                                decode_queue_size: p.waiting.min(240),
                                decode_time_ms: p.latency_ms.map(|ms| ms.min(10_000.0)),
                                dropped_frame_percent: p.dropped_percent.clamp(0.0, 100.0),
                                recovery_count: p.recoveries,
                                width: f.width,
                                height: f.height,
                                codec: f.rfc6381_codec.chars().take(100).collect(),
                                round_trip_time_ms: round_trip.map(|(last, _)| last),
                                jitter_ms: round_trip.map(|(_, jitter)| jitter),
                                stalled,
                                sent_at_ms: phone_now_ms(),
                            };
                            write.send(Message::Text(serde_json::to_string(&stats)?.into())).await?;
                        }
                        if let Some((round_trip_time_ms, jitter_ms)) = round_trip {
                            let quality = OutboundControlMessage::NetworkQuality {
                                protocol_version: PROTOCOL_VERSION,
                                round_trip_time_ms,
                                jitter_ms,
                                stalled,
                                sent_at_ms: phone_now_ms(),
                            };
                            write.send(Message::Text(serde_json::to_string(&quality)?.into())).await?;
                        }
                    }
                }
            }
            () = tokio::time::sleep_until(rest.due().unwrap_or(last_received)), if rest.due().is_some() && format.is_some() && health != LinkHealth::Silent => {
                rest.asked(tokio::time::Instant::now());
                let msg = OutboundControlMessage::RequestKeyFrame { protocol_version: PROTOCOL_VERSION, pane: Some(WorkspacePane::Primary) };
                write.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    end = EvuiSessionEnd::LocalRequest;
                    break;
                };
                match cmd {
                    EvuiClientCommand::Touch(t) => {
                        let late = &mut too_late[usize::from(t.pointer_id.min(9))];
                        if t.phase == TouchPhase::Down {
                            *late = last_received.elapsed() > SILENT_AFTER;
                        }
                        if *late {
                            continue;
                        }
                        if matches!(t.phase, TouchPhase::Up | TouchPhase::Cancel) {
                            rest.tap(tokio::time::Instant::now());
                        }
                        let action = match t.phase {
                            TouchPhase::Down => "down",
                            TouchPhase::Move => "move",
                            TouchPhase::Up => "up",
                            TouchPhase::Cancel => "cancel",
                        };
                        let msg = OutboundControlMessage::Touch {
                            protocol_version: PROTOCOL_VERSION,
                            action,
                            pointer_id: t.pointer_id.min(9),
                            normalized_x: t.x.clamp(0.0, 1.0),
                            normalized_y: t.y.clamp(0.0, 1.0),
                            sent_at_ms: phone_now_ms(),
                            pane: WorkspacePane::Primary,
                        };
                        write.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                    }
                    EvuiClientCommand::AndroidKeyCode(key_code) => {
                        rest.tap(tokio::time::Instant::now());
                        let msg = OutboundControlMessage::Key {
                            protocol_version: PROTOCOL_VERSION,
                            key_code,
                            sent_at_ms: phone_now_ms(),
                            pane: WorkspacePane::Primary,
                        };
                        write.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                    }
                    EvuiClientCommand::Typing(command) => {
                        rest.tap(tokio::time::Instant::now());
                        let (protocol_version, sent_at_ms) = (PROTOCOL_VERSION, phone_now_ms());
                        let msg = match command {
                            ImeCommand::Commit { text, then_action } => {
                                OutboundControlMessage::ImeCommit { protocol_version, text, perform_action: then_action, sent_at_ms }
                            }
                            ImeCommand::Composing(text) => OutboundControlMessage::ImeComposing { protocol_version, text, sent_at_ms },
                            ImeCommand::Action(action) => OutboundControlMessage::ImeAction { protocol_version, action, sent_at_ms },
                            ImeCommand::Listen => {
                                listening = format!("car-voice-{sent_at_ms}");
                                OutboundControlMessage::VoiceStart { protocol_version, session_id: listening.clone(), target: "ime", sent_at_ms }
                            }
                            ImeCommand::StopListening { cancel } => {
                                OutboundControlMessage::VoiceStop { protocol_version, session_id: listening.clone(), cancel, sent_at_ms }
                            }
                        };
                        write.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                    }
                    EvuiClientCommand::SetViewport { width, height } => {
                        let msg = OutboundControlMessage::DisplayPreference {
                            protocol_version: PROTOCOL_VERSION,
                            pixel_width: width,
                            pixel_height: height,
                            sent_at_ms: phone_now_ms(),
                        };
                        write.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                    }
                    EvuiClientCommand::SetDarkMode(dark_mode) => {
                        pending_dark_mode = Some(dark_mode);
                        if paired && takes_appearance {
                            let msg = OutboundControlMessage::DisplayAppearance {
                                protocol_version: PROTOCOL_VERSION,
                                dark_mode,
                                sent_at_ms: phone_now_ms(),
                            };
                            write.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                        }
                    }
                    EvuiClientCommand::RequestKeyFrame => {
                        let msg = OutboundControlMessage::RequestKeyFrame {
                            protocol_version: PROTOCOL_VERSION,
                            pane: Some(WorkspacePane::Primary),
                        };
                        write.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                    }
                    EvuiClientCommand::Disconnect => {
                        let _ = write.close().await;
                        end = EvuiSessionEnd::LocalRequest;
                        break;
                    }
                }
            }
            maybe_in = read.next() => {
                let Some(frame) = maybe_in else { break; };
                last_received = tokio::time::Instant::now();
                if health == LinkHealth::Silent {
                    health = LinkHealth::Good;
                    echo.recent.clear(); // They would tell of the gap for seconds.
                    sink.on_link(ProtocolKind::Evui, health);
                }
                match frame? {
                    Message::Binary(bin) => {
                        if bin.len() >= 4 {
                            let magic = u32::from_be_bytes([bin[0], bin[1], bin[2], bin[3]]);
                            if magic == MEDIA_PACKET_MAGIC {
                                let pkt = decode_video_packet(bin)?;
                                if pkt.pane == WorkspacePane::Secondary {
                                    continue;
                                }
                                rest.picture(last_received, pkt.timestamp_us);
                                let processed = {
                                    let res = match active_codec {
                                        VideoCodecKind::H264 => h264_injector.process_access_unit(pkt.payload),
                                        VideoCodecKind::Hevc => hevc_injector.process_access_unit(pkt.payload),
                                    };
                                    match res {
                                        Ok(Some(pair)) => Some(pair),
                                        Ok(None) => None,
                                        Err(_) => {
                                            let req = OutboundControlMessage::RequestKeyFrame {
                                                protocol_version: PROTOCOL_VERSION,
                                                pane: Some(WorkspacePane::Primary),
                                            };
                                            let _ = write.send(Message::Text(serde_json::to_string(&req)?.into())).await;
                                            None
                                        }
                                    }
                                };
                                if let Some((key_frame, payload)) = processed {
                                    sink.on_video_frame(EncodedVideoFrame {
                                        protocol: ProtocolKind::Evui,
                                        codec: active_codec,
                                        sequence: pkt.sequence,
                                        timestamp_us: pkt.timestamp_us,
                                        key_frame,
                                        annex_b: payload,
                                    });
                                }
                            } else if magic == AUDIO_PACKET_MAGIC {
                                let pkt = decode_audio_packet(bin)?;
                                if !audio_announced {
                                    audio_announced = true;
                                    sink.on_audio_config(AudioStreamConfig {
                                        protocol: ProtocolKind::Evui,
                                        role: AudioChannelRole::Media,
                                        codec: AudioCodecKind::PcmS16Le,
                                        sample_rate: u32::from(pkt.sample_rate),
                                        channels: pkt.channels,
                                    });
                                }
                                sink.on_audio_frame(AudioFrame {
                                    protocol: ProtocolKind::Evui,
                                    role: AudioChannelRole::Media,
                                    codec: AudioCodecKind::PcmS16Le,
                                    sample_rate: u32::from(pkt.sample_rate),
                                    channels: pkt.channels,
                                    sequence: pkt.sequence,
                                    timestamp_us: now_epoch_ms() * 1_000,
                                    payload: pkt.payload,
                                });
                            }
                        }
                    }
                    Message::Text(txt) => {
                        if let Ok(ctrl) = serde_json::from_str::<InboundControlMessage>(&txt) {
                            match ctrl {
                                InboundControlMessage::PairPending { .. } => {
                                    sink.on_lifecycle(ProtocolKind::Evui, SessionLifecycle::Pairing);
                                }
                                InboundControlMessage::PairResult { accepted, session_token, reason, trust_revoked, component } => {
                                    if !accepted {
                                        let detail = reason.unwrap_or_else(|| "手机端拒绝了连接".to_owned());
                                        sink.on_lifecycle(ProtocolKind::Evui, SessionLifecycle::Failed(detail.clone()));
                                        return Err(EvuiProtoError::PairingRejected {
                                            reason: detail,
                                            trust_revoked: trust_revoked.unwrap_or(false),
                                        });
                                    }
                                    paired = true;
                                    takes_stats = component.capabilities.iter().any(|c| c == "receiver-stats-v1");
                                    hears = component.capabilities.iter().any(|c| c == "voice-input-v1");
                                    takes_appearance = component.capabilities.iter().any(|c| c == "display-appearance-v1");
                                    if let Some(tok) = session_token {
                                        on_new_token(tok);
                                    }
                                    let (vw, vh) = cfg.initial_viewport;
                                    let pref = OutboundControlMessage::DisplayPreference {
                                        protocol_version: PROTOCOL_VERSION,
                                        pixel_width: vw,
                                        pixel_height: vh,
                                        sent_at_ms: phone_now_ms(),
                                    };
                                    write.send(Message::Text(serde_json::to_string(&pref)?.into())).await?;
                                    if takes_appearance && let Some(dark_mode) = pending_dark_mode {
                                        let app = OutboundControlMessage::DisplayAppearance {
                                            protocol_version: PROTOCOL_VERSION,
                                            dark_mode,
                                            sent_at_ms: phone_now_ms(),
                                        };
                                        write.send(Message::Text(serde_json::to_string(&app)?.into())).await?;
                                    }
                                    sink.on_lifecycle(ProtocolKind::Evui, SessionLifecycle::Streaming);
                                }
                                InboundControlMessage::StreamConfig { codec, width, height, fps, display_form, pane } => {
                                    if pane == Some(WorkspacePane::Secondary) {
                                        continue;
                                    }
                                    active_codec = if codec.starts_with("hev1") || codec.starts_with("hvc1") {
                                        VideoCodecKind::Hevc
                                    } else {
                                        VideoCodecKind::H264
                                    };
                                    h264_injector = H264AnnexBInjector::new();
                                    hevc_injector = evui_media_bus::HevcAnnexBInjector::new();
                                    let config = VideoStreamConfig {
                                        protocol: ProtocolKind::Evui,
                                        codec: active_codec,
                                        rfc6381_codec: codec,
                                        width,
                                        height,
                                        fps: fps.round().max(1.0) as u32,
                                        mirrored: display_form == "phone-mirror",
                                    };
                                    format = Some(config.clone());
                                    sink.on_video_config(config);
                                    let req = OutboundControlMessage::RequestKeyFrame {
                                        protocol_version: PROTOCOL_VERSION,
                                        pane: Some(WorkspacePane::Primary),
                                    };
                                    write.send(Message::Text(serde_json::to_string(&req)?.into())).await?;
                                }
                                InboundControlMessage::StreamState { state, reason } => {
                                    let notice = (state != "streaming").then_some(reason).flatten();
                                    sink.on_notice(ProtocolKind::Evui, notice);
                                }
                                InboundControlMessage::AudioOutputState { output, enabled } => {
                                    // `PlaybackAudioOutput`: phone, browser or both.
                                    sink.on_phone_muted(ProtocolKind::Evui, enabled && output == "browser");
                                }
                                InboundControlMessage::ImeState { visible, input_kind, action, hint, package_name } => {
                                    let editor = visible.then(|| TextEditor {
                                        kind: input_kind.unwrap_or_else(|| "text".to_owned()),
                                        action: action.unwrap_or_else(|| "none".to_owned()),
                                        hint,
                                        app: package_name,
                                        hears,
                                    });
                                    sink.on_editor(ProtocolKind::Evui, editor);
                                }
                                // The phone also reports what its own microphone button hears.
                                InboundControlMessage::VoiceState { session_id, .. } if session_id != listening => {}
                                InboundControlMessage::VoiceState { phase, level, text, detail, .. } => {
                                    let speech = match (phase.as_str(), text) {
                                        // Sent as if it had been said.
                                        ("listening", Some(text)) if text.starts_with("首次自动下载") => Speech::Preparing(text),
                                        ("listening", text) => Speech::Listening { level, text },
                                        ("processing", _) => Speech::Thinking,
                                        ("final", text) => Speech::Heard(text.unwrap_or_default()),
                                        ("cancelled", _) => Speech::Cancelled,
                                        _ => Speech::Failed(detail.unwrap_or_else(|| "手机暂时不能识别语音".to_owned())),
                                    };
                                    sink.on_speech(ProtocolKind::Evui, speech);
                                }
                                InboundControlMessage::Ping { id } => {
                                    let pong = OutboundControlMessage::Pong {
                                        protocol_version: PROTOCOL_VERSION,
                                        id,
                                        sent_at_ms: phone_now_ms(),
                                    };
                                    write.send(Message::Text(serde_json::to_string(&pong)?.into())).await?;
                                }
                                InboundControlMessage::Pong { id } => echo.answered(id),
                                InboundControlMessage::Other => {}
                            }
                        }
                    }
                    Message::Close(frame) => {
                        let code = frame.map(|f| u16::from(f.code));
                        if matches!(code, Some(CLOSE_DISCONNECTED_ON_PHONE | CLOSE_PAGE_REPLACED)) {
                            end = EvuiSessionEnd::EndedByPhone;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    sink.on_lifecycle(ProtocolKind::Evui, SessionLifecycle::Stopped);
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touches_stay_fresh_when_the_car_corrects_its_clock() {
        // The car started out in 1970, five minutes behind the phone. What its clock says later does not matter.
        let clock = PhoneClock::new(1_000_000, 300_000);
        let first = clock.now_ms();
        assert!((1_300_000..1_301_000).contains(&first));
        std::thread::sleep(Duration::from_millis(30));
        assert!((30..1_000).contains(&(clock.now_ms() - first)));
    }

    #[test]
    fn one_slow_answer_does_not_make_a_weak_link() {
        let mut echo = Echo::default();
        let mut after = |ms: &[f64]| {
            echo.recent.extend(ms);
            while echo.recent.len() > 6 {
                echo.recent.pop_front();
            }
            echo.health()
        };
        assert_eq!(after(&[5.0, 6.0, 900.0, 5.0, 7.0]), LinkHealth::Good);
        assert_eq!(after(&[300.0, 250.0, 400.0, 220.0]), LinkHealth::Weak);
        assert_eq!(after(&[150.0, 150.0, 150.0, 150.0]), LinkHealth::Weak, "not back and forth around one value");
        assert_eq!(after(&[20.0, 20.0, 20.0, 20.0]), LinkHealth::Good);
    }

    #[test]
    fn video_packet_roundtrip_matches_ts_spec() {
        let orig = DecodedVideoPacket {
            pane: WorkspacePane::Primary,
            sequence: 42,
            timestamp_us: 123_456_789,
            key_frame: true,
            payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88]),
        };
        let wire = encode_video_packet(&orig).unwrap();
        assert_eq!(wire.len(), 24 + 6);
        assert_eq!(&wire[0..4], &0x5244_5631u32.to_be_bytes());
        let decoded = decode_video_packet(wire).unwrap();
        assert_eq!(decoded, orig);
    }

    #[test]
    fn audio_packet_decodes_48khz_stereo_5ms_frame() {
        let pcm_bytes = 240usize * 4; // 240 stereo S16 frames = 960 bytes
        let mut wire = BytesMut::with_capacity(16 + pcm_bytes);
        wire.put_u32(AUDIO_PACKET_MAGIC);
        wire.put_u8(PROTOCOL_VERSION);
        wire.put_u8(2);
        wire.put_u16(48_000);
        wire.put_u32(7);
        wire.put_u16(240);
        wire.put_u16(0);
        wire.put_bytes(0x55, pcm_bytes);

        let pkt = decode_audio_packet(wire.freeze()).unwrap();
        assert_eq!(pkt.sample_rate, 48_000);
        assert_eq!(pkt.channels, 2);
        assert_eq!(pkt.frame_count, 240);
        assert_eq!(pkt.payload.len(), 960);
    }
}
