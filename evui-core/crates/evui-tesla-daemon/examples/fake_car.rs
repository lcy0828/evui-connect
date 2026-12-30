//! Bench stand-in for `EvuiOS`'s `/run/evuios/vehicle-feed.sock` service.
//!
//! Answers from a `<file>` with `name=value` lines that the bench script rewrites, streaming `telemetry`
//! lines to connected `evui-tesla-daemon` clients and honoring `switch_bluetooth_audio` unless `stubborn=1`.
//!
//! Usage: `fake_car <file> [socket_path]`

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

fn parse_kv(path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(path) {
        for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    map
}

fn is_true(map: &HashMap<String, String>, key: &str) -> bool {
    map.get(key)
        .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1")
}

fn blind_spot_on_left(raw: &str) -> bool {
    if raw.contains(|c: char| !c.is_ascii_digit() && !matches!(c, ',' | ';' | ' ' | '[' | ']' | '(' | ')' | '"')) {
        return false;
    }
    let mut nums = raw
        .split(|c: char| !c.is_ascii_digit())
        .filter(|n| !n.is_empty())
        .peekable();
    nums.peek().is_some() && nums.all(|n| n == "0" || n == "1")
}

fn telemetry_line(path: &Path) -> String {
    let m = parse_kv(path);
    let gear = match m.get("VAPI_shiftState").map(String::as_str) {
        Some("P") => Some("park"),
        Some("R") => Some("reverse"),
        Some("N") => Some("neutral"),
        Some("D") => Some("drive"),
        _ => None,
    };
    let drive_rail_on = match m.get("VAPI_driveRailOn").map(String::as_str) {
        Some("true" | "1") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let camera_showing = is_true(&m, "GUI_backupCameraShowing") || is_true(&m, "GUI_frontFasciaCameraShowing");
    let blind_showing = is_true(&m, "GUI_blindspotCameraShowing");
    let blind_left = m
        .get("GUI_blindSpotCamPositions")
        .is_some_and(|p| blind_spot_on_left(p));
    let camera_showing = camera_showing || (blind_showing && !blind_left);
    let camera_on_the_left = blind_showing && blind_left;
    let warning = [
        "GUI_parkAssistActive",
        "PARK_AP_parkAssistActive",
        "GUI_showingAlertImageContextMessage",
        "GUI_autopilotNotificationTakeover",
        "GUI_centerDisplayTakeOverNow",
        "GUI_handsOnRequirement",
    ]
    .into_iter()
    .any(|k| is_true(&m, k));
    let ui_popup = [
        "GUI_hvacPopupActive",
        "GUI_controlsDrawerVizVisible",
        "GUI_assistantViewOpen",
        "GUI_carAssistViewOpen",
        "GUI_voiceCommandViewOpen",
    ]
    .into_iter()
    .any(|k| is_true(&m, k));
    let phone_plays = m
        .get("GUI_bluetoothMediaPlaybackStatus")
        .or_else(|| m.get("PARROT_playerState"))
        .is_some_and(|v| matches!(v.as_str(), "Playing" | "Play" | "2"));
    let bt_raw = m
        .get("GUI_btA2DPConnectionState")
        .or_else(|| m.get("BLUETOOTH_A2DPState"))
        .map(|s| s.strip_prefix("BT").unwrap_or(s.as_str()));
    let bt_a2dp_state = match bt_raw {
        Some("Disconnected") => "off",
        Some("Connecting" | "AttemptingConnect") => "connecting",
        Some("Connected") => "on",
        _ => "unknown",
    };
    let bt_a2dp_name = if bt_a2dp_state == "on" {
        m.get("GUI_bluetoothConnectedMobileDeviceName")
            .or_else(|| m.get("BLUETOOTH_A2DPSourceName"))
            .cloned()
            .unwrap_or_default()
    } else {
        String::new()
    };
    let media_source = match m.get("GUI_mediaNowPlayingSource").map(String::as_str) {
        Some("8") => "phone",
        Some(s) if !s.is_empty() && (s.bytes().all(|b| b.is_ascii_digit()) || !matches!(s, "<invalid>" | "false")) => "other",
        _ => "unknown",
    };

    format!(
        "{}\n",
        json!({
            "type": "telemetry",
            "connected": true,
            "gear": gear,
            "speed_kph": m.get("GUI_vehicleSpeed").and_then(|s| s.parse::<u16>().ok()),
            "day_mode": is_true(&m, "GUI_dayMode"),
            "ui_popup": ui_popup,
            "driver_alert": warning,
            "cabin": {
                "drive_rail_on": drive_rail_on,
                "camera_showing": camera_showing,
                "camera_on_the_left": camera_on_the_left,
                "gear_strip": is_true(&m, "GUI_gearStripShowingRequest"),
                "bt_a2dp_state": bt_a2dp_state,
                "bt_a2dp_name": bt_a2dp_name,
                "media_source": media_source,
                "phone_plays": phone_plays,
                "native_media_playing": m.get("MEDIA_playbackState").is_some_and(|v| matches!(v.as_str(), "Playing" | "Play" | "2")),
            }
        })
    )
}

async fn serve(stream: UnixStream, file: PathBuf) {
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();
    let mut last = String::new();
    let mut tick = tokio::time::interval(Duration::from_millis(120));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let next = telemetry_line(&file);
                if next != last {
                    if wr.write_all(next.as_bytes()).await.is_err() {
                        return;
                    }
                    last = next;
                }
            }
            cmd = lines.next_line() => match cmd {
                Ok(Some(raw)) => {
                    let Ok(v) = serde_json::from_str::<Value>(raw.trim()) else { continue };
                    if v.get("cmd").and_then(Value::as_str) == Some("switch_bluetooth_audio") {
                        let text = std::fs::read_to_string(&file).unwrap_or_default();
                        if !text.contains("stubborn=1") {
                            let kept = text
                                .lines()
                                .filter(|l| !l.starts_with("GUI_mediaNowPlayingSource="))
                                .collect::<Vec<_>>()
                                .join("\n");
                            let next = file.with_extension("next");
                            let _ = std::fs::write(&next, format!("{kept}\nGUI_mediaNowPlayingSource=8\n"));
                            let _ = std::fs::rename(next, &file);
                        }
                    }
                }
                _ => return,
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = PathBuf::from(std::env::args().nth(1).ok_or("usage: fake_car <file> [socket]")?);
    let sock = PathBuf::from(
        std::env::args()
            .nth(2)
            .unwrap_or_else(|| "/run/evuios/vehicle-feed.sock".into()),
    );
    if let Some(parent) = sock.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)?;
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(serve(stream, file.clone()));
    }
}
