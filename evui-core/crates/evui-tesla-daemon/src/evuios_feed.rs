//! Authoritative client for `EvuiOS`'s root-only vehicle feed & OS control socket (`/run/evuios/vehicle-feed.sock`).
//!
//! Receives:
//! - Full cabin safety, digital-cluster, Bluetooth A2DP, and native-media telemetry (`telemetry` + `cabin`)
//! - Unredacted WGS-84 external-antenna GNSS fixes (`gps`)
//! - `EvuiOS` overlay stacking flag (`os_overlay`: quick-control panel or web app window open)
//! - `EvuiOS` Bluetooth stack state (`bt_type`, `can_switch_bluez`, `bt_overridden`) and `bt_stack_result`
//! - Real-time steering-wheel keys (`next`, `prev`, `play_pause`, `voice_long`, `call_accept`, `call_reject`)
//!
//! Sends:
//! - `{"cmd":"wheel_state","voice_capture":bool,"phone_state":"none"|"ringing"|"active","prompt_playing":bool}`
//! - `{"cmd":"projection_active","active":bool}` (switches `EvuiOS` companion sampling between 250ms active & 2s idle)
//! - `{"cmd":"switch_bluetooth_audio"}`
//! - `{"cmd":"pause_native_media"}`
//! - `{"cmd":"set_bluez_stack","enable":bool}`

use std::path::PathBuf;
use std::time::Duration;

use evui_media_bus::{GpsFix, PhoneCallState, SemanticKey, VehicleGear, VehicleTelemetry};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::fanout::ClientEvent;
use crate::ipc::PresenterInboundEvent;
use crate::vehicle::{
    CarReading, SPEED_STALE_AFTER, Sound, gear_for_cabin, parse_bluetooth, parse_source,
};

pub const DEFAULT_EVUIOS_VEHICLE_FEED: &str = "/run/evuios/vehicle-feed.sock";
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WheelControlState {
    pub voice_capture: bool,
    pub phone_state: PhoneCallState,
    pub prompt_playing: bool,
}

impl WheelControlState {
    fn to_cmd_line(self) -> String {
        let phone = match self.phone_state {
            PhoneCallState::None => "none",
            PhoneCallState::Ringing => "ringing",
            PhoneCallState::Active => "active",
        };
        format!(
            "{}\n",
            json!({
                "cmd": "wheel_state",
                "voice_capture": self.voice_capture,
                "phone_state": phone,
                "prompt_playing": self.prompt_playing,
            })
        )
    }
}

