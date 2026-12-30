//! Zero-jitter binary Unix Domain Socket IPC wire format between `evui-tesla-daemon` (Rust)
//! and `evui-tesla-presenter` / `libEvuiQtCarView.so` (C/C++20).
//!
//! Framing: `[magic:u32 = 0x45565549 ("EVUI"), kind:u8, flags:u8, reserved:u16, payload_len:u32]` (12-byte BE header).

use bytes::{BufMut, Bytes, BytesMut};
use evui_media_bus::{
    AudioChannelRole, AudioCodecKind, AudioFrame, EncodedVideoFrame, HeadunitViewportLayout,
    MicCaptureRequest, MicFrame, NormalizedTouch, SemanticKey, TouchPhase, VehicleGear,
    VehicleStateSnapshot, VideoCodecKind, VideoStreamConfig,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const IPC_MAGIC: u32 = 0x4556_5549; // "EVUI"
pub const IPC_HEADER_BYTES: usize = 12;

pub const IPC_MSG_VIDEO_CONFIG: u8 = 0x01;
pub const IPC_MSG_VIDEO_FRAME: u8 = 0x02;
pub const IPC_MSG_AUDIO_FRAME: u8 = 0x03;

/// Full-window or floating-overlay bitmap drawn by the daemon (premultiplied BGRA).
pub const IPC_MSG_UI_SURFACE: u8 = 0x20;
/// Where the window belongs: 0 = hidden, 1 = right split, 2 = full width, 3 = tab at the right edge, followed by its
/// width, height and the screen row of its centre (u16 each). Until this arrives the presenter stays hidden.
/// For the presenter 1 and 2 come with the colour for what the picture leaves free (r, g, b), and with the screen row the
/// grip is centred on (u16). The flag `STILL` says that the phone does not answer and the picture is an old one.
pub const IPC_MSG_LAYOUT: u8 = 0x21;
/// Daemon to presenter audio/microphone lifecycle control:
/// `[action:u8]` where `0 = stop all audio playback`, `1 = start cabin mic capture [rate:u32, spf:u16, opus:u8]`,
/// `2 = stop cabin mic capture`.
pub const IPC_MSG_AUDIO_CONTROL: u8 = 0x22;
const STILL: u8 = 1;
const RHD: u8 = 2;

/// First message of every client: 1 = presenter (receives media and UI), 2 = QtCar plugin (control only).
pub const IPC_MSG_HELLO: u8 = 0x10;
pub const IPC_MSG_TOUCH_EVENT: u8 = 0x11;
pub const IPC_MSG_KEY_EVENT: u8 = 0x12;
pub const IPC_MSG_VEHICLE_STATE: u8 = 0x13;
pub const IPC_MSG_REQUEST_KEYFRAME: u8 = 0x14;
pub const IPC_MSG_UI_TAP: u8 = 0x15;
pub const IPC_MSG_WINDOW_SIZE: u8 = 0x16;
/// The grip or the tab was dragged sideways: 0 = left (bigger), 1 = right (smaller).
pub const IPC_MSG_UI_PULL: u8 = 0x17;
/// The grip or the tab was moved along the edge: the screen row of its centre (u16). Both keep to the same row.
pub const IPC_MSG_TAB_MOVED: u8 = 0x18;

/// A finger on the keyboard: phase (0 = down, 2 = up), pointer slot, x and y (u16 each). Reported apart from taps because
/// a key answers when it is pressed, and backspace repeats while it is held.
pub const IPC_MSG_KEYBOARD_TOUCH: u8 = 0x19;

/// One video frame is done: 1 = it was shown, 0 = a newer one was already waiting. One per frame, in order.
pub const IPC_MSG_VIDEO_DONE: u8 = 0x1A;
/// Presenter to daemon, one byte: whether the picture is that of a phone held upright.
pub const IPC_MSG_UPRIGHT: u8 = 0x1B;
/// Presenter to daemon cabin microphone frame: `[samples:u16 BE, opus:u8, reserved:u8, payload...]`.
pub const IPC_MSG_MIC_FRAME: u8 = 0x1C;

pub const SURFACE_FULL: u8 = 0;
/// Notes, at the top right. Over a picture that stands still, in the middle of it.
pub const SURFACE_OVERLAY: u8 = 1;
pub const SURFACE_KEYBOARD: u8 = 2;
/// The grip and what comes out of it, at the left edge of the picture.
pub const SURFACE_EDGE: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcRole {
    Presenter,
    VehiclePlugin,
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid IPC frame: {0}")]
    InvalidFrame(&'static str),
}

#[derive(Clone, Debug)]
pub enum PresenterInboundEvent {
    Hello(IpcRole),
    UiTap { surface: u8, x: u16, y: u16 },
    WindowSize { width: u16, height: u16 },
    UiPull { smaller: bool },
    TabMoved { y: u16 },
    KeyboardTouch { down: bool, slot: u8, x: u16, y: u16 },
    Touch(NormalizedTouch),
    Key(SemanticKey),
    VehicleState(VehicleStateSnapshot),
    RequestKeyFrame,
    VideoDone { shown: bool },
    Upright(bool),
    MicFrame(MicFrame),
}

pub fn encode_video_config_ipc(cfg: &VideoStreamConfig) -> Bytes {
    let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + 8);
    buf.put_u32(IPC_MAGIC);
    buf.put_u8(IPC_MSG_VIDEO_CONFIG);
    buf.put_u8(match cfg.codec {
        VideoCodecKind::H264 => 0,
        VideoCodecKind::Hevc => 1,
    });
    buf.put_u16(0);
    buf.put_u32(8);
    buf.put_u16(cfg.width as u16);
    buf.put_u16(cfg.height as u16);
    buf.put_u16(cfg.fps as u16);
    buf.put_u16(u16::from(cfg.mirrored));
    buf.freeze()
}

pub fn encode_video_frame_ipc(frame: &EncodedVideoFrame) -> Bytes {
    let body_len = 12 + frame.annex_b.len();
    let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + body_len);
    let mut flags = u8::from(frame.key_frame);
    if frame.codec == VideoCodecKind::Hevc {
        flags |= 0x02;
    }
    buf.put_u32(IPC_MAGIC);
    buf.put_u8(IPC_MSG_VIDEO_FRAME);
    buf.put_u8(flags);
    buf.put_u16(0);
    buf.put_u32(body_len as u32);
    buf.put_u32(frame.sequence);
    buf.put_u64(frame.timestamp_us);
    buf.put_slice(&frame.annex_b);
    buf.freeze()
}

