//! CarPlay AirPlay `type=130` iAP2 Projection Tunnel (`E9459FD0-BCAD-4C45-820F-1E72447EF2F2`).
//!
//! Feeds live Tesla EV telemetry into Apple CarPlay over the encrypted TCP iAP2 data channel:
//! - `VehicleStatusUpdate (0xDA01)`: EV range (km), max range, low-range warning, SOC (‰),
//!   energy (Wh), capacity (Wh), charging state, outside & cabin temperature (°C).
//! - `LocationInformation (0xFFFB)`: NMEA `$PASCD` vehicle speed & gear motion sentences
//!   for tunnel dead-reckoning and smooth map matching.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use evui_media_bus::{VehicleGear, VehicleTelemetry};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::crypto::HapDataStreamCipher;
use crate::iap2::{
    IAP2_CTRL_ACK, IAP2_CTRL_SYNC, IAP2_DETECT_MARKER, MSG_AUTH_CERT_REQUEST,
    MSG_AUTH_CERT_RESPONSE, MSG_AUTH_CHALLENGE_REQUEST, MSG_AUTH_CHALLENGE_RESPONSE,
    MSG_IDENTIFICATION_INFO, MSG_START_IDENTIFICATION, encode_iap2_link_packet,
};

fn build_csm_frame(msg_id: u16, body: &[u8]) -> Vec<u8> {
    let total = (6 + body.len()) as u16;
    let mut out = Vec::with_capacity(usize::from(total));
    out.extend_from_slice(&[0x40, 0x40]);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&msg_id.to_be_bytes());
    out.extend_from_slice(body);
    out
}
use crate::mfi::MfiAuthenticator;

pub const IAP2_PROJECTION_CLIENT_UUID: &str = "E9459FD0-BCAD-4C45-820F-1E72447EF2F2";

const SESSION_CTRL: u8 = 10;
const MSG_START_VEHICLE_STATUS: u16 = 0xDA00;
const MSG_VEHICLE_STATUS_UPDATE: u16 = 0xDA01;
const MSG_STOP_VEHICLE_STATUS: u16 = 0xDA02;
const MSG_START_LOCATION_INFO: u16 = 0xFFFA;
const MSG_LOCATION_INFO: u16 = 0xFFFB;
const MSG_STOP_LOCATION_INFO: u16 = 0xFFFC;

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
    let cksum = body.bytes().fold(0u8, |acc, b| acc ^ b);
    Some(format!("${body}*{cksum:02X}\r\n"))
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

/// Encode an iAP2 `VehicleStatusUpdate (0xDA01)` parameter payload for the subscribed field bitmask.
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

fn build_telemetry_identification(name: &str) -> Vec<u8> {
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
    // Messages sent by accessory: VehicleStatusUpdate (0xDA01), LocationInformation (0xFFFB)
    let mut sent = Vec::new();
    for id in [MSG_VEHICLE_STATUS_UPDATE, MSG_LOCATION_INFO] {
        sent.extend_from_slice(&id.to_be_bytes());
    }
    push_param(&mut out, 6, &sent);
    // Messages received from device: Start/Stop VehicleStatus, Start/Stop Location
    let mut recv = Vec::new();
    for id in [
        MSG_START_VEHICLE_STATUS,
        MSG_STOP_VEHICLE_STATUS,
        MSG_START_LOCATION_INFO,
        MSG_STOP_LOCATION_INFO,
    ] {
        recv.extend_from_slice(&id.to_be_bytes());
    }
    push_param(&mut out, 7, &recv);
    push_param(&mut out, 8, &[0]); // PowerProvidingCapability: None
    push_param(&mut out, 9, &0u16.to_be_bytes()); // MaxCurrentDrawn
    str_param(&mut out, 12, "en");
    str_param(&mut out, 13, "en");
    // VehicleStatusComponent (param 20): EV range + temps + charge info
    let mut vs = Vec::new();
    push_param(&mut vs, 0, &1u16.to_be_bytes());
    str_param(&mut vs, 1, "TeslaVehicleStatus");
    for flag_id in [3u16, 4, 5, 6, 11, 15, 21, 22, 23, 24, 25] {
        push_param(&mut vs, flag_id, &[]);
    }
    push_param(&mut out, 20, &vs);
    // LocationInformationComponent (param 22): PASCD vehicle speed
    let mut loc = Vec::new();
    push_param(&mut loc, 0, &2u16.to_be_bytes());
    str_param(&mut loc, 1, "TeslaMotion");
    push_param(&mut loc, 10, &[]); // NMEA PASCD vehicle speed sentence
    push_param(&mut out, 22, &loc);
    out
}

