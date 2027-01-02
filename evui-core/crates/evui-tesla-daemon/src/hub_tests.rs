//! The hub against a phone that enforces the real app's rules, observed only from outside: what reaches the presenter
//! and what reaches the phone.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bytes::Bytes;
use evui_carplay::crypto::AccessoryIdentity;
use evui_carplay::pairing::PairingStore;
use evui_media_bus::{HeadunitViewportLayout, NormalizedTouch, ProtocolKind, TextEditor, TouchPhase, VehicleGear};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::AudioRoutingPolicy;
use crate::carplay_bt::{AaBtStatus, CarPlayBtControl, CarPlayBtStatus};
use crate::fake_phone::{Clip, Decision, FakePhone, PhoneCommand};
use crate::fanout::{ClientEvent, Fanout};
use crate::hub::{Hub, HubConfig};
use crate::ipc::{PresenterInboundEvent, SURFACE_EDGE, SURFACE_FULL, SURFACE_KEYBOARD, SURFACE_OVERLAY, encode_layout_ipc, encode_ui_surface_ipc, encode_window_ipc};
use crate::keyboard::{Key, Keyboard, KeyboardView, Pad};
use crate::link_scan::{FoundPhone, Scan};
use crate::session::Router;
use crate::softap::{HotspotControl, HotspotStatus};
use crate::status::{RequestFile, StatusFile};
use crate::store::{DeviceStore, TAB_Y, scratch_dir};
use crate::trouble::Trouble;
use crate::ui::{self, Bar, Disconnect, EdgeView, FullView, Lamp, OverlayView, PhoneRow, Rendered, Silence, Switch, UiAction, Wait, Width};
use crate::vehicle::{Bluetooth, CarReading, Sound, Source};

const WINDOW: (u16, u16) = (1920, 1040);
const NAME: &str = "小米 17";
const PARKED: CarReading = CarReading { gear: VehicleGear::Park, camera_showing: false, camera_on_the_left: false, gear_strip: false, warning: false, warning_mask: 0, ui_popup: false, os_overlay: false, dark_mode: true, right_hand_drive: false, bluetooth: Bluetooth::Unknown, sound: Sound { source: Source::Unknown, phone_plays: false, native_playing: false }, telemetry: evui_media_bus::VehicleTelemetry { gear: VehicleGear::Park, speed_mps: None, soc_percent: None, rated_range_km: None, energy_wh: None, capacity_wh: None, charging: None, outside_c: None, inside_c: None, gps: None, left_turn_signal: false, right_turn_signal: false, autopilot_active: false, autopilot_mode: evui_media_bus::AutopilotMode::Off, cruise_set_kph: None, speed_limit_kph: None, power_kw: None, speed_unit_mph: false }, speed_fresh: false };
const FULL: HeadunitViewportLayout = HeadunitViewportLayout::FullWidth;

struct Bench {
    phone: Arc<FakePhone>,
    log: mpsc::UnboundedReceiver<Value>,
    seen: FoundPhone,
    phones: mpsc::Sender<Scan>,
    clients: mpsc::UnboundedSender<ClientEvent>,
    fanout: Arc<Fanout>,
    dir: PathBuf,
    car: watch::Sender<Option<CarReading>>,
    car_poll_rx: watch::Receiver<bool>,
    hotspot_tx: watch::Sender<HotspotStatus>,
    hotspot_share_tx: watch::Sender<Option<bool>>,
    hotspot_ctrl_rx: mpsc::UnboundedReceiver<HotspotControl>,
    carplay_bt_status_tx: watch::Sender<CarPlayBtStatus>,
    carplay_bt_ctrl_rx: mpsc::UnboundedReceiver<CarPlayBtControl>,
    carplay_pairings: PairingStore,
    carplay_enabled_rx: watch::Receiver<bool>,
    android_auto_enabled_rx: watch::Receiver<bool>,
    scan_mode_rx: watch::Receiver<crate::store::ProjectionMode>,
    carplay_restart_rx: watch::Receiver<u64>,
    scan_restart_rx: watch::Receiver<u64>,
    aa_bt_status_tx: watch::Sender<AaBtStatus>,
    /// Requests to play the phone, for the car.
    switches: mpsc::UnboundedReceiver<()>,
    _carplay: mpsc::Sender<(tokio::net::TcpStream, std::net::SocketAddr)>,
    _android_auto: mpsc::Sender<(tokio::net::TcpStream, std::net::SocketAddr)>,
    _busy: watch::Receiver<bool>,
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn surface(id: u8, r: &Rendered) -> Bytes {
    encode_ui_surface_ipc(id, r.width, r.height, &r.pixels)
}

impl Bench {
    async fn start() -> Self {
        Self::start_with(true).await
    }

    async fn start_with(knows_controls: bool) -> Self {
        Self::start_as(knows_controls, false).await
    }

    /// `with_page`: run by EvuiOS, which shows a page for this app.
    async fn start_as(knows_controls: bool, with_page: bool) -> Self {
        let key: Vec<u8> = [[0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x2A, 1].as_slice(), &[0, 0, 0, 1, 0x68, 0xCE, 1], &[0, 0, 0, 1, 0x65, 0x88]].concat();
        let (phone, log) = FakePhone::new(
            [(1040, false), (1080, true)].map(|(height, mirrored)| Clip { access_units: vec![(true, key.clone()), (false, vec![0, 0, 0, 1, 0x41, 0x9A, 1])], size: (1920, height), mirrored }).into(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let signal_port = listener.local_addr().unwrap().port();
        tokio::spawn(phone.clone().serve_signaling(listener));

        let dir = scratch_dir("hub");
        let fanout = Arc::new(Fanout::default());
        let (busy_tx, busy) = watch::channel(false);
        let (phones, phones_rx) = mpsc::channel(4);
        let (clients, clients_rx) = mpsc::unbounded_channel();
        let (carplay, carplay_rx) = mpsc::channel(1);
        let (android_auto, android_auto_rx) = mpsc::channel(1);
        let (car_tx, car) = watch::channel(Some(PARKED));
        let (car_poll_tx, car_poll_rx) = watch::channel(false);
        let (hotspot_tx, hotspot) = watch::channel(HotspotStatus::Off);
        let (hotspot_share_tx, hotspot_share_cellular) = watch::channel(Some(false));
        let (hotspot_ctrl_tx, hotspot_ctrl_rx) = mpsc::unbounded_channel();
        let (carplay_bt_status_tx, carplay_bt_status) = watch::channel(CarPlayBtStatus::default());
        let (aa_bt_status_tx, aa_bt_status) = watch::channel(AaBtStatus::default());
        let (carplay_bt_ctrl_tx, carplay_bt_ctrl_rx) = mpsc::unbounded_channel::<CarPlayBtControl>();
        let (carplay_enabled_tx, carplay_enabled_rx) = watch::channel(true);
        let (android_auto_enabled_tx, android_auto_enabled_rx) = watch::channel(true);
        let (scan_mode_tx, scan_mode_rx) = watch::channel(crate::store::ProjectionMode::Auto);
        let (carplay_restart_tx, carplay_restart_rx) = watch::channel(0u64);
        let (scan_restart_tx, scan_restart_rx) = watch::channel(0u64);
        let (carplay_no_auto_tx, _) = watch::channel(std::collections::HashSet::new());
        let carplay_pairings = PairingStore::in_memory();
        let (switch_to_phone, switches) = mpsc::unbounded_channel();
        let cfg = HubConfig {
            switch_to_phone,
            pause_native_media: None,
            hotspot,
            hotspot_share_cellular,
            hotspot_control: Some(hotspot_ctrl_tx),
            external_hotspot: true,
            car,
            car_poll_active: Some(car_poll_tx),
            status_file: with_page.then(|| StatusFile::new(dir.join("status.json"))),
            requests: with_page.then(|| RequestFile::new(dir.join("request.json"))),
            carplay_identity: AccessoryIdentity::generate("58:55:CA:1A:EE:01").unwrap(),
            carplay_pairings: carplay_pairings.clone(),
            carplay_mfi: crate::mfi_manager::SharedMfi::from_parts(
                None,
                dir.join("mfi"),
                vec![dir.join("mfi")],
                dir.clone(),
                crate::store::MfiPolicy::Auto,
            ),
            carplay_bt_mac: watch::channel(None).1,
            carplay_bt_status,
            aa_bt_status,
            carplay_bt_control: carplay_bt_ctrl_tx,
            carplay_enabled: carplay_enabled_tx,
            android_auto_enabled: android_auto_enabled_tx,
            scan_mode: scan_mode_tx,
            carplay_restart: carplay_restart_tx,
            scan_restart: scan_restart_tx,
            suppress_carlife_tcp: None,
            carplay_no_auto_macs: carplay_no_auto_tx,
            carplay_airplay_active: Arc::new(AtomicBool::new(false)),
            android_auto_active: Arc::new(AtomicBool::new(false)),
            android_auto_port: 7019,
            android_auto_cert_dir: None,
            carplay_port_range: None,
            audio_policy: AudioRoutingPolicy::BluetoothSafe,
            upload_dir: dir.clone(),
            runtime_dir: None,
            diagnostics_ring: crate::diagnostics::LogRingBuffer::default(),
            error_reporter: crate::error_report::ErrorReporter::disabled_for_test(
                dir.clone(),
                crate::diagnostics::LogRingBuffer::default(),
            ),
            wheel_state: None,
            shutdown: None,
        };
        let mut store = DeviceStore::open(&dir);
        if knows_controls {
            store.set_knows_controls();
            store.set_knows_tab();
        }
        let hub = Hub::new(cfg, store, fanout.clone(), Arc::new(Router::default()), busy_tx);
        tokio::spawn(hub.run(phones_rx, clients_rx, carplay_rx, android_auto_rx));
        clients.send(ClientEvent::Connected).unwrap();
        let seen = FoundPhone {
            ip: Ipv4Addr::LOCALHOST,
            protocol: ProtocolKind::Evui,
            device_id: "fake-phone-1".into(),
            name: NAME.into(),
            signal_port,
            casting_enabled: true,
            clock_offset_ms: 0,
            preconnected_cmd: Default::default(),
        };
        let bench = Self {
            phone,
            log,
            seen,
            phones,
            clients,
            fanout,
            dir,
            car: car_tx,
            car_poll_rx,
            hotspot_tx,
            hotspot_share_tx,
            hotspot_ctrl_rx,
            carplay_bt_status_tx,
            carplay_bt_ctrl_rx,
            carplay_pairings,
            carplay_enabled_rx,
            android_auto_enabled_rx,
            scan_mode_rx,
            carplay_restart_rx,
            scan_restart_rx,
            aa_bt_status_tx,
            switches,
            _carplay: carplay,
            _android_auto: android_auto,
            _busy: busy,
        };
        let tab = if knows_controls {
            FullView::Tab("EVUI")
        } else {
            FullView::Notice { title: "EVUI 在这里".into(), detail: "点一下打开，按住可上下移动".into() }
        };
        bench.shows(tab.clone()).await;
        bench.tap_full(&tab, &UiAction::Restore);
        bench.presenter(PresenterInboundEvent::WindowSize { width: WINDOW.0, height: WINDOW.1 });
        bench.shows(guide(vec![])).await;
        bench
    }

    fn presenter(&self, ev: PresenterInboundEvent) {
        self.clients.send(ClientEvent::Input(ev)).unwrap();
    }

    async fn phone_appears(&self) {
        self.phones.send(Scan { phones: vec![self.seen.clone()], joined: true }).await.unwrap();
    }

    async fn shows(&self, view: FullView) {
        self.await_surface(&self.fanout.full, SURFACE_FULL, &ui::render_full(&view, WINDOW.0, WINDOW.1, true), &format!("{view:?}")).await;
    }

    async fn at_edge(&self, view: EdgeView) {
        self.await_surface(&self.fanout.edge, SURFACE_EDGE, &ui::render_edge(view, true), &format!("{view:?}")).await;
    }

    async fn overlays(&self, view: OverlayView) {
        self.await_surface(&self.fanout.overlay, SURFACE_OVERLAY, &ui::render_overlay(view, true), &format!("{view:?}")).await;
    }

    async fn await_surface(&self, channel: &watch::Sender<Bytes>, id: u8, want: &Rendered, what: &str) {
        let want = surface(id, want);
        let mut rx = channel.subscribe();
        let arrived = tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|got| *got == want)).await;
        assert!(arrived.is_ok(), "screen never showed {what}");
    }