pub fn encode_audio_frame_ipc(frame: &AudioFrame) -> Bytes {
    let body_len = 8 + frame.payload.len();
    let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + body_len);
    let codec_bits: u8 = match frame.codec {
        AudioCodecKind::PcmS16Le => 0,
        AudioCodecKind::PcmS16Be => 1,
        AudioCodecKind::AacLc => 2,
        AudioCodecKind::Opus => 3,
    };
    let role_bits: u8 = match frame.role {
        AudioChannelRole::Media => 0,
        AudioChannelRole::NavigationTts => 1,
        AudioChannelRole::VoicePrompt => 2,
        AudioChannelRole::Telephony => 3,
    };
    let flags = (codec_bits << 4) | (role_bits << 2) | (frame.channels & 0x03);
    buf.put_u32(IPC_MAGIC);
    buf.put_u8(IPC_MSG_AUDIO_FRAME);
    buf.put_u8(flags);
    buf.put_u16(0);
    buf.put_u32(body_len as u32);
    buf.put_u32(frame.sample_rate);
    buf.put_u32(frame.sequence);
    buf.put_slice(&frame.payload);
    buf.freeze()
}

pub fn encode_audio_stop_ipc() -> Bytes {
    let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + 1);
    buf.put_u32(IPC_MAGIC);
    buf.put_u8(IPC_MSG_AUDIO_CONTROL);
    buf.put_u8(0);
    buf.put_u16(0);
    buf.put_u32(1);
    buf.put_u8(0);
    buf.freeze()
}

pub fn encode_audio_duck_ipc(gain_pct: u8, ramp_ms: u16) -> Bytes {
    let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + 4);
    buf.put_u32(IPC_MAGIC);
    buf.put_u8(IPC_MSG_AUDIO_CONTROL);
    buf.put_u8(3);
    buf.put_u16(0);
    buf.put_u32(4);
    buf.put_u8(3);
    buf.put_u8(gain_pct.clamp(5, 100));
    buf.put_u16(ramp_ms);
    buf.freeze()
}

