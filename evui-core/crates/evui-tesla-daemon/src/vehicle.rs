//! Gear, cameras and warnings, read from the car's own data values over the system bus.
//!
//! The projection is an ordinary window on top of the car's screen, so it has to make room by itself. Everything here
//! fails towards "hide the window": no answer, an old answer or an unknown gear must never leave it over the reversing
//! camera.

use std::time::Duration;

use evui_media_bus::{HeadunitViewportLayout, VehicleGear, VehicleStateSnapshot};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use zbus::Connection;

const SERVICE: &str = "com.tesla.Debug";
const PATH: &str = "/Debug";
const POLL: Duration = Duration::from_millis(200);
const ANSWER_TIMEOUT: Duration = Duration::from_millis(500);
/// Bridges single lost answers without flicker.
const TRUST_FOR: Duration = Duration::from_millis(1000);
/// Warnings and day mode may lag a little; asking for everything every time would keep the car's UI thread busy.
const SLOW_EVERY: u32 = 4;

const CAMERAS: [&str; 2] = ["GUI_backupCameraShowing", "GUI_frontFasciaCameraShowing"];
/// What the driver picks a gear on in a car without a stalk. It comes out at the left edge of the screen with the foot on
/// the brake, or when it is pulled out. The car's own view says here whether it can be seen.
const GEAR_STRIP: &str = "GUI_gearStripShowingRequest";
/// Whether the motors have power. They get it once the driver steps on the brake. Before that nobody reports a gear.
const DRIVE_POWER: &str = "VAPI_driveRailOn";
const BLIND_SPOT: &str = "GUI_blindspotCameraShowing";
/// Where the driver has put the blind spot picture, one entry per driving mode.
const BLIND_SPOT_POSITIONS: &str = "GUI_blindSpotCamPositions";
const WARNINGS: [&str; 5] = [
    "GUI_parkAssistActive",
    "PARK_AP_parkAssistActive",
    "GUI_showingAlertImageContextMessage",
    "GUI_autopilotNotificationTakeover",
    "GUI_centerDisplayTakeOverNow",
];

/// The car's own number for "sound from a phone over Bluetooth", from `MediaSourceUtils`. Its own card that offers to
/// switch to the phone compares with it.
const PHONE_SOURCE: &str = "8";
/// The sources that have a name instead of a number, from the same table.
const NAMED_SOURCES: [&str; 21] = [
    "TuneIn", "Stingray", "SiriusXM", "Tidal", "QQ Music", "QQ Music 2", "Ximalaya", "XimalayaWeb", "QQMusicWeb", "Spotify",
    "ApplePodcasts", "Audible", "AmazonMusic", "YouTubeMusic", "TuneInWeb", "SiriusXMWeb", "Caraoke", "NetEaseMusicWeb",
    "Yunting", "Kugou", "AppleMusic",
];
const SCREEN: &str = "com.tesla.CenterDisplayDbus";
const SCREEN_PATH: &str = "/CenterDisplayDbus";

/// What the car plays, in the car's own words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Unknown,
    /// Whatever the phone plays is heard.
    Phone,
    /// Radio, a streaming service, a film.
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sound {
    pub source: Source,
    /// The phone says over Bluetooth that it is playing something. Spoken directions do not count as that.
    pub phone_plays: bool,
}