    /// Where the presenter was last told to be; hidden until told.
    fn window(&self) -> HeadunitViewportLayout {
        [HeadunitViewportLayout::RightSplit, HeadunitViewportLayout::SideCluster, FULL]
            .into_iter()
            .find(|l| [false, true].iter().any(|still| self.told(*l, *still)))
            .unwrap_or(HeadunitViewportLayout::Hidden)
    }

    /// `still`: that the picture it shows there is an old one.
    fn told(&self, layout: HeadunitViewportLayout, still: bool) -> bool {
        *self.fanout.presenter_layout.borrow() == Some(encode_window_ipc(layout, None, TAB_Y, ui::backdrop(true), still))
    }

    async fn window_becomes(&self, want: HeadunitViewportLayout) {
        for _ in 0..200 {
            if self.window() == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("window is {:?} instead of {want:?}", self.window());
    }

    async fn plays(&self) {
        self.shows(FullView::Hidden).await;
        self.at_edge(EdgeView::Grip).await;
    }

    fn tap(&self, surface: u8, hits: &[(tiny_skia::Rect, UiAction)], action: &UiAction) {
        let (r, _) = hits.iter().find(|(_, a)| a == action).expect("action is on this screen");
        self.presenter(PresenterInboundEvent::UiTap { surface, x: (r.left() + 5.0) as u16, y: (r.top() + 5.0) as u16 });
    }

    fn tap_full(&self, view: &FullView, action: &UiAction) {
        self.tap(SURFACE_FULL, &ui::render_full(view, WINDOW.0, WINDOW.1, true).hits, action);
    }

    async fn open_bar(&self) {
        self.at_edge(EdgeView::Grip).await;
        self.tap(SURFACE_EDGE, &ui::render_edge(EdgeView::Grip, true).hits, &UiAction::OpenBar);
    }

    async fn choose_in_bar(&self, bar: Bar, action: UiAction) {
        self.open_bar().await;
        self.at_edge(EdgeView::Bar(bar)).await;
        self.tap(SURFACE_EDGE, &ui::render_edge(EdgeView::Bar(bar), true).hits, &action);
    }

    fn pull(&self, smaller: bool) {
        self.presenter(PresenterInboundEvent::UiPull { smaller });
    }

    /// Next thing the phone saw that matches; everything before it is skipped.
    async fn phone_gets(&mut self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let v = self.log.recv().await.expect("phone is running");
                if matches(&v) {
                    return v;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("phone never got {what}"))
    }

    async fn phone_stays_quiet(&mut self, how_long: Duration) {
        while self.log.try_recv().is_ok() {}
        let _ = tokio::time::timeout(how_long, async {
            while let Some(v) = self.log.recv().await {
                // The phone's own note that the last connection is over.
                assert_eq!(v["event"], "closed", "unexpected message to the phone: {v:?}");
            }
        })
        .await;
    }
}

fn guide(phones: Vec<PhoneRow>) -> FullView {
    let joined = phones.iter().any(|p| p.present);
    FullView::Guide { hotspot: HotspotStatus::Off, phones, joined }
}

fn ready_row() -> PhoneRow {
    PhoneRow { device_id: "fake-phone-1".into(), name: NAME.into(), status: "已连上车机".into(), present: true, can_connect: true, can_forget: false }
}

#[tokio::test]
async fn pairs_once_then_reconnects_without_asking_again() {
    let mut b = Bench::start().await;
    b.shows(guide(vec![])).await;
    b.phone_appears().await;
    b.shows(FullView::Approval { name: NAME.into() }).await;
    b.plays().await;
    b.phone_gets("approval request", |v| v["type"] == "pair-approval-request").await;

    for _ in 0..2 {
        b.phone.commands.send(PhoneCommand::CutLink).unwrap();
        // The token rotates on every connection, so the second round proves the new one was stored.
        let paired = b.phone_gets("reconnect", |v| v["event"] == "paired" && v["resumed"] == true).await;
        assert_eq!(paired["resumed"], true);
        b.plays().await;
    }
}

#[tokio::test]
async fn a_declined_request_is_not_repeated_until_the_driver_asks() {
    let mut b = Bench::start().await;
    b.phone.state.lock().unwrap().decision = Decision::Reject;
    b.phone_appears().await;
    let failed = FullView::Failed { device_id: "fake-phone-1".into(), name: NAME.into(), trouble: Trouble::Declined };
    b.shows(failed.clone()).await;
    b.phone_appears().await;
    b.phone_stays_quiet(Duration::from_millis(900)).await;

    b.phone.state.lock().unwrap().decision = Decision::Approve;
    b.tap_full(&failed, &UiAction::Connect("fake-phone-1".into()));
    b.plays().await;
}

#[tokio::test]
async fn works_although_the_car_clock_is_minutes_behind() {
    let mut b = Bench::start().await;
    b.phone.state.lock().unwrap().clock_ms = 300_000;
    b.seen.clock_offset_ms = 300_000;
    b.phone_appears().await;
    b.plays().await;
    b.presenter(PresenterInboundEvent::Touch(NormalizedTouch { phase: TouchPhase::Down, pointer_id: 3, x: 0.25, y: 0.5, timestamp_ms: 1 }));
    let t = b.phone_gets("touch", |v| v["type"] == "touch").await;
    assert_eq!((t["action"].as_str(), t["pointerId"].as_u64(), t["normalizedX"].as_f64()), (Some("down"), Some(3), Some(0.25)));
    b.phone_stays_quiet(Duration::from_millis(200)).await; // In particular no "stale-input".
}

const PLAYING: Bar = Bar { layout: FULL, width: Width::Free, disconnect: Disconnect::Offered, hint: None, hint_switches: false };
const SPLIT: HeadunitViewportLayout = HeadunitViewportLayout::RightSplit;

#[tokio::test]
async fn the_bar_resizes_and_asks_before_it_disconnects() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.choose_in_bar(PLAYING, UiAction::SetLayout(SPLIT)).await;
    let size = b.phone_gets("split size", |v| v["type"] == "display-preference" && v["pixelWidth"] == 1180).await;
    assert_eq!(size["pixelHeight"], 1040, "the picture has all of the window");
    assert_eq!(b.window(), SPLIT);
    assert!(DeviceStore::open(&b.dir).prefers_split());
    b.choose_in_bar(Bar { layout: SPLIT, ..PLAYING }, UiAction::SetLayout(FULL)).await;
    b.phone_gets("full size", |v| v["type"] == "display-preference" && v["pixelWidth"] == 1920).await;

    b.choose_in_bar(PLAYING, UiAction::AskDisconnect).await;
    let asked = EdgeView::Bar(Bar { disconnect: Disconnect::Asked, ..PLAYING });
    b.at_edge(asked).await;
    b.phone_stays_quiet(Duration::from_millis(200)).await;
    b.tap(SURFACE_EDGE, &ui::render_edge(asked, true).hits, &UiAction::Disconnect);
    b.shows(guide(vec![ready_row()])).await;
    b.phone_gets("close", |v| v["event"] == "closed").await;
    b.phone_appears().await;
    b.phone_stays_quiet(Duration::from_millis(900)).await;
}

#[tokio::test]
async fn pulling_the_grip_steps_through_the_three_sizes() {
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.pull(true);
    b.window_becomes(SPLIT).await;
    b.pull(true);
    b.shows(FullView::Tab("投屏中")).await;
    b.pull(false);
    b.shows(FullView::Hidden).await;
    b.at_edge(EdgeView::Grip).await;
    b.window_becomes(SPLIT).await;
    b.pull(false);
    b.window_becomes(FULL).await;
    b.pull(false);
    b.at_edge(EdgeView::Grip).await;

    b.car.send_replace(Some(CarReading { gear: VehicleGear::Drive, ..PARKED }));
    b.window_becomes(SPLIT).await;
    b.pull(false);
    b.at_edge(EdgeView::Bar(Bar { layout: SPLIT, width: Width::WhenParked, ..PLAYING })).await;
    assert_eq!(b.window(), SPLIT);
}

#[tokio::test]
async fn the_grip_opens_the_bar_and_closes_it() {
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.choose_in_bar(PLAYING, UiAction::CloseBar).await;
    b.at_edge(EdgeView::Grip).await;
    b.choose_in_bar(PLAYING, UiAction::CloseBar).await;
    b.at_edge(EdgeView::Grip).await;
}

#[tokio::test]
async fn the_first_picture_explains_the_grip_until_it_is_used() {
    let mut b = Bench::start_with(false).await;
    for _ in 0..2 {
        b.phone_appears().await;
        b.at_edge(EdgeView::Hint).await;
        // The driver goes on with the phone meanwhile, and no tap is wasted.
        b.presenter(PresenterInboundEvent::Touch(NormalizedTouch { phase: TouchPhase::Down, pointer_id: 0, x: 0.5, y: 0.5, timestamp_ms: 1 }));
        b.phone_gets("touch", |v| v["type"] == "touch" && v["action"] == "down").await;
        b.at_edge(EdgeView::Grip).await;
        assert!(!DeviceStore::open(&b.dir).knows_controls());
        b.choose_in_bar(Bar { hint: Some(ui::HINT_DRAG), ..PLAYING }, UiAction::AskDisconnect).await;
        let asked = EdgeView::Bar(Bar { hint: Some(ui::HINT_DRAG), disconnect: Disconnect::Asked, ..PLAYING });
        b.at_edge(asked).await;
        b.tap(SURFACE_EDGE, &ui::render_edge(asked, true).hits, &UiAction::Disconnect);
        let list = guide(vec![ready_row()]);
        b.shows(list.clone()).await;
        b.tap_full(&list, &UiAction::Connect("fake-phone-1".into()));
    }
    b.at_edge(EdgeView::Hint).await;
    b.pull(true);
    b.window_becomes(SPLIT).await;
    b.at_edge(EdgeView::Grip).await;
    assert!(DeviceStore::open(&b.dir).knows_controls());
}

#[tokio::test]
async fn reversing_lifts_fingers_the_phone_thinks_are_down() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.presenter(PresenterInboundEvent::Touch(NormalizedTouch { phase: TouchPhase::Down, pointer_id: 1, x: 0.5, y: 0.5, timestamp_ms: 1 }));
    b.phone_gets("down", |v| v["type"] == "touch" && v["action"] == "down").await;
    b.car.send_replace(Some(CarReading { gear: VehicleGear::Reverse, ..PARKED }));
    let t = b.phone_gets("cancel", |v| v["type"] == "touch" && v["action"] == "cancel").await;
    assert_eq!(t["pointerId"], 1);
}

#[tokio::test]
async fn the_window_follows_the_gear_and_hides_when_the_car_stops_answering() {
    use HeadunitViewportLayout::{Hidden, RightSplit};
    let mut b = Bench::start().await;
    b.window_becomes(FULL).await;
    b.phone_appears().await;
    b.plays().await;
    let gear = |gear| Some(CarReading { gear, ..PARKED });
    for (reading, want) in [
        (gear(VehicleGear::Drive), RightSplit),
        (gear(VehicleGear::Reverse), Hidden),
        (Some(PARKED), FULL),
        (Some(CarReading { camera_showing: true, ..PARKED }), Hidden),
        (gear(VehicleGear::Drive), RightSplit),
        (None, Hidden),
    ] {
        b.car.send_replace(reading);
        b.window_becomes(want).await;
    }
    // The blind spot picture is beside the split view: the map stays, without so much as a message to the phone.
    b.car.send_replace(gear(VehicleGear::Drive));
    b.window_becomes(RightSplit).await;
    b.phone_stays_quiet(Duration::from_millis(100)).await;
    b.car.send_replace(Some(CarReading { gear: VehicleGear::Drive, camera_on_the_left: true, ..PARKED }));
    b.phone_stays_quiet(Duration::from_millis(200)).await;
    assert_eq!(b.window(), RightSplit);
    b.car.send_replace(None);
    b.window_becomes(Hidden).await;
    // A phone that shows up now is not asked for anything the driver could not see.
    b.phone.commands.send(PhoneCommand::Close(4005)).unwrap();
    b.phone_gets("close", |v| v["event"] == "closed").await;
    b.phone_appears().await;
    b.phone_stays_quiet(Duration::from_millis(400)).await;
}

