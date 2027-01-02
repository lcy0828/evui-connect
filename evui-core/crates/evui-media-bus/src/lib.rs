//! Protocol-neutral zero-copy projection bus shared by EVUI, Wireless CarPlay, and Wireless CarLife+.
//!
//! All protocol backends deliver compressed Annex-B H.264/HEVC frames (never decoded bitmaps)
//! so both the rooted Tesla VA-API X11 presenter and future Android NDK passthrough operate
//! with zero transcoding and zero intermediate frame buffers.

use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MAX_ANNEX_B_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_PARAM_SET_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProtocolKind {
    Evui,
    CarPlay,
    CarLife,
    AndroidAuto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodecKind {
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioCodecKind {
    PcmS16Le,
    PcmS16Be,
    AacLc,
    Opus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioChannelRole {
    Media,
    NavigationTts,
    VoicePrompt,
    Telephony,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoStreamConfig {
    pub protocol: ProtocolKind,
    pub codec: VideoCodecKind,
    pub rfc6381_codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The phone shows its own screen as it is held, and fills up what is missing to this format with black.
    pub mirrored: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStreamConfig {
    pub protocol: ProtocolKind,
    pub role: AudioChannelRole,
    pub codec: AudioCodecKind,
    pub sample_rate: u32,
    pub channels: u8,
}

#[derive(Clone, Debug)]
pub struct EncodedVideoFrame {
    pub protocol: ProtocolKind,
    pub codec: VideoCodecKind,
    pub sequence: u32,
    pub timestamp_us: u64,
    pub key_frame: bool,
    /// Complete Annex-B access unit. IDR keyframes are guaranteed to start with SPS+PPS(+VPS).
    pub annex_b: Bytes,
}

#[derive(Clone, Debug)]
pub struct AudioFrame {
    pub protocol: ProtocolKind,
    pub role: AudioChannelRole,
    pub codec: AudioCodecKind,
    pub sample_rate: u32,
    pub channels: u8,
    pub sequence: u32,
    pub timestamp_us: u64,
    pub payload: Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormalizedTouch {
    pub phase: TouchPhase,
    pub pointer_id: u8,
    /// Clamped to `[0.0, 1.0]`.
    pub x: f32,
    /// Clamped to `[0.0, 1.0]`.
    pub y: f32,
    pub timestamp_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SemanticKey {
    Home,
    Back,
    MediaPlayPause,
    MediaPlay,
    MediaPause,
    MediaNext,
    MediaPrevious,
    CallAccept,
    CallReject,
    VoiceShortNative,
    VoiceLongAssistant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VehicleGear {
    #[default]
    Unknown,
    Park,
    Reverse,
    Neutral,
    Drive,
}

/// Active Tesla CenterDisplay layout mode controlled by `qtcar-plugin` `LayoutController`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HeadunitViewportLayout {
    /// Hidden while reversing (`Gear::Reverse`) or covered by `CameraPopup` / other foreground app.
    Hidden,
    /// Right-hand split view (`1180x1040`), exposing the left Tesla 3D cluster / AP alert / park assist.
    RightSplit,
    /// Full-width driving/parked view (`1920x1040` at `(0, 60)` between top status bar and bottom dock,
    /// paired with EvuiOS top status bar speed telemetry when driving).
    FullWidth,
    /// Driving widescreen (`1730x1040`) paired with a flush `190x1040` minimalist digital cluster strip
    /// rendered atomically inside the same `1920x1040` presenter window (auto-mirrored for RHD).
    SideCluster,
}

impl HeadunitViewportLayout {
    /// The phone's picture fills the projection area of the window.
    pub const fn dimensions(self) -> Option<(u32, u32)> {
        match self {
            Self::Hidden => None,
            Self::RightSplit => Some((1180, 1040)),
            Self::SideCluster => Some((1730, 1040)),
            Self::FullWidth => Some((1920, 1040)),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hidden => "hidden",
            Self::RightSplit => "right_split",
            Self::SideCluster => "side_cluster",
            Self::FullWidth => "full_width",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhoneCallState {
    #[default]
    None,
    Ringing,
    Active,
}

/// High-level CarPlay iAP2 RouteGuidance (`0x5201` param 1) navigation session state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteGuidanceState {
    #[default]
    Idle,
    Active,
    Arrived,
    Loading,
    Locating,
    Rerouting,
    Proceeding,
}

/// Single lane arrow guidance element from CarPlay iAP2 `0x5204` (`LaneInformation` group 2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuidanceLane {
    pub position: u16,
    /// Possible arrow headings in degrees (`0` straight, `-90` left, `+90` right, `180` U-turn).
    pub angles: Vec<i16>,
    /// `0` = not recommended, `1` = usable, `2` = preferred.
    pub status: u8,
}

/// Live media playback metadata reported by CarPlay iAP2 `NowPlayingUpdates (0x5001)` (or other protocols).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowPlayingSnapshot {
    pub active: bool,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub app_name: Option<String>,
    pub playing: bool,
    pub duration_ms: Option<u32>,
    pub elapsed_ms: Option<u32>,
    pub updated_at_ms: u64,
}

/// Live turn-by-turn navigation guidance reported by Apple Maps / AMap / Baidu Maps over CarPlay iAP2 (`0x5201..0x5204`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteGuidanceSnapshot {
    pub active: bool,
    pub state: RouteGuidanceState,
    pub source_app: Option<String>,
    pub current_road: Option<String>,
    pub destination: Option<String>,
    pub remaining_m: Option<u32>,
    pub remaining_s: Option<u64>,
    pub next_maneuver_m: Option<u32>,
    pub next_maneuver_display: Option<String>,
    /// Apple iAP2 maneuver type enum (`0x5202` param 3), e.g. `1`=left, `2`=right, `3`=straight, `4`=u-turn.
    pub maneuver_type: Option<u8>,
    pub instruction: Option<String>,
    pub after_road: Option<String>,
    pub exit_info: Option<String>,
    pub lane_description: Option<String>,
    pub lanes: Vec<GuidanceLane>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpsFix {
    pub utc_ms: u64,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub altitude_m: Option<f32>,
    pub hdop: Option<f32>,
    pub satellites: Option<u8>,
    pub speed_mps: Option<f32>,
    pub course_deg: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutopilotMode {
    #[default]
    Off,
    Tacc,
    Autosteer,
    Fsd,
}

impl AutopilotMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fsd" | "noa" | "navigate" => Self::Fsd,
            "autosteer" | "ap" | "active" => Self::Autosteer,
            "tacc" | "acc" | "cruise" => Self::Tacc,
            _ => Self::Off,
        }
    }

    pub const fn is_engaged(self) -> bool {
        !matches!(self, Self::Off)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VehicleTelemetry {
    pub gear: VehicleGear,
    pub speed_mps: Option<f32>,
    pub soc_percent: Option<f32>,
    pub rated_range_km: Option<f32>,
    pub energy_wh: Option<f32>,
    pub capacity_wh: Option<f32>,
    pub charging: Option<bool>,
    pub outside_c: Option<f32>,
    pub inside_c: Option<f32>,
    pub gps: Option<GpsFix>,
    pub left_turn_signal: bool,
    pub right_turn_signal: bool,
    pub autopilot_active: bool,
    pub autopilot_mode: AutopilotMode,
    pub cruise_set_kph: Option<u16>,
    pub speed_limit_kph: Option<u16>,
    pub power_kw: Option<i16>,
    pub speed_unit_mph: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MicCaptureRequest {
    pub sample_rate: u32,
    pub samples_per_frame: u16,
    pub opus: bool,
}

#[derive(Clone, Debug)]
pub struct MicFrame {
    pub samples: u16,
    pub opus: bool,
    pub payload: Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VehicleStateSnapshot {
    pub gear: VehicleGear,
    pub layout: HeadunitViewportLayout,
    pub dark_mode: bool,
    pub blind_spot_camera_showing: bool,
    pub park_assist_active: bool,
    pub driver_alert_active: bool,
}

impl Default for VehicleStateSnapshot {
    fn default() -> Self {
        Self {
            gear: VehicleGear::Park,
            layout: HeadunitViewportLayout::FullWidth,
            dark_mode: true,
            blind_spot_camera_showing: false,
            park_assist_active: false,
            driver_alert_active: false,
        }
    }
}

impl VehicleStateSnapshot {
    /// Parked video (AirPlay Video-in-Car / DLNA) is strictly permitted only in Park gear.
    pub const fn parked_video_allowed(&self) -> bool {
        matches!(self.gear, VehicleGear::Park)
    }

    /// Cluster alerts or ultrasonic/vision proximity alerts require shrinking from FullWidth to RightSplit.
    pub const fn requires_cluster_visibility(&self) -> bool {
        self.park_assist_active || self.driver_alert_active
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionLifecycle {
    Idle,
    Discovering,
    Pairing,
    Connecting,
    Streaming,
    Reconnecting,
    Stopped,
    Failed(String),
}

/// A text field on the phone that waits for typing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEditor {
    /// text, number, phone, password, uri or email.
    pub kind: String,
    /// What its enter key does: search, send, go, next, done or none.
    pub action: String,
    pub hint: Option<String>,
    /// Package name of the app it is in.
    pub app: Option<String>,
    /// The phone can listen and write what it hears into this field.
    pub hears: bool,
}

/// What the phone reports while it listens. It puts the words into the field by itself.
#[derive(Clone, Debug, PartialEq)]
pub enum Speech {
    /// Loudness from 0 to 1 and the words so far, each only when it is news.
    Listening { level: Option<f32>, text: Option<String> },
    /// Not listening yet, and why.
    Preparing(String),
    Thinking,
    /// The words that are now in the field; empty if there were none.
    Heard(String),
    Cancelled,
    /// In the phone's own words.
    Failed(String),
}

/// How the car copes with the picture, since the last time somebody asked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Playback {
    pub decoded_fps: f64,
    pub shown_fps: f64,
    pub kbit_per_s: f64,
    /// From arrival in the car to the decoded picture. Unknown while nothing moves.
    pub latency_ms: Option<f64>,
    /// Pictures that wait behind the one being decoded.
    pub waiting: usize,
    pub dropped_percent: f64,
    /// How often the car had to skip ahead to a fresh picture, in total.
    pub recoveries: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinkHealth {
    #[default]
    Good,
    /// Slow answers. The phone sends a smaller picture then.
    Weak,
    /// No answer at all. What is on the screen is old.
    Silent,
}

pub trait ProjectionSink: Send + Sync {
    fn on_lifecycle(&self, protocol: ProtocolKind, state: SessionLifecycle);
    fn on_video_config(&self, config: VideoStreamConfig);
    fn on_video_frame(&self, frame: EncodedVideoFrame);
    fn on_audio_config(&self, config: AudioStreamConfig);
    fn on_audio_frame(&self, frame: AudioFrame);
    /// Human-readable explanation from the phone while no picture is flowing; `None` clears it.
    fn on_notice(&self, _protocol: ProtocolKind, _notice: Option<String>) {}
    /// Whether the phone has stopped playing its sound itself, because a browser is supposed to.
    fn on_phone_muted(&self, _protocol: ProtocolKind, _muted: bool) {}
    /// The field to type into, or `None` once there is none. The phone shows no keyboard of its own.
    fn on_editor(&self, _protocol: ProtocolKind, _editor: Option<TextEditor>) {}
    fn on_speech(&self, _protocol: ProtocolKind, _speech: Speech) {}
    fn on_link(&self, _protocol: ProtocolKind, _health: LinkHealth) {}
    /// Asked once a second, for phones that adapt the picture to it.
    fn playback(&self) -> Option<Playback> {
        None
    }
    /// CarPlay OEM icon tapped (`requestUI`) — minimize/return to car UI.
    fn on_request_home(&self, _protocol: ProtocolKind) {}
    /// CarPlay Siri/telephony requested cabin microphone capture (`Some`) or stopped it (`None`).
    fn on_mic_control(&self, _protocol: ProtocolKind, _req: Option<MicCaptureRequest>) {}
    /// CarPlay iAP2 call state update (ringing / active / idle) for steering-wheel call keys.
    fn on_phone_call_state(&self, _protocol: ProtocolKind, _state: PhoneCallState) {}
    /// Connected peer device display name learned during session handshake (e.g. iPhone name from RTSP SETUP).
    fn on_peer_name(&self, _protocol: ProtocolKind, _name: String) {}
    /// CarPlay iAP2 Route Guidance turn-by-turn update (`0x5201..0x5204`); `None` clears active guidance.
    fn on_route_guidance(&self, _protocol: ProtocolKind, _guidance: Option<RouteGuidanceSnapshot>) {}
    /// CarPlay iAP2 Now Playing media metadata update (`0x5001`); `None` clears active playback info.
    fn on_now_playing(&self, _protocol: ProtocolKind, _now_playing: Option<NowPlayingSnapshot>) {}
    /// CarPlay `duckAudio` / `unduckAudio` media gain attenuation (`gain_pct` in `5..=100`, ramp in ms).
    fn on_audio_duck(&self, _protocol: ProtocolKind, _gain_pct: u8, _ramp_ms: u16) {}
    /// RTSP `FLUSH` — clear queued media audio buffers immediately (e.g. track seek/skip).
    fn on_audio_flush(&self, _protocol: ProtocolKind) {}
}

#[derive(Debug, Error)]
pub enum AnnexBError {
    #[error("video payload contains no Annex-B start code")]
    MissingStartCode,
    #[error("truncated Annex-B NAL header")]
    TruncatedNal,
    #[error("parameter set exceeds 64 KiB safety limit")]
    OversizedParameterSet,
    #[error("video frame exceeds 4 MiB safety limit")]
    OversizedFrame,
    #[error("invalid avcC configuration record")]
    InvalidAvcC,
    #[error("invalid hvcC configuration record")]
    InvalidHvcC,
}

/// Fast hot-path Annex-B parameter-set tracker & IDR injector.
///
/// Matches the battle-tested `CarLifeAvc.kt` rule: NEVER scans compressed VCL slice payloads;
/// stops immediately upon encountering the first VCL NAL (`type == 1` or `type == 5` for H.264),
/// caches `SPS (7)` and `PPS (8)`, and prepends them onto every IDR keyframe that omits them.
#[derive(Default, Debug)]
pub struct H264AnnexBInjector {
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    rfc6381_codec: Option<String>,
    synchronized: bool,
}

impl H264AnnexBInjector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn codec_string(&self) -> Option<&str> {
        self.rfc6381_codec.as_deref()
    }

    /// Configure cached SPS/PPS from an ISO BMFF `avcC` box body.
    pub fn configure_from_avcc(&mut self, avcc: &[u8]) -> Result<String, AnnexBError> {
        if avcc.len() < 7 || avcc[0] != 1 {
            return Err(AnnexBError::InvalidAvcC);
        }
        let profile = avcc[1];
        let compat = avcc[2];
        let level = avcc[3];
        let codec_str = format!("avc1.{profile:02X}{compat:02X}{level:02X}");

        let num_sps = (avcc[5] & 0x1F) as usize;
        let mut pos = 6usize;
        let mut sps_buf = BytesMut::new();
        for _ in 0..num_sps {
            if pos + 2 > avcc.len() {
                return Err(AnnexBError::InvalidAvcC);
            }
            let len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
            pos += 2;
            if len == 0 || len > MAX_PARAM_SET_BYTES || pos + len > avcc.len() {
                return Err(AnnexBError::InvalidAvcC);
            }
            sps_buf.put_slice(&[0x00, 0x00, 0x00, 0x01]);
            sps_buf.put_slice(&avcc[pos..pos + len]);
            pos += len;
        }

        if pos >= avcc.len() {
            return Err(AnnexBError::InvalidAvcC);
        }
        let num_pps = avcc[pos] as usize;
        pos += 1;
        let mut pps_buf = BytesMut::new();
        for _ in 0..num_pps {
            if pos + 2 > avcc.len() {
                return Err(AnnexBError::InvalidAvcC);
            }
            let len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
            pos += 2;
            if len == 0 || len > MAX_PARAM_SET_BYTES || pos + len > avcc.len() {
                return Err(AnnexBError::InvalidAvcC);
            }
            pps_buf.put_slice(&[0x00, 0x00, 0x00, 0x01]);
            pps_buf.put_slice(&avcc[pos..pos + len]);
            pos += len;
        }

        if !sps_buf.is_empty() {
            self.sps = Some(sps_buf.freeze());
        }
        if !pps_buf.is_empty() {
            self.pps = Some(pps_buf.freeze());
        }
        self.rfc6381_codec = Some(codec_str.clone());
        self.synchronized = false;
        Ok(codec_str)
    }

    /// Process one Annex-B access unit. Returns `Ok(None)` while waiting for the first complete IDR+SPS+PPS.
    pub fn process_access_unit(&mut self, raw: Bytes) -> Result<Option<(bool, Bytes)>, AnnexBError> {
        if raw.len() > MAX_ANNEX_B_FRAME_BYTES {
            return Err(AnnexBError::OversizedFrame);
        }
        let Some(mut start) = find_start_code(&raw, 0) else {
            return Err(AnnexBError::MissingStartCode);
        };

        let mut saw_inline_sps = false;
        let mut saw_inline_pps = false;
        let first_start = start;

        let is_key = loop {
            let prefix_len = if raw[start + 2] == 1 { 3 } else { 4 };
            let nal_pos = start + prefix_len;
            if nal_pos >= raw.len() {
                return Err(AnnexBError::TruncatedNal);
            }
            let nal_type = raw[nal_pos] & 0x1F;
            if nal_type == 1 || nal_type == 5 {
                break nal_type == 5;
            }
            let next = find_start_code(&raw, nal_pos + 1);
            if nal_type == 7 || nal_type == 8 {
                let end = next.unwrap_or(raw.len());
                if end - start > MAX_PARAM_SET_BYTES || end - nal_pos < if nal_type == 7 { 4 } else { 2 } {
                    return Err(AnnexBError::OversizedParameterSet);
                }
                if nal_type == 7 {
                    let sps_slice = raw.slice(start..end);
                    let normalized = normalize_four_byte_start_code(&sps_slice);
                    self.rfc6381_codec = Some(format!(
                        "avc1.{:02X}{:02X}{:02X}",
                        raw[nal_pos + 1],
                        raw[nal_pos + 2],
                        raw[nal_pos + 3]
                    ));
                    let changed = self.sps.as_ref() != Some(&normalized);
                    self.sps = Some(normalized);
                    saw_inline_sps = true;
                    if changed {
                        self.synchronized = false;
                    }
                } else {
                    let pps_slice = raw.slice(start..end);
                    let normalized = normalize_four_byte_start_code(&pps_slice);
                    let changed = self.pps.as_ref() != Some(&normalized);
                    self.pps = Some(normalized);
                    saw_inline_pps = true;
                    if changed {
                        self.synchronized = false;
                    }
                }
            }
            let Some(next_pos) = next else {
                // Config-only packet (SPS/PPS without slice): cached for the upcoming IDR.
                return Ok(None);
            };
            start = next_pos;
        };

        if is_key {
            self.synchronized = self.sps.is_some() && self.pps.is_some();
        }
        if !self.synchronized {
            return Ok(None);
        }

        if !is_key {
            let out = if first_start == 0 { raw } else { raw.slice(first_start..) };
            return Ok(Some((false, out)));
        }

        // Fast zero-copy path if the IDR already carried inline SPS + PPS from byte 0.
        if saw_inline_sps && saw_inline_pps && first_start == 0 {
            return Ok(Some((true, raw)));
        }

        let sps = self.sps.as_ref().expect("checked above");
        let pps = self.pps.as_ref().expect("checked above");
        let slice_tail = &raw[start..];
        let total = sps.len() + pps.len() + slice_tail.len();
        if total > MAX_ANNEX_B_FRAME_BYTES {
            return Err(AnnexBError::OversizedFrame);
        }
        let mut merged = BytesMut::with_capacity(total);
        merged.put_slice(sps);
        merged.put_slice(pps);
        merged.put_slice(slice_tail);
        Ok(Some((true, merged.freeze())))
    }
}

/// Fast Annex-B parameter-set tracker & IRAP keyframe injector for HEVC (H.265).
#[derive(Default, Debug)]
pub struct HevcAnnexBInjector {
    vps: Option<Bytes>,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    rfc6381_codec: Option<String>,
    synchronized: bool,
}

impl HevcAnnexBInjector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn codec_string(&self) -> Option<&str> {
        self.rfc6381_codec.as_deref()
    }

    /// Parse ISO/IEC 14496-15 `HEVCDecoderConfigurationRecord` (`hvcC` box body).
    pub fn configure_from_hvcc(&mut self, hvcc: &[u8]) -> Result<String, AnnexBError> {
        if hvcc.len() < 23 || hvcc[0] != 1 {
            return Err(AnnexBError::InvalidHvcC);
        }
        let general_profile_idc = hvcc[1] & 0x1F;
        let general_level_idc = hvcc[12];
        let codec_str = format!("hvc1.{general_profile_idc}.6.L{general_level_idc}.B0");
        let num_arrays = hvcc[22] as usize;
        let mut pos = 23usize;

        let mut vps_buf = BytesMut::new();
        let mut sps_buf = BytesMut::new();
        let mut pps_buf = BytesMut::new();

        for _ in 0..num_arrays {
            if pos + 3 > hvcc.len() {
                return Err(AnnexBError::InvalidHvcC);
            }
            let nal_type = hvcc[pos] & 0x3F;
            let count = u16::from_be_bytes([hvcc[pos + 1], hvcc[pos + 2]]) as usize;
            pos += 3;
            for _ in 0..count {
                if pos + 2 > hvcc.len() {
                    return Err(AnnexBError::InvalidHvcC);
                }
                let len = u16::from_be_bytes([hvcc[pos], hvcc[pos + 1]]) as usize;
                pos += 2;
                if len == 0 || len > MAX_PARAM_SET_BYTES || pos + len > hvcc.len() {
                    return Err(AnnexBError::InvalidHvcC);
                }
                let dst = match nal_type {
                    32 => Some(&mut vps_buf),
                    33 => Some(&mut sps_buf),
                    34 => Some(&mut pps_buf),
                    _ => None,
                };
                if let Some(buf) = dst {
                    buf.put_slice(&[0x00, 0x00, 0x00, 0x01]);
                    buf.put_slice(&hvcc[pos..pos + len]);
                }
                pos += len;
            }
        }

        if !vps_buf.is_empty() {
            self.vps = Some(vps_buf.freeze());
        }
        if !sps_buf.is_empty() {
            self.sps = Some(sps_buf.freeze());
        }
        if !pps_buf.is_empty() {
            self.pps = Some(pps_buf.freeze());
        }
        self.rfc6381_codec = Some(codec_str.clone());
        self.synchronized = false;
        Ok(codec_str)
    }

    pub fn process_access_unit(&mut self, raw: Bytes) -> Result<Option<(bool, Bytes)>, AnnexBError> {
        if raw.len() > MAX_ANNEX_B_FRAME_BYTES {
            return Err(AnnexBError::OversizedFrame);
        }
        let Some(mut start) = find_start_code(&raw, 0) else {
            return Err(AnnexBError::MissingStartCode);
        };

        let mut saw_vps = false;
        let mut saw_sps = false;
        let mut saw_pps = false;
        let first_start = start;

        let is_key = loop {
            let prefix_len = if raw[start + 2] == 1 { 3 } else { 4 };
            let nal_pos = start + prefix_len;
            if nal_pos + 1 >= raw.len() {
                return Err(AnnexBError::TruncatedNal);
            }
            let nal_type = (raw[nal_pos] >> 1) & 0x3F;
            if nal_type <= 21 {
                break (16..=21).contains(&nal_type);
            }
            let next = find_start_code(&raw, nal_pos + 2);
            if matches!(nal_type, 32..=34) {
                let end = next.unwrap_or(raw.len());
                if end - start > MAX_PARAM_SET_BYTES {
                    return Err(AnnexBError::OversizedParameterSet);
                }
                let slice = normalize_four_byte_start_code(&raw.slice(start..end));
                let changed = match nal_type {
                    32 => {
                        let c = self.vps.as_ref() != Some(&slice);
                        self.vps = Some(slice);
                        saw_vps = true;
                        c
                    }
                    33 => {
                        let c = self.sps.as_ref() != Some(&slice);
                        self.sps = Some(slice);
                        saw_sps = true;
                        c
                    }
                    34 => {
                        let c = self.pps.as_ref() != Some(&slice);
                        self.pps = Some(slice);
                        saw_pps = true;
                        c
                    }
                    _ => false,
                };
                if changed {
                    self.synchronized = false;
                }
            }
            let Some(next_pos) = next else {
                return Ok(None);
            };
            start = next_pos;
        };

        if is_key {
            self.synchronized = self.sps.is_some() && self.pps.is_some();
        }
        if !self.synchronized {
            return Ok(None);
        }
        if !is_key {
            let out = if first_start == 0 { raw } else { raw.slice(first_start..) };
            return Ok(Some((false, out)));
        }
        if (self.vps.is_none() || saw_vps) && saw_sps && saw_pps && first_start == 0 {
            return Ok(Some((true, raw)));
        }

        let vps_len = self.vps.as_ref().map_or(0, Bytes::len);
        let sps = self.sps.as_ref().expect("checked above");
        let pps = self.pps.as_ref().expect("checked above");
        let slice_tail = &raw[start..];
        let total = vps_len + sps.len() + pps.len() + slice_tail.len();
        if total > MAX_ANNEX_B_FRAME_BYTES {
            return Err(AnnexBError::OversizedFrame);
        }
        let mut merged = BytesMut::with_capacity(total);
        if let Some(vps) = &self.vps {
            merged.put_slice(vps);
        }
        merged.put_slice(sps);
        merged.put_slice(pps);
        merged.put_slice(slice_tail);
        Ok(Some((true, merged.freeze())))
    }
}

fn normalize_four_byte_start_code(nal_with_prefix: &Bytes) -> Bytes {
    if nal_with_prefix.len() >= 4 && nal_with_prefix[..4] == [0, 0, 0, 1] {
        return nal_with_prefix.clone();
    }
    let mut out = BytesMut::with_capacity(nal_with_prefix.len() + 1);
    out.put_u8(0);
    out.put_slice(nal_with_prefix);
    out.freeze()
}

pub fn find_start_code(bytes: &[u8], from: usize) -> Option<usize> {
    if bytes.len() < 3 || from >= bytes.len() - 2 {
        return None;
    }
    let mut i = from;
    let limit = bytes.len() - 2;
    while i < limit {
        if bytes[i] == 0 && bytes[i + 1] == 0 {
            if bytes[i + 2] == 1 {
                return Some(i);
            }
            if bytes[i + 2] == 0 && i + 3 < bytes.len() && bytes[i + 3] == 1 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_sps_pps_on_subsequent_idr_keyframes() {
        let mut inj = H264AnnexBInjector::new();
        // P-frame before first IDR must be dropped cleanly
        let p_frame = Bytes::from_static(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]);
        assert!(inj.process_access_unit(p_frame.clone()).unwrap().is_none());

        // First IDR with inline SPS (type 7: 0x67 0x64 0x00 0x2A) + PPS (type 8: 0x68 0xEE 0x3C) + IDR (type 5: 0x65)
        let idr1 = Bytes::from_static(&[
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ]);
        let (is_key, out1) = inj.process_access_unit(idr1.clone()).unwrap().unwrap();
        assert!(is_key);
        assert_eq!(inj.codec_string(), Some("avc1.64002A"));
        assert_eq!(out1, idr1);

        // Second IDR omitting SPS/PPS (common on CarLife/CarWith & AirPlay) gets SPS+PPS restored!
        let bare_idr2 = Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x11, 0x22]);
        let (is_key2, out2) = inj.process_access_unit(bare_idr2).unwrap().unwrap();
        assert!(is_key2);
        assert_eq!(
            &out2[..],
            &[
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC,
                0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
                0, 0, 0, 1, 0x65, 0x11, 0x22,
            ]
        );
    }

    #[test]
    fn parses_avcc_configuration_record() {
        let avcc = [
            0x01, 0x4D, 0x40, 0x1F, 0xFF, // v1, Main profile 4D401F
            0xE1, 0x00, 0x04, 0x67, 0x4D, 0x40, 0x1F, // 1 SPS (4 bytes)
            0x01, 0x00, 0x03, 0x68, 0xEE, 0x3C, // 1 PPS (3 bytes)
        ];
        let mut inj = H264AnnexBInjector::new();
        let codec = inj.configure_from_avcc(&avcc).unwrap();
        assert_eq!(codec, "avc1.4D401F");

        let bare_idr = Bytes::from_static(&[0, 0, 0, 1, 0x65, 0xAA]);
        let (is_key, out) = inj.process_access_unit(bare_idr).unwrap().unwrap();
        assert!(is_key);
        assert!(out.starts_with(&[0, 0, 0, 1, 0x67, 0x4D, 0x40, 0x1F]));
    }

    #[test]
    fn parses_hvcc_and_injects_vps_sps_pps_on_irap() {
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1; // configurationVersion
        hvcc[1] = 1; // general_profile_idc = Main
        hvcc[12] = 123; // general_level_idc = 4.1
        hvcc[21] = 0xFF; // lengthSizeMinusOne = 3
        hvcc[22] = 3; // numOfArrays = 3 (VPS, SPS, PPS)
        // VPS (NAL type 32 -> header 0x40, 0x01)
        hvcc.extend_from_slice(&[32, 0, 1, 0, 4, 0x40, 0x01, 0x0C, 0x01]);
        // SPS (NAL type 33 -> header 0x42, 0x01)
        hvcc.extend_from_slice(&[33, 0, 1, 0, 4, 0x42, 0x01, 0x01, 0x01]);
        // PPS (NAL type 34 -> header 0x44, 0x01)
        hvcc.extend_from_slice(&[34, 0, 1, 0, 3, 0x44, 0x01, 0xC1]);

        let mut inj = HevcAnnexBInjector::new();
        let codec = inj.configure_from_hvcc(&hvcc).unwrap();
        assert_eq!(codec, "hvc1.1.6.L123.B0");

        // Non-IRAP TRAIL_R (NAL type 1 -> 0x02, 0x01) before first IRAP is dropped
        let trail = Bytes::from_static(&[0, 0, 0, 1, 0x02, 0x01, 0xAA]);
        assert!(inj.process_access_unit(trail.clone()).unwrap().is_none());

        // Bare IDR_W_RADL (NAL type 19 -> (19 << 1) = 0x26, 0x01) gets VPS+SPS+PPS prepended
        let irap = Bytes::from_static(&[0, 0, 0, 1, 0x26, 0x01, 0xBB, 0xCC]);
        let (is_key, out) = inj.process_access_unit(irap).unwrap().unwrap();
        assert!(is_key);
        assert_eq!(
            &out[..],
            &[
                0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01, // VPS
                0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, // SPS
                0, 0, 0, 1, 0x44, 0x01, 0xC1,       // PPS
                0, 0, 0, 1, 0x26, 0x01, 0xBB, 0xCC, // IDR_W_RADL
            ]
        );

        // Subsequent TRAIL_R passes through now that decoder is synchronized
        let (is_key2, out2) = inj.process_access_unit(trail.clone()).unwrap().unwrap();
        assert!(!is_key2);
        assert_eq!(out2, trail);
    }

    #[test]
    fn repeated_identical_sps_pps_does_not_drop_subsequent_p_frames() {
        let mut h264 = H264AnnexBInjector::new();
        let sps_pps = Bytes::from_static(&[
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ]);
        let idr = Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        let p_frame = Bytes::from_static(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]);

        assert!(h264.process_access_unit(sps_pps.clone()).unwrap().is_none());
        assert!(h264.process_access_unit(idr).unwrap().is_some());
        // Qualcomm/MTK hardware encoders periodically re-emit identical SPS/PPS config packets:
        assert!(h264.process_access_unit(sps_pps).unwrap().is_none());
        // Must stay synchronized so the very next P-frame is NOT dropped!
        assert!(h264.process_access_unit(p_frame.clone()).unwrap().is_some());

        // Changing SPS (e.g. resolution switch) MUST resync and drop old P-frames until next IDR.
        let new_sps = Bytes::from_static(&[0, 0, 0, 1, 0x67, 0x4D, 0x40, 0x1F, 0xAC]);
        assert!(h264.process_access_unit(new_sps).unwrap().is_none());
        assert!(h264.process_access_unit(p_frame).unwrap().is_none());

        // Same invariant for HEVC
        let mut hevc = HevcAnnexBInjector::new();
        let hevc_cfg = Bytes::from_static(&[
            0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01,
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01,
            0, 0, 0, 1, 0x44, 0x01, 0xC1,
        ]);
        let irap = Bytes::from_static(&[0, 0, 0, 1, 0x26, 0x01, 0xBB]);
        let trail = Bytes::from_static(&[0, 0, 0, 1, 0x02, 0x01, 0xAA]);
        assert!(hevc.process_access_unit(hevc_cfg.clone()).unwrap().is_none());
        assert!(hevc.process_access_unit(irap).unwrap().is_some());
        assert!(hevc.process_access_unit(hevc_cfg).unwrap().is_none());
        assert!(hevc.process_access_unit(trail).unwrap().is_some());
    }
}
