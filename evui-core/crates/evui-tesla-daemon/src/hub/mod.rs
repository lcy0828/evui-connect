//! Decides which phone projects, reconnects when the link drops, and what the driver sees meanwhile.
//!
//! All decisions happen on one task, so there is never more than one session drawing on the screen.
//! Disk I/O (`status.json`, `request.json`, `page.json`, `receiver.json`) runs on non-blocking background workers.

mod input_actions;
mod typing_audio;
mod views;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use evui_android_auto::{AndroidAutoError, AndroidAutoSessionConfig, run_android_auto_session};
use evui_carlife::{CarLifeError, CarLifeFormat, run_wireless_carlife_session_with_options};
use evui_carplay::airplay_info::{CarPlayStatusBarEdge, EnhancedCarPlayDisplaySpec};
use evui_carplay::crypto::AccessoryIdentity;
use evui_carplay::pairing::PairingStore;
use evui_carplay::rtsp::{CarPlayRtspOptions, CarPlaySessionCommand, run_carplay_rtsp_session_with_options};
use evui_carplay::vehicle_telemetry::CarPlayGpsMode;
use evui_media_bus::{
    HeadunitViewportLayout, LinkHealth, NowPlayingSnapshot, PhoneCallState, ProtocolKind,
    RouteGuidanceSnapshot, SessionLifecycle, VehicleGear, VehicleStateSnapshot, VehicleTelemetry,
};
use evui_proto::{
    EvuiClientCommand, EvuiProtoError, EvuiSessionConfig, EvuiSessionEnd, now_epoch_ms,
    run_evui_session,
};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::AudioRoutingPolicy;
use crate::carplay_bt::{AaBtStatus, CarPlayBtControl, CarPlayBtStatus};
use crate::diagnostics::LogRingBuffer;
use crate::error_report::ErrorReporter;
use crate::evuios_feed::WheelControlState;
use crate::fanout::{ClientEvent, Fanout, HudRawCounters};
use crate::keyboard::{Key, Keyboard, KeyboardView, Stage};
use crate::link_scan::{FoundPhone, Scan};
use crate::mfi_manager::SharedMfi;
use crate::mfi_upload::MfiUploadHandle;
use crate::session::{Router, SessionCommands, SessionEnd, SessionEvent, SessionId, SessionSink};
use crate::softap::{HotspotControl, HotspotStatus};
use crate::status::{Request, RequestFile, StatusFile};
use crate::store::{CarPlayDockPosition, DeviceStore, ProjectionMode, RememberedPhone};
use crate::trouble::Trouble;
use crate::ui::{DebugHudStats, EdgeView, FullView, OverlayView, Silence, Switch, UiAction};
use crate::vehicle::{CarReading, Source, decide};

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
const QUICK_SETTINGS_TIMEOUT: Duration = Duration::from_secs(25);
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
    /// Adaptive D-Bus polling tier control (`true` = 150ms active poll, `false` = 1500ms idle standby).
    pub car_poll_active: Option<watch::Sender<bool>>,
    /// Makes the car play the phone.
    pub switch_to_phone: mpsc::UnboundedSender<()>,
    /// Optional non-toggling native Tesla media pause channel (used when cabin media plays over native audio).
    pub pause_native_media: Option<mpsc::UnboundedSender<()>>,
    pub carplay_identity: AccessoryIdentity,
    pub carplay_pairings: PairingStore,
    pub carplay_mfi: SharedMfi,
    pub carplay_bt_mac: watch::Receiver<Option<String>>,
    pub carplay_bt_status: watch::Receiver<CarPlayBtStatus>,
    pub aa_bt_status: watch::Receiver<AaBtStatus>,
    pub carplay_bt_control: mpsc::UnboundedSender<CarPlayBtControl>,
    pub carplay_enabled: watch::Sender<bool>,
    pub android_auto_enabled: watch::Sender<bool>,
    pub scan_mode: watch::Sender<ProjectionMode>,
    pub carplay_restart: watch::Sender<u64>,
    pub scan_restart: watch::Sender<u64>,
    pub suppress_carlife_tcp: Option<watch::Sender<std::collections::BTreeSet<Ipv4Addr>>>,
    pub carplay_no_auto_macs: watch::Sender<HashSet<String>>,
    pub carplay_airplay_active: Arc<AtomicBool>,
    pub android_auto_active: Arc<AtomicBool>,
    pub android_auto_port: u16,
    pub android_auto_cert_dir: Option<PathBuf>,
    pub carplay_port_range: Option<RangeInclusive<u16>>,
    pub audio_policy: AudioRoutingPolicy,
    pub status_file: Option<StatusFile>,
    /// Taps on the EvuiOS page; without it there is no page.
    pub requests: Option<RequestFile>,
    /// Directory where `files.write` / `files.read` live (`diagnostics.txt` export target).
    pub upload_dir: PathBuf,
    /// Runtime directory (`$EVUIOS_RUNTIME_DIR`) for reading bounded `presenter-errors.log`.
    pub runtime_dir: Option<PathBuf>,
    /// Bounded in-memory tracing log ring buffer for one-click sanitized diagnostics export.
    pub diagnostics_ring: LogRingBuffer,
    /// Automatic & on-demand sanitized crash/error reporter to the EVUI backend.
    pub error_reporter: ErrorReporter,
    /// Optional steering-wheel state sync to EvuiOS (voice capture, call state, nav prompt volume).
    pub wheel_state: Option<watch::Sender<WheelControlState>>,
    /// Optional graceful shutdown signal so `Hub` flushes `DeviceStore` synchronously before SIGTERM exit.
    pub shutdown: Option<watch::Receiver<bool>>,
}

