//! Complete Wireless iAP2 Link Layer & CarPlay Trigger Engine (`evui-carplay::iap2`).
//!
//! Implements the real Apple iAP2 wireless CarPlay handshake over Bluetooth RFCOMM:
//! 1. Link initialization marker (`FF 55 02 00 EE 10`) + Link Synchronization (`SYNC` v1) + ACK/retransmit window
//! 2. Control Session Message (`0x40 0x40`) framing & TLV parameter encoding/decoding
//! 3. `0x1D00 -> 0x1D01` Accessory Identification (with automatic narrowing fallback on `0x1D03`)
//! 4. `0xAA00 -> 0xAA01` & `0xAA02 -> 0xAA03` MFi 3.0 certificate & challenge signing
//! 5. `0x5702` / `0x4E0E -> 0x5703` Wi-Fi credentials handover (SSID, WPA2 passphrase, active 5 GHz channel)
//! 6. `0x4300 -> 0x4301` Start Wireless CarPlay Session (endpoint IP, port 7000, deviceID, pkHex, sourceVersion)
//! 7. 3-second AirPlay connect nudge + continuous heartbeat reading/ACKing so iOS never tears down the session.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

use crate::airplay_info::SOURCE_VERSION;
use crate::mfi::MfiAuthenticator;

/// iPhone-hosted Wireless iAP2 service (headunit connects outbound as RFCOMM client).
pub const PHONE_IAP_UUID: &str = "00000000-deca-fade-deca-deafdecacafe";
/// Alias retained for existing references.
pub const IAP2_SPP_UUID: &str = PHONE_IAP_UUID;
/// Accessory-hosted Wireless iAP2 service (iPhone connects inbound as RFCOMM client).
pub const WIRELESS_IAP_UUID: &str = "00000000-deca-fade-deca-deafdecacaff";
/// Accessory-hosted Wireless CarPlay profile UUID advertised over SDP.
pub const CARPLAY_UUID: &str = "ec884348-cd41-40a2-9727-575d50bf1fd3";

pub const IAP2_DETECT_MARKER: [u8; 6] = [0xFF, 0x55, 0x02, 0x00, 0xEE, 0x10];

pub const IAP2_CTRL_SYNC: u8 = 0x80;
pub const IAP2_CTRL_ACK: u8 = 0x40;
pub const IAP2_CTRL_EAK: u8 = 0x20;
pub const IAP2_CTRL_RST: u8 = 0x10;

const SESSION_CTRL: u8 = 10;
const SESSION_EA: u8 = 11;
const SESSION_FILE: u8 = 12;

pub const MSG_START_IDENTIFICATION: u16 = 0x1D00;
pub const MSG_IDENTIFICATION_INFO: u16 = 0x1D01;
pub const MSG_IDENTIFICATION_ACCEPTED: u16 = 0x1D02;
pub const MSG_IDENTIFICATION_REJECTED: u16 = 0x1D03;
pub const MSG_AUTH_CERT_REQUEST: u16 = 0xAA00;
pub const MSG_AUTH_CERT_RESPONSE: u16 = 0xAA01;
pub const MSG_AUTH_CHALLENGE_REQUEST: u16 = 0xAA02;
pub const MSG_AUTH_CHALLENGE_RESPONSE: u16 = 0xAA03;
pub const MSG_AUTH_FAILED: u16 = 0xAA04;
pub const MSG_AUTH_SUCCEEDED: u16 = 0xAA05;
pub const MSG_CARPLAY_AVAILABILITY: u16 = 0x4300;
pub const MSG_START_WIRELESS_CARPLAY: u16 = 0x4301;
pub const MSG_WIRELESS_CARPLAY_UPDATE: u16 = 0x4E0D;
pub const MSG_DEVICE_TRANSPORT_ID: u16 = 0x4E0E;
pub const MSG_REQUEST_WIFI_CONFIG: u16 = 0x5702;
pub const MSG_WIFI_CONFIG_INFO: u16 = 0x5703;
const MSG_START_NOW_PLAYING: u16 = 0x5000;
const MSG_START_POWER_UPDATES: u16 = 0xAE00;
const MSG_START_COMMS_UPDATES: u16 = 0x4157;
const MSG_START_CALL_STATE_UPDATES: u16 = 0x4154;

const HEADER_BYTES: usize = 9;
const CHECKSUM_BYTES: usize = 1;
const MARKER_RESEND_MS: u64 = 1000;
const SYNC_RESEND_MS: u64 = 500;
const AIRPLAY_RETRY_DELAYS_MS: [u64; 6] = [3000, 3000, 5000, 8000, 12000, 15000];

/// Compute standard iAP2 two's-complement byte checksum (`sum(bytes) + checksum == 0 mod 256`).
pub fn iap2_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

/// Encode one iAP2 link packet (`0xFF 0x5A` + 7-byte header + header checksum + optional payload + payload checksum).
/// Empty-payload frames (pure ACK) are exactly 9 bytes and carry no payload checksum byte.
pub fn encode_iap2_link_packet(
    control: u8,
    seq: u8,
    ack: u8,
    session_id: u8,
    payload: &[u8],
) -> Bytes {
    let total_len = HEADER_BYTES + if payload.is_empty() { 0 } else { payload.len() + CHECKSUM_BYTES };
    let mut buf = BytesMut::with_capacity(total_len);
    buf.put_u8(0xFF);
    buf.put_u8(0x5A);
    buf.put_u16(total_len as u16);
    buf.put_u8(control);
    buf.put_u8(seq);
    buf.put_u8(ack);
    buf.put_u8(session_id);
    let hdr_cksum = iap2_checksum(&buf[..8]);
    buf.put_u8(hdr_cksum);
    if !payload.is_empty() {
        buf.put_slice(payload);
        buf.put_u8(iap2_checksum(payload));
    }
    buf.freeze()
}

/// Builder for iAP2 Control Session Message TLV parameters (`[len:u16_be][id:u16_be][payload]`).
#[derive(Clone, Debug, Default)]
pub struct Params {
    items: Vec<(u16, Vec<u8>)>,
}

impl Params {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn u8(mut self, id: u16, v: u8) -> Self {
        self.items.push((id, vec![v]));
        self
    }

    pub fn u16(mut self, id: u16, v: u16) -> Self {
        self.items.push((id, v.to_be_bytes().to_vec()));
        self
    }

