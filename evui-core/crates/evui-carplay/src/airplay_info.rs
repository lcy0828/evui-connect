//! Enhanced CarPlay AirPlay `/info` capability dictionary builder.
//!
//! Aligns with real iOS CarPlay headunit requirements:
//! - Dual `viewAreas` (`widthPixels` / `heightPixels` + `safeArea` + `viewAreaStatusBarEdge`)
//! - `displays[0].type = 110`, `features = 0x08` high-fidelity multi-touch, `viewAreaTransitionControl`
//! - Mandatory `hidDevices` (2-finger multitouch `2a2a2a2a`, media `2a2a2a2c`, telephony `2a2a2a2d`)
//! - Mandatory `modes` (`resources` 1 & 2, `appStates`)
//! - `sourceVersion` / `srcvers` `"950.7.1"`, `protovers` `"1.1"`, `pi` UUID, `pk` hex string
//! - Bluetooth audio passthrough mode (omits `audioFormats`/`audioLatencies` so iPhone keeps all audio on Tesla OEM Bluetooth)
//!   OR direct cabin AirPlay audio mode (48 kHz LPCM/Opus/AAC-LC `audioFormats` + `audioLatencies`).

use bytes::Bytes;
use evui_media_bus::HeadunitViewportLayout;

use crate::bplist::{PlistValue, encode_bplist};

pub const MAIN_DISPLAY_UUID: &str = "b7e6c5a0-1111-4000-8000-000000000001";
pub const SOURCE_VERSION: &str = "950.7.1";
pub const PROTO_VERSION: &str = "1.1";
pub const CARPLAY_FEATURES: u64 = 0x61_5653_AEE2;

#[derive(Clone, Debug)]
pub struct EnhancedCarPlayDisplaySpec {
    pub name: String,
    pub device_id: String,
    pub pi: String,
    pub pk_hex: Option<String>,
    pub bt_mac: Option<String>,
    pub width: u32,
    pub height: u32,
    pub split_width: u32,
    pub split_height: u32,
    pub width_mm: u32,
    pub height_mm: u32,
    pub initial_layout: HeadunitViewportLayout,
    pub fps: u32,
    pub supports_hevc: bool,
    /// When `true` (default for Tesla BluetoothSafe), omit `audioFormats` & `audioLatencies` so iOS routes
    /// music, navigation prompts, calls, and Siri over Tesla's native Bluetooth link without audio conflicts.
    pub bluetooth_audio_passthrough: bool,
    pub supports_microphone: bool,
    pub parked_video_enabled: bool,
    pub right_hand_drive: bool,
    pub features: u64,
}

impl Default for EnhancedCarPlayDisplaySpec {
    fn default() -> Self {
        Self {
            name: "EVUI Tesla".to_owned(),
            device_id: "58:55:CA:1A:EE:01".to_owned(),
            pi: "b7e6c5a0-2222-4000-8000-000000000001".to_owned(),
            pk_hex: None,
            bt_mac: None,
            width: 1920,
            height: 1040,
            split_width: 1180,
            split_height: 1040,
            width_mm: 344,
            height_mm: 186,
            initial_layout: HeadunitViewportLayout::FullWidth,
            fps: 60,
            supports_hevc: true,
            bluetooth_audio_passthrough: true,
            supports_microphone: false,
            parked_video_enabled: false,
            right_hand_drive: false,
            features: CARPLAY_FEATURES,
        }
    }
}

/// Format 64-bit CarPlay `features` for Bonjour TXT (`"0x{low32}[,0x{high32}]"`).
pub fn format_features_txt(features: u64) -> String {
    let lo = (features & 0xFFFF_FFFF) as u32;
    let hi = (features >> 32) as u32;
    if hi == 0 {
        format!("0x{lo:x}")
    } else {
        format!("0x{lo:x},0x{hi:x}")
    }
}

fn multitouch_hid_descriptor(width: u32, height: u32) -> Vec<u8> {
    let x_lo = (width & 0xFF) as u8;
    let x_hi = ((width >> 8) & 0xFF) as u8;
    let y_lo = (height & 0xFF) as u8;
    let y_hi = ((height >> 8) & 0xFF) as u8;

    let mut desc = vec![0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01];
    for _ in 0..2 {
        desc.extend_from_slice(&[
            0x05, 0x0D, 0x09, 0x22, 0xA1, 0x02, // Finger collection
            0x09, 0x38, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, // Slot (8-bit)
            0x15, 0x00, 0x25, 0x01, 0x09, 0x33, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, // Touch (1-bit)
            0x95, 0x07, 0x81, 0x03, // Padding (7-bit)
            0x05, 0x01, 0x26, x_lo, x_hi, 0x09, 0x30, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, // X (u16 LE)
            0x26, y_lo, y_hi, 0x09, 0x31, 0x81, 0x02, // Y (u16 LE)
            0xC0,
        ]);
    }
    desc.push(0xC0);
    desc
}