pub(super) enum BgResult {
    DiagnosticsExported(Result<usize, String>),
    MfiImported(crate::mfi_manager::MfiStatusSummary),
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
    negotiated_layout: Option<HeadunitViewportLayout>,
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
    protocol: ProtocolKind,
    trouble: Trouble,
    at: Instant,
}

/// Rolling 10s (20 × 500 ms) video performance telemetry tracker for the real-time Debug HUD.
#[derive(Default)]
pub(super) struct DebugHudTracker {
    prev: HudRawCounters,
    last_sample: Option<Instant>,
    pub(super) fps: u8,
    pub(super) latency_ms: u16,
    pub(super) bitrate_tenths_mbps: u16,
    pub(super) dropped_pct: u8,
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) codec_hevc: bool,
    pub(super) fps_hist: [u8; 20],
    pub(super) lat_hist: [u8; 20],
}

impl DebugHudTracker {
    pub(super) fn reset(&mut self, baseline: HudRawCounters) {
        *self = Self {
            prev: baseline,
            last_sample: Some(Instant::now()),
            ..Self::default()
        };
    }

    pub(super) fn sample_if_due(&mut self, cur: HudRawCounters) {
        let now = Instant::now();
        let Some(prev_at) = self.last_sample else {
            self.prev = cur;
            self.last_sample = Some(now);
            return;
        };
        let dt = now.saturating_duration_since(prev_at);
        if dt < Duration::from_millis(480) {
            return;
        }
        let secs = dt.as_secs_f64().max(0.1);
        let d_shown = cur.shown.saturating_sub(self.prev.shown);
        let d_decoded = cur.decoded.saturating_sub(self.prev.decoded);
        let d_arrived = cur.arrived.saturating_sub(self.prev.arrived);
        let d_dropped = cur.dropped.saturating_sub(self.prev.dropped);
        let d_bytes = cur.bytes.saturating_sub(self.prev.bytes);
        let d_lat = (cur.latency_ms - self.prev.latency_ms).max(0.0);

        let frames = if d_shown > 0 { d_shown } else { d_arrived };
        self.fps = ((frames as f64) / secs).round().clamp(0.0, 120.0) as u8;
        self.latency_ms = if d_decoded > 0 {
            (d_lat / d_decoded as f64).round().clamp(0.0, 999.0) as u16
        } else {
            0
        };
        let mbps_tenths = ((d_bytes as f64 * 8.0) / 1_000_000.0 / secs * 10.0)
            .round()
            .clamp(0.0, 999.0) as u16;
        self.bitrate_tenths_mbps = mbps_tenths;
        self.dropped_pct = if d_arrived > 0 {
            ((d_dropped as f64 * 100.0) / d_arrived as f64).round().clamp(0.0, 100.0) as u8
        } else {
            0
        };
        self.fps_hist.copy_within(1.., 0);
        self.fps_hist[19] = self.fps;
        self.lat_hist.copy_within(1.., 0);
        self.lat_hist[19] = self.latency_ms.min(u16::from(u8::MAX)) as u8;
        self.prev = cur;
        self.last_sample = Some(now);
    }

    pub(super) fn stats(&self, protocol: ProtocolKind, link: LinkHealth) -> DebugHudStats {
        DebugHudStats {
            fps: self.fps,
            latency_ms: self.latency_ms,
            bitrate_tenths_mbps: self.bitrate_tenths_mbps,
            dropped_pct: self.dropped_pct,
            width: self.width,
            height: self.height,
            codec_hevc: self.codec_hevc,
            protocol: match protocol {
                ProtocolKind::CarPlay => 0,
                ProtocolKind::AndroidAuto => 1,
                ProtocolKind::Evui => 2,
                ProtocolKind::CarLife => 3,
            },
            link_health: match link {
                LinkHealth::Good => 0,
                LinkHealth::Weak => 1,
                LinkHealth::Silent => 2,
            },
            fps_hist: self.fps_hist,
            lat_hist: self.lat_hist,
        }
    }
}