pub fn encode_audio_flush_ipc() -> Bytes {
    let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + 1);
    buf.put_u32(IPC_MAGIC);
    buf.put_u8(IPC_MSG_AUDIO_CONTROL);
    buf.put_u8(4);
    buf.put_u16(0);
    buf.put_u32(1);
    buf.put_u8(4);
    buf.freeze()
}

pub fn encode_mic_control_ipc(req: Option<MicCaptureRequest>) -> Bytes {
    match req {
        Some(r) => {
            let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + 8);
            buf.put_u32(IPC_MAGIC);
            buf.put_u8(IPC_MSG_AUDIO_CONTROL);
            buf.put_u8(1);
            buf.put_u16(0);
            buf.put_u32(8);
            buf.put_u8(1);
            buf.put_u32(r.sample_rate);
            buf.put_u16(r.samples_per_frame);
            buf.put_u8(u8::from(r.opus));
            buf.freeze()
        }
        None => {
            let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + 1);
            buf.put_u32(IPC_MAGIC);
            buf.put_u8(IPC_MSG_AUDIO_CONTROL);
            buf.put_u8(2);
            buf.put_u16(0);
            buf.put_u32(1);
            buf.put_u8(2);
            buf.freeze()
        }
    }
}

/// `pixels` is premultiplied BGRA, row by row without padding. An empty slice hides the surface.
pub fn encode_ui_surface_ipc(surface: u8, width: u16, height: u16, pixels: &[u8]) -> Bytes {
    debug_assert!(pixels.is_empty() || pixels.len() == usize::from(width) * usize::from(height) * 4);
    let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + 4 + pixels.len());
    buf.put_u32(IPC_MAGIC);
    buf.put_u8(IPC_MSG_UI_SURFACE);
    buf.put_u8(surface);
    buf.put_u16(0);
    buf.put_u32(4 + pixels.len() as u32);
    buf.put_u16(width);
    buf.put_u16(height);
    buf.put_slice(pixels);
    buf.freeze()
}

pub fn encode_layout_ipc(layout: HeadunitViewportLayout) -> Bytes {
    encode_place_ipc(0, &[layout_code(layout)])
}

fn layout_code(layout: HeadunitViewportLayout) -> u8 {
    match layout {
        HeadunitViewportLayout::Hidden => 0,
        HeadunitViewportLayout::RightSplit => 1,
        HeadunitViewportLayout::FullWidth => 2,
        HeadunitViewportLayout::SideCluster => 4,
    }
}

/// For the presenter: like the layout, or a tab of this size while the driver has put the projection away. The grip or
/// the tab is centred on row `y`.
#[cfg(test)]
pub fn encode_window_ipc(layout: HeadunitViewportLayout, tab: Option<(u16, u16)>, y: u16, [r, g, b]: [u8; 3], still: bool) -> Bytes {
    encode_window_ipc_rhd(layout, tab, y, [r, g, b], still, false)
}

/// Same as [`encode_window_ipc`] with explicit right-hand-drive mirroring flag for [`HeadunitViewportLayout::SideCluster`].
pub fn encode_window_ipc_rhd(
    layout: HeadunitViewportLayout,
    tab: Option<(u16, u16)>,
    y: u16,
    [r, g, b]: [u8; 3],
    still: bool,
    rhd: bool,
) -> Bytes {
    let [y0, y1] = y.to_be_bytes();
    let mut flags = 0u8;
    if still {
        flags |= STILL;
    }
    if rhd && layout == HeadunitViewportLayout::SideCluster {
        flags |= RHD;
    }
    match tab {
        _ if layout == HeadunitViewportLayout::Hidden => encode_layout_ipc(layout),
        Some((w, h)) => {
            let ([w0, w1], [h0, h1]) = (w.to_be_bytes(), h.to_be_bytes());
            encode_place_ipc(0, &[3, w0, w1, h0, h1, y0, y1])
        }
        None => encode_place_ipc(flags, &[layout_code(layout), r, g, b, y0, y1]),
    }
}

fn encode_place_ipc(flags: u8, body: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(IPC_HEADER_BYTES + body.len());
    buf.put_u32(IPC_MAGIC);
    buf.put_u8(IPC_MSG_LAYOUT);
    buf.put_u8(flags);
    buf.put_u16(0);
    buf.put_u32(body.len() as u32);
    buf.put_slice(body);
    buf.freeze()
}

