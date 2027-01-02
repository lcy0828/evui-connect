//! `evui.connect` projection daemon for `EvuiOS` (EVUI Android, Wireless CarPlay, CarLife+ / CarWith).
//!
//! - `evuios_feed`: live client to `EvuiOS`'s `/run/evuios/vehicle-feed.sock` (telemetry, GNSS, audio/BT commands).
//! - `softap`: follows `EvuiOS`'s standalone `evui.hotspot` service (`/run/evuios/hotspot/state.json`).
//! - `carplay_bt`: pure BlueZ `Profile1` iAP2 RFCOMM registration & Wireless CarPlay trigger.
//! - `link_scan`: finds phones on the `EvuiOS` car hotspot, or the phone whose hotspot the car joined.
//! - `hub`: decides which phone projects, reconnects, and drives the on-screen guide.
//! - `vehicle`: safety & driving viewport layout policy.
//! - `session`: input routing and media intake of the one running session.
//! - `fanout`: Unix socket to `evui-tesla-presenter` (decoupled video, audio, audio control, and dirty-band UI).

mod carplay_bt;
mod diagnostics;
mod error_report;
mod evuios_feed;
mod fanout;
mod hub;
mod ipc;
mod keyboard;
mod link_scan;
mod mfi_manager;
mod mfi_upload;
mod pinyin;
mod session;
mod softap;
mod status;
mod store;
mod trouble;
mod ui;
mod vehicle;

#[cfg(test)]
mod fake_phone;
#[cfg(test)]
mod hub_tests;

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use evui_carplay::airplay_info::CARPLAY_FEATURES;
use evui_carplay::crypto::AccessoryIdentity;
use evui_carplay::mdns::{CarPlayMdnsConfig, run_mdns_advertiser_with_nudge};
use evui_carplay::mfi::{
    MfiAuthenticator, TeslaHardwareMfiChip, select_mfi_identity, verify_mfi_identity,
};
use evui_carplay::pairing::PairingStore;
use evui_carplay::rtsp::DEFAULT_AIRPLAY_RTSP_PORT;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpListener, UnixListener};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};

use crate::carplay_bt::{AaBtStatus, CarPlayBtConfig, CarPlayBtControl, CarPlayBtStatus};
use crate::evuios_feed::{EvuiOsBtStackState, EvuiOsCommand};
use crate::fanout::{Fanout, serve_client};
use crate::hub::{Hub, HubConfig};
use crate::mfi_manager::SharedMfi;
use crate::link_scan::run_link_scan;
use crate::session::Router;
use crate::softap::{
    CARPLAY_PORT_SPAN, DEFAULT_EXTERNAL_HOTSPOT, DEFAULT_TESLA_ANDROID_AUTO_PORT, HotspotControl,
    HotspotStatus, SOFTAP_IFACE, SOFTAP_IPV4,
};
use crate::status::{RequestFile, StatusFile};
use crate::store::DeviceStore;

const DEFAULT_IPC_SOCKET: &str = "/run/evui-tesla-presenter.sock";
const HOTSPOT_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const CARPLAY_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_DATA_DIR: &str = "/opt/games/usr/evuios/data/evui.connect";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioRoutingPolicy {
    /// Default Bluetooth-safe policy: never opens ALSA/PipeWire so phone->car Bluetooth audio is never stolen.
    BluetoothSafe,
    /// Direct cabin PipeWire/ALSA playback for protocols streaming PCM/AAC to the headunit.
    CabinPipeWire,
}

#[derive(Debug)]
struct CliOptions {
    ipc_socket: PathBuf,
    evuios_vehicle_socket: PathBuf,
    data_dir: PathBuf,
    mfi_dir: Option<PathBuf>,
    status_file: Option<PathBuf>,
    request_file: Option<PathBuf>,
    external_hotspot: Option<PathBuf>,
    error_report_url: Option<String>,
    carplay_port: u16,
    android_auto_port: u16,
    disable_mdns: bool,
    /// Phones to probe in addition to hotspot clients, e.g. for bench tests without Wi-Fi hardware.
    phone_ips: Vec<Ipv4Addr>,
    audio_policy: AudioRoutingPolicy,
    check_mfi_only: bool,
    check_carplay_only: bool,
    print_version: bool,
}