pub struct Hub {
    cfg: HubConfig,
    store: DeviceStore,
    fanout: Arc<Fanout>,
    router: Arc<Router>,
    busy: watch::Sender<bool>,
    session_tx: mpsc::UnboundedSender<(SessionId, SessionEvent)>,
    session_rx: Option<mpsc::UnboundedReceiver<(SessionId, SessionEvent)>>,
    bg_tx: mpsc::UnboundedSender<BgResult>,
    bg_rx: Option<mpsc::UnboundedReceiver<BgResult>>,
    last_semantic_key: Option<(evui_media_bus::SemanticKey, Instant)>,
    next_id: SessionId,
    has_page: bool,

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
    carplay_gps_mode: watch::Sender<CarPlayGpsMode>,
    phone_state: PhoneCallState,
    guidance: Option<RouteGuidanceSnapshot>,
    now_playing: Option<NowPlayingSnapshot>,
    diagnostics_exported_ms: Option<u64>,
    diagnostics_error: Option<String>,
    protocol_notice: Option<String>,
    protocol_notice_ms: Option<u64>,
    prompt_until: Option<Instant>,
    cabin_audio_live: Arc<AtomicBool>,
    last_native_pause_at: Option<Instant>,
    full_width_at: Option<Instant>,
    /// Active non-critical driver alert bits explicitly covered by tapping FullWidth/SideCluster.
    manual_covered_mask: u32,
    /// When `auto_restore == false`, new rides start in `RightSplit` until the driver taps a wider layout.
    session_force_split: bool,
    /// Rolling 10s performance HUD sampler.
    hud_tracker: DebugHudTracker,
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
    quick_settings_until: Option<Instant>,
    quick_settings_reconnect_needed: bool,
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
    mfi_upload: Option<MfiUploadHandle>,
}

