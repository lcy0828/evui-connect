//! Compact, zero-dependency Protocol Buffers wire encoder/decoder for
//! Wireless Android Auto RFCOMM bootstrap (WPP) and Android Auto Protocol (AAP/GAL).

use evui_media_bus::{GpsFix, NormalizedTouch, SemanticKey, TouchPhase, VehicleGear};

// ---------------------------------------------------------------------------
// Wire primitives
// ---------------------------------------------------------------------------

pub fn put_varint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        buf.push(b);
        if v == 0 {
            break;
        }
    }
}

pub fn put_tag_varint(buf: &mut Vec<u8>, field: u32, val: u64) {
    put_varint(buf, (u64::from(field) << 3) | 0);
    put_varint(buf, val);
}

pub fn put_tag_i32(buf: &mut Vec<u8>, field: u32, val: i32) {
    put_tag_varint(buf, field, val as i64 as u64);
}

pub fn put_tag_bool(buf: &mut Vec<u8>, field: u32, val: bool) {
    put_tag_varint(buf, field, u64::from(val));
}

pub fn put_tag_bytes(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
    put_varint(buf, (u64::from(field) << 3) | 2);
    put_varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

pub fn put_tag_str(buf: &mut Vec<u8>, field: u32, s: &str) {
    put_tag_bytes(buf, field, s.as_bytes());
}

pub fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        out |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Some(out);
        }
        shift += 7;
    }
    None
}

pub enum FieldValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Skipped,
}

