//! CarPlay AirPlay `type=130` iAP2 Projection Tunnel (`E9459FD0-BCAD-4C45-820F-1E72447EF2F2`).
//!
//! Feeds live Tesla EV telemetry and external-antenna GNSS fixes into Apple CarPlay over the
//! encrypted TCP iAP2 data channel:
//! - `VehicleStatusUpdate (0xA101)`: EV range (km), max range, low-range warning, SOC (‰),
//!   energy (Wh), capacity (Wh), charging state, outside & cabin temperature (°C).
//! - `LocationInformation (0xFFFB)`: NMEA `$GPGGA` + `$GPRMC` external-antenna WGS-84 position
//!   fixes alongside `$PASCD` vehicle speed & gear motion sentences for tunnel dead-reckoning.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use evui_media_bus::{
    GpsFix, GuidanceLane, NowPlayingSnapshot, PhoneCallState, ProjectionSink, ProtocolKind,
    RouteGuidanceSnapshot, RouteGuidanceState, VehicleGear, VehicleTelemetry,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::crypto::HapDataStreamCipher;
use crate::iap2::{
    IAP2_CTRL_ACK, IAP2_CTRL_SYNC, IAP2_DETECT_MARKER, MSG_AUTH_CERT_REQUEST,
    MSG_AUTH_CERT_RESPONSE, MSG_AUTH_CHALLENGE_REQUEST, MSG_AUTH_CHALLENGE_RESPONSE,
    MSG_IDENTIFICATION_INFO, MSG_START_IDENTIFICATION, encode_iap2_link_packet,
};
use crate::mfi::MfiAuthenticator;

pub const IAP2_PROJECTION_CLIENT_UUID: &str = "E9459FD0-BCAD-4C45-820F-1E72447EF2F2";

const SESSION_CTRL: u8 = 10;
const MSG_START_CALL_STATE_UPDATES: u16 = 0x4154;
const MSG_CALL_STATE_UPDATE: u16 = 0x4155;
const MSG_STOP_CALL_STATE_UPDATES: u16 = 0x4156;
const MSG_START_NOW_PLAYING_UPDATES: u16 = 0x5000;
const MSG_NOW_PLAYING_UPDATE: u16 = 0x5001;
const MSG_STOP_NOW_PLAYING_UPDATES: u16 = 0x5002;
const MSG_START_ROUTE_GUIDANCE: u16 = 0x5200;
const MSG_ROUTE_GUIDANCE_UPDATE: u16 = 0x5201;
const MSG_ROUTE_GUIDANCE_MANEUVER: u16 = 0x5202;
const MSG_STOP_ROUTE_GUIDANCE: u16 = 0x5203;
const MSG_ROUTE_GUIDANCE_LANES: u16 = 0x5204;
const ROUTE_GUIDANCE_COMPONENT_ID: u16 = 42;
const ROUTE_GUIDANCE_MAX_MANEUVERS: usize = 512;
const ROUTE_GUIDANCE_MAX_LANES: usize = 16;
const MSG_AUTH_FAILED: u16 = 0xAA04;
const MSG_AUTH_SUCCEEDED: u16 = 0xAA05;
const MSG_START_VEHICLE_STATUS: u16 = 0xA100;
const MSG_VEHICLE_STATUS_UPDATE: u16 = 0xA101;
const MSG_STOP_VEHICLE_STATUS: u16 = 0xA102;
const MSG_START_LOCATION_INFO: u16 = 0xFFFA;
const MSG_LOCATION_INFO: u16 = 0xFFFB;
const MSG_STOP_LOCATION_INFO: u16 = 0xFFFC;

/// Configurable CarPlay external GPS forwarding & coordinate calibration mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarPlayGpsMode {
    /// Disable external car GPS sentences so iPhone uses its own GPS receiver.
    Off,
    /// Auto: forward fresh vehicle WGS-84 GPS fixes directly (default for Tesla EvuiOS GNSS).
    #[default]
    Auto,
    /// Force raw WGS-84 passthrough without coordinate conversion.
    Wgs84,
    /// Convert GCJ-02 (China Mars coordinates) back to WGS-84 before emitting NMEA for iOS CoreLocation.
    Gcj02,
}

impl CarPlayGpsMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Wgs84 => "wgs84",
            Self::Gcj02 => "gcj02",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" | "phone" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "wgs84" | "wgs-84" | "raw" => Some(Self::Wgs84),
            "gcj02" | "gcj-02" | "china" => Some(Self::Gcj02),
            _ => None,
        }
    }
}

/// Rough mainland China bounding check used to skip GCJ-02 conversion outside China.
pub fn is_in_china_bbox(lat: f64, lon: f64) -> bool {
    (0.8293..=55.8271).contains(&lat) && (72.004..=137.8347).contains(&lon)
}

fn wgs84_to_gcj02_delta(lat: f64, lon: f64) -> (f64, f64) {
    use std::f64::consts::PI;
    const A: f64 = 6_378_245.0;
    const EE: f64 = 0.006_693_421_622_965_943;
    let x = lon - 105.0;
    let y = lat - 35.0;
    let mut dlat = -100.0
        + 2.0 * x
        + 3.0 * y
        + 0.2 * y * y
        + 0.1 * x * y
        + 0.2 * x.abs().sqrt()
        + (20.0 * (6.0 * x * PI).sin() + 20.0 * (2.0 * x * PI).sin()) * 2.0 / 3.0
        + (20.0 * (y * PI).sin() + 40.0 * (y / 3.0 * PI).sin()) * 2.0 / 3.0
        + (160.0 * (y / 12.0 * PI).sin() + 320.0 * (y * PI / 30.0).sin()) * 2.0 / 3.0;
    let mut dlon = 300.0
        + x
        + 2.0 * y
        + 0.1 * x * x
        + 0.1 * x * y
        + 0.1 * x.abs().sqrt()
        + (20.0 * (6.0 * x * PI).sin() + 20.0 * (2.0 * x * PI).sin()) * 2.0 / 3.0
        + (20.0 * (x * PI).sin() + 40.0 * (x / 3.0 * PI).sin()) * 2.0 / 3.0
        + (150.0 * (x / 12.0 * PI).sin() + 300.0 * (x / 30.0 * PI).sin()) * 2.0 / 3.0;
    let rad_lat = lat / 180.0 * PI;
    let mut magic = rad_lat.sin();
    magic = 1.0 - EE * magic * magic;
    let sqrt_magic = magic.sqrt();
    dlat = (dlat * 180.0) / ((A * (1.0 - EE)) / (magic * sqrt_magic) * PI);
    dlon = (dlon * 180.0) / (A / sqrt_magic * rad_lat.cos() * PI);
    (dlat, dlon)
}

/// Convert GCJ-02 (Mars) coordinates back to WGS-84 via fixed-point iteration (< 0.01 m error).
pub fn gcj02_to_wgs84(lat: f64, lon: f64) -> (f64, f64) {
    if !is_in_china_bbox(lat, lon) {
        return (lat, lon);
    }
    let (mut w_lat, mut w_lon) = (lat, lon);
    for _ in 0..5 {
        let (dlat, dlon) = wgs84_to_gcj02_delta(w_lat, w_lon);
        w_lat = lat - dlat;
        w_lon = lon - dlon;
    }
    (w_lat, w_lon)
}

/// Apply the driver's configured `CarPlayGpsMode` to a fresh vehicle GPS fix.
pub fn apply_gps_mode(mut fix: GpsFix, mode: CarPlayGpsMode) -> Option<GpsFix> {
    match mode {
        CarPlayGpsMode::Off => None,
        CarPlayGpsMode::Auto | CarPlayGpsMode::Wgs84 => Some(fix),
        CarPlayGpsMode::Gcj02 => {
            let (lat, lon) = gcj02_to_wgs84(fix.lat_deg, fix.lon_deg);
            fix.lat_deg = lat;
            fix.lon_deg = lon;
            Some(fix)
        }
    }
}

/// Stateful parser for Apple CarPlay iAP2 `NowPlayingUpdates (0x5001)`.
/// Merges delta MediaItemAttributes (group 0) and PlaybackAttributes (group 1) into a
/// clean `NowPlayingSnapshot` for the headunit control page & EvuiOS status bar.
#[derive(Clone, Debug, Default)]
pub struct NowPlayingTracker {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    app_name: Option<String>,
    playback_status: Option<u8>,
    duration_ms: Option<u32>,
    elapsed_ms: Option<u32>,
}