pub async fn write_ipc_raw<W: AsyncWrite + Unpin>(w: &mut W, packet: &[u8]) -> Result<(), IpcError> {
    w.write_all(packet).await?;
    Ok(())
}

pub async fn read_presenter_event<R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<PresenterInboundEvent, IpcError> {
    let mut hdr = [0u8; IPC_HEADER_BYTES];
    r.read_exact(&mut hdr).await?;
    let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    if magic != IPC_MAGIC {
        return Err(IpcError::InvalidFrame("bad IPC magic"));
    }
    let kind = hdr[4];
    let flags = hdr[5];
    let len = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    let max_len = if kind == IPC_MSG_MIC_FRAME { 8192 } else { 1024 };
    if len > max_len {
        return Err(IpcError::InvalidFrame("inbound control event too large"));
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut body).await?;
    }

    let be16 = |at: usize| u16::from_be_bytes([body[at], body[at + 1]]);
    match kind {
        IPC_MSG_HELLO => match body.first() {
            Some(1) => Ok(PresenterInboundEvent::Hello(IpcRole::Presenter)),
            Some(2) => Ok(PresenterInboundEvent::Hello(IpcRole::VehiclePlugin)),
            _ => Err(IpcError::InvalidFrame("unknown client role")),
        },
        IPC_MSG_UI_TAP if body.len() == 5 => {
            Ok(PresenterInboundEvent::UiTap { surface: body[0], x: be16(1), y: be16(3) })
        }
        IPC_MSG_WINDOW_SIZE if body.len() == 4 => {
            Ok(PresenterInboundEvent::WindowSize { width: be16(0), height: be16(2) })
        }
        IPC_MSG_UI_PULL if body.len() == 1 => Ok(PresenterInboundEvent::UiPull { smaller: body[0] == 1 }),
        IPC_MSG_TAB_MOVED if body.len() == 2 => Ok(PresenterInboundEvent::TabMoved { y: be16(0) }),
        IPC_MSG_KEYBOARD_TOUCH if body.len() == 6 => {
            Ok(PresenterInboundEvent::KeyboardTouch { down: body[0] == 0, slot: body[1], x: be16(2), y: be16(4) })
        }
        IPC_MSG_TOUCH_EVENT => {
            if body.len() != 18 {
                return Err(IpcError::InvalidFrame("touch body must be 18 bytes"));
            }
            let phase = match body[0] {
                0 => TouchPhase::Down,
                1 => TouchPhase::Move,
                2 => TouchPhase::Up,
                _ => TouchPhase::Cancel,
            };
            let pointer_id = body[1];
            let x = f32::from_be_bytes([body[2], body[3], body[4], body[5]]).clamp(0.0, 1.0);
            let y = f32::from_be_bytes([body[6], body[7], body[8], body[9]]).clamp(0.0, 1.0);
            let timestamp_ms = u64::from_be_bytes(body[10..18].try_into().unwrap());
            Ok(PresenterInboundEvent::Touch(NormalizedTouch {
                phase,
                pointer_id,
                x,
                y,
                timestamp_ms,
            }))
        }
        IPC_MSG_KEY_EVENT => {
            let code = body.first().copied().unwrap_or(flags);
            let key = match code {
                1 => SemanticKey::Home,
                2 => SemanticKey::Back,
                3 => SemanticKey::MediaPlayPause,
                4 => SemanticKey::MediaNext,
                5 => SemanticKey::MediaPrevious,
                6 => SemanticKey::CallAccept,
                7 => SemanticKey::CallReject,
                8 => SemanticKey::VoiceLongAssistant,
                _ => SemanticKey::VoiceShortNative,
            };
            Ok(PresenterInboundEvent::Key(key))
        }
        IPC_MSG_VEHICLE_STATE => {
            if body.len() < 3 {
                return Err(IpcError::InvalidFrame("vehicle state body must be >= 3 bytes"));
            }
            let gear = match body[0] {
                1 => VehicleGear::Park,
                2 => VehicleGear::Reverse,
                3 => VehicleGear::Neutral,
                4 => VehicleGear::Drive,
                _ => VehicleGear::Unknown,
            };
            let layout = match body[1] {
                1 => HeadunitViewportLayout::RightSplit,
                2 => HeadunitViewportLayout::FullWidth,
                4 => HeadunitViewportLayout::SideCluster,
                _ => HeadunitViewportLayout::Hidden,
            };
            let bits = body[2];
            Ok(PresenterInboundEvent::VehicleState(VehicleStateSnapshot {
                gear,
                layout,
                dark_mode: (bits & 0x01) != 0,
                blind_spot_camera_showing: (bits & 0x02) != 0,
                park_assist_active: (bits & 0x04) != 0,
                driver_alert_active: (bits & 0x08) != 0,
            }))
        }
        IPC_MSG_REQUEST_KEYFRAME => Ok(PresenterInboundEvent::RequestKeyFrame),
        IPC_MSG_UPRIGHT => Ok(PresenterInboundEvent::Upright(body.first() == Some(&1))),
        IPC_MSG_VIDEO_DONE => Ok(PresenterInboundEvent::VideoDone { shown: body.first() == Some(&1) }),
        IPC_MSG_MIC_FRAME if body.len() >= 4 => Ok(PresenterInboundEvent::MicFrame(MicFrame {
            samples: be16(0),
            opus: body[2] != 0,
            payload: Bytes::copy_from_slice(&body[4..]),
        })),
        _ => Err(IpcError::InvalidFrame("unknown presenter event type")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn decodes_vehicle_state_and_touch_events_from_presenter() {
        let mut wire = BytesMut::new();
        // VehicleState: Drive gear (4), RightSplit (1) due to park_assist (0x04) + dark_mode (0x01)
        wire.put_u32(IPC_MAGIC);
        wire.put_u8(IPC_MSG_VEHICLE_STATE);
        wire.put_u8(0);
        wire.put_u16(0);
        wire.put_u32(3);
        wire.put_slice(&[4, 1, 0x05]);

        let mut slice = &wire[..];
        let ev = read_presenter_event(&mut slice).await.unwrap();
        let PresenterInboundEvent::VehicleState(vs) = ev else {
            panic!("expected VehicleState");
        };
        assert_eq!(vs.gear, VehicleGear::Drive);
        assert_eq!(vs.layout, HeadunitViewportLayout::RightSplit);
        assert!(vs.dark_mode);
        assert!(vs.park_assist_active);
        assert!(vs.requires_cluster_visibility());
    }

    #[tokio::test]
    async fn encodes_audio_codec_role_and_decodes_mic_frames() {
        let frame = AudioFrame {
            protocol: evui_media_bus::ProtocolKind::CarPlay,
            role: AudioChannelRole::NavigationTts,
            codec: AudioCodecKind::Opus,
            sample_rate: 48_000,
            channels: 1,
            sequence: 42,
            timestamp_us: 0,
            payload: Bytes::from_static(b"opus"),
        };
        let encoded = encode_audio_frame_ipc(&frame);
        // flags = (Opus=3 << 4) | (NavigationTts=1 << 2) | (ch=1) = 0x35
        assert_eq!(encoded[4], IPC_MSG_AUDIO_FRAME);
        assert_eq!(encoded[5], 0x35);

        let mic_start = encode_mic_control_ipc(Some(MicCaptureRequest {
            sample_rate: 24_000,
            samples_per_frame: 480,
            opus: true,
        }));
        assert_eq!(mic_start[4], IPC_MSG_AUDIO_CONTROL);
        assert_eq!(mic_start[12], 1);

        let duck = encode_audio_duck_ipc(25, 300);
        assert_eq!(duck[4], IPC_MSG_AUDIO_CONTROL);
        assert_eq!(&duck[12..16], &[3, 25, 0x01, 0x2C]);

        let flush = encode_audio_flush_ipc();
        assert_eq!(flush[4], IPC_MSG_AUDIO_CONTROL);
        assert_eq!(flush[12], 4);

        let mut wire = BytesMut::new();
        wire.put_u32(IPC_MAGIC);
        wire.put_u8(IPC_MSG_MIC_FRAME);
        wire.put_u8(0);
        wire.put_u16(0);
        wire.put_u32(8);
        wire.put_u16(480);
        wire.put_u8(1);
        wire.put_u8(0);
        wire.put_slice(b"siri");
        let mut slice = &wire[..];
        let PresenterInboundEvent::MicFrame(mf) = read_presenter_event(&mut slice).await.unwrap() else {
            panic!("expected MicFrame");
        };
        assert_eq!(mf.samples, 480);
        assert!(mf.opus);
        assert_eq!(&mf.payload[..], b"siri");
    }
}
