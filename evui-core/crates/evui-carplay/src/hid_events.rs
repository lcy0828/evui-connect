//! CarPlay Reverse Event Channel (`eventPort`) HID Multi-Touch, Media/Telephony Keys, Siri,
//! Night-Mode, Force-Keyframe, and Zero-Reconnect `updateViewArea` (`1920x1040` <-> `1180x1040`) encoder.

use bytes::{BufMut, Bytes, BytesMut};
use evui_media_bus::{HeadunitViewportLayout, NormalizedTouch, SemanticKey, TouchPhase};

use crate::airplay_info::MAIN_DISPLAY_UUID;
use crate::bplist::{PlistValue, encode_bplist};

#[derive(Clone, Copy, Debug, Default)]
struct ContactSlot {
    active: bool,
    x: u16,
    y: u16,
}

/// Tracks up to 2 concurrent touch contacts and serializes CarPlay 12-byte 2-finger HID reports
/// matching `multitouch_hid_descriptor` (`[slot:u8, down:u8, x:u16_le, y:u16_le]` x 2).
#[derive(Debug)]
pub struct CarPlayTouchTracker {
    slots: [ContactSlot; 2],
    active_width: u16,
    active_height: u16,
}

impl Default for CarPlayTouchTracker {
    fn default() -> Self {
        Self::new(1920, 1040)
    }
}

impl CarPlayTouchTracker {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            slots: [ContactSlot::default(); 2],
            active_width: width.max(1),
            active_height: height.max(1),
        }
    }

    pub fn set_viewport(&mut self, width: u16, height: u16) {
        self.active_width = width.max(1);
        self.active_height = height.max(1);
        self.slots = [ContactSlot::default(); 2];
    }

    /// Update contact state and build a 12-byte 2-finger HID Digitizer report.
    pub fn apply_touch(&mut self, touch: NormalizedTouch) -> [u8; 12] {
        let idx = usize::from(touch.pointer_id.min(1));
        let px = (touch.x.clamp(0.0, 1.0) * f32::from(self.active_width)).round().min(f32::from(self.active_width)) as u16;
        let py = (touch.y.clamp(0.0, 1.0) * f32::from(self.active_height)).round().min(f32::from(self.active_height)) as u16;

        match touch.phase {
            TouchPhase::Down | TouchPhase::Move => {
                self.slots[idx] = ContactSlot {
                    active: true,
                    x: px,
                    y: py,
                };
            }
            TouchPhase::Up | TouchPhase::Cancel => {
                self.slots[idx].active = false;
                self.slots[idx].x = px;
                self.slots[idx].y = py;
            }
        }

        let mut report = [0u8; 12];
        for (i, slot) in self.slots.iter().enumerate() {
            let base = i * 6;
            report[base] = i as u8;
            report[base + 1] = u8::from(slot.active);
            report[base + 2..base + 4].copy_from_slice(&slot.x.to_le_bytes());
            report[base + 4..base + 6].copy_from_slice(&slot.y.to_le_bytes());
        }
        report
    }
}

/// Format an RTSP `/command` request sent over CarPlay's encrypted reverse `eventPort`.
pub fn wrap_event_rtsp_command(cseq: u64, command: &PlistValue) -> Bytes {
    let bplist_body = encode_bplist(command);
    let header = format!(
        "POST /command RTSP/1.0\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\nCSeq: {cseq}\r\n\r\n",
        bplist_body.len()
    );
    let mut out = BytesMut::with_capacity(header.len() + bplist_body.len());
    out.put_slice(header.as_bytes());
    out.put_slice(&bplist_body);
    out.freeze()
}

pub fn build_hid_touch_command(hid_report_12b: &[u8; 12]) -> PlistValue {
    PlistValue::Dict(vec![
        ("type".into(), PlistValue::String("hidSendReport".into())),
        ("uuid".into(), PlistValue::String("2a2a2a2a".into())),
        ("hidReport".into(), PlistValue::Data(hid_report_12b.to_vec())),
    ])
}