    pub fn u32(mut self, id: u16, v: u32) -> Self {
        self.items.push((id, v.to_be_bytes().to_vec()));
        self
    }

    pub fn void(mut self, id: u16) -> Self {
        self.items.push((id, Vec::new()));
        self
    }

    pub fn bytes(mut self, id: u16, v: &[u8]) -> Self {
        self.items.push((id, v.to_vec()));
        self
    }

    pub fn str(mut self, id: u16, v: &str) -> Self {
        let mut b = v.as_bytes().to_vec();
        b.push(0);
        self.items.push((id, b));
        self
    }

    pub fn str_list(mut self, id: u16, list: &[&str]) -> Self {
        let mut b = Vec::new();
        for s in list {
            b.extend_from_slice(s.as_bytes());
            b.push(0);
        }
        self.items.push((id, b));
        self
    }

    pub fn u16_list(mut self, id: u16, list: &[u16]) -> Self {
        let mut b = Vec::with_capacity(list.len() * 2);
        for &v in list {
            b.extend_from_slice(&v.to_be_bytes());
        }
        self.items.push((id, b));
        self
    }

    pub fn group(mut self, id: u16, child: Params) -> Self {
        self.items.push((id, child.encode()));
        self
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (id, payload) in &self.items {
            let len = (4 + payload.len()) as u16;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(payload);
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub id: u16,
    pub payload: Vec<u8>,
}

pub fn parse_params(bytes: &[u8]) -> Option<Vec<Param>> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 4 <= bytes.len() {
        let len = u16::from_be_bytes([bytes[off], bytes[off + 1]]) as usize;
        if len < 4 || off + len > bytes.len() {
            return None;
        }
        let id = u16::from_be_bytes([bytes[off + 2], bytes[off + 3]]);
        out.push(Param {
            id,
            payload: bytes[off + 4..off + len].to_vec(),
        });
        off += len;
    }
    (off == bytes.len()).then_some(out)
}

pub fn find_param<'a>(params: &'a [Param], id: u16) -> Option<&'a [u8]> {
    params.iter().find(|p| p.id == id).map(|p| p.payload.as_slice())
}

/// Build an iAP2 Control Session message (`0x40 0x40` + total_len + msg_id + TLV parameters).
pub fn encode_iap2_control_message(msg_id: u16, params: &[(u16, &[u8])]) -> Bytes {
    let params_bytes: usize = params.iter().map(|(_, v)| 4 + v.len()).sum();
    let total = 6 + params_bytes;
    let mut out = BytesMut::with_capacity(total);
    out.put_u16(0x4040);
    out.put_u16(total as u16);
    out.put_u16(msg_id);
    for &(param_id, val) in params {
        out.put_u16((4 + val.len()) as u16);
        out.put_u16(param_id);
        out.put_slice(val);
    }
    out.freeze()
}

pub fn csm_frame(msg_id: u16, body: &[u8]) -> Vec<u8> {
    let total = (6 + body.len()) as u16;
    let mut out = Vec::with_capacity(6 + body.len());
    out.extend_from_slice(&[0x40, 0x40]);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&msg_id.to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// Reassembles fragmented iAP2 Control Session Messages (`0x40 0x40`).
#[derive(Default)]
pub struct CsmFramer {
    buf: Vec<u8>,
}

impl CsmFramer {
    const MAX_BUF_BYTES: usize = 128 * 1024;

    pub fn feed(&mut self, data: &[u8]) {
        if self.buf.len().saturating_add(data.len()) > Self::MAX_BUF_BYTES {
            self.buf.clear();
            if data.len() > Self::MAX_BUF_BYTES {
                return;
            }
        }
        self.buf.extend_from_slice(data);
    }

    pub fn next_message(&mut self) -> Option<(u16, Vec<u8>)> {
        loop {
            let Some(pos) = self.buf.windows(2).position(|w| w == [0x40, 0x40]) else {
                // Discard misaligned junk while keeping a possible trailing `0x40` sync byte.
                if self.buf.last() == Some(&0x40) {
                    let drop_n = self.buf.len() - 1;
                    if drop_n > 0 {
                        self.buf.drain(..drop_n);
                    }
                } else {
                    self.buf.clear();
                }
                return None;
            };
            if pos > 0 {
                self.buf.drain(..pos);
            }
            if self.buf.len() < 6 {
                return None;
            }
            let len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
            if len < 6 {
                self.buf.drain(..1);
                continue;
            }
            if self.buf.len() < len {
                return None;
            }
            let msg_id = u16::from_be_bytes([self.buf[4], self.buf[5]]);
            let body = self.buf[6..len].to_vec();
            self.buf.drain(..len);
            return Some((msg_id, body));
        }
    }
}

/// Build `0x5703` Accessory Wi-Fi Configuration Information message.
pub fn build_wifi_handover_message(ssid: &str, passphrase: &str, security: u8, channel: u8) -> Bytes {
    let body = Params::new()
        .str(1, ssid)
        .str(2, passphrase)
        .u8(3, security)
        .u8(4, channel)
        .encode();
    Bytes::from(csm_frame(MSG_WIFI_CONFIG_INFO, &body))
}

/// Build `0x4301` Start Wireless CarPlay Session pointing iPhone to the CarPlay AirPlay endpoint.
pub fn build_start_wireless_carplay_message(
    ssid: &str,
    passphrase: &str,
    security: u8,
    channel: u8,
    ap_ips: &[Ipv4Addr],
    airplay_port: u16,
    device_id: &str,
    public_key_hex: &str,
    source_version: &str,
) -> Bytes {
    let mut w = Params::new()
        .str(0, ssid)
        .str(1, passphrase)
        .u8(2, channel);
    for ip in ap_ips {
        w = w.str(3, &ip.to_string());
    }
    w = w.u8(4, security);

    let mut body = Params::new()
        .group(1, w)
        .u32(2, u32::from(airplay_port));
    if !device_id.is_empty() {
        body = body.str(3, device_id);
    }
    body = body
        .str(4, public_key_hex)
        .str(5, source_version);
    Bytes::from(csm_frame(MSG_START_WIRELESS_CARPLAY, &body.encode()))
}

// ---------------------------------------------------------------------------
// Stateful iAP2 Link Engine (Detect -> SYNC -> Normal + Retransmit/ACK)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Idle,
    Detecting,
    Negotiating,
    Normal,
    Dead,
}

