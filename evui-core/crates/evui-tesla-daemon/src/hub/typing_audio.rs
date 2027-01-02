//! On-screen keyboard / voice dictation state machine and cabin vs. Bluetooth audio silence monitoring.

use evui_media_bus::{HeadunitViewportLayout, LinkHealth, ProtocolKind, TextEditor};
use evui_proto::ImeCommand;
use tokio::time::Instant;

use crate::AudioRoutingPolicy;
use crate::keyboard::{Key, Keyboard, KeyboardView};
use crate::ui::{Silence, Switch};
use crate::vehicle::{Bluetooth, Sound, Source};

use super::{
    CLEARED_AFTER, Closing, DELETE_REPEATS_AFTER, DELETE_REPEATS_EVERY, EDITOR_GONE_AFTER, Hub,
    OTHER_SOURCE_SETTLES, Phase, SEARCH_DONE_AFTER, SILENCE_SETTLES, SILENCE_SHOWN,
    SWITCH_DONE_SHOWN,
};

impl Hub {
    pub(super) fn on_editor(&mut self, editor: Option<TextEditor>) {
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

    pub(super) fn typed(&mut self, key: Key, commands: Vec<ImeCommand>) {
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

    pub(super) fn watch_listening(&mut self) {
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

    pub(super) fn stop_listening(&mut self) {
        if let Some(k) = &mut self.keyboard {
            k.stop_listening().into_iter().for_each(|c| self.router.typing(c));
        }
        self.listening = None;
    }

    pub(super) fn on_typing_due(&mut self) {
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
    pub(super) fn lift_keys(&mut self) {
        self.delete_again = None;
        if let Some(k) = &mut self.keyboard {
            k.lift_all();
        }
    }

    pub(super) fn close_keyboard(&mut self) {
        self.stop_listening();
        self.keyboard = None;
        self.keyboard_closes = None;
        self.delete_again = None;
    }

    /// Only over the phone's picture: every other screen is the car's own and has nothing to type into.
    pub(super) fn keyboard_view(&self) -> Option<KeyboardView> {
        let playing = self.active.as_ref().is_some_and(|a| a.phase == Phase::Playing);
        self.keyboard.as_ref().filter(|_| playing && !self.minimized).map(Keyboard::view)
    }

    pub(super) fn bluetooth(&self) -> Bluetooth {
        self.cfg.car.borrow().as_ref().map_or(Bluetooth::Unknown, |r| r.bluetooth.clone())
    }

    /// To the phone whose picture is on the screen.
    pub(super) fn link(&self) -> LinkHealth {
        self.active
            .as_ref()
            .filter(|a| a.phase == Phase::Playing)
            .map_or(LinkHealth::Good, |a| a.link)
    }

    pub(super) fn sound(&self) -> Sound {
        self.cfg.car.borrow().as_ref().map_or_else(Sound::default, |r| r.sound)
    }

    pub(super) fn effective_audio_policy(&self) -> AudioRoutingPolicy {
        match self.store.cabin_audio() {
            Some(true) => AudioRoutingPolicy::CabinPipeWire,
            Some(false) => AudioRoutingPolicy::BluetoothSafe,
            None => self.cfg.audio_policy,
        }
    }

    /// Why the phone on the screen is not heard in the car, as far as that is certain.
    pub(super) fn silence(&self) -> Option<Silence> {
        let active = self.active.as_ref().filter(|a| a.phase == Phase::Playing)?;
        match active.phone.protocol {
            ProtocolKind::CarPlay | ProtocolKind::AndroidAuto | ProtocolKind::Evui | ProtocolKind::CarLife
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
    pub(super) fn watch_switch(&mut self) {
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

    pub(super) fn watch_silence(&mut self) {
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
        let seen = !self.minimized
            && self.link() != LinkHealth::Silent
            && self.switch.is_none()
            && !busy
            && self.vehicle.layout != HeadunitViewportLayout::Hidden;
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
}
