//! Optional live client for EvuiOS's root-only vehicle feed socket (`/run/evuios/vehicle-feed.sock`).
//!
//! Receives:
//! - Unredacted WGS-84 external-antenna GNSS fixes (`LOC_geo*` via `libEvuiOsHubView.so`)
//! - Native Tesla UI popup / HVAC / Controls visibility (`ui_popup`)
//! - Native ADAS / FCW / ADDW / DDAW driver alerts (`driver_alert`, including `VizClient` visual FCW)
//! - Real-time steering-wheel keys (`next`, `prev`, `play_pause`, `voice_long`, `call_accept`, `call_reject`)
//!
//! Sends:
//! - `{"cmd":"wheel_state","voice_capture":bool,"phone_state":"none"|"ringing"|"active","prompt_playing":bool}`
//!   so steering-wheel voice long-press, call hold accept/hangup, and independent navigation-prompt
//!   scroll-wheel volume (`GUI_navAudioVolume`) stay synchronized with the active projection session.

use std::path::PathBuf;
use std::time::Duration;

use evui_media_bus::{GpsFix, PhoneCallState, SemanticKey};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};

use crate::fanout::ClientEvent;
use crate::ipc::{IpcRole, PresenterInboundEvent};

pub const DEFAULT_EVUIOS_VEHICLE_FEED: &str = "/run/evuios/vehicle-feed.sock";
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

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

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EvuiOsFeedState {
    pub connected: bool,
    pub speed_kph: Option<u16>,
    pub ui_popup: Option<bool>,
    pub driver_alert: Option<bool>,
    pub gps: Option<GpsFix>,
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

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FeedEvent {
    Telemetry {
        #[serde(default)]
        connected: bool,
        #[serde(default)]
        speed_kph: Option<u16>,
        #[serde(default)]
        ui_popup: Option<bool>,
        #[serde(default)]
        driver_alert: Option<bool>,
        #[serde(default)]
        gps: Option<WireGps>,
    },
    SteeringKey {
        key: String,
    },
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

/// Runs for the life of the daemon, reconnecting whenever `vehicle-feed.sock` appears or restarts.
pub async fn run(
    socket_path: PathBuf,
    state_tx: watch::Sender<EvuiOsFeedState>,
    clients_tx: mpsc::UnboundedSender<ClientEvent>,
    mut wheel_rx: watch::Receiver<WheelControlState>,
) {
    let mut logged_missing = false;
    loop {
        match UnixStream::connect(&socket_path).await {
            Ok(stream) => {
                if std::mem::take(&mut logged_missing) {
                    tracing::info!(path = %socket_path.display(), "connected to EvuiOS vehicle feed");
                } else {
                    tracing::info!(path = %socket_path.display(), "EvuiOS vehicle feed ready");
                }
                serve_connection(stream, &state_tx, &clients_tx, &mut wheel_rx).await;
                state_tx.send_if_modified(|s| {
                    let changed = *s != EvuiOsFeedState::default();
                    *s = EvuiOsFeedState::default();
                    changed
                });
            }
            Err(_) => {
                if !std::mem::replace(&mut logged_missing, true) {
                    tracing::debug!(path = %socket_path.display(), "EvuiOS vehicle feed not present; using D-Bus only");
                }
            }
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

async fn serve_connection(
    stream: UnixStream,
    state_tx: &watch::Sender<EvuiOsFeedState>,
    clients_tx: &mpsc::UnboundedSender<ClientEvent>,
    wheel_rx: &mut watch::Receiver<WheelControlState>,
) {
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();

    let mut active = *wheel_rx.borrow_and_update();
    if active != WheelControlState::default()
        && wr.write_all(active.to_cmd_line().as_bytes()).await.is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            changed = wheel_rx.changed() => {
                if changed.is_err() {
                    return;
                }
                let next = *wheel_rx.borrow_and_update();
                if next != active {
                    active = next;
                    if wr.write_all(active.to_cmd_line().as_bytes()).await.is_err() {
                        return;
                    }
                }
            }
            line = lines.next_line() => match line {
                Ok(Some(raw)) => {
                    let Ok(ev) = serde_json::from_str::<FeedEvent>(raw.trim()) else {
                        continue;
                    };
                    match ev {
                        FeedEvent::Telemetry { connected, speed_kph, ui_popup, driver_alert, gps } => {
                            let next = if connected {
                                EvuiOsFeedState {
                                    connected: true,
                                    speed_kph,
                                    ui_popup,
                                    driver_alert,
                                    gps: gps.map(Into::into),
                                }
                            } else {
                                EvuiOsFeedState::default()
                            };
                            state_tx.send_if_modified(|cur| {
                                let diff = *cur != next;
                                *cur = next;
                                diff
                            });
                        }
                        FeedEvent::SteeringKey { key } => {
                            if let Some(sem) = map_steering_key(&key) {
                                let _ = clients_tx.send(ClientEvent::Input(
                                    IpcRole::VehiclePlugin,
                                    PresenterInboundEvent::Key(sem),
                                ));
                            }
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
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn receives_gps_popup_alerts_and_call_keys_and_syncs_wheel_state() {
        let dir = crate::store::scratch_dir("evuios-feed");
        let sock = dir.join("vehicle-feed.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let (state_tx, mut state_rx) = watch::channel(EvuiOsFeedState::default());
        let (clients_tx, mut clients_rx) = mpsc::unbounded_channel();
        let (wheel_tx, wheel_rx) = watch::channel(WheelControlState::default());

        let task = tokio::spawn(run(sock.clone(), state_tx, clients_tx, wheel_rx));
        let (server, _) = listener.accept().await.unwrap();
        let (s_rd, mut s_wr) = server.into_split();
        let mut s_lines = BufReader::new(s_rd).lines();

        // Telemetry with GPS, ui_popup & driver_alert
        s_wr.write_all(
            br#"{"type":"telemetry","connected":true,"ui_popup":true,"driver_alert":true,"gps":{"utc_ms":1773584736500,"lat":31.230416,"lon":121.473701,"alt_m":12.5,"hdop":0.8,"sats":8,"speed_mps":10.0,"course_deg":180.0}}
"#,
        )
        .await
        .unwrap();
        state_rx.changed().await.unwrap();
        let st = *state_rx.borrow();
        assert!(st.connected);
        assert_eq!(st.ui_popup, Some(true));
        assert_eq!(st.driver_alert, Some(true));
        let fix = st.gps.unwrap();
        assert_eq!(fix.utc_ms, 1_773_584_736_500);
        assert_eq!(fix.satellites, Some(8));

        // Steering keys -> SemanticKey::VoiceLongAssistant, CallAccept, CallReject
        s_wr.write_all(
            br#"{"type":"steering_key","key":"voice_long"}
{"type":"steering_key","key":"call_accept"}
{"type":"steering_key","key":"call_reject"}
"#,
        )
        .await
        .unwrap();
        for expected in [SemanticKey::VoiceLongAssistant, SemanticKey::CallAccept, SemanticKey::CallReject] {
            let ev = tokio::time::timeout(Duration::from_secs(2), clients_rx.recv()).await.unwrap().unwrap();
            assert!(matches!(ev, ClientEvent::Input(IpcRole::VehiclePlugin, PresenterInboundEvent::Key(k)) if k == expected));
        }

        // WheelControlState update -> wheel_state command sent to EvuiOS
        wheel_tx.send_replace(WheelControlState {
            voice_capture: true,
            phone_state: PhoneCallState::Ringing,
            prompt_playing: true,
        });
        let cmd: serde_json::Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), s_lines.next_line()).await.unwrap().unwrap().unwrap(),
        )
        .unwrap();
        assert_eq!(
            cmd,
            json!({"cmd": "wheel_state", "voice_capture": true, "phone_state": "ringing", "prompt_playing": true})
        );

        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