struct OutPacket {
    seq: u8,
    session: u8,
    payload: Vec<u8>,
    deadline_ms: u64,
    retransmissions: u8,
}

pub struct LinkEngine {
    state: LinkState,
    dead_reason: String,
    sent_seq: u8,
    last_sent_acked: u8,
    last_rx_in_order: u8,
    have_rx: bool,
    pending_acks: u8,

    peer_sync_ok: bool,
    peer_max_outgoing: u8,
    peer_max_length: u16,
    peer_retrans_ms: u16,
    peer_max_retrans: u8,
    peer_max_acks: u8,

    marker_deadline_ms: u64,
    sync_deadline_ms: u64,

    rx_buf: Vec<u8>,
    out_buf: Vec<u8>,
    unacked: VecDeque<OutPacket>,
    queued: VecDeque<Vec<u8>>,
    out_of_order: Vec<(u8, Vec<u8>)>,
    control_rx: VecDeque<Vec<u8>>,
}

impl Default for LinkEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl LinkEngine {
    pub fn new() -> Self {
        Self {
            state: LinkState::Idle,
            dead_reason: String::new(),
            sent_seq: 0,
            last_sent_acked: 0,
            last_rx_in_order: 0,
            have_rx: false,
            pending_acks: 0,
            peer_sync_ok: false,
            peer_max_outgoing: 4,
            peer_max_length: 1024,
            peer_retrans_ms: 4000,
            peer_max_retrans: 30,
            peer_max_acks: 1,
            marker_deadline_ms: 0,
            sync_deadline_ms: 0,
            rx_buf: Vec::new(),
            out_buf: Vec::new(),
            unacked: VecDeque::new(),
            queued: VecDeque::new(),
            out_of_order: Vec::new(),
            control_rx: VecDeque::new(),
        }
    }

    pub fn state(&self) -> LinkState {
        self.state
    }

    pub fn is_ready(&self) -> bool {
        self.state == LinkState::Normal
    }

    pub fn is_dead(&self) -> bool {
        self.state == LinkState::Dead
    }

    pub fn dead_reason(&self) -> &str {
        &self.dead_reason
    }

    pub fn peer_max_payload(&self) -> usize {
        if !self.peer_sync_ok || self.peer_max_length <= (HEADER_BYTES + CHECKSUM_BYTES) as u16 {
            512
        } else {
            usize::from(self.peer_max_length) - HEADER_BYTES - CHECKSUM_BYTES
        }
    }