impl NowPlayingTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn update(&mut self, body: &[u8], now_ms: u64) -> Option<Option<NowPlayingSnapshot>> {
        let params = parse_csm_params_strict(body)?;
        let mut saw_any = false;
        for (pid, payload) in params {
            match pid {
                // MediaItemAttributes group (param 0)
                0 => {
                    let sub = parse_csm_params_strict(payload)?;
                    for (sub_id, val) in sub {
                        match sub_id {
                            1 => {
                                self.title = parse_cstr_clean(val, 160);
                                saw_any = true;
                            }
                            4 if val.len() == 4 => {
                                let ms = u32::from_be_bytes([val[0], val[1], val[2], val[3]]);
                                self.duration_ms = (ms > 0).then_some(ms);
                                saw_any = true;
                            }
                            6 => {
                                self.album = parse_cstr_clean(val, 160);
                                saw_any = true;
                            }
                            12 => {
                                self.artist = parse_cstr_clean(val, 160);
                                saw_any = true;
                            }
                            _ => {}
                        }
                    }
                }
                // PlaybackAttributes group (param 1)
                1 => {
                    let sub = parse_csm_params_strict(payload)?;
                    for (sub_id, val) in sub {
                        match sub_id {
                            0 if val.len() == 1 => {
                                self.playback_status = Some(val[0]);
                                saw_any = true;
                            }
                            1 if val.len() == 4 => {
                                self.elapsed_ms = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
                                saw_any = true;
                            }
                            7 => {
                                // Apple iAP2 NowPlayingUpdates PlaybackAttributes param 7 = PlaybackAppName
                                // (param 6 is PlaybackRepeatMode uint8 enum).
                                self.app_name = parse_cstr_clean(val, 80);
                                saw_any = true;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if !saw_any {
            return None;
        }
        // PlaybackStatus: 0 = Stopped, 1 = Playing, 2 = Paused, 3/4 = Seek
        if self.playback_status == Some(0) && self.title.is_none() {
            self.reset();
            return Some(None);
        }
        let has_metadata = self.title.is_some() || self.artist.is_some() || self.app_name.is_some();
        if !has_metadata {
            return Some(None);
        }
        Some(Some(NowPlayingSnapshot {
            active: self.playback_status != Some(0),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            app_name: self.app_name.clone(),
            playing: self.playback_status == Some(1),
            duration_ms: self.duration_ms,
            elapsed_ms: self.elapsed_ms,
            updated_at_ms: now_ms,
        }))
    }
}

fn parse_cstr_clean(raw: &[u8], max_chars: usize) -> Option<String> {
    let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
    let s: String = std::str::from_utf8(trimmed)
        .ok()?
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// Privacy-safe iAP2 `CallStateUpdate (0x4155)` tracker.
/// Parses only call status (param 2), direction (param 3), and opaque call UUID (param 4);
/// skips contact name/number fields in place and returns `PhoneCallState::None` when multiple
/// simultaneous calls make HID accept/hangup ambiguous.
#[derive(Clone, Debug, Default)]
pub struct PhoneCallTracker {
    calls: BTreeMap<String, PhoneCallState>,
}

impl PhoneCallTracker {
    pub fn reset(&mut self) -> PhoneCallState {
        self.calls.clear();
        PhoneCallState::None
    }

    pub fn update(&mut self, body: &[u8]) -> PhoneCallState {
        let mut status: Option<u8> = None;
        let mut direction: Option<u8> = None;
        let mut uuid: Option<String> = None;
        let mut pos = 0usize;
        while pos < body.len() {
            if body.len() - pos < 4 {
                return self.reset();
            }
            let len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
            let id = u16::from_be_bytes([body[pos + 2], body[pos + 3]]);
            if len < 4 || pos + len > body.len() {
                return self.reset();
            }
            let payload = &body[pos + 4..pos + len];
            match id {
                2 => {
                    if status.is_some() || payload.len() != 1 || payload[0] > 6 {
                        return self.reset();
                    }
                    status = Some(payload[0]);
                }
                3 => {
                    if direction.is_some() || payload.len() != 1 || payload[0] > 2 {
                        return self.reset();
                    }
                    direction = Some(payload[0]);
                }
                4 => {
                    if uuid.is_some() || payload.len() < 2 || payload.len() > 65 || *payload.last().unwrap() != 0 {
                        return self.reset();
                    }
                    let raw = &payload[..payload.len() - 1];
                    if !raw.iter().all(|&b| (0x21..=0x7E).contains(&b)) {
                        return self.reset();
                    }
                    uuid = Some(String::from_utf8_lossy(raw).into_owned());
                }
                _ => {}
            }
            pos += len;
        }
        let (Some(status), Some(uuid)) = (status, uuid) else {
            return self.reset();
        };
        if status == 0 || status == 6 {
            self.calls.remove(&uuid);
        } else {
            if self.calls.len() >= 8 && !self.calls.contains_key(&uuid) {
                return self.reset();
            }
            let state = match (status, direction) {
                (2, Some(1)) => PhoneCallState::Ringing,
                (4, _) => PhoneCallState::Active,
                _ => PhoneCallState::None,
            };
            self.calls.insert(uuid, state);
        }
        if self.calls.len() == 1 {
            *self.calls.values().next().unwrap()
        } else {
            PhoneCallState::None
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ManeuverEntry {
    instruction: Option<String>,
    maneuver_type: Option<u8>,
    after_road: Option<String>,
    leg_m: Option<u32>,
    leg_display: Option<String>,
    lane_index: Option<u16>,
    exit_info: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct LaneGuidanceEntry {
    lanes: Vec<GuidanceLane>,
    description: Option<String>,
}

/// Stateful parser for Apple CarPlay iAP2 Route Guidance (`0x5200..0x5204`).
/// Merges delta `RouteGuidanceUpdate (0x5201)` frames with bounded maneuver (`0x5202`) and
/// lane (`0x5204`) tables into a single `RouteGuidanceSnapshot` for EvuiOS / headunit UI.
#[derive(Clone, Debug, Default)]
pub struct RouteGuidanceTracker {
    state: RouteGuidanceState,
    source_app: Option<String>,
    current_road: Option<String>,
    destination: Option<String>,
    remaining_m: Option<u32>,
    remaining_s: Option<u64>,
    next_maneuver_m: Option<u32>,
    next_maneuver_display: Option<String>,
    current_maneuver_index: Option<u16>,
    maneuver_count: Option<u16>,
    lane_index: Option<u16>,
    lane_shown: Option<bool>,
    maneuvers: BTreeMap<u16, ManeuverEntry>,
    lanes: BTreeMap<u16, LaneGuidanceEntry>,
}

fn decode_cstr_param(payload: &[u8], max_chars: usize) -> Option<String> {
    let raw = payload.strip_suffix(&[0]).unwrap_or(payload);
    if raw.is_empty() {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    let clean: String = text.chars().filter(|c| !c.is_control()).take(max_chars).collect();
    let trimmed = clean.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn decode_be_u64(payload: &[u8]) -> Option<u64> {
    match payload.len() {
        1 => Some(u64::from(payload[0])),
        2 => Some(u64::from(u16::from_be_bytes([payload[0], payload[1]]))),
        4 => Some(u64::from(u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]))),
        8 => Some(u64::from_be_bytes(payload.try_into().ok()?)),
        _ => None,
    }
}

fn format_units_suffix(unit: u8) -> &'static str {
    match unit {
        0 => "公里",
        1 => "英里",
        2 => "米",
        3 => "码",
        4 => "英尺",
        _ => "",
    }
}

fn decode_guidance_state(raw: u8) -> RouteGuidanceState {
    match raw {
        0 => RouteGuidanceState::Idle,
        1 => RouteGuidanceState::Active,
        2 => RouteGuidanceState::Arrived,
        3 => RouteGuidanceState::Loading,
        4 => RouteGuidanceState::Locating,
        5 => RouteGuidanceState::Rerouting,
        6 => RouteGuidanceState::Proceeding,
        _ => RouteGuidanceState::Active,
    }
}

impl RouteGuidanceTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Parse one incoming `0x5201` / `0x5202` / `0x5204` payload and return the latest snapshot
    /// if the frame was valid for component `42`.
    pub fn handle_message(&mut self, msg_id: u16, body: &[u8]) -> Option<Option<RouteGuidanceSnapshot>> {
        if body.len() > 65_529 {
            return None;
        }
        let params = parse_csm_params_strict(body)?;
        if params.is_empty() || params.len() > 512 {
            return None;
        }
        // Reject explicit foreign component IDs (omitted component ID is permitted in delta updates).
        for &(id, payload) in &params {
            if id == 0 {
                if payload.len() != 2
                    || u16::from_be_bytes([payload[0], payload[1]]) != ROUTE_GUIDANCE_COMPONENT_ID
                {
                    return None;
                }
            }
        }
        match msg_id {
            MSG_ROUTE_GUIDANCE_UPDATE => {
                self.apply_state_update(&params)?;
                Some(self.snapshot())
            }
            MSG_ROUTE_GUIDANCE_MANEUVER => {
                self.apply_maneuver_update(&params)?;
                Some(self.snapshot())
            }
            MSG_ROUTE_GUIDANCE_LANES => {
                self.apply_lane_update(&params)?;
                Some(self.snapshot())
            }
            _ => None,
        }
    }

    fn apply_state_update(&mut self, params: &[(u16, &[u8])]) -> Option<()> {
        let mut next_state: Option<RouteGuidanceState> = None;
        let mut next_source: Option<String> = None;
        let mut next_dest: Option<String> = None;
        let mut next_count: Option<u16> = None;
        let mut next_disp_text: Option<String> = None;
        let mut next_disp_unit: Option<u8> = None;
        let mut next_maneuver_idx: Option<Option<u16>> = None;
        let mut next_lane_index: Option<u16> = None;
        let mut next_lane_shown: Option<bool> = None;
        let mut saw_non_component = false;

        for &(id, payload) in params {
            if id != 0 {
                saw_non_component = true;
            }
            match id {
                1 => {
                    if payload.len() != 1 {
                        return None;
                    }
                    next_state = Some(decode_guidance_state(payload[0]));
                }
                3 => self.current_road = decode_cstr_param(payload, 96),
                4 => next_dest = decode_cstr_param(payload, 96),
                6 => {
                    if !matches!(payload.len(), 4 | 8) {
                        return None;
                    }
                    self.remaining_s = decode_be_u64(payload);
                }
                7 => {
                    if payload.len() != 4 {
                        return None;
                    }
                    self.remaining_m = Some(u32::from_be_bytes(payload.try_into().ok()?));
                }
                10 => {
                    if payload.len() != 4 {
                        return None;
                    }
                    self.next_maneuver_m = Some(u32::from_be_bytes(payload.try_into().ok()?));
                }
                11 => next_disp_text = decode_cstr_param(payload, 32),
                12 => {
                    if payload.len() != 1 {
                        return None;
                    }
                    next_disp_unit = Some(payload[0]);
                }
                13 => {
                    if payload.len() % 2 != 0 {
                        return None;
                    }
                    next_maneuver_idx = Some(
                        (payload.len() >= 2)
                            .then(|| u16::from_be_bytes([payload[0], payload[1]])),
                    );
                }
                14 => {
                    if payload.len() != 2 {
                        return None;
                    }
                    next_count = Some(u16::from_be_bytes([payload[0], payload[1]]));
                }
                16 => {
                    if payload.len() != 2 {
                        return None;
                    }
                    next_lane_index = Some(u16::from_be_bytes([payload[0], payload[1]]));
                }
                18 => {
                    if payload.len() != 1 {
                        return None;
                    }
                    next_lane_shown = Some(payload[0] != 0);
                }
                19 => next_source = decode_cstr_param(payload, 48),
                _ => {}
            }
        }
        if !saw_non_component {
            return None;
        }

        let boundary = next_state == Some(RouteGuidanceState::Idle)
            || (next_state == Some(RouteGuidanceState::Rerouting) && self.state != RouteGuidanceState::Rerouting)
            || (next_source.is_some() && self.source_app.is_some() && next_source != self.source_app)
            || (next_dest.is_some() && self.destination.is_some() && next_dest != self.destination)
            || (next_count.is_some_and(|c| c > 0 && self.maneuver_count.is_some_and(|old| old > 0 && old != c)));
        if boundary {
            self.maneuvers.clear();
            self.lanes.clear();
            self.lane_index = None;
            self.lane_shown = None;
            if next_state == Some(RouteGuidanceState::Idle) {
                self.current_maneuver_index = None;
                self.current_road = None;
                self.remaining_m = None;
                self.remaining_s = None;
                self.next_maneuver_m = None;
                self.next_maneuver_display = None;
                self.destination = None;
                self.source_app = None;
                self.maneuver_count = None;
            }
        }
        if let Some(m_idx) = next_maneuver_idx {
            let changed = m_idx.is_some() && m_idx != self.current_maneuver_index;
            self.current_maneuver_index = m_idx;
            if changed && next_lane_shown.is_none() {
                self.lane_shown = None;
            }
        }
        if let Some(l_idx) = next_lane_index {
            self.lane_index = Some(l_idx);
            if next_lane_shown != Some(false) {
                self.lane_shown = None;
            }
        }
        if let Some(shown) = next_lane_shown {
            self.lane_shown = Some(shown);
            if !shown {
                self.lane_index = None;
            }
        }
        if let Some(st) = next_state {
            self.state = st;
        }
        if let Some(src) = next_source {
            self.source_app = Some(src);
        }
        if let Some(dest) = next_dest {
            self.destination = Some(dest);
        }
        if let Some(cnt) = next_count {
            self.maneuver_count = Some(cnt);
        }
        if let Some(disp) = next_disp_text {
            let suffix = next_disp_unit.map_or("", format_units_suffix);
            self.next_maneuver_display = Some(if suffix.is_empty() || disp.contains(suffix) {
                disp
            } else {
                format!("{disp} {suffix}")
            });
        }
        Some(())
    }

    fn apply_maneuver_update(&mut self, params: &[(u16, &[u8])]) -> Option<()> {
        let mut index: Option<u16> = None;
        let mut entry = ManeuverEntry::default();
        let mut leg_unit: Option<u8> = None;
        for &(id, payload) in params {
            match id {
                1 => {
                    if payload.len() != 2 {
                        return None;
                    }
                    index = Some(u16::from_be_bytes([payload[0], payload[1]]));
                }
                2 => entry.instruction = decode_cstr_param(payload, 160),
                3 => {
                    if payload.len() != 1 {
                        return None;
                    }
                    entry.maneuver_type = Some(payload[0]);
                }
                4 => entry.after_road = decode_cstr_param(payload, 96),
                5 => {
                    if payload.len() != 4 {
                        return None;
                    }
                    entry.leg_m = Some(u32::from_be_bytes(payload.try_into().ok()?));
                }
                6 => entry.leg_display = decode_cstr_param(payload, 32),
                7 => {
                    if payload.len() != 1 {
                        return None;
                    }
                    leg_unit = Some(payload[0]);
                }
                12 => {
                    if payload.len() != 2 {
                        return None;
                    }
                    entry.lane_index = Some(u16::from_be_bytes([payload[0], payload[1]]));
                }
                13 => entry.exit_info = decode_cstr_param(payload, 48),
                _ => {}
            }
        }
        let idx = index?;
        if let (Some(disp), Some(u)) = (entry.leg_display.as_mut(), leg_unit) {
            let suffix = format_units_suffix(u);
            if !suffix.is_empty() && !disp.contains(suffix) {
                *disp = format!("{disp} {suffix}");
            }
        }
        if self.maneuvers.len() < ROUTE_GUIDANCE_MAX_MANEUVERS || self.maneuvers.contains_key(&idx) {
            self.maneuvers.insert(idx, entry);
        }
        Some(())
    }

    fn apply_lane_update(&mut self, params: &[(u16, &[u8])]) -> Option<()> {
        let mut index: Option<u16> = None;
        let mut entry = LaneGuidanceEntry::default();
        for &(id, payload) in params {
            match id {
                1 => {
                    if payload.len() != 2 {
                        return None;
                    }
                    index = Some(u16::from_be_bytes([payload[0], payload[1]]));
                }
                2 => {
                    let nested = parse_csm_params_strict(payload)?;
                    let mut lane = GuidanceLane::default();
                    for (nid, np) in nested {
                        match nid {
                            0 if np.len() == 2 => lane.position = u16::from_be_bytes([np[0], np[1]]),
                            1 if np.len() % 2 == 0 => {
                                for pair in np.chunks_exact(2) {
                                    lane.angles.push(i16::from_be_bytes([pair[0], pair[1]]));
                                }
                            }
                            2 if np.len() == 1 => lane.status = np[0],
                            _ => {}
                        }
                    }
                    if entry.lanes.len() < 12 {
                        entry.lanes.push(lane);
                    }
                }
                3 => entry.description = decode_cstr_param(payload, 128),
                _ => {}
            }
        }
        let idx = index?;
        if self.lanes.len() < ROUTE_GUIDANCE_MAX_LANES || self.lanes.contains_key(&idx) {
            self.lanes.insert(idx, entry);
        }
        Some(())
    }

    pub fn snapshot(&self) -> Option<RouteGuidanceSnapshot> {
        let active = !matches!(self.state, RouteGuidanceState::Idle);
        if !active {
            return None;
        }
        let maneuver = self
            .current_maneuver_index
            .and_then(|idx| self.maneuvers.get(&idx))
            .or_else(|| self.maneuvers.values().next());
        let lane_idx = self.lane_index.or_else(|| maneuver.and_then(|m| m.lane_index));
        let lane_entry = match self.lane_shown {
            Some(false) => None,
            Some(true) | None => lane_idx.and_then(|idx| self.lanes.get(&idx)),
        };
        let next_m = self.next_maneuver_m.or_else(|| maneuver.and_then(|m| m.leg_m));
        let next_disp = self
            .next_maneuver_display
            .clone()
            .or_else(|| maneuver.and_then(|m| m.leg_display.clone()));
        Some(RouteGuidanceSnapshot {
            active: true,
            state: self.state,
            source_app: self.source_app.clone(),
            current_road: self.current_road.clone(),
            destination: self.destination.clone(),
            remaining_m: self.remaining_m,
            remaining_s: self.remaining_s,
            next_maneuver_m: next_m,
            next_maneuver_display: next_disp,
            maneuver_type: maneuver.and_then(|m| m.maneuver_type),
            instruction: maneuver.and_then(|m| m.instruction.clone()),
            after_road: maneuver.and_then(|m| m.after_road.clone()),
            exit_info: maneuver.and_then(|m| m.exit_info.clone()),
            lane_description: lane_entry.and_then(|l| l.description.clone()),
            lanes: lane_entry.map_or_else(Vec::new, |l| l.lanes.clone()),
        })
    }
}

fn parse_csm_params_strict(body: &[u8]) -> Option<Vec<(u16, &[u8])>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < body.len() {
        if body.len() - pos < 4 {
            return None;
        }
        let len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        let id = u16::from_be_bytes([body[pos + 2], body[pos + 3]]);
        if len < 4 || pos + len > body.len() {
            return None;
        }
        out.push((id, &body[pos + 4..pos + len]));
        pos += len;
    }
    Some(out)
}

fn build_csm_frame(msg_id: u16, body: &[u8]) -> Vec<u8> {
    let total = (6 + body.len()) as u16;
    let mut out = Vec::with_capacity(usize::from(total));
    out.extend_from_slice(&[0x40, 0x40]);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&msg_id.to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn nmea_wrap(body: &str) -> String {
    let cksum = body.bytes().fold(0u8, |acc, b| acc ^ b);
    format!("${body}*{cksum:02X}\r\n")
}

/// Convert Unix epoch days (since 1970-01-01) to Gregorian `(year, month 1..=12, day 1..=31)`.
/// Uses Howard Hinnant's civil-from-days algorithm (exact for all valid proleptic dates).
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

fn format_nmea_coord(degrees: f64, is_lat: bool) -> String {
    // Round first so 59.999999 minutes cleanly carries into the next degree.
    const UNITS: i64 = 100_000;
    let scaled = (degrees.abs() * 60.0 * (UNITS as f64)).round() as i64;
    let deg = scaled / (60 * UNITS);
    let min_whole = (scaled / UNITS) % 60;
    let min_frac = scaled % UNITS;
    let hemi = if is_lat {
        if degrees < 0.0 { 'S' } else { 'N' }
    } else if degrees < 0.0 {
        'W'
    } else {
        'E'
    };
    if is_lat {
        format!("{deg:02}{min_whole:02}.{min_frac:05},{hemi}")
    } else {
        format!("{deg:03}{min_whole:02}.{min_frac:05},{hemi}")
    }
}

/// Check whether `fix` has valid WGS-84 coordinates and is fresh relative to `now_utc_ms`.
pub fn is_fresh_gps_fix(fix: &GpsFix, now_utc_ms: u64) -> bool {
    if fix.utc_ms == 0 || now_utc_ms == 0 {
        return false;
    }
    let stale = if fix.utc_ms > now_utc_ms {
        fix.utc_ms - now_utc_ms > 1000
    } else {
        now_utc_ms - fix.utc_ms > 3000
    };
    if stale {
        return false;
    }
    fix.lat_deg.is_finite()
        && fix.lon_deg.is_finite()
        && fix.lat_deg.abs() <= 90.0
        && fix.lon_deg.abs() <= 180.0
        && !(fix.lat_deg == 0.0 && fix.lon_deg == 0.0)
}

fn utc_parts(utc_ms: u64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let total_secs = (utc_ms / 1000) as i64;
    let ms = (utc_ms % 1000) as u32;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, min, sec, ms)
}

/// Format one NMEA `$GPGGA` sentence from a Tesla WGS-84 GPS fix.
pub fn format_gpgga_sentence(fix: &GpsFix) -> Option<String> {
    if fix.utc_ms == 0
        || !fix.lat_deg.is_finite()
        || !fix.lon_deg.is_finite()
        || fix.lat_deg.abs() > 90.0
        || fix.lon_deg.abs() > 180.0
        || (fix.lat_deg == 0.0 && fix.lon_deg == 0.0)
    {
        return None;
    }
    let (_, _, _, hour, min, sec, ms) = utc_parts(fix.utc_ms);
    let lat = format_nmea_coord(fix.lat_deg, true);
    let lon = format_nmea_coord(fix.lon_deg, false);
    let sats = fix
        .satellites
        .filter(|&s| (1..=99).contains(&s))
        .map_or_else(String::new, |s| format!("{s:02}"));
    let hdop = fix
        .hdop
        .filter(|h| h.is_finite() && *h > 0.0 && *h < 100.0)
        .map_or_else(String::new, |h| format!("{h:.1}"));
    let alt = fix
        .altitude_m
        .filter(|a| a.is_finite() && (-1000.0..=20000.0).contains(a))
        .map_or_else(String::new, |a| format!("{a:.1}"));
    let body = format!("GPGGA,{hour:02}{min:02}{sec:02}.{ms:03},{lat},{lon},1,{sats},{hdop},{alt},M,,M,,");
    Some(nmea_wrap(&body))
}

/// Format one NMEA `$GPRMC` sentence from a Tesla WGS-84 GPS fix.
pub fn format_gprmc_sentence(fix: &GpsFix) -> Option<String> {
    if fix.utc_ms == 0
        || !fix.lat_deg.is_finite()
        || !fix.lon_deg.is_finite()
        || fix.lat_deg.abs() > 90.0
        || fix.lon_deg.abs() > 180.0
        || (fix.lat_deg == 0.0 && fix.lon_deg == 0.0)
    {
        return None;
    }
    let (year, month, day, hour, min, sec, ms) = utc_parts(fix.utc_ms);
    let yy = year.rem_euclid(100);
    let lat = format_nmea_coord(fix.lat_deg, true);
    let lon = format_nmea_coord(fix.lon_deg, false);
    let speed_kn = fix
        .speed_mps
        .filter(|s| s.is_finite() && (0.0..=500.0).contains(s))
        .map_or_else(String::new, |s| format!("{:.2}", f64::from(s) * 3600.0 / 1852.0));
    let course = fix
        .course_deg
        .filter(|c| c.is_finite() && (0.0..360.0).contains(c))
        .map_or_else(String::new, |c| format!("{:.1}", if c >= 359.95 { 0.0 } else { c }));
    let body = format!(
        "GPRMC,{hour:02}{min:02}{sec:02}.{ms:03},A,{lat},{lon},{speed_kn},{course},{day:02}{month:02}{yy:02},,,A"
    );
    Some(nmea_wrap(&body))
}

/// Format one NMEA `$PASCD` sentence carrying a single gear + speed sample (m/s) with XOR checksum.
pub fn format_pascd_sentence(elapsed_secs: f64, gear: VehicleGear, speed_mps: f32) -> Option<String> {
    let gear_char = match gear {
        VehicleGear::Park => 'P',
        VehicleGear::Reverse => 'R',
        VehicleGear::Neutral => 'N',
        VehicleGear::Drive => 'D',
        VehicleGear::Unknown => return None,
    };
    if !speed_mps.is_finite() || !(0.0..=150.0).contains(&speed_mps) {
        return None;
    }
    let body = format!("PASCD,{elapsed_secs:.3},C,{gear_char},0,1,0.00,{speed_mps:.3}");
    Some(nmea_wrap(&body))
}

fn push_param(out: &mut Vec<u8>, id: u16, payload: &[u8]) {
    let len = (4 + payload.len()) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(payload);
}

fn parse_csm_params(body: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= body.len() {
        let len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        let id = u16::from_be_bytes([body[pos + 2], body[pos + 3]]);
        if len < 4 || pos + len > body.len() {
            break;
        }
        out.push((id, &body[pos + 4..pos + len]));
        pos += len;
    }
    out
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocationSubscription {
    pub gga: bool,
    pub rmc: bool,
    pub pascd: bool,
    pub gga_interval_ms: u32,
    pub rmc_interval_ms: u32,
    pub pascd_interval_ms: u32,
}

impl LocationSubscription {
    pub fn parse_start(body: &[u8]) -> Self {
        let mut sub = Self {
            gga: false,
            rmc: false,
            pascd: false,
            gga_interval_ms: 1000,
            rmc_interval_ms: 1000,
            pascd_interval_ms: 500,
        };
        let mut saw_zero = false;
        for (pid, payload) in parse_csm_params(body) {
            if pid == 0 {
                if saw_zero {
                    return Self::default();
                }
                saw_zero = true;
                if payload.len() == 2 {
                    // Component ID (must be 0 for our LocationInformationComponent)
                    if u16::from_be_bytes([payload[0], payload[1]]) != 0 {
                        return Self::default();
                    }
                    continue;
                }
            }
            match pid {
                1 if payload.is_empty() => sub.gga = true,
                2 if payload.is_empty() => sub.rmc = true,
                4 if payload.is_empty() => sub.pascd = true,
                0 | 0x8000 | 0x8001 | 0x8002 | 0x8004 if payload.len() == 4 => {
                    let ms = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]).clamp(100, 10_000);
                    let common = pid == 0 || pid == 0x8000;
                    if common || pid == 0x8001 {
                        sub.gga_interval_ms = sub.gga_interval_ms.max(ms);
                    }
                    if common || pid == 0x8002 {
                        sub.rmc_interval_ms = sub.rmc_interval_ms.max(ms);
                    }
                    if common || pid == 0x8004 {
                        sub.pascd_interval_ms = sub.pascd_interval_ms.max(ms);
                    }
                }
                _ => {}
            }
        }
        sub
    }
}

/// Encode an iAP2 `VehicleStatusUpdate (0xA101)` parameter payload for the subscribed field bitmask.
pub fn build_vehicle_status_update(t: &VehicleTelemetry, requested_mask: u32) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(range) = t.rated_range_km
        && range.is_finite()
        && (0.0..=65535.0).contains(&range)
    {
        let v = (range.round() as u16).to_be_bytes();
        if (requested_mask & (1 << 3)) != 0 {
            push_param(&mut out, 3, &v);
        }
        if (requested_mask & (1 << 11)) != 0 {
            push_param(&mut out, 11, &v);
        }
    }
    if let Some(c) = t.outside_c
        && c.is_finite()
        && (-100.0..=100.0).contains(&c)
        && (requested_mask & (1 << 4)) != 0
    {
        push_param(&mut out, 4, &(c.round() as i16).to_be_bytes());
    }
    if let Some(c) = t.inside_c
        && c.is_finite()
        && (-100.0..=100.0).contains(&c)
        && (requested_mask & (1 << 5)) != 0
    {
        push_param(&mut out, 5, &(c.round() as i16).to_be_bytes());
    }
    if let Some(soc) = t.soc_percent
        && soc.is_finite()
        && (0.0..=100.0).contains(&soc)
    {
        let low = u8::from(soc <= 20.0);
        if (requested_mask & (1 << 6)) != 0 {
            push_param(&mut out, 6, &[low]);
        }
        if (requested_mask & (1 << 15)) != 0 {
            push_param(&mut out, 15, &[low]);
        }
        if (requested_mask & (1 << 24)) != 0 {
            push_param(&mut out, 24, &((soc * 1000.0).round() as u32).to_be_bytes());
        }
    }
    let has_energy = t.energy_wh.is_some_and(|e| e.is_finite() && e >= 0.0);
    let has_cap = t.capacity_wh.is_some_and(|c| c.is_finite() && c >= 1.0);
    if (has_energy || has_cap) && (requested_mask & (1 << 21)) != 0 {
        push_param(&mut out, 21, &0u32.to_be_bytes());
    }
    if let Some(energy) = t.energy_wh
        && energy.is_finite()
        && energy >= 0.0
        && (requested_mask & (1 << 22)) != 0
    {
        push_param(&mut out, 22, &(energy.round() as u32).to_be_bytes());
    }
    if let Some(cap) = t.capacity_wh
        && cap.is_finite()
        && cap >= 1.0
        && (requested_mask & (1 << 23)) != 0
    {
        push_param(&mut out, 23, &(cap.round() as u32).to_be_bytes());
    }
    if let Some(charging) = t.charging
        && (requested_mask & (1 << 25)) != 0
    {
        push_param(&mut out, 25, &[u8::from(charging)]);
    }
    out
}

pub fn build_telemetry_identification(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let str_param = |buf: &mut Vec<u8>, id: u16, s: &str| {
        let mut bytes = s.as_bytes().to_vec();
        bytes.push(0);
        push_param(buf, id, &bytes);
    };
    str_param(&mut out, 0, name);
    str_param(&mut out, 1, "EVUITesla1,1");
    str_param(&mut out, 2, "EVUI");
    str_param(&mut out, 3, "EVUI-TESLA-001");
    str_param(&mut out, 4, "1.0.0");
    str_param(&mut out, 5, "1.0.0");

    // Messages sent by accessory (ascending order required by iOS):
    // Start/Stop CallStateUpdates (0x4154/0x4156), Start/Stop NowPlayingUpdates (0x5000/0x5002),
    // Start/Stop RouteGuidance (0x5200/0x5203), VehicleStatusUpdate (0xA101), Auth (0xAA01/0xAA03), LocationInfo (0xFFFB)
    let mut sent_ids = [
        MSG_START_CALL_STATE_UPDATES,
        MSG_STOP_CALL_STATE_UPDATES,
        MSG_START_NOW_PLAYING_UPDATES,
        MSG_STOP_NOW_PLAYING_UPDATES,
        MSG_START_ROUTE_GUIDANCE,
        MSG_STOP_ROUTE_GUIDANCE,
        MSG_VEHICLE_STATUS_UPDATE,
        MSG_AUTH_CERT_RESPONSE,
        MSG_AUTH_CHALLENGE_RESPONSE,
        MSG_LOCATION_INFO,
    ];
    sent_ids.sort_unstable();
    let mut sent = Vec::with_capacity(sent_ids.len() * 2);
    for id in sent_ids {
        sent.extend_from_slice(&id.to_be_bytes());
    }
    push_param(&mut out, 6, &sent);

    // Messages received from device (ascending order required by iOS):
    let mut recv_ids = [
        MSG_CALL_STATE_UPDATE,
        MSG_NOW_PLAYING_UPDATE,
        MSG_ROUTE_GUIDANCE_UPDATE,
        MSG_ROUTE_GUIDANCE_MANEUVER,
        MSG_ROUTE_GUIDANCE_LANES,
        MSG_START_VEHICLE_STATUS,
        MSG_STOP_VEHICLE_STATUS,
        MSG_AUTH_CERT_REQUEST,
        MSG_AUTH_CHALLENGE_REQUEST,
        MSG_AUTH_FAILED,
        MSG_AUTH_SUCCEEDED,
        MSG_START_LOCATION_INFO,
        MSG_STOP_LOCATION_INFO,
    ];
    recv_ids.sort_unstable();
    let mut recv = Vec::with_capacity(recv_ids.len() * 2);
    for id in recv_ids {
        recv.extend_from_slice(&id.to_be_bytes());
    }
    push_param(&mut out, 7, &recv);

    push_param(&mut out, 8, &[0]); // PowerProvidingCapability: None
    push_param(&mut out, 9, &0u16.to_be_bytes()); // MaxCurrentDrawn
    str_param(&mut out, 12, "en");
    str_param(&mut out, 13, "en");

    // Group 20: VehicleInformationComponent (Electric Tesla)
    let mut vehicle = Vec::new();
    push_param(&mut vehicle, 0, &3u16.to_be_bytes());
    str_param(&mut vehicle, 1, "Vehicle");
    push_param(&mut vehicle, 2, &[2]); // EngineType: Electric
    str_param(&mut vehicle, 6, "Tesla");
    str_param(&mut vehicle, 8, "Tesla");
    push_param(&mut out, 20, &vehicle);

    // Group 21: VehicleStatusComponent (EV range + temps + electric charge info)
    let mut vs = Vec::new();
    push_param(&mut vs, 0, &4u16.to_be_bytes());
    str_param(&mut vs, 1, "Vehicle Status");
    for flag_id in [3u16, 4, 5, 6, 11, 15, 21, 30] {
        push_param(&mut vs, flag_id, &[]);
    }
    push_param(&mut out, 21, &vs);

    // Group 22: LocationInformationComponent (GPGGA=17, GPRMC=18, PASCD=20)
    let mut loc = Vec::new();
    push_param(&mut loc, 0, &0u16.to_be_bytes());
    str_param(&mut loc, 1, "Location");
    push_param(&mut loc, 17, &[]); // NMEA GPGGA
    push_param(&mut loc, 18, &[]); // NMEA GPRMC
    push_param(&mut loc, 20, &[]); // NMEA PASCD vehicle speed
    push_param(&mut out, 22, &loc);

    // Group 24: WirelessCarPlayTransportComponent
    let mut wireless = Vec::new();
    push_param(&mut wireless, 0, &1u16.to_be_bytes());
    str_param(&mut wireless, 1, "Wireless CarPlay");
    push_param(&mut wireless, 2, &[]);
    push_param(&mut wireless, 4, &[]);
    push_param(&mut out, 24, &wireless);

    // Group 30: RouteGuidanceDisplayComponent (Component ID 42, supports maneuvers & lane guidance)
    let mut rg = Vec::new();
    push_param(&mut rg, 0, &ROUTE_GUIDANCE_COMPONENT_ID.to_be_bytes());
    str_param(&mut rg, 1, "RouteGuidance");
    push_param(&mut rg, 2, &256u16.to_be_bytes()); // MaxCurrentRoadNameLength
    push_param(&mut rg, 3, &256u16.to_be_bytes()); // MaxDestinationRoadNameLength
    push_param(&mut rg, 4, &256u16.to_be_bytes()); // MaxAfterManeuverRoadNameLength
    push_param(&mut rg, 5, &512u16.to_be_bytes()); // MaxManeuverDescriptionLength
    push_param(&mut rg, 6, &(ROUTE_GUIDANCE_MAX_MANEUVERS as u16).to_be_bytes());
    push_param(&mut rg, 7, &256u16.to_be_bytes()); // MaxLaneGuidanceDescriptionLength
    push_param(&mut rg, 8, &8u16.to_be_bytes());   // MaxLaneGuidanceStorageCapacity
    push_param(&mut out, 30, &rg);

    out
}

fn now_utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Run one encrypted CarPlay `type=130` iAP2 vehicle telemetry + GNSS + call-state + now-playing tunnel.
#[allow(clippy::too_many_arguments)]
pub async fn run_iap2_projection_tunnel(
    listener: TcpListener,
    shared_secret: [u8; 32],
    seed: u64,
    accessory_name: String,
    mfi: Option<Arc<dyn MfiAuthenticator>>,
    telemetry_rx: watch::Receiver<VehicleTelemetry>,
    gps_mode_rx: watch::Receiver<CarPlayGpsMode>,
    sink: Arc<dyn ProjectionSink>,
    stop: Arc<AtomicBool>,
) {
    let Ok((mut sock, _)) = listener.accept().await else {
        return;
    };
    let _ = sock.set_nodelay(true);
    let mut cipher = HapDataStreamCipher::for_accessory(&shared_secret, seed);

    let mut tx_seq: u8 = 1;
    let mut rx_ack: u8 = 0;
    let mut synced = false;
    let mut identified = false;
    let mut authenticated = false;
    let mut calls_subscribed = false;
    let mut guidance_subscribed = false;
    let mut now_playing_subscribed = false;
    struct TunnelCleanupGuard {
        sink: Arc<dyn ProjectionSink>,
        had_call: bool,
        had_guidance: bool,
        had_now_playing: bool,
    }
    impl Drop for TunnelCleanupGuard {
        fn drop(&mut self) {
            if self.had_call {
                self.sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::None);
            }
            if self.had_guidance {
                self.sink.on_route_guidance(ProtocolKind::CarPlay, None);
            }
            if self.had_now_playing {
                self.sink.on_now_playing(ProtocolKind::CarPlay, None);
            }
        }
    }

    let mut calls = PhoneCallTracker::default();
    let mut last_call_state = PhoneCallState::None;
    let mut guidance = RouteGuidanceTracker::default();
    let mut last_guidance: Option<RouteGuidanceSnapshot> = None;
    let mut now_playing = NowPlayingTracker::default();
    let mut last_now_playing: Option<NowPlayingSnapshot> = None;
    let mut cleanup = TunnelCleanupGuard {
        sink: sink.clone(),
        had_call: false,
        had_guidance: false,
        had_now_playing: false,
    };
    let mut status_mask: u32 = 0;
    let mut loc_sub = LocationSubscription::default();
    let started = Instant::now();
    let mut next_status = Instant::now();
    let mut next_gga = Instant::now();
    let mut next_rmc = Instant::now();
    let mut next_pascd = Instant::now();
    let mut last_gga_utc_ms: u64 = 0;
    let mut last_rmc_utc_ms: u64 = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Initiate iAP2 detect marker inside the encrypted stream
    let init_enc = cipher.encrypt_bytes(&IAP2_DETECT_MARKER);
    if sock.write_all(&init_enc).await.is_err() {
        return;
    }

    let mut raw = [0u8; 4096];
    let mut iap_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut csm_framer = crate::iap2::CsmFramer::default();
    let mut last_rx_seq: Option<u8> = None;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        tokio::select! {
            _ = tick.tick() => {
                if !synced {
                    continue;
                }
                let now = Instant::now();
                let t = *telemetry_rx.borrow();
                if status_mask != 0 && now >= next_status {
                    next_status = now + Duration::from_secs(1);
                    let payload = build_vehicle_status_update(&t, status_mask);
                    if !payload.is_empty() {
                        let csm = build_csm_frame(MSG_VEHICLE_STATUS_UPDATE, &payload);
                        let pkt = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, SESSION_CTRL, &csm);
                        tx_seq = tx_seq.wrapping_add(1);
                        let enc = cipher.encrypt_bytes(&pkt);
                        if sock.write_all(&enc).await.is_err() {
                            break;
                        }
                    }
                }
                if loc_sub.gga || loc_sub.rmc || loc_sub.pascd {
                    let mut nmea_batch = String::new();
                    let utc_ms = now_utc_ms();
                    let gps_mode = *gps_mode_rx.borrow();
                    if let Some(fix) = t
                        .gps
                        .filter(|f| is_fresh_gps_fix(f, utc_ms))
                        .and_then(|f| apply_gps_mode(f, gps_mode))
                    {
                        if loc_sub.gga && now >= next_gga && fix.utc_ms != last_gga_utc_ms
                            && let Some(line) = format_gpgga_sentence(&fix)
                        {
                            nmea_batch.push_str(&line);
                            last_gga_utc_ms = fix.utc_ms;
                            next_gga = now + Duration::from_millis(u64::from(loc_sub.gga_interval_ms));
                        }
                        if loc_sub.rmc && now >= next_rmc && fix.utc_ms != last_rmc_utc_ms
                            && let Some(line) = format_gprmc_sentence(&fix)
                        {
                            nmea_batch.push_str(&line);
                            last_rmc_utc_ms = fix.utc_ms;
                            next_rmc = now + Duration::from_millis(u64::from(loc_sub.rmc_interval_ms));
                        }
                    }
                    if loc_sub.pascd && now >= next_pascd
                        && let Some(speed) = t.speed_mps
                        && let Some(line) = format_pascd_sentence(started.elapsed().as_secs_f64(), t.gear, speed)
                    {
                        nmea_batch.push_str(&line);
                        next_pascd = now + Duration::from_millis(u64::from(loc_sub.pascd_interval_ms));
                    }
                    if !nmea_batch.is_empty() {
                        let mut p = Vec::new();
                        let mut bytes = nmea_batch.into_bytes();
                        bytes.push(0);
                        // LocationInformation (0xFFFB) NMEA sentence parameter ID is 0.
                        push_param(&mut p, 0, &bytes);
                        let csm = build_csm_frame(MSG_LOCATION_INFO, &p);
                        let pkt = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, SESSION_CTRL, &csm);
                        tx_seq = tx_seq.wrapping_add(1);
                        let enc = cipher.encrypt_bytes(&pkt);
                        if sock.write_all(&enc).await.is_err() {
                            break;
                        }
                    }
                }
            }
            n_res = sock.read(&mut raw) => {
                let Ok(n) = n_res else { break };
                if n == 0 {
                    break;
                }
                let Ok(opened) = cipher.feed_ciphertext(&raw[..n]) else { break };
                iap_buf.extend_from_slice(&opened);

                // Parse complete iAP2 link packets (`0xFF 0x5A` framing)
                loop {
                    if iap_buf.starts_with(&IAP2_DETECT_MARKER) {
                        iap_buf.drain(..IAP2_DETECT_MARKER.len());
                        let sync_payload: [u8; 16] = [
                            1, 4, 0x05, 0xDC, 0x03, 0xE8, 0x00, 0xC8, 3, 2,
                            SESSION_CTRL, 0, 1,
                            11, 1, 1,
                        ];
                        let pkt = encode_iap2_link_packet(IAP2_CTRL_SYNC, tx_seq, 0, 0, &sync_payload);
                        tx_seq = tx_seq.wrapping_add(1);
                        if sock.write_all(&cipher.encrypt_bytes(&pkt)).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    let Some(pos) = iap_buf.windows(2).position(|w| w == [0xFF, 0x5A]) else {
                        if iap_buf.len() > 8192 {
                            iap_buf.clear();
                        }
                        break;
                    };
                    if pos > 0 {
                        iap_buf.drain(..pos);
                    }
                    if iap_buf.len() < 9 {
                        break;
                    }
                    let pkt_len = u16::from_be_bytes([iap_buf[2], iap_buf[3]]) as usize;
                    if pkt_len < 9 || pkt_len > 65535 {
                        iap_buf.drain(..2);
                        continue;
                    }
                    if iap_buf.len() < pkt_len {
                        break;
                    }
                    let frame: Vec<u8> = iap_buf.drain(..pkt_len).collect();
                    // Verify iAP2 link header checksum (and payload checksum if payload is present).
                    if frame[..9].iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0 {
                        continue;
                    }
                    if frame.len() > 10 && frame[9..].iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0 {
                        continue;
                    }
                    let ctrl = frame[4];
                    let seq = frame[5];
                    let session_id = frame[7];
                    rx_ack = seq;

                    if (ctrl & IAP2_CTRL_SYNC) != 0 {
                        synced = true;
                        last_rx_seq = Some(seq);
                        csm_framer = crate::iap2::CsmFramer::default();
                        let ack = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, 0, &[]);
                        if sock.write_all(&cipher.encrypt_bytes(&ack)).await.is_err() {
                            return;
                        }
                        continue;
                    }

                    if frame.len() > 10 {
                        let is_dup = last_rx_seq == Some(seq);
                        last_rx_seq = Some(seq);
                        let mut sent_any_reply = false;
                        if session_id == SESSION_CTRL && !is_dup {
                            let payload = &frame[9..frame.len() - 1];
                            csm_framer.feed(payload);
                        }
                        while let Some((msg_id, body_vec)) = csm_framer.next_message() {
                            let body = body_vec.as_slice();
                            let mut reply_csm: Option<Vec<u8>> = None;
                            match msg_id {
                                MSG_AUTH_CERT_REQUEST => {
                                    if let Some(cert) = mfi.as_deref().and_then(|m| m.certificate_der().ok()) {
                                        let mut p = Vec::new();
                                        push_param(&mut p, 0, &cert);
                                        reply_csm = Some(build_csm_frame(MSG_AUTH_CERT_RESPONSE, &p));
                                    }
                                }
                                MSG_AUTH_CHALLENGE_REQUEST => {
                                    if let Some((_, ch)) = parse_csm_params(body).into_iter().find(|(id, _)| *id == 0)
                                        && let Some(sig) = mfi.as_deref().and_then(|m| m.sign_digest(ch).ok())
                                    {
                                        let mut p = Vec::new();
                                        push_param(&mut p, 0, &sig);
                                        reply_csm = Some(build_csm_frame(MSG_AUTH_CHALLENGE_RESPONSE, &p));
                                    }
                                }
                                MSG_START_IDENTIFICATION => {
                                    identified = true;
                                    calls_subscribed = false;
                                    guidance_subscribed = false;
                                    now_playing_subscribed = false;
                                    if last_call_state != PhoneCallState::None {
                                        last_call_state = calls.reset();
                                        cleanup.had_call = false;
                                        sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::None);
                                    }
                                    guidance.reset();
                                    if last_guidance.take().is_some() {
                                        cleanup.had_guidance = false;
                                        sink.on_route_guidance(ProtocolKind::CarPlay, None);
                                    }
                                    now_playing.reset();
                                    if last_now_playing.take().is_some() {
                                        cleanup.had_now_playing = false;
                                        sink.on_now_playing(ProtocolKind::CarPlay, None);
                                    }
                                    let p = build_telemetry_identification(&accessory_name);
                                    reply_csm = Some(build_csm_frame(MSG_IDENTIFICATION_INFO, &p));
                                }
                                MSG_AUTH_SUCCEEDED => {
                                    authenticated = true;
                                }
                                MSG_CALL_STATE_UPDATE => {
                                    if calls_subscribed {
                                        let next = calls.update(body);
                                        if next != last_call_state {
                                            last_call_state = next;
                                            cleanup.had_call = next != PhoneCallState::None;
                                            sink.on_phone_call_state(ProtocolKind::CarPlay, next);
                                        }
                                    }
                                }
                                MSG_NOW_PLAYING_UPDATE => {
                                    if now_playing_subscribed
                                        && let Some(next) = now_playing.update(body, now_utc_ms())
                                        && next != last_now_playing
                                    {
                                        last_now_playing = next.clone();
                                        cleanup.had_now_playing = last_now_playing.is_some();
                                        sink.on_now_playing(ProtocolKind::CarPlay, next);
                                    }
                                }
                                MSG_ROUTE_GUIDANCE_UPDATE
                                | MSG_ROUTE_GUIDANCE_MANEUVER
                                | MSG_ROUTE_GUIDANCE_LANES => {
                                    if guidance_subscribed
                                        && let Some(next) = guidance.handle_message(msg_id, body)
                                        && next != last_guidance
                                    {
                                        last_guidance = next.clone();
                                        cleanup.had_guidance = last_guidance.is_some();
                                        sink.on_route_guidance(ProtocolKind::CarPlay, next);
                                    }
                                }
                                MSG_START_VEHICLE_STATUS => {
                                    let mut mask = 0u32;
                                    for (pid, _) in parse_csm_params(body) {
                                        if pid == 21 {
                                            mask |= (1 << 21) | (1 << 22) | (1 << 23) | (1 << 24) | (1 << 25);
                                        } else if pid < 32 {
                                            mask |= 1 << pid;
                                        }
                                    }
                                    status_mask = mask;
                                    next_status = Instant::now();
                                }
                                MSG_STOP_VEHICLE_STATUS => status_mask = 0,
                                MSG_START_LOCATION_INFO => {
                                    loc_sub = LocationSubscription::parse_start(body);
                                    last_gga_utc_ms = 0;
                                    last_rmc_utc_ms = 0;
                                    let now = Instant::now();
                                    next_gga = now;
                                    next_rmc = now;
                                    next_pascd = now;
                                }
                                MSG_STOP_LOCATION_INFO => loc_sub = LocationSubscription::default(),
                                _ => {}
                            }
                            if let Some(csm) = reply_csm {
                                let pkt = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, SESSION_CTRL, &csm);
                                tx_seq = tx_seq.wrapping_add(1);
                                if sock.write_all(&cipher.encrypt_bytes(&pkt)).await.is_err() {
                                    return;
                                }
                                sent_any_reply = true;
                            }
                            if identified && authenticated && !calls_subscribed {
                                // Request only status (2), direction (3), and opaque call UUID (4) — zero contact PII.
                                let mut p = Vec::new();
                                push_param(&mut p, 2, &[]);
                                push_param(&mut p, 3, &[]);
                                push_param(&mut p, 4, &[]);
                                let csm = build_csm_frame(MSG_START_CALL_STATE_UPDATES, &p);
                                let pkt = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, SESSION_CTRL, &csm);
                                tx_seq = tx_seq.wrapping_add(1);
                                if sock.write_all(&cipher.encrypt_bytes(&pkt)).await.is_err() {
                                    return;
                                }
                                calls_subscribed = true;
                                sent_any_reply = true;
                            }
                            if identified && authenticated && !guidance_subscribed {
                                let mut p = Vec::new();
                                push_param(&mut p, 0, &ROUTE_GUIDANCE_COMPONENT_ID.to_be_bytes());
                                push_param(&mut p, 1, &[]);
                                push_param(&mut p, 2, &[]);
                                push_param(&mut p, 3, &[]);
                                let csm = build_csm_frame(MSG_START_ROUTE_GUIDANCE, &p);
                                let pkt = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, SESSION_CTRL, &csm);
                                tx_seq = tx_seq.wrapping_add(1);
                                if sock.write_all(&cipher.encrypt_bytes(&pkt)).await.is_err() {
                                    return;
                                }
                                guidance_subscribed = true;
                                sent_any_reply = true;
                            }
                            if identified && authenticated && !now_playing_subscribed {
                                // Request MediaItemAttributes (group 0: title=1, duration=4, album=6, artist=12)
                                // and PlaybackAttributes (group 1: status=0, elapsed=1, app_name=7).
                                let mut media = Vec::new();
                                for id in [1u16, 4, 6, 12] {
                                    push_param(&mut media, id, &[]);
                                }
                                let mut playback = Vec::new();
                                for id in [0u16, 1, 7] {
                                    push_param(&mut playback, id, &[]);
                                }
                                let mut p = Vec::new();
                                push_param(&mut p, 0, &media);
                                push_param(&mut p, 1, &playback);
                                let csm = build_csm_frame(MSG_START_NOW_PLAYING_UPDATES, &p);
                                let pkt = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, SESSION_CTRL, &csm);
                                tx_seq = tx_seq.wrapping_add(1);
                                if sock.write_all(&cipher.encrypt_bytes(&pkt)).await.is_err() {
                                    return;
                                }
                                now_playing_subscribed = true;
                                sent_any_reply = true;
                            }
                        }
                        if !sent_any_reply {
                            let ack = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, 0, &[]);
                            if sock.write_all(&cipher.encrypt_bytes(&ack)).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
    drop(cleanup);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verify_nmea_checksum(s: &str) {
        assert!(s.starts_with('$') && s.ends_with("\r\n"), "bad framing: {s:?}");
        let star = s.find('*').unwrap();
        let body = &s[1..star];
        let want = body.bytes().fold(0u8, |a, b| a ^ b);
        assert_eq!(&s[star + 1..star + 3], format!("{want:02X}"), "bad checksum: {s:?}");
    }

    #[test]
    fn pascd_sentence_formats_valid_nmea_checksum() {
        let s = format_pascd_sentence(12.345, VehicleGear::Drive, 15.25).unwrap();
        assert!(s.starts_with("$PASCD,12.345,C,D,0,1,0.00,15.250*"));
        verify_nmea_checksum(&s);
        assert!(format_pascd_sentence(1.0, VehicleGear::Unknown, 0.0).is_none());
    }

    #[test]
    fn gpgga_and_gprmc_format_coordinates_date_hemispheres_and_carry() {
        // 2026-03-15T14:25:36.500Z = 1773584736500 ms
        let fix = GpsFix {
            utc_ms: 1_773_584_736_500,
            lat_deg: 31.230416,
            lon_deg: 121.473701,
            altitude_m: Some(12.5),
            hdop: Some(0.8),
            satellites: Some(9),
            speed_mps: Some(10.0),
            course_deg: Some(359.98), // wraps to 0.0
        };
        let gga = format_gpgga_sentence(&fix).unwrap();
        verify_nmea_checksum(&gga);
        assert!(gga.starts_with("$GPGGA,142536.500,3113.82496,N,12128.42206,E,1,09,0.8,12.5,M,,M,,*"), "{gga}");

        let rmc = format_gprmc_sentence(&fix).unwrap();
        verify_nmea_checksum(&rmc);
        assert!(rmc.starts_with("$GPRMC,142536.500,A,3113.82496,N,12128.42206,E,19.44,0.0,150326,,,A*"), "{rmc}");

        // Southern & Western hemispheres + carry from 59.999999 min into next degree.
        let carry = GpsFix {
            utc_ms: 1_773_584_736_000,
            lat_deg: -33.99999999,
            lon_deg: -122.5,
            altitude_m: None,
            hdop: None,
            satellites: None,
            speed_mps: None,
            course_deg: None,
        };
        let gga2 = format_gpgga_sentence(&carry).unwrap();
        verify_nmea_checksum(&gga2);
        assert!(gga2.starts_with("$GPGGA,142536.000,3400.00000,S,12230.00000,W,1,,,,M,,M,,*"), "{gga2}");

        // Freshness & invalid guards
        assert!(is_fresh_gps_fix(&fix, fix.utc_ms + 2000));
        assert!(!is_fresh_gps_fix(&fix, fix.utc_ms + 3001));
        assert!(!is_fresh_gps_fix(&fix, fix.utc_ms - 1001));
        let zero = GpsFix { lat_deg: 0.0, lon_deg: 0.0, ..fix };
        assert!(!is_fresh_gps_fix(&zero, fix.utc_ms));
    }

    #[test]
    fn start_location_parses_gga_rmc_pascd_and_intervals() {
        let mut body = Vec::new();
        push_param(&mut body, 0, &0u16.to_be_bytes());
        push_param(&mut body, 1, &[]);
        push_param(&mut body, 2, &[]);
        push_param(&mut body, 4, &[]);
        push_param(&mut body, 0x8004, &250u32.to_be_bytes());
        let sub = LocationSubscription::parse_start(&body);
        assert!(sub.gga && sub.rmc && sub.pascd);
        assert_eq!(sub.gga_interval_ms, 1000);
        assert_eq!(sub.pascd_interval_ms, 500);

        // Wrong component ID is rejected
        let mut bad = Vec::new();
        push_param(&mut bad, 0, &9u16.to_be_bytes());
        push_param(&mut bad, 1, &[]);
        let sub_bad = LocationSubscription::parse_start(&bad);
        assert!(!sub_bad.gga && !sub_bad.rmc && !sub_bad.pascd);
    }

    #[test]
    fn identification_contains_vehicle_status_and_location_components_with_sorted_ids() {
        let raw = build_telemetry_identification("EVUI Tesla");
        let params = parse_csm_params(&raw);
        let sent = params.iter().find(|(id, _)| *id == 6).unwrap().1;
        let sent_ids: Vec<u16> = sent.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        assert!(sent_ids.windows(2).all(|w| w[0] < w[1]), "sent IDs must be strictly ascending: {sent_ids:x?}");
        assert!(sent_ids.contains(&MSG_VEHICLE_STATUS_UPDATE) && sent_ids.contains(&MSG_LOCATION_INFO));

        let loc = params.iter().find(|(id, _)| *id == 22).unwrap().1;
        let loc_ids: Vec<u16> = parse_csm_params(loc).into_iter().map(|(id, _)| id).collect();
        assert!(loc_ids.contains(&17) && loc_ids.contains(&18) && loc_ids.contains(&20));
    }

    #[test]
    fn vehicle_status_update_encodes_ev_battery_range_and_temps() {
        let t = VehicleTelemetry {
            gear: VehicleGear::Park,
            speed_mps: Some(0.0),
            soc_percent: Some(67.2),
            rated_range_km: Some(322.5),
            energy_wh: Some(45920.0),
            capacity_wh: Some(68420.0),
            charging: Some(false),
            outside_c: Some(-1.0),
            inside_c: Some(21.0),
            gps: None,
            ..VehicleTelemetry::default()
        };
        let mask = (1 << 3) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 21) | (1 << 22) | (1 << 23) | (1 << 24) | (1 << 25);
        let wire = build_vehicle_status_update(&t, mask);
        let parsed = parse_csm_params(&wire);
        assert_eq!(parsed.len(), 9);
        assert_eq!(parsed[0], (3, &323u16.to_be_bytes()[..]));
        assert_eq!(parsed[1], (4, &(-1i16).to_be_bytes()[..]));
        assert_eq!(parsed[2], (5, &21i16.to_be_bytes()[..]));
        assert_eq!(parsed[3], (6, &[0u8][..]));
        assert_eq!(parsed[4], (24, &67200u32.to_be_bytes()[..]));
        assert_eq!(parsed[5], (21, &0u32.to_be_bytes()[..]));
        assert_eq!(parsed[6], (22, &45920u32.to_be_bytes()[..]));
        assert_eq!(parsed[7], (23, &68420u32.to_be_bytes()[..]));
        assert_eq!(parsed[8], (25, &[0u8][..]));
    }