#[tokio::test]
async fn full_width_waits_until_the_car_has_settled_unless_the_driver_asks() {
    use HeadunitViewportLayout::{Hidden, RightSplit};
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    let reverse = Some(CarReading { gear: VehicleGear::Reverse, ..PARKED });
    for _ in 0..2 {
        b.car.send_replace(reverse.clone());
        b.window_becomes(Hidden).await;
        b.car.send_replace(Some(PARKED));
        b.window_becomes(RightSplit).await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(b.window(), RightSplit);
    b.window_becomes(FULL).await;

    b.car.send_replace(reverse.clone());
    b.window_becomes(Hidden).await;
    b.car.send_replace(Some(PARKED));
    b.window_becomes(RightSplit).await;
    let asked = std::time::Instant::now();
    b.pull(false);
    b.window_becomes(FULL).await;
    assert!(asked.elapsed() < Duration::from_millis(150));
}

#[tokio::test]
async fn parked_with_the_foot_on_the_brake_the_gears_are_in_sight() {
    use HeadunitViewportLayout::RightSplit;
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.window_becomes(FULL).await;
    b.car.send_replace(Some(CarReading { gear_strip: true, ..PARKED }));
    b.window_becomes(RightSplit).await;
    // Pulling it over the gears says why not, and does not count as a wish for later.
    b.pull(false);
    b.at_edge(EdgeView::Bar(Bar { layout: SPLIT, width: Width::WhenBrakeReleased, ..PLAYING })).await;
    assert_eq!(b.window(), RightSplit);
    b.car.send_replace(Some(PARKED));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(b.window(), RightSplit, "a foot that comes back at once finds nothing has moved");
    b.window_becomes(FULL).await;
}

#[tokio::test]
async fn everything_over_the_picture_follows_the_cars_day_and_night() {
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.focus(Some(SEARCH_FIELD));
    b.keyboard_is(Some(&fresh_keyboard(SEARCH_FIELD, &[]))).await;
    let day = CarReading { dark_mode: false, ..PARKED };
    b.car.send_replace(Some(day.clone()));
    b.await_surface(&b.fanout.edge, SURFACE_EDGE, &ui::render_edge(EdgeView::Grip, false), "the grip by day").await;
    b.await_surface(&b.fanout.keyboard, SURFACE_KEYBOARD, &ui::keyboard::render_keyboard(&fresh_keyboard(SEARCH_FIELD, &[]), false), "the keyboard by day").await;
    b.car.send_replace(Some(CarReading { bluetooth: Bluetooth::Off, ..day }));
    let note = ui::render_overlay(OverlayView::Silence(Silence::OnThePhone), false);
    b.await_surface(&b.fanout.overlay, SURFACE_OVERLAY, &note, "the note by day").await;
}

#[tokio::test]
async fn put_away_it_opens_for_a_new_phone_but_not_for_a_reconnect() {
    let mut b = Bench::start().await;
    let nothing = guide(vec![]);
    b.shows(nothing.clone()).await;
    b.tap_full(&nothing, &UiAction::Minimize);
    b.shows(FullView::Tab("EVUI")).await;
    b.phone_appears().await;
    b.plays().await;
    b.choose_in_bar(PLAYING, UiAction::Minimize).await;
    b.shows(FullView::Tab("投屏中")).await;
    b.phone.commands.send(PhoneCommand::CutLink).unwrap();
    b.phone_gets("reconnect", |v| v["event"] == "paired" && v["resumed"] == true).await;
    b.shows(FullView::Tab("投屏中")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    b.shows(FullView::Tab("投屏中")).await;
    b.tap_full(&FullView::Tab("投屏中"), &UiAction::Restore);
    b.plays().await;
}

#[tokio::test]
async fn put_away_the_tab_says_what_the_phone_is_waiting_for() {
    let b = Bench::start().await;
    b.tap_full(&guide(vec![]), &UiAction::Minimize);
    b.shows(FullView::Tab("EVUI")).await;
    {
        let mut phone = b.phone.state.lock().unwrap();
        phone.decision = Decision::Reject;
        phone.answers_after = Duration::from_millis(1500); // Drawing takes a while without optimisation.
    }
    b.phone_appears().await;
    b.shows(FullView::Notice { title: "请在手机上点“允许连接”".into(), detail: NAME.into() }).await;
    let failed = FullView::Notice { title: "手机上点了“拒绝”".into(), detail: "点这里看怎么办".into() };
    b.shows(failed.clone()).await;
    b.tap_full(&failed, &UiAction::Restore);
    b.shows(FullView::Failed { device_id: "fake-phone-1".into(), name: NAME.into(), trouble: Trouble::Declined }).await;
}

#[tokio::test]
async fn the_guide_moves_on_when_a_phone_joins_the_hotspot() {
    let b = Bench::start().await;
    b.shows(guide(vec![])).await;
    b.phones.send(Scan { phones: vec![], joined: true }).await.unwrap();
    b.shows(FullView::Guide { hotspot: HotspotStatus::Off, phones: vec![], joined: true }).await;
    b.phones.send(Scan::default()).await.unwrap();
    b.shows(guide(vec![])).await;
}

#[tokio::test]
async fn adaptive_car_polling_drops_to_idle_when_minimized_and_wakes_immediately_on_activity() {
    let mut b = Bench::start().await;
    assert!(*b.car_poll_rx.borrow(), "visible guide window runs fast 150ms safety poll");

    // Minimizing with no connected phone and no open page switches D-Bus polling to idle standby (false).
    b.tap_full(&guide(vec![]), &UiAction::Minimize);
    b.shows(FullView::Tab("EVUI")).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), b.car_poll_rx.wait_for(|&fast| !fast))
        .await
        .expect("idle standby tier entered");

    // As soon as a phone connects (even before first picture), fast safety polling wakes immediately.
    b.phone_appears().await;
    let _ = tokio::time::timeout(Duration::from_secs(1), b.car_poll_rx.wait_for(|&fast| fast))
        .await
        .expect("fast safety poll woken on phone session");
    b.plays().await;
    assert!(*b.car_poll_rx.borrow());
}

#[tokio::test]
async fn explains_a_stopped_picture_and_recovers() {
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.phone.state.lock().unwrap().sending_video = false;
    tokio::time::sleep(Duration::from_millis(100)).await;
    b.phone.commands.send(PhoneCommand::StreamState("stopped", Some("虚拟屏已关闭，请在手机端重新开启"))).unwrap();
    b.shows(FullView::WaitingPicture { name: NAME.into(), wait: Wait::Trouble(Trouble::ScreenOff) }).await;
    b.phone.state.lock().unwrap().sending_video = true;
    b.plays().await;
}

/// The phone's encoder can miss the last pictures before things come to rest, and then repeats the one before them.
#[tokio::test]
async fn a_picture_that_comes_to_rest_is_asked_for_once_more() {
    let asks = |v: &Value| v["type"] == "request-key-frame";
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    // What the beginning brings along is not what this is about.
    tokio::time::sleep(Duration::from_millis(600)).await;
    b.phone_stays_quiet(Duration::ZERO).await;
    b.phone.state.lock().unwrap().sending_video = false;
    b.phone_gets("a request once the picture rests", asks).await;
    b.phone_stays_quiet(Duration::from_millis(1_500)).await;

    b.presenter(PresenterInboundEvent::Touch(NormalizedTouch { phase: TouchPhase::Down, pointer_id: 0, x: 0.5, y: 0.5, timestamp_ms: 1 }));
    b.presenter(PresenterInboundEvent::Touch(NormalizedTouch { phase: TouchPhase::Up, pointer_id: 0, x: 0.5, y: 0.5, timestamp_ms: 1 }));
    b.phone_gets("a request after the tap", asks).await;
    b.phone_gets("another one, for a page that takes longer", asks).await;
}

#[tokio::test]
async fn disconnecting_on_the_phone_does_not_reconnect_by_itself() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.phone.commands.send(PhoneCommand::Close(4005)).unwrap();
    let list = guide(vec![ready_row()]);
    b.shows(list.clone()).await;
    b.phone_appears().await;
    b.phone_stays_quiet(Duration::from_millis(900)).await;
    b.tap_full(&list, &UiAction::Connect("fake-phone-1".into()));
    b.plays().await;
}

#[tokio::test]
async fn a_phone_that_has_not_enabled_casting_is_listed_but_left_alone() {
    let mut b = Bench::start().await;
    b.seen.casting_enabled = false;
    b.phone_appears().await;
    let row = PhoneRow { status: "请在手机上点“开始投屏”".into(), can_connect: false, ..ready_row() };
    b.shows(guide(vec![row])).await;
    b.phone_stays_quiet(Duration::from_millis(400)).await;
    b.seen.casting_enabled = true;
    b.phone_appears().await;
    b.plays().await;
}

/// What the app does when it ends casting: it says why and hangs up. The pause lets a few more frames through, as a busy
/// phone would.
async fn phone_ends_casting(b: &Bench, why: &'static str) {
    b.phone.commands.send(PhoneCommand::StreamState("stopped", Some(why))).unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    b.phone.commands.send(PhoneCommand::Close(1001)).unwrap();
}

#[tokio::test]
async fn a_phone_that_got_too_hot_is_explained_instead_of_called_back() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    phone_ends_casting(&b, "手机温度过高，已停止投屏以保护设备。请等待手机降温后重新开启。").await;
    let hot = FullView::Failed { device_id: "fake-phone-1".into(), name: NAME.into(), trouble: Trouble::TooHot };
    b.shows(hot.clone()).await;
    b.phone_stays_quiet(Duration::from_millis(900)).await;
    b.shows(hot).await;
    // Started again on the phone: no tap on the car's screen needed.
    b.phone_appears().await;
    b.plays().await;
}

#[tokio::test]
async fn stopping_on_the_phone_goes_back_to_the_guide() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    phone_ends_casting(&b, "Android 投屏服务已停止").await;
    b.shows(FullView::Guide { hotspot: HotspotStatus::Off, phones: vec![PhoneRow { status: "未连上车机".into(), present: false, can_connect: false, can_forget: true, ..ready_row() }], joined: true }).await;
    b.phone_stays_quiet(Duration::from_millis(900)).await;
    b.phone_appears().await;
    b.plays().await;
}

#[tokio::test]
async fn a_picture_that_never_comes_can_be_asked_for_again() {
    let mut b = Bench::start().await;
    b.phone.state.lock().unwrap().sending_video = false;
    b.phone_appears().await;
    b.shows(FullView::WaitingPicture { name: NAME.into(), wait: Wait::Soon }).await;
    let overdue = FullView::WaitingPicture { name: NAME.into(), wait: Wait::Overdue(Some("fake-phone-1".into())) };
    b.shows(overdue.clone()).await;
    b.phone_gets("first pairing", |v| v["event"] == "paired").await;
    b.tap_full(&overdue, &UiAction::Connect("fake-phone-1".into()));
    b.phone_gets("second pairing", |v| v["event"] == "paired" && v["resumed"] == true).await;
    b.phone.state.lock().unwrap().sending_video = true;
    b.plays().await;
}

#[tokio::test]
async fn put_away_the_tab_gets_thin_until_something_happens() {
    let b = Bench::start().await;
    b.tap_full(&guide(vec![]), &UiAction::Minimize);
    b.shows(FullView::Tab("EVUI")).await;
    b.shows(FullView::ThinTab(Lamp::Off)).await;
    b.phone_appears().await;
    b.plays().await;
    b.choose_in_bar(PLAYING, UiAction::Minimize).await;
    b.shows(FullView::Tab("投屏中")).await;
    b.shows(FullView::ThinTab(Lamp::Projecting)).await;
    b.phone.state.lock().unwrap().sending_video = false;
    tokio::time::sleep(Duration::from_millis(100)).await;
    b.phone.commands.send(PhoneCommand::StreamState("stopped", Some("虚拟屏已关闭，请在手机端重新开启"))).unwrap();
    b.shows(FullView::Notice { title: "手机上的虚拟屏关了".into(), detail: "点这里看怎么办".into() }).await;
    b.tap_full(&FullView::ThinTab(Lamp::Projecting), &UiAction::Restore);
    b.shows(FullView::WaitingPicture { name: NAME.into(), wait: Wait::Trouble(Trouble::ScreenOff) }).await;
}

#[tokio::test]
async fn the_tab_stays_where_the_driver_moved_it() {
    let b = Bench::start().await;
    b.tap_full(&guide(vec![]), &UiAction::Minimize);
    b.shows(FullView::Tab("EVUI")).await;
    b.presenter(PresenterInboundEvent::TabMoved { y: 900 });
    let place = async |tab, y| {
        let want = encode_window_ipc(FULL, tab, y, ui::backdrop(true), false);
        let mut place = b.fanout.presenter_layout.subscribe();
        tokio::time::timeout(Duration::from_secs(2), place.wait_for(|p| p.as_ref() == Some(&want))).await.unwrap_or_else(|_| panic!("not at {y}")).unwrap();
    };
    let tab = FullView::Tab("EVUI");
    place(ui::tab_size(&tab), 900).await;
    assert_eq!(DeviceStore::open(&b.dir).tab_y(), 900);
    // The grip is the same thing at the other end of its way.
    b.tap_full(&tab, &UiAction::Restore);
    place(None, 900).await;
    b.presenter(PresenterInboundEvent::TabMoved { y: 300 });
    place(None, 300).await;
}

