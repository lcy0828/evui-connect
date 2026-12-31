//! The screens of the daemon in a web page, to look at them without a car: `tesla-native/preview` is that page.
//!
//! Drawing and typing are the very files the car runs. When something happens is played by the page, which asks in JSON
//! and gets JSON back, followed by the picture if there is one.

#![allow(dead_code)] // The shared files can do more than is shown.

extern crate self as evui_proto; // The real one needs a network.

mod keyboard;
mod pinyin;
mod status;
mod trouble;
mod ui;

use std::cell::RefCell;

use evui_media_bus::{HeadunitViewportLayout, Speech, TextEditor};
use serde::Deserialize;
use serde_json::{Value, json};

use keyboard::{Keyboard, Stage};
use softap::HotspotStatus;
use trouble::Trouble;
use ui::{Bar, Disconnect, EdgeView, Effort, FullView, Lamp, OverlayView, PhoneRow, Rendered, Silence, Switch, UiAction, Wait, Width};

mod softap {
    pub const SOFTAP_IPV4: std::net::Ipv4Addr = std::net::Ipv4Addr::new(192, 168, 49, 1);

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub enum HotspotStatus {
        #[default]
        Off,
        Starting,
        Ready { ssid: String, passphrase: String, channel: u8 },
        Waiting(String),
        Unsupported(String),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImeCommand {
    Commit { text: String, then_action: bool },
    Composing(String),
    Action(&'static str),
    Listen,
    StopListening { cancel: bool },
}

#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "kebab-case")]
enum Ask {
    /// What fills the window, or the tab at the edge.
    Screen { view: Screen, width: u16, height: u16, dark: bool },
    /// The same words for the EvuiOS page.
    Page { view: Screen },
    Hotspot { hotspot: Hotspot },
    /// The grip at the left edge of the phone's picture, and what comes out of it.
    Edge { view: Edge, dark: bool },
    /// Notes over the picture.
    Overlay { view: Overlay, dark: bool },
    /// The color of what the picture leaves free.
    Backdrop { dark: bool },
    /// The colors of the keyboard from here on.
    Light { dark: bool },
    Type { editor: Editor, searches: Vec<String> },
    KeyDown { x: u16, y: u16 },
    KeyUp,
    /// Delete is held.
    KeyAgain,
    Hear { speech: Heard },
    OutOfPatience,
    Keys,
}

#[derive(Deserialize)]
#[serde(tag = "is", rename_all = "kebab-case")]
enum Screen {
    Guide { hotspot: Hotspot, phones: Vec<Phone>, joined: bool },
    Connecting { name: String, effort: u8 },
    Approval { name: String },
    Waiting { name: String, overdue: bool, trouble: Option<String> },
    Failed { name: String, trouble: String },
    Tab { label: String },
    ThinTab { lamp: u8 },
    Notice { title: String, detail: String },
}

#[derive(Deserialize)]
#[serde(tag = "is", rename_all = "kebab-case")]
enum Hotspot {
    Starting,
    Ready { ssid: String, passphrase: String },
    Waiting { why: String },
}

#[derive(Deserialize)]
struct Phone {
    id: String,
    name: String,
    status: String,
    present: bool,
    can_connect: bool,
    can_forget: bool,
}

#[derive(Deserialize)]
#[serde(tag = "is", rename_all = "kebab-case")]
enum Edge {
    Grip,
    Hint,
    /// `width`: 0 free, 1 when parked, 2 when the phone is held sideways, 3 when the brake is released. `hint`: see
    /// `EdgeView::from`.
    Bar { full: bool, width: u8, asked: Option<bool>, hint: Option<String> },
}

#[derive(Deserialize)]
#[serde(tag = "is", rename_all = "kebab-case")]
enum Overlay {
    Silence { why: String },
    Switch { stage: u8 },
    NoAnswer,
}

#[derive(Deserialize)]
struct Editor {
    kind: String,
    action: String,
    hint: Option<String>,
    app: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Heard {
    Words(String),
    Level(f32),
    Thinking,
    Final(String),
    Failed(String),
}

impl From<Hotspot> for HotspotStatus {
    fn from(h: Hotspot) -> Self {
        match h {
            Hotspot::Starting => Self::Starting,
            Hotspot::Ready { ssid, passphrase } => Self::Ready { ssid, passphrase, channel: 149 },
            Hotspot::Waiting { why } => Self::Waiting(why),
        }
    }
}

impl From<Screen> for FullView {
    fn from(s: Screen) -> Self {
        let trouble = |t: &str| match t {
            "declined" => Trouble::Declined,
            "unanswered" => Trouble::Unanswered,
            "outdated" => Trouble::Outdated,
            "silent" => Trouble::Silent(Some("EVUI")),
            "lost" => Trouble::Lost,
            // Everything else is said by the phone, in its own words.
            words => Trouble::from_phone(words),
        };
        match s {
            Screen::Guide { hotspot, phones, joined } => Self::Guide {
                hotspot: hotspot.into(),
                phones: phones
                    .into_iter()
                    .map(|p| PhoneRow {
                        device_id: p.id,
                        name: p.name,
                        status: p.status,
                        present: p.present,
                        can_connect: p.can_connect,
                        can_forget: p.can_forget,
                    })
                    .collect(),
                joined,
            },
            Screen::Connecting { name, effort } => {
                Self::Connecting { name, effort: [Effort::First, Effort::Again, Effort::Struggling][usize::from(effort.min(2))] }
            }
            Screen::Approval { name } => Self::Approval { name },
            Screen::Waiting { name, overdue, trouble: t } => Self::WaitingPicture {
                name,
                wait: match t {
                    Some(t) => Wait::Trouble(trouble(&t)),
                    None if overdue => Wait::Overdue(Some("phone".into())),
                    None => Wait::Soon,
                },
            },
            Screen::Failed { name, trouble: t } => Self::Failed { device_id: "phone".into(), name, trouble: trouble(&t) },
            Screen::Tab { label } => Self::Tab(label.leak()), // A handful of labels in the life of a page.
            Screen::ThinTab { lamp } => Self::ThinTab([Lamp::Off, Lamp::Projecting, Lamp::Trouble][usize::from(lamp.min(2))]),
            Screen::Notice { title, detail } => Self::Notice { title, detail },
        }
    }
}

fn silence(why: &str) -> Silence {
    match why {
        "muted" => Silence::Muted,
        "source" => Silence::OtherSource,
        _ => Silence::OnThePhone,
    }
}

impl From<Edge> for EdgeView {
    fn from(e: Edge) -> Self {
        match e {
            Edge::Grip => Self::Grip,
            Edge::Hint => Self::Hint,
            Edge::Bar { full, width, asked, hint } => Self::Bar(Bar {
                layout: if full { HeadunitViewportLayout::FullWidth } else { HeadunitViewportLayout::RightSplit },
                width: [Width::Free, Width::WhenParked, Width::WhenSideways, Width::WhenBrakeReleased][usize::from(width.min(3))],
                disconnect: match asked {
                    None => Disconnect::Unavailable,
                    Some(false) => Disconnect::Offered,
                    Some(true) => Disconnect::Asked,
                },
                hint: hint.as_deref().map(|h| match h {
                    "drag" => ui::HINT_DRAG,
                    "weak" => ui::HINT_WEAK,
                    "gone" => ui::HINT_NO_ANSWER,
                    why => silence(why).words()[2],
                }),
                hint_switches: hint.as_deref() == Some("source"),
            }),
        }
    }
}

impl From<Overlay> for OverlayView {
    fn from(o: Overlay) -> Self {
        match o {
            Overlay::Silence { why } => Self::Silence(silence(&why)),
            Overlay::Switch { stage } => Self::Switch([Switch::Asked, Switch::Done, Switch::Failed][usize::from(stage.min(2))]),
            Overlay::NoAnswer => Self::NoAnswer,
        }
    }
}

fn action(a: &UiAction) -> Value {
    match a {
        UiAction::Connect(id) => json!(["connect", id]),
        UiAction::Forget(id) => json!(["forget", id]),
        UiAction::Cancel => json!(["cancel"]),
        UiAction::Dismiss => json!(["dismiss"]),
        UiAction::OpenBar => json!(["bar"]),
        UiAction::CloseBar => json!(["close"]),
        UiAction::SetLayout(HeadunitViewportLayout::FullWidth) => json!(["full"]),
        UiAction::SetLayout(_) => json!(["half"]),
        UiAction::AskDisconnect => json!(["ask"]),
        UiAction::KnowSilence => json!(["know"]),
        UiAction::HearPhone => json!(["hear"]),
        UiAction::Disconnect => json!(["disconnect"]),
        UiAction::Minimize => json!(["hide"]),
        UiAction::Restore => json!(["open"]),
        UiAction::EnableHotspot => json!(["enable_hotspot"]),
        UiAction::CloseDebugHud => json!(["close_debug_hud"]),
        UiAction::Key(_) => json!(["key"]),
    }
}

fn command(c: &ImeCommand) -> Value {
    match c {
        ImeCommand::Commit { text, then_action } => json!({ "text": text, "enter": then_action }),
        ImeCommand::Composing(text) => json!({ "composing": text }),
        ImeCommand::Action(name) => json!({ "action": name }),
        ImeCommand::Listen => json!({ "listen": true }),
        ImeCommand::StopListening { cancel } => json!({ "listen": false, "cancel": cancel }),
    }
}

/// For a canvas: RGBA, and colors not multiplied by their opacity.
fn for_canvas(mut pixels: Vec<u8>) -> Vec<u8> {
    for px in pixels.chunks_exact_mut(4) {
        px.swap(0, 2);
        let a = u32::from(px[3]);
        if a != 0 && a != 255 {
            px[..3].iter_mut().for_each(|c| *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8);
        }
    }
    pixels
}

fn drawn(r: Rendered) -> (Value, Vec<u8>) {
    let hits: Vec<Value> =
        r.hits.iter().map(|(at, a)| json!([at.left(), at.top(), at.width(), at.height(), action(a)])).collect();
    (json!({ "width": r.width, "height": r.height, "hits": hits }), for_canvas(r.pixels))
}

#[derive(Default)]
struct Stand {
    asked: Vec<u8>,
    answer: Vec<u8>,
    keyboard: Option<Keyboard>,
    dark: bool,
    keys: Vec<(tiny_skia::Rect, UiAction)>,
}

impl Stand {
    fn answer(&mut self, ask: Ask) -> (Value, Vec<u8>) {
        let ask = match ask {
            Ask::Screen { view, width, height, dark } => return drawn(ui::render_full(&view.into(), width, height, dark)),
            Ask::Overlay { view, dark } => return drawn(ui::render_overlay(view.into(), dark)),
            Ask::Edge { view, dark } => return drawn(ui::render_edge(view.into(), dark)),
            Ask::Backdrop { dark } => return (json!(ui::backdrop(dark)), Vec::new()),
            Ask::Page { view } => return (json!(ui::page(&view.into())), Vec::new()),
            Ask::Hotspot { hotspot } => return (json!(status::HotspotInfo::from(&hotspot.into())), Vec::new()),
            Ask::Light { dark } => {
                self.dark = dark;
                Ask::Keys
            }
            Ask::Type { editor, searches } => {
                let Editor { kind, action, hint, app } = editor;
                self.keyboard = Some(Keyboard::new(TextEditor { kind, action, hint, app, hears: true }, searches));
                Ask::Keys
            }
            typing => typing,
        };
        let Some(k) = &mut self.keyboard else { return (Value::Null, Vec::new()) };
        let mut hidden = false;
        let commands = match ask {
            Ask::KeyDown { x, y } => match ui::hit(&self.keys, x, y) {
                Some(UiAction::Key(key)) => {
                    hidden = key == keyboard::Key::Hide;
                    k.finger_down(0, key)
                }
                _ => Vec::new(),
            },
            Ask::KeyUp => {
                k.finger_up(0);
                Vec::new()
            }
            Ask::KeyAgain => k.press(keyboard::Key::Backspace),
            Ask::OutOfPatience => k.out_of_patience(),
            Ask::Hear { speech } => k.on_speech(match speech {
                Heard::Words(text) => Speech::Listening { level: None, text: Some(text) },
                Heard::Level(level) => Speech::Listening { level: Some(level), text: None },
                Heard::Thinking => Speech::Thinking,
                Heard::Final(text) => Speech::Heard(text),
                Heard::Failed(why) => Speech::Failed(why),
            }),
            _ => Vec::new(),
        };
        let r = ui::keyboard::render_keyboard(&k.view(), self.dark);
        self.keys = r.hits;
        let about = json!({
            "width": r.width,
            "height": r.height,
            "commands": commands.iter().map(command).collect::<Vec<_>>(),
            "hidden": hidden,
            "deleting": k.deleting(),
            "searched": k.searched(),
            "listening": matches!(k.stage(), Some(Stage::Opening | Stage::Preparing(_) | Stage::Listening)),
            "patience": k.patience().map(|p| p.as_millis() as u64),
        });
        (about, for_canvas(r.pixels))
    }
}

thread_local! {
    static STAND: RefCell<Stand> = RefCell::default();
}

/// Room for a question of this many bytes.
#[unsafe(no_mangle)]
pub extern "C" fn question(len: usize) -> *mut u8 {
    STAND.with_borrow_mut(|s| {
        s.asked = vec![0; len];
        s.asked.as_mut_ptr()
    })
}

/// Answers it: the length of the JSON, the JSON, and the picture. Valid until the next question.
#[unsafe(no_mangle)]
pub extern "C" fn answer() -> *const u8 {
    STAND.with_borrow_mut(|s| {
        let asked = std::mem::take(&mut s.asked);
        let (about, pixels) = match serde_json::from_slice(&asked) {
            Ok(ask) => s.answer(ask),
            Err(e) => (json!({ "error": e.to_string() }), Vec::new()),
        };
        let about = about.to_string();
        s.answer = [&(about.len() as u32).to_le_bytes(), about.as_bytes(), &pixels].concat();
        s.answer.as_ptr()
    })
}
