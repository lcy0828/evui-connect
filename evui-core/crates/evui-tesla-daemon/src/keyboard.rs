//! The keyboard under a text field on the phone: what each key does. `ui::keyboard` draws it.

use std::time::Duration;

use evui_media_bus::{Speech, TextEditor};
use evui_proto::ImeCommand;

use crate::pinyin::{self, Candidate};
use crate::ui::keyboard::fitting_words;

/// Shown when a map wants to know where to go: what drivers look for on the way.
const ON_THE_WAY: [&str; 6] = ["充电桩", "停车场", "服务区", "超充站", "洗车", "卫生间"];
const MAPS: [&str; 7] = [
    "com.autonavi.minimap",
    "com.autonavi.amapauto",
    "com.baidu.BaiduMap",
    "com.baidu.naviauto",
    "com.tencent.map",
    "com.tencent.wecarnavi",
    "com.google.android.apps.maps",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// Lower case; what it types depends on the mode.
    Letter(char),
    /// Digits and punctuation.
    Sign(char),
    Space,
    Backspace,
    Shift,
    /// Ends a syllable: xi|an.
    Split,
    Language,
    Signs,
    Letters,
    Enter,
    Hide,
    /// The n-th word shown.
    Word(usize),
    MoreWords,
    Speak,
    /// Done speaking.
    Finish,
    /// Back from speaking to the keys.
    Type,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pad {
    Chinese,
    Latin,
    Signs,
    /// Only digits make sense in this field.
    Digits,
    /// Digits and what else is dialled.
    Dial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shift {
    Off,
    Once,
    Locked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Nothing from the phone yet: words said now would be lost.
    Opening,
    /// The phone's words on what it has to do first.
    Preparing(String),
    Listening,
    Thinking,
    /// The search starts in a moment.
    Found,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Voice {
    pub stage: Stage,
    pub text: String,
    /// Loudness, 0 to 8: finer steps would only cost redraws.
    pub level: u8,
    /// Search without another tap once the words are there.
    pub then_search: bool,
}

/// Everything that is drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboardView {
    pub pad: Pad,
    pub shift: Shift,
    /// Typed since the keyboard opened: the field itself may be under the keyboard or too small to read.
    pub text: String,
    /// Letters that are not converted yet.
    pub spelling: String,
    pub hint: String,
    pub words: Vec<String>,
    /// The space key takes the first word.
    pub first_is_next: bool,
    pub more_words: bool,
    pub enter: &'static str,
    pub pressed: Vec<Key>,
    pub can_speak: bool,
    /// Takes the place of the keys.
    pub voice: Option<Voice>,
}

pub struct Keyboard {
    pub editor: TextEditor,
    pad: Pad,
    /// Where the way back from the signs leads.
    letters: Pad,
    shift: Shift,
    text: String,
    spelling: String,
    candidates: Vec<Candidate>,
    first_shown: usize,
    /// Offered before anything is typed; a tap searches right away.
    suggestions: Vec<String>,
    pressed: Vec<(u8, Key)>,
    voice: Option<Voice>,
}

impl Keyboard {
    pub fn new(editor: TextEditor, searches: Vec<String>) -> Self {
        let pad = match editor.kind.as_str() {
            "number" => Pad::Digits,
            "phone" => Pad::Dial,
            "password" | "uri" | "email" => Pad::Latin,
            _ => Pad::Chinese,
        };
        let mut suggestions = Vec::new();
        if Self::is_search(&editor) {
            suggestions = searches;
            if editor.app.as_deref().is_some_and(|app| MAPS.contains(&app)) {
                suggestions.extend(ON_THE_WAY.map(str::to_owned));
            }
            let mut known = std::collections::HashSet::new();
            suggestions.retain(|s| known.insert(s.clone()));
        }
        Self {
            editor,
            pad,
            letters: if pad == Pad::Latin { Pad::Latin } else { Pad::Chinese },
            shift: Shift::Off,
            text: String::new(),
            spelling: String::new(),
            candidates: Vec::new(),
            first_shown: 0,
            suggestions,
            pressed: Vec::new(),
            voice: None,
        }
    }

    fn can_speak(&self) -> bool {
        self.editor.hears && self.editor.kind == "text"
    }

    /// A search is worth repeating; a message to someone must never go out by a tap on a suggestion.
    fn is_search(editor: &TextEditor) -> bool {
        editor.kind == "text" && matches!(editor.action.as_str(), "search" | "go")
    }

    /// What was just searched for, if it may be suggested next time.
    pub fn searched(&self) -> Option<&str> {
        let text = self.text.trim();
        (Self::is_search(&self.editor) && !text.is_empty()).then_some(text)
    }

    pub fn finger_down(&mut self, slot: u8, key: Key) -> Vec<ImeCommand> {
        self.pressed.retain(|(s, _)| *s != slot);
        self.pressed.push((slot, key));
        self.press(key)
    }

    pub fn finger_up(&mut self, slot: u8) {
        self.pressed.retain(|(s, _)| *s != slot);
    }

    pub fn lift_all(&mut self) {
        self.pressed.clear();
    }

    pub fn deleting(&self) -> bool {
        self.pressed.iter().any(|(_, k)| *k == Key::Backspace)
    }

    /// Hiding is up to the caller.
    pub fn press(&mut self, key: Key) -> Vec<ImeCommand> {
        match key {
            Key::Letter(c) if self.pad == Pad::Chinese => {
                if self.spelling.len() < pinyin::MAX_INPUT {
                    self.spell(|s| s.push(c))
                } else {
                    Vec::new()
                }
            }
            Key::Letter(c) => {
                let c = if self.shift == Shift::Off { c } else { c.to_ascii_uppercase() };
                if self.shift == Shift::Once {
                    self.shift = Shift::Off;
                }
                self.commit(c.to_string(), false)
            }
            Key::Split => {
                if self.spelling.is_empty() || self.spelling.ends_with('\'') || self.spelling.len() >= pinyin::MAX_INPUT {
                    return Vec::new();
                }
                self.spell(|s| s.push('\''))
            }
            Key::Sign(c) => {
                let text = format!("{}{c}", self.converted());
                self.commit(text, false)
            }
            Key::Space if self.spelling.is_empty() => self.commit(" ".to_owned(), false),
            Key::Space => self.pick(0),
            Key::Word(n) => self.pick(self.first_shown + n),
            Key::MoreWords => {
                let shown = fitting_words(&self.offered()[self.first_shown..], self.can_speak());
                self.first_shown = if self.first_shown + shown < self.offered().len() { self.first_shown + shown } else { 0 };
                Vec::new()
            }
            Key::Backspace if self.spelling.is_empty() => {
                self.text.pop();
                vec![ImeCommand::Action("backspace")]
            }
            Key::Backspace => self.spell(|s| {
                s.pop();
            }),
            Key::Shift => {
                self.shift = match self.shift {
                    Shift::Off => Shift::Once,
                    Shift::Once => Shift::Locked,
                    Shift::Locked => Shift::Off,
                };
                Vec::new()
            }
            Key::Language => {
                self.letters = if self.letters == Pad::Chinese { Pad::Latin } else { Pad::Chinese };
                self.pad = self.letters;
                self.shift = Shift::Off;
                self.keep_letters()
            }
            Key::Signs => {
                self.pad = Pad::Signs;
                Vec::new()
            }
            Key::Letters => {
                self.pad = self.letters;
                Vec::new()
            }
            Key::Speak => self.speak(),
            Key::Finish => {
                let Some(voice) = self.voice.as_mut().filter(|v| v.stage == Stage::Listening) else { return self.press(Key::Type) };
                voice.stage = Stage::Thinking;
                vec![ImeCommand::StopListening { cancel: false }]
            }
            Key::Type => self.stop_listening(),
            Key::Enter if self.voice.is_some() => {
                self.voice = None;
                self.press(Key::Enter)
            }
            Key::Enter if self.spelling.is_empty() => vec![ImeCommand::Action(match self.editor.action.as_str() {
                "search" => "search",
                "send" => "send",
                "go" => "go",
                "next" => "next",
                "done" => "done",
                _ => "enter",
            })],
            Key::Enter => {
                let text = self.converted();
                self.commit(text, true)
            }
            Key::Hide => [self.stop_listening(), self.keep_letters()].concat(),
        }
    }

    /// Letters typed in the wrong mode, like KFC, stay as they are.
    fn keep_letters(&mut self) -> Vec<ImeCommand> {
        let letters = self.spelling.replace('\'', "");
        if letters.is_empty() { Vec::new() } else { self.commit(letters, false) }
    }

    fn spell(&mut self, change: impl FnOnce(&mut String)) -> Vec<ImeCommand> {
        change(&mut self.spelling);
        self.convert();
        vec![ImeCommand::Composing(pinyin::spelled(&self.spelling))]
    }

    fn convert(&mut self) {
        self.candidates = pinyin::candidates(&self.spelling);
        self.first_shown = 0;
    }

    /// All of the spelling as the likeliest words.
    fn converted(&self) -> String {
        let mut out = String::new();
        let mut rest = self.spelling.as_str();
        while let Some(first) = pinyin::candidates(rest).into_iter().next() {
            out += &first.text;
            rest = &rest[first.used..];
        }
        out + &rest.replace('\'', "")
    }

    fn commit(&mut self, text: String, then_action: bool) -> Vec<ImeCommand> {
        let mut out = Vec::new();
        if !self.spelling.is_empty() {
            self.spelling.clear();
            self.convert();
            out.push(ImeCommand::Composing(String::new()));
        }
        self.text += &text;
        out.push(ImeCommand::Commit { text, then_action });
        out
    }

    fn pick(&mut self, n: usize) -> Vec<ImeCommand> {
        if self.spelling.is_empty() {
            return match self.offered().get(n).cloned() {
                // Most apps still have the last search in the field.
                Some(text) => [vec![ImeCommand::Action("clear")], self.commit(text, true)].concat(),
                None => Vec::new(),
            };
        }
        let Some(Candidate { text, used }) = self.candidates.get(n).cloned() else {
            return self.keep_letters();
        };
        let rest = self.spelling[used..].trim_start_matches('\'').to_owned();
        let mut out = self.commit(text, false);
        if !rest.is_empty() {
            out.extend(self.spell(|s| *s = rest));
        }
        out
    }

    fn speak(&mut self) -> Vec<ImeCommand> {
        if !self.can_speak() || self.voice.as_ref().is_some_and(|v| !matches!(v.stage, Stage::Failed(_))) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if !self.spelling.is_empty() {
            let text = self.converted();
            out = self.commit(text, false);
        }
        let then_search = self.text.is_empty() && Self::is_search(&self.editor);
        if then_search {
            out.push(ImeCommand::Action("clear"));
        }
        out.push(ImeCommand::Listen);
        self.voice = Some(Voice { stage: Stage::Opening, text: String::new(), level: 0, then_search });
        out
    }

    /// Ends listening, whatever has been said.
    pub fn stop_listening(&mut self) -> Vec<ImeCommand> {
        match self.voice.take().map(|v| v.stage) {
            Some(Stage::Opening | Stage::Preparing(_) | Stage::Listening | Stage::Thinking) => vec![ImeCommand::StopListening { cancel: true }],
            _ => Vec::new(),
        }
    }

    pub fn on_speech(&mut self, speech: Speech) -> Vec<ImeCommand> {
        if let (Speech::Heard(text), None) = (&speech, &self.voice) {
            self.text += text; // Too late to stop it; it is in the field.
        }
        let Some(voice) = self.voice.as_mut().filter(|v| !matches!(v.stage, Stage::Failed(_) | Stage::Found)) else { return Vec::new() };
        match speech {
            Speech::Listening { level, text } => {
                if let Some(level) = level {
                    voice.level = (level.clamp(0.0, 1.0) * 8.0).round() as u8;
                }
                if let Some(text) = text {
                    voice.text = text;
                }
                // Loudness still on its way after the driver said to stop.
                if voice.stage != Stage::Thinking {
                    voice.stage = Stage::Listening;
                }
            }
            Speech::Preparing(why) => voice.stage = Stage::Preparing(why),
            Speech::Thinking => voice.stage = Stage::Thinking,
            Speech::Cancelled => self.voice = None,
            Speech::Failed(why) => voice.stage = Stage::Failed(why),
            Speech::Heard(text) if text.trim().is_empty() => voice.stage = Stage::Failed("没听清，靠近手机再说一次".to_owned()),
            Speech::Heard(text) => {
                // Some recognizers end every sentence with a full stop, and no place is called that.
                let place = text.trim_end_matches(['。', '.']);
                let extra = if Self::is_search(&self.editor) { text.chars().count() - place.chars().count() } else { 0 };
                let text = if extra > 0 { place } else { &text };
                self.text += text;
                if voice.then_search {
                    voice.stage = Stage::Found;
                    voice.text = text.to_owned();
                } else {
                    self.voice = None;
                }
                return vec![ImeCommand::Action("backspace"); extra];
            }
        }
        Vec::new()
    }

    pub fn stage(&self) -> Option<&Stage> {
        self.voice.as_ref().map(|v| &v.stage)
    }

    /// How long things may stay as they are.
    pub fn patience(&self) -> Option<Duration> {
        let voice = self.voice.as_ref()?;
        Some(Duration::from_millis(match voice.stage {
            Stage::Opening => 6_000,
            Stage::Preparing(_) => 60_000,
            // The phone waits for the first word forever.
            Stage::Listening if voice.text.is_empty() => 12_000,
            Stage::Listening => 30_000,
            Stage::Thinking => 10_000,
            Stage::Found => 1_500,
            Stage::Failed(_) => return None,
        }))
    }

    pub fn out_of_patience(&mut self) -> Vec<ImeCommand> {
        let Some(voice) = &mut self.voice else { return Vec::new() };
        let why = match voice.stage {
            Stage::Found => return self.press(Key::Enter),
            Stage::Listening if voice.text.is_empty() => "没听到声音，靠近手机再说一次",
            Stage::Failed(_) => return Vec::new(),
            _ => "手机没有回应，请再试一次",
        };
        voice.stage = Stage::Failed(why.to_owned());
        vec![ImeCommand::StopListening { cancel: true }]
    }

    fn offered(&self) -> Vec<String> {
        if !self.spelling.is_empty() {
            self.candidates.iter().map(|c| c.text.clone()).collect()
        } else if self.text.is_empty() {
            self.suggestions.clone()
        } else {
            Vec::new()
        }
    }

    pub fn view(&self) -> KeyboardView {
        let offered = self.offered();
        let rest = &offered[self.first_shown.min(offered.len())..];
        let shown = fitting_words(rest, self.can_speak());
        KeyboardView {
            pad: self.pad,
            shift: self.shift,
            text: if self.editor.kind == "password" { "●".repeat(self.text.chars().count()) } else { self.text.clone() },
            spelling: pinyin::spelled(&self.spelling),
            hint: {
                let hint = self.editor.hint.as_deref().filter(|h| !h.is_empty()).unwrap_or("输入文字");
                if self.suggestions.is_empty() { hint.to_owned() } else { format!("{hint}，或点下面的词直接搜") }
            },
            words: rest[..shown].to_vec(),
            first_is_next: !self.spelling.is_empty() && self.first_shown == 0,
            more_words: shown < offered.len(),
            enter: match self.editor.action.as_str() {
                "search" => "搜索",
                "send" => "发送",
                "go" => "前往",
                "next" => "下一项",
                "done" => "完成",
                _ => "确定",
            },
            // Words move away under the finger, so only real keys light up.
            pressed: self.pressed.iter().map(|(_, k)| *k).filter(|k| !matches!(k, Key::Word(_))).collect(),
            can_speak: self.can_speak(),
            voice: self.voice.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(kind: &str, action: &str, app: &str) -> TextEditor {
        TextEditor { kind: kind.into(), action: action.into(), hint: None, app: Some(app.into()), hears: true }
    }

    /// Plays the field on the phone, which keeps what is composing when text is committed.
    #[derive(Default)]
    struct Field {
        text: String,
        composing: String,
        entered: bool,
    }

    impl Field {
        fn take(&mut self, commands: Vec<ImeCommand>) {
            for c in commands {
                match c {
                    ImeCommand::Composing(s) => self.composing = s,
                    ImeCommand::Commit { text, then_action } => {
                        self.text += &std::mem::take(&mut self.composing);
                        self.text += &text;
                        self.entered |= then_action;
                    }
                    ImeCommand::Action("backspace") => drop(self.text.pop()),
                    ImeCommand::Action("clear") => self.text.clear(),
                    ImeCommand::Listen | ImeCommand::StopListening { .. } => {}
                    ImeCommand::Action(_) => self.entered = true,
                }
            }
        }
    }

    fn typed(k: &mut Keyboard, f: &mut Field, letters: &str) {
        letters.chars().for_each(|c| f.take(k.press(Key::Letter(c))));
    }

    #[test]
    fn what_is_typed_ends_up_in_the_field_exactly_once() {
        let mut k = Keyboard::new(editor("text", "search", "com.autonavi.minimap"), vec![]);
        let mut f = Field::default();
        typed(&mut k, &mut f, "nanshan");
        assert_eq!((f.text.as_str(), f.composing.as_str()), ("", "nan'shan"));
        assert_eq!(k.view().words[0], "南山");
        f.take(k.press(Key::Space));
        typed(&mut k, &mut f, "cdzz");
        f.take(k.press(Key::Backspace));
        f.take(k.press(Key::Word(0)));
        assert_eq!((f.text.as_str(), f.composing.as_str()), ("南山充电桩", ""));
        f.take(k.press(Key::Backspace));
        assert_eq!((f.text.as_str(), k.view().text.as_str()), ("南山充电", "南山充电"));
        // Letters that are still open are converted by the search key.
        typed(&mut k, &mut f, "zhuang");
        f.take(k.press(Key::Enter));
        assert!(f.entered);
        assert_eq!(k.searched(), Some(f.text.as_str()));
    }

    #[test]
    fn a_shorter_word_keeps_the_rest_open() {
        let mut k = Keyboard::new(editor("text", "send", "com.tencent.mm"), vec![]);
        let mut f = Field::default();
        typed(&mut k, &mut f, "nanshangongyuan");
        let n = k.view().words.iter().position(|w| w == "南山").expect("offered on the first page");
        f.take(k.press(Key::Word(n)));
        assert_eq!((f.text.as_str(), f.composing.as_str()), ("南山", "gong'yuan"));
        f.take(k.press(Key::Sign('。')));
        assert_eq!((f.text.as_str(), f.composing.as_str()), ("南山公园。", ""));
        assert_eq!(k.searched(), None, "messages are nobody's search history");
        assert!(k.view().words.is_empty());
    }

    #[test]
    fn a_map_offers_places_and_searches_with_one_tap() {
        let mut k = Keyboard::new(editor("text", "search", "com.autonavi.minimap"), vec!["深圳北站".into(), "充电桩".into()]);
        assert_eq!(k.view().words[..3], ["深圳北站", "充电桩", "停车场"]);
        let mut f = Field { text: "上次搜的".into(), ..Field::default() };
        f.take(k.press(Key::Word(1)));
        assert_eq!((f.text.as_str(), f.entered), ("充电桩", true));
        // Elsewhere there is only the app's own history, and nothing in a chat.
        assert!(Keyboard::new(editor("text", "search", "com.netease.cloudmusic"), vec![]).view().words.is_empty());
        assert!(Keyboard::new(editor("text", "send", "com.autonavi.minimap"), vec!["x".into()]).view().words.is_empty());
    }

    #[test]
    fn letters_in_the_wrong_mode_are_kept_and_shift_locks() {
        let mut k = Keyboard::new(editor("text", "none", "a"), vec![]);
        let mut f = Field::default();
        typed(&mut k, &mut f, "kfc");
        f.take(k.press(Key::Language));
        assert_eq!((f.text.as_str(), f.composing.as_str()), ("kfc", ""));
        f.take(k.press(Key::Shift));
        typed(&mut k, &mut f, "ab");
        f.take([k.press(Key::Shift), k.press(Key::Shift)].concat());
        typed(&mut k, &mut f, "cd");
        assert_eq!(f.text, "kfcAbCD");
        // Closing keeps what is on the screen, too.
        f.take(k.press(Key::Language));
        typed(&mut k, &mut f, "ok");
        f.take(k.press(Key::Hide));
        assert_eq!((f.text.as_str(), f.composing.as_str()), ("kfcAbCDok", ""));
    }

    #[test]
    fn passwords_stay_hidden_and_numbers_get_digits() {
        let mut k = Keyboard::new(editor("password", "done", "a"), vec!["x".into()]);
        k.press(Key::Letter('a'));
        k.press(Key::Letter('b'));
        assert_eq!((k.view().pad, k.view().text.as_str(), k.searched()), (Pad::Latin, "●●", None));
        assert_eq!(Keyboard::new(editor("number", "done", "a"), vec![]).view().pad, Pad::Digits);
        assert_eq!(Keyboard::new(editor("phone", "done", "a"), vec![]).view().pad, Pad::Dial);
    }

    #[test]
    fn paging_shows_every_word_and_comes_back() {
        let mut k = Keyboard::new(editor("text", "none", "a"), vec![]);
        for c in "shi".chars() {
            k.press(Key::Letter(c));
        }
        let first = k.view();
        assert!(first.more_words && first.first_is_next);
        let mut seen = first.words.len();
        for _ in 0..20 {
            k.press(Key::MoreWords);
            if k.view() == first {
                assert_eq!(seen, k.offered().len());
                return;
            }
            assert!(!k.view().first_is_next);
            seen += k.view().words.len();
        }
        panic!("never came back to the first page");
    }

    fn listening(text: &str) -> Speech {
        Speech::Listening { level: Some(0.5), text: (!text.is_empty()).then(|| text.to_owned()) }
    }

    #[test]
    fn a_spoken_search_needs_no_second_tap() {
        let mut k = Keyboard::new(editor("text", "search", "com.autonavi.minimap"), vec![]);
        assert_eq!(k.press(Key::Speak), [ImeCommand::Action("clear"), ImeCommand::Listen]);
        assert_eq!(k.stage(), Some(&Stage::Opening));
        k.on_speech(listening(""));
        let waiting = k.patience();
        k.on_speech(listening("虹桥"));
        assert!(k.patience() > waiting, "someone who speaks is not cut off");
        assert_eq!(k.on_speech(Speech::Heard("虹桥火车站。".into())), [ImeCommand::Action("backspace")]);
        assert_eq!((k.stage(), k.view().text.as_str()), (Some(&Stage::Found), "虹桥火车站"));
        assert_eq!(k.out_of_patience(), [ImeCommand::Action("search")]);
        assert_eq!((k.stage(), k.searched()), (None, Some("虹桥火车站")));
    }

    #[test]
    fn a_spoken_message_is_never_sent_by_itself() {
        let mut k = Keyboard::new(editor("text", "send", "com.tencent.mm"), vec![]);
        assert_eq!(k.press(Key::Speak), [ImeCommand::Listen], "what is already written stays");
        k.on_speech(listening("我到了"));
        assert!(k.on_speech(Speech::Heard("我到了。".into())).is_empty());
        assert_eq!((k.stage(), k.patience(), k.view().text.as_str()), (None, None, "我到了。"));
        // The same for a search that was begun by hand.
        let mut k = Keyboard::new(editor("text", "search", "a"), vec![]);
        k.press(Key::Letter('n'));
        k.press(Key::Speak);
        k.on_speech(Speech::Heard("山公园".into()));
        assert_eq!(k.stage(), None);
    }

    #[test]
    fn listening_always_ends() {
        let mut k = Keyboard::new(editor("text", "search", "a"), vec![]);
        for heard in [None, Some(listening("")), Some(Speech::Thinking), Some(Speech::Preparing("首次自动下载".into()))] {
            k.press(Key::Speak);
            heard.map(|h| k.on_speech(h));
            assert!(k.patience().is_some());
            assert_eq!(k.out_of_patience(), [ImeCommand::StopListening { cancel: true }]);
            assert!(matches!(k.stage(), Some(Stage::Failed(_))) && k.patience().is_none());
            // What was still on its way changes nothing.
            k.on_speech(listening("晚了"));
            assert!(matches!(k.stage(), Some(Stage::Failed(_))));
        }
        k.press(Key::Speak);
        k.on_speech(listening("a"));
        assert_eq!(k.press(Key::Hide), [ImeCommand::StopListening { cancel: true }]);
        k.press(Key::Speak);
        assert_eq!(k.press(Key::Type), [ImeCommand::StopListening { cancel: true }]);
        assert_eq!(k.stage(), None);
        // An older app would hang up, and a password is not spoken aloud.
        let mut old = Keyboard::new(TextEditor { hears: false, ..editor("text", "search", "a") }, vec![]);
        assert!(!old.view().can_speak && old.press(Key::Speak).is_empty());
        assert!(!Keyboard::new(editor("password", "done", "a"), vec![]).view().can_speak);
    }
}