/// Run one encrypted CarPlay `type=130` iAP2 vehicle telemetry tunnel.
pub async fn run_iap2_projection_tunnel(
    listener: TcpListener,
    shared_secret: [u8; 32],
    seed: u64,
    accessory_name: String,
    mfi: Option<Arc<dyn MfiAuthenticator>>,
    telemetry_rx: watch::Receiver<VehicleTelemetry>,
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
    let mut status_mask: u32 = 0;
    let mut pascd_subscribed = false;
    let started = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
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
                let t = *telemetry_rx.borrow();
                if status_mask != 0 {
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
                if pascd_subscribed
                    && let Some(speed) = t.speed_mps
                    && let Some(nmea) = format_pascd_sentence(started.elapsed().as_secs_f64(), t.gear, speed)
                {
                    let mut p = Vec::new();
                    let mut bytes = nmea.into_bytes();
                    bytes.push(0);
                    push_param(&mut p, 1, &bytes);
                    let csm = build_csm_frame(MSG_LOCATION_INFO, &p);
                    let pkt = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, SESSION_CTRL, &csm);
                    tx_seq = tx_seq.wrapping_add(1);
                    let enc = cipher.encrypt_bytes(&pkt);
                    if sock.write_all(&enc).await.is_err() {
                        break;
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
                    // Skip detect marker echo if present
                    if iap_buf.starts_with(&IAP2_DETECT_MARKER) {
                        iap_buf.drain(..IAP2_DETECT_MARKER.len());
                        // Send Link SYNC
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
                                    let p = build_telemetry_identification(&accessory_name);
                                    reply_csm = Some(build_csm_frame(MSG_IDENTIFICATION_INFO, &p));
                                }
                                MSG_START_VEHICLE_STATUS => {
                                    let mut mask = 0u32;
                                    for (pid, _) in parse_csm_params(body) {
                                        if pid == 21 {
                                            mask |= (1 << 22) | (1 << 23) | (1 << 24) | (1 << 25);
                                        } else if pid < 32 {
                                            mask |= 1 << pid;
                                        }
                                    }
                                    status_mask = mask;
                                }
                                MSG_STOP_VEHICLE_STATUS => status_mask = 0,
                                MSG_START_LOCATION_INFO => pascd_subscribed = true,
                                MSG_STOP_LOCATION_INFO => pascd_subscribed = false,
                                _ => {}
                            }
                            if let Some(csm) = reply_csm {
                                let pkt = encode_iap2_link_packet(IAP2_CTRL_ACK, tx_seq, rx_ack, SESSION_CTRL, &csm);
                                tx_seq = tx_seq.wrapping_add(1);
                                if sock.write_all(&cipher.encrypt_bytes(&pkt)).await.is_err() {
                                    return;
                                }
                            } else {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pascd_sentence_formats_valid_nmea_checksum() {
        let s = format_pascd_sentence(12.345, VehicleGear::Drive, 15.25).unwrap();
        assert!(s.starts_with("$PASCD,12.345,C,D,0,1,0.00,15.250*"));
        assert!(s.ends_with("\r\n"));
        let star = s.find('*').unwrap();
        let body = &s[1..star];
        let want = body.bytes().fold(0u8, |a, b| a ^ b);
        assert_eq!(&s[star + 1..star + 3], format!("{want:02X}"));
        assert!(format_pascd_sentence(1.0, VehicleGear::Unknown, 0.0).is_none());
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
        };
        let mask = (1 << 3) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 22) | (1 << 23) | (1 << 24) | (1 << 25);
        let wire = build_vehicle_status_update(&t, mask);
        let parsed = parse_csm_params(&wire);
        assert_eq!(parsed.len(), 8);
        assert_eq!(parsed[0], (3, &323u16.to_be_bytes()[..]));
        assert_eq!(parsed[1], (4, &(-1i16).to_be_bytes()[..]));
        assert_eq!(parsed[2], (5, &21i16.to_be_bytes()[..]));
        assert_eq!(parsed[3], (6, &[0u8][..]));
        assert_eq!(parsed[4], (24, &67200u32.to_be_bytes()[..]));
        assert_eq!(parsed[5], (22, &45920u32.to_be_bytes()[..]));
        assert_eq!(parsed[6], (23, &68420u32.to_be_bytes()[..]));
        assert_eq!(parsed[7], (25, &[0u8][..]));
    }
}