    #[test]
    fn phone_call_tracker_handles_ringing_active_hangup_and_multicall_ambiguity() {
        let mut t = PhoneCallTracker::default();
        let make_update = |status: u8, direction: u8, uuid: &str| {
            let mut body = Vec::new();
            push_param(&mut body, 2, &[status]);
            push_param(&mut body, 3, &[direction]);
            let mut u = uuid.as_bytes().to_vec();
            u.push(0);
            push_param(&mut body, 4, &u);
            // Unsolicited contact name (param 1) must be skipped safely.
            push_param(&mut body, 1, b"Alice\0");
            body
        };

        // Incoming ringing call (status=2, direction=1)
        assert_eq!(t.update(&make_update(2, 1, "call-1")), PhoneCallState::Ringing);
        // Answered -> active (status=4)
        assert_eq!(t.update(&make_update(4, 1, "call-1")), PhoneCallState::Active);
        // Second concurrent call arrives -> ambiguous, returns None
        assert_eq!(t.update(&make_update(2, 1, "call-2")), PhoneCallState::None);
        // Second call disconnects (status=0) -> back to single Active call
        assert_eq!(t.update(&make_update(0, 1, "call-2")), PhoneCallState::Active);
        // First call disconnects (status=6) -> idle
        assert_eq!(t.update(&make_update(6, 1, "call-1")), PhoneCallState::None);
    }