fn media_hid_descriptor() -> Vec<u8> {
    vec![
        0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01,
        0x15, 0x00, 0x25, 0x06, 0x05, 0x0C,
        0x0A, 0x00, 0x00, 0x0A, 0xB0, 0x00, 0x0A, 0xB1, 0x00, 0x0A, 0xCD, 0x00,
        0x0A, 0xB5, 0x00, 0x0A, 0xB6, 0x00, 0x0A, 0x9E, 0x02,
        0x75, 0x08, 0x95, 0x01, 0x81, 0x00, 0xC0,
    ]
}

fn telephony_hid_descriptor() -> Vec<u8> {
    vec![
        0x05, 0x0B, 0x09, 0x07, 0xA1, 0x01,
        0x15, 0x00, 0x25, 0x11, 0x05, 0x0B,
        0x09, 0x00, 0x09, 0x20, 0x09, 0x21, 0x09, 0x26, 0x09, 0x2F,
        0x09, 0xB0, 0x09, 0xB1, 0x09, 0xB2, 0x09, 0xB3, 0x09, 0xB4, 0x09, 0xB5,
        0x09, 0xB6, 0x09, 0xB7, 0x09, 0xB8, 0x09, 0xB9, 0x09, 0xBA, 0x09, 0xBB,
        0x05, 0x07, 0x09, 0x2A,
        0x75, 0x08, 0x95, 0x01, 0x81, 0x00, 0xC0,
    ]
}

fn hid_device_entry(uuid: &str, name: &str, descriptor: Vec<u8>) -> PlistValue {
    PlistValue::Dict(vec![
        ("hidProductID".into(), PlistValue::Uint(1)),
        ("hidVendorID".into(), PlistValue::Uint(2)),
        ("hidCountryCode".into(), PlistValue::Uint(0)),
        ("uuid".into(), PlistValue::String(uuid.into())),
        ("name".into(), PlistValue::String(name.into())),
        ("displayUUID".into(), PlistValue::String(MAIN_DISPLAY_UUID.into())),
        ("hidDescriptor".into(), PlistValue::Data(descriptor)),
    ])
}

fn view_area_entry(width: u32, height: u32, split_enabled: bool) -> PlistValue {
    let mut entries = vec![
        ("widthPixels".into(), PlistValue::Uint(u64::from(width))),
        ("heightPixels".into(), PlistValue::Uint(u64::from(height))),
        ("originXPixels".into(), PlistValue::Uint(0)),
        ("originYPixels".into(), PlistValue::Uint(0)),
        (
            "safeArea".into(),
            PlistValue::Dict(vec![
                ("widthPixels".into(), PlistValue::Uint(u64::from(width))),
                ("heightPixels".into(), PlistValue::Uint(u64::from(height))),
                ("originXPixels".into(), PlistValue::Uint(0)),
                ("originYPixels".into(), PlistValue::Uint(0)),
                ("drawUIOutsideSafeArea".into(), PlistValue::Bool(true)),
            ]),
        ),
    ];
    if split_enabled {
        entries.push(("viewAreaStatusBarEdge".into(), PlistValue::Uint(2)));
    }
    PlistValue::Dict(entries)
}

fn resource_mode(resource_id: u64) -> PlistValue {
    PlistValue::Dict(vec![
        ("resourceID".into(), PlistValue::Uint(resource_id)),
        ("transferType".into(), PlistValue::Uint(1)),
        ("transferPriority".into(), PlistValue::Uint(100)),
        ("takeConstraint".into(), PlistValue::Uint(100)),
        ("borrowConstraint".into(), PlistValue::Uint(100)),
        ("unborrowConstraint".into(), PlistValue::Uint(100)),
    ])
}

