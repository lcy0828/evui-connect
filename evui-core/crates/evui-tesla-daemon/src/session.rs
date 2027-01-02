//! The single running projection session: where driver input goes, and the sink its media comes through.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

use evui_android_auto::AndroidAutoCommand;
use evui_carlife::CarLifeInputCommand;
use evui_carplay::rtsp::CarPlaySessionCommand;
use evui_media_bus::{
    AudioChannelRole, AudioFrame, AudioStreamConfig, EncodedVideoFrame, HeadunitViewportLayout,
    LinkHealth, MicCaptureRequest, MicFrame, NormalizedTouch, NowPlayingSnapshot, PhoneCallState,
    Playback, ProjectionSink, ProtocolKind, RouteGuidanceSnapshot, SemanticKey, SessionLifecycle,
    Speech, TextEditor, TouchPhase, VideoStreamConfig,
};
use evui_proto::{EvuiClientCommand, ImeCommand};
use tokio::sync::mpsc;

use crate::fanout::{Fanout, PacketKind};
use crate::ipc::{encode_audio_frame_ipc, encode_video_config_ipc, encode_video_frame_ipc};

pub type SessionId = u64;

const KEYFRAME_MIN_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub enum SessionCommands {
    Evui(mpsc::Sender<EvuiClientCommand>),
    CarLife(mpsc::Sender<CarLifeInputCommand>),
    CarPlay(mpsc::Sender<CarPlaySessionCommand>),
    AndroidAuto(mpsc::Sender<AndroidAutoCommand>),
}

#[derive(Default)]
struct Pointers([Option<(f32, f32)>; 10]);

/// Routes input from the screen and steering wheel to whichever session is active.
#[derive(Default)]
pub struct Router {
    active: RwLock<Option<(SessionId, SessionCommands)>>,
    pointers: Mutex<Pointers>,
    last_keyframe_request: Mutex<Option<Instant>>,
}

impl Router {
    pub fn activate(&self, id: SessionId, commands: SessionCommands) {
        *self.pointers.lock().unwrap() = Pointers::default();
        *self.last_keyframe_request.lock().unwrap() = None;
        *self.active.write().unwrap() = Some((id, commands));
    }

    pub fn deactivate(&self) {
        *self.active.write().unwrap() = None;
    }

    fn is_active(&self, id: SessionId) -> bool {
        self.active.read().unwrap().as_ref().is_some_and(|(a, _)| *a == id)
    }

    fn commands(&self) -> Option<SessionCommands> {
        self.active.read().unwrap().as_ref().map(|(_, c)| c.clone())
    }

    pub fn touch(&self, t: NormalizedTouch) {
        if let Some(slot) = self.pointers.lock().unwrap().0.get_mut(usize::from(t.pointer_id)) {
            *slot = matches!(t.phase, TouchPhase::Down | TouchPhase::Move).then_some((t.x, t.y));
        }
        match self.commands() {
            Some(SessionCommands::Evui(tx)) => drop(tx.try_send(EvuiClientCommand::Touch(t))),
            Some(SessionCommands::CarLife(tx)) => drop(tx.try_send(CarLifeInputCommand::NormalizedTouch(t))),
            Some(SessionCommands::CarPlay(tx)) => drop(tx.try_send(CarPlaySessionCommand::Touch(t))),
            Some(SessionCommands::AndroidAuto(tx)) => drop(tx.try_send(AndroidAutoCommand::Touch(t))),
            None => {}
        }
    }

    /// Lifts every finger the phone still thinks is down, e.g. when the reversing camera takes the screen.
    pub fn cancel_touches(&self) {
        let held = std::mem::take(&mut *self.pointers.lock().unwrap());
        for (id, at) in held.0.into_iter().enumerate() {
            if let Some((x, y)) = at {
                self.touch(NormalizedTouch { phase: TouchPhase::Cancel, pointer_id: id as u8, x, y, timestamp_ms: 0 });
            }
        }
    }

    pub fn key(&self, key: SemanticKey) {
        match self.commands() {
            Some(SessionCommands::Evui(tx)) => {
                if let Some(code) = android_key_code(key) {
                    let _ = tx.try_send(EvuiClientCommand::AndroidKeyCode(code));
                }
            }
            Some(SessionCommands::CarLife(tx)) => drop(tx.try_send(CarLifeInputCommand::SemanticKey(key))),
            Some(SessionCommands::CarPlay(tx)) => drop(tx.try_send(CarPlaySessionCommand::Key(key))),
            Some(SessionCommands::AndroidAuto(tx)) => drop(tx.try_send(AndroidAutoCommand::Key(key))),
            None => {}
        }
    }

