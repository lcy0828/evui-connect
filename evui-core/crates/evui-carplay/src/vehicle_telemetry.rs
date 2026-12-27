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

use evui_media_bus::{GpsFix, PhoneCallState, ProjectionSink, ProtocolKind, VehicleGear, VehicleTelemetry};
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
const MSG_AUTH_FAILED: u16 = 0xAA04;
const MSG_AUTH_SUCCEEDED: u16 = 0xAA05;
const MSG_START_VEHICLE_STATUS: u16 = 0xA100;
const MSG_VEHICLE_STATUS_UPDATE: u16 = 0xA101;
const MSG_STOP_VEHICLE_STATUS: u16 = 0xA102;
const MSG_START_LOCATION_INFO: u16 = 0xFFFA;
const MSG_LOCATION_INFO: u16 = 0xFFFB;
const MSG_STOP_LOCATION_INFO: u16 = 0xFFFC;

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
    // Start/Stop CallStateUpdates (0x4154/0x4156), VehicleStatusUpdate (0xA101), Auth (0xAA01/0xAA03), LocationInfo (0xFFFB)
    let mut sent_ids = [
        MSG_START_CALL_STATE_UPDATES,
        MSG_STOP_CALL_STATE_UPDATES,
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

    out
}

fn now_utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Run one encrypted CarPlay `type=130` iAP2 vehicle telemetry + GNSS + call-state tunnel.
pub async fn run_iap2_projection_tunnel(
    listener: TcpListener,
    shared_secret: [u8; 32],
    seed: u64,
    accessory_name: String,
    mfi: Option<Arc<dyn MfiAuthenticator>>,
    telemetry_rx: watch::Receiver<VehicleTelemetry>,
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
    let mut calls = PhoneCallTracker::default();
    let mut last_call_state = PhoneCallState::None;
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
                    if let Some(fix) = t.gps.filter(|f| is_fresh_gps_fix(f, utc_ms)) {
                        if loc_sub.gga && now >= next_gga && fix.utc_ms > last_gga_utc_ms
                            && let Some(line) = format_gpgga_sentence(&fix)
                        {
                            nmea_batch.push_str(&line);
                            last_gga_utc_ms = fix.utc_ms;
                            next_gga = now + Duration::from_millis(u64::from(loc_sub.gga_interval_ms));
                        }
                        if loc_sub.rmc && now >= next_rmc && fix.utc_ms > last_rmc_utc_ms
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
                    let ctrl = frame[4];
                    let seq = frame[5];
                    rx_ack = seq;

                    if (ctrl & IAP2_CTRL_SYNC) != 0 {
                        synced = true;
                        let ack = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, 0, &[]);
                        if sock.write_all(&cipher.encrypt_bytes(&ack)).await.is_err() {
                            return;
                        }
                        continue;
                    }

                    if frame.len() > 10 {
                        let payload = &frame[9..frame.len() - 1];
                        if payload.len() >= 6 && payload[0] == 0x40 && payload[1] == 0x40 {
                            let msg_id = u16::from_be_bytes([payload[4], payload[5]]);
                            let body = &payload[6..];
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
                                    if last_call_state != PhoneCallState::None {
                                        last_call_state = calls.reset();
                                        sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::None);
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
                                            sink.on_phone_call_state(ProtocolKind::CarPlay, next);
                                        }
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
                                    if last_call_state != PhoneCallState::None {
                                        sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::None);
                                    }
                                    return;
                                }
                            } else {
                                let ack = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, 0, &[]);
                                if sock.write_all(&cipher.encrypt_bytes(&ack)).await.is_err() {
                                    if last_call_state != PhoneCallState::None {
                                        sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::None);
                                    }
                                    return;
                                }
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
                                    if last_call_state != PhoneCallState::None {
                                        sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::None);
                                    }
                                    return;
                                }
                                calls_subscribed = true;
                            }
                        }
                    }
                }
            }
        }
    }
    if last_call_state != PhoneCallState::None {
        sink.on_phone_call_state(ProtocolKind::CarPlay, PhoneCallState::None);
    }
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
}