impl Bench {
    /// Taps the button with this label on the EvuiOS page, once the page has it.
    async fn tap_on_page(&self, title: &str, label: &str) {
        for _ in 0..250 {
            let status: Value = std::fs::read(self.dir.join("status.json")).map_or(Value::Null, |b| serde_json::from_slice(&b).unwrap());
            let page = &status["page"];
            if page["title"] == title
                && let Some(b) = page["buttons"].as_array().unwrap().iter().find(|b| b["label"] == label)
            {
                std::fs::write(self.dir.join("new"), b["request"].to_string()).unwrap();
                std::fs::rename(self.dir.join("new"), self.dir.join("request.json")).unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the page never had {label:?} under {title:?}");
    }
}

#[tokio::test]
async fn the_page_does_everything_the_window_can() {
    let mut b = Bench::start_as(true, true).await;
    b.phone_appears().await;
    b.plays().await;
    b.tap_on_page(NAME, "收起画面").await;
    b.shows(FullView::Tab("投屏中")).await;
    b.tap_on_page(NAME, "显示画面").await;
    b.plays().await;
    b.tap_on_page(NAME, "断开").await;
    b.shows(FullView::Tab("EVUI")).await;
    b.tap_on_page("小米 17 可以投屏", "连接").await;
    b.plays().await;
    b.phone_gets("a second pairing", |v| v["event"] == "paired" && v["resumed"] == true).await;
}

#[tokio::test]
async fn disconnecting_in_evuios_auto_minimizes_and_never_traps_on_guide() {
    let b = Bench::start_as(true, true).await;
    let page = |open: bool| std::fs::write(b.dir.join("page.json"), format!(r#"{{"open":{open}}}"#)).unwrap();
    let gone = encode_layout_ipc(HeadunitViewportLayout::Hidden);

    // 1. Opening EvuiOS WebApp while idle immediately hides the redundant X11 standby Guide window.
    page(true);
    let mut place = b.fanout.presenter_layout.subscribe();
    tokio::time::timeout(Duration::from_secs(3), place.wait_for(|p| p.as_ref() == Some(&gone)))
        .await
        .expect("idle X11 Guide must hide when EvuiOS page is open")
        .unwrap();

    // 2. When phone connects and plays, projection shows; when phone disconnects cleanly, X11 hides again (never Guide).
    b.phone_appears().await;
    b.plays().await;
    b.window_becomes(FULL).await;
    b.phone.commands.send(PhoneCommand::Close(4005)).unwrap();
    tokio::time::timeout(Duration::from_secs(3), place.wait_for(|p| p.as_ref() == Some(&gone)))
        .await
        .expect("clean disconnect with EvuiOS page open must hide X11 window immediately")
        .unwrap();

    // 3. With EvuiOS page closed, an abrupt disconnect followed by phone leaving scan auto-minimizes to Tab/Gone.
    page(false);
    tokio::time::sleep(Duration::from_millis(200)).await;
    b.tap_on_page("小米 17 可以投屏", "连接").await;
    b.plays().await;
    b.phone.commands.send(PhoneCommand::Close(1001)).unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    b.phones.send(Scan { phones: vec![], joined: true }).await.unwrap();
    b.shows(FullView::Tab("EVUI")).await;
    tokio::time::timeout(Duration::from_secs(4), place.wait_for(|p| p.as_ref() == Some(&gone)))
        .await
        .expect("abrupt disconnect after phone leaves scan must hide X11 window")
        .unwrap();
}

#[tokio::test]
async fn with_a_page_nothing_is_left_on_the_screen_when_idle() {
    let b = Bench::start_as(true, true).await;
    b.tap_full(&guide(vec![]), &UiAction::Minimize);
    b.shows(FullView::Tab("EVUI")).await;
    let mut place = b.fanout.presenter_layout.subscribe();
    let gone = encode_layout_ipc(HeadunitViewportLayout::Hidden);
    tokio::time::timeout(Duration::from_secs(4), place.wait_for(|p| p.as_ref() == Some(&gone))).await.expect("the tab goes away").unwrap();
    b.phone.state.lock().unwrap().decision = Decision::Reject;
    b.phone_appears().await;
    b.shows(FullView::Notice { title: "请在手机上点“允许连接”".into(), detail: NAME.into() }).await;
    tokio::time::timeout(Duration::from_secs(2), place.wait_for(|p| p.as_ref() != Some(&gone))).await.expect("it comes back").unwrap();
}

fn with_bluetooth(bluetooth: Bluetooth) -> Option<CarReading> {
    Some(CarReading { bluetooth, ..PARKED })
}

#[tokio::test]
async fn says_once_that_the_sound_is_still_on_the_phone() {
    let b = Bench::start().await;
    b.car.send_replace(with_bluetooth(Bluetooth::Off));
    b.phone_appears().await;
    b.plays().await;
    let told = OverlayView::Silence(Silence::OnThePhone);
    b.overlays(told).await;
    // Unanswered it goes away by itself, and a short interruption does not bring it back.
    b.overlays(OverlayView::Hidden).await;
    b.car.send_replace(with_bluetooth(Bluetooth::Connecting));
    tokio::time::sleep(Duration::from_millis(400)).await;
    b.car.send_replace(with_bluetooth(Bluetooth::Off));
    let mut overlay = b.fanout.overlay.subscribe();
    overlay.mark_unchanged();
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(!overlay.has_changed().unwrap(), "it was said again");
    // The bar still has it.
    let bar = Bar { hint: Some(Silence::OnThePhone.words()[2]), ..PLAYING };
    b.choose_in_bar(bar, UiAction::SetLayout(FULL)).await;
}

#[tokio::test]
async fn a_driver_who_wants_the_sound_on_the_phone_is_left_alone() {
    let b = Bench::start().await;
    b.car.send_replace(with_bluetooth(Bluetooth::Off));
    b.phone_appears().await;
    b.plays().await;
    let told = OverlayView::Silence(Silence::OnThePhone);
    b.overlays(told).await;
    b.tap(SURFACE_OVERLAY, &ui::render_overlay(told, true).hits, &UiAction::KnowSilence);
    b.overlays(OverlayView::Hidden).await;
    assert!(DeviceStore::open(&b.dir).is_silent_by_choice("fake-phone-1"));
    // A phone that is heard nowhere is another matter.
    b.phone.commands.send(PhoneCommand::SoundAt("browser")).unwrap();
    b.overlays(OverlayView::Silence(Silence::Muted)).await;
    b.phone.commands.send(PhoneCommand::SoundAt("phone")).unwrap();
    b.overlays(OverlayView::Hidden).await;
}

#[tokio::test]
async fn without_a_clear_answer_from_the_car_nothing_is_claimed() {
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    let mut overlay = b.fanout.overlay.subscribe();
    overlay.mark_unchanged();
    for bluetooth in [Bluetooth::Unknown, Bluetooth::Connecting, Bluetooth::On("别人的手机".into())] {
        b.car.send_replace(with_bluetooth(bluetooth));
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(!overlay.has_changed().unwrap());
    }
}

#[tokio::test]
async fn the_page_says_where_the_sound_comes_from() {
    let b = Bench::start_as(true, true).await;
    b.phone_appears().await;
    b.plays().await;
    for (bluetooth, note, warning) in [
        (Bluetooth::On("小米 17".into()), "声音走车机蓝牙，来自“小米 17”。", false),
        (Bluetooth::Off, "声音还在手机上。", true),
        (Bluetooth::Unknown, "", false),
    ] {
        b.car.send_replace(with_bluetooth(bluetooth.clone()));
        let mut page = Value::Null;
        for _ in 0..100 {
            page = serde_json::from_slice::<Value>(&std::fs::read(b.dir.join("status.json")).unwrap()).unwrap()["page"].take();
            if page["note"].as_str().is_some_and(|n| n.starts_with(note) && n.is_empty() == note.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(page["note"].as_str().unwrap().starts_with(note), "{bluetooth:?}: {page}");
        assert_eq!(page["warning"], warning, "{bluetooth:?}");
    }
}

const SEARCH_FIELD: [&str; 4] = ["text", "search", "搜索地点", "com.autonavi.minimap"];

/// The keyboard as it looks right after it opened.
fn fresh_keyboard([kind, action, hint, app]: [&str; 4], searches: &[&str]) -> KeyboardView {
    let editor = TextEditor { kind: kind.into(), action: action.into(), hint: Some(hint.into()), app: Some(app.into()), hears: true };
    Keyboard::new(editor, searches.iter().map(|s| (*s).to_owned()).collect()).view()
}

impl Bench {
    fn focus(&self, field: Option<[&'static str; 4]>) {
        self.phone.commands.send(PhoneCommand::Editor(field)).unwrap();
    }

    async fn keyboard_is(&self, view: Option<&KeyboardView>) {
        let want = view.map_or_else(Rendered::empty, |v| ui::keyboard::render_keyboard(v, true));
        self.await_surface(&self.fanout.keyboard, SURFACE_KEYBOARD, &want, &format!("{view:?}")).await;
    }

    fn finger(&self, down: bool, view: &KeyboardView, key: Key) {
        let hits = ui::keyboard::render_keyboard(view, true).hits;
        let (r, _) = hits.iter().find(|(_, a)| *a == UiAction::Key(key)).expect("the key is there");
        self.presenter(PresenterInboundEvent::KeyboardTouch { down, slot: 0, x: (r.left() + 6.0) as u16, y: (r.top() + 6.0) as u16 });
    }

    fn type_key(&self, view: &KeyboardView, key: Key) {
        self.finger(true, view, key);
        self.finger(false, view, key);
    }
}

#[tokio::test]
async fn a_search_field_on_the_phone_is_typed_into_from_the_car() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.focus(Some(SEARCH_FIELD));
    let view = fresh_keyboard(SEARCH_FIELD, &[]);
    assert_eq!((view.pad, view.enter, view.words[0].as_str()), (Pad::Chinese, "搜索", "充电桩"));
    b.keyboard_is(Some(&view)).await;
    for c in "shenzhenbeizhan".chars() {
        b.type_key(&view, Key::Letter(c));
    }
    let v = b.phone_gets("the spelling", |v| v["event"] == "field" && v["composing"] == "shen'zhen'bei'zhan").await;
    assert_eq!(v["text"], "");
    b.type_key(&view, Key::Enter);
    let v = b.phone_gets("the search", |v| v["enter"] == true).await;
    assert_eq!((v["text"].as_str(), v["composing"].as_str()), (Some("深圳北站"), Some("")));
    b.keyboard_is(None).await;
    // Next time one tap is enough.
    b.focus(Some(SEARCH_FIELD));
    let view = fresh_keyboard(SEARCH_FIELD, &["深圳北站"]);
    b.keyboard_is(Some(&view)).await;
    b.type_key(&view, Key::Word(0));
    assert_eq!(b.phone_gets("the same search", |v| v["enter"] == true).await["text"], "深圳北站");
}

#[tokio::test]
async fn backspace_repeats_only_while_it_is_held() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    let field = ["text", "send", "", "com.tencent.mm"];
    b.focus(Some(field));
    let view = fresh_keyboard(field, &[]);
    b.keyboard_is(Some(&view)).await;
    b.type_key(&view, Key::Signs);
    let mut signs = view.clone();
    signs.pad = Pad::Signs;
    b.keyboard_is(Some(&signs)).await;
    for _ in 0..30 {
        b.type_key(&signs, Key::Sign('1'));
    }
    b.phone_gets("thirty digits", |v| v["text"].as_str().is_some_and(|t| t.len() == 30)).await;
    b.type_key(&signs, Key::Backspace);
    tokio::time::sleep(Duration::from_millis(700)).await;
    b.phone_gets("one deletion", |v| v["text"].as_str().is_some_and(|t| t.len() == 29)).await;
    assert!(b.log.try_recv().is_err(), "a short press deletes once");
    b.finger(true, &signs, Key::Backspace);
    b.phone_gets("many deletions", |v| v["text"].as_str().is_some_and(|t| t.len() == 20)).await;
    b.finger(false, &signs, Key::Backspace);
    tokio::time::sleep(Duration::from_millis(100)).await;
    b.phone_stays_quiet(Duration::from_millis(400)).await;
}

#[tokio::test]
async fn the_keyboard_goes_when_the_field_the_picture_or_the_driver_goes() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    let view = fresh_keyboard(SEARCH_FIELD, &[]);
    let open = |b: &Bench| b.focus(Some(SEARCH_FIELD));
    open(&b);
    b.keyboard_is(Some(&view)).await;
    // A field that loses the focus for a moment keeps its keyboard.
    let mut changes = b.fanout.keyboard.subscribe();
    changes.mark_unchanged();
    b.focus(None);
    open(&b);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!changes.has_changed().unwrap(), "the keyboard flickered");
    b.focus(None);
    b.keyboard_is(None).await;
    // Closing it tells the phone, which would otherwise not ask again.
    open(&b);
    b.keyboard_is(Some(&view)).await;
    b.type_key(&view, Key::Hide);
    b.phone_gets("dismiss", |v| v["action"] == "dismiss").await;
    b.keyboard_is(None).await;
    // Put away it is gone, and opened again it is back.
    open(&b);
    b.keyboard_is(Some(&view)).await;
    b.pull(true);
    b.pull(true);
    b.keyboard_is(None).await;
    b.pull(false);
    b.keyboard_is(Some(&view)).await;
    b.phone.commands.send(PhoneCommand::CutLink).unwrap();
    b.keyboard_is(None).await;
}

#[tokio::test]
async fn a_spoken_place_is_searched_without_touching_the_screen_again() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.focus(Some(SEARCH_FIELD));
    let view = fresh_keyboard(SEARCH_FIELD, &[]);
    b.keyboard_is(Some(&view)).await;
    b.type_key(&view, Key::Speak);
    let v = b.phone_gets("the request to listen", |v| v["type"] == "voice-start").await;
    // `BridgeServer.handleVoiceStart`: 6 to 80 of [A-Za-z0-9._~-]
    let id = v["sessionId"].as_str().unwrap();
    assert!((6..=80).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b)));
    assert_eq!(v["target"], "ime");
    let say = |phase, words: &str| b.phone.commands.send(PhoneCommand::Voice(phase, Some(words.to_owned()))).unwrap();
    say("listening", "虹桥");
    say("listening", "虹桥火车站");
    say("final", "虹桥火车站");
    let v = b.phone_gets("the search", |v| v["enter"] == true).await;
    assert_eq!((v["text"].as_str(), v["composing"].as_str()), (Some("虹桥火车站"), Some("")), "the phone writes it, the car must not write it again");
    b.keyboard_is(None).await;
    // Remembered like a typed one, and a tap on it replaces what the app left in the field.
    b.focus(Some(SEARCH_FIELD));
    let view = fresh_keyboard(SEARCH_FIELD, &["虹桥火车站"]);
    b.keyboard_is(Some(&view)).await;
    b.type_key(&view, Key::Word(1));
    assert_eq!(b.phone_gets("another search", |v| v["enter"] == true).await["text"], "充电桩");
}