    #[test]
    fn route_guidance_tracker_parses_amap_turns_lanes_and_resets_on_reroute_or_idle() {
        // Verify identification advertises Group 30 (component 42) and sorted 0x5200..0x5204 IDs
        let ident = build_telemetry_identification("EVUI Tesla");
        let ident_params = parse_csm_params(&ident);
        assert!(ident_params.iter().any(|(id, _)| *id == 30), "missing Group 30 RouteGuidanceDisplayComponent");
        let sent_bytes = ident_params.iter().find(|(id, _)| *id == 6).unwrap().1;
        let sent: Vec<u16> = sent_bytes.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        assert!(sent.windows(2).all(|w| w[0] < w[1]), "sent IDs must be strictly ascending");
        assert!(sent.contains(&MSG_START_ROUTE_GUIDANCE) && sent.contains(&MSG_STOP_ROUTE_GUIDANCE));
        let recv_bytes = ident_params.iter().find(|(id, _)| *id == 7).unwrap().1;
        let recv: Vec<u16> = recv_bytes.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        assert!(recv.windows(2).all(|w| w[0] < w[1]), "recv IDs must be strictly ascending");
        assert!(recv.contains(&MSG_ROUTE_GUIDANCE_UPDATE));
        assert!(recv.contains(&MSG_ROUTE_GUIDANCE_MANEUVER));
        assert!(recv.contains(&MSG_ROUTE_GUIDANCE_LANES));

        let mut tracker = RouteGuidanceTracker::default();
        let cstr = |s: &str| {
            let mut v = s.as_bytes().to_vec();
            v.push(0);
            v
        };

        // 1. Maneuver 0 (RightTurn into 世纪大道, linked to lane index 0)
        let mut m0 = Vec::new();
        push_param(&mut m0, 0, &ROUTE_GUIDANCE_COMPONENT_ID.to_be_bytes());
        push_param(&mut m0, 1, &0u16.to_be_bytes());
        push_param(&mut m0, 2, &cstr("前方右转进入世纪大道"));
        push_param(&mut m0, 3, &[2]); // RightTurn
        push_param(&mut m0, 4, &cstr("世纪大道"));
        push_param(&mut m0, 5, &250u32.to_be_bytes());
        push_param(&mut m0, 12, &0u16.to_be_bytes());
        push_param(&mut m0, 13, &cstr("出口 12"));
        assert!(tracker.handle_message(MSG_ROUTE_GUIDANCE_MANEUVER, &m0).is_some());

        // 2. Lane guidance 0: left-straight (usable) + right (preferred)
        let mut lane_left = Vec::new();
        push_param(&mut lane_left, 0, &0u16.to_be_bytes());
        let mut a1 = Vec::new();
        a1.extend_from_slice(&(-90i16).to_be_bytes());
        a1.extend_from_slice(&0i16.to_be_bytes());
        push_param(&mut lane_left, 1, &a1);
        push_param(&mut lane_left, 2, &[1]); // Good
        let mut lane_right = Vec::new();
        push_param(&mut lane_right, 0, &1u16.to_be_bytes());
        push_param(&mut lane_right, 1, &90i16.to_be_bytes());
        push_param(&mut lane_right, 2, &[2]); // Preferred

        let mut l0 = Vec::new();
        push_param(&mut l0, 0, &ROUTE_GUIDANCE_COMPONENT_ID.to_be_bytes());
        push_param(&mut l0, 1, &0u16.to_be_bytes());
        push_param(&mut l0, 2, &lane_left);
        push_param(&mut l0, 2, &lane_right);
        push_param(&mut l0, 3, &cstr("请走最右侧车道"));
        assert!(tracker.handle_message(MSG_ROUTE_GUIDANCE_LANES, &l0).is_some());

        // 3. State update (Active, AMap, remaining 3.4 km / 7 min, 200 m to maneuver 0)
        let mut s1 = Vec::new();
        push_param(&mut s1, 0, &ROUTE_GUIDANCE_COMPONENT_ID.to_be_bytes());
        push_param(&mut s1, 1, &[1]); // Active
        push_param(&mut s1, 3, &cstr("张杨路"));
        push_param(&mut s1, 4, &cstr("东方明珠"));
        push_param(&mut s1, 6, &420u32.to_be_bytes());
        push_param(&mut s1, 7, &3400u32.to_be_bytes());
        push_param(&mut s1, 10, &200u32.to_be_bytes());
        push_param(&mut s1, 11, &cstr("200"));
        push_param(&mut s1, 12, &[2]); // meters
        push_param(&mut s1, 13, &0u16.to_be_bytes());
        push_param(&mut s1, 14, &12u16.to_be_bytes());
        push_param(&mut s1, 16, &0u16.to_be_bytes());
        push_param(&mut s1, 18, &[1]);
        push_param(&mut s1, 19, &cstr("高德地图"));

        let snap = tracker
            .handle_message(MSG_ROUTE_GUIDANCE_UPDATE, &s1)
            .flatten()
            .expect("active guidance snapshot");
        assert!(snap.active);
        assert_eq!(snap.state, RouteGuidanceState::Active);
        assert_eq!(snap.source_app.as_deref(), Some("高德地图"));
        assert_eq!(snap.current_road.as_deref(), Some("张杨路"));
        assert_eq!(snap.destination.as_deref(), Some("东方明珠"));
        assert_eq!(snap.next_maneuver_m, Some(200));
        assert_eq!(snap.next_maneuver_display.as_deref(), Some("200 米"));
        assert_eq!(snap.maneuver_type, Some(2));
        assert_eq!(snap.instruction.as_deref(), Some("前方右转进入世纪大道"));
        assert_eq!(snap.after_road.as_deref(), Some("世纪大道"));
        assert_eq!(snap.exit_info.as_deref(), Some("出口 12"));
        assert_eq!(snap.lane_description.as_deref(), Some("请走最右侧车道"));
        assert_eq!(snap.lanes.len(), 2);
        assert_eq!(snap.lanes[1].angles, vec![90]);
        assert_eq!(snap.lanes[1].status, 2);

        // Explicitly cancelling lane display (param 18 = 0) must hide stale lane arrows immediately!
        let mut hide_lanes = Vec::new();
        push_param(&mut hide_lanes, 0, &ROUTE_GUIDANCE_COMPONENT_ID.to_be_bytes());
        push_param(&mut hide_lanes, 18, &[0]);
        let snap_no_lanes = tracker
            .handle_message(MSG_ROUTE_GUIDANCE_UPDATE, &hide_lanes)
            .flatten()
            .expect("guidance stays active without lanes");
        assert!(snap_no_lanes.lanes.is_empty());
        assert_eq!(snap_no_lanes.lane_description, None);

        // Sending a new explicit lane index (param 16) later on the same route must re-show lanes without requiring param 18=1.
        let mut next_lanes = Vec::new();
        push_param(&mut next_lanes, 0, &ROUTE_GUIDANCE_COMPONENT_ID.to_be_bytes());
        push_param(&mut next_lanes, 16, &0u16.to_be_bytes());
        let snap_resumed = tracker
            .handle_message(MSG_ROUTE_GUIDANCE_UPDATE, &next_lanes)
            .flatten()
            .expect("lanes reappear on new explicit lane index");
        assert_eq!(snap_resumed.lanes.len(), 2);

        // Foreign component ID must be rejected without corrupting state
        let mut foreign = Vec::new();
        push_param(&mut foreign, 0, &99u16.to_be_bytes());
        push_param(&mut foreign, 1, &[0]);
        assert!(tracker.handle_message(MSG_ROUTE_GUIDANCE_UPDATE, &foreign).is_none());
        assert!(tracker.snapshot().is_some());

        // Idle state (0) clears active guidance cleanly including current_road & source_app
        let mut idle = Vec::new();
        push_param(&mut idle, 1, &[0]);
        assert_eq!(tracker.handle_message(MSG_ROUTE_GUIDANCE_UPDATE, &idle), Some(None));
        assert!(tracker.snapshot().is_none());

        // Starting a second session without road/source fields must not inherit stale values from trip 1
        let mut s2 = Vec::new();
        push_param(&mut s2, 0, &ROUTE_GUIDANCE_COMPONENT_ID.to_be_bytes());
        push_param(&mut s2, 1, &[1]); // Active
        push_param(&mut s2, 4, &cstr("虹桥机场"));
        let snap2 = tracker
            .handle_message(MSG_ROUTE_GUIDANCE_UPDATE, &s2)
            .flatten()
            .expect("second guidance session");
        assert_eq!(snap2.destination.as_deref(), Some("虹桥机场"));
        assert_eq!(snap2.current_road, None);
        assert_eq!(snap2.source_app, None);
    }