impl Hub {
    pub fn new(
        cfg: HubConfig,
        store: DeviceStore,
        fanout: Arc<Fanout>,
        router: Arc<Router>,
        busy: watch::Sender<bool>,
    ) -> Self {
        let (session_tx, session_rx) = mpsc::unbounded_channel();
        let (bg_tx, bg_rx) = mpsc::unbounded_channel();
        let (telemetry_tx, _) = watch::channel(VehicleTelemetry::default());
        let (carplay_gps_mode, _) = watch::channel(store.carplay_gps_mode());
        let has_page = cfg.requests.is_some();
        cfg.carplay_enabled.send_replace(store.projection_mode().allows_carplay());
        cfg.android_auto_enabled
            .send_replace(store.projection_mode().allows_android_auto());
        cfg.scan_mode.send_replace(store.projection_mode());
        cfg.carplay_no_auto_macs.send_replace(store.carplay_no_auto_macs());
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
            bg_tx,
            bg_rx: Some(bg_rx),
            last_semantic_key: None,
            next_id: 1,
            has_page,
            phones: Vec::new(),
            joined: false,
            last_seen: HashMap::new(),
            held_back: HashSet::new(),
            retries: HashMap::new(),
            active: None,
            failure: None,
            vehicle: decide(None, HeadunitViewportLayout::FullWidth),
            telemetry_tx,
            carplay_gps_mode,
            phone_state: PhoneCallState::None,
            guidance: None,
            now_playing: None,
            diagnostics_exported_ms: None,
            diagnostics_error: None,
            protocol_notice: None,
            protocol_notice_ms: None,
            prompt_until: None,
            cabin_audio_live: Arc::new(AtomicBool::new(initial_cabin)),
            last_native_pause_at: None,
            full_width_at: None,
            manual_covered_mask: 0,
            session_force_split: false,
            hud_tracker: DebugHudTracker::default(),
            upright: false,
            was_slim: false,
            page_open: false,
            window: (1920, 1040),
            // The app may start with the car; it must not cover the screen before there is something to see.
            minimized: true,
            tab_label: None,
            shown_window: None,
            bar_until: None,
            quick_settings_until: None,
            quick_settings_reconnect_needed: false,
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
            mfi_upload: None,
        }
    }

    pub async fn run(
        mut self,
        mut phones: mpsc::Receiver<Scan>,
        mut clients: mpsc::UnboundedReceiver<ClientEvent>,
        mut carplay: mpsc::Receiver<(TcpStream, SocketAddr)>,
        mut android_auto: mpsc::Receiver<(TcpStream, SocketAddr)>,
    ) {
        let mut sessions = self.session_rx.take().expect("run is called once");
        let mut bg_rx = self.bg_rx.take().expect("run is called once");
        let mut shutdown_rx = self.cfg.shutdown.take();
        let mut hotspot = self.cfg.hotspot.clone();
        let mut hotspot_share = self.cfg.hotspot_share_cellular.clone();
        let mut bt_status = self.cfg.carplay_bt_status.clone();
        let mut aa_bt_status = self.cfg.aa_bt_status.clone();
        let mut mfi_status = self.cfg.carplay_mfi.subscribe();
        let mut error_status = self.cfg.error_reporter.subscribe();
        let mut car = self.cfg.car.clone();
        let (mut req_rx, mut page_open_rx) = match self.cfg.requests.take() {
            Some(rf) => {
                let (rx, open) = rf.spawn_poller();
                self.page_open = *open.borrow();
                (Some(rx), Some(open))
            }
            None => (None, None),
        };
        self.apply_car();
        self.sync_car_poll_tier();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let typing_due = [
                self.keyboard_closes.map(|(at, _)| at),
                self.delete_again,
                self.listening.as_ref().map(|l| l.2),
            ]
            .into_iter()
            .flatten()
            .min();
            let mut needs_refresh = true;
            tokio::select! {
                _ = async {
                    match &mut shutdown_rx {
                        Some(rx) => { let _ = rx.wait_for(|v| *v).await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.stop_active_gracefully(false);
                    break;
                }
                Some(ev) = clients.recv() => {
                    needs_refresh = self.on_client(ev);
                }
                Some((id, ev)) = sessions.recv() => self.on_session(id, ev),
                Some(bg) = bg_rx.recv() => self.on_bg_result(bg),
                Some(found) = phones.recv() => self.on_phones(found),
                Some((sock, peer)) = carplay.recv() => self.on_carplay(sock, peer),
                Some((sock, peer)) = android_auto.recv() => self.on_android_auto(sock, peer),
                Some(req) = async {
                    match &mut req_rx {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<Request>>().await,
                    }
                } => self.on_request(req),
                Ok(()) = async {
                    match &mut page_open_rx {
                        Some(rx) => rx.changed().await,
                        None => std::future::pending::<Result<(), watch::error::RecvError>>().await,
                    }
                } => {
                    if let Some(rx) = &mut page_open_rx {
                        self.page_open = *rx.borrow_and_update();
                    }
                }
                Ok(()) = hotspot.changed() => {}
                Ok(()) = hotspot_share.changed() => {}
                Ok(()) = bt_status.changed() => {}
                Ok(()) = aa_bt_status.changed() => {}
                Ok(()) = mfi_status.changed() => {
                    let mfi_now = mfi_status.borrow_and_update().clone();
                    if !mfi_now.notice_error && mfi_now.custom_installed {
                        if self.mfi_upload.as_ref().is_some_and(MfiUploadHandle::is_finished) {
                            self.mfi_upload = None;
                        }
                        if !mfi_now.chip_available {
                            let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                        }
                    }
                }
                Ok(()) = error_status.changed() => {
                    let _ = error_status.borrow_and_update();
                }
                Ok(()) = car.changed() => self.apply_car(),
                _ = tick.tick() => self.on_tick(),
                () = tokio::time::sleep_until(typing_due.unwrap_or_else(Instant::now)), if typing_due.is_some() => self.on_typing_due(),
            }
            if needs_refresh {
                self.refresh_screen();
                self.sync_car_poll_tier();
            }
        }
        self.store.flush().await;
    }

    fn on_bg_result(&mut self, res: BgResult) {
        match res {
            BgResult::DiagnosticsExported(Ok(bytes)) => {
                tracing::info!(bytes, "exported sanitized diagnostic bundle");
                self.diagnostics_exported_ms = Some(now_epoch_ms());
                self.diagnostics_error = None;
            }
            BgResult::DiagnosticsExported(Err(e)) => {
                tracing::warn!(error = %e, "failed to export sanitized diagnostics");
                self.diagnostics_error = Some(e);
            }
            BgResult::MfiImported(summary) => {
                if !summary.notice_error {
                    self.mfi_upload = None;
                    if !summary.chip_available && summary.custom_installed {
                        let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::ReconnectNow);
                    }
                }
            }
        }
    }

    fn sync_car_poll_tier(&self) {
        if let Some(tx) = &self.cfg.car_poll_active {
            let want_fast = self.active.is_some() || !self.minimized || self.page_open;
            tx.send_if_modified(|cur| {
                let changed = *cur != want_fast;
                *cur = want_fast;
                changed
            });
        }
        if let Some(tx) = &self.cfg.suppress_carlife_tcp {
            let now = Instant::now();
            let mut next = std::collections::BTreeSet::new();
            for id in &self.held_back {
                if let Some(ip) = id.strip_prefix("carlife-").and_then(|s| s.parse::<Ipv4Addr>().ok()) {
                    next.insert(ip);
                }
            }
            for (id, r) in &self.retries {
                if now < r.at
                    && let Some(ip) = id.strip_prefix("carlife-").and_then(|s| s.parse::<Ipv4Addr>().ok())
                {
                    next.insert(ip);
                }
            }
            if let Some(f) = &self.failure
                && let Some(ip) = f.device_id.strip_prefix("carlife-").and_then(|s| s.parse::<Ipv4Addr>().ok())
            {
                next.insert(ip);
            }
            tx.send_if_modified(|cur| {
                let changed = *cur != next;
                *cur = next;
                changed
            });
        }
    }

    // ---- phones and sessions -------------------------------------------------------------------------------------

    fn on_phones(&mut self, found: Scan) {
        if self.active.is_some() {
            return; // A scan that started before the session did.
        }
        let mode = self.store.projection_mode();
        let allowed_phones: Vec<FoundPhone> = found
            .phones
            .into_iter()
            .filter(|p| mode.allows_phone(p.protocol))
            .collect();
        let now = Instant::now();
        for p in &allowed_phones {
            self.last_seen.insert(p.device_id.clone(), now);
        }
        self.phones = allowed_phones;
        self.joined = found.joined;
        if self.has_page && !self.retries.is_empty() && self.retrying_phone().is_none() {
            // The retrying phone is no longer advertising (e.g. user closed CarWith or turned off Wi-Fi):
            // yield the screen immediately instead of leaving an X11 standby window covering QtCar.
            // Keep CarLife retries whose TCP `:7240` probe is intentionally suppressed during backoff.
            self.retries.retain(|id, r| {
                self.phones.iter().any(|p| &p.device_id == id)
                    || (id.starts_with("carlife-") && now < r.at)
            });
            self.minimized = true;
        }
        self.connect_automatically();
    }

    fn on_tick(&mut self) {
        // Repeated on purpose: the presenter hides the window when this stops coming.
        if let Some(place) = &self.shown_window {
            self.fanout.presenter_layout.send_replace(Some(place.clone()));
        }
        self.apply_car();
        self.watch_switch();
        self.watch_silence();
        if self.store.debug_hud() && self.active.as_ref().is_some_and(|a| a.phase == Phase::Playing) {
            self.hud_tracker.sample_if_due(self.fanout.hud_snapshot());
        }
        let now = Instant::now();
        if self.bar_until.take_if(|t| now >= *t).is_some() {
            self.asked_disconnect = false;
        }
        self.quick_settings_until.take_if(|t| now >= *t);
        self.hint_until.take_if(|t| now >= *t);
        if self.prompt_until.take_if(|t| now >= *t).is_some() {
            self.sync_wheel_state();
        }
        if self.mfi_upload.as_ref().is_some_and(MfiUploadHandle::is_expired_or_finished) {
            self.mfi_upload = None;
        }
        if self.active.is_none() {
            let last_seen = &self.last_seen;
            let gone = |id: &String| last_seen.get(id).is_none_or(|t| now - *t > PHONE_LEFT_AFTER);
            self.held_back.retain(|id| !gone(id));
            self.retries.retain(|id, r| !gone(id) || (id.starts_with("carlife-") && now < r.at));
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
        let known = self
            .store
            .phones()
            .iter()
            .find_map(|k| self.phones.iter().filter(ready).find(|p| p.device_id == k.device_id));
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
        let cabin_audio = self.effective_audio_policy() == AudioRoutingPolicy::CabinPipeWire;
        self.cabin_audio_live.store(cabin_audio, Ordering::Release);
        self.fanout.begin_audio_session(id);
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
        let target_layout = if self.store.auto_restore() {
            self.store.driving_layout().to_layout()
        } else {
            HeadunitViewportLayout::RightSplit
        };
        let effective_initial = if self.store.auto_restore() && self.vehicle.layout != HeadunitViewportLayout::Hidden {
            self.vehicle.layout
        } else {
            crate::vehicle::decide_with_opts(
                self.cfg.car.borrow().as_ref(),
                target_layout,
                crate::vehicle::LayoutPolicyOpts {
                    fixed_size: self.store.fixed_size(),
                    manual_covered_mask: self.manual_covered_mask,
                },
            )
            .layout
        };
        let viewport = effective_initial
            .dimensions()
            .or_else(|| self.vehicle.layout.dimensions())
            .or_else(|| target_layout.dimensions())
            .or(HeadunitViewportLayout::FullWidth.dimensions())
            .expect("full width has a size");
        let carlife_fps = self.store.carplay_fps().clamp(30, 60);
        let ip = phone.ip;
        tracing::info!(id, %ip, protocol = ?phone.protocol, ?viewport, "starting session");
        let task = match phone.protocol {
            ProtocolKind::CarLife => {
                let (tx, rx) = mpsc::channel(256);
                self.router.activate(id, SessionCommands::CarLife(tx));
                let preconnected = phone.take_preconnected_cmd();
                tokio::spawn(async move {
                    let fmt = CarLifeFormat::for_headunit_viewport(viewport.0, viewport.1, carlife_fps);
                    let end = match run_wireless_carlife_session_with_options(
                        IpAddr::V4(ip),
                        fmt,
                        sink,
                        rx,
                        preconnected,
                        cabin_audio,
                    )
                    .await
                    {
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
        self.active = Some(Active {
            id,
            phone,
            phase: Phase::Connecting,
            since: Instant::now(),
            trouble: None,
            picture_since_ms: None,
            task: task.abort_handle(),
            was_playing: false,
            muted: false,
            link: LinkHealth::Good,
            negotiated_layout: (effective_initial != HeadunitViewportLayout::Hidden).then_some(effective_initial),
        });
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
        let _ = tx.try_send(CarPlaySessionCommand::SetDarkMode(self.effective_dark_mode()));
        self.router.activate(id, SessionCommands::CarPlay(tx));
        let audio_policy = self.effective_audio_policy();
        let cabin_audio = audio_policy == AudioRoutingPolicy::CabinPipeWire;
        self.cabin_audio_live.store(cabin_audio, Ordering::Release);
        self.fanout.begin_audio_session(id);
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
        let car_rhd = self.cfg.car.borrow().as_ref().is_some_and(|r| r.right_hand_drive);
        let (right_hand_drive, status_bar_edge) = match self.store.carplay_dock() {
            CarPlayDockPosition::Auto => (car_rhd, CarPlayStatusBarEdge::Auto),
            CarPlayDockPosition::Left => (false, CarPlayStatusBarEdge::Left),
            CarPlayDockPosition::Right => (true, CarPlayStatusBarEdge::Right),
            CarPlayDockPosition::Bottom => (car_rhd, CarPlayStatusBarEdge::Bottom),
        };
        let (width_mm, height_mm) = self.store.carplay_physical_mm();
        self.quick_settings_reconnect_needed = false;
        let initial_layout = if !self.store.auto_restore() {
            HeadunitViewportLayout::RightSplit
        } else if self.vehicle.layout != HeadunitViewportLayout::Hidden {
            self.vehicle.layout
        } else {
            self.store.driving_layout().to_layout()
        };
        let spec = EnhancedCarPlayDisplaySpec {
            device_id: self.cfg.carplay_identity.device_id.clone(),
            pi: self.cfg.carplay_identity.accessory_id.clone(),
            pk_hex: Some(self.cfg.carplay_identity.public_key_hex()),
            bt_mac: self.cfg.carplay_bt_mac.borrow().clone(),
            width_mm,
            height_mm,
            fps: self.store.carplay_fps(),
            supports_hevc: self.store.carplay_hevc(),
            bluetooth_audio_passthrough: !cabin_audio,
            supports_microphone: cabin_audio,
            right_hand_drive,
            status_bar_edge,
            initial_layout,
            parked_video_enabled: self.vehicle.parked_video_allowed(),
            ..EnhancedCarPlayDisplaySpec::default()
        };
        let options = CarPlayRtspOptions {
            pairings: self.cfg.carplay_pairings.clone(),
            mfi: self.cfg.carplay_mfi.current(),
            port_range: self.cfg.carplay_port_range.clone(),
            require_paired_controller: true,
            telemetry: Some(self.telemetry_tx.subscribe()),
            gps_mode: Some(self.carplay_gps_mode.subscribe()),
        };
        let identity = self.cfg.carplay_identity.clone();
        let local = sock.local_addr().map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |a| a.ip());
        let events = self.session_tx.clone();
        let task = tokio::spawn(async move {
            let end = match run_carplay_rtsp_session_with_options(sock, local, identity, spec, options, sink, rx).await {
                Ok(()) => SessionEnd::EndedByPhone,
                Err(e) => SessionEnd::LinkLost(e.to_string()),
            };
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
            preconnected_cmd: Default::default(),
        };
        self.active = Some(Active {
            id,
            phone,
            phase: Phase::Connecting,
            since: Instant::now(),
            trouble: None,
            picture_since_ms: None,
            task: task.abort_handle(),
            was_playing: false,
            muted: false,
            link: LinkHealth::Good,
            negotiated_layout: Some(initial_layout),
        });
        let _ = self.busy.send(true);
        self.sync_wheel_state();
    }

    fn on_android_auto(&mut self, sock: TcpStream, peer: SocketAddr) {
        if !self.store.projection_mode().allows_android_auto() {
            tracing::info!(%peer, mode = self.store.projection_mode().as_str(), "Android Auto paused by selected projection mode");
            return;
        }
        if self.active.is_some() {
            tracing::warn!(%peer, "another session is running; Android Auto connection refused");
            return;
        }
        let _ = sock.set_nodelay(true);
        let id = self.next_id;
        self.next_id += 1;
        self.failure = None;
        self.cfg.android_auto_active.store(true, Ordering::Release);
        let (tx, rx) = mpsc::channel(256);
        self.router.activate(id, SessionCommands::AndroidAuto(tx));
        let cabin_audio = self.effective_audio_policy() == AudioRoutingPolicy::CabinPipeWire;
        self.cabin_audio_live.store(cabin_audio, Ordering::Release);
        self.fanout.begin_audio_session(id);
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
        let aa_cfg = AndroidAutoSessionConfig {
            head_unit_name: "EVUI Tesla".to_owned(),
            serial: self.store.client_id().to_owned(),
            right_hand_drive,
            initial_dark_mode: self.vehicle.dark_mode,
            cabin_audio,
            bt_mac: self.cfg.carplay_bt_mac.borrow().clone(),
            cert_dir: self.cfg.android_auto_cert_dir.clone(),
            telemetry: Some(self.telemetry_tx.subscribe()),
        };
        let events = self.session_tx.clone();
        let task = tokio::spawn(async move {
            let end = match run_android_auto_session(sock, aa_cfg, sink, rx).await {
                Ok(()) => SessionEnd::LocalRequest,
                Err(AndroidAutoError::ShutdownByPhone) => SessionEnd::EndedByPhone,
                Err(e) => SessionEnd::LinkLost(e.to_string()),
            };
            let _ = events.send((id, SessionEvent::Ended(end)));
        });
        let initial_name = self
            .cfg
            .aa_bt_status
            .borrow()
            .connected_phone
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Android Auto".to_owned());
        let phone = FoundPhone {
            ip: match peer.ip() {
                IpAddr::V4(ip) => ip,
                IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
            },
            protocol: ProtocolKind::AndroidAuto,
            device_id: format!("aa-{}", peer.ip()),
            name: initial_name,
            signal_port: 0,
            casting_enabled: true,
            clock_offset_ms: 0,
            preconnected_cmd: Default::default(),
        };
        self.active = Some(Active {
            id,
            phone,
            phase: Phase::Connecting,
            since: Instant::now(),
            trouble: None,
            picture_since_ms: None,
            task: task.abort_handle(),
            was_playing: false,
            muted: false,
            link: LinkHealth::Good,
            negotiated_layout: None,
        });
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
                    self.session_force_split = !self.store.auto_restore();
                    if self.session_force_split {
                        self.apply_car();
                    }
                    if !self.store.knows_controls() {
                        self.hint_until = Some(Instant::now() + HINT_SHOWN);
                    }
                }
                // Ensure the active phone's viewport matches the live headunit layout without sending
                // duplicate SetLayout / changeViewArea commands when it already matches.
                if self.vehicle.layout != HeadunitViewportLayout::Hidden
                    && let Some(a) = self.active.as_mut()
                    && a.negotiated_layout != Some(self.vehicle.layout)
                {
                    a.negotiated_layout = Some(self.vehicle.layout);
                    self.router.layout(self.vehicle.layout);
                }
                self.hud_tracker.reset(self.fanout.hud_snapshot());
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
                self.fanout.set_mic_capture(req);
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
                self.fanout.set_audio_duck(gain_pct, ramp_ms);
            }
            SessionEvent::AudioFlush => {
                self.fanout.flush_audio();
            }
            SessionEvent::PeerName(name) => {
                if !name.is_empty() {
                    active.phone.name = name;
                }
            }
            SessionEvent::RouteGuidance(guidance) => {
                self.guidance = guidance;
            }
            SessionEvent::NowPlaying(now_playing) => {
                self.now_playing = now_playing;
            }
            SessionEvent::VideoFormat { codec_hevc, width, height } => {
                self.hud_tracker.codec_hevc = codec_hevc;
                self.hud_tracker.width = width;
                self.hud_tracker.height = height;
            }
            SessionEvent::Ended(end) => self.on_ended(end),
        }
    }

    fn on_ended(&mut self, end: SessionEnd) {
        let Some(active) = self.active.take() else { return };
        tracing::info!(id = active.id, ?end, "session ended");
        self.release_session();
        let FoundPhone { device_id, name, protocol, .. } = active.phone;
        self.last_seen.insert(device_id.clone(), Instant::now());
        let give_up = |hub: &mut Self, trouble: Trouble| {
            hub.held_back.insert(device_id.clone());
            hub.retries.remove(&device_id);
            hub.failure = Some(Failure {
                device_id: device_id.clone(),
                name: name.clone(),
                protocol,
                trouble,
                at: Instant::now(),
            });
            if hub.has_page {
                hub.minimized = true;
            }
        };
        match end {
            SessionEnd::LocalRequest | SessionEnd::EndedByPhone => {
                self.retries.remove(&device_id);
                self.held_back.insert(device_id);
                if self.has_page {
                    self.minimized = true;
                }
            }
            SessionEnd::Rejected { reason, trust_revoked } => {
                if trust_revoked {
                    self.store.forget(&device_id);
                }
                give_up(self, if trust_revoked { Trouble::Forgotten } else { Trouble::from_phone(&reason) });
            }
            SessionEnd::Unsupported(why) => {
                let status_snap = self.app_status();
                self.cfg.error_reporter.report_runtime_error(
                    "session_unsupported",
                    "carlife",
                    "unsupported",
                    "carlife",
                    &why,
                    Some(&status_snap),
                );
                give_up(self, Trouble::CarLifeUnsupported);
            }
            SessionEnd::LinkLost(why) => {
                if let Some(trouble) = active.trouble.filter(Trouble::ended_casting) {
                    // Started again on the phone, it connects by itself: that is what the driver wants then. The last
                    // scan is older than this and still lists it as ready.
                    self.phones.retain(|p| p.device_id != device_id);
                    self.retries.remove(&device_id);
                    if trouble != Trouble::Stopped {
                        self.failure = Some(Failure { device_id, name, protocol, trouble, at: Instant::now() });
                    }
                    if self.has_page {
                        self.minimized = true;
                    }
                    return;
                }
                // An unanswered request is a decision for the driver, not a glitch to retry on the phone's screen.
                if active.phase == Phase::Approval {
                    return give_up(self, Trouble::Unanswered);
                }
                let (attempts, had_picture) = self
                    .retries
                    .get(&device_id)
                    .map_or((0, false), |r| (r.attempts, r.had_picture));
                let had_picture = had_picture || active.was_playing;
                let proto = match protocol {
                    ProtocolKind::CarPlay => "carplay",
                    ProtocolKind::AndroidAuto => "android_auto",
                    ProtocolKind::Evui => "evui",
                    ProtocolKind::CarLife => "carlife",
                };
                // Inbound protocols (CarPlay / Android Auto) are re-initiated by the phone rather than
                // `self.retries`, so do not insert dead outbound retries that would strand the Guide window.
                if matches!(protocol, ProtocolKind::CarPlay | ProtocolKind::AndroidAuto) {
                    self.retries.remove(&device_id);
                    if !had_picture {
                        let status_snap = self.app_status();
                        self.cfg.error_reporter.report_runtime_error(
                            "session_handshake_failed",
                            proto,
                            "handshake_failed",
                            proto,
                            &why,
                            Some(&status_snap),
                        );
                        give_up(
                            self,
                            Trouble::Silent(match protocol {
                                ProtocolKind::AndroidAuto => Some("Android Auto"),
                                _ => None,
                            }),
                        );
                    } else if self.has_page {
                        self.minimized = true;
                    }
                    return;
                }
                match RETRY_DELAYS.get(attempts) {
                    Some(delay) => {
                        let at = Instant::now() + *delay;
                        self.retries.insert(device_id, Retry { attempts: attempts + 1, had_picture, at });
                    }
                    None => {
                        let status_snap = self.app_status();
                        self.cfg.error_reporter.report_runtime_error(
                            "session_link_lost",
                            proto,
                            if had_picture { "dropped_after_stream" } else { "handshake_failed" },
                            proto,
                            &why,
                            Some(&status_snap),
                        );
                        if had_picture {
                            give_up(self, Trouble::Lost);
                        } else {
                            give_up(
                                self,
                                Trouble::Silent(match protocol {
                                    ProtocolKind::Evui => Some("EVUI"),
                                    ProtocolKind::CarLife => Some("CarLife"),
                                    ProtocolKind::AndroidAuto => Some("Android Auto"),
                                    ProtocolKind::CarPlay => None,
                                }),
                            );
                        }
                    }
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
        self.cfg.android_auto_active.store(false, Ordering::Release);
        self.router.deactivate();
        self.fanout.stop_audio();
        self.fanout.clear_video();
        self.bar_until = None;
        self.quick_settings_until = None;
        self.quick_settings_reconnect_needed = false;
        self.asked_disconnect = false;
        self.hint_until = None;
        self.phone_state = PhoneCallState::None;
        self.guidance = None;
        self.now_playing = None;
        self.prompt_until = None;
        self.session_force_split = false;
        self.hud_tracker.reset(self.fanout.hud_snapshot());
        self.close_keyboard();
        let _ = self.busy.send(false);
        self.sync_wheel_state();
    }

    /// Gracefully stops the active session (giving 300ms to flush TEARDOWN / SHUTDOWN before aborting)
    /// without flashing the X11 standby Guide page over QtCar.
    pub(super) fn stop_active_gracefully(&mut self, hold_back_bt: bool) {
        let active_proto = self.active.as_ref().map(|a| a.phone.protocol);
        self.router.disconnect();
        if let Some(active) = self.active.take() {
            let task = active.task;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                task.abort();
            });
            self.release_session();
            if self.has_page {
                self.minimized = true;
            }
        }
        if hold_back_bt {
            if active_proto == Some(ProtocolKind::CarPlay) {
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::HoldBack);
            } else if active_proto == Some(ProtocolKind::AndroidAuto) {
                let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::HoldBackAndroidAuto);
            }
        }
    }

    /// Ends the session now, even if the phone no longer answers.
    fn disconnect(&mut self) {
        let active_proto = self.active.as_ref().map(|a| a.phone.protocol);
        self.router.disconnect();
        if let Some(active) = &self.active {
            let task = active.task.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                task.abort();
            });
            self.on_ended(SessionEnd::LocalRequest);
        }
        if active_proto == Some(ProtocolKind::CarPlay) {
            let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::HoldBack);
        } else if active_proto == Some(ProtocolKind::AndroidAuto) {
            let _ = self.cfg.carplay_bt_control.send(CarPlayBtControl::HoldBackAndroidAuto);
        }
    }
}