#[tokio::test]
async fn listening_stops_with_the_keyboard_and_is_not_asked_of_an_older_app() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.focus(Some(SEARCH_FIELD));
    let view = fresh_keyboard(SEARCH_FIELD, &[]);
    b.keyboard_is(Some(&view)).await;
    b.type_key(&view, Key::Speak);
    let id = b.phone_gets("the request to listen", |v| v["type"] == "voice-start").await["sessionId"].take();
    b.focus(None);
    let v = b.phone_gets("the end of it", |v| v["type"] == "voice-stop").await;
    assert_eq!((&v["sessionId"], v["cancel"].as_bool()), (&id, Some(true)));

    b.phone.state.lock().unwrap().hears = false;
    b.phone.commands.send(PhoneCommand::CutLink).unwrap();
    b.phone_gets("the car again", |v| v["event"] == "paired").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    b.focus(Some(SEARCH_FIELD));
    let editor = TextEditor { kind: "text".into(), action: "search".into(), hint: Some(SEARCH_FIELD[2].into()), app: Some(SEARCH_FIELD[3].into()), hears: false };
    let view = Keyboard::new(editor, vec![]).view();
    assert!(!view.can_speak);
    b.keyboard_is(Some(&view)).await;
}

/// On the car's Bluetooth.
fn playing(source: Source, phone_plays: bool) -> Option<CarReading> {
    Some(CarReading { bluetooth: Bluetooth::On(NAME.into()), sound: Sound { source, phone_plays, native_playing: false }, ..PARKED })
}

#[tokio::test]
async fn one_tap_makes_the_car_play_the_phone() {
    let mut b = Bench::start().await;
    b.car.send_replace(playing(Source::Other, true));
    b.phone_appears().await;
    b.plays().await;
    let told = OverlayView::Silence(Silence::OtherSource);
    b.overlays(told).await;
    b.tap(SURFACE_OVERLAY, &ui::render_overlay(told, true).hits, &UiAction::HearPhone);
    b.overlays(OverlayView::Switch(Switch::Asked)).await;
    b.switches.recv().await.expect("the car is asked");
    b.car.send_replace(playing(Source::Phone, true));
    b.overlays(OverlayView::Switch(Switch::Done)).await;
    b.overlays(OverlayView::Hidden).await;
    assert!(b.switches.try_recv().is_err(), "asked once");
}

#[tokio::test]
async fn a_car_that_does_not_switch_is_not_called_switched() {
    let mut b = Bench::start().await;
    b.car.send_replace(playing(Source::Other, true));
    b.phone_appears().await;
    b.plays().await;
    let told = OverlayView::Silence(Silence::OtherSource);
    b.overlays(told).await;
    b.tap(SURFACE_OVERLAY, &ui::render_overlay(told, true).hits, &UiAction::KnowSilence);
    b.overlays(OverlayView::Hidden).await;
    // It is still in the bar.
    let bar = Bar { hint: Some(Silence::OtherSource.words()[2]), hint_switches: true, ..PLAYING };
    b.choose_in_bar(bar, UiAction::HearPhone).await;
    b.overlays(OverlayView::Switch(Switch::Asked)).await;
    b.switches.recv().await.expect("the car is asked");
    let failed = OverlayView::Switch(Switch::Failed);
    b.overlays(failed).await;
    b.tap(SURFACE_OVERLAY, &ui::render_overlay(failed, true).hits, &UiAction::KnowSilence);
    b.overlays(OverlayView::Hidden).await;
}

#[tokio::test]
async fn radio_with_a_silent_phone_is_nobodys_problem() {
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    let mut overlay = b.fanout.overlay.subscribe();
    overlay.mark_unchanged();
    for reading in [playing(Source::Other, false), playing(Source::Unknown, true), playing(Source::Phone, true)] {
        b.car.send_replace(reading);
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!overlay.has_changed().unwrap());
    }
}

#[tokio::test]
async fn the_page_can_switch_the_sound_too() {
    let mut b = Bench::start_as(true, true).await;
    b.car.send_replace(playing(Source::Other, true));
    b.phone_appears().await;
    b.plays().await;
    b.tap_on_page(NAME, "切到手机声音").await;
    b.switches.recv().await.expect("the car is asked");
}

fn touch(phase: TouchPhase) -> PresenterInboundEvent {
    PresenterInboundEvent::Touch(NormalizedTouch { phase, pointer_id: 0, x: 0.5, y: 0.5, timestamp_ms: 0 })
}

#[tokio::test]
async fn a_phone_that_does_not_answer_is_said_so_and_taps_in_between_do_not_count() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.presenter(touch(TouchPhase::Down));
    b.presenter(touch(TouchPhase::Up));
    b.phone_gets("a tap", |v| v["action"] == "up").await;

    b.phone.state.lock().unwrap().frozen = true;
    b.overlays(OverlayView::NoAnswer).await;
    b.shows(FullView::Hidden).await; // The last picture stays, and is told apart from a live one.
    assert!(b.told(FULL, true));
    b.presenter(touch(TouchPhase::Down));
    b.presenter(touch(TouchPhase::Up));
    // The window can still be put away. The note is in the middle, so the bar takes its words.
    b.open_bar().await;
    b.at_edge(EdgeView::Bar(Bar { hint: Some(ui::HINT_NO_ANSWER), ..PLAYING })).await;
    b.overlays(OverlayView::Hidden).await;
    b.presenter(touch(TouchPhase::Down)); // Puts the bar away.
    b.presenter(touch(TouchPhase::Up));
    b.at_edge(EdgeView::Grip).await;
    b.overlays(OverlayView::NoAnswer).await;

    b.phone.state.lock().unwrap().frozen = false;
    b.overlays(OverlayView::Hidden).await;
    assert!(b.told(FULL, false));
    b.phone_stays_quiet(Duration::from_millis(300)).await;
    b.presenter(touch(TouchPhase::Down));
    b.phone_gets("the next tap", |v| v["action"] == "down").await;
}

#[tokio::test]
async fn the_phone_hears_how_the_picture_arrives_if_it_wants_to() {
    for hears in [true, false] {
        let b = Bench::start().await;
        b.phone.state.lock().unwrap().hears = hears;
        b.phone_appears().await;
        b.plays().await;
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let state = b.phone.state.lock().unwrap();
        assert_eq!((state.stats.is_some(), state.network.is_some()), (hears, hears));
        if let (Some(stats), Some(network)) = (&state.stats, &state.network) {
            assert_eq!((&stats["fpsSource"], &stats["targetFps"], &stats["width"]), (&"presented".into(), &30.0.into(), &1920.into()));
            assert!(network["roundTripTimeMs"].as_f64().is_some_and(|ms| ms < 100.0) && network["stalled"] == false, "{network}");
        }
    }
}