pub fn read_field<'a>(buf: &'a [u8], pos: &mut usize) -> Option<(u32, FieldValue<'a>)> {
    if *pos >= buf.len() {
        return None;
    }
    let key = read_varint(buf, pos)?;
    let field = (key >> 3) as u32;
    let wire = (key & 0x07) as u8;
    match wire {
        0 => Some((field, FieldValue::Varint(read_varint(buf, pos)?))),
        1 => {
            if *pos + 8 > buf.len() {
                return None;
            }
            *pos += 8;
            Some((field, FieldValue::Skipped))
        }
        2 => {
            let len = read_varint(buf, pos)? as usize;
            if *pos + len > buf.len() {
                return None;
            }
            let slice = &buf[*pos..*pos + len];
            *pos += len;
            Some((field, FieldValue::Bytes(slice)))
        }
        5 => {
            if *pos + 4 > buf.len() {
                return None;
            }
            *pos += 4;
            Some((field, FieldValue::Skipped))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Wireless Projection Protocol (Bluetooth RFCOMM) messages
// ---------------------------------------------------------------------------

pub const WPP_WIFI_START_REQUEST: u16 = 1;
pub const WPP_WIFI_INFO_REQUEST: u16 = 2;
pub const WPP_WIFI_INFO_RESPONSE: u16 = 3;
pub const WPP_WIFI_VERSION_REQUEST: u16 = 4;
pub const WPP_WIFI_VERSION_RESPONSE: u16 = 5;
pub const WPP_WIFI_CONNECT_STATUS: u16 = 6;
pub const WPP_WIFI_START_RESPONSE: u16 = 7;
pub const WPP_WIFI_PING_REQUEST: u16 = 8;
pub const WPP_WIFI_PING_RESPONSE: u16 = 9;

/// `WifiStartRequest { required string ip_address = 1; required int32 port = 2; }`
pub fn encode_wifi_start_request(ip: &str, port: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(ip.len() + 10);
    put_tag_str(&mut out, 1, ip);
    put_tag_varint(&mut out, 2, u64::from(port));
    out
}

/// `WifiInfoResponse` (SecurityMode::WPA2_PERSONAL = 8, AccessPointType::DYNAMIC = 1).
pub fn encode_wifi_info_response(ssid: &str, key: &str, bssid: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(ssid.len() + key.len() + bssid.len() + 20);
    put_tag_str(&mut out, 1, ssid);
    put_tag_str(&mut out, 2, key);
    put_tag_str(&mut out, 3, bssid);
    put_tag_varint(&mut out, 4, 8); // WPA2_PERSONAL
    put_tag_varint(&mut out, 5, 1); // DYNAMIC
    out
}

/// `WifiVersionResponse { major = 1, minor = 0, status = 0 }`
pub fn encode_wifi_version_response() -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    put_tag_varint(&mut out, 1, 1);
    put_tag_varint(&mut out, 2, 0);
    put_tag_varint(&mut out, 4, 0);
    out
}

/// Parses `WifiConnectStatus { required int32 status = 1; }`, returning `0` on success.
pub fn decode_wifi_connect_status(payload: &[u8]) -> Option<i32> {
    let mut pos = 0;
    while let Some((field, val)) = read_field(payload, &mut pos) {
        if field == 1
            && let FieldValue::Varint(v) = val
        {
            return Some(v as i32);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// AAP Control / Channel / Media / Input / Sensor Message IDs
// ---------------------------------------------------------------------------

pub const CH_CONTROL: u8 = 0;
pub const CH_INPUT: u8 = 1;
pub const CH_SENSOR: u8 = 2;
pub const CH_VIDEO: u8 = 3;
pub const CH_MEDIA_AUDIO: u8 = 4;
pub const CH_SPEECH_AUDIO: u8 = 5;
pub const CH_SYSTEM_AUDIO: u8 = 6;
pub const CH_MIC_INPUT: u8 = 7;
pub const CH_BLUETOOTH: u8 = 8;

pub const CTRL_VERSION_REQUEST: u16 = 0x0001;
pub const CTRL_VERSION_RESPONSE: u16 = 0x0002;
pub const CTRL_SSL_HANDSHAKE: u16 = 0x0003;
pub const CTRL_AUTH_COMPLETE: u16 = 0x0004;
pub const CTRL_SERVICE_DISCOVERY_REQUEST: u16 = 0x0005;
pub const CTRL_SERVICE_DISCOVERY_RESPONSE: u16 = 0x0006;
pub const CTRL_CHANNEL_OPEN_REQUEST: u16 = 0x0007;
pub const CTRL_CHANNEL_OPEN_RESPONSE: u16 = 0x0008;
pub const CTRL_PING_REQUEST: u16 = 0x000B;
pub const CTRL_PING_RESPONSE: u16 = 0x000C;
pub const CTRL_NAV_FOCUS_REQUEST: u16 = 0x000D;
pub const CTRL_NAV_FOCUS_RESPONSE: u16 = 0x000E;
pub const CTRL_SHUTDOWN_REQUEST: u16 = 0x000F;
pub const CTRL_SHUTDOWN_RESPONSE: u16 = 0x0010;
pub const CTRL_VOICE_SESSION_REQUEST: u16 = 0x0011;
pub const CTRL_AUDIO_FOCUS_REQUEST: u16 = 0x0012;
pub const CTRL_AUDIO_FOCUS_RESPONSE: u16 = 0x0013;

pub const AV_MEDIA_WITH_TIMESTAMP: u16 = 0x0000;
pub const AV_MEDIA_INDICATION: u16 = 0x0001;
pub const AV_SETUP_REQUEST: u16 = 0x8000;
pub const AV_START_INDICATION: u16 = 0x8001;
pub const AV_STOP_INDICATION: u16 = 0x8002;
pub const AV_SETUP_RESPONSE: u16 = 0x8003;
pub const AV_MEDIA_ACK: u16 = 0x8004;
pub const AV_INPUT_OPEN_REQUEST: u16 = 0x8005;
pub const AV_INPUT_OPEN_RESPONSE: u16 = 0x8006;
pub const AV_VIDEO_FOCUS_REQUEST: u16 = 0x8007;
pub const AV_VIDEO_FOCUS_INDICATION: u16 = 0x8008;

pub const INPUT_EVENT_INDICATION: u16 = 0x8001;
pub const INPUT_BINDING_REQUEST: u16 = 0x8002;
pub const INPUT_BINDING_RESPONSE: u16 = 0x8003;

pub const SENSOR_START_REQUEST: u16 = 0x8001;
pub const SENSOR_START_RESPONSE: u16 = 0x8002;
pub const SENSOR_EVENT_INDICATION: u16 = 0x8003;

pub const BT_PAIRING_REQUEST: u16 = 0x8001;
pub const BT_PAIRING_RESPONSE: u16 = 0x8002;

pub const SENSOR_LOCATION: u32 = 1;
pub const SENSOR_CAR_SPEED: u32 = 3;
pub const SENSOR_GEAR: u32 = 8;
pub const SENSOR_NIGHT_DATA: u32 = 10;
pub const SENSOR_DRIVING_STATUS: u32 = 13;

pub const VIDEO_FOCUS_FOCUSED: u32 = 1;
pub const VIDEO_FOCUS_UNFOCUSED: u32 = 2;

// ---------------------------------------------------------------------------
// Control / Service Discovery encoders & decoders
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ServiceDiscoverySpec {
    pub head_unit_name: String,
    pub serial: String,
    pub right_hand_drive: bool,
    pub touch_width: u32,
    pub touch_height: u32,
    pub dpi: u32,
    pub cabin_audio: bool,
    pub bt_mac: Option<String>,
}

pub fn encode_status_ok() -> Vec<u8> {
    let mut out = Vec::with_capacity(2);
    put_tag_varint(&mut out, 1, 0); // Status::OK = 0 (required in proto2)
    out
}

pub fn decode_service_discovery_request(payload: &[u8]) -> (Option<String>, Option<String>) {
    let mut pos = 0;
    let mut device_name = None;
    let mut device_brand = None;
    while let Some((field, val)) = read_field(payload, &mut pos) {
        if let FieldValue::Bytes(b) = val
            && let Ok(s) = std::str::from_utf8(b)
            && !s.is_empty()
        {
            match field {
                4 => device_name = Some(s.to_owned()),
                5 => device_brand = Some(s.to_owned()),
                _ => {}
            }
        }
    }
    (device_name, device_brand)
}

fn encode_video_config(res_enum: u32, fps_enum: u32, margin_w: u32, margin_h: u32, dpi: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(24);
    put_tag_varint(&mut out, 1, u64::from(res_enum));
    put_tag_varint(&mut out, 2, u64::from(fps_enum));
    put_tag_varint(&mut out, 3, u64::from(margin_w));
    put_tag_varint(&mut out, 4, u64::from(margin_h));
    put_tag_varint(&mut out, 5, u64::from(dpi));
    put_tag_varint(&mut out, 6, 0); // additional_depth
    out
}

fn encode_audio_config(sample_rate: u32, bit_depth: u32, channels: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    put_tag_varint(&mut out, 1, u64::from(sample_rate));
    put_tag_varint(&mut out, 2, u64::from(bit_depth));
    put_tag_varint(&mut out, 3, u64::from(channels));
    out
}

pub fn encode_service_discovery_response(spec: &ServiceDiscoverySpec) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);

    // Ch 1: InputChannel
    {
        let mut input = Vec::with_capacity(64);
        const KEYCODES: &[u32] = &[
            0x01, // MICROPHONE_2
            0x03, // HOME
            0x04, // BACK
            0x05, // PHONE (CallAccept)
            0x06, // CALL_END (CallReject)
            0x13, // UP
            0x14, // DOWN
            0x15, // LEFT
            0x16, // RIGHT
            0x17, // ENTER
            0x54, // MICROPHONE_1
            0x55, // TOGGLE_PLAY
            0x57, // NEXT
            0x58, // PREV
            0x7E, // PLAY
            0x7F, // PAUSE
        ];
        for &kc in KEYCODES {
            put_tag_varint(&mut input, 1, u64::from(kc));
        }
        let mut touch_cfg = Vec::with_capacity(12);
        put_tag_varint(&mut touch_cfg, 1, u64::from(spec.touch_width));
        put_tag_varint(&mut touch_cfg, 2, u64::from(spec.touch_height));
        put_tag_bytes(&mut input, 2, &touch_cfg);

        let mut ch = Vec::with_capacity(input.len() + 8);
        put_tag_varint(&mut ch, 1, u64::from(CH_INPUT));
        put_tag_bytes(&mut ch, 4, &input);
        put_tag_bytes(&mut out, 1, &ch);
    }

    // Ch 2: SensorChannel
    {
        let mut sensor_ch = Vec::with_capacity(32);
        for &stype in &[SENSOR_DRIVING_STATUS, SENSOR_NIGHT_DATA, SENSOR_LOCATION, SENSOR_CAR_SPEED, SENSOR_GEAR] {
            let mut s = Vec::with_capacity(4);
            put_tag_varint(&mut s, 1, u64::from(stype));
            put_tag_bytes(&mut sensor_ch, 1, &s);
        }
        let mut ch = Vec::with_capacity(sensor_ch.len() + 8);
        put_tag_varint(&mut ch, 1, u64::from(CH_SENSOR));
        put_tag_bytes(&mut ch, 2, &sensor_ch);
        put_tag_bytes(&mut out, 1, &ch);
    }

    // Ch 3: Video Sink (`AVStreamType::VIDEO = 3`, `VideoFPS`: 60fps = 1, 30fps = 2)
    {
        const VIDEO_FPS_60: u32 = 1;
        const VIDEO_FPS_30: u32 = 2;
        let mut av = Vec::with_capacity(128);
        put_tag_varint(&mut av, 1, 3); // VIDEO
        // Config 0: 1080p @ 60fps (keep margin=0 while presenter renders full 1920x1080 without source crop)
        put_tag_bytes(&mut av, 4, &encode_video_config(3, VIDEO_FPS_60, 0, 0, spec.dpi));
        // Config 1: 720p @ 60fps
        put_tag_bytes(&mut av, 4, &encode_video_config(2, VIDEO_FPS_60, 0, 0, spec.dpi));
        // Config 2: 720p @ 30fps
        put_tag_bytes(&mut av, 4, &encode_video_config(2, VIDEO_FPS_30, 0, 0, spec.dpi));
        // Config 3: 480p @ 30fps
        put_tag_bytes(&mut av, 4, &encode_video_config(1, VIDEO_FPS_30, 0, 0, spec.dpi));
        put_tag_bool(&mut av, 5, true);

        let mut ch = Vec::with_capacity(av.len() + 8);
        put_tag_varint(&mut ch, 1, u64::from(CH_VIDEO));
        put_tag_bytes(&mut ch, 3, &av);
        put_tag_bytes(&mut out, 1, &ch);
    }

    // Audio sinks + microphone input when cabin PipeWire routing is enabled.
    // When disabled (`bluetooth_safe`), omitting the Media sink keeps Android phone media on native Tesla Bluetooth A2DP.
    if spec.cabin_audio {
        // Ch 4: Media Audio (`AUDIO = 1`, `MEDIA = 3`, 48 kHz 16-bit stereo)
        let mut av = Vec::with_capacity(32);
        put_tag_varint(&mut av, 1, 1);
        put_tag_varint(&mut av, 2, 3);
        put_tag_bytes(&mut av, 3, &encode_audio_config(48_000, 16, 2));
        put_tag_bool(&mut av, 5, true);
        let mut ch = Vec::with_capacity(av.len() + 8);
        put_tag_varint(&mut ch, 1, u64::from(CH_MEDIA_AUDIO));
        put_tag_bytes(&mut ch, 3, &av);
        put_tag_bytes(&mut out, 1, &ch);

        // Ch 5: Speech / Navigation Guidance (`SPEECH = 1`, 16 kHz 16-bit mono)
        let mut av = Vec::with_capacity(32);
        put_tag_varint(&mut av, 1, 1);
        put_tag_varint(&mut av, 2, 1);
        put_tag_bytes(&mut av, 3, &encode_audio_config(16_000, 16, 1));
        put_tag_bool(&mut av, 5, true);
        let mut ch = Vec::with_capacity(av.len() + 8);
        put_tag_varint(&mut ch, 1, u64::from(CH_SPEECH_AUDIO));
        put_tag_bytes(&mut ch, 3, &av);
        put_tag_bytes(&mut out, 1, &ch);

        // Ch 6: System Audio (`SYSTEM = 2`, 16 kHz 16-bit mono)
        let mut av = Vec::with_capacity(32);
        put_tag_varint(&mut av, 1, 1);
        put_tag_varint(&mut av, 2, 2);
        put_tag_bytes(&mut av, 3, &encode_audio_config(16_000, 16, 1));
        put_tag_bool(&mut av, 5, true);
        let mut ch = Vec::with_capacity(av.len() + 8);
        put_tag_varint(&mut ch, 1, u64::from(CH_SYSTEM_AUDIO));
        put_tag_bytes(&mut ch, 3, &av);
        put_tag_bytes(&mut out, 1, &ch);

        // Ch 7: Microphone Input (`AVInputChannel`, 16 kHz 16-bit mono)
        let mut mic = Vec::with_capacity(28);
        put_tag_varint(&mut mic, 1, 1); // AUDIO
        put_tag_bytes(&mut mic, 2, &encode_audio_config(16_000, 16, 1));
        put_tag_bool(&mut mic, 3, true);
        let mut ch = Vec::with_capacity(mic.len() + 8);
        put_tag_varint(&mut ch, 1, u64::from(CH_MIC_INPUT));
        put_tag_bytes(&mut ch, 5, &mic);
        put_tag_bytes(&mut out, 1, &ch);
    }

    // Ch 8: Bluetooth Channel (if adapter MAC is known)
    if let Some(mac) = &spec.bt_mac
        && !mac.is_empty()
    {
        let mut bt = Vec::with_capacity(32);
        put_tag_str(&mut bt, 1, mac);
        put_tag_varint(&mut bt, 2, 4); // HFP
        put_tag_varint(&mut bt, 2, 2); // A2DP
        let mut ch = Vec::with_capacity(bt.len() + 8);
        put_tag_varint(&mut ch, 1, u64::from(CH_BLUETOOTH));
        put_tag_bytes(&mut ch, 6, &bt);
        put_tag_bytes(&mut out, 1, &ch);
    }

    put_tag_str(&mut out, 2, &spec.head_unit_name);
    put_tag_str(&mut out, 3, "Tesla");
    put_tag_str(&mut out, 4, "2026");
    put_tag_str(&mut out, 5, &spec.serial);
    put_tag_bool(&mut out, 6, !spec.right_hand_drive);
    put_tag_str(&mut out, 7, "EVUI");
    put_tag_str(&mut out, 8, "EvuiOS");
    put_tag_str(&mut out, 9, "evui-connect");
    put_tag_str(&mut out, 10, "0.11.0");
    put_tag_bool(&mut out, 11, true);
    put_tag_bool(&mut out, 12, false);
    out
}

pub fn decode_ping_timestamp(payload: &[u8]) -> i64 {
    let mut pos = 0;
    while let Some((field, val)) = read_field(payload, &mut pos) {
        if field == 1
            && let FieldValue::Varint(v) = val
        {
            return v as i64;
        }
    }
    0
}

pub fn encode_ping(timestamp: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    put_tag_varint(&mut out, 1, timestamp as u64);
    out
}

pub fn decode_first_varint(payload: &[u8], target_field: u32) -> Option<u64> {
    let mut pos = 0;
    while let Some((field, val)) = read_field(payload, &mut pos) {
        if field == target_field
            && let FieldValue::Varint(v) = val
        {
            return Some(v);
        }
    }
    None
}

pub fn encode_audio_focus_response(focus_type: u64) -> Vec<u8> {
    // AudioFocusType: GAIN=1, GAIN_TRANSIENT=2, GAIN_NAVI=3, RELEASE=4
    // AudioFocusState: GAIN=1, GAIN_TRANSIENT=2, LOSS=3, GAIN_TRANSIENT_GUIDANCE_ONLY=7
    let state = match focus_type {
        1 => 1, // GAIN
        2 => 2, // GAIN_TRANSIENT
        3 => 7, // GAIN_TRANSIENT_GUIDANCE_ONLY
        4 => 3, // LOSS
        _ => 1,
    };
    let mut out = Vec::with_capacity(4);
    put_tag_varint(&mut out, 1, state);
    out
}

pub fn encode_nav_focus_response(nav_type: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    put_tag_varint(&mut out, 1, nav_type);
    out
}

pub fn encode_shutdown_request(reason: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    put_tag_varint(&mut out, 1, u64::from(reason)); // USER_SELECTION = 1
    out
}

// ---------------------------------------------------------------------------
// Media / AV channel messages
// ---------------------------------------------------------------------------

pub fn encode_av_setup_response(max_unacked: u32, config_indices: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    put_tag_varint(&mut out, 1, 2); // AVChannelSetupStatus::OK = 2
    put_tag_varint(&mut out, 2, u64::from(max_unacked));
    for &idx in config_indices {
        put_tag_varint(&mut out, 3, u64::from(idx));
    }
    out
}

pub fn decode_av_start_indication(payload: &[u8]) -> (i32, u32) {
    let mut pos = 0;
    let mut session = 0i32;
    let mut config = 0u32;
    while let Some((field, val)) = read_field(payload, &mut pos) {
        if let FieldValue::Varint(v) = val {
            match field {
                1 => session = v as i32,
                2 => config = v as u32,
                _ => {}
            }
        }
    }
    (session, config)
}

pub fn encode_av_media_ack(session: i32, value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    put_tag_i32(&mut out, 1, session);
    put_tag_varint(&mut out, 2, u64::from(value));
    out
}

pub fn encode_video_focus_indication(mode: u32, unrequested: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    put_tag_varint(&mut out, 1, u64::from(mode));
    put_tag_bool(&mut out, 2, unrequested);
    out
}

pub fn decode_av_input_open_request(payload: &[u8]) -> bool {
    decode_first_varint(payload, 1).is_some_and(|v| v != 0)
}

pub fn encode_av_input_open_response(session: i32, value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    put_tag_i32(&mut out, 1, session);
    put_tag_varint(&mut out, 2, u64::from(value));
    out
}

pub fn encode_bt_pairing_response(already_paired: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(6);
    put_tag_bool(&mut out, 1, already_paired);
    put_tag_varint(&mut out, 2, 1); // BluetoothPairingStatus::OK = 1
    out
}

// ---------------------------------------------------------------------------
// Input messages (Touch & Steering Wheel Keys)
// ---------------------------------------------------------------------------

pub fn encode_touch_input_event(
    timestamp_us: u64,
    active_pointers: &[(u8, u32, u32)],
    action_index: u32,
    phase: TouchPhase,
) -> Vec<u8> {
    // AAP PointerAction: PRESS=0, RELEASE=1, DRAG=2, POINTER_DOWN=5, POINTER_UP=6
    let action = match phase {
        TouchPhase::Down => {
            if active_pointers.len() > 1 { 5u64 } else { 0u64 }
        }
        TouchPhase::Up | TouchPhase::Cancel => {
            if active_pointers.len() > 1 { 6u64 } else { 1u64 }
        }
        TouchPhase::Move => 2u64,
    };
    let mut te = Vec::with_capacity(32);
    for &(pid, x, y) in active_pointers {
        let mut loc = Vec::with_capacity(12);
        put_tag_varint(&mut loc, 1, u64::from(x));
        put_tag_varint(&mut loc, 2, u64::from(y));
        put_tag_varint(&mut loc, 3, u64::from(pid));
        put_tag_bytes(&mut te, 1, &loc);
    }
    put_tag_varint(&mut te, 2, u64::from(action_index));
    put_tag_varint(&mut te, 3, action);

    let mut out = Vec::with_capacity(te.len() + 16);
    put_tag_varint(&mut out, 1, timestamp_us);
    put_tag_bytes(&mut out, 3, &te);
    out
}

pub fn semantic_key_to_aa_keycode(key: SemanticKey) -> Option<(u32, bool)> {
    match key {
        SemanticKey::Home => Some((0x03, false)),
        SemanticKey::Back => Some((0x04, false)),
        SemanticKey::CallAccept => Some((0x05, false)),
        SemanticKey::CallReject => Some((0x06, false)),
        SemanticKey::MediaPlayPause => Some((0x55, false)),
        SemanticKey::MediaNext => Some((0x57, false)),
        SemanticKey::MediaPrevious => Some((0x58, false)),
        SemanticKey::MediaPlay => Some((0x7E, false)),
        SemanticKey::MediaPause => Some((0x7F, false)),
        SemanticKey::VoiceLongAssistant => Some((0x54, true)),
        SemanticKey::VoiceShortNative => None,
    }
}

pub fn encode_button_input_event(timestamp_us: u64, scan_code: u32, is_pressed: bool, long_press: bool) -> Vec<u8> {
    let mut btn = Vec::with_capacity(12);
    put_tag_varint(&mut btn, 1, u64::from(scan_code));
    put_tag_bool(&mut btn, 2, is_pressed);
    put_tag_varint(&mut btn, 3, 0);
    if long_press {
        put_tag_bool(&mut btn, 4, true);
    }
    let mut btns = Vec::with_capacity(btn.len() + 4);
    put_tag_bytes(&mut btns, 1, &btn);

    let mut out = Vec::with_capacity(btns.len() + 16);
    put_tag_varint(&mut out, 1, timestamp_us);
    put_tag_bytes(&mut out, 4, &btns);
    out
}

pub fn map_touch_coords(t: NormalizedTouch, width: u32, height: u32) -> (u32, u32) {
    let max_x = width.saturating_sub(1);
    let max_y = height.saturating_sub(1);
    let x = (t.x.clamp(0.0, 1.0) * max_x as f32).round() as u32;
    let y = (t.y.clamp(0.0, 1.0) * max_y as f32).round() as u32;
    (x.min(max_x), y.min(max_y))
}

// ---------------------------------------------------------------------------
// Sensor messages (DrivingStatus, NightMode, Speed, Gear, GPSLocation)
// ---------------------------------------------------------------------------

pub fn encode_driving_status_event(restricted: bool) -> Vec<u8> {
    // DrivingStatus flags: 0x00=UNRESTRICTED, 0x01=NO_VIDEO, 0x02=NO_KEYBOARD_INPUT, 0x04=NO_VOICE_INPUT.
    // Deliberately omit NO_VOICE_INPUT (0x04) while driving so Google Assistant stays usable!
    let mut ds = Vec::with_capacity(4);
    put_tag_i32(&mut ds, 1, if restricted { 0x03 } else { 0 });
    let mut out = Vec::with_capacity(8);
    put_tag_bytes(&mut out, 13, &ds);
    out
}

pub fn encode_night_mode_event(is_night: bool) -> Vec<u8> {
    let mut nm = Vec::with_capacity(4);
    put_tag_bool(&mut nm, 1, is_night);
    let mut out = Vec::with_capacity(8);
    put_tag_bytes(&mut out, 10, &nm);
    out
}

pub fn encode_speed_event(speed_mps: f32) -> Vec<u8> {
    // AAP Speed is in 1e-3 m/s (millimeters per second).
    let raw = (speed_mps.max(0.0) * 1000.0).round() as i32;
    let mut sp = Vec::with_capacity(8);
    put_tag_i32(&mut sp, 1, raw);
    let mut out = Vec::with_capacity(12);
    put_tag_bytes(&mut out, 3, &sp);
    out
}

pub fn encode_gear_event(gear: VehicleGear) -> Vec<u8> {
    // AAP GearEnum: NEUTRAL=0, DRIVE=100, PARK=101, REVERSE=102
    let code = match gear {
        VehicleGear::Neutral | VehicleGear::Unknown => 0,
        VehicleGear::Drive => 100,
        VehicleGear::Park => 101,
        VehicleGear::Reverse => 102,
    };
    let mut g = Vec::with_capacity(6);
    put_tag_varint(&mut g, 1, code);
    let mut out = Vec::with_capacity(10);
    put_tag_bytes(&mut out, 8, &g);
    out
}

pub fn encode_gps_location_event(fix: &GpsFix) -> Vec<u8> {
    // AAP GPSLocation: timestamp (us), lat/lon in 1e-7 degrees, accuracy/altitude/speed/bearing in 1e-3 units.
    let mut loc = Vec::with_capacity(40);
    put_tag_varint(&mut loc, 1, fix.utc_ms.saturating_mul(1000));
    put_tag_i32(&mut loc, 2, (fix.lat_deg * 1e7).round() as i32);
    put_tag_i32(&mut loc, 3, (fix.lon_deg * 1e7).round() as i32);
    if let Some(hdop) = fix.hdop {
        put_tag_varint(&mut loc, 4, (hdop.max(1.0) * 5000.0).round() as u64);
    }
    if let Some(alt) = fix.altitude_m {
        put_tag_i32(&mut loc, 5, (alt * 1000.0).round() as i32);
    }
    if let Some(spd) = fix.speed_mps {
        put_tag_i32(&mut loc, 6, (spd.max(0.0) * 1000.0).round() as i32);
    }
    if let Some(course) = fix.course_deg {
        put_tag_i32(&mut loc, 7, (course * 1e6).round() as i32);
    }
    let mut out = Vec::with_capacity(loc.len() + 6);
    put_tag_bytes(&mut out, 1, &loc);
    out
}
