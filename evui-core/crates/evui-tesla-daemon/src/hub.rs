//! Decides which phone projects, reconnects when the link drops, and what the driver sees meanwhile.
//!
//! All decisions happen on one task, so there is never more than one session drawing on the screen.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use evui_carlife::{CarLifeError, CarLifeFormat, run_wireless_carlife_session};
use evui_carplay::airplay_info::EnhancedCarPlayDisplaySpec;
use evui_carplay::crypto::AccessoryIdentity;
use evui_carplay::mfi::MfiAuthenticator;
use evui_carplay::pairing::PairingStore;
use evui_carplay::rtsp::{CarPlayRtspOptions, CarPlaySessionCommand, run_carplay_rtsp_session_with_options};
use evui_media_bus::{HeadunitViewportLayout, LinkHealth, PhoneCallState, ProtocolKind, RouteGuidanceSnapshot, SessionLifecycle, TextEditor, TouchPhase, VehicleGear, VehicleStateSnapshot, VehicleTelemetry};
use evui_proto::{EvuiClientCommand, EvuiProtoError, EvuiSessionConfig, EvuiSessionEnd, ImeCommand, now_epoch_ms, run_evui_session};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::AudioRoutingPolicy;
use crate::carplay_bt::{CarPlayBtControl, CarPlayBtStatus};
use crate::evuios_feed::WheelControlState;
use crate::fanout::{ClientEvent, Fanout, PacketKind};
use crate::ipc::{
    IpcRole, PresenterInboundEvent, SURFACE_EDGE, SURFACE_FULL, SURFACE_KEYBOARD, SURFACE_OVERLAY,
    encode_audio_duck_ipc, encode_audio_flush_ipc, encode_audio_stop_ipc, encode_layout_ipc,
    encode_mic_control_ipc, encode_ui_surface_ipc, encode_window_ipc_rhd,
};
use crate::keyboard::{Key, Keyboard, KeyboardView, Stage};
use crate::link_scan::{FoundPhone, Scan};
use crate::session::{Router, SessionCommands, SessionEnd, SessionEvent, SessionId, SessionSink};
use crate::store::{CarPlayScale, DeviceStore, DrivingLayoutMode, ProjectionMode, RememberedPhone};
use crate::trouble::Trouble;
use crate::softap::{HotspotControl, HotspotStatus};
use crate::status::{AppState, AppStatus, CarPlayInfo, HotspotInfo, Page, PageButton, PhoneInfo, Request, RequestFile, StatusFile};
use crate::vehicle::{Bluetooth, CarReading, Sound, Source, decide};
use crate::ui::{self, Bar, Disconnect, EdgeView, Effort, FullView, Lamp, OverlayView, PhoneRow, Rendered, SideCluster, Silence, Switch, UiAction, Wait, Width};

/// A phone out of sight this long has left the car; the next time it appears it may connect by itself again.
const PHONE_LEFT_AFTER: Duration = Duration::from_secs(20);
/// A phone takes a while to join the car's Bluetooth after getting in.
const SILENCE_SETTLES: Duration = Duration::from_millis(if cfg!(test) { 700 } else { 10_000 });
/// The driver has just started something and hears nothing. Shorter pauses are the car changing its source by itself.
const OTHER_SOURCE_SETTLES: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 3000 });
/// The car's media view opens first, and the answer is read every 0.8 seconds.
const SWITCH_TAKES: Duration = Duration::from_millis(if cfg!(test) { 600 } else { 5000 });
const SWITCH_DONE_SHOWN: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 2500 });
const SILENCE_SHOWN: Duration = Duration::from_millis(if cfg!(test) { 1000 } else { 12_000 });
const BAR_TIMEOUT: Duration = Duration::from_secs(6);
/// What the grip is for. It covers little, so it stays while the driver gets going with the phone.
const HINT_SHOWN: Duration = Duration::from_millis(if cfg!(test) { 1000 } else { 12_000 });
/// Trouble is spelled out this long while the projection is put away, then the tab is small again.
const TROUBLE_NOTICE: Duration = Duration::from_secs(8);
/// The tab's label has been read by then, and what the tab covers belongs to the car.
const TAB_SETTLES: Duration = Duration::from_millis(if cfg!(test) { 1500 } else { 6000 });
/// A connected phone normally sends its picture within two seconds.
const PICTURE_OVERDUE: Duration = Duration::from_millis(if cfg!(test) { 700 } else { 8000 });
/// From this try on, about four seconds after the link broke, the driver is told what to check.
const STRUGGLING_FROM: usize = 3;
/// After the car made the window smaller, full width comes back only once things have settled. Parking goes back and
/// forth between gears, and each change makes the phone lay out its apps again.
const FULL_WIDTH_AFTER: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 5000 });
const RETRY_DELAYS: [Duration; 6] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];

/// Apps drop the focus for a moment while they swap one field for another.
const EDITOR_GONE_AFTER: Duration = Duration::from_millis(200);
/// Results are under the keyboard; apps that leave it open after a search would hide them.
const SEARCH_DONE_AFTER: Duration = Duration::from_millis(800);
/// Clearing a field that takes no typing yet falls back to key presses, which would eat what follows at once.
const CLEARED_AFTER: Duration = Duration::from_millis(120);
const DELETE_REPEATS_AFTER: Duration = Duration::from_millis(400);
const DELETE_REPEATS_EVERY: Duration = Duration::from_millis(70);
/// Keep steering-wheel volume targeted to navigation audio briefly after the last prompt frame.
const PROMPT_VOLUME_HOLD: Duration = Duration::from_millis(1200);

const TAB_IDLE: &str = "EVUI";
const TAB_PROJECTING: &str = "投屏中";
const TAB_NO_PICTURE: &str = "无画面";
const TAB_STOPPED: &str = "已停止";
const TAB_FAILED: &str = "未连上";

pub struct HubConfig {
    pub hotspot: watch::Receiver<HotspotStatus>,
    pub hotspot_share_cellular: watch::Receiver<Option<bool>>,
    pub hotspot_control: Option<mpsc::UnboundedSender<HotspotControl>>,
    pub external_hotspot: bool,
    pub car: watch::Receiver<Option<CarReading>>,
    /// Makes the car play the phone.
    pub switch_to_phone: mpsc::UnboundedSender<()>,
    /// Optional non-toggling native Tesla media pause channel (used when cabin media plays over native audio).
    pub pause_native_media: Option<mpsc::UnboundedSender<()>>,
    pub carplay_identity: AccessoryIdentity,
    pub carplay_pairings: PairingStore,
    pub carplay_mfi: Option<Arc<dyn MfiAuthenticator>>,
    pub carplay_bt_mac: watch::Receiver<Option<String>>,
    pub carplay_bt_status: watch::Receiver<CarPlayBtStatus>,
    pub carplay_bt_control: mpsc::UnboundedSender<CarPlayBtControl>,
    pub carplay_enabled: watch::Sender<bool>,
    pub carplay_airplay_active: Arc<AtomicBool>,
    pub carplay_port_range: Option<RangeInclusive<u16>>,
    pub audio_policy: AudioRoutingPolicy,
    pub status_file: Option<StatusFile>,
    /// Taps on the EvuiOS page; without it there is no page.
    pub requests: Option<RequestFile>,
    /// Optional steering-wheel state sync to EvuiOS (voice capture, call state, nav prompt volume).
    pub wheel_state: Option<watch::Sender<WheelControlState>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Connecting,
    Approval,
    WaitingPicture,
    Playing,
}

struct Active {
    id: SessionId,
    phone: FoundPhone,
    phase: Phase,
    /// Since when it has been in this phase, or in this trouble.
    since: Instant,
    trouble: Option<Trouble>,
    picture_since_ms: Option<u64>,
    task: AbortHandle,
    was_playing: bool,
    /// It leaves its sound to a browser.
    muted: bool,
    link: LinkHealth,
}