    #[test]
    fn gcj02_to_wgs84_calibrates_china_coords_and_preserves_overseas() {
        // Shanghai People's Square WGS-84 ~(31.2304, 121.4737) -> GCJ-02 forward then inverse returns within 1e-6 deg.
        let (orig_lat, orig_lon) = (31.230416, 121.473701);
        let (dlat, dlon) = wgs84_to_gcj02_delta(orig_lat, orig_lon);
        let (gcj_lat, gcj_lon) = (orig_lat + dlat, orig_lon + dlon);
        assert!((gcj_lat - orig_lat).abs() > 0.001 || (gcj_lon - orig_lon).abs() > 0.001);
        let (restored_lat, restored_lon) = gcj02_to_wgs84(gcj_lat, gcj_lon);
        assert!((restored_lat - orig_lat).abs() < 1e-6, "lat err {}", (restored_lat - orig_lat).abs());
        assert!((restored_lon - orig_lon).abs() < 1e-6, "lon err {}", (restored_lon - orig_lon).abs());

        // Overseas coordinate (San Francisco) is left untouched.
        let (sf_lat, sf_lon) = gcj02_to_wgs84(37.7749, -122.4194);
        assert_eq!((sf_lat, sf_lon), (37.7749, -122.4194));

        // GPS mode `Off` suppresses fix; `Gcj02` applies conversion.
        let fix = GpsFix {
            utc_ms: 1_773_584_736_500,
            lat_deg: gcj_lat,
            lon_deg: gcj_lon,
            altitude_m: None,
            hdop: None,
            satellites: None,
            speed_mps: None,
            course_deg: None,
        };
        assert!(apply_gps_mode(fix, CarPlayGpsMode::Off).is_none());
        let fixed = apply_gps_mode(fix, CarPlayGpsMode::Gcj02).unwrap();
        assert!((fixed.lat_deg - orig_lat).abs() < 1e-6);
    }