#[tokio::test]
async fn the_presenter_learns_that_the_phone_mirrors_its_own_screen() {
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    let format = || b.fanout.config.read().unwrap().clone().map(|c| c[12..].to_vec());
    assert_eq!(format(), Some([1920u16, 1040, 30, 0].map(u16::to_be_bytes).concat()));
    b.phone.commands.send(PhoneCommand::Show(1)).unwrap();
    for _ in 0..200 {
        if format() == Some([1920u16, 1080, 30, 1].map(u16::to_be_bytes).concat()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("still {:?}", format());
}

#[tokio::test]
async fn a_phone_held_upright_leaves_the_rest_of_the_screen_to_the_car() {
    let b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.window_becomes(FULL).await;
    b.presenter(PresenterInboundEvent::Upright(true));
    b.window_becomes(HeadunitViewportLayout::RightSplit).await;
    let bar = Bar { layout: HeadunitViewportLayout::RightSplit, width: Width::WhenSideways, ..PLAYING };
    b.pull(false); // Wider does not help; the bar says what would.
    b.at_edge(EdgeView::Bar(bar)).await;

    // Turned sideways it gets the width back without waiting for the car to settle.
    let turned = std::time::Instant::now();
    b.presenter(PresenterInboundEvent::Upright(false));
    b.window_becomes(FULL).await;
    assert!(turned.elapsed() < Duration::from_millis(500));

    // The pages between two pictures are not for a strip.
    b.presenter(PresenterInboundEvent::Upright(true));
    b.window_becomes(HeadunitViewportLayout::RightSplit).await;
    b.phone.state.lock().unwrap().sending_video = false;
    b.phone.commands.send(PhoneCommand::StreamState("stopped", Some("虚拟屏已关闭，请在手机端重新开启"))).unwrap();
    b.window_becomes(FULL).await;
}

#[tokio::test]
async fn while_the_page_is_open_the_tab_keeps_out_of_its_way() {
    let b = Bench::start_as(true, true).await;
    let page = |open: bool| std::fs::write(b.dir.join("page.json"), format!(r#"{{"open":{open}}}"#)).unwrap();
    b.phone_appears().await;
    b.plays().await;
    page(true);
    tokio::time::sleep(Duration::from_millis(400)).await;
    std::fs::write(b.dir.join("request.json"), r#"{"do":"hide"}"#).unwrap();
    b.shows(FullView::ThinTab(Lamp::Projecting)).await;
    page(false); // Now it says where the picture went.
    b.shows(FullView::Tab("投屏中")).await;
}

#[tokio::test]
async fn native_tesla_popup_yields_window_and_voice_long_reaches_phone() {
    let mut b = Bench::start().await;
    b.phone_appears().await;
    b.plays().await;
    b.window_becomes(FULL).await;

    // Opening Tesla HVAC / Controls popup yields the projection window immediately without dropping the phone.
    b.car.send_replace(Some(CarReading { ui_popup: true, ..PARKED }));
    b.window_becomes(HeadunitViewportLayout::Hidden).await;

    // Closing the popup restores the projection window cleanly (session remained alive throughout).
    b.car.send_replace(Some(PARKED));
    b.window_becomes(FULL).await;

    // Steering wheel long-press voice routes VoiceLongAssistant (Android KEYCODE_ASSIST = 231) to the phone.
    b.clients
        .send(ClientEvent::Input(
            PresenterInboundEvent::Key(evui_media_bus::SemanticKey::VoiceLongAssistant),
        ))
        .unwrap();
    b.phone_gets("voice long assistant key", |v| v["type"] == "key" && v["keyCode"] == 231).await;

    // Steering wheel call accept/reject keys route KEYCODE_CALL (5) / KEYCODE_ENDCALL (6) to the phone.
    b.clients
        .send(ClientEvent::Input(
            PresenterInboundEvent::Key(evui_media_bus::SemanticKey::CallAccept),
        ))
        .unwrap();
    b.phone_gets("call accept key", |v| v["type"] == "key" && v["keyCode"] == 5).await;
    b.clients
        .send(ClientEvent::Input(
            PresenterInboundEvent::Key(evui_media_bus::SemanticKey::CallReject),
        ))
        .unwrap();
    b.phone_gets("call reject key", |v| v["type"] == "key" && v["keyCode"] == 6).await;

    // ADAS warning (FCW / ADDW / DDAW) shrinks full-width to RightSplit immediately and restores after settle.
    b.car.send_replace(Some(CarReading { warning: true, ..PARKED }));
    b.window_becomes(HeadunitViewportLayout::RightSplit).await;
    b.car.send_replace(Some(PARKED));
    b.window_becomes(FULL).await;
}

#[tokio::test]
async fn graded_alerts_fixed_size_and_debug_hud_work_end_to_end() {
    use crate::vehicle::{ALERT_FCW, ALERT_HANDS_ON};
    let b = Bench::start_as(true, true).await;
    let dir = b.dir.clone();
    let send_req = |req: &str| {
        std::fs::write(dir.join("new"), req).unwrap();
        std::fs::rename(dir.join("new"), dir.join("request.json")).unwrap();
    };
    b.phone_appears().await;
    b.plays().await;
    b.window_becomes(FULL).await;

    // Non-critical Hands-On alert yields to RightSplit; tapping FullWidth in edge bar manually covers it!
    b.car.send_replace(Some(CarReading { warning: true, warning_mask: ALERT_HANDS_ON, ..PARKED }));
    b.window_becomes(HeadunitViewportLayout::RightSplit).await;
    let bar = Bar { layout: HeadunitViewportLayout::RightSplit, width: Width::Free, disconnect: Disconnect::Offered, hint: None, hint_switches: false };
    b.choose_in_bar(bar, UiAction::SetLayout(FULL)).await;
    b.window_becomes(FULL).await;

    // Critical FCW alert still forces RightSplit and cannot be manually dismissed!
    b.car.send_replace(Some(CarReading { warning: true, warning_mask: ALERT_HANDS_ON | ALERT_FCW, ..PARKED }));
    b.window_becomes(HeadunitViewportLayout::RightSplit).await;

    // Fixed window size MUST NOT bypass critical FCW alerts, yet prevents auto-shrink for non-critical
    // alerts/blind-spot while speed is fresh, and Reverse gear ALWAYS hides!
    send_req(r#"{"do":"set_fixed_size","phone":"on"}"#);
    for _ in 0..40 {
        if let Ok(raw) = std::fs::read(dir.join("status.json"))
            && let Ok(v) = serde_json::from_slice::<Value>(&raw)
            && v["fixed_size"] == true
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(b.window(), HeadunitViewportLayout::RightSplit);
    b.car.send_replace(Some(CarReading {
        warning: true,
        warning_mask: ALERT_HANDS_ON,
        camera_on_the_left: true,
        ..PARKED
    }));
    b.window_becomes(FULL).await;
    b.car.send_replace(Some(CarReading { gear: VehicleGear::Reverse, ..PARKED }));
    b.window_becomes(HeadunitViewportLayout::Hidden).await;
    b.car.send_replace(Some(PARKED));
    b.window_becomes(FULL).await;

    // Enabling Debug HUD renders a non-empty SURFACE_OVERLAY while video is playing.
    send_req(r#"{"do":"set_debug_hud","phone":"on"}"#);
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut rx = b.fanout.overlay.subscribe();
        loop {
            if rx.borrow_and_update().len() > 20 {
                break;
            }
            let _ = rx.changed().await;
        }
    })
    .await
    .expect("debug HUD overlay should render onto SURFACE_OVERLAY");
}

#[tokio::test]
async fn projection_mode_hotspot_control_and_truthful_carplay_status() {
    let mut b = Bench::start_as(true, true).await;
    let dir = b.dir.clone();
    let send_req = |req: &str| {
        std::fs::write(dir.join("new"), req).unwrap();
        std::fs::rename(dir.join("new"), dir.join("request.json")).unwrap();
    };
    let wait_status = |pred: Box<dyn Fn(&Value) -> bool>| {
        let path = dir.join("status.json");
        async move {
            for _ in 0..100 {
                if let Ok(raw) = std::fs::read(&path)
                    && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && pred(&v)
                {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("status.json never matched predicate; latest={:?}", std::fs::read_to_string(&path));
        }
    };

    // BlueZ + MFi are ready, but hotspot is Off -> CarPlay must NOT claim ready=true.
    b.carplay_pairings.save("iphone-1".into(), [0x11u8; 32]);
    b.carplay_bt_status_tx.send_replace(CarPlayBtStatus {
        bt_type: "bluez-qca".into(),
        bluez_ready: true,
        can_switch_bluez: false,
        bt_overridden: false,
        bt_mac: Some("AA:BB:CC:DD:EE:01".into()),
        mfi_source: "chip".into(),
        mfi_ready: true,
        connected_phone: Some("林的 iPhone 16 Pro".into()),
        held_back: false,
        active_stage: "ready".into(),
        detail: "蓝牙与 MFi 就绪".into(),
        iphones: Vec::new(),
    });
    let st = wait_status(Box::new(|v| v["carplay"]["stage"] == "need_hotspot")).await;
    assert_eq!(st["carplay"]["ready"], false);
    assert_eq!(st["carplay"]["hotspot_ready"], false);
    assert_eq!(st["carplay"]["connected_phone"], "林的 iPhone 16 Pro");
    assert_eq!(st["carplay"]["paired_count"], 1);
    assert_eq!(st["projection_mode"], "auto");
    assert_eq!(st["default_layout"], "full_width");
    assert_eq!(st["carplay_scale"], "standard");
    assert_eq!(st["ui_style"], "hyperos");
    assert_eq!(st["hotspot"]["can_toggle"], true);
    assert_eq!(st["hotspot"]["share_cellular"], false);

    // Cellular share, default layout, CarPlay DPI scale, UI style, pairing clear, and CarPlay reconnect work via request.json.
    send_req(r#"{"do":"set_share_cellular","phone":"on"}"#);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.hotspot_ctrl_rx.recv()).await.unwrap(),
        Some(HotspotControl::SetShareCellular(true))
    );
    b.hotspot_share_tx.send_replace(Some(true));
    wait_status(Box::new(|v| v["hotspot"]["share_cellular"] == true)).await;

    send_req(r#"{"do":"set_default_layout","phone":"right_split"}"#);
    wait_status(Box::new(|v| v["default_layout"] == "right_split")).await;
    send_req(r#"{"do":"set_carplay_scale","phone":"large"}"#);
    wait_status(Box::new(|v| v["carplay_scale"] == "large")).await;
    send_req(r#"{"do":"set_ui_style","phone":"tactile"}"#);
    wait_status(Box::new(|v| v["ui_style"] == "tactile")).await;
    send_req(r#"{"do":"set_ui_style","phone":"studio"}"#);
    wait_status(Box::new(|v| v["ui_style"] == "studio")).await;
    send_req(r#"{"do":"clear_carplay_pairings"}"#);
    wait_status(Box::new(|v| v["carplay"]["paired_count"] == 0)).await;
    send_req(r#"{"do":"reconnect_carplay"}"#);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv()).await.unwrap(),
        Some(CarPlayBtControl::ReconnectNow)
    );

    // Clicking "开启车机热点" forwards HotspotControl::SetEnabled(true).
    send_req(r#"{"do":"set_hotspot_enabled","phone":"on"}"#);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.hotspot_ctrl_rx.recv()).await.unwrap(),
        Some(HotspotControl::SetEnabled(true))
    );

    // Once hotspot becomes Ready, CarPlay truthfully becomes ready=true.
    b.hotspot_tx.send_replace(HotspotStatus::Ready {
        ssid: "EVUI-TEST".into(),
        passphrase: "1234567890".into(),
        channel: 149,
    });
    let st = wait_status(Box::new(|v| v["carplay"]["ready"] == true)).await;
    assert_eq!(st["carplay"]["stage"], "ready");
    assert_eq!(st["carplay"]["hotspot_ready"], true);

    // Switching mode to "carplay" blocks EVUI auto-connect while keeping CarPlay enabled.
    send_req(r#"{"do":"set_projection_mode","phone":"carplay"}"#);
    wait_status(Box::new(|v| v["projection_mode"] == "carplay")).await;
    assert!(*b.carplay_enabled_rx.borrow());
    b.phone_appears().await;
    b.phone_stays_quiet(Duration::from_millis(500)).await;

    // Switching mode to "evui" disables CarPlay trigger and enables EVUI scanning & auto-connect.
    send_req(r#"{"do":"set_projection_mode","phone":"evui"}"#);
    let st = wait_status(Box::new(|v| v["projection_mode"] == "evui" && v["carplay"]["stage"] == "paused_by_mode")).await;
    assert_eq!(st["carplay"]["ready"], false);
    assert!(!*b.carplay_enabled_rx.borrow());
    assert_eq!(*b.scan_mode_rx.borrow(), crate::store::ProjectionMode::Evui);
    b.phone_appears().await;
    b.plays().await;
    let st = wait_status(Box::new(|v| {
        v["state"] == "projecting" && v["phone"]["connected"] == true && v["phone"]["protocol"] == "evui"
    }))
    .await;
    assert_eq!(st["state"], "projecting");
}

#[tokio::test]
async fn driving_side_cluster_and_pure_fullscreen_enforce_speed_fail_safe() {
    use HeadunitViewportLayout::{FullWidth, RightSplit, SideCluster};
    let mut b = Bench::start_as(true, true).await;
    let dir = b.dir.clone();
    let send_req = |req: &str| {
        std::fs::write(dir.join("new"), req).unwrap();
        std::fs::rename(dir.join("new"), dir.join("request.json")).unwrap();
    };
    let wait_status = |pred: Box<dyn Fn(&Value) -> bool>| {
        let path = dir.join("status.json");
        async move {
            for _ in 0..100 {
                if let Ok(raw) = std::fs::read(&path)
                    && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && pred(&v)
                {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("status.json never matched predicate; latest={:?}", std::fs::read_to_string(&path));
        }
    };

    b.phone_appears().await;
    b.plays().await;
    b.window_becomes(FULL).await;

    let driving = CarReading {
        gear: VehicleGear::Drive,
        speed_fresh: true,
        telemetry: evui_media_bus::VehicleTelemetry {
            gear: VehicleGear::Drive,
            speed_mps: Some(23.9), // ~86 km/h
            soc_percent: Some(72.0),
            rated_range_km: Some(342.0),
            left_turn_signal: true,
            autopilot_active: true,
            cruise_set_kph: Some(90),
            speed_limit_kph: Some(80),
            power_kw: Some(24),
            ..evui_media_bus::VehicleTelemetry::default()
        },
        ..PARKED
    };
    b.car.send_replace(Some(driving.clone()));

    // Request SideCluster via page request.json -> 190px cluster strip + 1730x1040 viewport
    send_req(r#"{"do":"set_default_layout","phone":"side_cluster"}"#);
    b.window_becomes(SideCluster).await;
    b.phone_gets("side cluster 1730 width", |v| v["type"] == "display-preference" && v["pixelWidth"] == 1730).await;
    let st = wait_status(Box::new(|v| v["default_layout"] == "side_cluster" && v["active_layout"] == "side_cluster")).await;
    assert!(st.get("layout_note").is_none());

    let expected_cluster = ui::SideCluster {
        gear: VehicleGear::Drive,
        speed: Some(86),
        speed_unit_mph: false,
        left_turn_signal: true,
        right_turn_signal: false,
        autopilot_active: true,
        autopilot_mode: evui_media_bus::AutopilotMode::Autosteer,
        cruise_set: Some(90),
        speed_limit: Some(80),
        soc_percent: Some(72),
        rated_range_km: Some(342),
        charging: false,
        power_kw: Some(24),
        right_hand_drive: false,
        disconnect: Disconnect::Offered,
        link_weak: false,
    };
    b.at_edge(EdgeView::Cluster(expected_cluster)).await;

    // Tapping "断开" enters confirm state; touching the projection resets it cleanly so it never sticks.
    let cluster_hits = ui::render_edge(EdgeView::Cluster(expected_cluster), true).hits;
    b.tap(SURFACE_EDGE, &cluster_hits, &UiAction::AskDisconnect);
    let asked_cluster = ui::SideCluster { disconnect: Disconnect::Asked, ..expected_cluster };
    b.at_edge(EdgeView::Cluster(asked_cluster)).await;
    b.presenter(PresenterInboundEvent::Touch(NormalizedTouch {
        phase: TouchPhase::Down,
        pointer_id: 0,
        x: 0.5,
        y: 0.5,
        timestamp_ms: 100,
    }));
    b.at_edge(EdgeView::Cluster(expected_cluster)).await;

    // Tapping "纯净全屏" on the 190x1040 SideCluster switches straight to FullWidth (1920x1040)
    b.tap(SURFACE_EDGE, &cluster_hits, &UiAction::SetLayout(FullWidth));
    b.window_becomes(FullWidth).await;
    b.phone_gets("pure fullscreen 1920 width", |v| v["type"] == "display-preference" && v["pixelWidth"] == 1920).await;
    wait_status(Box::new(|v| v["default_layout"] == "full_width" && v["active_layout"] == "full_width")).await;

    // Speed heartbeat timeout (> 1s) immediately drops back to RightSplit (1180x1040) and reports layout_note
    b.car.send_replace(Some(CarReading { speed_fresh: false, ..driving }));
    b.window_becomes(RightSplit).await;
    b.phone_gets("fail-safe split 1180 width", |v| v["type"] == "display-preference" && v["pixelWidth"] == 1180).await;
    let st_fail = wait_status(Box::new(|v| v["active_layout"] == "right_split" && v["layout_note"].is_string())).await;
    assert!(st_fail["layout_note"].as_str().unwrap().contains("车速心跳"));
}

#[tokio::test]
async fn unminimized_projection_clears_no_raise_even_while_evuios_page_is_open() {
    let b = Bench::start_as(true, true).await;
    // Simulate `evui.connect`'s own web page open inside EvuiOS (`os_overlay = true`).
    b.car.send_replace(Some(CarReading { os_overlay: true, ..PARKED }));

    b.phone_appears().await;
    b.plays().await;
    b.window_becomes(FULL).await;

    // While unminimized and playing, `kNoRaise` (`0x04` in byte 5) MUST be 0 so `EVUIView` raises above `QtCar`.
    let layout_pkt = b.fanout.presenter_layout.borrow().clone().expect("active layout packet");
    assert_eq!(layout_pkt[5] & 0x04, 0, "unminimized projection must not suppress X11 raise");

    // Minimizing back to the edge tab while `os_overlay` is true sets `kNoRaise` (`0x04`) so the tab yields cleanly.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"hide"}"#).unwrap();
    for _ in 0..80 {
        if let Some(pkt) = b.fanout.presenter_layout.borrow().clone()
            && pkt.get(12) == Some(&3)
        {
            assert_eq!(pkt[5] & 0x04, 0x04, "minimized tab should set kNoRaise while os_overlay is true");
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("minimized tab layout packet never observed");
}

#[tokio::test]
async fn status_json_reports_live_hotspot_join_discovered_devices_and_session_phase() {
    let b = Bench::start_as(true, true).await;
    let status_path = b.dir.join("status.json");
    let wait_status = |pred: Box<dyn Fn(&Value) -> bool>| {
        let path = status_path.clone();
        async move {
            for _ in 0..100 {
                if let Ok(raw) = std::fs::read(&path)
                    && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && pred(&v)
                {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("status.json never matched predicate; latest={:?}", std::fs::read_to_string(&path));
        }
    };

    // 1. Phone joins hotspot Wi-Fi before opening EVUI / CarWith: `hotspot.joined` turns true while `phone.phase == "idle"`.
    b.phones.send(Scan { phones: vec![], joined: true }).await.unwrap();
    let st_joined = wait_status(Box::new(|v| v["hotspot"]["joined"] == true && v["phone"]["phase"] == "idle")).await;
    assert_eq!(st_joined["devices"].as_array().unwrap().len(), 0);

    // 2. Phone opens EVUI but hasn't tapped "开始投屏" yet: appears in `devices[]` with `casting_enabled == false`.
    let standby = FoundPhone { casting_enabled: false, ..b.seen.clone() };
    b.phones.send(Scan { phones: vec![standby], joined: true }).await.unwrap();
    let st_seen = wait_status(Box::new(|v| {
        v["devices"].as_array().is_some_and(|arr| {
            arr.len() == 1
                && arr[0]["protocol"] == "evui"
                && arr[0]["present"] == true
                && arr[0]["casting_enabled"] == false
        })
    }))
    .await;
    assert_eq!(st_seen["phone"]["phase"], "idle");

    // 3. Phone enables casting -> connects -> starts playing (`phone.phase == "playing"`, `minimized == false`).
    b.phone_appears().await;
    b.plays().await;
    let st_play = wait_status(Box::new(|v| {
        v["state"] == "projecting"
            && v["phone"]["phase"] == "playing"
            && v["phone"]["protocol"] == "evui"
            && v["phone"]["minimized"] == false
    }))
    .await;
    assert_eq!(st_play["phone"]["name"], NAME);

    // 4. Hiding window reports `phone.minimized == true` while staying in `playing` phase.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"hide"}"#).unwrap();
    wait_status(Box::new(|v| v["phone"]["phase"] == "playing" && v["phone"]["minimized"] == true)).await;
}

#[tokio::test]
async fn android_auto_status_tracks_hotspot_bluez_mode_and_reconnect() {
    let mut b = Bench::start_as(true, true).await;
    let status_path = b.dir.join("status.json");
    let wait_status = |pred: Box<dyn Fn(&Value) -> bool>| {
        let path = status_path.clone();
        async move {
            for _ in 0..100 {
                if let Ok(raw) = std::fs::read(&path)
                    && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && pred(&v)
                {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("status.json never matched predicate; latest={:?}", std::fs::read_to_string(&path));
        }
    };

    // Enable BlueZ + hotspot -> Android Auto becomes ready even without MFi chip!
    b.carplay_bt_status_tx.send_replace(CarPlayBtStatus {
        bt_type: "bluez-qca".into(),
        bluez_ready: true,
        can_switch_bluez: true,
        bt_overridden: true,
        bt_mac: Some("02:00:00:AA:BB:CC".into()),
        mfi_source: "none".into(),
        mfi_ready: false,
        connected_phone: None,
        held_back: false,
        active_stage: "ready".into(),
        detail: "ready".into(),
        iphones: Vec::new(),
    });
    b.aa_bt_status_tx.send_replace(AaBtStatus {
        connected_phone: Some("Pixel 9 Pro".into()),
        held_back: false,
        active_stage: "ready".into(),
        detail: "蓝牙就绪".into(),
        ap_bssid: Some("02:00:00:DD:EE:FF".into()),
    });
    b.hotspot_tx.send_replace(HotspotStatus::Ready {
        ssid: "EVUI-AA".into(),
        passphrase: "1234567890".into(),
        channel: 149,
    });

    let st = wait_status(Box::new(|v| {
        v["android_auto"]["ready"] == true
            && v["android_auto"]["connected_phone"] == "Pixel 9 Pro"
            && v["android_auto"]["tcp_port"] == 7019
    }))
    .await;
    assert_eq!(st["android_auto"]["ap_bssid"], "02:00:00:DD:EE:FF");

    // Lock to `android_auto` -> carplay_enabled becomes false while android_auto_enabled stays true
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_projection_mode","phone":"android_auto"}"#).unwrap();
    wait_status(Box::new(|v| v["projection_mode"] == "android_auto")).await;
    assert!(!*b.carplay_enabled_rx.borrow());
    assert!(*b.android_auto_enabled_rx.borrow());

    // Reconnect Android Auto request reaches bt control channel
    std::fs::write(b.dir.join("request.json"), r#"{"do":"reconnect_android_auto"}"#).unwrap();
    let ctrl = tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ctrl, CarPlayBtControl::ReconnectAndroidAuto);
}

#[tokio::test]
async fn mfi_certificate_import_policy_and_clear_via_request_file() {
    use p256::ecdsa::SigningKey;
    use p256::pkcs8::EncodePrivateKey;
    use serde_json::Value;

    let b = Bench::start_as(true, true).await;
    let status_path = b.dir.join("status.json");
    let wait_status = |pred: Box<dyn Fn(&Value) -> bool>| {
        let path = status_path.clone();
        async move {
            for _ in 0..80 {
                if let Ok(raw) = std::fs::read(&path)
                    && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && pred(&v)
                {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("status.json never matched predicate; latest={:?}", std::fs::read_to_string(&path));
        }
    };

    // BlueZ + hotspot ready, but NO onboard MFi chip -> CarPlay stage is `need_mfi`.
    b.carplay_bt_status_tx.send_replace(CarPlayBtStatus {
        bt_type: "bluez-qca".into(),
        bluez_ready: true,
        can_switch_bluez: true,
        bt_overridden: true,
        bt_mac: Some("02:00:00:AA:BB:CC".into()),
        mfi_source: "none".into(),
        mfi_ready: false,
        connected_phone: None,
        held_back: false,
        active_stage: "ready".into(),
        detail: "missing mfi".into(),
        iphones: Vec::new(),
    });
    b.hotspot_tx.send_replace(HotspotStatus::Ready {
        ssid: "EVUI-MFI".into(),
        passphrase: "1234567890".into(),
        channel: 149,
    });
    let st = wait_status(Box::new(|v| v["carplay"]["stage"] == "need_mfi")).await;
    assert_eq!(st["carplay"]["mfi_ready"], false);
    assert_eq!(st["carplay"]["mfi_custom_installed"], false);

    // Stage valid P-256 key + synthetic cert matching the key, then trigger `import_mfi_cert`.
    let sk = SigningKey::from_bytes(&[0x33u8; 32].into()).unwrap();
    let vk_point = sk.verifying_key().to_encoded_point(false);
    let mut cert_der = Vec::new();
    cert_der.extend_from_slice(&[0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01]);
    cert_der.extend_from_slice(&[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]);
    cert_der.extend_from_slice(&[0x03, 0x42, 0x00]);
    cert_der.extend_from_slice(vk_point.as_bytes());
    std::fs::write(
        b.dir.join(crate::mfi_manager::STAGED_KEY_FILENAME),
        sk.to_pkcs8_der().unwrap().as_bytes(),
    )
    .unwrap();
    std::fs::write(b.dir.join(crate::mfi_manager::STAGED_CERT_FILENAME), &cert_der).unwrap();
    std::fs::write(b.dir.join("request.json"), r#"{"do":"import_mfi_cert"}"#).unwrap();

    let st = wait_status(Box::new(|v| {
        v["carplay"]["mfi_ready"] == true
            && v["carplay"]["mfi_source"] == "files"
            && v["carplay"]["mfi_custom_installed"] == true
            && v["carplay"]["ready"] == true
    }))
    .await;
    assert_eq!(st["carplay"]["mfi_notice_error"], false);
    assert!(st["carplay"]["mfi_cert_sha256"].as_str().unwrap().len() >= 12);

    // Switch MFi policy to `custom_first` and verify status reflects it.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_mfi_policy","phone":"custom_first"}"#).unwrap();
    wait_status(Box::new(|v| v["carplay"]["mfi_policy"] == "custom_first")).await;

    // Clear custom cert -> immediately returns to `need_mfi` with `mfi_ready == false`.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"clear_mfi_cert"}"#).unwrap();
    let st = wait_status(Box::new(|v| {
        v["carplay"]["mfi_ready"] == false
            && v["carplay"]["mfi_custom_installed"] == false
            && v["carplay"]["stage"] == "need_mfi"
    }))
    .await;
    assert_eq!(st["carplay"]["mfi_source"], "none");

    // Start on-demand phone QR upload server -> status.json exposes `url`, `qr`, and `expires_at_ms`.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"start_mfi_upload"}"#).unwrap();
    let st = wait_status(Box::new(|v| v["carplay"]["mfi_upload"].is_object())).await;
    assert!(st["carplay"]["mfi_upload"]["url"].as_str().unwrap().contains("/?t="));
    assert!(!st["carplay"]["mfi_upload"]["qr"].as_str().unwrap().is_empty());

    // Stop QR upload server -> `mfi_upload` disappears from status.json.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"stop_mfi_upload"}"#).unwrap();
    wait_status(Box::new(|v| v["carplay"]["mfi_upload"].is_null())).await;
}

#[tokio::test]
async fn carplay_advanced_settings_multi_iphone_and_diagnostics_export() {
    use crate::carplay_bt::CarPlayBtPhone;
    use serde_json::Value;

    let mut b = Bench::start_as(true, true).await;
    let status_path = b.dir.join("status.json");
    let wait_status = |pred: Box<dyn Fn(&Value) -> bool>| {
        let path = status_path.clone();
        async move {
            for _ in 0..80 {
                if let Ok(raw) = std::fs::read(&path)
                    && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && pred(&v)
                {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("status.json never matched predicate; latest={:?}", std::fs::read_to_string(&path));
        }
    };

    b.carplay_bt_status_tx.send_replace(CarPlayBtStatus {
        bt_type: "bluez-qca".into(),
        bluez_ready: true,
        can_switch_bluez: true,
        bt_overridden: true,
        bt_mac: Some("02:00:00:AA:BB:CC".into()),
        mfi_source: "chip".into(),
        mfi_ready: true,
        connected_phone: Some("我的 iPhone 16".into()),
        held_back: false,
        active_stage: "ready".into(),
        detail: "ready".into(),
        iphones: vec![
            CarPlayBtPhone {
                path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01".into(),
                mac: "AA:BB:CC:DD:EE:01".into(),
                name: "我的 iPhone 16".into(),
                connected: true,
                held_back: false,
            },
            CarPlayBtPhone {
                path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02".into(),
                mac: "AA:BB:CC:DD:EE:02".into(),
                name: "副驾的 iPhone 15".into(),
                connected: true,
                held_back: false,
            },
        ],
    });
    b.hotspot_tx.send_replace(HotspotStatus::Ready {
        ssid: "EVUI-DIAG".into(),
        passphrase: "9876543210".into(),
        channel: 149,
    });

    // 1. Advanced CarPlay tuning switches persist and appear in status.json
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_carplay_fps","phone":"30"}"#).unwrap();
    wait_status(Box::new(|v| v["carplay"]["fps"] == 30)).await;
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_carplay_codec","phone":"h264"}"#).unwrap();
    wait_status(Box::new(|v| v["carplay"]["hevc"] == false)).await;
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_carplay_dpi","phone":"180"}"#).unwrap();
    wait_status(Box::new(|v| v["carplay"]["dpi"] == 180)).await;
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_carplay_dock","phone":"right"}"#).unwrap();
    wait_status(Box::new(|v| v["carplay"]["dock_position"] == "right")).await;
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_carplay_night_mode","phone":"dark"}"#).unwrap();
    wait_status(Box::new(|v| v["carplay"]["night_mode"] == "dark")).await;
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_carplay_gps_mode","phone":"gcj02"}"#).unwrap();
    wait_status(Box::new(|v| v["carplay"]["gps_mode"] == "gcj02")).await;

    // 2. Multi-iPhone: mark phone 2 manual-only, select phone 2, and forget phone 1
    std::fs::write(
        b.dir.join("request.json"),
        r#"{"do":"set_carplay_phone_auto","phone":"AA:BB:CC:DD:EE:02:off"}"#,
    )
    .unwrap();
    let st = wait_status(Box::new(|v| {
        v["carplay"]["iphones"]
            .as_array()
            .is_some_and(|arr| arr.len() == 2 && arr[1]["auto_connect"] == false)
    }))
    .await;
    assert_eq!(st["carplay"]["iphones"][0]["auto_connect"], true);

    std::fs::write(
        b.dir.join("request.json"),
        r#"{"do":"select_carplay_phone","phone":"AA:BB:CC:DD:EE:02"}"#,
    )
    .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv()).await.unwrap(),
        Some(CarPlayBtControl::ConnectPhone("AA:BB:CC:DD:EE:02".into()))
    );

    std::fs::write(
        b.dir.join("request.json"),
        r#"{"do":"forget_carplay_phone","phone":"AA:BB:CC:DD:EE:01"}"#,
    )
    .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv()).await.unwrap(),
        Some(CarPlayBtControl::ForgetPhone("AA:BB:CC:DD:EE:01".into()))
    );

    // 3. One-click sanitized diagnostics export writes redacted `diagnostics.txt`
    std::fs::write(b.dir.join("request.json"), r#"{"do":"export_diagnostics"}"#).unwrap();
    wait_status(Box::new(|v| v["diagnostics_exported_ms"].is_u64())).await;
    let diag = std::fs::read_to_string(b.dir.join(crate::diagnostics::DIAGNOSTICS_FILENAME)).unwrap();
    assert!(diag.contains("EVUI Connect 脱敏诊断报告"));
    assert!(!diag.contains("9876543210"), "hotspot passphrase leaked!");

    // 4. Auto error upload toggle persists and updates status.json
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_auto_error_upload","phone":"on"}"#).unwrap();
    wait_status(Box::new(|v| v["error_report"]["enabled"] == true)).await;
    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_auto_error_upload","phone":"off"}"#).unwrap();
    wait_status(Box::new(|v| v["error_report"]["enabled"] == false)).await;
    assert!(!diag.contains("EVUI-DIAG"), "hotspot SSID leaked!");
    assert!(!diag.contains("02:00:00:AA:BB:CC"), "full BT MAC leaked!");
    assert!(diag.contains("XX:XX:XX:XX:BB:CC"));
    assert!(!diag.contains("AA:BB:CC:DD:EE:02"), "iPhone MAC leaked!");
}

#[tokio::test]
async fn mode_switch_gates_protocols_aborts_disallowed_session_and_restarts_individual_protocol() {
    use crate::store::ProjectionMode;
    use serde_json::Value;

    let mut b = Bench::start_as(true, true).await;
    let status_path = b.dir.join("status.json");
    let wait_status = |pred: Box<dyn Fn(&Value) -> bool>| {
        let path = status_path.clone();
        async move {
            for _ in 0..80 {
                if let Ok(raw) = std::fs::read(&path)
                    && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && pred(&v)
                {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("status.json never matched predicate; latest={:?}", std::fs::read_to_string(&path));
        }
    };

    // Start in Auto mode with an active EVUI session projecting.
    b.phone_appears().await;
    b.plays().await;
    wait_status(Box::new(|v| v["state"] == "projecting" && v["phone"]["protocol"] == "evui")).await;

    // 1. Restarting EVUI protocol aborts the active EVUI session, bumps scan_restart, and publishes protocol_notice.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"restart_protocol","phone":"evui"}"#).unwrap();
    let st = wait_status(Box::new(|v| {
        v["protocol_notice"].as_str().is_some_and(|s| s.contains("EVUI")) && v["protocol_notice_ms"].is_u64()
    }))
    .await;
    assert_eq!(*b.scan_restart_rx.borrow(), 1);
    assert!(st["state"] != "projecting", "restarting EVUI must abort active EVUI session");

    // 2. Reconnect EVUI, then switch mode to `carplay`: must abort active EVUI session, gate scan_mode/AA off, keep CarPlay on.
    b.phone_appears().await;
    b.plays().await;
    wait_status(Box::new(|v| v["state"] == "projecting" && v["phone"]["protocol"] == "evui")).await;

    std::fs::write(b.dir.join("request.json"), r#"{"do":"set_projection_mode","phone":"carplay"}"#).unwrap();
    let st = wait_status(Box::new(|v| v["projection_mode"] == "carplay" && v["state"] != "projecting")).await;
    assert_eq!(*b.scan_mode_rx.borrow(), ProjectionMode::CarPlay);
    assert!(*b.carplay_enabled_rx.borrow());
    assert!(!*b.android_auto_enabled_rx.borrow());
    assert!(
        st["devices"].as_array().unwrap().iter().all(|d| d["present"] == false),
        "disallowed EVUI phone must not remain present after mode switch"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv()).await.unwrap(),
        Some(CarPlayBtControl::ReconnectNow)
    );

    // 3. Per-protocol restart for CarPlay bumps carplay_restart and sends RestartCarPlay.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"restart_protocol","phone":"carplay"}"#).unwrap();
    wait_status(Box::new(|v| {
        v["protocol_notice"].as_str().is_some_and(|s| s.contains("CarPlay"))
    }))
    .await;
    assert_eq!(*b.carplay_restart_rx.borrow(), 1);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv()).await.unwrap(),
        Some(CarPlayBtControl::RestartCarPlay)
    );

    // 4. Per-protocol restart for Android Auto sends RestartAndroidAuto.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"restart_protocol","phone":"android_auto"}"#).unwrap();
    wait_status(Box::new(|v| {
        v["protocol_notice"].as_str().is_some_and(|s| s.contains("Android Auto"))
    }))
    .await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv()).await.unwrap(),
        Some(CarPlayBtControl::RestartAndroidAuto)
    );

    // 5. Per-protocol restart for CarLife (also via "carwith" alias) bumps scan_restart.
    std::fs::write(b.dir.join("request.json"), r#"{"do":"restart_protocol","phone":"carlife"}"#).unwrap();
    wait_status(Box::new(|v| {
        v["protocol_notice"].as_str().is_some_and(|s| s.contains("CarLife"))
    }))
    .await;
    assert_eq!(*b.scan_restart_rx.borrow(), 2);
}

#[tokio::test]
async fn carplay_and_aa_failure_preserve_protocol_and_primary_reconnect_triggers_bt() {
    let mut b = Bench::start_as(true, true).await;
    let status_path = b.dir.join("status.json");
    let wait_status = |pred: Box<dyn Fn(&Value) -> bool>| {
        let path = status_path.clone();
        async move {
            for _ in 0..80 {
                if let Ok(raw) = std::fs::read(&path)
                    && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && pred(&v)
                {
                    return v;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("status.json never matched predicate; latest={:?}", std::fs::read_to_string(&path));
        }
    };

    // Helper: create a TCP pair whose remote end immediately closes to trigger a handshake failure.
    let dead_tcp_pair = || async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client_fut = tokio::net::TcpStream::connect(addr);
        let (server, peer) = tokio::join!(listener.accept(), client_fut);
        let (sock, peer_addr) = server.unwrap();
        drop(peer.unwrap()); // EOF immediately -> LinkLost before picture
        (sock, peer_addr)
    };

    // 1. Android Auto handshake failure preserves phone.protocol == "android_auto" and primary reconnect button works.
    let (aa_sock, aa_peer) = dead_tcp_pair().await;
    b._android_auto.send((aa_sock, aa_peer)).await.unwrap();
    let st = wait_status(Box::new(|v| v["phone"]["phase"] == "failed")).await;
    assert_eq!(st["phone"]["protocol"], "android_auto");
    let req = st["page"]["buttons"][0]["request"].clone();
    assert_eq!(req["do"], "connect");
    std::fs::write(b.dir.join("request.json"), serde_json::to_vec(&req).unwrap()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv()).await.unwrap(),
        Some(CarPlayBtControl::ReconnectAndroidAuto)
    );
    wait_status(Box::new(|v| v["phone"]["phase"] == "idle")).await;

    // 2. CarPlay handshake failure preserves phone.protocol == "carplay" and primary reconnect button works.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client_fut = tokio::net::TcpStream::connect(addr);
    let (server, peer) = tokio::join!(listener.accept(), client_fut);
    let (cp_sock, cp_peer) = server.unwrap();
    let mut peer = peer.unwrap();
    use tokio::io::AsyncWriteExt;
    peer.write_all(b"GARBAGE\r\n\r\n").await.unwrap();
    drop(peer);
    b._carplay.send((cp_sock, cp_peer)).await.unwrap();
    let st = wait_status(Box::new(|v| v["phone"]["phase"] == "failed")).await;
    assert_eq!(st["phone"]["protocol"], "carplay");
    let req = st["page"]["buttons"][0]["request"].clone();
    assert_eq!(req["do"], "connect");
    std::fs::write(b.dir.join("request.json"), serde_json::to_vec(&req).unwrap()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b.carplay_bt_ctrl_rx.recv()).await.unwrap(),
        Some(CarPlayBtControl::ReconnectNow)
    );
    wait_status(Box::new(|v| v["phone"]["phase"] == "idle")).await;
}