impl Active {
    fn enter(&mut self, phase: Phase) {
        if self.phase != phase {
            self.phase = phase;
            self.since = Instant::now();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Closing {
    ByPhone,
    Searched,
}

struct Retry {
    attempts: usize,
    had_picture: bool,
    at: Instant,
}

struct Failure {
    device_id: String,
    name: String,
    trouble: Trouble,
    at: Instant,
}

pub struct Hub {
    cfg: HubConfig,
    store: DeviceStore,
    fanout: Arc<Fanout>,
    router: Arc<Router>,
    busy: watch::Sender<bool>,
    session_tx: mpsc::UnboundedSender<(SessionId, SessionEvent)>,
    session_rx: Option<mpsc::UnboundedReceiver<(SessionId, SessionEvent)>>,
    next_id: SessionId,

    phones: Vec<FoundPhone>,
    joined: bool,
    last_seen: HashMap<String, Instant>,
    /// Phones that must not be connected without a tap: declined, disconnected, or given up on.
    held_back: HashSet<String>,
    retries: HashMap<String, Retry>,
    active: Option<Active>,
    failure: Option<Failure>,

    vehicle: VehicleStateSnapshot,
    telemetry_tx: watch::Sender<VehicleTelemetry>,
    phone_state: PhoneCallState,
    guidance: Option<RouteGuidanceSnapshot>,
    prompt_until: Option<Instant>,
    cabin_audio_live: Arc<AtomicBool>,
    last_native_pause_at: Option<Instant>,
    full_width_at: Option<Instant>,
    plugin_attached: bool,
    /// The presenter sees the screen of a phone held upright.
    upright: bool,
    was_slim: bool,
    /// EvuiOS shows our page right now.
    page_open: bool,
    window: (u16, u16),
    minimized: bool,
    /// What the wide tab said last, and since when.
    tab_label: Option<(&'static str, Instant)>,
    shown_window: Option<bytes::Bytes>,
    bar_until: Option<Instant>,
    hint_until: Option<Instant>,
    asked_disconnect: bool,
    silence_since: Option<(Silence, Instant)>,
    silence_until: Option<Instant>,
    /// How far the car has got with playing the phone, and until when that is shown.
    switch: Option<(Switch, Instant)>,
    /// Said once per ride, however often the link drops.
    silence_told: Option<(String, Silence)>,

    keyboard: Option<Keyboard>,
    /// When the keyboard goes away unless the phone wants it again.
    keyboard_closes: Option<(Instant, Closing)>,
    delete_again: Option<Instant>,
    /// The stage of listening, whether words came already, and when it has lasted too long.
    listening: Option<(Stage, bool, Instant)>,

    // Each with whether it was drawn for the night.
    shown_full: Option<(FullView, (u16, u16), bool)>,
    shown_overlay: Option<(OverlayView, bool)>,
    shown_edge: Option<(EdgeView, bool)>,
    full_hits: Vec<(tiny_skia::Rect, UiAction)>,
    shown_keyboard: Option<(KeyboardView, bool)>,
    overlay_hits: Vec<(tiny_skia::Rect, UiAction)>,
    edge_hits: Vec<(tiny_skia::Rect, UiAction)>,
    keyboard_hits: Vec<(tiny_skia::Rect, UiAction)>,
}

impl Hub {
    pub fn new(cfg: HubConfig, store: DeviceStore, fanout: Arc<Fanout>, router: Arc<Router>, busy: watch::Sender<bool>) -> Self {
        let (session_tx, session_rx) = mpsc::unbounded_channel();
        let (telemetry_tx, _) = watch::channel(VehicleTelemetry::default());
        cfg.carplay_enabled.send_replace(store.projection_mode().allows_carplay());
        if store.auto_hotspot()
            && let Some(tx) = &cfg.hotspot_control
        {
            let _ = tx.send(HotspotControl::SetEnabled(true));
        }
        let initial_cabin = match store.cabin_audio() {
            Some(v) => v,
            None => cfg.audio_policy == AudioRoutingPolicy::CabinPipeWire,
        };
        Self {
            cfg,
            store,
            fanout,
            router,
            busy,
            session_tx,
            session_rx: Some(session_rx),
            next_id: 1,
            phones: Vec::new(),
            joined: false,
            last_seen: HashMap::new(),
            held_back: HashSet::new(),
            retries: HashMap::new(),
            active: None,
            failure: None,
            vehicle: decide(None, HeadunitViewportLayout::FullWidth),
            telemetry_tx,
            phone_state: PhoneCallState::None,
            guidance: None,
            prompt_until: None,
            cabin_audio_live: Arc::new(AtomicBool::new(initial_cabin)),
            last_native_pause_at: None,
            full_width_at: None,
            plugin_attached: false,
            upright: false,
            was_slim: false,
            page_open: false,
            window: (1920, 1040),
            // The app may start with the car; it must not cover the screen before there is something to see.
            minimized: true,
            tab_label: None,
            shown_window: None,
            bar_until: None,
            hint_until: None,
            asked_disconnect: false,
            silence_since: None,
            silence_until: None,
            switch: None,
            silence_told: None,
            keyboard: None,
            keyboard_closes: None,
            delete_again: None,
            listening: None,
            shown_full: None,
            shown_overlay: None,
            shown_edge: None,
            full_hits: Vec::new(),
            shown_keyboard: None,
            overlay_hits: Vec::new(),
            edge_hits: Vec::new(),
            keyboard_hits: Vec::new(),
        }
    }

    pub async fn run(
        mut self,
        mut phones: mpsc::Receiver<Scan>,
        mut clients: mpsc::UnboundedReceiver<ClientEvent>,
        mut carplay: mpsc::Receiver<(TcpStream, SocketAddr)>,
    ) {
        let mut sessions = self.session_rx.take().expect("run is called once");
        let mut hotspot = self.cfg.hotspot.clone();
        let mut hotspot_share = self.cfg.hotspot_share_cellular.clone();
        let mut bt_status = self.cfg.carplay_bt_status.clone();
        let mut car = self.cfg.car.clone();
        self.apply_car();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let typing_due = [self.keyboard_closes.map(|(at, _)| at), self.delete_again, self.listening.as_ref().map(|l| l.2)].into_iter().flatten().min();
            tokio::select! {
                Some(ev) = clients.recv() => self.on_client(ev),
                Some((id, ev)) = sessions.recv() => self.on_session(id, ev),
                Some(found) = phones.recv() => self.on_phones(found),
                Some((sock, peer)) = carplay.recv() => self.on_carplay(sock, peer),
                Ok(()) = hotspot.changed() => {}
                Ok(()) = hotspot_share.changed() => {}
                Ok(()) = bt_status.changed() => {}
                Ok(()) = car.changed() => self.apply_car(),
                _ = tick.tick() => self.on_tick(),
                () = tokio::time::sleep_until(typing_due.unwrap_or_else(Instant::now)), if typing_due.is_some() => self.on_typing_due(),
            }
            self.refresh_screen();
        }
    }

    // ---- phones and sessions -------------------------------------------------------------------------------------

    fn on_phones(&mut self, found: Scan) {
        if self.active.is_some() {
            return; // A scan that started before the session did.
        }
        let now = Instant::now();
        for p in &found.phones {
            self.last_seen.insert(p.device_id.clone(), now);
        }
        self.phones = found.phones;
        self.joined = found.joined;
        self.connect_automatically();
    }

    fn on_tick(&mut self) {
        self.page_open = self.cfg.requests.as_ref().is_some_and(RequestFile::page_is_open);
        if let Some(request) = self.cfg.requests.as_ref().and_then(RequestFile::take) {
            self.on_request(request);
        }
        // Repeated on purpose: the presenter hides the window when this stops coming.
        if let Some(place) = &self.shown_window {
            self.fanout.presenter_layout.send_replace(Some(place.clone()));
        }
        self.apply_car();
        self.watch_switch();
        self.watch_silence();
        let now = Instant::now();
        if self.bar_until.take_if(|t| now >= *t).is_some() {
            self.asked_disconnect = false;
        }
        self.hint_until.take_if(|t| now >= *t);
        if self.prompt_until.take_if(|t| now >= *t).is_some() {
            self.sync_wheel_state();
        }
        if self.active.is_none() {
            let last_seen = &self.last_seen;
            let gone = |id: &String| last_seen.get(id).is_none_or(|t| now - *t > PHONE_LEFT_AFTER);
            self.held_back.retain(|id| !gone(id));
            self.retries.retain(|id, _| !gone(id));
            self.silence_told.take_if(|(id, _)| gone(id));
            // A phone that ended casting is always gone soon after; that must not take the explanation with it.
            if self.failure.as_ref().is_some_and(|f| !f.trouble.ended_casting() && gone(&f.device_id)) {
                self.failure = None;
            }
            self.connect_automatically();
        }
    }

    fn connect_automatically(&mut self) {
        // Without the gear the window is hidden, and nobody would see what the phone was asked to confirm.
        if self.active.is_some() || self.vehicle.gear == VehicleGear::Unknown {
            return;
        }
        let now = Instant::now();
        let mode = self.store.projection_mode();
        let ready = |p: &&FoundPhone| {
            p.casting_enabled
                && mode.allows_phone(p.protocol)
                && !self.held_back.contains(&p.device_id)
                && self.retries.get(&p.device_id).is_none_or(|r| now >= r.at)
        };
        let known = self.store.phones().iter().find_map(|k| self.phones.iter().filter(ready).find(|p| p.device_id == k.device_id));
        // With several strangers around, picking one would pop a request on the wrong phone.
        let pick = known.or_else(|| {
            let mut strangers = self.phones.iter().filter(ready);
            // A failure on screen also stays until it is dismissed; only a paired phone may replace it.
            strangers.next().filter(|_| {
                strangers.next().is_none() && self.failure.as_ref().is_none_or(|f| f.trouble.ended_casting())
            })
        });
        if let Some(phone) = pick.cloned() {
            self.start(phone);
        }
    }

    fn start(&mut self, phone: FoundPhone) {
        let id = self.next_id;
        self.next_id += 1;
        self.failure = None;
        self.held_back.remove(&phone.device_id);
        let sink = Arc::new(SessionSink {
            id,
            router: self.router.clone(),
            fanout: self.fanout.clone(),
            events: self.session_tx.clone(),
            cabin_audio_live: self.cabin_audio_live.clone(),
            showed_picture: AtomicBool::new(false),
            last_prompt_notify_ms: AtomicU64::new(0),
            last_media_notify_ms: AtomicU64::new(0),
        });
        tokio::task::spawn_blocking(crate::pinyin::warm_up);
        let events = self.session_tx.clone();
        let viewport = self.vehicle.layout.dimensions().or(HeadunitViewportLayout::FullWidth.dimensions()).expect("full width has a size");
        let ip = phone.ip;
        tracing::info!(id, %ip, protocol = ?phone.protocol, "starting session");
        let task = match phone.protocol {
            ProtocolKind::CarLife => {
                let (tx, rx) = mpsc::channel(256);
                self.router.activate(id, SessionCommands::CarLife(tx));
                tokio::spawn(async move {
                    let fmt = CarLifeFormat { width: viewport.0, height: viewport.1, fps: 60 };
                    let end = match run_wireless_carlife_session(IpAddr::V4(ip), fmt, sink, rx).await {
                        Ok(()) => SessionEnd::LocalRequest,
                        Err(CarLifeError::Incompatible(why)) => SessionEnd::Unsupported(why.to_owned()),
                        Err(e) => SessionEnd::LinkLost(e.to_string()),
                    };
                    let _ = events.send((id, SessionEvent::Ended(end)));
                })
            }
            _ => {
                let (tx, rx) = mpsc::channel(256);
                let _ = tx.try_send(EvuiClientCommand::SetDarkMode(self.vehicle.dark_mode));
                self.router.activate(id, SessionCommands::Evui(tx));
                let cfg = EvuiSessionConfig {
                    ws_url: format!("ws://{ip}:{}/ws/signal", phone.signal_port),
                    client_id: self.store.client_id().to_owned(),
                    client_name: "Tesla 车机".to_owned(),
                    remembered_token: self.store.token_for(&phone.device_id).map(str::to_owned),
                    initial_viewport: viewport,
                    clock_offset_ms: phone.clock_offset_ms,
                };
                tokio::spawn(async move {
                    let tokens = events.clone();
                    let on_token = move |t| drop(tokens.send((id, SessionEvent::Token(t))));
                    let end = match run_evui_session(cfg, sink, rx, on_token).await {
                        Ok(EvuiSessionEnd::LocalRequest) => SessionEnd::LocalRequest,
                        Ok(EvuiSessionEnd::EndedByPhone) => SessionEnd::EndedByPhone,
                        Ok(EvuiSessionEnd::LinkLost) => SessionEnd::LinkLost("closed by the phone".to_owned()),
                        Err(EvuiProtoError::PairingRejected { reason, trust_revoked }) => {
                            SessionEnd::Rejected { reason, trust_revoked }
                        }
                        Err(e) => SessionEnd::LinkLost(e.to_string()),
                    };
                    let _ = events.send((id, SessionEvent::Ended(end)));
                })
            }
        };
        self.active = Some(Active { id, phone, phase: Phase::Connecting, since: Instant::now(), trouble: None, picture_since_ms: None, task: task.abort_handle(), was_playing: false, muted: false, link: LinkHealth::Good });
        let _ = self.busy.send(true);
        self.sync_wheel_state();
    }

    fn on_carplay(&mut self, sock: TcpStream, peer: SocketAddr) {
        if !self.store.projection_mode().allows_carplay() {
            tracing::info!(%peer, mode = self.store.projection_mode().as_str(), "CarPlay paused by selected projection mode");
            return;
        }
        if self.active.is_some() {
            tracing::warn!(%peer, "another session is running; CarPlay connection refused");
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.failure = None;
        self.cfg.carplay_airplay_active.store(true, Ordering::Release);
        let (tx, rx) = mpsc::channel(256);
        let _ = tx.try_send(CarPlaySessionCommand::SetDarkMode(self.vehicle.dark_mode));
        self.router.activate(id, SessionCommands::CarPlay(tx));
        let audio_policy = self.effective_audio_policy();
        let cabin_audio = audio_policy == AudioRoutingPolicy::CabinPipeWire;
        self.cabin_audio_live.store(cabin_audio, Ordering::Release);
        let sink = Arc::new(SessionSink {
            id,
            router: self.router.clone(),
            fanout: self.fanout.clone(),
            events: self.session_tx.clone(),
            cabin_audio_live: self.cabin_audio_live.clone(),
            showed_picture: AtomicBool::new(false),
            last_prompt_notify_ms: AtomicU64::new(0),
            last_media_notify_ms: AtomicU64::new(0),
        });
        let right_hand_drive = self.cfg.car.borrow().as_ref().is_some_and(|r| r.right_hand_drive);
        let (width_mm, height_mm) = self.store.carplay_scale().physical_mm();
        let spec = EnhancedCarPlayDisplaySpec {
            device_id: self.cfg.carplay_identity.device_id.clone(),
            pi: self.cfg.carplay_identity.accessory_id.clone(),
            pk_hex: Some(self.cfg.carplay_identity.public_key_hex()),
            bt_mac: self.cfg.carplay_bt_mac.borrow().clone(),
            width_mm,
            height_mm,
            bluetooth_audio_passthrough: !cabin_audio,
            supports_microphone: cabin_audio,
            right_hand_drive,
            initial_layout: self.vehicle.layout,
            parked_video_enabled: self.vehicle.parked_video_allowed(),
            ..EnhancedCarPlayDisplaySpec::default()
        };
        let options = CarPlayRtspOptions {
            pairings: self.cfg.carplay_pairings.clone(),
            mfi: self.cfg.carplay_mfi.clone(),
            port_range: self.cfg.carplay_port_range.clone(),
            require_paired_controller: true,
            telemetry: Some(self.telemetry_tx.subscribe()),
        };
        let identity = self.cfg.carplay_identity.clone();
        let local = sock.local_addr().map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |a| a.ip());
        let events = self.session_tx.clone();
        let airplay_flag = self.cfg.carplay_airplay_active.clone();
        let task = tokio::spawn(async move {
            let end = match run_carplay_rtsp_session_with_options(sock, local, identity, spec, options, sink, rx).await {
                Ok(()) => SessionEnd::EndedByPhone,
                Err(e) => SessionEnd::LinkLost(e.to_string()),
            };
            airplay_flag.store(false, Ordering::Release);
            let _ = events.send((id, SessionEvent::Ended(end)));
        });
        let initial_name = self
            .cfg
            .carplay_bt_status
            .borrow()
            .connected_phone
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "iPhone (CarPlay)".to_owned());
        let phone = FoundPhone {
            ip: match peer.ip() {
                IpAddr::V4(ip) => ip,
                IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
            },
            protocol: ProtocolKind::CarPlay,
            device_id: format!("carplay-{}", peer.ip()),
            name: initial_name,
            signal_port: 0,
            casting_enabled: true,
            clock_offset_ms: 0,
        };
        self.active = Some(Active { id, phone, phase: Phase::Connecting, since: Instant::now(), trouble: None, picture_since_ms: None, task: task.abort_handle(), was_playing: false, muted: false, link: LinkHealth::Good });
        let _ = self.busy.send(true);
        self.sync_wheel_state();
    }

    fn on_session(&mut self, id: SessionId, event: SessionEvent) {
        let Some(active) = self.active.as_mut().filter(|a| a.id == id) else { return };
        match event {
            SessionEvent::Lifecycle(SessionLifecycle::Pairing) => active.enter(Phase::Approval),
            SessionEvent::Lifecycle(SessionLifecycle::Streaming) => {
                if active.phase != Phase::Playing {
                    active.enter(Phase::WaitingPicture);
                }
            }
            SessionEvent::Lifecycle(_) => {}
            SessionEvent::Notice(notice) => {
                // The phone says the picture stopped (screen closed, membership lapsed): show why instead of a frozen
                // frame. The next keyframe brings the picture back.
                let trouble = notice.as_deref().map(Trouble::from_phone);
                if trouble.is_some() && active.phase == Phase::Playing {
                    active.enter(Phase::WaitingPicture);
                }
                if trouble != active.trouble {
                    active.trouble = trouble;
                    active.since = Instant::now();
                }
            }
            SessionEvent::PhoneMuted(muted) => active.muted = muted,
            SessionEvent::Link(link) => active.link = link,
            SessionEvent::Editor(editor) => self.on_editor(editor),
            SessionEvent::Speech(speech) => {
                if let Some(k) = &mut self.keyboard {
                    let commands = k.on_speech(speech);
                    self.typed(Key::Speak, commands);
                }
            }
            SessionEvent::FirstPicture => {
                // A frame still in the pipe when the phone said it was stopping is not the picture coming back.
                if active.trouble.as_ref().is_some_and(Trouble::ended_casting) {
                    return;
                }
                active.enter(Phase::Playing);
                active.picture_since_ms.get_or_insert_with(now_epoch_ms);
                active.trouble = None;
                // A link that was only interrupted leaves the window as the driver put it.
                let interrupted = self.retries.remove(&active.phone.device_id).is_some();
                if !std::mem::replace(&mut active.was_playing, true) && !interrupted {
                    self.minimized = false;
                    if !self.store.knows_controls() {
                        self.hint_until = Some(Instant::now() + HINT_SHOWN);
                    }
                }
            }
            SessionEvent::Token(token) => {
                let phone = RememberedPhone {
                    device_id: active.phone.device_id.clone(),
                    name: active.phone.name.clone(),
                    token,
                    last_connected_ms: now_epoch_ms(),
                };
                self.store.remember(phone);
            }
            SessionEvent::RequestHome => self.on_action(UiAction::Minimize),
            SessionEvent::MicControl(req) => {
                self.fanout.publish(PacketKind::Audio, encode_mic_control_ipc(req));
            }
            SessionEvent::PhoneCallState(state) => {
                if self.phone_state != state {
                    self.phone_state = state;
                    self.sync_wheel_state();
                }
            }
            SessionEvent::PromptAudio => {
                let was_playing = self.prompt_until.is_some();
                self.prompt_until = Some(Instant::now() + PROMPT_VOLUME_HOLD);
                if !was_playing {
                    self.sync_wheel_state();
                }
            }
            SessionEvent::MediaAudio => {
                let sound = self.sound();
                if self.effective_audio_policy() == AudioRoutingPolicy::CabinPipeWire
                    && sound.source == Source::Other
                    && sound.native_playing
                    && self
                        .last_native_pause_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(6))
                {
                    self.last_native_pause_at = Some(Instant::now());
                    if let Some(tx) = &self.cfg.pause_native_media {
                        let _ = tx.send(());
                    }
                }
            }
            SessionEvent::AudioDuck { gain_pct, ramp_ms } => {
                self.fanout.publish(PacketKind::Audio, encode_audio_duck_ipc(gain_pct, ramp_ms));
            }
            SessionEvent::AudioFlush => {
                self.fanout.publish(PacketKind::Audio, encode_audio_flush_ipc());
            }
            SessionEvent::PeerName(name) => {
                if !name.is_empty() {
                    active.phone.name = name;
                }
            }
            SessionEvent::RouteGuidance(guidance) => {
                self.guidance = guidance;
            }
            SessionEvent::Ended(end) => self.on_ended(end),
        }
    }

    fn on_ended(&mut self, end: SessionEnd) {
        let Some(active) = self.active.take() else { return };
        tracing::info!(id = active.id, ?end, "session ended");
        self.release_session();
        let FoundPhone { device_id, name, .. } = active.phone;
        self.last_seen.insert(device_id.clone(), Instant::now());
        let give_up = |hub: &mut Self, trouble: Trouble| {
            hub.held_back.insert(device_id.clone());
            hub.retries.remove(&device_id);
            hub.failure = Some(Failure { device_id: device_id.clone(), name: name.clone(), trouble, at: Instant::now() });
        };
        match end {
            SessionEnd::LocalRequest | SessionEnd::EndedByPhone => {
                self.held_back.insert(device_id);
            }
            SessionEnd::Rejected { reason, trust_revoked } => {
                if trust_revoked {
                    self.store.forget(&device_id);
                }
                give_up(self, if trust_revoked { Trouble::Forgotten } else { Trouble::from_phone(&reason) });
            }
            SessionEnd::Unsupported(_) => give_up(self, Trouble::CarLifeUnsupported),
            SessionEnd::LinkLost(_) => {
                if let Some(trouble) = active.trouble.filter(Trouble::ended_casting) {
                    // Started again on the phone, it connects by itself: that is what the driver wants then. The last
                    // scan is older than this and still lists it as ready.
                    self.phones.retain(|p| p.device_id != device_id);
                    self.retries.remove(&device_id);
                    if trouble != Trouble::Stopped {
                        self.failure = Some(Failure { device_id, name, trouble, at: Instant::now() });
                    }
                    return;
                }
                // An unanswered request is a decision for the driver, not a glitch to retry on the phone's screen.
                if active.phase == Phase::Approval {
                    return give_up(self, Trouble::Unanswered);
                }
                let (attempts, had_picture) = self.retries.get(&device_id).map_or((0, false), |r| (r.attempts, r.had_picture));
                let had_picture = had_picture || active.was_playing;
                match RETRY_DELAYS.get(attempts) {
                    Some(delay) => {
                        let at = Instant::now() + *delay;
                        self.retries.insert(device_id, Retry { attempts: attempts + 1, had_picture, at });
                    }
                    None if had_picture => give_up(self, Trouble::Lost),
                    None => give_up(self, Trouble::Silent(match active.phone.protocol {
                        ProtocolKind::Evui => Some("EVUI"),
                        ProtocolKind::CarLife => Some("CarLife"),
                        ProtocolKind::CarPlay => None,
                    })),
                }
            }
        }
    }

    fn sync_wheel_state(&self) {
        if let Some(tx) = &self.cfg.wheel_state {
            let next = WheelControlState {
                voice_capture: self.active.is_some(),
                phone_state: if self.active.is_some() { self.phone_state } else { PhoneCallState::None },
                prompt_playing: self.active.is_some() && self.prompt_until.is_some(),
            };
            tx.send_if_modified(|cur| {
                let diff = *cur != next;
                *cur = next;
                diff
            });
        }
    }

    fn release_session(&mut self) {
        self.cfg.carplay_airplay_active.store(false, Ordering::Release);
        self.router.deactivate();
        self.fanout.publish(PacketKind::Audio, encode_audio_stop_ipc());
        self.fanout.clear_video();
        self.bar_until = None;
        self.asked_disconnect = false;
        self.hint_until = None;
        self.phone_state = PhoneCallState::None;
        self.guidance = None;
        self.prompt_until = None;
        self.close_keyboard();
        let _ = self.busy.send(false);
        self.sync_wheel_state();
    }

    /// Ends the session now, even if the phone no longer answers.
    fn disconnect(&mut self) {
        let was_carplay = self
            .active
            .as_ref()
            .is_some_and(|a| a.phone.protocol == ProtocolKind::CarPlay);
        self.router.disconnect();
        if let Some(active) = &self.active {
            let task = active.task.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                task.abort();
            });
            self.on_ended(SessionEnd::LocalRequest);
        }
        if was_carplay {
            let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::HoldBack);
        }
    }

    // ---- car screen and vehicle ----------------------------------------------------------------------------------

    fn on_client(&mut self, event: ClientEvent) {
        match event {
            ClientEvent::Connected(IpcRole::VehiclePlugin) => self.plugin_attached = true,
            ClientEvent::Connected(IpcRole::Presenter) => {}
            ClientEvent::Gone(IpcRole::VehiclePlugin) => {
                self.plugin_attached = false;
                self.apply_car();
            }
            ClientEvent::Gone(IpcRole::Presenter) => {
                self.upright = false;
                self.router.cancel_touches();
                self.lift_keys();
            }
            ClientEvent::NeedKeyFrame => self.router.request_keyframe(),
            ClientEvent::Input(role, ev) => match ev {
                PresenterInboundEvent::Touch(t) => {
                    if t.phase == TouchPhase::Down {
                        self.bar_until = None; // The driver went on with the phone; that tap counts there.
                        self.asked_disconnect = false;
                    }
                    self.router.touch(t);
                }
                PresenterInboundEvent::UiPull { smaller } => self.on_pull(smaller),
                PresenterInboundEvent::TabMoved { y } => {
                    self.store.set_tab_y(y);
                    if self.minimized {
                        self.store.set_knows_tab();
                    }
                }
                PresenterInboundEvent::KeyboardTouch { down: true, slot, x, y } => {
                    if let (Some(UiAction::Key(key)), Some(k)) = (ui::hit(&self.keyboard_hits, x, y), &mut self.keyboard) {
                        let commands = k.finger_down(slot, key);
                        self.typed(key, commands);
                    }
                }
                PresenterInboundEvent::KeyboardTouch { down: false, slot, .. } => {
                    if let Some(k) = &mut self.keyboard {
                        k.finger_up(slot);
                        if !k.deleting() {
                            self.delete_again = None;
                        }
                    }
                }
                PresenterInboundEvent::Upright(upright) => {
                    self.upright = upright;
                    self.apply_car();
                }
                PresenterInboundEvent::VideoDone { .. } => {} // Counted where the pictures are sent.
                PresenterInboundEvent::MicFrame(frame) => self.router.mic_frame(frame),
                PresenterInboundEvent::Key(k) => self.router.key(k),
                PresenterInboundEvent::RequestKeyFrame => self.router.request_keyframe(),
                PresenterInboundEvent::VehicleState(v) if role == IpcRole::VehiclePlugin => self.on_vehicle(v),
                PresenterInboundEvent::WindowSize { width, height } => self.window = (width, height),
                PresenterInboundEvent::UiTap { surface, x, y } => {
                    let hits = match surface {
                        SURFACE_EDGE => &self.edge_hits,
                        SURFACE_OVERLAY => &self.overlay_hits,
                        _ => &self.full_hits,
                    };
                    if let Some(action) = ui::hit(hits, x, y) {
                        self.on_action(action);
                    }
                }
                PresenterInboundEvent::VehicleState(_) | PresenterInboundEvent::Hello(_) => {}
            },
        }
    }

    fn apply_car(&mut self) {
        if let Some(reading) = self.cfg.car.borrow().as_ref() {
            self.telemetry_tx.send_if_modified(|cur| {
                let changed = *cur != reading.telemetry;
                *cur = reading.telemetry;
                changed
            });
        }
        // The plugin sits inside the car's own UI and knows more.
        if !self.plugin_attached {
            // Turned sideways it may have the whole width again at once: the car did not change.
            let slim = self.slim();
            if std::mem::replace(&mut self.was_slim, slim) && !slim {
                self.full_width_at = Some(Instant::now());
            }
            let preferred = if slim {
                HeadunitViewportLayout::RightSplit
            } else {
                self.store.driving_layout().to_layout()
            };
            let mut wanted = decide(self.cfg.car.borrow().as_ref(), preferred);
            let wanted_wide = matches!(wanted.layout, HeadunitViewportLayout::FullWidth | HeadunitViewportLayout::SideCluster);
            if !wanted_wide {
                self.full_width_at = None;
            } else if self.vehicle.layout != wanted.layout && self.vehicle.gear != VehicleGear::Unknown {
                let now = Instant::now();
                if now < *self.full_width_at.get_or_insert(now + FULL_WIDTH_AFTER) {
                    wanted.layout = HeadunitViewportLayout::RightSplit;
                }
            }
            self.on_vehicle(wanted);
        }
    }

    fn on_vehicle(&mut self, v: VehicleStateSnapshot) {
        let prev = std::mem::replace(&mut self.vehicle, v);
        if v.layout != prev.layout {
            if v.layout == HeadunitViewportLayout::Hidden {
                self.router.cancel_touches();
                self.lift_keys();
                self.bar_until = None;
                self.asked_disconnect = false;
            }
            self.router.layout(v.layout);
        }
        if v.dark_mode != prev.dark_mode {
            self.router.dark_mode(v.dark_mode);
        }
    }

    fn on_request(&mut self, request: Request) {
        tracing::info!(?request, "from the page");
        self.on_action(match request {
            // Not `Restore`: that would count as having found the tab.
            Request::Open => {
                self.minimized = false;
                return;
            }
            Request::EnableCarplayBt => {
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::EnableNativeBluez);
                return;
            }
            Request::RestoreStockBt => {
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::RestoreStockBt);
                return;
            }
            Request::ReconnectCarplay => {
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                return;
            }
            Request::ClearCarplayPairings => {
                let removed = self.cfg.carplay_pairings.clear();
                tracing::info!(removed, "cleared persisted CarPlay controller pairings");
                return;
            }
            Request::SetAudioMode(mode) => {
                let next_cabin = match mode.as_str() {
                    "cabin_pipewire" | "cabin-pipewire" => Some(true),
                    "bluetooth_safe" | "bluetooth-safe" => Some(false),
                    _ => None,
                };
                if let Some(cabin) = next_cabin {
                    let prev_cabin = self.effective_audio_policy() == AudioRoutingPolicy::CabinPipeWire;
                    self.store.set_cabin_audio(cabin);
                    self.cabin_audio_live.store(cabin, Ordering::Release);
                    if !cabin {
                        self.fanout.publish(PacketKind::Audio, encode_audio_stop_ipc());
                    }
                    // CarPlay negotiates AirPlay `audioFormats` & microphone at `/info` connect time;
                    // cleanly bounce the active CarPlay session and immediately re-trigger so the new audio route takes effect.
                    if prev_cabin != cabin
                        && self.active.as_ref().is_some_and(|a| a.phone.protocol == ProtocolKind::CarPlay)
                    {
                        self.router.disconnect();
                        if let Some(active) = self.active.take() {
                            active.task.abort();
                            self.release_session();
                        }
                        let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                    }
                }
                return;
            }
            Request::SetProjectionMode(mode) => {
                if let Some(parsed) = ProjectionMode::parse(&mode) {
                    self.store.set_projection_mode(parsed);
                    self.cfg.carplay_enabled.send_replace(parsed.allows_carplay());
                    if self.active.is_none() {
                        self.connect_automatically();
                    }
                }
                return;
            }
            Request::SetHotspotEnabled(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let (Some(enabled), Some(tx)) = (enabled, &self.cfg.hotspot_control) {
                    let _ = tx.send(HotspotControl::SetEnabled(enabled));
                }
                return;
            }
            Request::SetShareCellular(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let (Some(enabled), Some(tx)) = (enabled, &self.cfg.hotspot_control) {
                    let _ = tx.send(HotspotControl::SetShareCellular(enabled));
                }
                return;
            }
            Request::SetAutoHotspot(val) => {
                let enabled = match val.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => Some(true),
                    "off" | "false" | "0" => Some(false),
                    _ => None,
                };
                if let Some(enabled) = enabled {
                    self.store.set_auto_hotspot(enabled);
                    if enabled
                        && matches!(*self.cfg.hotspot.borrow(), HotspotStatus::Off)
                        && let Some(tx) = &self.cfg.hotspot_control
                    {
                        let _ = tx.send(HotspotControl::SetEnabled(true));
                    }
                }
                return;
            }
            Request::SetDefaultLayout(val) => {
                if let Some(mode) = DrivingLayoutMode::parse(&val) {
                    let layout = mode.to_layout();
                    self.store.set_driving_layout(mode);
                    self.asked_disconnect = false;
                    self.bar_until = None;
                    if layout != HeadunitViewportLayout::RightSplit {
                        self.full_width_at = Some(Instant::now());
                    }
                    self.fanout.plugin_layout.send_replace(Some(encode_layout_ipc(layout)));
                    self.apply_car();
                }
                return;
            }
            Request::SetCarplayScale(val) => {
                if let Some(scale) = CarPlayScale::parse(&val) {
                    self.store.set_carplay_scale(scale);
                }
                return;
            }
            Request::Key(k) => {
                self.router.key(k);
                return;
            }
            Request::Hide => UiAction::Minimize,
            Request::Disconnect => UiAction::Disconnect,
            Request::Cancel => UiAction::Cancel,
            Request::Dismiss => UiAction::Dismiss,
            Request::HearPhone => UiAction::HearPhone,
            Request::Connect(id) => UiAction::Connect(id),
            Request::Forget(id) => UiAction::Forget(id),
        });
    }

    fn on_action(&mut self, action: UiAction) {
        match action {
            UiAction::Connect(device_id) => {
                // Either the same phone once more, or another one instead.
                self.disconnect();
                self.failure = None;
                self.retries.remove(&device_id);
                self.held_back.remove(&device_id);
                if let Some(phone) = self.phones.iter().find(|p| p.device_id == device_id && p.casting_enabled).cloned() {
                    self.start(phone);
                }
            }
            UiAction::Forget(device_id) => self.store.forget(&device_id),
            UiAction::Cancel | UiAction::Disconnect => {
                if let Some(id) = self.retrying_phone().map(|p| p.device_id.clone()) {
                    self.retries.remove(&id);
                    self.held_back.insert(id);
                }
                self.disconnect();
            }
            UiAction::Minimize => {
                self.bar_until = None;
                self.hint_until = None;
                self.router.cancel_touches();
                self.lift_keys();
                if let Some(k) = &mut self.keyboard {
                    let commands = k.stop_listening();
                    self.typed(Key::Type, commands);
                }
                self.minimized = true;
            }
            UiAction::Restore => {
                self.store.set_knows_tab();
                self.minimized = false;
            }
            UiAction::EnableHotspot => {
                if let Some(tx) = &self.cfg.hotspot_control {
                    let _ = tx.send(HotspotControl::SetEnabled(true));
                }
            }
            UiAction::Dismiss => self.failure = None,
            UiAction::HearPhone => {
                if self.silence() == Some(Silence::OtherSource) && self.switch.is_none_or(|(s, _)| s != Switch::Asked) {
                    let _ = self.cfg.switch_to_phone.send(());
                    self.bar_until = None;
                    self.silence_until = None;
                    self.switch = Some((Switch::Asked, Instant::now() + SWITCH_TAKES));
                }
            }
            UiAction::KnowSilence => {
                self.switch = None;
                self.silence_until = None;
                // A wrong setting is worth mentioning again; playing on the phone may be what the driver wants.
                if let (Some(Silence::OnThePhone), Some(active)) = (self.silence(), &self.active) {
                    self.store.set_silent_by_choice(&active.phone.device_id);
                }
            }
            UiAction::OpenBar => self.open_bar(),
            UiAction::CloseBar => {
                self.bar_until = None;
                self.asked_disconnect = false;
            }
            UiAction::Key(_) => {} // Keys come as `KeyboardTouch`.
            UiAction::AskDisconnect => {
                self.open_bar();
                self.asked_disconnect = true;
            }
            UiAction::SetLayout(layout) => {
                self.bar_until = None;
                self.asked_disconnect = false;
                self.store.set_knows_controls();
                if let Some(mode) = DrivingLayoutMode::from_layout(layout) {
                    self.store.set_driving_layout(mode);
                }
                self.full_width_at = Some(Instant::now()); // The driver does not have to wait.
                // The plugin answers with the layout it could actually apply.
                self.fanout.plugin_layout.send_replace(Some(encode_layout_ipc(layout)));
                self.apply_car();
            }
        }
    }

    // ---- typing --------------------------------------------------------------------------------------------------

    fn on_editor(&mut self, editor: Option<TextEditor>) {
        let Some(editor) = editor else {
            if self.keyboard.is_some() {
                self.keyboard_closes = Some((Instant::now() + EDITOR_GONE_AFTER, Closing::ByPhone));
            }
            return;
        };
        self.keyboard_closes = None;
        // Some apps report the same field again after every change of its text.
        if self.keyboard.as_ref().is_none_or(|k| k.editor != editor) {
            self.stop_listening();
            self.delete_again = None;
            let searches = self.store.searches(editor.app.as_deref().unwrap_or_default());
            self.keyboard = Some(Keyboard::new(editor, searches));
        }
    }

    fn typed(&mut self, key: Key, commands: Vec<ImeCommand>) {
        let entered = commands.iter().any(|c| match c {
            ImeCommand::Commit { then_action, .. } => *then_action,
            ImeCommand::Action(a) => !matches!(*a, "backspace" | "clear"),
            _ => false,
        });
        let mut commands = commands.into_iter();
        while let Some(command) = commands.next() {
            let cleared = command == ImeCommand::Action("clear");
            self.router.typing(command);
            if cleared {
                let (router, rest) = (self.router.clone(), commands.collect::<Vec<_>>());
                tokio::spawn(async move {
                    tokio::time::sleep(CLEARED_AFTER).await;
                    rest.into_iter().for_each(|c| router.typing(c));
                });
                break;
            }
        }
        self.watch_listening();
        match key {
            Key::Backspace => self.delete_again = Some(Instant::now() + DELETE_REPEATS_AFTER),
            Key::Hide => {
                self.router.typing(ImeCommand::Action("dismiss"));
                self.close_keyboard();
            }
            _ => {}
        }
        let Some(k) = self.keyboard.as_ref().filter(|_| entered) else { return };
        if let Some(search) = k.searched() {
            self.store.add_search(k.editor.app.as_deref().unwrap_or_default(), search);
        }
        if matches!(k.editor.action.as_str(), "search" | "go" | "done") {
            self.keyboard_closes = Some((Instant::now() + SEARCH_DONE_AFTER, Closing::Searched));
        }
    }

    fn watch_listening(&mut self) {
        self.listening = self.keyboard.as_ref().and_then(|k| {
            let (stage, patience) = (k.stage()?.clone(), k.patience()?);
            let words = k.view().voice.is_some_and(|v| !v.text.is_empty());
            match self.listening.take() {
                // Loudness is no progress.
                Some(known) if known.0 == stage && known.1 == words => Some(known),
                _ => Some((stage, words, Instant::now() + patience)),
            }
        });
    }

    fn stop_listening(&mut self) {
        if let Some(k) = &mut self.keyboard {
            k.stop_listening().into_iter().for_each(|c| self.router.typing(c));
        }
        self.listening = None;
    }

    fn on_typing_due(&mut self) {
        let now = Instant::now();
        if self.listening.take_if(|l| now >= l.2).is_some()
            && let Some(k) = &mut self.keyboard
        {
            let commands = k.out_of_patience();
            self.typed(Key::Enter, commands);
        }
        if let Some((_, why)) = self.keyboard_closes.filter(|(at, _)| now >= *at) {
            if why == Closing::Searched {
                // Otherwise the phone thinks the keyboard is still there, and does not ask for it at the next tap.
                self.router.typing(ImeCommand::Action("dismiss"));
            }
            self.close_keyboard();
        }
        if self.delete_again.is_some_and(|t| now >= t) {
            self.delete_again = None;
            if let Some(k) = self.keyboard.as_mut().filter(|k| k.deleting()) {
                let commands = k.press(Key::Backspace);
                self.typed(Key::Backspace, commands);
                self.delete_again = Some(now + DELETE_REPEATS_EVERY);
            }
        }
    }

    /// The window goes away under the fingers.
    fn lift_keys(&mut self) {
        self.delete_again = None;
        if let Some(k) = &mut self.keyboard {
            k.lift_all();
        }
    }

    fn close_keyboard(&mut self) {
        self.stop_listening();
        self.keyboard = None;
        self.keyboard_closes = None;
        self.delete_again = None;
    }

    /// Only over the phone's picture: every other screen is the car's own and has nothing to type into.
    fn keyboard_view(&self) -> Option<KeyboardView> {
        let playing = self.active.as_ref().is_some_and(|a| a.phase == Phase::Playing);
        self.keyboard.as_ref().filter(|_| playing && !self.minimized).map(Keyboard::view)
    }

    fn bluetooth(&self) -> Bluetooth {
        self.cfg.car.borrow().as_ref().map_or(Bluetooth::Unknown, |r| r.bluetooth.clone())
    }

    /// To the phone whose picture is on the screen.
    fn link(&self) -> LinkHealth {
        self.active.as_ref().filter(|a| a.phase == Phase::Playing).map_or(LinkHealth::Good, |a| a.link)
    }

    fn sound(&self) -> Sound {
        self.cfg.car.borrow().as_ref().map_or_else(Sound::default, |r| r.sound)
    }

    fn effective_audio_policy(&self) -> AudioRoutingPolicy {
        match self.store.cabin_audio() {
            Some(true) => AudioRoutingPolicy::CabinPipeWire,
            Some(false) => AudioRoutingPolicy::BluetoothSafe,
            None => self.cfg.audio_policy,
        }
    }

    /// Why the phone on the screen is not heard in the car, as far as that is certain.
    fn silence(&self) -> Option<Silence> {
        let active = self.active.as_ref().filter(|a| a.phase == Phase::Playing)?;
        match active.phone.protocol {
            ProtocolKind::CarPlay | ProtocolKind::Evui | ProtocolKind::CarLife
                if self.effective_audio_policy() == AudioRoutingPolicy::CabinPipeWire =>
            {
                None
            }
            _ if active.muted => Some(Silence::Muted),
            _ => match (self.bluetooth(), self.sound()) {
                (Bluetooth::Off, _) => Some(Silence::OnThePhone),
                (Bluetooth::On(_), Sound { source: Source::Other, phone_plays: true, .. }) => Some(Silence::OtherSource),
                _ => None,
            },
        }
    }

    /// Says "done" only when the car itself names the phone as what it plays.
    fn watch_switch(&mut self) {
        let Some((switch, until)) = self.switch else { return };
        let now = Instant::now();
        if self.active.as_ref().is_none_or(|a| a.phase != Phase::Playing) {
            self.switch = None;
        } else if switch != Switch::Done && self.sound().source == Source::Phone {
            self.switch = Some((Switch::Done, now + SWITCH_DONE_SHOWN));
        } else if now >= until {
            self.switch = (switch == Switch::Asked).then_some((Switch::Failed, now + SILENCE_SHOWN));
        }
    }

    fn watch_silence(&mut self) {
        let now = Instant::now();
        if self.silence_until.is_some_and(|t| now >= t) {
            self.silence_until = None;
        }
        let Some(silence) = self.silence() else {
            self.silence_since = None;
            self.silence_until = None;
            return;
        };
        let since = match self.silence_since {
            Some((known, since)) if known == silence => since,
            _ => {
                self.silence_until = None;
                self.silence_since.insert((silence, now)).1
            }
        };
        let settles = if silence == Silence::OtherSource { OTHER_SOURCE_SETTLES } else { SILENCE_SETTLES };
        let busy = self.bar_until.is_some() || self.hint_until.is_some();
        let seen = !self.minimized && self.link() != LinkHealth::Silent && self.switch.is_none() && !busy && self.vehicle.layout != HeadunitViewportLayout::Hidden;
        if !seen || now.duration_since(since) < settles {
            return;
        }
        let id = self.active.as_ref().map(|a| a.phone.device_id.clone()).unwrap_or_default();
        let accepted = silence == Silence::OnThePhone && self.store.is_silent_by_choice(&id);
        let told = (id, silence);
        if !accepted && self.silence_told.as_ref() != Some(&told) {
            self.silence_told = Some(told);
            self.silence_until = Some(now + SILENCE_SHOWN);
        }
    }

    fn open_bar(&mut self) {
        self.silence_until = None;
        self.hint_until = None;
        self.asked_disconnect = false;
        self.bar_until = Some(Instant::now() + BAR_TIMEOUT);
    }

    /// The window has three sizes on one axis: full width, right split, put away. Each pull is one step.
    fn on_pull(&mut self, smaller: bool) {
        let split = self.vehicle.layout == HeadunitViewportLayout::RightSplit;
        let action = match (smaller, self.minimized) {
            (true, true) => return,
            (true, false) if split => UiAction::Minimize,
            (true, false) => UiAction::SetLayout(HeadunitViewportLayout::RightSplit),
            (false, true) => UiAction::Restore,
            (false, false) if !split => return,
            (false, false) if self.width() == Width::Free => UiAction::SetLayout(HeadunitViewportLayout::FullWidth),
            // The bar says why nothing happens.
            (false, false) => UiAction::OpenBar,
        };
        self.store.set_knows_controls();
        self.hint_until = None;
        self.on_action(action);
    }

    /// A phone held upright only needs a strip at the right edge.
    fn slim(&self) -> bool {
        self.upright && self.active.as_ref().is_some_and(|a| a.phase == Phase::Playing)
    }

    fn width(&self) -> Width {
        let car = self.cfg.car.borrow();
        if self.plugin_attached {
            Width::Free
        } else if self.vehicle.driver_alert_active {
            Width::WhenParked
        } else if car.as_ref().is_some_and(|r| r.gear_strip) {
            Width::WhenBrakeReleased
        } else if self.slim() {
            Width::WhenSideways
        } else if self.vehicle.gear == VehicleGear::Park
            || (matches!(self.vehicle.gear, VehicleGear::Drive | VehicleGear::Neutral)
                && car.as_ref().is_some_and(|r| r.speed_fresh))
        {
            Width::Free
        } else {
            Width::WhenParked
        }
    }

    /// The phone whose dropped link is about to be retried, while it is waiting for its turn.
    fn retrying_phone(&self) -> Option<&FoundPhone> {
        self.phones.iter().find(|p| self.retries.contains_key(&p.device_id))
    }

    fn effort(&self, device_id: &str) -> Effort {
        match self.retries.get(device_id) {
            None => Effort::First,
            Some(r) if r.attempts < STRUGGLING_FROM => Effort::Again,
            Some(_) => Effort::Struggling,
        }
    }

    fn full_view(&mut self) -> FullView {
        if !self.minimized {
            self.tab_label = None; // Put away again, it starts wide: that is where the window went.
            return self.page();
        }
        if self.page_open {
            // The page has the same words and more; a wide tab would only lie on top of them.
            return match self.page() {
                FullView::Guide { .. } => FullView::Gone,
                FullView::Hidden => FullView::ThinTab(Lamp::Projecting),
                FullView::Failed { .. } | FullView::WaitingPicture { wait: Wait::Trouble(_) | Wait::Overdue(_), .. } => FullView::ThinTab(Lamp::Trouble),
                _ => FullView::ThinTab(Lamp::Off),
            };
        }
        let view = self.tab();
        let FullView::Tab(label) = view else { return view };
        let since = match self.tab_label {
            Some((shown, since)) if shown == label => since,
            _ => self.tab_label.insert((label, Instant::now())).1,
        };
        let has_page = self.cfg.requests.is_some();
        if since.elapsed() >= TAB_SETTLES {
            // With nothing going on, the page is the way in, and the screen belongs to the car.
            if label == TAB_IDLE && has_page {
                return FullView::Gone;
            }
            return FullView::ThinTab(match label {
                TAB_PROJECTING => Lamp::Projecting,
                TAB_NO_PICTURE | TAB_STOPPED | TAB_FAILED => Lamp::Trouble,
                _ => Lamp::Off,
            });
        }
        let introduce = |title: &str| FullView::Notice { title: title.into(), detail: "点一下打开，按住可上下移动".into() };
        match label {
            TAB_IDLE if has_page => {
                if self.store.knows_tab() || !self.store.phones().is_empty() {
                    return view;
                }
                FullView::Notice { title: "EVUI 已准备好".into(), detail: "手机连上后，画面会自动出现".into() }
            }
            TAB_IDLE if !self.store.knows_tab() => introduce("EVUI 在这里"),
            TAB_PROJECTING if !self.store.knows_tab() => introduce("投屏收在这里"),
            _ => view,
        }
    }

    /// Put away, the tab still says what the driver has to know, most of all that the phone is waiting for an answer.
    fn tab(&self) -> FullView {
        let notice = |title: &str, detail: &str| FullView::Notice { title: title.to_owned(), detail: detail.to_owned() };
        let explain = |trouble: &Trouble, name: &str| notice(&trouble.advice(name).title, "点这里看怎么办");
        match self.page() {
            FullView::Hidden => FullView::Tab(TAB_PROJECTING),
            FullView::Approval { name } => notice("请在手机上点“允许连接”", &name),
            FullView::Connecting { name, effort: Effort::First } => notice("正在连接", &name),
            FullView::Connecting { .. } => FullView::Tab("重连中"),
            FullView::WaitingPicture { name, wait: Wait::Trouble(t) } if self.active.as_ref().is_some_and(|a| a.since.elapsed() < TROUBLE_NOTICE) => {
                explain(&t, &name)
            }
            FullView::WaitingPicture { wait: Wait::Trouble(_) | Wait::Overdue(_), .. } => FullView::Tab(TAB_NO_PICTURE),
            FullView::WaitingPicture { .. } if self.active.as_ref().is_some_and(|a| self.retries.contains_key(&a.phone.device_id)) => {
                FullView::Tab("重连中")
            }
            FullView::WaitingPicture { name, .. } => notice("正在连接", &name),
            FullView::Failed { name, trouble, .. } if self.failure.as_ref().is_some_and(|f| f.at.elapsed() < TROUBLE_NOTICE) => {
                explain(&trouble, &name)
            }
            FullView::Failed { trouble, .. } => FullView::Tab(if trouble.ended_casting() { TAB_STOPPED } else { TAB_FAILED }),
            _ => FullView::Tab(TAB_IDLE),
        }
    }

    fn page(&self) -> FullView {
        if let Some(a) = &self.active {
            let name = a.phone.name.clone();
            return match a.phase {
                Phase::Connecting => FullView::Connecting { name, effort: self.effort(&a.phone.device_id) },
                Phase::Approval => FullView::Approval { name },
                Phase::WaitingPicture => {
                    let known = self.phones.iter().any(|p| p.device_id == a.phone.device_id);
                    let wait = match &a.trouble {
                        Some(t) => Wait::Trouble(t.clone()),
                        None if a.since.elapsed() < PICTURE_OVERDUE => Wait::Soon,
                        None => Wait::Overdue(known.then(|| a.phone.device_id.clone())),
                    };
                    FullView::WaitingPicture { name, wait }
                }
                Phase::Playing => FullView::Hidden,
            };
        }
        if let Some(f) = &self.failure {
            return FullView::Failed { device_id: f.device_id.clone(), name: f.name.clone(), trouble: f.trouble.clone() };
        }
        if let Some(p) = self.retrying_phone() {
            return FullView::Connecting { name: p.name.clone(), effort: self.effort(&p.device_id) };
        }
        let mut rows: Vec<PhoneRow> = self
            .phones
            .iter()
            .map(|p| PhoneRow {
                device_id: p.device_id.clone(),
                name: p.name.clone(),
                status: if p.casting_enabled { "已连上车机" } else { "请在手机上点“开始投屏”" }.to_owned(),
                present: true,
                can_connect: p.casting_enabled,
                can_forget: false,
            })
            .collect();
        for k in self.store.phones() {
            // CarLife phones have no identity to remember, so every stored entry is an EVUI phone.
            if !self.phones.iter().any(|p| p.device_id == k.device_id) {
                rows.push(PhoneRow {
                    device_id: k.device_id.clone(),
                    name: k.name.clone(),
                    status: "未连上车机".to_owned(),
                    present: false,
                    can_connect: false,
                    can_forget: true,
                });
            }
        }
        FullView::Guide { hotspot: self.cfg.hotspot.borrow().clone(), phones: rows, joined: self.joined }
    }

    fn overlay_view(&self) -> OverlayView {
        match (self.switch, self.silence()) {
            _ if self.minimized => OverlayView::Hidden,
            // It is in the middle, where it would lie on the bar. That says the same.
            _ if self.link() == LinkHealth::Silent => if self.bar_until.is_some() { OverlayView::Hidden } else { OverlayView::NoAnswer },
            (Some((switch, _)), _) => OverlayView::Switch(switch),
            (None, Some(silence)) if self.silence_until.is_some() => OverlayView::Silence(silence),
            _ => OverlayView::Hidden,
        }
    }

    fn side_cluster_view(&self) -> SideCluster {
        let car = self.cfg.car.borrow();
        let (rhd, t) = car
            .as_ref()
            .map(|r| (r.right_hand_drive, r.telemetry))
            .unwrap_or_else(|| (false, VehicleTelemetry::default()));
        let speed = t.speed_mps.filter(|v| v.is_finite() && *v >= 0.0).map(|mps| {
            let scaled = if t.speed_unit_mph { mps / 0.44704 } else { mps * 3.6 };
            scaled.round().clamp(0.0, 999.0) as u16
        });
        let convert_kph = |kph: u16| -> u16 {
            if t.speed_unit_mph {
                (f32::from(kph) / 1.609344).round() as u16
            } else {
                kph
            }
        };
        SideCluster {
            gear: self.vehicle.gear,
            speed,
            speed_unit_mph: t.speed_unit_mph,
            left_turn_signal: t.left_turn_signal,
            right_turn_signal: t.right_turn_signal,
            autopilot_active: t.autopilot_active,
            cruise_set: t.cruise_set_kph.map(convert_kph),
            speed_limit: t.speed_limit_kph.map(convert_kph),
            soc_percent: t.soc_percent.map(|s| s.round().clamp(0.0, 100.0) as u8),
            rated_range_km: t.rated_range_km.map(|km| {
                let display = if t.speed_unit_mph { km / 1.609344 } else { km };
                display.round().clamp(0.0, 9999.0) as u16
            }),
            charging: t.charging.unwrap_or(false),
            power_kw: t.power_kw,
            right_hand_drive: rhd,
            disconnect: match &self.active {
                Some(a) if a.phase == Phase::Playing => {
                    if self.asked_disconnect {
                        Disconnect::Asked
                    } else {
                        Disconnect::Offered
                    }
                }
                _ => Disconnect::Unavailable,
            },
            link_weak: self.link() == LinkHealth::Weak,
        }
    }

    fn edge_view(&self) -> EdgeView {
        if self.minimized {
            return EdgeView::Hidden;
        }
        if self.vehicle.layout == HeadunitViewportLayout::SideCluster {
            return EdgeView::Cluster(self.side_cluster_view());
        }
        if self.bar_until.is_none() {
            return if self.hint_until.is_some() && self.link() != LinkHealth::Silent { EdgeView::Hint } else { EdgeView::Grip };
        }
        EdgeView::Bar(Bar {
            layout: self.vehicle.layout,
            width: self.width(),
            disconnect: match &self.active {
                // The other screens have their own button for it.
                Some(a) if a.phase == Phase::Playing => if self.asked_disconnect { Disconnect::Asked } else { Disconnect::Offered },
                _ => Disconnect::Unavailable,
            },
            hint: match (self.link(), self.silence()) {
                (LinkHealth::Silent, _) => Some(ui::HINT_NO_ANSWER),
                _ if !self.store.knows_controls() => Some(ui::HINT_DRAG),
                (_, Some(silence)) => Some(silence.words()[2]),
                (LinkHealth::Weak, None) => Some(ui::HINT_WEAK),
                (LinkHealth::Good, None) => None,
            },
            hint_switches: self.store.knows_controls() && self.link() != LinkHealth::Silent && self.silence() == Some(Silence::OtherSource),
        })
    }

    fn refresh_screen(&mut self) {
        let publish = |channel: &watch::Sender<bytes::Bytes>, surface: u8, r: &Rendered| {
            channel.send_replace(encode_ui_surface_ipc(surface, r.width, r.height, &r.pixels));
        };
        let (view, dark) = (self.full_view(), self.vehicle.dark_mode);
        let layout = if view == FullView::Gone { HeadunitViewportLayout::Hidden } else { self.vehicle.layout };
        let rhd = self.cfg.car.borrow().as_ref().is_some_and(|r| r.right_hand_drive);
        let place = encode_window_ipc_rhd(
            layout,
            ui::tab_size(&view),
            self.store.tab_y(),
            ui::backdrop(dark),
            self.link() == LinkHealth::Silent,
            rhd,
        );
        if self.shown_window.as_ref() != Some(&place) {
            // Until the presenter reports the new size, draw for the size it was asked for.
            if let (false, Some((w, h))) = (self.minimized, self.vehicle.layout.dimensions()) {
                self.window = (w as u16, h as u16);
            }
            self.fanout.presenter_layout.send_replace(Some(place.clone()));
            self.shown_window = Some(place);
        }
        let full = (view, self.window, dark);
        if full.0 != FullView::Gone && self.shown_full.as_ref() != Some(&full) {
            let r = ui::render_full(&full.0, full.1.0, full.1.1, full.2);
            publish(&self.fanout.full, SURFACE_FULL, &r);
            self.full_hits = r.hits;
            self.shown_full = Some(full);
        }
        let overlay = (self.overlay_view(), dark);
        if self.shown_overlay != Some(overlay) {
            let r = ui::render_overlay(overlay.0, dark);
            publish(&self.fanout.overlay, SURFACE_OVERLAY, &r);
            self.overlay_hits = r.hits;
            self.shown_overlay = Some(overlay);
        }
        let edge = (self.edge_view(), dark);
        if self.shown_edge != Some(edge) {
            let r = ui::render_edge(edge.0, dark);
            publish(&self.fanout.edge, SURFACE_EDGE, &r);
            self.edge_hits = r.hits;
            self.shown_edge = Some(edge);
        }
        let keyboard = self.keyboard_view().map(|k| (k, dark));
        if self.shown_keyboard != keyboard {
            let r = keyboard.as_ref().map_or_else(Rendered::empty, |(k, _)| ui::keyboard::render_keyboard(k, dark));
            publish(&self.fanout.keyboard, SURFACE_KEYBOARD, &r);
            self.keyboard_hits = r.hits;
            self.shown_keyboard = keyboard;
        }
        if self.cfg.status_file.is_some() {
            let status = self.app_status();
            self.cfg.status_file.as_mut().expect("checked").update(status);
        }
    }

    fn status_page(&self, blind: bool) -> Page {
        if blind {
            return Page {
                title: "读不到车辆挡位".into(),
                body: "为了不挡住倒车影像，投屏窗口暂时隐藏。读到后会自动显示，踩一下刹车通常就能读到。".into(),
                ..Page::default()
            };
        }
        if let Some(page) = ui::page(&self.page()) {
            return page;
        }
        let button = |label, primary, confirm, request| PageButton { label, primary, confirm, request };
        let active = self.active.as_ref();
        let other_source = self.silence() == Some(Silence::OtherSource);
        Page {
            title: active.map(|a| a.phone.name.clone()).unwrap_or_default(),
            body: "正在投屏".into(),
            warning: self.silence().is_some() || self.link() != LinkHealth::Good,
            note: match (self.silence(), self.bluetooth()) {
                _ if self.link() == LinkHealth::Silent => format!("{}。", ui::NO_ANSWER.join("。")),
                _ if self.switch.is_some_and(|(s, _)| s != Switch::Done) => self.switch.map(|(s, _)| s.words().join("。") + "。").unwrap_or_default(),
                (Some(silence), _) => {
                    let [title, detail, _] = silence.words();
                    format!("{title}。{detail}。")
                }
                _ if self.link() == LinkHealth::Weak => format!("{}。", ui::HINT_WEAK),
                (None, Bluetooth::On(name)) if !name.is_empty() => format!("声音走车机蓝牙，来自“{name}”。"),
                _ => String::new(),
            },
            since_ms: active.and_then(|a| a.picture_since_ms),
            buttons: [
                other_source.then(|| button("切到手机声音", true, None, Request::HearPhone)),
                Some(if self.minimized {
                    button("显示画面", !other_source, None, Request::Open)
                } else {
                    button("收起画面", false, None, Request::Hide)
                }),
                Some(button("断开", false, Some("确认断开"), Request::Disconnect)),
            ]
            .into_iter()
            .flatten()
            .collect(),
            ..Page::default()
        }
    }

    fn app_status(&self) -> AppStatus {
        let playing = self.active.as_ref().is_some_and(|a| a.phase == Phase::Playing);
        let blind = self.vehicle.gear == VehicleGear::Unknown;
        let message = match (self.page(), &self.active) {
            _ if blind => "读不到车辆挡位，为了不挡住倒车影像，投屏窗口暂时隐藏".to_owned(),
            (
                FullView::Failed { name, trouble, .. } | FullView::WaitingPicture { name, wait: Wait::Trouble(trouble) },
                _,
            ) => {
                let advice = trouble.advice(&name);
                format!("{}。{}", advice.title, advice.body)
            }
            (_, Some(a)) => match a.phase {
                Phase::Playing => "正在投屏".to_owned(),
                Phase::Approval => "请在手机上允许连接".to_owned(),
                Phase::Connecting => "正在连接手机".to_owned(),
                Phase::WaitingPicture => "正在等待手机画面".to_owned(),
            },
            (FullView::Guide { phones, joined, .. }, _) if joined || phones.iter().any(|p| p.present) => {
                "手机已连上，在 EVUI 里点“开始投屏”".to_owned()
            }
            _ => "等待手机接入".to_owned(),
        };
        let hotspot_now = self.cfg.hotspot.borrow().clone();
        let hotspot_ready = matches!(hotspot_now, HotspotStatus::Ready { .. });
        let mode = self.store.projection_mode();
        let mode_allows_carplay = mode.allows_carplay();
        let bt = self.cfg.carplay_bt_status.borrow();
        let paired_count = self.cfg.carplay_pairings.count();
        let carplay = (!bt.bt_type.is_empty()).then(|| {
            let ready = bt.bluez_ready && bt.mfi_ready && hotspot_ready && mode_allows_carplay && !bt.held_back;
            let (stage, detail) = if !bt.bluez_ready || bt.active_stage == "switching" || bt.active_stage == "switch_error" {
                (bt.active_stage.clone(), bt.detail.clone())
            } else if !bt.mfi_ready {
                ("need_mfi".to_owned(), bt.detail.clone())
            } else if !hotspot_ready {
                let why = match &hotspot_now {
                    HotspotStatus::Off => "蓝牙与 MFi 芯片已就绪；请先开启车机 5 GHz 热点，开启后用 iPhone 连原车蓝牙即可自动拉起无线 CarPlay（无需手机开热点或扫码）".to_owned(),
                    HotspotStatus::Starting => "蓝牙与 MFi 芯片已就绪，正在等待车机 5 GHz 热点启动…".to_owned(),
                    HotspotStatus::Waiting(w) => format!("蓝牙与 MFi 芯片已就绪，但车机 5 GHz 热点暂不可用：{w}"),
                    HotspotStatus::Unsupported(w) => format!("无线 CarPlay 依赖车机 5 GHz 热点：{w}"),
                    HotspotStatus::Ready { .. } => unreachable!(),
                };
                ("need_hotspot".to_owned(), why)
            } else if !mode_allows_carplay {
                (
                    "paused_by_mode".to_owned(),
                    "当前已锁定为其他投屏模式；切回「无线 CarPlay」或「自动识别」即可自动拉起".to_owned(),
                )
            } else if bt.held_back {
                (
                    "held_back".to_owned(),
                    "已手动断开无线 CarPlay，不会自动弹回；点「重新拉起无线 CarPlay」可立刻重连".to_owned(),
                )
            } else {
                (bt.active_stage.clone(), bt.detail.clone())
            };
            CarPlayInfo {
                bt_type: bt.bt_type.clone(),
                bluez_ready: bt.bluez_ready,
                can_switch_bluez: bt.can_switch_bluez,
                bt_overridden: bt.bt_overridden,
                bt_mac: bt.bt_mac.clone(),
                mfi_source: bt.mfi_source.clone(),
                mfi_ready: bt.mfi_ready,
                hotspot_ready,
                ready,
                connected_phone: bt.connected_phone.clone(),
                held_back: bt.held_back,
                paired_count,
                stage,
                detail,
            }
        });
        let audio_mode = match self.effective_audio_policy() {
            AudioRoutingPolicy::CabinPipeWire => "cabin_pipewire",
            AudioRoutingPolicy::BluetoothSafe => "bluetooth_safe",
        };
        let pref_layout = self.store.driving_layout();
        let default_layout = pref_layout.as_str();
        let active_layout = if self.minimized { "hidden" } else { self.vehicle.layout.as_str() };
        let layout_note = if pref_layout != DrivingLayoutMode::RightSplit
            && self.vehicle.layout == HeadunitViewportLayout::RightSplit
            && matches!(self.vehicle.gear, VehicleGear::Drive | VehicleGear::Neutral)
        {
            let car = self.cfg.car.borrow();
            if car.as_ref().is_some_and(|r| r.warning || r.camera_on_the_left || r.gear_strip) {
                Some("盲区/告警避让中，已暂时缩回原车分屏".to_owned())
            } else if !car.as_ref().is_some_and(|r| r.speed_fresh) {
                Some("车速心跳暂未就绪，已安全退回原车分屏".to_owned())
            } else {
                None
            }
        } else {
            None
        };
        let active_protocol = self.active.as_ref().map_or("", |a| match a.phone.protocol {
            ProtocolKind::CarPlay => "carplay",
            ProtocolKind::Evui => "evui",
            ProtocolKind::CarLife => "carlife",
        });
        AppStatus {
            state: match (blind, playing) {
                (true, _) => AppState::Error,
                (false, true) => AppState::Projecting,
                (false, false) => AppState::Ready,
            },
            message,
            projection_mode: mode.as_str(),
            auto_hotspot: self.store.auto_hotspot(),
            audio_mode,
            default_layout,
            active_layout,
            layout_note,
            carplay_scale: self.store.carplay_scale().as_str(),
            hotspot: HotspotInfo::from_status(
                &hotspot_now,
                self.cfg.hotspot_control.is_some(),
                self.cfg.external_hotspot,
                *self.cfg.hotspot_share_cellular.borrow(),
            ),
            phone: PhoneInfo {
                name: self.active.as_ref().map(|a| a.phone.name.clone()).unwrap_or_default(),
                connected: self.active.is_some(),
                protocol: active_protocol,
            },
            page: self.status_page(blind),
            carplay,
            guidance: self.guidance.clone(),
        }
    }
}