/// The car's Bluetooth link that carries a phone's sound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bluetooth {
    Unknown,
    Off,
    Connecting,
    /// With the name of the phone, which need not be the one on the screen.
    On(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarReading {
    pub gear: VehicleGear,
    /// A picture the window would cover, wherever the window is.
    pub camera_showing: bool,
    /// The blind spot picture, in the part of the screen the split view leaves free.
    pub camera_on_the_left: bool,
    /// The strip to pick a gear on, at the left edge.
    pub gear_strip: bool,
    /// Something on the left of the screen the driver has to see.
    pub warning: bool,
    pub dark_mode: bool,
    pub bluetooth: Bluetooth,
    pub sound: Sound,
}

/// Where the window may be. `preferred` is the driver's choice from the floating menu.
pub fn decide(reading: Option<&CarReading>, preferred: HeadunitViewportLayout) -> VehicleStateSnapshot {
    let gear = reading.map_or(VehicleGear::Unknown, |r| r.gear);
    let layout = match reading {
        Some(r) if !r.camera_showing => match r.gear {
            VehicleGear::Park if !r.warning && !r.camera_on_the_left && !r.gear_strip => preferred,
            // The left part shows speed and surroundings, and is where a gear is picked.
            VehicleGear::Park | VehicleGear::Neutral | VehicleGear::Drive => HeadunitViewportLayout::RightSplit,
            VehicleGear::Reverse | VehicleGear::Unknown => HeadunitViewportLayout::Hidden,
        },
        _ => HeadunitViewportLayout::Hidden,
    };
    VehicleStateSnapshot {
        gear,
        layout,
        dark_mode: reading.is_none_or(|r| r.dark_mode),
        driver_alert_active: reading.is_some_and(|r| r.warning),
        ..VehicleStateSnapshot::default()
    }
}

/// Runs for the life of the daemon. `None` means the gear is not known right now.
pub async fn watch_car(out: watch::Sender<Option<CarReading>>) {
    let mut tick = interval(POLL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut bus = None;
    let mut slow = Slow { warning: false, dark_mode: true, blind_spot_on_the_left: false, bluetooth: Bluetooth::Unknown, sound: Sound::default() };
    let mut round = 0;
    let mut answered = Instant::now();
    let mut reported = false;
    loop {
        tick.tick().await;
        let asked = Instant::now();
        let reading = timeout(ANSWER_TIMEOUT, async {
            if bus.is_none() {
                bus = Some(zbus::Connection::system().await?);
            }
            let bus = bus.as_ref().expect("connected above");
            if round % SLOW_EVERY == 0 {
                slow = slow_values(bus).await?;
            }
            fast_values(bus, &slow).await
        })
        .await;
        match reading {
            Ok(Ok(r)) => {
                answered = asked;
                round = round.wrapping_add(1);
                if std::mem::take(&mut reported) {
                    tracing::info!("the car answers again");
                }
                out.send_if_modified(|v| {
                    let new = v.as_ref() != Some(&r);
                    *v = Some(r);
                    new
                });
            }
            failed => {
                // Ask for everything again, on a new connection in case the bus itself was the problem.
                round = 0;
                bus = None;
                if answered.elapsed() >= TRUST_FOR {
                    if !std::mem::replace(&mut reported, true) {
                        let why = failed.map_or_else(|_| "timed out".to_owned(), |r| r.map_or_else(|e| e.to_string(), |_| String::new()));
                        tracing::warn!("the car's gear cannot be read ({why}); the window stays hidden");
                    }
                    out.send_if_modified(|v| v.take().is_some());
                }
            }
        }
    }
}

struct Slow {
    warning: bool,
    dark_mode: bool,
    blind_spot_on_the_left: bool,
    bluetooth: Bluetooth,
    sound: Sound,
}

async fn slow_values(bus: &Connection) -> zbus::Result<Slow> {
    let [a, b, c, d, e] = WARNINGS.map(|name| flag(bus, name));
    // Not every software version has to know this one, so a failure only means "unknown".
    let positions = async { Ok(read(bus, BLIND_SPOT_POSITIONS).await.unwrap_or_default()) };
    let sound = async {
        let bluetooth = bluetooth(bus).await;
        let sound = if matches!(bluetooth, Bluetooth::On(_)) { sound(bus).await } else { Sound::default() };
        Ok((bluetooth, sound))
    };
    let (a, b, c, d, e, day, positions, (bluetooth, sound)) =
        tokio::try_join!(a, b, c, d, e, flag(bus, "GUI_dayMode"), positions, sound)?;
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| tracing::info!("blind spot picture position: {positions:?}"));
    Ok(Slow { warning: a || b || c || d || e, dark_mode: !day, blind_spot_on_the_left: on_the_left(&positions), bluetooth, sound })
}

/// Only a nicety: no answer here must not take the gear with it.
async fn bluetooth(bus: &Connection) -> Bluetooth {
    let state = read(bus, "BLUETOOTH_A2DPState").await.unwrap_or_default();
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| tracing::info!("bluetooth sound: {state:?}"));
    match parse_bluetooth(&state) {
        Bluetooth::On(_) => Bluetooth::On(match read(bus, "BLUETOOTH_A2DPSourceName").await {
            Ok(name) if name != "<invalid>" => name,
            _ => String::new(),
        }),
        other => other,
    }
}

/// `BTServiceConnectionState`, whose names the car also takes with a "BT" in front.
fn parse_bluetooth(state: &str) -> Bluetooth {
    match state.strip_prefix("BT").unwrap_or(state) {
        "Disconnected" => Bluetooth::Off,
        "AttemptingConnect" => Bluetooth::Connecting,
        "Connected" => Bluetooth::On(String::new()),
        _ => Bluetooth::Unknown,
    }
}

