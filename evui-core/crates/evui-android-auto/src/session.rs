//! Full Wireless Android Auto AAP session runner:
//! Version negotiation → mTLS handshake → Service Discovery → Video/Audio/Mic/Input/Sensor multiplexing.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use evui_media_bus::{
    AudioChannelRole, AudioCodecKind, AudioFrame, AudioStreamConfig, EncodedVideoFrame,
    H264AnnexBInjector, HeadunitViewportLayout, MicCaptureRequest, MicFrame, NormalizedTouch,
    ProjectionSink, ProtocolKind, SemanticKey, SessionLifecycle, TouchPhase, VehicleGear,
    VehicleTelemetry, VideoCodecKind, VideoStreamConfig,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};

use crate::frame::{AapMessage, FrameAssembler, write_message};
use crate::proto::{
    AV_INPUT_OPEN_REQUEST, AV_INPUT_OPEN_RESPONSE, AV_MEDIA_ACK, AV_MEDIA_INDICATION,
    AV_MEDIA_WITH_TIMESTAMP, AV_SETUP_REQUEST, AV_SETUP_RESPONSE, AV_START_INDICATION,
    AV_STOP_INDICATION, AV_VIDEO_FOCUS_INDICATION, AV_VIDEO_FOCUS_REQUEST, BT_PAIRING_REQUEST,
    BT_PAIRING_RESPONSE, CH_BLUETOOTH, CH_CONTROL, CH_INPUT, CH_MEDIA_AUDIO, CH_MIC_INPUT,
    CH_SENSOR, CH_SPEECH_AUDIO, CH_SYSTEM_AUDIO, CH_VIDEO, CTRL_AUDIO_FOCUS_REQUEST,
    CTRL_AUDIO_FOCUS_RESPONSE, CTRL_AUTH_COMPLETE, CTRL_CHANNEL_OPEN_REQUEST,
    CTRL_CHANNEL_OPEN_RESPONSE, CTRL_NAV_FOCUS_REQUEST, CTRL_NAV_FOCUS_RESPONSE,
    CTRL_PING_REQUEST, CTRL_PING_RESPONSE, CTRL_SERVICE_DISCOVERY_REQUEST,
    CTRL_SERVICE_DISCOVERY_RESPONSE, CTRL_SHUTDOWN_REQUEST, CTRL_SHUTDOWN_RESPONSE,
    CTRL_SSL_HANDSHAKE, CTRL_VERSION_REQUEST, CTRL_VERSION_RESPONSE, INPUT_BINDING_REQUEST,
    INPUT_BINDING_RESPONSE, INPUT_EVENT_INDICATION, SENSOR_CAR_SPEED, SENSOR_DRIVING_STATUS,
    SENSOR_EVENT_INDICATION, SENSOR_GEAR, SENSOR_LOCATION, SENSOR_NIGHT_DATA,
    SENSOR_START_REQUEST, SENSOR_START_RESPONSE, ServiceDiscoverySpec, VIDEO_FOCUS_FOCUSED,
    VIDEO_FOCUS_UNFOCUSED, decode_av_input_open_request, decode_av_start_indication,
    decode_first_varint, decode_ping_timestamp, decode_service_discovery_request,
    encode_audio_focus_response, encode_av_input_open_response, encode_av_media_ack,
    encode_av_setup_response, encode_bt_pairing_response, encode_button_input_event,
    encode_driving_status_event, encode_gear_event, encode_gps_location_event,
    encode_nav_focus_response, encode_night_mode_event, encode_ping,
    encode_service_discovery_response, encode_shutdown_request, encode_speed_event,
    encode_status_ok, encode_touch_input_event, encode_video_focus_indication, map_touch_coords,
    semantic_key_to_aa_keycode,
};
use crate::tls::AaTls;

const AAP_VERSION_MAJOR: u16 = 1;
const AAP_VERSION_MINOR: u16 = 6;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const PING_INTERVAL: Duration = Duration::from_secs(5);
const TELEMETRY_PUSH_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Error)]
pub enum AndroidAutoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("handshake timed out")]
    HandshakeTimeout,
    #[error("protocol mismatch or rejected version (status={0})")]
    VersionRejected(u16),
    #[error("session ended by phone")]
    ShutdownByPhone,
}

#[derive(Clone, Debug)]
pub struct AndroidAutoSessionConfig {
    pub head_unit_name: String,
    pub serial: String,
    pub right_hand_drive: bool,
    pub initial_dark_mode: bool,
    pub cabin_audio: bool,
    pub bt_mac: Option<String>,
    pub cert_dir: Option<PathBuf>,
    pub telemetry: Option<watch::Receiver<VehicleTelemetry>>,
}

#[derive(Clone, Debug)]
pub enum AndroidAutoCommand {
    Touch(NormalizedTouch),
    Key(SemanticKey),
    SetDarkMode(bool),
    SetLayout(HeadunitViewportLayout),
    MicFrame(MicFrame),
    RequestKeyFrame,
    Disconnect,
}