    #[test]
    fn now_playing_tracker_parses_metadata_deltas_and_clears_when_stopped() {
        let cstr = |s: &str| {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            b
        };
        let mut tracker = NowPlayingTracker::default();
        let mut media = Vec::new();
        push_param(&mut media, 1, &cstr("稻香"));
        push_param(&mut media, 4, &223_000u32.to_be_bytes());
        push_param(&mut media, 6, &cstr("魔杰座"));
        push_param(&mut media, 12, &cstr("周杰伦"));
        let mut pb = Vec::new();
        push_param(&mut pb, 0, &[1]); // Playing
        push_param(&mut pb, 1, &45_000u32.to_be_bytes());
        push_param(&mut pb, 6, &[2]); // RepeatMode (must NOT overwrite app_name!)
        push_param(&mut pb, 7, &cstr("QQ音乐"));
        let mut msg = Vec::new();
        push_param(&mut msg, 0, &media);
        push_param(&mut msg, 1, &pb);

        let snap = tracker.update(&msg, 1_000).flatten().expect("now playing snapshot");
        assert!(snap.active && snap.playing);
        assert_eq!(snap.title.as_deref(), Some("稻香"));
        assert_eq!(snap.artist.as_deref(), Some("周杰伦"));
        assert_eq!(snap.album.as_deref(), Some("魔杰座"));
        assert_eq!(snap.app_name.as_deref(), Some("QQ音乐"));
        assert_eq!(snap.duration_ms, Some(223_000));
        assert_eq!(snap.elapsed_ms, Some(45_000));

        // Delta pause update preserves existing title/artist
        let mut pb2 = Vec::new();
        push_param(&mut pb2, 0, &[2]); // Paused
        push_param(&mut pb2, 1, &60_000u32.to_be_bytes());
        let mut msg2 = Vec::new();
        push_param(&mut msg2, 1, &pb2);
        let snap2 = tracker.update(&msg2, 2_000).flatten().expect("paused snapshot");
        assert!(!snap2.playing);
        assert_eq!(snap2.title.as_deref(), Some("稻香"));
        assert_eq!(snap2.elapsed_ms, Some(60_000));
    }
}