    /// Only EVUI phones ask for typing; the others draw their own keyboard into the picture.
    pub fn typing(&self, command: ImeCommand) {
        if let Some(SessionCommands::Evui(tx)) = self.commands() {
            let _ = tx.try_send(EvuiClientCommand::Typing(command));
        }
    }

    pub fn layout(&self, layout: HeadunitViewportLayout) {
        match self.commands() {
            Some(SessionCommands::Evui(tx)) => {
                if let Some((width, height)) = layout.dimensions() {
                    let _ = tx.try_send(EvuiClientCommand::SetViewport { width, height });
                }
            }
            Some(SessionCommands::CarPlay(tx)) => drop(tx.try_send(CarPlaySessionCommand::SetLayout(layout))),
            Some(SessionCommands::AndroidAuto(tx)) => drop(tx.try_send(AndroidAutoCommand::SetLayout(layout))),
            Some(SessionCommands::CarLife(tx)) => {
                if let Some((width, height)) = layout.dimensions() {
                    let _ = tx.try_send(CarLifeInputCommand::SetViewport {
                        width: u32::from(width),
                        height: u32::from(height),
                    });
                }
            }
            None => {}
        }
    }

    pub fn dark_mode(&self, dark: bool) {
        match self.commands() {
            Some(SessionCommands::CarPlay(tx)) => drop(tx.try_send(CarPlaySessionCommand::SetDarkMode(dark))),
            Some(SessionCommands::AndroidAuto(tx)) => drop(tx.try_send(AndroidAutoCommand::SetDarkMode(dark))),
            Some(SessionCommands::Evui(tx)) => drop(tx.try_send(EvuiClientCommand::SetDarkMode(dark))),
            Some(SessionCommands::CarLife(_)) | None => {}
        }
    }

    pub fn mic_frame(&self, frame: MicFrame) {
        match self.commands() {
            Some(SessionCommands::CarPlay(tx)) => {
                let _ = tx.try_send(CarPlaySessionCommand::MicFrame(frame));
            }
            Some(SessionCommands::AndroidAuto(tx)) => {
                let _ = tx.try_send(AndroidAutoCommand::MicFrame(frame));
            }
            _ => {}
        }
    }

    /// Encoding a keyframe costs the phone a bitrate spike, so bursts of requests collapse into one.
    pub fn request_keyframe(&self) {
        let Some(cmd) = self.commands() else { return };
        if !matches!(
            cmd,
            SessionCommands::Evui(_) | SessionCommands::CarPlay(_) | SessionCommands::AndroidAuto(_)
        ) {
            return;
        }
        let mut last = self.last_keyframe_request.lock().unwrap();
        if last.is_none_or(|t| t.elapsed() >= KEYFRAME_MIN_INTERVAL) {
            *last = Some(Instant::now());
            match cmd {
                SessionCommands::Evui(tx) => drop(tx.try_send(EvuiClientCommand::RequestKeyFrame)),
                SessionCommands::CarPlay(tx) => drop(tx.try_send(CarPlaySessionCommand::RequestKeyFrame)),
                SessionCommands::AndroidAuto(tx) => drop(tx.try_send(AndroidAutoCommand::RequestKeyFrame)),
                SessionCommands::CarLife(_) => {}
            }
        }
    }

    pub fn disconnect(&self) {
        match self.commands() {
            Some(SessionCommands::Evui(tx)) => drop(tx.try_send(EvuiClientCommand::Disconnect)),
            Some(SessionCommands::CarLife(tx)) => drop(tx.try_send(CarLifeInputCommand::Disconnect)),
            Some(SessionCommands::CarPlay(tx)) => drop(tx.try_send(CarPlaySessionCommand::Disconnect)),
            Some(SessionCommands::AndroidAuto(tx)) => drop(tx.try_send(AndroidAutoCommand::Disconnect)),
            None => {}
        }
    }
}

fn android_key_code(key: SemanticKey) -> Option<u16> {
    match key {
        SemanticKey::Home => Some(3),
        SemanticKey::Back => Some(4),
        SemanticKey::CallAccept => Some(5),
        SemanticKey::CallReject => Some(6),
        SemanticKey::MediaPlayPause => Some(85),
        SemanticKey::MediaNext => Some(87),
        SemanticKey::MediaPrevious => Some(88),
        SemanticKey::MediaPlay => Some(126),
        SemanticKey::MediaPause => Some(127),
        SemanticKey::VoiceLongAssistant => Some(231),
        SemanticKey::VoiceShortNative => None,
    }
}