    pub fn start(&mut self, now_ms: u64) {
        if self.state != LinkState::Idle {
            return;
        }
        self.state = LinkState::Detecting;
        self.out_buf.extend_from_slice(&IAP2_DETECT_MARKER);
        self.marker_deadline_ms = now_ms + MARKER_RESEND_MS;
    }

    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out_buf)
    }

    pub fn next_control(&mut self) -> Option<Vec<u8>> {
        self.control_rx.pop_front()
    }

    pub fn send_control(&mut self, payload: Vec<u8>, now_ms: u64) -> bool {
        if self.state == LinkState::Dead {
            return false;
        }
        if self.state == LinkState::Normal && seq_dist(self.sent_seq, self.last_sent_acked) < usize::from(self.peer_max_outgoing) {
            self.emit_data_packet(payload, now_ms);
            return true;
        }
        if self.queued.len() >= 64 {
            self.die("iAP2 send queue overflow");
            return false;
        }
        self.queued.push_back(payload);
        true
    }

    pub fn feed(&mut self, data: &[u8], now_ms: u64) {
        if self.state == LinkState::Dead || data.is_empty() {
            return;
        }
        self.rx_buf.extend_from_slice(data);
        while self.parse_one(now_ms) && self.state != LinkState::Dead {}
    }

    pub fn tick(&mut self, now_ms: u64) {
        if self.state == LinkState::Dead {
            return;
        }
        if self.state == LinkState::Detecting && self.marker_deadline_ms > 0 && now_ms >= self.marker_deadline_ms {
            self.out_buf.extend_from_slice(&IAP2_DETECT_MARKER);
            self.marker_deadline_ms = now_ms + MARKER_RESEND_MS;
        }
        if self.state == LinkState::Negotiating && self.sync_deadline_ms > 0 && now_ms >= self.sync_deadline_ms {
            self.send_sync();
            self.sync_deadline_ms = now_ms + SYNC_RESEND_MS;
        }
        if self.state == LinkState::Normal {
            let retrans_ms = u64::from(if self.peer_retrans_ms > 0 { self.peer_retrans_ms } else { 4000 });
            let max_retrans = self.peer_max_retrans.max(1);
            let mut failed_seq = None;
            let mut resend = Vec::new();
            for pkt in &mut self.unacked {
                if now_ms >= pkt.deadline_ms {
                    pkt.retransmissions = pkt.retransmissions.saturating_add(1);
                    if pkt.retransmissions > max_retrans {
                        failed_seq = Some(pkt.seq);
                        break;
                    }
                    resend.push((pkt.seq, pkt.session, pkt.payload.clone()));
                    pkt.deadline_ms = now_ms + retrans_ms;
                }
            }
            if let Some(seq) = failed_seq {
                self.die(&format!("iAP2 packet seq {seq} not acknowledged"));
                return;
            }
            for (seq, session, payload) in resend {
                self.write_frame(IAP2_CTRL_ACK, seq, session, &payload);
            }
        }
    }

    fn die(&mut self, why: &str) {
        self.state = LinkState::Dead;
        self.dead_reason = why.to_owned();
        self.out_buf.clear();
        self.unacked.clear();
        self.queued.clear();
    }

    fn enter_negotiating(&mut self, now_ms: u64) {
        self.state = LinkState::Negotiating;
        self.marker_deadline_ms = 0;
        self.send_sync();
        self.sync_deadline_ms = now_ms + SYNC_RESEND_MS;
    }

    fn send_sync(&mut self) {
        let payload = [
            1u8,    // link version
            4,      // max outgoing
            0xFF, 0xFF, // max packet length
            0x0F, 0xA0, // retransmission timeout 4000 ms
            0x00, 0x64, // cumulative ACK timeout 100 ms
            30,     // max retransmissions
            1,      // max cumulative ACKs
            SESSION_CTRL, 0, 1,
            SESSION_EA, 2, 1,
            SESSION_FILE, 1, 2,
        ];
        self.write_frame(IAP2_CTRL_SYNC, self.sent_seq, 0, &payload);
    }

    fn send_ack_only(&mut self) {
        self.write_frame(IAP2_CTRL_ACK, self.sent_seq, 0, &[]);
    }

    fn write_frame(&mut self, control: u8, seq: u8, session: u8, payload: &[u8]) {
        let pkt = encode_iap2_link_packet(control, seq, self.last_rx_in_order, session, payload);
        self.out_buf.extend_from_slice(&pkt);
        self.pending_acks = 0;
    }

    fn emit_data_packet(&mut self, payload: Vec<u8>, now_ms: u64) {
        self.sent_seq = self.sent_seq.wrapping_add(1);
        let seq = self.sent_seq;
        let retrans_ms = u64::from(if self.peer_retrans_ms > 0 { self.peer_retrans_ms } else { 4000 });
        self.write_frame(IAP2_CTRL_ACK, seq, SESSION_CTRL, &payload);
        if self.peer_max_retrans > 0 {
            self.unacked.push_back(OutPacket {
                seq,
                session: SESSION_CTRL,
                payload,
                deadline_ms: now_ms + retrans_ms,
                retransmissions: 0,
            });
        } else {
            self.last_sent_acked = seq;
        }
    }

    fn flush_queued(&mut self, now_ms: u64) {
        while !self.queued.is_empty()
            && seq_dist(self.sent_seq, self.last_sent_acked) < usize::from(self.peer_max_outgoing)
        {
            if let Some(payload) = self.queued.pop_front() {
                self.emit_data_packet(payload, now_ms);
            }
        }
    }

    fn parse_one(&mut self, now_ms: u64) -> bool {
        if self.state == LinkState::Detecting {
            if self.rx_buf.len() < IAP2_DETECT_MARKER.len() {
                return false;
            }
            if self.rx_buf.starts_with(&IAP2_DETECT_MARKER) {
                self.rx_buf.drain(..IAP2_DETECT_MARKER.len());
                self.enter_negotiating(now_ms);
                return true;
            }
            self.rx_buf.drain(..1);
            return !self.rx_buf.is_empty();
        }

        if let Some(pos) = self.rx_buf.windows(2).position(|w| w == [0xFF, 0x5A]) {
            if pos > 0 {
                self.rx_buf.drain(..pos);
            }
        } else {
            if self.rx_buf.len() > 1 {
                let keep = *self.rx_buf.last().unwrap();
                self.rx_buf.clear();
                if keep == 0xFF {
                    self.rx_buf.push(0xFF);
                }
            }
            return false;
        }

        if self.rx_buf.len() < HEADER_BYTES {
            return false;
        }
        let len = u16::from_be_bytes([self.rx_buf[2], self.rx_buf[3]]) as usize;
        if len < HEADER_BYTES {
            self.rx_buf.drain(..1);
            return true;
        }
        if self.rx_buf.len() < len {
            return false;
        }
        let hsum = self.rx_buf[..HEADER_BYTES].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        if hsum != 0 {
            self.rx_buf.drain(..1);
            return true;
        }
        if len > HEADER_BYTES {
            let psum = self.rx_buf[HEADER_BYTES..len].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            if psum != 0 {
                self.rx_buf.drain(..len);
                return true;
            }
        }

        let control = self.rx_buf[4];
        let seq = self.rx_buf[5];
        let ack = self.rx_buf[6];
        let _session = self.rx_buf[7];
        let payload = if len > HEADER_BYTES + CHECKSUM_BYTES {
            Some(self.rx_buf[HEADER_BYTES..len - CHECKSUM_BYTES].to_vec())
        } else {
            None
        };
        self.rx_buf.drain(..len);

        if (control & IAP2_CTRL_RST) != 0 {
            self.die("peer sent iAP2 RST");
            return false;
        }
        if (control & IAP2_CTRL_SYNC) != 0
            && let Some(ref p) = payload
            && self.state == LinkState::Negotiating
            && p.len() >= 10
            && p[0] == 1
        {
            self.peer_max_outgoing = p[1];
            self.peer_max_length = u16::from_be_bytes([p[2], p[3]]);
            self.peer_retrans_ms = u16::from_be_bytes([p[4], p[5]]);
            self.peer_max_retrans = p[8];
            self.peer_max_acks = p[9];
            self.peer_sync_ok = true;
            self.last_rx_in_order = seq;
            self.have_rx = true;
            self.send_ack_only();
        }
        if (control & IAP2_CTRL_ACK) != 0 {
            if self.state == LinkState::Negotiating {
                if !self.peer_sync_ok
                    || self.peer_max_length <= (HEADER_BYTES + CHECKSUM_BYTES) as u16
                    || self.peer_max_outgoing == 0
                {
                    self.die("peer iAP2 SYNC parameters unusable");
                    return false;
                }
                self.state = LinkState::Normal;
                self.sync_deadline_ms = 0;
            }
            if self.state == LinkState::Normal {
                self.last_sent_acked = ack;
                let window = usize::from(self.peer_max_acks) + 10;
                self.unacked.retain(|pkt| {
                    let d = seq_dist(pkt.seq, self.last_sent_acked);
                    d > 0 && d <= window
                });
                self.flush_queued(now_ms);
            }
        }
        if control == IAP2_CTRL_ACK
            && let Some(data) = payload
            && self.state == LinkState::Normal
        {
            let d = if self.have_rx { seq_dist(seq, self.last_rx_in_order) } else { 0 };
            if !self.have_rx {
                self.last_rx_in_order = seq;
                self.have_rx = true;
                self.control_rx.push_back(data);
                self.pending_acks = self.pending_acks.saturating_add(1);
            } else if d == 0 {
                self.send_ack_only();
                return true;
            } else if d == 1 {
                self.last_rx_in_order = seq;
                self.control_rx.push_back(data);
                self.pending_acks = self.pending_acks.saturating_add(1);
                loop {
                    let next_seq = self.last_rx_in_order.wrapping_add(1);
                    if let Some(idx) = self.out_of_order.iter().position(|(s, _)| *s == next_seq) {
                        let (_, cached) = self.out_of_order.remove(idx);
                        self.last_rx_in_order = next_seq;
                        self.control_rx.push_back(cached);
                        self.pending_acks = self.pending_acks.saturating_add(1);
                    } else {
                        break;
                    }
                }
            } else {
                if !self.out_of_order.iter().any(|(s, _)| *s == seq) && self.out_of_order.len() < 64 {
                    self.out_of_order.push((seq, data));
                }
                self.send_ack_only();
                return true;
            }
            let threshold = self.peer_max_acks.max(1);
            if self.pending_acks >= threshold {
                self.send_ack_only();
            }
        }
        true
    }
}