pub fn build_view_area_command(layout: HeadunitViewportLayout) -> Option<PlistValue> {
    let index = match layout {
        HeadunitViewportLayout::FullWidth => 0u64,
        HeadunitViewportLayout::RightSplit => 1u64,
        HeadunitViewportLayout::SideCluster => 2u64,
        HeadunitViewportLayout::Hidden => return None,
    };
    let adjacent: Vec<PlistValue> = [0u64, 1u64, 2u64]
        .into_iter()
        .filter(|&i| i != index)
        .map(PlistValue::Uint)
        .collect();
    Some(PlistValue::Dict(vec![
        ("type".into(), PlistValue::String("updateViewArea".into())),
        (
            "params".into(),
            PlistValue::Dict(vec![
                ("uuid".into(), PlistValue::String(MAIN_DISPLAY_UUID.into())),
                ("viewAreaIndex".into(), PlistValue::Uint(index)),
                ("animationDurationMillis".into(), PlistValue::Uint(10)),
                ("adjacentViewAreas".into(), PlistValue::Array(adjacent)),
            ]),
        ),
    ]))
}

pub fn build_night_mode_command(dark_mode: bool) -> PlistValue {
    PlistValue::Dict(vec![
        ("type".into(), PlistValue::String("setNightMode".into())),
        (
            "params".into(),
            PlistValue::Dict(vec![("nightMode".into(), PlistValue::Bool(dark_mode))]),
        ),
    ])
}

pub fn build_force_keyframe_command() -> PlistValue {
    PlistValue::Dict(vec![("type".into(), PlistValue::String("forceKeyFrame".into()))])
}

/// Build press + release commands for a semantic steering-wheel / cockpit key.
pub fn build_semantic_key_commands(key: SemanticKey) -> Vec<PlistValue> {
    if key == SemanticKey::VoiceLongAssistant {
        return vec![
            PlistValue::Dict(vec![
                ("type".into(), PlistValue::String("requestSiri".into())),
                ("params".into(), PlistValue::Dict(vec![("siriAction".into(), PlistValue::Uint(2))])),
            ]),
            PlistValue::Dict(vec![
                ("type".into(), PlistValue::String("requestSiri".into())),
                ("params".into(), PlistValue::Dict(vec![("siriAction".into(), PlistValue::Uint(3))])),
            ]),
        ];
    }

    let (uuid, idx) = match key {
        SemanticKey::MediaPlay => ("2a2a2a2c", 1u8),
        SemanticKey::MediaPause => ("2a2a2a2c", 2u8),
        SemanticKey::MediaPlayPause => ("2a2a2a2c", 3u8),
        SemanticKey::MediaNext => ("2a2a2a2c", 4u8),
        SemanticKey::MediaPrevious => ("2a2a2a2c", 5u8),
        SemanticKey::CallAccept => ("2a2a2a2d", 1u8),
        SemanticKey::CallReject => ("2a2a2a2d", 3u8),
        SemanticKey::Home | SemanticKey::Back | SemanticKey::VoiceShortNative | SemanticKey::VoiceLongAssistant => {
            return Vec::new();
        }
    };

    vec![
        PlistValue::Dict(vec![
            ("type".into(), PlistValue::String("hidSendReport".into())),
            ("uuid".into(), PlistValue::String(uuid.into())),
            ("hidReport".into(), PlistValue::Data(vec![idx])),
        ]),
        PlistValue::Dict(vec![
            ("type".into(), PlistValue::String("hidSendReport".into())),
            ("uuid".into(), PlistValue::String(uuid.into())),
            ("hidReport".into(), PlistValue::Data(vec![0])),
        ]),
    ]
}

// Convenience wrappers retaining concise API
pub fn encode_hid_touch_event(cseq: u64, hid_report_12b: &[u8; 12]) -> Bytes {
    wrap_event_rtsp_command(cseq, &build_hid_touch_command(hid_report_12b))
}

pub fn encode_view_area_transition_event(cseq: u64, layout: HeadunitViewportLayout) -> Option<Bytes> {
    build_view_area_command(layout).map(|c| wrap_event_rtsp_command(cseq, &c))
}

pub fn encode_night_mode_event(cseq: u64, dark_mode: bool) -> Bytes {
    wrap_event_rtsp_command(cseq, &build_night_mode_command(dark_mode))
}

pub fn encode_force_keyframe_event(cseq: u64) -> Bytes {
    wrap_event_rtsp_command(cseq, &build_force_keyframe_command())
}