impl CliOptions {
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut opts = Self {
            ipc_socket: PathBuf::from(DEFAULT_IPC_SOCKET),
            evuios_vehicle_socket: PathBuf::from(evuios_feed::DEFAULT_EVUIOS_VEHICLE_FEED),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            mfi_dir: None,
            status_file: None,
            request_file: None,
            external_hotspot: Some(PathBuf::from(DEFAULT_EXTERNAL_HOTSPOT)),
            error_report_url: std::env::var("EVUI_ERROR_REPORT_URL").ok(),
            carplay_port: DEFAULT_AIRPLAY_RTSP_PORT,
            android_auto_port: DEFAULT_TESLA_ANDROID_AUTO_PORT,
            disable_mdns: false,
            phone_ips: Vec::new(),
            audio_policy: AudioRoutingPolicy::BluetoothSafe,
            check_mfi_only: false,
            check_carplay_only: false,
            print_version: false,
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--version" | "-V" => opts.print_version = true,
                "--check-mfi" => opts.check_mfi_only = true,
                "--check-carplay" => opts.check_carplay_only = true,
                "--external-hotspot" => opts.external_hotspot = Some(PathBuf::from(value()?)),
                "--no-hotspot" => opts.external_hotspot = None,
                "--error-report-url" => opts.error_report_url = Some(value()?),
                "--no-mdns" => opts.disable_mdns = true,
                "--carplay-port" => opts.carplay_port = value()?.parse().map_err(|_| "--carplay-port: not a port")?,
                "--android-auto-port" => {
                    opts.android_auto_port = value()?.parse().map_err(|_| "--android-auto-port: not a port")?
                }
                "--data-dir" => opts.data_dir = PathBuf::from(value()?),
                "--mfi-dir" => opts.mfi_dir = Some(PathBuf::from(value()?)),
                "--status-file" => opts.status_file = Some(PathBuf::from(value()?)),
                "--request-file" => opts.request_file = Some(PathBuf::from(value()?)),
                "--ipc-socket" => opts.ipc_socket = PathBuf::from(value()?),
                "--evuios-vehicle-socket" => opts.evuios_vehicle_socket = PathBuf::from(value()?),
                "--phone-ip" => opts.phone_ips.push(value()?.parse().map_err(|_| "--phone-ip: not an IPv4 address")?),
                "--audio-mode" => match value()?.as_str() {
                    "bluetooth-safe" => opts.audio_policy = AudioRoutingPolicy::BluetoothSafe,
                    "cabin-pipewire" => opts.audio_policy = AudioRoutingPolicy::CabinPipeWire,
                    other => return Err(format!("--audio-mode: unknown mode {other}")),
                },
                other => return Err(format!("unknown option {other}")),
            }
        }
        Ok(opts)
    }

    fn mfi_search_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(dir) = &self.mfi_dir {
            dirs.push(dir.clone());
        }
        dirs.push(self.data_dir.join("mfi"));
        dirs.push(self.data_dir.join("offline-mfi"));
        dirs
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let opts = CliOptions::parse(std::env::args().skip(1)).unwrap_or_else(|e| {
        eprintln!("evui-tesla-daemon: {e}");
        std::process::exit(64);
    });
    if opts.print_version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let log_ring = diagnostics::LogRingBuffer::default();
    let (tracing_err_tx, tracing_err_rx) = mpsc::unbounded_channel();
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .with(diagnostics::LogRingLayer::new(
                log_ring.clone(),
                Some(tracing_err_tx),
            ))
            .init();
    }

    let mfi_dirs = opts.mfi_search_dirs();

    if opts.check_mfi_only {
        match TeslaHardwareMfiChip::probe_default() {
            Ok(chip) => {
                verify_mfi_identity(&chip)?;
                let cert = chip.certificate_der()?;
                println!("MFi source=onboard-chip (/dev/i2c-2@0x10) cert_bytes={} self_test=ok", cert.len());
                return Ok(());
            }
            Err(hw_err) => {
                if let Some(mfi) = select_mfi_identity(&mfi_dirs) {
                    let cert = mfi.certificate_der()?;
                    println!(
                        "MFi source={} cert_bytes={} self_test=ok (onboard chip unavailable: {hw_err})",
                        mfi.source_kind().as_str(),
                        cert.len()
                    );
                    return Ok(());
                }
                eprintln!("MFi probe: {hw_err}");
                std::process::exit(1);
            }
        }
    }

    if opts.check_carplay_only {
        let mfi = select_mfi_identity(&mfi_dirs);
        println!("{}", carplay_bt::describe_carplay_readiness(mfi.as_deref()).await);
        return Ok(());
    }

    let mut terminate = signal(SignalKind::terminate())?;

    std::fs::create_dir_all(&opts.data_dir)?;
    let mut store = DeviceStore::open(&opts.data_dir);
    store.enable_async_flush();
    let runtime_dir = opts
        .status_file
        .as_deref()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("EVUIOS_RUNTIME_DIR").map(PathBuf::from));
    let app_version = env!("CARGO_PKG_VERSION").to_owned();
    let installation_id = store.client_id().to_owned();
    error_report::install_panic_hook(
        opts.data_dir.clone(),
        runtime_dir.clone(),
        installation_id.clone(),
        app_version.clone(),
        log_ring.clone(),
    );
    error_report::check_unclean_exit_and_mark_alive(
        &opts.data_dir,
        runtime_dir.as_deref(),
        &installation_id,
        &app_version,
    );
    let error_reporter = error_report::ErrorReporter::spawn(
        error_report::ErrorReporterConfig {
            data_dir: opts.data_dir.clone(),
            runtime_dir: runtime_dir.clone(),
            installation_id,
            app_version,
            endpoints: error_report::parse_endpoints(opts.error_report_url.as_deref()),
            evuios_api: std::env::var("EVUIOS_API").ok(),
            initial_enabled: store.auto_error_upload(),
        },
        log_ring.clone(),
        Some(tracing_err_rx),
    );
    let carplay_identity =
        AccessoryIdentity::load_or_create(&opts.data_dir.join("carplay_identity.key"), "58:55:CA:1A:EE:01")?;
    let carplay_pairings = PairingStore::open(opts.data_dir.join("carplay_pairings.json"));
    let upload_dir = opts
        .request_file
        .as_deref()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| opts.data_dir.join("files"));
    let carplay_mfi = SharedMfi::probe(opts.data_dir.join("mfi"), mfi_dirs, upload_dir.clone(), store.mfi_policy());
    let mfi_now = carplay_mfi.status();
    if mfi_now.ready {
        tracing::info!(
            source = %mfi_now.source,
            policy = mfi_now.policy.as_str(),
            cert_bytes = mfi_now.cert_bytes,
            "Wireless CarPlay MFi identity verified"
        );
    } else {
        tracing::warn!("Wireless CarPlay MFi unavailable; waiting for onboard chip or imported mfi/ files");
    }

    let (leases_tx, leases_rx) = watch::channel(opts.phone_ips.iter().copied().collect::<BTreeSet<_>>());
    let (hotspot_tx, hotspot) = watch::channel(HotspotStatus::Off);
    let (hotspot_share_tx, hotspot_share_cellular) = watch::channel(None);
    let (stop_hotspot, hotspot_stopped) = watch::channel(false);
    let is_external_hotspot = opts.external_hotspot.is_some();
    let using_car_hotspot = is_external_hotspot && cfg!(target_os = "linux");
    let (hotspot_control, hotspot_task) = if let Some(ext_path) = opts.external_hotspot.clone() {
        tracing::info!(path = %ext_path.display(), "following EvuiOS car hotspot service (evui.hotspot)");
        let (tx, rx) = mpsc::unbounded_channel::<HotspotControl>();
        let task = tokio::spawn(softap::follow_external(
            ext_path,
            opts.data_dir.clone(),
            leases_tx,
            hotspot_tx,
            hotspot_share_tx,
            rx,
            hotspot_stopped,
        ));
        (Some(tx), Some(task))
    } else {
        (None, None)
    };

    let (car_tx, car) = watch::channel(None);
    let (os_bt_tx, os_bt_rx) = watch::channel(EvuiOsBtStackState::default());
    let (os_cmd_tx, os_cmd_rx) = mpsc::unbounded_channel::<EvuiOsCommand>();
    let (car_poll_tx, car_poll_rx) = watch::channel(false);
    let (wheel_state_tx, wheel_state_rx) = watch::channel(evuios_feed::WheelControlState::default());

    let (stop_carplay, carplay_stopped) = watch::channel(false);
    let carplay_airplay_active = Arc::new(AtomicBool::new(false));
    let android_auto_active = Arc::new(AtomicBool::new(false));
    let (carplay_enabled_tx, carplay_enabled_rx) = watch::channel(store.projection_mode().allows_carplay());
    let (android_auto_enabled_tx, android_auto_enabled_rx) =
        watch::channel(store.projection_mode().allows_android_auto());
    let (scan_mode_tx, scan_mode_rx) = watch::channel(store.projection_mode());
    let (carplay_restart_tx, carplay_restart_rx) = watch::channel(0u64);
    let (scan_restart_tx, scan_restart_rx) = watch::channel(0u64);
    let (suppress_carlife_tcp_tx, suppress_carlife_tcp_rx) = watch::channel(BTreeSet::<Ipv4Addr>::new());
    let (carplay_no_auto_tx, carplay_no_auto_rx) = watch::channel(store.carplay_no_auto_macs());
    let (carplay_bt_mac_tx, carplay_bt_mac) = watch::channel(None);
    let (carplay_bt_status_tx, carplay_bt_status) = watch::channel(CarPlayBtStatus::default());
    let (aa_bt_status_tx, aa_bt_status) = watch::channel(AaBtStatus::default());
    let (carplay_bt_control_tx, carplay_bt_control_rx) = mpsc::unbounded_channel::<CarPlayBtControl>();
    let (mdns_nudge_tx, mdns_nudge_rx) = watch::channel(0u64);

    let bt_task = tokio::spawn(carplay_bt::run(
        CarPlayBtConfig {
            identity: carplay_identity.clone(),
            mfi: carplay_mfi.clone(),
            carplay_port: opts.carplay_port,
            android_auto_port: opts.android_auto_port,
            hotspot: hotspot.clone(),
            carplay_enabled: carplay_enabled_rx.clone(),
            android_auto_enabled: android_auto_enabled_rx,
            carplay_no_auto_macs: carplay_no_auto_rx,
            airplay_connected: carplay_airplay_active.clone(),
            android_auto_connected: android_auto_active.clone(),
            os_bt: os_bt_rx,
            os_cmd_tx: os_cmd_tx.clone(),
            mdns_nudge_tx,
        },
        carplay_bt_mac_tx,
        carplay_bt_status_tx,
        aa_bt_status_tx,
        carplay_bt_control_rx,
        carplay_stopped.clone(),
    ));

    let mdns_task = if using_car_hotspot && !opts.disable_mdns {
        Some(tokio::spawn(run_carplay_mdns_supervisor(
            hotspot.clone(),
            carplay_enabled_rx,
            carplay_restart_rx,
            carplay_identity.clone(),
            opts.carplay_port,
            mdns_nudge_rx,
            carplay_stopped.clone(),
        )))
    } else {
        None
    };

    if let Some(parent) = opts.ipc_socket.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&opts.ipc_socket);
    let ipc_listener = UnixListener::bind(&opts.ipc_socket)?;
    tracing::info!(socket = %opts.ipc_socket.display(), "evui-tesla-daemon IPC listening");

    let fanout = Arc::new(Fanout::default());
    let router = Arc::new(Router::default());
    let (busy_tx, busy_rx) = watch::channel(false);
    let (phones_tx, phones_rx) = mpsc::channel(4);
    let (clients_tx, clients_rx) = mpsc::unbounded_channel();
    let (carplay_tx, carplay_rx) = mpsc::channel(4);
    let (android_auto_tx, android_auto_rx) = mpsc::channel(4);

    match listen_for_carplay(using_car_hotspot, opts.carplay_port) {
        Ok(listener) => {
            tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok(conn) => {
                            if carplay_tx.send(conn).await.is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            tracing::warn!("CarPlay TCP accept error (retrying): {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            });
        }
        Err(e) => tracing::error!("CarPlay port {} unavailable: {e}", opts.carplay_port),
    }

    match listen_for_carplay(using_car_hotspot, opts.android_auto_port) {
        Ok(listener) => {
            tracing::info!(port = opts.android_auto_port, "Wireless Android Auto TCP listener ready");
            tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok(conn) => {
                            if android_auto_tx.send(conn).await.is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            tracing::warn!("Android Auto TCP accept error (retrying): {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            });
        }
        Err(e) => tracing::error!("Android Auto port {} unavailable: {e}", opts.android_auto_port),
    }

    tokio::spawn(run_link_scan(
        leases_rx,
        busy_rx,
        scan_mode_rx,
        scan_restart_rx,
        suppress_carlife_tcp_rx,
        phones_tx,
    ));
    tokio::spawn(evuios_feed::run(
        opts.evuios_vehicle_socket.clone(),
        car_tx,
        os_bt_tx,
        clients_tx.clone(),
        wheel_state_rx,
        car_poll_rx,
        os_cmd_rx,
    ));

    let (switch_to_phone, mut switches) = mpsc::unbounded_channel();
    let switch_cmd_tx = os_cmd_tx.clone();
    tokio::spawn(async move {
        while switches.recv().await.is_some() {
            let _ = switch_cmd_tx.send(EvuiOsCommand::SwitchBluetoothAudio);
        }
    });
    let (pause_native_tx, mut pause_native_rx) = mpsc::unbounded_channel();
    let pause_cmd_tx = os_cmd_tx.clone();
    tokio::spawn(async move {
        while pause_native_rx.recv().await.is_some() {
            let _ = pause_cmd_tx.send(EvuiOsCommand::PauseNativeMedia);
        }
    });

    let carplay_port_range = using_car_hotspot
        .then(|| opts.carplay_port.saturating_add(1)..=opts.carplay_port.saturating_add(CARPLAY_PORT_SPAN));
    let (stop_hub, hub_stopped) = watch::channel(false);
    let hub_cfg = HubConfig {
        hotspot,
        hotspot_share_cellular,
        hotspot_control,
        external_hotspot: is_external_hotspot,
        car,
        car_poll_active: Some(car_poll_tx),
        switch_to_phone,
        pause_native_media: Some(pause_native_tx),
        carplay_identity,
        carplay_pairings,
        carplay_mfi,
        carplay_bt_mac,
        carplay_bt_status,
        aa_bt_status,
        carplay_bt_control: carplay_bt_control_tx,
        carplay_enabled: carplay_enabled_tx,
        android_auto_enabled: android_auto_enabled_tx,
        scan_mode: scan_mode_tx,
        carplay_restart: carplay_restart_tx,
        scan_restart: scan_restart_tx,
        suppress_carlife_tcp: Some(suppress_carlife_tcp_tx),
        carplay_no_auto_macs: carplay_no_auto_tx,
        carplay_airplay_active,
        android_auto_active,
        android_auto_port: opts.android_auto_port,
        android_auto_cert_dir: Some(opts.data_dir.join("android_auto")),
        carplay_port_range,
        audio_policy: opts.audio_policy,
        status_file: opts.status_file.clone().map(StatusFile::new),
        requests: opts.request_file.clone().map(RequestFile::new),
        upload_dir,
        runtime_dir,
        diagnostics_ring: log_ring,
        error_reporter,
        wheel_state: Some(wheel_state_tx),
        shutdown: Some(hub_stopped),
    };
    let hub = Hub::new(hub_cfg, store, fanout.clone(), router, busy_tx);
    let mut hub_task = tokio::spawn(hub.run(phones_rx, clients_rx, carplay_rx, android_auto_rx));

    let mut hub_exited = false;
    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break Ok(()),
            _ = terminate.recv() => break Ok(()),
            ended = &mut hub_task => {
                hub_exited = true;
                break Err(format!("session hub stopped: {ended:?}").into());
            }
            conn = ipc_listener.accept() => match conn {
                Ok((stream, _)) => drop(tokio::spawn(serve_client(stream, fanout.clone(), clients_tx.clone()))),
                Err(e) => tracing::warn!("IPC accept failed: {e}"),
            },
        }
    };
    tracing::info!("shutting down evui-tesla-daemon");
    if !hub_exited {
        stop_hub.send_replace(true);
        let _ = tokio::time::timeout(Duration::from_millis(600), hub_task).await;
    }
    error_report::clear_alive_marker(&opts.data_dir);
    let _ = std::fs::remove_file(&opts.ipc_socket);
    stop_carplay.send_replace(true);
    let _ = tokio::time::timeout(CARPLAY_STOP_TIMEOUT, bt_task).await;
    if let Some(task) = mdns_task {
        let _ = tokio::time::timeout(CARPLAY_STOP_TIMEOUT, task).await;
    }
    stop_hotspot.send_replace(true);
    if let Some(task) = hotspot_task
        && tokio::time::timeout(HOTSPOT_STOP_TIMEOUT, task).await.is_err()
    {
        tracing::error!("the car hotspot was not removed in time; the next start cleans it up");
    }
    result
}

/// Keeps the CarPlay mDNS advertiser (`_airplay._tcp.local.` + `_carplay-ctrl._tcp.local.`)
/// alive ONLY while the car SoftAP (`ve-evui0` / `192.168.49.1`) is up AND CarPlay mode is enabled.
/// Tears it down cleanly with RFC 6762 TTL=0 goodbye packets whenever CarPlay is disabled, restarted,
/// the hotspot drops, or the daemon stops.
async fn run_carplay_mdns_supervisor(
    mut hotspot: watch::Receiver<HotspotStatus>,
    mut carplay_enabled: watch::Receiver<bool>,
    mut restart_gen: watch::Receiver<u64>,
    identity: AccessoryIdentity,
    carplay_port: u16,
    mdns_nudge: watch::Receiver<u64>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        if *stop.borrow() {
            return;
        }
        let ready = matches!(*hotspot.borrow(), HotspotStatus::Ready { .. }) && *carplay_enabled.borrow();
        if !ready {
            tokio::select! {
                r = hotspot.changed() => { if r.is_err() { return; } }
                r = carplay_enabled.changed() => { if r.is_err() { return; } }
                r = restart_gen.changed() => { if r.is_err() { return; } let _ = restart_gen.borrow_and_update(); }
                r = stop.changed() => { if r.is_err() || *stop.borrow() { return; } }
            }
            continue;
        }

        let cfg = CarPlayMdnsConfig {
            iface: SOFTAP_IFACE.to_owned(),
            ipv4: SOFTAP_IPV4,
            instance_name: "EVUI Tesla".to_owned(),
            port: carplay_port,
            device_id: identity.device_id.clone(),
            pi: identity.accessory_id.clone(),
            pk_hex: identity.public_key_hex(),
            features: CARPLAY_FEATURES,
        };
        let (local_stop_tx, local_stop_rx) = watch::channel(false);
        let mut adv = tokio::spawn(run_mdns_advertiser_with_nudge(cfg, local_stop_rx, mdns_nudge.clone()));
        let mut fast_restart = false;

        loop {
            tokio::select! {
                res = &mut adv => {
                    if let Ok(Err(e)) = res {
                        tracing::warn!("CarPlay mDNS advertiser exited: {e}");
                    }
                    break;
                }
                r = hotspot.changed() => {
                    if r.is_err() || !matches!(*hotspot.borrow(), HotspotStatus::Ready { .. }) {
                        local_stop_tx.send_replace(true);
                        let _ = tokio::time::timeout(Duration::from_secs(1), adv).await;
                        break;
                    }
                }
                r = carplay_enabled.changed() => {
                    if r.is_err() || !*carplay_enabled.borrow_and_update() {
                        local_stop_tx.send_replace(true);
                        let _ = tokio::time::timeout(Duration::from_secs(1), adv).await;
                        break;
                    }
                }
                r = restart_gen.changed() => {
                    if r.is_err() {
                        return;
                    }
                    let _ = restart_gen.borrow_and_update();
                    tracing::info!("restarting CarPlay mDNS advertiser on user request");
                    local_stop_tx.send_replace(true);
                    let _ = tokio::time::timeout(Duration::from_secs(1), adv).await;
                    fast_restart = true;
                    break;
                }
                r = stop.changed() => {
                    if r.is_err() || *stop.borrow() {
                        local_stop_tx.send_replace(true);
                        let _ = tokio::time::timeout(Duration::from_secs(1), adv).await;
                        return;
                    }
                }
            }
        }

        if *stop.borrow() {
            return;
        }
        let delay = if fast_restart { Duration::from_millis(250) } else { Duration::from_secs(2) };
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            _ = stop.changed() => { if *stop.borrow() { return; } }
        }
    }
}