/// Like `bluetooth`, only a nicety.
async fn sound(bus: &Connection) -> Sound {
    let source = read(bus, "GUI_mediaNowPlayingSource").await.unwrap_or_default();
    let player = read(bus, "PARROT_playerState").await.unwrap_or_default();
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| tracing::info!("the car plays source {source:?}, the phone's player is {player:?}"));
    Sound { source: parse_source(&source), phone_plays: player == "Play" || player == "2" }
}

/// Most are numbers, the newer ones names. A value that is not known is not trusted to be another source.
fn parse_source(source: &str) -> Source {
    match source {
        PHONE_SOURCE => Source::Phone,
        s if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) => Source::Other,
        s if NAMED_SOURCES.contains(&s) => Source::Other,
        _ => Source::Unknown,
    }
}

/// Makes the car play what the phone plays, once per request. The car's media view does the same when Bluetooth is
/// picked there, and starts playing. Whether it worked shows in `Sound::source`.
pub async fn switch_to_phone(mut requests: mpsc::UnboundedReceiver<()>) {
    while requests.recv().await.is_some() {
        let asked = timeout(Duration::from_secs(2), async {
            let bus = Connection::system().await?;
            bus.call_method(Some(SCREEN), SCREEN_PATH, Some(SCREEN), "handleBrowseMediaSourceChanged", &PHONE_SOURCE).await
        });
        match asked.await {
            Ok(Ok(_)) => tracing::info!("asked the car to play the phone"),
            Ok(Err(e)) => tracing::warn!("the car would not play the phone: {e}"),
            Err(_) => tracing::warn!("the car would not play the phone: timed out"),
        }
    }
}

async fn fast_values(bus: &Connection, slow: &Slow) -> zbus::Result<CarReading> {
    let [a, b] = CAMERAS.map(|name| flag(bus, name));
    // A car with a stalk need not know it, and that must not take the gear with it.
    let strip = async { Ok(read(bus, GEAR_STRIP).await.unwrap_or_default()) };
    // No answer is not a "no".
    let power = async { Ok(read(bus, DRIVE_POWER).await.unwrap_or_default()) };
    let (gear, power, a, b, blind_spot, strip) = tokio::try_join!(read(bus, "VAPI_shiftState"), power, a, b, flag(bus, BLIND_SPOT), strip)?;
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| tracing::info!("gear strip: {strip:?}"));
    Ok(CarReading {
        gear: gear_with(&gear, &power),
        camera_showing: a || b || (blind_spot && !slow.blind_spot_on_the_left),
        camera_on_the_left: blind_spot && slow.blind_spot_on_the_left,
        gear_strip: is_true(&strip),
        warning: slow.warning,
        dark_mode: slow.dark_mode,
        bluetooth: slow.bluetooth.clone(),
        sound: slow.sound,
    })
}

/// 0 and 1 are the bottom and top of the left part; 2 is above the map, where the split view is. Whatever cannot be read
/// as a plain list of those two counts as "in the way".
fn on_the_left(positions: &str) -> bool {
    if positions.contains(|c: char| !c.is_ascii_digit() && !matches!(c, ',' | ';' | ' ' | '[' | ']' | '(' | ')' | '"')) {
        return false;
    }
    let mut numbers = positions.split(|c: char| !c.is_ascii_digit()).filter(|n| !n.is_empty()).peekable();
    numbers.peek().is_some() && numbers.all(|n| n == "0" || n == "1")
}

/// The call behind the car's own `lv` command.
async fn read(bus: &Connection, name: &str) -> zbus::Result<String> {
    let reply = bus.call_method(Some(SERVICE), PATH, Some(SERVICE), "get_data_value", &name).await?;
    let (found, value): (bool, String) = reply.body().deserialize()?;
    if found { Ok(value) } else { Err(zbus::Error::Failure(format!("{name} does not exist"))) }
}

async fn flag(bus: &Connection, name: &str) -> zbus::Result<bool> {
    Ok(is_true(&read(bus, name).await?))
}

/// "<invalid>" counts as false: some of these are only set once the feature was used.
fn is_true(value: &str) -> bool {
    value.eq_ignore_ascii_case("true") || value == "1"
}

fn parse_gear(value: &str) -> VehicleGear {
    match value {
        "P" => VehicleGear::Park,
        "R" => VehicleGear::Reverse,
        "N" => VehicleGear::Neutral,
        "D" => VehicleGear::Drive,
        // Includes "SNA" and "<invalid>" while the motors have no power.
        _ => VehicleGear::Unknown,
    }
}