#[derive(Clone, Debug)]
pub enum SessionEvent {
    Lifecycle(SessionLifecycle),
    Notice(Option<String>),
    FirstPicture,
    PhoneMuted(bool),
    /// The field the driver wants to type into, or `None` once it is gone.
    Editor(Option<TextEditor>),
    Speech(Speech),
    Link(LinkHealth),
    /// The phone issued a new resume token; the previous one is dead within seconds.
    Token(String),
    /// CarPlay OEM icon tapped (`requestUI`) — return to car UI.
    RequestHome,
    /// CarPlay Siri/telephony requested cabin mic capture start/stop.
    MicControl(Option<MicCaptureRequest>),
    /// CarPlay iAP2 call state changed (`None` / `Ringing` / `Active`).
    PhoneCallState(PhoneCallState),
    /// Navigation TTS or voice prompt audio frame arrived (drives independent nav scroll-wheel volume).
    PromptAudio,
    /// Media audio frame arrived in cabin mode (used to pause conflicting Tesla native media).
    MediaAudio,
    /// CarPlay `duckAudio` / `unduckAudio` command (`gain_pct` in `5..=100`).
    AudioDuck { gain_pct: u8, ramp_ms: u16 },
    /// RTSP `FLUSH` — clear queued buffered media audio immediately without cutting off prompts.
    AudioFlush,
    /// Real display name learned from peer handshake (e.g. iPhone name from AirPlay SETUP).
    PeerName(String),
    /// Live CarPlay iAP2 Route Guidance turn-by-turn navigation snapshot (`None` when idle).
    RouteGuidance(Option<RouteGuidanceSnapshot>),
    /// Live CarPlay iAP2 Now Playing media metadata snapshot (`None` when stopped).
    NowPlaying(Option<NowPlayingSnapshot>),
    /// Active video stream format (codec, resolution) for the performance Debug HUD.
    VideoFormat { codec_hevc: bool, width: u16, height: u16 },
    Ended(SessionEnd),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    LocalRequest,
    EndedByPhone,
    LinkLost(String),
    /// The phone speaks a dialect this car does not; another try ends the same way.
    Unsupported(String),
    Rejected { reason: String, trust_revoked: bool },
}

/// Forwards media only while its session is the active one, so a dying session cannot draw over its successor.
pub struct SessionSink {
    pub id: SessionId,
    pub router: Arc<Router>,
    pub fanout: Arc<Fanout>,
    pub events: mpsc::UnboundedSender<(SessionId, SessionEvent)>,
    pub cabin_audio_live: Arc<AtomicBool>,
    pub showed_picture: AtomicBool,
    pub last_prompt_notify_ms: AtomicU64,
    pub last_media_notify_ms: AtomicU64,
}

impl ProjectionSink for SessionSink {
    fn on_lifecycle(&self, protocol: ProtocolKind, state: SessionLifecycle) {
        tracing::info!(id = self.id, ?protocol, ?state, "session state");
        let _ = self.events.send((self.id, SessionEvent::Lifecycle(state)));
    }

    fn on_notice(&self, _protocol: ProtocolKind, notice: Option<String>) {
        if notice.is_some() {
            // The next keyframe reports the picture as back.
            self.showed_picture.store(false, Ordering::Relaxed);
        }
        let _ = self.events.send((self.id, SessionEvent::Notice(notice)));
    }

    fn on_phone_muted(&self, _protocol: ProtocolKind, muted: bool) {
        let _ = self.events.send((self.id, SessionEvent::PhoneMuted(muted)));
    }

    fn on_editor(&self, _protocol: ProtocolKind, editor: Option<TextEditor>) {
        let _ = self.events.send((self.id, SessionEvent::Editor(editor)));
    }

    fn on_speech(&self, _protocol: ProtocolKind, speech: Speech) {
        let _ = self.events.send((self.id, SessionEvent::Speech(speech)));
    }

    fn on_link(&self, _protocol: ProtocolKind, health: LinkHealth) {
        let _ = self.events.send((self.id, SessionEvent::Link(health)));
    }

    fn playback(&self) -> Option<Playback> {
        self.router.is_active(self.id).then(|| self.fanout.playback())
    }

    fn on_request_home(&self, _protocol: ProtocolKind) {
        if self.router.is_active(self.id) {
            let _ = self.events.send((self.id, SessionEvent::RequestHome));
        }
    }