fn seq_dist(a: u8, b: u8) -> usize {
    usize::from(a.wrapping_sub(b))
}

// ---------------------------------------------------------------------------
// Async Wireless CarPlay Trigger over Bluetooth RFCOMM
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct WirelessTriggerConfig {
    pub name: String,
    pub model: String,
    pub manufacturer: String,
    pub serial: String,
    pub firmware: String,
    pub hardware: String,
    pub language: String,
    pub bt_mac: String,
    pub ssid: String,
    pub passphrase: String,
    pub security_type: u8,
    pub channel: u8,
    pub ip_addresses: Vec<Ipv4Addr>,
    pub airplay_port: u16,
    pub device_id: String,
    pub public_key_hex: String,
    pub source_version: String,
    pub mfi: Arc<dyn MfiAuthenticator>,
    pub handshake_timeout: Duration,
}

impl WirelessTriggerConfig {
    pub fn for_evui_tesla(
        bt_mac: String,
        ssid: String,
        passphrase: String,
        channel: u8,
        ip: Ipv4Addr,
        airplay_port: u16,
        device_id: String,
        public_key_hex: String,
        mfi: Arc<dyn MfiAuthenticator>,
    ) -> Self {
        Self {
            name: "EVUI Tesla".to_owned(),
            model: "EVUITesla1,1".to_owned(),
            manufacturer: "EVUI".to_owned(),
            serial: device_id.clone(),
            firmware: "1.0.0".to_owned(),
            hardware: "1.0.0".to_owned(),
            language: "zh".to_owned(),
            bt_mac,
            ssid,
            passphrase,
            security_type: 2, // WPA2-Personal
            channel,
            ip_addresses: vec![ip],
            airplay_port,
            device_id,
            public_key_hex,
            source_version: SOURCE_VERSION.to_owned(),
            mfi,
            handshake_timeout: Duration::from_secs(45),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerStage {
    Starting,
    Identified,
    Authenticated,
    WifiConfigSent,
    StartSessionSent,
    WaitingPhone,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IdListMode {
    Full,
    Minimal,
    Omit,
}

fn parse_mac_bytes(mac: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = mac.split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut out = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        out[i] = u8::from_str_radix(p, 16).ok()?;
    }
    Some(out)
}

fn send_csm_on_link(link: &mut LinkEngine, msg_id: u16, body: &[u8], now_ms: u64) {
    let frame = csm_frame(msg_id, body);
    let max_chunk = link.peer_max_payload().max(64);
    for chunk in frame.chunks(max_chunk) {
        link.send_control(chunk.to_vec(), now_ms);
    }
}

fn send_identification(link: &mut LinkEngine, cfg: &WirelessTriggerConfig, mode: IdListMode, now_ms: u64) {
    let g10 = Params::new().u8(0, 1).str(1, "com.apple.carplay").u8(2, 0);
    let g24 = Params::new()
        .u16(0, 1)
        .str(1, &cfg.ssid)
        .void(2)
        .u16(3, 1)
        .void(4)
        .void(5);

    let mut body = Params::new()
        .str(0, &cfg.name)
        .str(1, &cfg.model)
        .str(2, &cfg.manufacturer)
        .str(3, &cfg.serial)
        .str(4, &cfg.firmware)
        .str(5, &cfg.hardware);

    if mode != IdListMode::Omit {
        let mut sent: Vec<u16> = match mode {
            IdListMode::Full => vec![
                0x4154, 0x4156, 0x4157, 0x4159, 0x4301, 0x5000, 0x5002, 0x5703, 0xAA01, 0xAA03, 0xAE00, 0xAE02,
            ],
            IdListMode::Minimal => vec![0x4301, 0x5703, 0xAA01, 0xAA03],
            IdListMode::Omit => unreachable!(),
        };
        let mut recv: Vec<u16> = match mode {
            IdListMode::Full => vec![
                0x4155, 0x4158, 0x4300, 0x4E0D, 0x4E0E, 0x5001, 0x5702, 0xAA00, 0xAA02, 0xAA04, 0xAA05, 0xAE01,
                0xEA00, 0xEA01,
            ],
            IdListMode::Minimal => vec![0x4300, 0xAA00, 0xAA02, 0xAA04, 0xAA05],
            IdListMode::Omit => unreachable!(),
        };
        sent.sort_unstable();
        sent.dedup();
        recv.sort_unstable();
        recv.dedup();
        body = body.u16_list(6, &sent).u16_list(7, &recv);
    }

    body = body
        .u8(8, 0)
        .u16(9, 20)
        .group(10, g10)
        .str(12, &cfg.language)
        .str_list(13, &[&cfg.language]);

    if let Some(mac) = parse_mac_bytes(&cfg.bt_mac) {
        let g17 = Params::new()
            .u16(0, 0)
            .str(1, "blue")
            .void(2)
            .bytes(3, &mac)
            .str(4, "blue")
            .void(5);
        body = body.group(17, g17);
    }
    body = body.group(24, g24);

    let encoded = body.encode();
    tracing::info!(bytes = encoded.len(), "iAP2 tx=0x1d01 IdentificationInformation");
    send_csm_on_link(link, MSG_IDENTIFICATION_INFO, &encoded, now_ms);
}

fn send_subscriptions(link: &mut LinkEngine, now_ms: u64) {
    let np = Params::new()
        .group(0, Params::new().void(1).void(4).void(6).void(12).void(26))
        .group(1, Params::new().void(0).void(1).void(7))
        .encode();
    send_csm_on_link(link, MSG_START_NOW_PLAYING, &np, now_ms);

    let power = Params::new().void(4).void(5).void(6).encode();
    send_csm_on_link(link, MSG_START_POWER_UPDATES, &power, now_ms);

    let comms = Params::new().void(0).void(4).void(5).encode();
    send_csm_on_link(link, MSG_START_COMMS_UPDATES, &comms, now_ms);

    let calls = Params::new().void(0).void(1).void(2).void(3).void(4).void(11).encode();
    send_csm_on_link(link, MSG_START_CALL_STATE_UPDATES, &calls, now_ms);
}

fn send_wifi_config(link: &mut LinkEngine, cfg: &WirelessTriggerConfig, now_ms: u64) {
    let body = Params::new()
        .str(1, &cfg.ssid)
        .str(2, &cfg.passphrase)
        .u8(3, cfg.security_type)
        .u8(4, cfg.channel)
        .encode();
    tracing::info!(channel = cfg.channel, security = cfg.security_type, "iAP2 tx=0x5703 AccessoryWifiConfig");
    send_csm_on_link(link, MSG_WIFI_CONFIG_INFO, &body, now_ms);
}

fn send_start_session(link: &mut LinkEngine, cfg: &WirelessTriggerConfig, now_ms: u64) {
    let mut w = Params::new()
        .str(0, &cfg.ssid)
        .str(1, &cfg.passphrase)
        .u8(2, cfg.channel);
    for ip in &cfg.ip_addresses {
        w = w.str(3, &ip.to_string());
    }
    w = w.u8(4, cfg.security_type);

    let mut body = Params::new()
        .group(1, w)
        .u32(2, u32::from(cfg.airplay_port));
    if !cfg.device_id.is_empty() {
        body = body.str(3, &cfg.device_id);
    }
    body = body
        .str(4, &cfg.public_key_hex)
        .str(5, &cfg.source_version);
    tracing::info!(
        port = cfg.airplay_port,
        channel = cfg.channel,
        ips = ?cfg.ip_addresses,
        "iAP2 tx=0x4301 CarPlayStartSession"
    );
    send_csm_on_link(link, MSG_START_WIRELESS_CARPLAY, &body.encode(), now_ms);
}

/// Drive one Bluetooth RFCOMM iAP2 session end-to-end, keeping the link alive as the wireless CarPlay heartbeat.
pub async fn run_wireless_carplay_trigger<S>(
    mut stream: S,
    cfg: WirelessTriggerConfig,
    airplay_connected: Arc<AtomicBool>,
    mut stop: watch::Receiver<bool>,
    mut on_stage: impl FnMut(TriggerStage),
) -> Result<bool, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let origin = Instant::now();
    let now_ms = || origin.elapsed().as_millis() as u64;

    let mut link = LinkEngine::new();
    let mut framer = CsmFramer::default();
    let mut id_mode = IdListMode::Full;
    let mut id_retries = 0u8;
    let mut authenticated = false;
    let mut transport_seen = false;
    let mut wifi_sends = 0u8;
    let mut post_transport_sends = 0u8;
    let mut start_sent = false;
    let mut start_sent_at_ms = 0u64;
    let mut airplay_retries = 0u8;
    let mut waiting_notified = false;
    let mut phone_seen = false;

    on_stage(TriggerStage::Starting);
    link.start(now_ms());

    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut rx_buf = [0u8; 4096];

    loop {
        let out = link.take_output();
        if !out.is_empty() {
            stream.write_all(&out).await.map_err(|e| format!("RFCOMM write failed: {e}"))?;
            stream.flush().await.map_err(|e| format!("RFCOMM flush failed: {e}"))?;
        }
        if link.is_dead() {
            return Err(format!("iAP2 link dead: {}", link.dead_reason()));
        }
        if *stop.borrow() {
            return Ok(start_sent);
        }

        let t = now_ms();
        if !start_sent && t >= cfg.handshake_timeout.as_millis() as u64 {
            return Err("iAP2 handshake timed out before 0x4301".to_owned());
        }
        if start_sent && !phone_seen {
            if airplay_connected.load(Ordering::Acquire) {
                phone_seen = true;
                tracing::info!(elapsed_ms = t.saturating_sub(start_sent_at_ms), "iPhone connected to AirPlay after 0x4301");
            } else if let Some(&delay_ms) = AIRPLAY_RETRY_DELAYS_MS.get(usize::from(airplay_retries)) {
                if t.saturating_sub(start_sent_at_ms) >= delay_ms {
                    airplay_retries += 1;
                    tracing::info!(attempt = airplay_retries, "iPhone did not dial AirPlay yet; resending 0x5703 + 0x4301");
                    send_wifi_config(&mut link, &cfg, t);
                    send_start_session(&mut link, &cfg, t);
                    on_stage(TriggerStage::StartSessionSent);
                    start_sent_at_ms = t;
                    continue;
                }
            } else if !waiting_notified && t.saturating_sub(start_sent_at_ms) >= 6000 {
                waiting_notified = true;
                tracing::warn!("iPhone did not dial AirPlay after all iAP2 retries; waiting for user confirmation or 0x4E0D");
                on_stage(TriggerStage::WaitingPhone);
            }
        }

        tokio::select! {
            _ = stop.changed() => {
                if *stop.borrow() {
                    return Ok(start_sent);
                }
            }
            _ = tick.tick() => {
                link.tick(now_ms());
            }
            read_res = stream.read(&mut rx_buf) => {
                let n = read_res.map_err(|e| format!("RFCOMM read failed: {e}"))?;
                if n == 0 {
                    return Ok(start_sent);
                }
                let t = now_ms();
                link.feed(&rx_buf[..n], t);
                while let Some(ctrl) = link.next_control() {
                    framer.feed(&ctrl);
                    while let Some((msg_id, body)) = framer.next_message() {
                        let params = parse_params(&body).unwrap_or_default();
                        match msg_id {
                            MSG_START_IDENTIFICATION => {
                                tracing::info!("iAP2 rx=0x1d00 StartIdentification");
                                send_identification(&mut link, &cfg, id_mode, t);
                            }
                            MSG_IDENTIFICATION_ACCEPTED => {
                                tracing::info!("iAP2 rx=0x1d02 IdentificationAccepted");
                                on_stage(TriggerStage::Identified);
                            }
                            MSG_IDENTIFICATION_REJECTED => {
                                let rejected_list = params.iter().any(|p| p.id == 6 || p.id == 7);
                                tracing::warn!(rejected = ?params.iter().map(|p| p.id).collect::<Vec<_>>(), "iAP2 rx=0x1d03 IdentificationRejected");
                                if rejected_list && id_retries < 2 {
                                    id_retries += 1;
                                    id_mode = if id_retries == 1 { IdListMode::Minimal } else { IdListMode::Omit };
                                    send_identification(&mut link, &cfg, id_mode, t);
                                } else {
                                    return Err("iPhone rejected iAP2 IdentificationInformation".to_owned());
                                }
                            }
                            MSG_AUTH_CERT_REQUEST => {
                                tracing::info!("iAP2 rx=0xaa00 RequestAuthCert");
                                let cert = cfg.mfi.certificate_der().map_err(|e| format!("MFi cert read: {e}"))?;
                                let p = Params::new().bytes(0, &cert).encode();
                                send_csm_on_link(&mut link, MSG_AUTH_CERT_RESPONSE, &p, t);
                            }
                            MSG_AUTH_CHALLENGE_REQUEST => {
                                let Some(challenge) = find_param(&params, 0) else {
                                    return Err("iAP2 0xAA02 missing challenge param 0".to_owned());
                                };
                                tracing::info!(len = challenge.len(), "iAP2 rx=0xaa02 RequestChallenge");
                                let sig = cfg.mfi.sign_digest(challenge).map_err(|e| format!("MFi sign: {e}"))?;
                                let p = Params::new().bytes(0, &sig).encode();
                                send_csm_on_link(&mut link, MSG_AUTH_CHALLENGE_RESPONSE, &p, t);
                            }
                            MSG_AUTH_SUCCEEDED => {
                                tracing::info!("iAP2 rx=0xaa05 MFi accepted by iPhone");
                                if !authenticated {
                                    authenticated = true;
                                    on_stage(TriggerStage::Authenticated);
                                    send_subscriptions(&mut link, t);
                                }
                            }
                            MSG_AUTH_FAILED => {
                                return Err("iPhone sent 0xAA04 AuthenticationFailed".to_owned());
                            }
                            MSG_REQUEST_WIFI_CONFIG => {
                                let (used, limit) = if transport_seen { (post_transport_sends, 6) } else { (wifi_sends, 10) };
                                if used < limit {
                                    send_wifi_config(&mut link, &cfg, t);
                                    wifi_sends += 1;
                                    if transport_seen {
                                        post_transport_sends += 1;
                                    } else {
                                        on_stage(TriggerStage::WifiConfigSent);
                                    }
                                    if start_sent && !airplay_connected.load(Ordering::Acquire) {
                                        send_start_session(&mut link, &cfg, t);
                                        start_sent_at_ms = t;
                                        airplay_retries = 0;
                                        on_stage(TriggerStage::StartSessionSent);
                                    }
                                }
                            }
                            MSG_DEVICE_TRANSPORT_ID => {
                                tracing::info!("iAP2 rx=0x4e0e DeviceTransportIdentifier");
                                transport_seen = true;
                                if post_transport_sends < 6 {
                                    send_wifi_config(&mut link, &cfg, t);
                                    post_transport_sends += 1;
                                    wifi_sends += 1;
                                }
                            }
                            MSG_CARPLAY_AVAILABILITY => {
                                tracing::info!("iAP2 rx=0x4300 CarPlayAvailability");
                                send_start_session(&mut link, &cfg, t);
                                start_sent = true;
                                start_sent_at_ms = t;
                                airplay_retries = 0;
                                on_stage(TriggerStage::StartSessionSent);
                            }
                            MSG_WIRELESS_CARPLAY_UPDATE => {
                                let avail = find_param(&params, 0).and_then(|v| v.first().copied());
                                tracing::info!(available = ?avail, "iAP2 rx=0x4e0d WirelessCarPlayUpdate");
                                if avail != Some(0) && !airplay_connected.load(Ordering::Acquire) {
                                    send_wifi_config(&mut link, &cfg, t);
                                    send_start_session(&mut link, &cfg, t);
                                    start_sent = true;
                                    start_sent_at_ms = t;
                                    airplay_retries = 0;
                                    waiting_notified = false;
                                    on_stage(TriggerStage::StartSessionSent);
                                }
                            }
                            other => {
                                tracing::debug!(msg = format!("0x{other:04x}"), bytes = body.len(), "iAP2 rx unhandled");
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
    use crate::mfi::SoftwareP256Mfi;
    use p256::ecdsa::SigningKey;
    use p256::pkcs8::EncodePrivateKey;

    #[test]
    fn iap2_link_packet_checksum_sums_to_zero() {
        let pkt = encode_iap2_link_packet(IAP2_CTRL_SYNC, 1, 0, 0, &[1, 2, 3]);
        assert_eq!(&pkt[0..2], &[0xFF, 0x5A]);
        assert_eq!(pkt[..9].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(pkt[9..].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);

        let ack = encode_iap2_link_packet(IAP2_CTRL_ACK, 1, 2, 0, &[]);
        assert_eq!(ack.len(), 9);
    }

    #[tokio::test]
    async fn full_wireless_iap2_handshake_delivers_wifi_and_carplay_start_session() {
        let sk = SigningKey::from_bytes(&[0x44u8; 32].into()).unwrap();
        let pk8 = sk.to_pkcs8_der().unwrap();
        let mfi = Arc::new(SoftwareP256Mfi::from_bytes(pk8.as_bytes(), b"FAKE-MFI-CERT").unwrap());

        let (acc_io, mut phone_io) = tokio::io::duplex(16 * 1024);
        let cfg = WirelessTriggerConfig::for_evui_tesla(
            "AA:BB:CC:DD:EE:FF".into(),
            "EVUI-TEST".into(),
            "1234567890".into(),
            149,
            Ipv4Addr::new(192, 168, 49, 1),
            7000,
            "58:55:CA:1A:EE:01".into(),
            "ab".repeat(32),
            mfi,
        );
        let connected = Arc::new(AtomicBool::new(false));
        let connected_phone = connected.clone();
        let (stop_tx, stop_rx) = watch::channel(false);

        let acc_task = tokio::spawn(async move {
            run_wireless_carplay_trigger(acc_io, cfg, connected, stop_rx, |_| {}).await
        });

        // Simulate iPhone RFCOMM peer
        let mut marker = [0u8; 6];
        phone_io.read_exact(&mut marker).await.unwrap();
        assert_eq!(marker, IAP2_DETECT_MARKER);
        phone_io.write_all(&IAP2_DETECT_MARKER).await.unwrap();

        let mut phone_link = LinkEngine::new();
        phone_link.start(0);
        let _ = phone_link.take_output();
        phone_link.feed(&IAP2_DETECT_MARKER, 1); // enters Negotiating & queues SYNC

        let mut phone_framer = CsmFramer::default();
        let mut buf = [0u8; 4096];
        let mut step = 0u8;
        let mut got_wifi = false;
        let mut got_start = false;

        while !got_start {
            let out = phone_link.take_output();
            if !out.is_empty() {
                phone_io.write_all(&out).await.unwrap();
            }
            let n = phone_io.read(&mut buf).await.unwrap();
            assert!(n > 0);
            phone_link.feed(&buf[..n], 10);

            if step == 0 && phone_link.is_ready() {
                step = 1;
                send_csm_on_link(&mut phone_link, MSG_AUTH_CERT_REQUEST, &[], 20);
            }
            while let Some(ctrl) = phone_link.next_control() {
                phone_framer.feed(&ctrl);
                while let Some((msg_id, body)) = phone_framer.next_message() {
                    let params = parse_params(&body).unwrap();
                    match msg_id {
                        MSG_AUTH_CERT_RESPONSE => {
                            assert_eq!(find_param(&params, 0), Some(b"FAKE-MFI-CERT".as_slice()));
                            let chal = Params::new().bytes(0, &[0x77u8; 32]).encode();
                            send_csm_on_link(&mut phone_link, MSG_AUTH_CHALLENGE_REQUEST, &chal, 30);
                        }
                        MSG_AUTH_CHALLENGE_RESPONSE => {
                            assert_eq!(find_param(&params, 0).unwrap().len(), 64);
                            send_csm_on_link(&mut phone_link, MSG_AUTH_SUCCEEDED, &[], 40);
                            send_csm_on_link(&mut phone_link, MSG_START_IDENTIFICATION, &[], 41);
                        }
                        MSG_IDENTIFICATION_INFO => {
                            assert_eq!(find_param(&params, 3), Some(b"58:55:CA:1A:EE:01\0".as_slice()));
                            send_csm_on_link(&mut phone_link, MSG_IDENTIFICATION_ACCEPTED, &[], 50);
                            send_csm_on_link(&mut phone_link, MSG_REQUEST_WIFI_CONFIG, &[], 51);
                        }
                        MSG_WIFI_CONFIG_INFO => {
                            assert_eq!(find_param(&params, 1), Some(b"EVUI-TEST\0".as_slice()));
                            assert_eq!(find_param(&params, 2), Some(b"1234567890\0".as_slice()));
                            assert_eq!(find_param(&params, 3), Some(&[2u8][..]));
                            assert_eq!(find_param(&params, 4), Some(&[149u8][..]));
                            got_wifi = true;
                            send_csm_on_link(&mut phone_link, MSG_CARPLAY_AVAILABILITY, &[], 60);
                        }
                        MSG_START_WIRELESS_CARPLAY => {
                            assert_eq!(find_param(&params, 2), Some(&7000u32.to_be_bytes()[..]));
                            assert_eq!(find_param(&params, 3), Some(b"58:55:CA:1A:EE:01\0".as_slice()));
                            got_start = true;
                            connected_phone.store(true, Ordering::Release);
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(got_wifi && got_start);
        let _ = stop_tx.send(true);
        let started = acc_task.await.unwrap().unwrap();
        assert!(started);
    }

    #[tokio::test]
    async fn wireless_carplay_update_retriggers_wifi_and_start_session() {
        let sk = SigningKey::from_bytes(&[0x55u8; 32].into()).unwrap();
        let pk8 = sk.to_pkcs8_der().unwrap();
        let mfi = Arc::new(SoftwareP256Mfi::from_bytes(pk8.as_bytes(), b"FAKE-MFI-CERT").unwrap());

        let (acc_io, mut phone_io) = tokio::io::duplex(16 * 1024);
        let cfg = WirelessTriggerConfig::for_evui_tesla(
            "AA:BB:CC:DD:EE:FF".into(),
            "EVUI-TEST".into(),
            "1234567890".into(),
            149,
            Ipv4Addr::new(192, 168, 49, 1),
            7000,
            "58:55:CA:1A:EE:01".into(),
            "ab".repeat(32),
            mfi,
        );
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = watch::channel(false);
        let acc_task = tokio::spawn(async move {
            run_wireless_carplay_trigger(acc_io, cfg, connected, stop_rx, |_| {}).await
        });

        let mut marker = [0u8; 6];
        phone_io.read_exact(&mut marker).await.unwrap();
        phone_io.write_all(&IAP2_DETECT_MARKER).await.unwrap();

        let mut phone_link = LinkEngine::new();
        phone_link.start(0);
        let _ = phone_link.take_output();
        phone_link.feed(&IAP2_DETECT_MARKER, 1);

        let mut phone_framer = CsmFramer::default();
        let mut buf = [0u8; 4096];
        let mut sent_update = false;
        let mut got_start = false;
        while !got_start {
            let out = phone_link.take_output();
            if !out.is_empty() {
                phone_io.write_all(&out).await.unwrap();
            }
            let n = phone_io.read(&mut buf).await.unwrap();
            assert!(n > 0);
            phone_link.feed(&buf[..n], 10);
            if !sent_update && phone_link.is_ready() {
                sent_update = true;
                let upd = Params::new().u8(0, 1).encode();
                send_csm_on_link(&mut phone_link, MSG_WIRELESS_CARPLAY_UPDATE, &upd, 20);
            }
            while let Some(ctrl) = phone_link.next_control() {
                phone_framer.feed(&ctrl);
                while let Some((msg_id, _)) = phone_framer.next_message() {
                    if msg_id == MSG_START_WIRELESS_CARPLAY {
                        got_start = true;
                    }
                }
            }
        }
        let _ = stop_tx.send(true);
        assert!(acc_task.await.unwrap().unwrap());
    }
}