/// Without power for the motors the car cannot be in reverse, however long it has been standing there with the screen
/// on. Only a clear "no" counts, and only where no gear is reported at all.
fn gear_with(gear: &str, drive_power: &str) -> VehicleGear {
    match (gear, drive_power) {
        ("<invalid>" | "SNA", "false") => VehicleGear::Park,
        _ => parse_gear(gear),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HeadunitViewportLayout::{FullWidth, Hidden, RightSplit};

    fn car(gear: &str) -> CarReading {
        CarReading { gear: parse_gear(gear), camera_showing: false, camera_on_the_left: false, gear_strip: false, warning: false, dark_mode: false, bluetooth: Bluetooth::Unknown, sound: Sound::default() }
    }

    #[test]
    fn the_window_gives_way() {
        for preferred in [FullWidth, RightSplit] {
            let layout = |r: Option<CarReading>| decide(r.as_ref(), preferred).layout;
            assert_eq!(layout(None), Hidden);
            for gear in ["R", "SNA", "<invalid>", "", "p"] {
                assert_eq!(layout(Some(car(gear))), Hidden, "{gear}");
            }
            for gear in ["P", "N", "D"] {
                assert_eq!(layout(Some(CarReading { camera_showing: true, ..car(gear) })), Hidden);
            }
            assert_eq!(layout(Some(car("D"))), RightSplit);
            for gear in ["P", "D"] {
                assert_eq!(layout(Some(CarReading { camera_on_the_left: true, ..car(gear) })), RightSplit);
            }
            assert_eq!(layout(Some(CarReading { camera_on_the_left: true, ..car("R") })), Hidden);
            assert_eq!(layout(Some(CarReading { gear_strip: true, ..car("P") })), RightSplit);
            assert_eq!(layout(Some(CarReading { gear_strip: true, ..car("R") })), Hidden);
            assert_eq!(layout(Some(car("N"))), RightSplit);
            assert_eq!(layout(Some(CarReading { warning: true, ..car("P") })), RightSplit);
            assert_eq!(layout(Some(car("P"))), preferred);
        }
        assert!(!decide(None, FullWidth).parked_video_allowed());
        for no_strip in ["", "<invalid>", "false", "0"] {
            assert!(!is_true(no_strip), "{no_strip}");
        }
    }

    #[test]
    fn a_car_without_power_for_the_motors_is_parked() {
        for gear in ["<invalid>", "SNA"] {
            assert_eq!(gear_with(gear, "false"), VehicleGear::Park);
            for unsure in ["true", "", "<invalid>", "0", "False"] {
                assert_eq!(gear_with(gear, unsure), VehicleGear::Unknown, "{gear} {unsure}");
            }
        }
        assert_eq!(gear_with("R", "false"), VehicleGear::Reverse);
        assert_eq!(gear_with("", "false"), VehicleGear::Unknown);
        assert_eq!(gear_with("D", "true"), VehicleGear::Drive);
    }

    #[test]
    fn only_a_clear_answer_says_the_sound_is_not_in_the_car() {
        assert_eq!(parse_source("8"), Source::Phone);
        for other in ["0", "13", "QQMusicWeb", "Spotify"] {
            assert_eq!(parse_source(other), Source::Other, "{other}");
        }
        for unknown in ["", "<invalid>", "false", "Bluetooth", "-1", "\"8\""] {
            assert_eq!(parse_source(unknown), Source::Unknown, "{unknown}");
        }
        assert_eq!(parse_bluetooth("Disconnected"), Bluetooth::Off);
        assert_eq!(parse_bluetooth("BTDisconnected"), Bluetooth::Off);
        assert_eq!(parse_bluetooth("Connected"), Bluetooth::On(String::new()));
        for unknown in ["", "<invalid>", "false", "0", "disconnected"] {
            assert_eq!(parse_bluetooth(unknown), Bluetooth::Unknown, "{unknown}");
        }
    }

    #[test]
    fn only_a_known_position_on_the_left_leaves_the_window_open() {
        for left in ["1", "0", "1,1,1", "[1, 0, 1]", "(\"1\", \"1\")"] {
            assert!(on_the_left(left), "{left}");
        }
        for unknown in ["", "[]", "2", "1,2,1", "10", "-1", "<invalid>", "QVariantList(1 items)", "true"] {
            assert!(!on_the_left(unknown), "{unknown}");
        }
    }
}