    fn on_mic_control(&self, _protocol: ProtocolKind, req: Option<MicCaptureRequest>) {
        if self.router.is_active(self.id) {
            let _ = self.events.send((self.id, SessionEvent::MicControl(req)));
        }
    }

    fn on_phone_call_state(&self, _protocol: ProtocolKind, state: PhoneCallState) {
        if self.router.is_active(self.id) {
            let _ = self.events.send((self.id, SessionEvent::PhoneCallState(state)));
        }
    }

    fn on_peer_name(&self, _protocol: ProtocolKind, name: String) {
        if self.router.is_active(self.id) && !name.is_empty() {
            let _ = self.events.send((self.id, SessionEvent::PeerName(name)));
        }
    }

    fn on_route_guidance(&self, _protocol: ProtocolKind, guidance: Option<RouteGuidanceSnapshot>) {
        if self.router.is_active(self.id) {
            let _ = self.events.send((self.id, SessionEvent::RouteGuidance(guidance)));
        }
    }

    fn on_now_playing(&self, _protocol: ProtocolKind, now_playing: Option<NowPlayingSnapshot>) {
        if self.router.is_active(self.id) {
            let _ = self.events.send((self.id, SessionEvent::NowPlaying(now_playing)));
        }
    }

    fn on_audio_duck(&self, _protocol: ProtocolKind, gain_pct: u8, ramp_ms: u16) {
        if self.router.is_active(self.id) && self.cabin_audio_live.load(Ordering::Acquire) {
            let _ = self.events.send((self.id, SessionEvent::AudioDuck { gain_pct, ramp_ms }));
        }
    }

    fn on_audio_flush(&self, _protocol: ProtocolKind) {
        if self.router.is_active(self.id) && self.cabin_audio_live.load(Ordering::Acquire) {
            let _ = self.events.send((self.id, SessionEvent::AudioFlush));
        }
    }

    fn on_video_config(&self, config: VideoStreamConfig) {
        tracing::info!(id = self.id, codec = %config.rfc6381_codec, w = config.width, h = config.height, fps = config.fps, "video format");
        if self.router.is_active(self.id) {
            self.fanout.can_ask_for_pictures(matches!(
                config.protocol,
                ProtocolKind::Evui | ProtocolKind::CarPlay | ProtocolKind::AndroidAuto
            ));
            self.fanout.publish(PacketKind::Config, encode_video_config_ipc(&config));
            let _ = self.events.send((
                self.id,
                SessionEvent::VideoFormat {
                    codec_hevc: config.codec == evui_media_bus::VideoCodecKind::Hevc,
                    width: config.width as u16,
                    height: config.height as u16,
                },
            ));
        }
    }

    fn on_video_frame(&self, frame: EncodedVideoFrame) {
        if !self.router.is_active(self.id) {
            return;
        }
        let kind = if frame.key_frame { PacketKind::KeyFrame } else { PacketKind::DeltaFrame };
        self.fanout.publish(kind, encode_video_frame_ipc(&frame));
        if frame.key_frame && !self.showed_picture.swap(true, Ordering::Relaxed) {
            let _ = self.events.send((self.id, SessionEvent::FirstPicture));
        }
    }

    fn on_audio_config(&self, config: AudioStreamConfig) {
        let cabin = self.cabin_audio_live.load(Ordering::Acquire);
        tracing::info!(id = self.id, rate = config.sample_rate, channels = config.channels, cabin_audio = cabin, "audio format");
    }

    fn on_audio_frame(&self, frame: AudioFrame) {
        if !self.cabin_audio_live.load(Ordering::Acquire) {
            return;
        }
        if self.router.is_active(self.id) {
            let now_ms = monotonic_ms().saturating_add(1);
            if matches!(frame.role, AudioChannelRole::NavigationTts | AudioChannelRole::VoicePrompt) {
                let prev = self.last_prompt_notify_ms.load(Ordering::Relaxed);
                if prev == 0 || now_ms.saturating_sub(prev) >= 300 {
                    if self.last_prompt_notify_ms.compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                        let _ = self.events.send((self.id, SessionEvent::PromptAudio));
                    }
                }
            } else if frame.role == AudioChannelRole::Media {
                let prev = self.last_media_notify_ms.load(Ordering::Relaxed);
                if prev == 0 || now_ms.saturating_sub(prev) >= 2000 {
                    if self.last_media_notify_ms.compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                        let _ = self.events.send((self.id, SessionEvent::MediaAudio));
                    }
                }
            }
            self.fanout.publish_audio(
                self.id,
                frame.role == AudioChannelRole::Media,
                encode_audio_frame_ipc(&frame),
            );
        }
    }
}