fn with_msg_id(msg_id: u16, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + body.len());
    out.extend_from_slice(&msg_id.to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn video_dimensions_for_config(cfg_idx: u32) -> (u32, u32, u32) {
    match cfg_idx {
        0 => (1920, 1080, 60),
        1 => (1280, 720, 60),
        2 => (1280, 720, 30),
        _ => (800, 480, 30),
    }
}

pub async fn run_android_auto_session<S>(
    mut stream: S,
    cfg: AndroidAutoSessionConfig,
    sink: Arc<dyn ProjectionSink>,
    mut cmd_rx: mpsc::Receiver<AndroidAutoCommand>,
) -> Result<(), AndroidAutoError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    sink.on_lifecycle(ProtocolKind::AndroidAuto, SessionLifecycle::Connecting);

    let mut assembler = FrameAssembler::default();
    let mut tls = AaTls::load_or_default(cfg.cert_dir.as_deref())?;

    // 1. Version negotiation (plain, Ch 0)
    let mut ver_payload = Vec::with_capacity(6);
    ver_payload.extend_from_slice(&CTRL_VERSION_REQUEST.to_be_bytes());
    ver_payload.extend_from_slice(&AAP_VERSION_MAJOR.to_be_bytes());
    ver_payload.extend_from_slice(&AAP_VERSION_MINOR.to_be_bytes());
    write_message(
        &mut stream,
        &AapMessage {
            channel: CH_CONTROL,
            encrypted: false,
            control: false,
            payload: ver_payload,
        },
        |b| Ok(b.to_vec()),
    )
    .await?;

    let ver_resp = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        assembler.read_message(&mut stream, |b| Ok(b.to_vec())),
    )
    .await
    .map_err(|_| AndroidAutoError::HandshakeTimeout)??;
    if ver_resp.payload.len() >= 8 {
        let msg_id = u16::from_be_bytes([ver_resp.payload[0], ver_resp.payload[1]]);
        let status = u16::from_be_bytes([ver_resp.payload[6], ver_resp.payload[7]]);
        if msg_id == CTRL_VERSION_RESPONSE && status != 0 {
            return Err(AndroidAutoError::VersionRejected(status));
        }
    }

    // 2. Mutual TLS handshake inside `SSL_HANDSHAKE (0x0003)` frames
    let client_hello = tls.start_handshake()?;
    if !client_hello.is_empty() {
        write_message(
            &mut stream,
            &AapMessage {
                channel: CH_CONTROL,
                encrypted: false,
                control: false,
                payload: with_msg_id(CTRL_SSL_HANDSHAKE, &client_hello),
            },
            |b| Ok(b.to_vec()),
        )
        .await?;
    }

    while tls.is_handshaking() {
        let msg = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            assembler.read_message(&mut stream, |b| Ok(b.to_vec())),
        )
        .await
        .map_err(|_| AndroidAutoError::HandshakeTimeout)??;
        if msg.payload.len() < 2 {
            continue;
        }
        let msg_id = u16::from_be_bytes([msg.payload[0], msg.payload[1]]);
        if msg_id != CTRL_SSL_HANDSHAKE {
            tracing::debug!(msg_id, "ignoring non-SSL frame during AA handshake");
            continue;
        }
        let (reply, done) = tls.feed_handshake(&msg.payload[2..])?;
        if !reply.is_empty() {
            write_message(
                &mut stream,
                &AapMessage {
                    channel: CH_CONTROL,
                    encrypted: false,
                    control: false,
                    payload: with_msg_id(CTRL_SSL_HANDSHAKE, &reply),
                },
                |b| Ok(b.to_vec()),
            )
            .await?;
        }
        if done {
            break;
        }
    }

    // 3. Auth Complete (`Status::OK = 0`, plain, Ch 0)
    write_message(
        &mut stream,
        &AapMessage {
            channel: CH_CONTROL,
            encrypted: false,
            control: false,
            payload: with_msg_id(CTRL_AUTH_COMPLETE, &encode_status_ok()),
        },
        |b| Ok(b.to_vec()),
    )
    .await?;

    sink.on_lifecycle(ProtocolKind::AndroidAuto, SessionLifecycle::Streaming);

    let sd_spec = ServiceDiscoverySpec {
        head_unit_name: cfg.head_unit_name.clone(),
        serial: cfg.serial.clone(),
        right_hand_drive: cfg.right_hand_drive,
        touch_width: 1920,
        touch_height: 1080,
        dpi: 160,
        cabin_audio: cfg.cabin_audio,
        bt_mac: cfg.bt_mac.clone(),
    };

    let started_at = Instant::now();
    let mut video_injector = H264AnnexBInjector::new();
    let mut video_dims: (u32, u32, u32) = (1920, 1080, 60);
    let mut video_config_sent = false;
    let mut video_seq = 0u32;
    let mut video_session = 0i32;
    let mut audio_sessions = [0i32; 9];
    let mut audio_seqs = [0u32; 9];
    let mut mic_open = false;
    let mut dark_mode = cfg.initial_dark_mode;
    let mut video_focused = true;
    let mut active_pointers: Vec<(u8, u32, u32)> = Vec::new();
    let mut sensor_enabled = [false; 24];
    let mut telemetry_rx = cfg.telemetry.clone();
    let mut last_telemetry_gear = VehicleGear::Park;
    let mut last_gps_ms = 0u64;

    let mut ping_tick =
        tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut telemetry_tick = tokio::time::interval(TELEMETRY_PUSH_INTERVAL);
    telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            msg_res = assembler.read_message(&mut stream, |b| tls.decrypt(b)) => {
                let msg = msg_res?;
                if msg.payload.len() < 2 {
                    continue;
                }
                let msg_id = u16::from_be_bytes([msg.payload[0], msg.payload[1]]);
                let body = &msg.payload[2..];

                // Channel open arrives on the target channel with `control == true`
                if msg.control && msg_id == CTRL_CHANNEL_OPEN_REQUEST {
                    let reply = AapMessage {
                        channel: msg.channel,
                        encrypted: true,
                        control: true,
                        payload: with_msg_id(CTRL_CHANNEL_OPEN_RESPONSE, &encode_status_ok()),
                    };
                    write_message(&mut stream, &reply, |b| tls.encrypt(b)).await?;
                    continue;
                }

                match msg.channel {
                    CH_CONTROL => match msg_id {
                        CTRL_SERVICE_DISCOVERY_REQUEST => {
                            let (name, brand) = decode_service_discovery_request(body);
                            let peer_name = match (brand, name) {
                                (Some(b), Some(n)) if !n.to_ascii_lowercase().contains(&b.to_ascii_lowercase()) => {
                                    format!("{b} {n}")
                                }
                                (_, Some(n)) => n,
                                (Some(b), None) => b,
                                (None, None) => "Android Auto".to_owned(),
                            };
                            sink.on_peer_name(ProtocolKind::AndroidAuto, peer_name);
                            let resp = encode_service_discovery_response(&sd_spec);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_CONTROL,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(CTRL_SERVICE_DISCOVERY_RESPONSE, &resp),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        CTRL_PING_REQUEST => {
                            let ts = decode_ping_timestamp(body);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_CONTROL,
                                    encrypted: msg.encrypted,
                                    control: false,
                                    payload: with_msg_id(CTRL_PING_RESPONSE, &encode_ping(ts)),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        CTRL_PING_RESPONSE => {}
                        CTRL_AUDIO_FOCUS_REQUEST => {
                            let req_type = decode_first_varint(body, 1).unwrap_or(1);
                            let resp = encode_audio_focus_response(req_type);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_CONTROL,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(CTRL_AUDIO_FOCUS_RESPONSE, &resp),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        CTRL_NAV_FOCUS_REQUEST => {
                            let nav_type = decode_first_varint(body, 1).unwrap_or(2);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_CONTROL,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(CTRL_NAV_FOCUS_RESPONSE, &encode_nav_focus_response(nav_type)),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        CTRL_SHUTDOWN_REQUEST => {
                            let _ = write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_CONTROL,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(CTRL_SHUTDOWN_RESPONSE, &[]),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await;
                            if mic_open {
                                sink.on_mic_control(ProtocolKind::AndroidAuto, None);
                            }
                            return Err(AndroidAutoError::ShutdownByPhone);
                        }
                        CTRL_SHUTDOWN_RESPONSE => return Ok(()),
                        _ => {}
                    },

                    CH_VIDEO => match msg_id {
                        AV_SETUP_REQUEST => {
                            let resp = encode_av_setup_response(8, &[0, 1, 2, 3]);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_VIDEO,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(AV_SETUP_RESPONSE, &resp),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                            // Immediately grant projected video focus so the phone starts encoding H.264 right away.
                            let focus = encode_video_focus_indication(
                                if video_focused { VIDEO_FOCUS_FOCUSED } else { VIDEO_FOCUS_UNFOCUSED },
                                false,
                            );
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_VIDEO,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(AV_VIDEO_FOCUS_INDICATION, &focus),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        AV_VIDEO_FOCUS_REQUEST => {
                            let req_mode = decode_first_varint(body, 2).unwrap_or(u64::from(VIDEO_FOCUS_FOCUSED)) as u32;
                            let mode = if video_focused { req_mode } else { VIDEO_FOCUS_UNFOCUSED };
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_VIDEO,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(
                                        AV_VIDEO_FOCUS_INDICATION,
                                        &encode_video_focus_indication(mode, false),
                                    ),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        AV_START_INDICATION => {
                            let (sess, cfg_idx) = decode_av_start_indication(body);
                            video_session = sess;
                            video_dims = video_dimensions_for_config(cfg_idx);
                            video_config_sent = false;
                        }
                        AV_STOP_INDICATION => {}
                        AV_MEDIA_WITH_TIMESTAMP | AV_MEDIA_INDICATION => {
                            let (ts_us, raw_h264) = if msg_id == AV_MEDIA_WITH_TIMESTAMP && body.len() >= 8 {
                                let ts = u64::from_be_bytes(body[..8].try_into().unwrap());
                                (ts, &body[8..])
                            } else {
                                (started_at.elapsed().as_micros() as u64, body)
                            };
                            if !raw_h264.is_empty()
                                && let Ok(Some((key_frame, annex_b))) =
                                    video_injector.process_access_unit(Bytes::copy_from_slice(raw_h264))
                            {
                                if !video_config_sent {
                                    video_config_sent = true;
                                    sink.on_video_config(VideoStreamConfig {
                                        protocol: ProtocolKind::AndroidAuto,
                                        codec: VideoCodecKind::H264,
                                        rfc6381_codec: video_injector
                                            .codec_string()
                                            .unwrap_or("avc1.64002A")
                                            .to_owned(),
                                        width: video_dims.0,
                                        height: video_dims.1,
                                        fps: video_dims.2,
                                        mirrored: false,
                                    });
                                }
                                video_seq = video_seq.wrapping_add(1);
                                sink.on_video_frame(EncodedVideoFrame {
                                    protocol: ProtocolKind::AndroidAuto,
                                    codec: VideoCodecKind::H264,
                                    sequence: video_seq,
                                    timestamp_us: ts_us,
                                    key_frame,
                                    annex_b,
                                });
                            }
                            let ack = encode_av_media_ack(video_session, 1);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_VIDEO,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(AV_MEDIA_ACK, &ack),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        _ => {}
                    },

                    ch @ (CH_MEDIA_AUDIO | CH_SPEECH_AUDIO | CH_SYSTEM_AUDIO) => {
                        let (role, sample_rate, channels) = match ch {
                            CH_MEDIA_AUDIO => (AudioChannelRole::Media, 48_000u32, 2u8),
                            CH_SPEECH_AUDIO => (AudioChannelRole::NavigationTts, 16_000u32, 1u8),
                            _ => (AudioChannelRole::VoicePrompt, 16_000u32, 1u8),
                        };
                        match msg_id {
                            AV_SETUP_REQUEST => {
                                sink.on_audio_config(AudioStreamConfig {
                                    protocol: ProtocolKind::AndroidAuto,
                                    role,
                                    codec: AudioCodecKind::PcmS16Le,
                                    sample_rate,
                                    channels,
                                });
                                write_message(
                                    &mut stream,
                                    &AapMessage {
                                        channel: ch,
                                        encrypted: true,
                                        control: false,
                                        payload: with_msg_id(AV_SETUP_RESPONSE, &encode_av_setup_response(8, &[0])),
                                    },
                                    |b| tls.encrypt(b),
                                )
                                .await?;
                            }
                            AV_START_INDICATION => {
                                let (sess, _) = decode_av_start_indication(body);
                                audio_sessions[usize::from(ch)] = sess;
                            }
                            AV_MEDIA_WITH_TIMESTAMP | AV_MEDIA_INDICATION => {
                                let (ts_us, pcm) = if msg_id == AV_MEDIA_WITH_TIMESTAMP && body.len() >= 8 {
                                    let ts = u64::from_be_bytes(body[..8].try_into().unwrap());
                                    (ts, &body[8..])
                                } else {
                                    (started_at.elapsed().as_micros() as u64, body)
                                };
                                if !pcm.is_empty() {
                                    let seq = &mut audio_seqs[usize::from(ch)];
                                    *seq = seq.wrapping_add(1);
                                    sink.on_audio_frame(AudioFrame {
                                        protocol: ProtocolKind::AndroidAuto,
                                        role,
                                        codec: AudioCodecKind::PcmS16Le,
                                        sample_rate,
                                        channels,
                                        sequence: *seq,
                                        timestamp_us: ts_us,
                                        payload: Bytes::copy_from_slice(pcm),
                                    });
                                }
                                let ack = encode_av_media_ack(audio_sessions[usize::from(ch)], 1);
                                write_message(
                                    &mut stream,
                                    &AapMessage {
                                        channel: ch,
                                        encrypted: true,
                                        control: false,
                                        payload: with_msg_id(AV_MEDIA_ACK, &ack),
                                    },
                                    |b| tls.encrypt(b),
                                )
                                .await?;
                            }
                            _ => {}
                        }
                    }

                    CH_MIC_INPUT => match msg_id {
                        AV_SETUP_REQUEST => {
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_MIC_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(AV_SETUP_RESPONSE, &encode_av_setup_response(8, &[0])),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        AV_INPUT_OPEN_REQUEST => {
                            let want_open = decode_av_input_open_request(body);
                            mic_open = want_open;
                            sink.on_mic_control(
                                ProtocolKind::AndroidAuto,
                                want_open.then_some(MicCaptureRequest {
                                    sample_rate: 16_000,
                                    samples_per_frame: 320,
                                    opus: false,
                                }),
                            );
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_MIC_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(AV_INPUT_OPEN_RESPONSE, &encode_av_input_open_response(0, 0)),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        _ => {}
                    },

                    CH_INPUT => {
                        if msg_id == INPUT_BINDING_REQUEST {
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(INPUT_BINDING_RESPONSE, &encode_status_ok()),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                    }

                    CH_SENSOR => {
                        if msg_id == SENSOR_START_REQUEST {
                            let stype = decode_first_varint(body, 1).unwrap_or(0) as u32;
                            if (stype as usize) < sensor_enabled.len() {
                                sensor_enabled[stype as usize] = true;
                            }
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_SENSOR,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(SENSOR_START_RESPONSE, &encode_status_ok()),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                            // Immediately deliver initial sensor reading so Android Auto unblocks startup.
                            let init_ev = match stype {
                                SENSOR_DRIVING_STATUS => {
                                    let moving = telemetry_rx
                                        .as_ref()
                                        .is_some_and(|rx| matches!(rx.borrow().gear, VehicleGear::Drive | VehicleGear::Reverse));
                                    Some(encode_driving_status_event(moving))
                                }
                                SENSOR_NIGHT_DATA => Some(encode_night_mode_event(dark_mode)),
                                SENSOR_GEAR => {
                                    let gear = telemetry_rx.as_ref().map_or(VehicleGear::Park, |rx| rx.borrow().gear);
                                    Some(encode_gear_event(gear))
                                }
                                SENSOR_CAR_SPEED => {
                                    let spd = telemetry_rx
                                        .as_ref()
                                        .and_then(|rx| rx.borrow().speed_mps)
                                        .unwrap_or(0.0);
                                    Some(encode_speed_event(spd))
                                }
                                SENSOR_LOCATION => telemetry_rx
                                    .as_ref()
                                    .and_then(|rx| rx.borrow().gps)
                                    .map(|fix| encode_gps_location_event(&fix)),
                                _ => None,
                            };
                            if let Some(ev) = init_ev {
                                write_message(
                                    &mut stream,
                                    &AapMessage {
                                        channel: CH_SENSOR,
                                        encrypted: true,
                                        control: false,
                                        payload: with_msg_id(SENSOR_EVENT_INDICATION, &ev),
                                    },
                                    |b| tls.encrypt(b),
                                )
                                .await?;
                            }
                        }
                    }

                    CH_BLUETOOTH => {
                        if msg_id == BT_PAIRING_REQUEST {
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_BLUETOOTH,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(BT_PAIRING_RESPONSE, &encode_bt_pairing_response(true)),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                    }

                    _ => {}
                }
            }

            Some(cmd) = cmd_rx.recv() => match cmd {
                AndroidAutoCommand::Touch(t) => {
                    let ts_us = started_at.elapsed().as_micros() as u64;
                    match t.phase {
                        TouchPhase::Down => {
                            let (x, y) = map_touch_coords(t, sd_spec.touch_width, sd_spec.touch_height);
                            let idx = if let Some(pos) = active_pointers.iter().position(|(id, _, _)| *id == t.pointer_id) {
                                active_pointers[pos] = (t.pointer_id, x, y);
                                pos
                            } else {
                                active_pointers.push((t.pointer_id, x, y));
                                active_pointers.len() - 1
                            };
                            let ev = encode_touch_input_event(ts_us, &active_pointers, idx as u32, TouchPhase::Down);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(INPUT_EVENT_INDICATION, &ev),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        TouchPhase::Move => {
                            let Some(pos) = active_pointers.iter().position(|(id, _, _)| *id == t.pointer_id) else {
                                continue;
                            };
                            let (x, y) = map_touch_coords(t, sd_spec.touch_width, sd_spec.touch_height);
                            active_pointers[pos] = (t.pointer_id, x, y);
                            let ev = encode_touch_input_event(ts_us, &active_pointers, pos as u32, TouchPhase::Move);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(INPUT_EVENT_INDICATION, &ev),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        TouchPhase::Up => {
                            let Some(pos) = active_pointers.iter().position(|(id, _, _)| *id == t.pointer_id) else {
                                continue;
                            };
                            let (x, y) = map_touch_coords(t, sd_spec.touch_width, sd_spec.touch_height);
                            active_pointers[pos] = (t.pointer_id, x, y);
                            let ev = encode_touch_input_event(ts_us, &active_pointers, pos as u32, TouchPhase::Up);
                            active_pointers.remove(pos);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(INPUT_EVENT_INDICATION, &ev),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                        TouchPhase::Cancel => {
                            // Drag off-screen before releasing so Android cancels any in-progress tap
                            // without clicking an underlying UI button (AAP proto2 lacks ACTION_CANCEL=3).
                            let Some(pos) = active_pointers.iter().position(|(id, _, _)| *id == t.pointer_id) else {
                                continue;
                            };
                            active_pointers[pos] = (
                                t.pointer_id,
                                sd_spec.touch_width + 64,
                                sd_spec.touch_height + 64,
                            );
                            let drag_ev = encode_touch_input_event(ts_us, &active_pointers, pos as u32, TouchPhase::Move);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(INPUT_EVENT_INDICATION, &drag_ev),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                            let rel_ev = encode_touch_input_event(ts_us.saturating_add(1), &active_pointers, pos as u32, TouchPhase::Up);
                            active_pointers.remove(pos);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(INPUT_EVENT_INDICATION, &rel_ev),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                    }
                }
                AndroidAutoCommand::Key(k) => {
                    if let Some((code, long_press)) = semantic_key_to_aa_keycode(k) {
                        let ts_us = started_at.elapsed().as_micros() as u64;
                        for pressed in [true, false] {
                            let ev = encode_button_input_event(ts_us, code, pressed, long_press && pressed);
                            write_message(
                                &mut stream,
                                &AapMessage {
                                    channel: CH_INPUT,
                                    encrypted: true,
                                    control: false,
                                    payload: with_msg_id(INPUT_EVENT_INDICATION, &ev),
                                },
                                |b| tls.encrypt(b),
                            )
                            .await?;
                        }
                    }
                }
                AndroidAutoCommand::SetDarkMode(night) => {
                    dark_mode = night;
                    if sensor_enabled[SENSOR_NIGHT_DATA as usize] {
                        let ev = encode_night_mode_event(night);
                        write_message(
                            &mut stream,
                            &AapMessage {
                                channel: CH_SENSOR,
                                encrypted: true,
                                control: false,
                                payload: with_msg_id(SENSOR_EVENT_INDICATION, &ev),
                            },
                            |b| tls.encrypt(b),
                        )
                        .await?;
                    }
                }
                AndroidAutoCommand::SetLayout(layout) => {
                    let next_focus = layout != HeadunitViewportLayout::Hidden;
                    if next_focus != video_focused {
                        video_focused = next_focus;
                        let mode = if video_focused { VIDEO_FOCUS_FOCUSED } else { VIDEO_FOCUS_UNFOCUSED };
                        write_message(
                            &mut stream,
                            &AapMessage {
                                channel: CH_VIDEO,
                                encrypted: true,
                                control: false,
                                payload: with_msg_id(
                                    AV_VIDEO_FOCUS_INDICATION,
                                    &encode_video_focus_indication(mode, true),
                                ),
                            },
                            |b| tls.encrypt(b),
                        )
                        .await?;
                    }
                }
                AndroidAutoCommand::RequestKeyFrame => {
                    if video_focused {
                        write_message(
                            &mut stream,
                            &AapMessage {
                                channel: CH_VIDEO,
                                encrypted: true,
                                control: false,
                                payload: with_msg_id(
                                    AV_VIDEO_FOCUS_INDICATION,
                                    &encode_video_focus_indication(VIDEO_FOCUS_FOCUSED, true),
                                ),
                            },
                            |b| tls.encrypt(b),
                        )
                        .await?;
                    }
                }
                AndroidAutoCommand::MicFrame(frame) => {
                    if mic_open && !frame.opus && !frame.payload.is_empty() {
                        let ts_us = started_at.elapsed().as_micros() as u64;
                        let mut body = Vec::with_capacity(8 + frame.payload.len());
                        body.extend_from_slice(&ts_us.to_be_bytes());
                        body.extend_from_slice(&frame.payload);
                        write_message(
                            &mut stream,
                            &AapMessage {
                                channel: CH_MIC_INPUT,
                                encrypted: true,
                                control: false,
                                payload: with_msg_id(AV_MEDIA_WITH_TIMESTAMP, &body),
                            },
                            |b| tls.encrypt(b),
                        )
                        .await?;
                    }
                }
                AndroidAutoCommand::Disconnect => {
                    let _ = write_message(
                        &mut stream,
                        &AapMessage {
                            channel: CH_CONTROL,
                            encrypted: true,
                            control: false,
                            payload: with_msg_id(CTRL_SHUTDOWN_REQUEST, &encode_shutdown_request(1)),
                        },
                        |b| tls.encrypt(b),
                    )
                    .await;
                    if mic_open {
                        sink.on_mic_control(ProtocolKind::AndroidAuto, None);
                    }
                    return Ok(());
                }
            },

            _ = ping_tick.tick() => {
                let ts = started_at.elapsed().as_millis() as i64;
                write_message(
                    &mut stream,
                    &AapMessage {
                        channel: CH_CONTROL,
                        encrypted: false,
                        control: false,
                        payload: with_msg_id(CTRL_PING_REQUEST, &encode_ping(ts)),
                    },
                    |b| tls.encrypt(b),
                )
                .await?;
            }

            _ = telemetry_tick.tick() => {
                let Some(rx) = &mut telemetry_rx else { continue };
                let t = *rx.borrow_and_update();
                if t.gear != last_telemetry_gear {
                    last_telemetry_gear = t.gear;
                    if sensor_enabled[SENSOR_DRIVING_STATUS as usize] {
                        let moving = matches!(t.gear, VehicleGear::Drive | VehicleGear::Reverse);
                        let _ = write_message(
                            &mut stream,
                            &AapMessage {
                                channel: CH_SENSOR,
                                encrypted: true,
                                control: false,
                                payload: with_msg_id(SENSOR_EVENT_INDICATION, &encode_driving_status_event(moving)),
                            },
                            |b| tls.encrypt(b),
                        )
                        .await;
                    }
                    if sensor_enabled[SENSOR_GEAR as usize] {
                        let _ = write_message(
                            &mut stream,
                            &AapMessage {
                                channel: CH_SENSOR,
                                encrypted: true,
                                control: false,
                                payload: with_msg_id(SENSOR_EVENT_INDICATION, &encode_gear_event(t.gear)),
                            },
                            |b| tls.encrypt(b),
                        )
                        .await;
                    }
                }
                if sensor_enabled[SENSOR_CAR_SPEED as usize]
                    && let Some(spd) = t.speed_mps
                {
                    let _ = write_message(
                        &mut stream,
                        &AapMessage {
                            channel: CH_SENSOR,
                            encrypted: true,
                            control: false,
                            payload: with_msg_id(SENSOR_EVENT_INDICATION, &encode_speed_event(spd)),
                        },
                        |b| tls.encrypt(b),
                    )
                    .await;
                }
                if sensor_enabled[SENSOR_LOCATION as usize]
                    && let Some(fix) = t.gps
                    && fix.utc_ms != last_gps_ms
                {
                    last_gps_ms = fix.utc_ms;
                    let _ = write_message(
                        &mut stream,
                        &AapMessage {
                            channel: CH_SENSOR,
                            encrypted: true,
                            control: false,
                            payload: with_msg_id(SENSOR_EVENT_INDICATION, &encode_gps_location_event(&fix)),
                        },
                        |b| tls.encrypt(b),
                    )
                    .await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::Mutex;

    #[allow(deprecated)]
    use rustls::crypto::ring::default_provider;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{DigitallySignedStruct, DistinguishedName, ServerConfig, ServerConnection, SignatureScheme};

    use crate::tls::{DEFAULT_CLIENT_CERT_PEM, decode_pem_block};

    const MOCK_PHONE_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----\n\
MIIC/jCCAeagAwIBAgIUUcB2OVe0hnqaeu9VwsVakFnxO6cwDQYJKoZIhvcNAQEL\n\
BQAwIjEgMB4GA1UEAwwXQW5kcm9pZCBBdXRvIFBob25lIFRlc3QwHhcNMjYxMjMw\n\
MTc0ODAzWhcNMzYxMjI3MTc0ODAzWjAiMSAwHgYDVQQDDBdBbmRyb2lkIEF1dG8g\n\
UGhvbmUgVGVzdDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBANA+R4un\n\
YiGxikZd11d3JQRerQ8ZKxRIZKTpfEHbBadsEZGefCVF8z85qQr9Lml8LFsvF+A+\n\
F21zh1QTPRTSMyhUyn+Onup58pIT/HrunCWSemslJ67wfZHqtUI9/ZiCsoaeXVUa\n\
/bfZuu1JiJmlI731tASW4aHE+OJjE8SyZW3bg7darLhLagKw93ELneYjXJ5dqbNB\n\
RFcK2czq8Nr2C1BJ8qJMSwzj1c81yKnAsSQ/3Bb3Y9ZLwQuLXYbL7jUrJYT2x8zz\n\
+zgGDAuTYZmkXIKMauT9p4bX0gPP9Tctb+/SR3aD06WfUu1iw/OLUaJGj1kVpmAD\n\
+4MOOcwhpbOwLjsCAwEAAaMsMCowHQYDVR0OBBYEFAyD8lkIOyWjP8FBlLy+DwRs\n\
lY8EMAkGA1UdEwQCMAAwDQYJKoZIhvcNAQELBQADggEBAEVZZa8PdnIwPbqS/e11\n\
QRQv54Pqbvxa+5F1DcQp/G2jf9aMk8sH4mnnMwCNH2Z05B8+k16KcU7+na17F4Hm\n\
BYLFmZCLXFDQr2uUk24vCciNGSTwDBtjsiP4Ov+LReKyeRAfcSmSu3FLahzs04A3\n\
VJKgegIYl3cAlJscbKOsSWUAAzbPxZGl7hXvUkUO88wCntr0Dr3wqM2kXb80/h+G\n\
kclAGRQfNsKEGFklKrkDsN5uh5guVrSlLVym8sn5l6tAlRhjUthZbmwSQEdYvCjU\n\
/HsjaKJpKAQE7ILx9YPBsUBG/Gts3ZaxH2mz5d1aK8oMJba/Sb64XHVxNlzDyOhB\n\
/9U=\n\
-----END CERTIFICATE-----\n";

    const MOCK_PHONE_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----\n\
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDQPkeLp2IhsYpG\n\
XddXdyUEXq0PGSsUSGSk6XxB2wWnbBGRnnwlRfM/OakK/S5pfCxbLxfgPhdtc4dU\n\
Ez0U0jMoVMp/jp7qefKSE/x67pwlknprJSeu8H2R6rVCPf2YgrKGnl1VGv232brt\n\
SYiZpSO99bQEluGhxPjiYxPEsmVt24O3Wqy4S2oCsPdxC53mI1yeXamzQURXCtnM\n\
6vDa9gtQSfKiTEsM49XPNcipwLEkP9wW92PWS8ELi12Gy+41KyWE9sfM8/s4BgwL\n\
k2GZpFyCjGrk/aeG19IDz/U3LW/v0kd2g9Oln1LtYsPzi1GiRo9ZFaZgA/uDDjnM\n\
IaWzsC47AgMBAAECggEAJau2hplrg5vZ3zvXmj9350/3L32GkP89kaWZMFKeNbiz\n\
fuu0GowKYlwca9v8GuH3JjGhOJQS6d5V00w9pvgVgAzCqwuSTOlti6Zo7JYgkh1q\n\
3toUUS25EX3rd0W+i+nMwNSCHsSotCsDiSxdtSmuCw2ZGKFwxLJcsZtptpHtDk+t\n\
fHPpFFrPcwwM8jbr7J5p3dDixC6Ml1qrRsNcgsyqgyPcT1B80CMHOWDtEfkkVsyr\n\
Fq6RTHGOj6ldFlG+xFg4zHvt22Bvg0gZR7hD1HXtzbmOOBlpvWhHo4/YiSsI4cYG\n\
9v4amHbbbkQ/fEd2CopWgobLDfOOU3o6ZMTgTWBUiQKBgQDpCitfjY8ejIRcuB9k\n\
O3nBnLDUyKpw9barNps6p8KYuxacrBwr74Y9sZnnCVBWGXhhLa60be1rnP31elDb\n\
yDfZ2INwgY5b7VEdnaYhHbTEc2LUuIxYWarNeypuHPW2AzGlo76GJT2dZTrPgS2K\n\
LDzYiRlikXYTSzFslMZCtfaWkwKBgQDkwq7lVyJDR+ON4R8jrwnmwEYyXDIehC+J\n\
BYZkFnpdPfHNERvEXa9RN0T1WrsgbZ9k/IfxfnClEDv2NGOOETNRGZQUd5/ns1A3\n\
+DAi3/Cf7/7YAiYwgcn6kmV1SZ/WaPxNMtPHeFbUDSgOsWB7cRAzqwsejZPZntGF\n\
mhj5i5nquQKBgCH6zaA9L+UwcAxk/I7M7VAB3Pbp25BlA6GrcK74zzMd9Iobvm/Z\n\
mSVdxCcgAIrNY/QniRXeAYRze8RTdX7Wju5A18mL2ook7HL5DcQ+ZKFQgdSqpCwt\n\
xu33S5SKvHkxtgeE/L7qpzVQEWc4Wr+O+8BHHWB1/VWK3UYL22zWw4HpAoGAVfjs\n\
rfhfQhXkaU/v2gNQn04nk4metGVNUBupdDgWaLB9DWqemt/yoX06B1O/++H3A4b8\n\
uD+iqgY94ruxppTESnhodIC4seVsAnzd6l1rG1Cg4CF+pMBCXk9inf+7eGMgXwr5\n\
GIAbcbo4Eb2L2xiU1DY2CZd/t0u+xo0xUaergtECgYEApFxbg1qgq1eImnXPG0M9\n\
CExp296AFPFtHb2jEDGukbYVvOw+rzoHnfsJFv+mufzrF9orvpLtHILP1yE9J7PR\n\
ErdOClrFpGFzUmZSPbJFG0qviHhopdyRig2QgJlEwfgw7HVrn0/n+zzk3VVkl580\n\
7QxwkhVQ0xB/ECiHv2U3wfs=\n\
-----END PRIVATE KEY-----\n";

    #[derive(Debug)]
    struct RequireClientCert {
        expected_der: Vec<u8>,
        saw_expected: Arc<std::sync::atomic::AtomicBool>,
        schemes: Vec<SignatureScheme>,
    }

    impl ClientCertVerifier for RequireClientCert {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }
        fn verify_client_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            assert_eq!(end_entity.as_ref(), self.expected_der.as_slice());
            self.saw_expected.store(true, std::sync::atomic::Ordering::Release);
            Ok(ClientCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.schemes.clone()
        }
    }

    #[derive(Default)]
    struct TestSink {
        peer_name: Mutex<Option<String>>,
        video_cfg: Mutex<Option<VideoStreamConfig>>,
        video_frames: Mutex<Vec<EncodedVideoFrame>>,
        audio_frames: Mutex<Vec<AudioFrame>>,
    }

    impl ProjectionSink for TestSink {
        fn on_lifecycle(&self, _: ProtocolKind, _: SessionLifecycle) {}
        fn on_video_config(&self, c: VideoStreamConfig) {
            *self.video_cfg.lock().unwrap() = Some(c);
        }
        fn on_video_frame(&self, f: EncodedVideoFrame) {
            self.video_frames.lock().unwrap().push(f);
        }
        fn on_audio_config(&self, _: AudioStreamConfig) {}
        fn on_audio_frame(&self, f: AudioFrame) {
            self.audio_frames.lock().unwrap().push(f);
        }
        fn on_peer_name(&self, _: ProtocolKind, name: String) {
            *self.peer_name.lock().unwrap() = Some(name);
        }
    }

    struct MockPhoneTls {
        conn: ServerConnection,
        saw_client_cert: Arc<std::sync::atomic::AtomicBool>,
    }
    impl MockPhoneTls {
        fn new() -> Self {
            #[allow(deprecated)]
            let provider = Arc::new(default_provider());
            let cert = CertificateDer::from(decode_pem_block(MOCK_PHONE_CERT_PEM, "CERTIFICATE").unwrap());
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                decode_pem_block(MOCK_PHONE_KEY_PEM, "PRIVATE KEY").unwrap(),
            ));
            let saw_client_cert = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let verifier = Arc::new(RequireClientCert {
                expected_der: decode_pem_block(DEFAULT_CLIENT_CERT_PEM, "CERTIFICATE").unwrap(),
                saw_expected: saw_client_cert.clone(),
                schemes: provider.signature_verification_algorithms.supported_schemes(),
            });
            let cfg = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .with_client_cert_verifier(verifier)
                .with_single_cert(vec![cert], key)
                .unwrap();
            Self {
                conn: ServerConnection::new(Arc::new(cfg)).unwrap(),
                saw_client_cert,
            }
        }
        fn feed(&mut self, data: &[u8]) -> Vec<u8> {
            let mut cur = std::io::Cursor::new(data);
            while (cur.position() as usize) < data.len() {
                if self.conn.read_tls(&mut cur).unwrap() == 0 {
                    break;
                }
                self.conn.process_new_packets().unwrap();
            }
            let mut out = Vec::new();
            while self.conn.wants_write() {
                if self.conn.write_tls(&mut out).unwrap() == 0 {
                    break;
                }
            }
            out
        }
        fn encrypt(&mut self, plain: &[u8]) -> std::io::Result<Vec<u8>> {
            self.conn.writer().write_all(plain)?;
            self.conn.writer().flush()?;
            let mut out = Vec::new();
            while self.conn.wants_write() {
                if self.conn.write_tls(&mut out)? == 0 {
                    break;
                }
            }
            Ok(out)
        }
        fn decrypt(&mut self, cipher: &[u8]) -> std::io::Result<Vec<u8>> {
            let mut cur = std::io::Cursor::new(cipher);
            let mut plain = Vec::new();
            while (cur.position() as usize) < cipher.len() {
                if self.conn.read_tls(&mut cur)? == 0 {
                    break;
                }
                self.conn.process_new_packets().map_err(|e| std::io::Error::other(e.to_string()))?;
                let mut tmp = [0u8; 4096];
                loop {
                    match self.conn.reader().read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => plain.extend_from_slice(&tmp[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok(plain)
        }
    }

    #[tokio::test]
    async fn full_mtls_aap_session_streams_video_audio_touch_and_keys() {
        let (hu_stream, mut phone_stream) = tokio::io::duplex(128 * 1024);
        let sink = Arc::new(TestSink::default());
        let (cmd_tx, cmd_rx) = mpsc::channel(32);

        let hu_task = tokio::spawn(run_android_auto_session(
            hu_stream,
            AndroidAutoSessionConfig {
                head_unit_name: "EVUI Tesla".into(),
                serial: "TEST-001".into(),
                right_hand_drive: false,
                initial_dark_mode: true,
                cabin_audio: true,
                bt_mac: Some("02:00:00:AA:BB:CC".into()),
                cert_dir: None,
                telemetry: None,
            },
            sink.clone(),
            cmd_rx,
        ));

        let mut asm = FrameAssembler::default();
        let mut srv = MockPhoneTls::new();

        // 1. Version request -> response
        let ver = asm.read_message(&mut phone_stream, |b| Ok(b.to_vec())).await.unwrap();
        assert_eq!(u16::from_be_bytes([ver.payload[0], ver.payload[1]]), CTRL_VERSION_REQUEST);
        write_message(
            &mut phone_stream,
            &AapMessage {
                channel: CH_CONTROL,
                encrypted: false,
                control: false,
                payload: vec![0x00, 0x02, 0x00, 0x01, 0x00, 0x06, 0x00, 0x00],
            },
            |b| Ok(b.to_vec()),
        )
        .await
        .unwrap();

        // 2. TLS handshake over SSL_HANDSHAKE until AUTH_COMPLETE arrives
        loop {
            let msg = asm.read_message(&mut phone_stream, |b| Ok(b.to_vec())).await.unwrap();
            let id = u16::from_be_bytes([msg.payload[0], msg.payload[1]]);
            if id == CTRL_AUTH_COMPLETE {
                break;
            }
            assert_eq!(id, CTRL_SSL_HANDSHAKE);
            let reply = srv.feed(&msg.payload[2..]);
            if !reply.is_empty() {
                write_message(
                    &mut phone_stream,
                    &AapMessage {
                        channel: CH_CONTROL,
                        encrypted: false,
                        control: false,
                        payload: with_msg_id(CTRL_SSL_HANDSHAKE, &reply),
                    },
                    |b| Ok(b.to_vec()),
                )
                .await
                .unwrap();
            }
        }

        // 3. Service Discovery Request -> Response
        let mut sd_req = Vec::new();
        crate::proto::put_tag_str(&mut sd_req, 4, "Pixel 9 Pro");
        crate::proto::put_tag_str(&mut sd_req, 5, "Google");
        write_message(
            &mut phone_stream,
            &AapMessage {
                channel: CH_CONTROL,
                encrypted: true,
                control: false,
                payload: with_msg_id(CTRL_SERVICE_DISCOVERY_REQUEST, &sd_req),
            },
            |b| srv.encrypt(b),
        )
        .await
        .unwrap();
        let sd_resp = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(u16::from_be_bytes([sd_resp.payload[0], sd_resp.payload[1]]), CTRL_SERVICE_DISCOVERY_RESPONSE);
        assert!(String::from_utf8_lossy(&sd_resp.payload).contains("EVUI Tesla"));

        // 4. Open Video channel + Setup -> receives SetupResponse + VideoFocusIndication
        write_message(
            &mut phone_stream,
            &AapMessage {
                channel: CH_VIDEO,
                encrypted: true,
                control: true,
                payload: with_msg_id(CTRL_CHANNEL_OPEN_REQUEST, &[0x08, 0x00, 0x10, CH_VIDEO]),
            },
            |b| srv.encrypt(b),
        )
        .await
        .unwrap();
        let ch_open = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(ch_open.channel, CH_VIDEO);
        assert!(ch_open.control);
        assert_eq!(u16::from_be_bytes([ch_open.payload[0], ch_open.payload[1]]), CTRL_CHANNEL_OPEN_RESPONSE);

        write_message(
            &mut phone_stream,
            &AapMessage {
                channel: CH_VIDEO,
                encrypted: true,
                control: false,
                payload: with_msg_id(AV_SETUP_REQUEST, &[0x08, 0x00]),
            },
            |b| srv.encrypt(b),
        )
        .await
        .unwrap();
        let setup_resp = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(u16::from_be_bytes([setup_resp.payload[0], setup_resp.payload[1]]), AV_SETUP_RESPONSE);
        let focus = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(u16::from_be_bytes([focus.payload[0], focus.payload[1]]), AV_VIDEO_FOCUS_INDICATION);

        // 5. Start video + send Annex-B SPS/PPS/IDR -> verify H.264 arrives at sink and ACK returns
        write_message(
            &mut phone_stream,
            &AapMessage {
                channel: CH_VIDEO,
                encrypted: true,
                control: false,
                payload: with_msg_id(AV_START_INDICATION, &[0x08, 0x01, 0x10, 0x00]),
            },
            |b| srv.encrypt(b),
        )
        .await
        .unwrap();
        let mut vframe = Vec::new();
        vframe.extend_from_slice(&123456u64.to_be_bytes());
        vframe.extend_from_slice(&[
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C,
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
        ]);
        write_message(
            &mut phone_stream,
            &AapMessage {
                channel: CH_VIDEO,
                encrypted: true,
                control: false,
                payload: with_msg_id(AV_MEDIA_WITH_TIMESTAMP, &vframe),
            },
            |b| srv.encrypt(b),
        )
        .await
        .unwrap();
        let ack = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(u16::from_be_bytes([ack.payload[0], ack.payload[1]]), AV_MEDIA_ACK);

        // 6. Send media PCM audio -> arrives at sink
        let mut aframe = Vec::new();
        aframe.extend_from_slice(&200000u64.to_be_bytes());
        aframe.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        write_message(
            &mut phone_stream,
            &AapMessage {
                channel: CH_MEDIA_AUDIO,
                encrypted: true,
                control: false,
                payload: with_msg_id(AV_MEDIA_WITH_TIMESTAMP, &aframe),
            },
            |b| srv.encrypt(b),
        )
        .await
        .unwrap();
        let a_ack = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(a_ack.channel, CH_MEDIA_AUDIO);
        assert_eq!(u16::from_be_bytes([a_ack.payload[0], a_ack.payload[1]]), AV_MEDIA_ACK);

        // 7. Head unit sends Touch + Steering Wheel Key -> received on Input channel
        cmd_tx
            .send(AndroidAutoCommand::Touch(NormalizedTouch {
                phase: TouchPhase::Down,
                pointer_id: 0,
                x: 0.5,
                y: 0.5,
                timestamp_ms: 10,
            }))
            .await
            .unwrap();
        let touch_msg = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(touch_msg.channel, CH_INPUT);
        assert_eq!(u16::from_be_bytes([touch_msg.payload[0], touch_msg.payload[1]]), INPUT_EVENT_INDICATION);

        cmd_tx.send(AndroidAutoCommand::Key(SemanticKey::MediaNext)).await.unwrap();
        let key_down = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        let key_up = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(key_down.channel, CH_INPUT);
        assert_eq!(key_up.channel, CH_INPUT);

        // 8. Clean Disconnect -> ShutdownRequest
        cmd_tx.send(AndroidAutoCommand::Disconnect).await.unwrap();
        let bye = asm.read_message(&mut phone_stream, |b| srv.decrypt(b)).await.unwrap();
        assert_eq!(bye.channel, CH_CONTROL);
        assert_eq!(u16::from_be_bytes([bye.payload[0], bye.payload[1]]), CTRL_SHUTDOWN_REQUEST);

        hu_task.await.unwrap().unwrap();
        assert!(srv.saw_client_cert.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(sink.peer_name.lock().unwrap().as_deref(), Some("Google Pixel 9 Pro"));
        assert_eq!(sink.video_cfg.lock().unwrap().as_ref().unwrap().width, 1920);
        assert_eq!(sink.video_frames.lock().unwrap().len(), 1);
        assert!(sink.video_frames.lock().unwrap()[0].key_frame);
        assert_eq!(sink.audio_frames.lock().unwrap().len(), 1);
        assert_eq!(sink.audio_frames.lock().unwrap()[0].role, AudioChannelRole::Media);
    }

    #[test]
    fn mtls_accepts_real_google_x509_v1_server_certificate() {
        use crate::tls::DEFAULT_CLIENT_KEY_PEM;
        use rustls::pki_types::PrivatePkcs1KeyDer;
        use rustls::server::{ClientHello, ResolvesServerCert};
        use rustls::sign::CertifiedKey;

        #[derive(Debug)]
        struct FixedV1ServerCert(Arc<CertifiedKey>);
        impl ResolvesServerCert for FixedV1ServerCert {
            fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
                Some(self.0.clone())
            }
        }

        #[allow(deprecated)]
        let provider = Arc::new(default_provider());
        // Use the canonical Google Automotive Link X.509 v1 cert (with `-0700` UTCTime) as the server cert!
        let v1_cert = CertificateDer::from(decode_pem_block(DEFAULT_CLIENT_CERT_PEM, "CERTIFICATE").unwrap());
        let v1_key = PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(
            decode_pem_block(DEFAULT_CLIENT_KEY_PEM, "RSA PRIVATE KEY").unwrap(),
        ));
        let signing_key = provider.key_provider.load_private_key(v1_key).unwrap();
        let server_ck = Arc::new(CertifiedKey::new(vec![v1_cert.clone()], signing_key));
        let saw_client_cert = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let verifier = Arc::new(RequireClientCert {
            expected_der: v1_cert.as_ref().to_vec(),
            saw_expected: saw_client_cert.clone(),
            schemes: provider.signature_verification_algorithms.supported_schemes(),
        });
        let srv_cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_cert_resolver(Arc::new(FixedV1ServerCert(server_ck)));
        let mut srv = MockPhoneTls {
            conn: ServerConnection::new(Arc::new(srv_cfg)).unwrap(),
            saw_client_cert: saw_client_cert.clone(),
        };
        let mut cli = AaTls::new_default().unwrap();
        let mut to_srv = cli.start_handshake().unwrap();
        for _ in 0..8 {
            let to_cli = srv.feed(&to_srv);
            let (next, done) = cli.feed_handshake(&to_cli).unwrap();
            if done {
                if !next.is_empty() {
                    let _ = srv.feed(&next);
                }
                break;
            }
            to_srv = next;
        }
        assert!(!cli.is_handshaking(), "TLS 1.2 handshake with X.509 v1 GAL server cert must complete");
        assert!(saw_client_cert.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn proto_enums_match_official_aap_spec() {
        // GearEnum: Neutral=0, Drive=100, Park=101, Reverse=102
        assert_eq!(encode_gear_event(VehicleGear::Drive).last(), Some(&100));
        assert_eq!(encode_gear_event(VehicleGear::Park).last(), Some(&101));
        assert_eq!(encode_gear_event(VehicleGear::Reverse).last(), Some(&102));
        // DrivingStatus must NOT set NO_VOICE_INPUT (0x04)
        let ds = encode_driving_status_event(true);
        assert_eq!(*ds.last().unwrap() & 0x04, 0);
        // Multi-touch POINTER_DOWN(5) and POINTER_UP(6)
        let pdown = encode_touch_input_event(1, &[(0, 100, 100), (1, 200, 200)], 1, TouchPhase::Down);
        assert_eq!(pdown.last(), Some(&5));
        let pup = encode_touch_input_event(2, &[(0, 100, 100), (1, 200, 200)], 1, TouchPhase::Up);
        assert_eq!(pup.last(), Some(&6));
    }
}