pub fn build_enhanced_airplay_info_bplist(spec: &EnhancedCarPlayDisplaySpec) -> Bytes {
    let has_split = spec.split_width > 0
        && spec.split_height > 0
        && spec.split_width <= spec.width
        && spec.split_height <= spec.height
        && (spec.split_width < spec.width || spec.split_height < spec.height);

    let mut areas = vec![view_area_entry(spec.width, spec.height, has_split)];
    if has_split {
        areas.push(view_area_entry(spec.split_width, spec.split_height, true));
    }

    let initial_idx = match spec.initial_layout {
        HeadunitViewportLayout::RightSplit if has_split => 1u64,
        _ => 0u64,
    };

    let mut display_entries = vec![
        ("uuid".into(), PlistValue::String(MAIN_DISPLAY_UUID.into())),
        ("type".into(), PlistValue::Uint(110)),
        ("maxFPS".into(), PlistValue::Uint(u64::from(spec.fps))),
        ("widthPixels".into(), PlistValue::Uint(u64::from(spec.width))),
        ("heightPixels".into(), PlistValue::Uint(u64::from(spec.height))),
        ("widthPhysical".into(), PlistValue::Uint(u64::from(spec.width_mm))),
        ("heightPhysical".into(), PlistValue::Uint(u64::from(spec.height_mm))),
        ("features".into(), PlistValue::Uint(0x08)),
        ("primaryInputDevice".into(), PlistValue::Bool(true)),
        ("viewAreas".into(), PlistValue::Array(areas)),
        ("initialViewArea".into(), PlistValue::Uint(initial_idx)),
    ];
    if has_split {
        display_entries.push(("viewAreaTransitionControl".into(), PlistValue::Bool(true)));
        display_entries.push((
            "adjacentViewAreas".into(),
            PlistValue::Array(vec![PlistValue::Uint(1 - initial_idx)]),
        ));
    }

    let hid_devices = PlistValue::Array(vec![
        hid_device_entry("2a2a2a2a", "EVUI Touchscreen", multitouch_hid_descriptor(spec.width, spec.height)),
        hid_device_entry("2a2a2a2c", "EVUI Media", media_hid_descriptor()),
        hid_device_entry("2a2a2a2d", "EVUI Telephony", telephony_hid_descriptor()),
    ]);

    let modes = PlistValue::Dict(vec![
        ("resources".into(), PlistValue::Array(vec![resource_mode(1), resource_mode(2)])),
        (
            "appStates".into(),
            PlistValue::Array(vec![
                PlistValue::Dict(vec![
                    ("appStateID".into(), PlistValue::Uint(2)),
                    ("state".into(), PlistValue::Bool(false)),
                ]),
                PlistValue::Dict(vec![
                    ("appStateID".into(), PlistValue::Uint(1)),
                    ("speechMode".into(), PlistValue::Int(-1)),
                ]),
                PlistValue::Dict(vec![
                    ("appStateID".into(), PlistValue::Uint(3)),
                    ("state".into(), PlistValue::Bool(false)),
                ]),
            ]),
        ),
    ]);

    let mut root = vec![
        ("sourceVersion".into(), PlistValue::String(SOURCE_VERSION.into())),
        ("srcvers".into(), PlistValue::String(SOURCE_VERSION.into())),
        ("protovers".into(), PlistValue::String(PROTO_VERSION.into())),
        ("features".into(), PlistValue::Uint(spec.features)),
        ("statusFlags".into(), PlistValue::Uint(4)),
        ("model".into(), PlistValue::String("EVUITesla1,1".into())),
        ("manufacturer".into(), PlistValue::String("EVUI".into())),
        ("name".into(), PlistValue::String(spec.name.clone())),
        ("deviceID".into(), PlistValue::String(spec.device_id.clone())),
        ("pi".into(), PlistValue::String(spec.pi.clone())),
        ("rightHandDrive".into(), PlistValue::Bool(spec.right_hand_drive)),
        ("keepAliveLowPower".into(), PlistValue::Bool(false)),
        ("keepAliveSendStatsAsBody".into(), PlistValue::Bool(false)),
        (
            "extendedFeatures".into(),
            PlistValue::Array(vec![
                PlistValue::String("vocoderInfo".into()),
                PlistValue::String("enhancedRequestCarUI".into()),
            ]),
        ),
        ("modes".into(), modes),
        ("displays".into(), PlistValue::Array(vec![PlistValue::Dict(display_entries)])),
        ("hidDevices".into(), hid_devices),
    ];

    if !spec.bluetooth_audio_passthrough {
        let pcm48: u64 = 0x3FC | 0xC000;
        let pcm_mono48: u64 = 0x154 | 0x4000;
        let opus: u64 = 0x7000_0000;
        let aac48: u64 = 0x0080_0000;

        let mk_audio_fmt = |stream_type: u64, audio_type: &str, out_fmt: u64, in_fmt: u64| -> PlistValue {
            let mut d = vec![
                ("type".into(), PlistValue::Uint(stream_type)),
                ("audioType".into(), PlistValue::String(audio_type.into())),
                ("audioOutputFormats".into(), PlistValue::Uint(out_fmt)),
            ];
            if spec.supports_microphone && in_fmt != 0 {
                d.push(("audioInputFormats".into(), PlistValue::Uint(in_fmt)));
            }
            PlistValue::Dict(d)
        };
        let mk_latency = |stream_type: u64, audio_type: &str| -> PlistValue {
            PlistValue::Dict(vec![
                ("type".into(), PlistValue::Uint(stream_type)),
                ("audioType".into(), PlistValue::String(audio_type.into())),
                ("inputLatencyMicros".into(), PlistValue::Uint(0)),
                ("outputLatencyMicros".into(), PlistValue::Uint(0)),
            ])
        };

        root.push((
            "audioFormats".into(),
            PlistValue::Array(vec![
                mk_audio_fmt(100, "compatibility", pcm48, pcm_mono48),
                mk_audio_fmt(101, "compatibility", pcm48, 0),
                mk_audio_fmt(100, "default", pcm48 | opus, pcm_mono48 | opus),
                mk_audio_fmt(100, "alert", pcm48 | opus, 0),
                mk_audio_fmt(100, "media", pcm48, 0),
                mk_audio_fmt(100, "telephony", pcm_mono48 | opus, pcm_mono48 | opus),
                mk_audio_fmt(100, "speechRecognition", pcm_mono48 | opus, pcm_mono48 | opus),
                mk_audio_fmt(101, "default", pcm48 | opus, 0),
                mk_audio_fmt(102, "media", aac48, 0),
            ]),
        ));
        root.push((
            "audioLatencies".into(),
            PlistValue::Array(vec![
                mk_latency(100, "default"),
                mk_latency(100, "media"),
                mk_latency(100, "telephony"),
                mk_latency(100, "speechRecognition"),
                mk_latency(100, "alert"),
                mk_latency(101, "default"),
                mk_latency(102, "default"),
            ]),
        ));
    }

    if let Some(pk_hex) = &spec.pk_hex {
        root.push(("pk".into(), PlistValue::String(pk_hex.clone())));
    }
    if spec.supports_hevc {
        root.push(("hevcInfo".into(), PlistValue::Dict(vec![])));
    }
    if let Some(bt) = &spec.bt_mac
        && !bt.is_empty()
    {
        root.push(("bluetoothIDs".into(), PlistValue::Array(vec![PlistValue::String(bt.clone())])));
    }
    if spec.parked_video_enabled {
        root.push((
            "videoPlaybackInfo".into(),
            PlistValue::Dict(vec![("supportsAirPlayVideo".into(), PlistValue::Bool(true))]),
        ));
    }

    encode_bplist(&PlistValue::Dict(root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bplist::decode_bplist;
    use crate::tlv8::{decode_tlv8, encode_tlv8};

    #[test]
    fn airplay_info_bplist_encodes_hid_modes_and_dual_view_areas() {
        let mut spec = EnhancedCarPlayDisplaySpec::default();
        spec.pk_hex = Some("01".repeat(32));
        spec.bt_mac = Some("AA:BB:CC:DD:EE:FF".into());
        spec.parked_video_enabled = true;
        let encoded = build_enhanced_airplay_info_bplist(&spec);
        assert!(encoded.starts_with(b"bplist00"));

        let PlistValue::Dict(entries) = decode_bplist(&encoded).unwrap() else {
            panic!("expected root dict");
        };
        assert!(entries.iter().any(|(k, _)| k == "hidDevices"));
        assert!(entries.iter().any(|(k, _)| k == "modes"));
        assert!(entries.iter().any(|(k, _)| k == "hevcInfo"));
        assert!(entries.iter().any(|(k, _)| k == "bluetoothIDs"));
        // Default bluetooth_audio_passthrough omits audioFormats so iPhone stays on Tesla BT audio.
        assert!(!entries.iter().any(|(k, _)| k == "audioFormats"));

        spec.bluetooth_audio_passthrough = false;
        let PlistValue::Dict(entries2) = decode_bplist(&build_enhanced_airplay_info_bplist(&spec)).unwrap() else {
            panic!("expected root dict");
        };
        assert!(entries2.iter().any(|(k, _)| k == "audioFormats"));
        assert!(entries2.iter().any(|(k, _)| k == "audioLatencies"));
    }

    #[test]
    fn tlv8_fragments_and_reassembles_large_certificate() {
        let big_cert = vec![0xAB; 610];
        let wire = encode_tlv8(&[(0x09, &big_cert), (0x01, &[0x03])]);
        let parsed = decode_tlv8(&wire).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, 0x09);
        assert_eq!(parsed[0].1, big_cert);
        assert_eq!(parsed[1], (0x01, vec![0x03]));
    }

    #[test]
    fn formats_features_txt_like_bonjour() {
        assert_eq!(format_features_txt(CARPLAY_FEATURES), "0x5653aee2,0x61");
    }
}
