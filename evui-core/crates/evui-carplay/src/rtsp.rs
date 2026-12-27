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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use evui_media_bus::{
    AudioChannelRole, AudioCodecKind, AudioFrame, AudioStreamConfig, HeadunitViewportLayout,
    MicCaptureRequest, MicFrame, NormalizedTouch, ProjectionSink, ProtocolKind, SemanticKey,
    SessionLifecycle, VehicleTelemetry,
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
use crate::vehicle_telemetry::{IAP2_PROJECTION_CLIENT_UUID, run_iap2_projection_tunnel};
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
}

impl Default for CarPlayRtspOptions {
    fn default() -> Self {
        Self {
            pairings: PairingStore::in_memory(),
            mfi: None,
            port_range: None,
            require_paired_controller: false,
            telemetry: None,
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

fn plist_bool(v: Option<&PlistValue>) -> bool {
    matches!(v, Some(PlistValue::Bool(true)))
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
    const OPUS: u64 = 0x7000_0000;
    const AAC_48: u64 = 0x0080_0000;
    const AAC_44: u64 = 0x0040_0000;
    if (bits & OPUS) != 0 {
        return (AudioCodecKind::Opus, 48_000, 1);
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

struct ActiveStream {
    stream_type: u64,
    scid: u64,
    sample_rate: u32,
    has_mic: bool,
    last_sample: Arc<AtomicU64>,
    last_ntp: Arc<AtomicU64>,
    task: AbortHandle,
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
    let mut event_task: Option<AbortHandle> = None;
    let mut ntp_task: Option<AbortHandle> = None;
    let mut keepalive_task: Option<AbortHandle> = None;
    let mut active_streams: Vec<ActiveStream> = Vec::new();
    let mut mic_uplink: Option<MicUplinkState> = None;
    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut touch_tracker = CarPlayTouchTracker::new(display_spec.width as u16, display_spec.height as u16);

    let res = 'session: loop {
        tokio::select! {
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
                            let enforce = options.require_paired_controller && !options.pairings.is_empty();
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
                            let parsed = decode_bplist(&req.body).ok();
                            if let Some(PlistValue::Dict(ref entries)) = parsed
                                && let Some(PlistValue::Array(streams)) = dict_find(entries, "streams")
                            {
                                // Phase 2 SETUP: media stream allocations
                                let mut reply_streams = Vec::new();
                                for st in streams {
                                    let PlistValue::Dict(st_entries) = st else { continue };
                                    let Some(st_type) = plist_u64(dict_find(st_entries, "type")) else { continue };
                                    let conn_id = plist_u64(dict_find(st_entries, "streamConnectionID")).unwrap_or(0);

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
                                            task: handle.abort_handle(),
                                        });
                                        reply_streams.push(PlistValue::Dict(vec![
                                            ("type".into(), PlistValue::Uint(st_type)),
                                            ("dataPort".into(), PlistValue::Uint(u64::from(v_addr.port()))),
                                        ]));
                                    } else if matches!(st_type, 100 | 101 | 102) && !display_spec.bluetooth_audio_passthrough {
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
                                            sink.on_mic_control(ProtocolKind::CarPlay, Some(mic_req));
                                            has_mic = true;
                                            tracing::info!(scid = conn_id, rate = mic_req.sample_rate, spf = mic_req.samples_per_frame, opus = mic_req.opus, "CarPlay cabin mic uplink armed");
                                        }

                                        let rx_sock = data_sock.clone();
                                        let handle = tokio::spawn(async move {
                                            let _keep_ctrl = ctrl_sock;
                                            let mut pkt = [0u8; 4096];
                                            let mut jitter = RtpJitterReorderBuffer::default();
                                            while let Ok(n) = rx_sock.recv(&mut pkt).await {
                                                let Some(ref d) = dec else { continue };
                                                let Ok((seq, sample, plain)) = d.decrypt_rtp(&pkt[..n]) else { continue };
                                                for (ord_seq, ord_sample, ord_plain) in jitter.push(seq, sample, plain) {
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
                                            }
                                        });
                                        active_streams.push(ActiveStream {
                                            stream_type: st_type,
                                            scid: conn_id,
                                            sample_rate,
                                            has_mic,
                                            last_sample,
                                            last_ntp,
                                            task: handle.abort_handle(),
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
                                        && let Some(seed) = plist_u64(dict_find(st_entries, "seed"))
                                        && let Ok(t_listener) = bind_tcp_in_range(bind_ip, options.port_range.as_ref()).await
                                        && let Ok(t_addr) = t_listener.local_addr()
                                    {
                                        let handle = tokio::spawn(run_iap2_projection_tunnel(
                                            t_listener,
                                            sec,
                                            seed,
                                            display_spec.name.clone(),
                                            options.mfi.clone(),
                                            telem_rx.clone(),
                                            sink.clone(),
                                            stop_flag.clone(),
                                        ));
                                        active_streams.push(ActiveStream {
                                            stream_type: 130,
                                            scid: conn_id,
                                            sample_rate: 0,
                                            has_mic: false,
                                            last_sample: Arc::new(AtomicU64::new(0)),
                                            last_ntp: Arc::new(AtomicU64::new(0)),
                                            task: handle.abort_handle(),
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
                                // Phase 1 SETUP: encrypted reverse `eventPort`, UDP NTP `timingPort`, optional `keepAlivePort`
                                let ev_port = if let Some(ev_rx) = event_rx_slot.take() {
                                    match bind_tcp_in_range(bind_ip, options.port_range.as_ref()).await {
                                        Ok(ev_listener) => {
                                            let p = ev_listener.local_addr().map_or(0, |a| a.port());
                                            let secret = shared_secret;
                                            let stop = stop_flag.clone();
                                            let handle = tokio::spawn(run_event_channel(ev_listener, secret, ev_rx, stop));
                                            event_task = Some(handle.abort_handle());
                                            p
                                        }
                                        Err(_) => 0,
                                    }
                                } else {
                                    0
                                };

                                let timing_port = if ntp_task.is_none() {
                                    match bind_udp_in_range(bind_ip, options.port_range.as_ref()).await {
                                        Ok(sock) => {
                                            let p = sock.local_addr().map_or(0, |a| a.port());
                                            let handle = tokio::spawn(run_ntp_responder(sock));
                                            ntp_task = Some(handle.abort_handle());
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
                                let keepalive_port = if want_keepalive && keepalive_task.is_none() {
                                    match bind_udp_in_range(bind_ip, options.port_range.as_ref()).await {
                                        Ok(sock) => {
                                            let p = sock.local_addr().map_or(0, |a| a.port());
                                            let handle = tokio::spawn(async move {
                                                let mut buf = [0u8; 512];
                                                while sock.recv(&mut buf).await.is_ok() {}
                                            });
                                            keepalive_task = Some(handle.abort_handle());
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
                                .filter(|s| matches!(s.stream_type, 100 | 101 | 102))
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
                            if let Ok(PlistValue::Dict(ref d)) = decode_bplist(&req.body)
                                && let Some(PlistValue::String(t)) = dict_find(d, "type")
                            {
                                match t.as_str() {
                                    "forceKeyFrame" => {
                                        let _ = event_tx.try_send(build_force_keyframe_command());
                                    }
                                    "requestUI" => {
                                        sink.on_request_home(ProtocolKind::CarPlay);
                                    }
                                    _ => {}
                                }
                            }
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
                                        let scid = plist_u64(dict_find(&d, "streamConnectionID"));
                                        active_streams.retain(|s| {
                                            let hit = s.stream_type == st_type && (scid.is_none() || scid == Some(s.scid));
                                            if hit {
                                                s.task.abort();
                                                if s.has_mic && mic_uplink.as_ref().is_some_and(|m| m.scid == s.scid) {
                                                    mic_uplink = None;
                                                    sink.on_mic_control(ProtocolKind::CarPlay, None);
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

    stop_flag.store(true, Ordering::Relaxed);
    if mic_uplink.take().is_some() {
        sink.on_mic_control(ProtocolKind::CarPlay, None);
    }
    if let Some(h) = event_task {
        h.abort();
    }
    if let Some(h) = ntp_task {
        h.abort();
    }
    if let Some(h) = keepalive_task {
        h.abort();
    }
    for s in active_streams {
        s.task.abort();
    }
    sink.on_lifecycle(ProtocolKind::CarPlay, SessionLifecycle::Stopped);
    res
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
}