fn projection_active_cmd_line(active: bool) -> String {
    format!("{}\n", json!({ "cmd": "projection_active", "active": active }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvuiOsCommand {
    SwitchBluetoothAudio,
    PauseNativeMedia,
    SetBluezStack(bool),
}

impl EvuiOsCommand {
    fn to_cmd_line(self) -> String {
        let body = match self {
            Self::SwitchBluetoothAudio => json!({ "cmd": "switch_bluetooth_audio" }),
            Self::PauseNativeMedia => json!({ "cmd": "pause_native_media" }),
            Self::SetBluezStack(enable) => json!({ "cmd": "set_bluez_stack", "enable": enable }),
        };
        format!("{body}\n")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvuiOsBtStackState {
    pub connected: bool,
    pub bt_type: String,
    pub can_switch_bluez: bool,
    pub bt_overridden: bool,
    pub switching: Option<bool>,
    pub last_error: Option<String>,
}

#[derive(Deserialize)]
struct WireGps {
    utc_ms: u64,
    lat: f64,
    lon: f64,
    #[serde(default)]
    alt_m: Option<f64>,
    #[serde(default)]
    hdop: Option<f64>,
    #[serde(default)]
    sats: Option<u8>,
    #[serde(default)]
    speed_mps: Option<f64>,
    #[serde(default)]
    course_deg: Option<f64>,
}

impl From<WireGps> for GpsFix {
    fn from(w: WireGps) -> Self {
        Self {
            utc_ms: w.utc_ms,
            lat_deg: w.lat,
            lon_deg: w.lon,
            altitude_m: w.alt_m.map(|v| v as f32),
            hdop: w.hdop.map(|v| v as f32),
            satellites: w.sats,
            speed_mps: w.speed_mps.map(|v| v as f32),
            course_deg: w.course_deg.map(|v| v as f32),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
struct WireCabin {
    #[serde(default)]
    drive_rail_on: Option<bool>,
    #[serde(default)]
    camera_showing: bool,
    #[serde(default)]
    camera_on_the_left: bool,
    #[serde(default)]
    gear_strip: bool,
    #[serde(default)]
    left_turn_signal: bool,
    #[serde(default)]
    right_turn_signal: bool,
    #[serde(default)]
    right_hand_drive: bool,
    #[serde(default)]
    speed_unit_mph: bool,
    #[serde(default)]
    autopilot_active: bool,
    #[serde(default)]
    autopilot_mode: Option<String>,
    #[serde(default)]
    cruise_set_kph: Option<u16>,
    #[serde(default)]
    speed_limit_kph: Option<u16>,
    #[serde(default)]
    rated_range_km: Option<f32>,
    #[serde(default)]
    energy_wh: Option<f32>,
    #[serde(default)]
    capacity_wh: Option<f32>,
    #[serde(default)]
    charging: Option<bool>,
    #[serde(default)]
    outside_c: Option<f32>,
    #[serde(default)]
    inside_c: Option<f32>,
    #[serde(default)]
    power_kw: Option<f32>,
    #[serde(default)]
    bt_a2dp_state: Option<String>,
    #[serde(default)]
    bt_a2dp_name: Option<String>,
    #[serde(default)]
    media_source: Option<String>,
    #[serde(default)]
    phone_plays: bool,
    #[serde(default)]
    native_media_playing: bool,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FeedEvent {
    Telemetry {
        #[serde(default)]
        connected: bool,
        #[serde(default)]
        gear: Option<String>,
        #[serde(default)]
        speed_kph: Option<u16>,
        #[serde(default)]
        soc_percent: Option<f32>,
        #[serde(default)]
        day_mode: Option<bool>,
        #[serde(default)]
        ui_popup: Option<bool>,
        #[serde(default)]
        driver_alert: Option<bool>,
        #[serde(default)]
        driver_alert_mask: Option<u32>,
        #[serde(default)]
        gps: Option<WireGps>,
        #[serde(default)]
        cabin: Option<WireCabin>,
        #[serde(default)]
        os_overlay: bool,
        #[serde(default)]
        bt_type: Option<String>,
        #[serde(default)]
        can_switch_bluez: Option<bool>,
        #[serde(default)]
        bt_overridden: Option<bool>,
    },
    SteeringKey {
        key: String,
    },
    BtStackResult {
        ok: bool,
        #[serde(default)]
        enable: bool,
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        bt_type: Option<String>,
        #[serde(default)]
        can_switch_bluez: Option<bool>,
        #[serde(default)]
        bt_overridden: Option<bool>,
    },
    MinimizeProjection,
    RestoreProjection,
}

fn map_steering_key(key: &str) -> Option<SemanticKey> {
    match key {
        "next" => Some(SemanticKey::MediaNext),
        "prev" => Some(SemanticKey::MediaPrevious),
        "play_pause" => Some(SemanticKey::MediaPlayPause),
        "voice_long" => Some(SemanticKey::VoiceLongAssistant),
        "call_accept" => Some(SemanticKey::CallAccept),
        "call_reject" => Some(SemanticKey::CallReject),
        _ => None,
    }
}

/// Runs for the life of the daemon, keeping `CarReading`, `EvuiOsBtStackState`, steering-wheel keys,
/// and outbound OS commands synchronized with `EvuiOS` (`/run/evuios/vehicle-feed.sock`).
#[allow(clippy::too_many_arguments)]
pub async fn run(
    socket_path: PathBuf,
    car_tx: watch::Sender<Option<CarReading>>,
    bt_stack_tx: watch::Sender<EvuiOsBtStackState>,
    clients_tx: mpsc::UnboundedSender<ClientEvent>,
    mut wheel_rx: watch::Receiver<WheelControlState>,
    mut projection_active_rx: watch::Receiver<bool>,
    mut cmd_rx: mpsc::UnboundedReceiver<EvuiOsCommand>,
) {
    let mut logged_missing = false;
    loop {
        match UnixStream::connect(&socket_path).await {
            Ok(stream) => {
                if std::mem::take(&mut logged_missing) {
                    tracing::info!(path = %socket_path.display(), "reconnected to EvuiOS vehicle feed");
                } else {
                    tracing::info!(path = %socket_path.display(), "EvuiOS vehicle feed ready");
                }
                serve_connection(
                    stream,
                    &car_tx,
                    &bt_stack_tx,
                    &clients_tx,
                    &mut wheel_rx,
                    &mut projection_active_rx,
                    &mut cmd_rx,
                )
                .await;
                car_tx.send_if_modified(|cur| cur.take().is_some());
                bt_stack_tx.send_if_modified(|s| {
                    let changed = *s != EvuiOsBtStackState::default();
                    *s = EvuiOsBtStackState::default();
                    changed
                });
            }
            Err(_) => {
                if !std::mem::replace(&mut logged_missing, true) {
                    tracing::warn!(
                        path = %socket_path.display(),
                        "EvuiOS vehicle feed unavailable; projection window safely hidden until EvuiOS answers"
                    );
                }
                // Drain any one-shot commands issued while disconnected and report stack-switch failure promptly.
                while let Ok(cmd) = cmd_rx.try_recv() {
                    if let EvuiOsCommand::SetBluezStack(_) = cmd {
                        bt_stack_tx.send_modify(|st| {
                            st.switching = None;
                            st.last_error = Some("未连接 EvuiOS 车辆服务通道（vehicle-feed.sock）".into());
                        });
                    }
                }
            }
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_connection(
    stream: UnixStream,
    car_tx: &watch::Sender<Option<CarReading>>,
    bt_stack_tx: &watch::Sender<EvuiOsBtStackState>,
    clients_tx: &mpsc::UnboundedSender<ClientEvent>,
    wheel_rx: &mut watch::Receiver<WheelControlState>,
    projection_active_rx: &mut watch::Receiver<bool>,
    cmd_rx: &mut mpsc::UnboundedReceiver<EvuiOsCommand>,
) {
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();

    let mut active_wheel = *wheel_rx.borrow_and_update();
    if active_wheel != WheelControlState::default()
        && wr.write_all(active_wheel.to_cmd_line().as_bytes()).await.is_err()
    {
        return;
    }
    let mut active_proj = *projection_active_rx.borrow_and_update();
    if active_proj
        && wr
            .write_all(projection_active_cmd_line(true).as_bytes())
            .await
            .is_err()
    {
        return;
    }

    let mut last_speed_at: Option<Instant> = None;

    loop {
        let check_stale_driving = car_tx.borrow().as_ref().is_some_and(|r| {
            r.speed_fresh && matches!(r.gear, VehicleGear::Drive | VehicleGear::Neutral)
        });
        let stale_deadline = last_speed_at.map(|t| t + SPEED_STALE_AFTER);

        tokio::select! {
            () = async {
                match stale_deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            }, if check_stale_driving => {
                if last_speed_at.is_none_or(|t| t.elapsed() >= SPEED_STALE_AFTER) {
                    car_tx.send_if_modified(|cur| {
                        if let Some(r) = cur.as_mut() && r.speed_fresh {
                            r.speed_fresh = false;
                            return true;
                        }
                        false
                    });
                }
            }
            changed = wheel_rx.changed() => {
                if changed.is_err() {
                    return;
                }
                let next = *wheel_rx.borrow_and_update();
                if next != active_wheel {
                    active_wheel = next;
                    if wr.write_all(active_wheel.to_cmd_line().as_bytes()).await.is_err() {
                        return;
                    }
                }
            }
            changed = projection_active_rx.changed() => {
                if changed.is_err() {
                    return;
                }
                let next = *projection_active_rx.borrow_and_update();
                if next != active_proj {
                    active_proj = next;
                    if wr.write_all(projection_active_cmd_line(next).as_bytes()).await.is_err() {
                        return;
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                if let EvuiOsCommand::SetBluezStack(enabling) = cmd {
                    bt_stack_tx.send_modify(|st| {
                        st.switching = Some(enabling);
                        st.last_error = None;
                    });
                }
                if wr.write_all(cmd.to_cmd_line().as_bytes()).await.is_err() {
                    return;
                }
            }
            line = lines.next_line() => match line {
                Ok(Some(raw)) => {
                    let Ok(ev) = serde_json::from_str::<FeedEvent>(raw.trim()) else {
                        continue;
                    };
                    match ev {
                        FeedEvent::Telemetry {
                            connected,
                            gear,
                            speed_kph,
                            soc_percent,
                            day_mode,
                            ui_popup,
                            driver_alert,
                            driver_alert_mask,
                            gps,
                            cabin,
                            os_overlay,
                            bt_type,
                            can_switch_bluez,
                            bt_overridden,
                        } => {
                            bt_stack_tx.send_if_modified(|st| {
                                let mut next = st.clone();
                                next.connected = true;
                                if let Some(bt) = bt_type.filter(|s| !s.is_empty()) {
                                    next.bt_type = bt;
                                }
                                if let Some(can) = can_switch_bluez {
                                    next.can_switch_bluez = can;
                                }
                                if let Some(ov) = bt_overridden {
                                    next.bt_overridden = ov;
                                }
                                let diff = *st != next;
                                *st = next;
                                diff
                            });

                            if !connected {
                                last_speed_at = None;
                                car_tx.send_if_modified(|cur| cur.take().is_some());
                                continue;
                            }

                            if speed_kph.is_some() {
                                last_speed_at = Some(Instant::now());
                            } else {
                                last_speed_at = None;
                            }
                            let speed_fresh = last_speed_at.is_some_and(|t| t.elapsed() < SPEED_STALE_AFTER);

                            let c = cabin.unwrap_or_default();
                            let parsed_gear = gear_for_cabin(gear.as_deref(), c.drive_rail_on);
                            let gps_fix: Option<GpsFix> = gps.map(Into::into);
                            let telemetry = VehicleTelemetry {
                                gear: parsed_gear,
                                speed_mps: speed_kph
                                    .map(|k| f32::from(k) / 3.6)
                                    .or_else(|| gps_fix.and_then(|g| g.speed_mps)),
                                soc_percent,
                                rated_range_km: c.rated_range_km,
                                energy_wh: c.energy_wh,
                                capacity_wh: c.capacity_wh,
                                charging: c.charging,
                                outside_c: c.outside_c,
                                inside_c: c.inside_c,
                                gps: gps_fix,
                                left_turn_signal: c.left_turn_signal,
                                right_turn_signal: c.right_turn_signal,
                                autopilot_active: c.autopilot_active
                                    || c.autopilot_mode
                                        .as_deref()
                                        .map(evui_media_bus::AutopilotMode::parse)
                                        .is_some_and(evui_media_bus::AutopilotMode::is_engaged),
                                autopilot_mode: {
                                    let parsed = c
                                        .autopilot_mode
                                        .as_deref()
                                        .map(evui_media_bus::AutopilotMode::parse)
                                        .unwrap_or(evui_media_bus::AutopilotMode::Off);
                                    if parsed.is_engaged() {
                                        parsed
                                    } else if c.autopilot_active {
                                        evui_media_bus::AutopilotMode::Autosteer
                                    } else {
                                        evui_media_bus::AutopilotMode::Off
                                    }
                                },
                                cruise_set_kph: c.cruise_set_kph,
                                speed_limit_kph: c.speed_limit_kph,
                                power_kw: c
                                    .power_kw
                                    .filter(|v| v.is_finite())
                                    .map(|v| v.round().clamp(-999.0, 999.0) as i16),
                                speed_unit_mph: c.speed_unit_mph,
                            };
                            let warning_mask = driver_alert_mask
                                .unwrap_or_else(|| if driver_alert.unwrap_or(false) { 1 } else { 0 });
                            let reading = CarReading {
                                gear: parsed_gear,
                                camera_showing: c.camera_showing,
                                camera_on_the_left: c.camera_on_the_left,
                                gear_strip: c.gear_strip,
                                warning: warning_mask != 0 || driver_alert.unwrap_or(false),
                                warning_mask,
                                ui_popup: ui_popup.unwrap_or(false),
                                os_overlay,
                                dark_mode: !day_mode.unwrap_or(false),
                                right_hand_drive: c.right_hand_drive,
                                bluetooth: parse_bluetooth(
                                    c.bt_a2dp_state.as_deref(),
                                    c.bt_a2dp_name.as_deref(),
                                ),
                                sound: Sound {
                                    source: parse_source(c.media_source.as_deref()),
                                    phone_plays: c.phone_plays,
                                    native_playing: c.native_media_playing,
                                },
                                telemetry,
                                speed_fresh,
                            };
                            car_tx.send_if_modified(|cur| {
                                let diff = cur.as_ref() != Some(&reading);
                                *cur = Some(reading);
                                diff
                            });
                        }
                        FeedEvent::SteeringKey { key } => {
                            if let Some(sem) = map_steering_key(&key) {
                                let _ = clients_tx.send(ClientEvent::Input(
                                    PresenterInboundEvent::Key(sem),
                                ));
                            }
                        }
                        FeedEvent::BtStackResult {
                            ok,
                            enable: _enable,
                            message,
                            error,
                            bt_type,
                            can_switch_bluez,
                            bt_overridden,
                        } => {
                            bt_stack_tx.send_modify(|st| {
                                st.connected = true;
                                st.switching = None;
                                if let Some(bt) = bt_type.filter(|s| !s.is_empty()) {
                                    st.bt_type = bt;
                                }
                                if let Some(can) = can_switch_bluez {
                                    st.can_switch_bluez = can;
                                }
                                if let Some(ov) = bt_overridden {
                                    st.bt_overridden = ov;
                                }
                                st.last_error = if ok {
                                    None
                                } else {
                                    Some(
                                        error
                                            .or(message)
                                            .unwrap_or_else(|| "切换蓝牙栈失败".into()),
                                    )
                                };
                            });
                        }
                        FeedEvent::MinimizeProjection => {
                            let _ = clients_tx.send(ClientEvent::OsMinimize);
                        }
                        FeedEvent::RestoreProjection => {
                            let _ = clients_tx.send(ClientEvent::OsRestore);
                        }
                    }
                }
                _ => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vehicle::{Bluetooth, Source};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn streams_cabin_telemetry_driving_heartbeat_timeout_and_os_commands() {
        let dir = crate::store::scratch_dir("evuios-feed");
        let sock = dir.join("vehicle-feed.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let (car_tx, mut car_rx) = watch::channel(None);
        let (bt_tx, mut bt_rx) = watch::channel(EvuiOsBtStackState::default());
        let (clients_tx, mut clients_rx) = mpsc::unbounded_channel();
        let (wheel_tx, wheel_rx) = watch::channel(WheelControlState::default());
        let (proj_tx, proj_rx) = watch::channel(false);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

        let task = tokio::spawn(run(
            sock.clone(),
            car_tx,
            bt_tx,
            clients_tx,
            wheel_rx,
            proj_rx,
            cmd_rx,
        ));
        let (server, _) = listener.accept().await.unwrap();
        let (s_rd, mut s_wr) = server.into_split();
        let mut s_lines = BufReader::new(s_rd).lines();

        s_wr.write_all(
            br#"{"type":"telemetry","connected":true,"gear":"drive","speed_kph":88,"soc_percent":76.5,"day_mode":false,"ui_popup":false,"driver_alert":false,"os_overlay":true,"bt_type":"qca","can_switch_bluez":true,"bt_overridden":false,"gps":{"utc_ms":1700000000123,"lat":31.2304,"lon":121.4737,"speed_mps":24.4},"cabin":{"drive_rail_on":true,"camera_showing":false,"camera_on_the_left":false,"gear_strip":false,"left_turn_signal":true,"autopilot_active":true,"cruise_set_kph":90,"speed_limit_kph":100,"bt_a2dp_state":"on","bt_a2dp_name":"iPhone 16","media_source":"phone","phone_plays":true,"native_media_playing":false}}
"#,
        )
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), car_rx.changed())
            .await
            .unwrap()
            .unwrap();
        {
            let r = car_rx.borrow().clone().expect("connected reading");
            assert_eq!(r.gear, VehicleGear::Drive);
            assert!(r.speed_fresh);
            assert!(r.os_overlay);
            assert!(r.dark_mode);
            assert_eq!(r.bluetooth, Bluetooth::On("iPhone 16".into()));
            assert_eq!(r.sound.source, Source::Phone);
            assert!(r.sound.phone_plays);
            assert!(r.telemetry.left_turn_signal);
            assert!(r.telemetry.autopilot_active);
            assert_eq!(r.telemetry.cruise_set_kph, Some(90));
        }
        {
            let bt = bt_rx.borrow().clone();
            assert!(bt.connected);
            assert_eq!(bt.bt_type, "qca");
            assert!(bt.can_switch_bluez);
        }

        // Without further heartbeats while in Drive, `speed_fresh` automatically drops to `false` after `SPEED_STALE_AFTER`.
        tokio::time::timeout(
            Duration::from_secs(3),
            car_rx.wait_for(|r| r.as_ref().is_some_and(|c| !c.speed_fresh)),
        )
        .await
        .expect("driving speed heartbeat must expire safely")
        .unwrap();

        // Steering-wheel key event + OS minimize broadcast
        s_wr.write_all(b"{\"type\":\"steering_key\",\"key\":\"call_accept\"}\n{\"type\":\"minimize_projection\"}\n")
            .await
            .unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), clients_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev,
            ClientEvent::Input(PresenterInboundEvent::Key(SemanticKey::CallAccept))
        ));
        let min_ev = tokio::time::timeout(Duration::from_secs(2), clients_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(min_ev, ClientEvent::OsMinimize));

        // Outbound projection_active + audio/Bluetooth stack commands
        proj_tx.send_replace(true);
        let l1: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), s_lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(l1["cmd"], "projection_active");
        assert_eq!(l1["active"], true);

        wheel_tx.send_replace(WheelControlState {
            voice_capture: true,
            phone_state: PhoneCallState::Ringing,
            prompt_playing: true,
        });
        let l2: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), s_lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(l2["cmd"], "wheel_state");
        assert_eq!(l2["phone_state"], "ringing");

        cmd_tx.send(EvuiOsCommand::SetBluezStack(true)).unwrap();
        let l3: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), s_lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(l3["cmd"], "set_bluez_stack");
        assert_eq!(l3["enable"], true);

        s_wr.write_all(
            b"{\"type\":\"bt_stack_result\",\"ok\":true,\"enable\":true,\"message\":\"switched\",\"bt_type\":\"bluez-qca\",\"can_switch_bluez\":true,\"bt_overridden\":true}\n",
        )
        .await
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            bt_rx.wait_for(|b| b.bt_overridden && b.switching.is_none()),
        )
        .await
        .unwrap()
        .unwrap();

        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