/// With the hotspot wanted, only its address is served. It may come up later or be rebuilt, hence `IP_FREEBIND`.
fn listen_for_carplay(hotspot: bool, port: u16) -> std::io::Result<TcpListener> {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_reuse_address(true)?;
    sock.set_nonblocking(true)?;
    #[cfg(target_os = "linux")]
    sock.set_freebind_v4(hotspot)?;
    let ip = if hotspot { SOFTAP_IPV4 } else { Ipv4Addr::UNSPECIFIED };
    sock.bind(&SocketAddr::new(IpAddr::V4(ip), port).into())?;
    sock.listen(16)?;
    TcpListener::from_std(sock.into())
}

#[cfg(test)]
mod e2e_tests {
    use super::*;

    use bytes::{Bytes, BytesMut};
    use evui_carplay::airplay_info::EnhancedCarPlayDisplaySpec;
    use evui_carplay::bplist::{PlistValue, decode_bplist, encode_bplist};
    use evui_carplay::crypto::{
        AirPlayScreenDecryptor, EphemeralX25519, HapControlCipher, aes128_ctr_apply,
        chacha20_poly1305_open_64, chacha20_poly1305_seal_64, hkdf_sha512, pad384, sha1, sha512,
        srp_n_bytes, verify_ed25519,
    };
    use evui_carplay::mfi::{SoftwareP256Mfi, verify_mfi_identity};
    use evui_carplay::pairing::PairingStore;
    use evui_carplay::rtsp::{
        CarPlayRtspOptions, CarPlaySessionCommand, run_carplay_rtsp_session_with_options,
        try_parse_rtsp_request,
    };
    use evui_carplay::tlv8::{decode_tlv8, encode_tlv8};
    use evui_media_bus::{HeadunitViewportLayout, NormalizedTouch, TouchPhase};
    use num_bigint::BigUint;
    use p256::ecdsa::{Signature as P256Sig, SigningKey as P256Sk, signature::hazmat::PrehashVerifier};
    use p256::pkcs8::EncodePrivateKey;
    use sha2::{Digest, Sha256, Sha512};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpStream, UdpSocket};

    use crate::ipc::{IPC_HEADER_BYTES, IPC_MAGIC, IPC_MSG_VIDEO_CONFIG, IPC_MSG_VIDEO_FRAME};
    use crate::session::{SessionCommands, SessionSink};

    const AIRPLAY_VIDEO_HEADER_BYTES: usize = 128;

    fn parse_rtsp_reply_body(raw: &[u8]) -> Bytes {
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("RTSP header terminator");
        let head = std::str::from_utf8(&raw[..split]).unwrap();
        assert!(head.starts_with("RTSP/1.0 200 OK"), "unexpected RTSP status: {head}");
        Bytes::copy_from_slice(&raw[split + 4..])
    }

    fn synthetic_p256_cert(sk: &P256Sk) -> Vec<u8> {
        let vk_point = sk.verifying_key().to_encoded_point(false);
        let mut der = Vec::new();
        der.extend_from_slice(&[0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01]);
        der.extend_from_slice(&[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]);
        der.extend_from_slice(&[0x03, 0x42, 0x00]);
        der.extend_from_slice(vk_point.as_bytes());
        der
    }

    #[tokio::test]
    async fn wireless_carplay_rtsp_hap_video_and_layout_ipc_e2e_loopback() {
        let fanout = Arc::new(Fanout::default());
        let mut ipc_rx = fanout.subscribe();
        let router = Arc::new(Router::default());
        let sink = Arc::new(SessionSink {
            id: 1,
            router: router.clone(),
            fanout,
            events: mpsc::unbounded_channel().0,
            cabin_audio_live: Arc::new(AtomicBool::new(false)),
            showed_picture: AtomicBool::new(false),
            last_prompt_notify_ms: std::sync::atomic::AtomicU64::new(0),
            last_media_notify_ms: std::sync::atomic::AtomicU64::new(0),
        });

        let mfi_sk = P256Sk::from_bytes(&[0x44u8; 32].into()).unwrap();
        let mfi_pk8 = mfi_sk.to_pkcs8_der().unwrap();
        let mfi_cert = synthetic_p256_cert(&mfi_sk);
        let mfi = Arc::new(SoftwareP256Mfi::from_bytes(mfi_pk8.as_bytes(), &mfi_cert).unwrap());
        verify_mfi_identity(mfi.as_ref()).unwrap();

        let pairings = PairingStore::in_memory();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rtsp_addr = listener.local_addr().unwrap();
        let identity = AccessoryIdentity::generate("b7e6c5a0-2222-4000-8000-000000000001").unwrap();
        let acc_ltpk = identity.public_key_bytes();
        let acc_pk_hex = identity.public_key_hex();
        let acc_id = identity.accessory_id.clone();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        router.activate(1, SessionCommands::CarPlay(cmd_tx.clone()));

        let sink_srv = sink.clone();
        let pairings_srv = pairings.clone();
        let mfi_srv: Arc<dyn MfiAuthenticator> = mfi.clone();
        let srv_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut spec = EnhancedCarPlayDisplaySpec::default();
            spec.bt_mac = Some("AA:BB:CC:DD:EE:01".into());
            let opts = CarPlayRtspOptions {
                pairings: pairings_srv,
                mfi: Some(mfi_srv),
                port_range: None,
                require_paired_controller: true,
                telemetry: None,
                gps_mode: None,
            };
            run_carplay_rtsp_session_with_options(
                sock,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                identity,
                spec,
                opts,
                sink_srv,
                cmd_rx,
            )
            .await
            .unwrap();
        });

        let mut client = TcpStream::connect(rtsp_addr).await.unwrap();
        let mut buf = [0u8; 16384];

        // 0. OPTIONS
        client
            .write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 0\r\n\r\n")
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let opt_head = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(opt_head.starts_with("RTSP/1.0 200 OK"));
        assert!(opt_head.contains("Public:"));

        // 1. Plaintext GET /info -> verify real-iPhone Enhanced CarPlay bplist
        client
            .write_all(b"GET rtsp://127.0.0.1/info RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let info_plist = decode_bplist(&parse_rtsp_reply_body(&buf[..n])).unwrap();
        let PlistValue::Dict(info_entries) = info_plist else { panic!("expected /info dict"); };
        assert!(info_entries.iter().any(|(k, _)| k == "hevcInfo"));
        assert!(info_entries.iter().any(|(k, _)| k == "hidDevices"));
        assert!(info_entries.iter().any(|(k, _)| k == "modes"));
        assert!(info_entries.iter().any(|(k, v)| k == "pk" && *v == PlistValue::String(acc_pk_hex.clone())));
        assert!(info_entries.iter().any(|(k, v)| k == "pi" && *v == PlistValue::String(acc_id.clone())));
        assert!(info_entries.iter().any(|(k, _)| k == "bluetoothIDs"));
        assert!(!info_entries.iter().any(|(k, _)| k == "audioFormats"), "BluetoothSafe omits AirPlay audioFormats");

        // 2. POST /auth-setup -> verify MFi certificate + AES-128-CTR encrypted P-256 signature
        let auth_eph = EphemeralX25519::generate().unwrap();
        let mut auth_body = vec![0x01u8];
        auth_body.extend_from_slice(&auth_eph.public);
        let auth_req = format!(
            "POST /auth-setup RTSP/1.0\r\nCSeq: 2\r\nContent-Length: {}\r\n\r\n",
            auth_body.len()
        );
        client.write_all(auth_req.as_bytes()).await.unwrap();
        client.write_all(&auth_body).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let auth_reply = parse_rtsp_reply_body(&buf[..n]);
        let srv_auth_pub = &auth_reply[0..32];
        let cert_len = u32::from_be_bytes(auth_reply[32..36].try_into().unwrap()) as usize;
        assert_eq!(&auth_reply[36..36 + cert_len], mfi_cert.as_slice());
        let sig_len = u32::from_be_bytes(auth_reply[36 + cert_len..40 + cert_len].try_into().unwrap()) as usize;
        let mut enc_sig = auth_reply[40 + cert_len..40 + cert_len + sig_len].to_vec();
        let auth_shared = auth_eph.diffie_hellman(srv_auth_pub).unwrap();
        let mut km = b"AES-KEY".to_vec();
        km.extend_from_slice(&auth_shared);
        let aes_key: [u8; 16] = sha1(&km)[..16].try_into().unwrap();
        let mut im = b"AES-IV".to_vec();
        im.extend_from_slice(&auth_shared);
        let aes_iv: [u8; 16] = sha1(&im)[..16].try_into().unwrap();
        aes128_ctr_apply(&aes_key, &aes_iv, &mut enc_sig);
        let mut dig_in = Vec::with_capacity(64);
        dig_in.extend_from_slice(srv_auth_pub);
        dig_in.extend_from_slice(&auth_eph.public);
        let dig = Sha256::digest(&dig_in);
        let p256_sig = P256Sig::from_slice(&enc_sig).unwrap();
        mfi_sk.verifying_key().verify_prehash(&dig, &p256_sig).unwrap();

        // 3. POST /pair-setup (M1..M6 SRP-6a 3072-bit) -> persist controller LTPK in PairingStore
        let ctrl_lt = AccessoryIdentity::generate("iPhone-17-Pro-UUID").unwrap();
        let ps_m1 = encode_tlv8(&[(0x00, &[0]), (0x06, &[1])]);
        client
            .write_all(format!("POST /pair-setup RTSP/1.0\r\nCSeq: 3\r\nContent-Length: {}\r\n\r\n", ps_m1.len()).as_bytes())
            .await
            .unwrap();
        client.write_all(&ps_m1).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let ps_m2 = decode_tlv8(&parse_rtsp_reply_body(&buf[..n])).unwrap();
        let srp_salt = &ps_m2.iter().find(|(t, _)| *t == 0x02).unwrap().1;
        let srp_b_bytes = &ps_m2.iter().find(|(t, _)| *t == 0x03).unwrap().1;

        let sha512_parts = |parts: &[&[u8]]| -> [u8; 64] {
            let mut h = Sha512::new();
            for p in parts {
                h.update(p);
            }
            h.finalize().into()
        };
        let n_mod = BigUint::from_bytes_be(&srp_n_bytes());
        let g_val = BigUint::from(5u32);
        let k_val = BigUint::from_bytes_be(&sha512_parts(&[&srp_n_bytes(), &pad384(&g_val)]));
        let a_priv = BigUint::from_bytes_be(&[0x37u8; 32]);
        let a_pub = g_val.modpow(&a_priv, &n_mod);
        let a_bytes = pad384(&a_pub);
        let b_pub = BigUint::from_bytes_be(srp_b_bytes);
        let u_val = BigUint::from_bytes_be(&sha512_parts(&[&a_bytes, srp_b_bytes]));
        let inner_x = sha512(b"Pair-Setup:3939");
        let x_val = BigUint::from_bytes_be(&sha512_parts(&[srp_salt, &inner_x]));
        let gx = g_val.modpow(&x_val, &n_mod);
        let kgx = (&k_val * &gx) % &n_mod;
        let base = if b_pub >= kgx { (&b_pub - &kgx) % &n_mod } else { (&n_mod + &b_pub - &kgx) % &n_mod };
        let s_val = base.modpow(&(&a_priv + &u_val * &x_val), &n_mod);
        let srp_key = sha512(&s_val.to_bytes_be());
        let hn = Sha512::digest(srp_n_bytes());
        let hg = Sha512::digest([5u8]);
        let mut hng = [0u8; 64];
        for i in 0..64 { hng[i] = hn[i] ^ hg[i]; }
        let user_h = sha512(b"Pair-Setup");
        let m1_proof = sha512_parts(&[&hng, &user_h, srp_salt, &a_bytes, srp_b_bytes, &srp_key]);
        let ps_m3 = encode_tlv8(&[(0x06, &[3]), (0x03, &a_bytes), (0x04, &m1_proof)]);
        client
            .write_all(format!("POST /pair-setup RTSP/1.0\r\nCSeq: 4\r\nContent-Length: {}\r\n\r\n", ps_m3.len()).as_bytes())
            .await
            .unwrap();
        client.write_all(&ps_m3).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let ps_m4 = decode_tlv8(&parse_rtsp_reply_body(&buf[..n])).unwrap();
        assert_eq!(ps_m4.iter().find(|(t, _)| *t == 0x06).unwrap().1, vec![4]);

        let ps_enc_key = hkdf_sha512(&srp_key, b"Pair-Setup-Encrypt-Salt", b"Pair-Setup-Encrypt-Info");
        let ctrl_sign_key = hkdf_sha512(&srp_key, b"Pair-Setup-Controller-Sign-Salt", b"Pair-Setup-Controller-Sign-Info");
        let mut ctrl_info = Vec::new();
        ctrl_info.extend_from_slice(&ctrl_sign_key);
        ctrl_info.extend_from_slice(ctrl_lt.accessory_id.as_bytes());
        ctrl_info.extend_from_slice(&ctrl_lt.public_key_bytes());
        let m5_sub = encode_tlv8(&[
            (0x01, ctrl_lt.accessory_id.as_bytes()),
            (0x03, &ctrl_lt.public_key_bytes()),
            (0x0A, &ctrl_lt.sign(&ctrl_info)),
        ]);
        let ps_m5 = encode_tlv8(&[
            (0x06, &[5]),
            (0x05, &chacha20_poly1305_seal_64(&ps_enc_key, b"PS-Msg05", &[], &m5_sub)),
        ]);
        client
            .write_all(format!("POST /pair-setup RTSP/1.0\r\nCSeq: 5\r\nContent-Length: {}\r\n\r\n", ps_m5.len()).as_bytes())
            .await
            .unwrap();
        client.write_all(&ps_m5).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let ps_m6 = decode_tlv8(&parse_rtsp_reply_body(&buf[..n])).unwrap();
        assert_eq!(ps_m6.iter().find(|(t, _)| *t == 0x06).unwrap().1, vec![6]);
        assert_eq!(pairings.lookup(&ctrl_lt.accessory_id), Some(ctrl_lt.public_key_bytes()));

        // 4. HAP /pair-verify M1..M4 -> verified against PairingStore, upgrades to HapControlCipher
        let ctrl_eph = EphemeralX25519::generate().unwrap();
        let m1 = encode_tlv8(&[(0x06, &[1]), (0x03, &ctrl_eph.public)]);
        client
            .write_all(format!("POST /pair-verify RTSP/1.0\r\nCSeq: 6\r\nContent-Length: {}\r\n\r\n", m1.len()).as_bytes())
            .await
            .unwrap();
        client.write_all(&m1).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let m2_items = decode_tlv8(&parse_rtsp_reply_body(&buf[..n])).unwrap();
        let srv_eph_pub = &m2_items.iter().find(|(t, _)| *t == 0x03).unwrap().1;
        let m2_enc = &m2_items.iter().find(|(t, _)| *t == 0x05).unwrap().1;

        let shared_secret = ctrl_eph.diffie_hellman(srv_eph_pub).unwrap();
        let pv_key = hkdf_sha512(&shared_secret, b"Pair-Verify-Encrypt-Salt", b"Pair-Verify-Encrypt-Info");
        let m2_sub = decode_tlv8(&chacha20_poly1305_open_64(&pv_key, b"PV-Msg02", &[], m2_enc).unwrap()).unwrap();
        let acc_sig = &m2_sub.iter().find(|(t, _)| *t == 0x0A).unwrap().1;
        let mut acc_signed = Vec::new();
        acc_signed.extend_from_slice(srv_eph_pub);
        acc_signed.extend_from_slice(acc_id.as_bytes());
        acc_signed.extend_from_slice(&ctrl_eph.public);
        verify_ed25519(&acc_ltpk, &acc_signed, acc_sig).unwrap();

        let mut ios_signed = Vec::new();
        ios_signed.extend_from_slice(&ctrl_eph.public);
        ios_signed.extend_from_slice(ctrl_lt.accessory_id.as_bytes());
        ios_signed.extend_from_slice(srv_eph_pub);
        let m3_sub = encode_tlv8(&[
            (0x01, ctrl_lt.accessory_id.as_bytes()),
            (0x0A, &ctrl_lt.sign(&ios_signed)),
        ]);
        let m3 = encode_tlv8(&[
            (0x06, &[3]),
            (0x05, &chacha20_poly1305_seal_64(&pv_key, b"PV-Msg03", &[], &m3_sub)),
        ]);
        client
            .write_all(format!("POST /pair-verify RTSP/1.0\r\nCSeq: 7\r\nContent-Length: {}\r\n\r\n", m3.len()).as_bytes())
            .await
            .unwrap();
        client.write_all(&m3).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let m4_items = decode_tlv8(&parse_rtsp_reply_body(&buf[..n])).unwrap();
        assert_eq!(m4_items.iter().find(|(t, _)| *t == 0x06).unwrap().1, vec![4]);

        let mut ctrl_cipher = HapControlCipher::from_shared_secret_as_controller(&shared_secret);

        // 5. Encrypted Phase 1 SETUP -> test UDP NTP `timingPort` + encrypted reverse `eventPort`
        let setup1_bplist = encode_bplist(&PlistValue::Dict(vec![
            ("deviceID".into(), PlistValue::String("AA:BB:CC:DD:EE:FF".into())),
        ]));
        let mut setup1_raw = BytesMut::from(
            format!(
                "SETUP rtsp://127.0.0.1/999 RTSP/1.0\r\nCSeq: 8\r\nContent-Length: {}\r\n\r\n",
                setup1_bplist.len()
            )
            .as_bytes(),
        );
        setup1_raw.extend_from_slice(&setup1_bplist);
        client.write_all(&ctrl_cipher.encrypt_bytes(&setup1_raw)).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let setup1_reply = ctrl_cipher.feed_ciphertext(&buf[..n]).unwrap();
        let PlistValue::Dict(s1_dict) = decode_bplist(&parse_rtsp_reply_body(&setup1_reply)).unwrap() else {
            panic!("expected Phase 1 SETUP dict");
        };
        let Some((_, PlistValue::Uint(event_port))) = s1_dict.iter().find(|(k, _)| k == "eventPort") else {
            panic!("missing eventPort");
        };
        let Some((_, PlistValue::Uint(timing_port))) = s1_dict.iter().find(|(k, _)| k == "timingPort") else {
            panic!("missing timingPort");
        };
        let mut event_sock = TcpStream::connect(("127.0.0.1", *event_port as u16)).await.unwrap();
        let mut event_cipher = HapControlCipher::for_event_channel_as_controller(&shared_secret);

        // Verify UDP timing responder (both 48-byte RFC 5905 NTP and 32-byte RTCP timing)
        let ntp_client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut ntp48 = [0u8; 48];
        ntp48[0] = 0x1B;
        ntp48[40..48].copy_from_slice(&0x1122_3344_5566_7788u64.to_be_bytes());
        ntp_client.send_to(&ntp48, ("127.0.0.1", *timing_port as u16)).await.unwrap();
        let mut ntp_resp = [0u8; 64];
        let ntp_n = tokio::time::timeout(Duration::from_secs(2), ntp_client.recv(&mut ntp_resp))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ntp_n, 48);
        assert_eq!(ntp_resp[0], 0x1C);
        assert_eq!(&ntp_resp[24..32], &ntp48[40..48]);

        let mut ntp32 = [0u8; 32];
        ntp32[0] = 0x80;
        ntp32[1] = 0xD2;
        ntp32[24..32].copy_from_slice(&0xAABB_CCDD_EEFF_0011u64.to_be_bytes());
        ntp_client.send_to(&ntp32, ("127.0.0.1", *timing_port as u16)).await.unwrap();
        let ntp_n2 = tokio::time::timeout(Duration::from_secs(2), ntp_client.recv(&mut ntp_resp))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ntp_n2, 32);
        assert_eq!(ntp_resp[1], 0xD3);
        assert_eq!(&ntp_resp[8..16], &ntp32[24..32]);

        // 6. Encrypted Phase 2 SETUP (`type=110`) -> ChaCha20-Poly1305 H.264 & HEVC video -> IPC
        let stream_conn_id = 0xCAFE_1234u64;
        let setup2_bplist = encode_bplist(&PlistValue::Dict(vec![(
            "streams".into(),
            PlistValue::Array(vec![PlistValue::Dict(vec![
                ("type".into(), PlistValue::Uint(110)),
                ("streamConnectionID".into(), PlistValue::Uint(stream_conn_id)),
            ])]),
        )]));
        let mut setup2_raw = BytesMut::from(
            format!(
                "SETUP rtsp://127.0.0.1/999 RTSP/1.0\r\nCSeq: 9\r\nContent-Length: {}\r\n\r\n",
                setup2_bplist.len()
            )
            .as_bytes(),
        );
        setup2_raw.extend_from_slice(&setup2_bplist);
        client.write_all(&ctrl_cipher.encrypt_bytes(&setup2_raw)).await.unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let setup2_reply = ctrl_cipher.feed_ciphertext(&buf[..n]).unwrap();
        let PlistValue::Dict(s2_dict) = decode_bplist(&parse_rtsp_reply_body(&setup2_reply)).unwrap() else {
            panic!("expected Phase 2 SETUP dict");
        };
        let Some((_, PlistValue::Array(streams_arr))) = s2_dict.iter().find(|(k, _)| k == "streams") else {
            panic!("missing streams array");
        };
        let PlistValue::Dict(st0) = &streams_arr[0] else { panic!("expected stream dict"); };
        let Some((_, PlistValue::Uint(data_port))) = st0.iter().find(|(k, _)| k == "dataPort") else {
            panic!("missing dataPort");
        };

        let mut video_sock = TcpStream::connect(("127.0.0.1", *data_port as u16)).await.unwrap();
        let avcc = [
            0x01u8, 0x64, 0x00, 0x2A, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x2A, 0x01, 0x00,
            0x02, 0x68, 0xEB,
        ];
        let mut hdr1 = [0u8; AIRPLAY_VIDEO_HEADER_BYTES];
        hdr1[0..4].copy_from_slice(&(avcc.len() as u32).to_le_bytes());
        hdr1[4..6].copy_from_slice(&1u16.to_le_bytes());
        hdr1[16..20].copy_from_slice(&1920.0f32.to_le_bytes());
        hdr1[20..24].copy_from_slice(&1040.0f32.to_le_bytes());
        video_sock.write_all(&hdr1).await.unwrap();
        video_sock.write_all(&avcc).await.unwrap();

        let mut video_enc = AirPlayScreenDecryptor::new(&shared_secret, stream_conn_id);
        let avcc_idr = vec![0x00, 0x00, 0x00, 0x03, 0x65, 0x88, 0x84];
        let mut hdr0 = [0u8; AIRPLAY_VIDEO_HEADER_BYTES];
        hdr0[0..4].copy_from_slice(&((avcc_idr.len() + 16) as u32).to_le_bytes());
        hdr0[4..6].copy_from_slice(&0u16.to_le_bytes());
        hdr0[8..16].copy_from_slice(&33_333u64.to_le_bytes());
        let sealed_idr = video_enc.encrypt_frame(&hdr0, &avcc_idr);
        video_sock.write_all(&hdr0).await.unwrap();
        video_sock.write_all(&sealed_idr).await.unwrap();

        let ipc_cfg = ipc_rx.recv().await.unwrap().bytes;
        assert_eq!(u32::from_be_bytes([ipc_cfg[0], ipc_cfg[1], ipc_cfg[2], ipc_cfg[3]]), IPC_MAGIC);
        assert_eq!(ipc_cfg[4], IPC_MSG_VIDEO_CONFIG);
        assert_eq!(u16::from_be_bytes([ipc_cfg[12], ipc_cfg[13]]), 1920);
        assert_eq!(u16::from_be_bytes([ipc_cfg[14], ipc_cfg[15]]), 1040);

        let ipc_frame = ipc_rx.recv().await.unwrap().bytes;
        assert_eq!(ipc_frame[4], IPC_MSG_VIDEO_FRAME);
        assert_eq!(ipc_frame[5] & 0x01, 0x01);
        assert_eq!(
            &ipc_frame[IPC_HEADER_BYTES + 12..],
            &[
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A,
                0, 0, 0, 1, 0x68, 0xEB,
                0, 0, 0, 1, 0x65, 0x88, 0x84
            ]
        );

        // 7. Mid-stream HEVC (hvcC + ChaCha20-Poly1305 IRAP) -> verify IPC HEVC config & VPS+SPS+PPS+IRAP
        let mut hvcc_box = b"hvcC".to_vec();
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[1] = 1;
        hvcc[12] = 123;
        hvcc[21] = 0xFF;
        hvcc[22] = 3;
        hvcc.extend_from_slice(&[32, 0, 1, 0, 4, 0x40, 0x01, 0x0C, 0x01]);
        hvcc.extend_from_slice(&[33, 0, 1, 0, 4, 0x42, 0x01, 0x01, 0x01]);
        hvcc.extend_from_slice(&[34, 0, 1, 0, 3, 0x44, 0x01, 0xC1]);
        hvcc_box.extend_from_slice(&hvcc);
        let mut hdr_hevc_cfg = [0u8; AIRPLAY_VIDEO_HEADER_BYTES];
        hdr_hevc_cfg[0..4].copy_from_slice(&(hvcc_box.len() as u32).to_le_bytes());
        hdr_hevc_cfg[4..6].copy_from_slice(&1u16.to_le_bytes());
        hdr_hevc_cfg[16..20].copy_from_slice(&1180.0f32.to_le_bytes());
        hdr_hevc_cfg[20..24].copy_from_slice(&1040.0f32.to_le_bytes());
        video_sock.write_all(&hdr_hevc_cfg).await.unwrap();
        video_sock.write_all(&hvcc_box).await.unwrap();

        let hevc_irap = vec![0x00, 0x00, 0x00, 0x04, 0x26, 0x01, 0xBB, 0xCC];
        let mut hdr_hevc = [0u8; AIRPLAY_VIDEO_HEADER_BYTES];
        hdr_hevc[0..4].copy_from_slice(&((hevc_irap.len() + 16) as u32).to_le_bytes());
        hdr_hevc[4..6].copy_from_slice(&0u16.to_le_bytes());
        let sealed_hevc = video_enc.encrypt_frame(&hdr_hevc, &hevc_irap);
        video_sock.write_all(&hdr_hevc).await.unwrap();
        video_sock.write_all(&sealed_hevc).await.unwrap();

        let ipc_hcfg = ipc_rx.recv().await.unwrap().bytes;
        assert_eq!(ipc_hcfg[4], IPC_MSG_VIDEO_CONFIG);
        assert_eq!(u16::from_be_bytes([ipc_hcfg[12], ipc_hcfg[13]]), 1180);
        let ipc_hframe = ipc_rx.recv().await.unwrap().bytes;
        assert_eq!(ipc_hframe[4], IPC_MSG_VIDEO_FRAME);
        assert_eq!(ipc_hframe[5] & 0x01, 0x01);
        assert!(ipc_hframe[IPC_HEADER_BYTES + 12..].starts_with(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]));

        // 8. Verify encrypted reverse `eventPort` (`Events-Salt`): viewArea + 12-byte HID touch + nightMode + forceKeyFrame
        cmd_tx.send(CarPlaySessionCommand::SetLayout(HeadunitViewportLayout::RightSplit)).await.unwrap();
        cmd_tx
            .send(CarPlaySessionCommand::Touch(NormalizedTouch {
                phase: TouchPhase::Down,
                pointer_id: 0,
                x: 0.5,
                y: 0.5,
                timestamp_ms: 1000,
            }))
            .await
            .unwrap();
        cmd_tx.send(CarPlaySessionCommand::SetDarkMode(true)).await.unwrap();
        cmd_tx.send(CarPlaySessionCommand::RequestKeyFrame).await.unwrap();

        let mut ev_buf = BytesMut::new();
        let mut parsed_types = Vec::new();
        while parsed_types.len() < 4 {
            let n = tokio::time::timeout(Duration::from_secs(2), event_sock.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let plain = event_cipher.feed_ciphertext(&buf[..n]).unwrap();
            ev_buf.extend_from_slice(&plain);
            while let Some(req) = try_parse_rtsp_request(&mut ev_buf).unwrap() {
                let PlistValue::Dict(d) = decode_bplist(&req.body).unwrap() else {
                    panic!("expected event dict");
                };
                if let Some((_, PlistValue::String(t))) = d.iter().find(|(k, _)| k == "type") {
                    parsed_types.push(t.clone());
                }
            }
        }
        assert_eq!(
            parsed_types,
            vec!["updateViewArea", "hidSendReport", "setNightMode", "forceKeyFrame"]
        );

        // 9. Encrypted TEARDOWN cleanly terminates session
        let teardown = b"TEARDOWN rtsp://127.0.0.1/999 RTSP/1.0\r\nCSeq: 10\r\nContent-Length: 0\r\n\r\n";
        client.write_all(&ctrl_cipher.encrypt_bytes(teardown)).await.unwrap();
        srv_task.await.unwrap();
    }
}
