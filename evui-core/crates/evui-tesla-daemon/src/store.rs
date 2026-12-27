//! Per-car state that survives restarts: this receiver's identity, paired phones, and hotspot credentials.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const MAX_REMEMBERED_PHONES: usize = 16;
const MAX_SEARCHES: usize = 60;
/// The screen row for the grip and the tab until the driver moves one of them. Clear of the keyboard.
pub const TAB_Y: u16 = 484;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedPhone {
    pub device_id: String,
    pub name: String,
    pub token: String,
    pub last_connected_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredState {
    client_id: String,
    hotspot_ssid: String,
    hotspot_passphrase: String,
    phones: Vec<RememberedPhone>,
    prefers_split: bool,
    knows_controls: bool,
    knows_tab: bool,
    tab_y: Option<u16>,
    /// Phones whose driver knows that their sound is not in the car.
    silent_by_choice: Vec<String>,
    /// What was searched for, with the app it was searched in; most recent first.
    searches: Vec<(String, String)>,
    /// Persisted audio routing preference (`Some(true)` = CabinPipeWire, `Some(false)` = BluetoothSafe).
    cabin_audio: Option<bool>,
}

pub struct DeviceStore {
    path: PathBuf,
    state: StoredState,
}

impl DeviceStore {
    /// A missing or damaged file starts fresh: the worst outcome is confirming the connection on the phone again.
    pub fn open(data_dir: &Path) -> Self {
        let path = data_dir.join("receiver.json");
        let mut state = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|e| {
                tracing::warn!("{} is unreadable ({e}); starting with no paired phones", path.display());
                StoredState::default()
            }),
            Err(_) => StoredState::default(),
        };
        let mut changed = false;
        // The phone keys its trust list by this ID, so two cars must never share one.
        if state.client_id.len() < 32 {
            state.client_id = format!("evui-tesla-{}", random_chars(32, b"0123456789abcdef"));
            changed = true;
        }
        if state.hotspot_ssid.is_empty() {
            state.hotspot_ssid = format!("EVUI-{}", random_chars(4, b"ABCDEFGHJKLMNPQRSTUVWXYZ"));
            changed = true;
        }
        if state.hotspot_passphrase.len() < 8 {
            // Digits only: easy to read off the screen and type while standing by the car.
            state.hotspot_passphrase = random_chars(10, b"0123456789");
            changed = true;
        }
        let store = Self { path, state };
        if changed {
            store.save();
        }
        store
    }

    pub fn client_id(&self) -> &str {
        &self.state.client_id
    }

    pub fn hotspot(&self) -> (&str, &str) {
        (&self.state.hotspot_ssid, &self.state.hotspot_passphrase)
    }

    pub fn prefers_split(&self) -> bool {
        self.state.prefers_split
    }

    pub fn set_prefers_split(&mut self, split: bool) {
        if self.state.prefers_split != split {
            self.state.prefers_split = split;
            self.save();
        }
    }

    pub fn cabin_audio(&self) -> Option<bool> {
        self.state.cabin_audio
    }

    pub fn set_cabin_audio(&mut self, enabled: bool) {
        if self.state.cabin_audio != Some(enabled) {
            self.state.cabin_audio = Some(enabled);
            self.save();
        }
    }

    /// The driver has changed the window's size once and needs no explanation any more.
    pub fn knows_controls(&self) -> bool {
        self.state.knows_controls
    }

    pub fn set_knows_controls(&mut self) {
        if !self.state.knows_controls {
            self.state.knows_controls = true;
            self.save();
        }
    }

    /// The driver has opened or moved the tab once.
    pub fn knows_tab(&self) -> bool {
        self.state.knows_tab
    }

    pub fn set_knows_tab(&mut self) {
        if !self.state.knows_tab {
            self.state.knows_tab = true;
            self.save();
        }
    }

    /// Screen row the tab is centred on: a little above the middle, until the driver moves it out of the way.
    pub fn tab_y(&self) -> u16 {
        self.state.tab_y.unwrap_or(TAB_Y)
    }

    pub fn set_tab_y(&mut self, y: u16) {
        self.state.tab_y = Some(y);
        self.save();
    }

    /// The driver does not want to hear again that this phone's sound is not in the car.
    pub fn is_silent_by_choice(&self, device_id: &str) -> bool {
        self.state.silent_by_choice.iter().any(|id| id == device_id)
    }

    pub fn set_silent_by_choice(&mut self, device_id: &str) {
        if !self.is_silent_by_choice(device_id) {
            self.state.silent_by_choice.insert(0, device_id.to_owned());
            self.state.silent_by_choice.truncate(MAX_REMEMBERED_PHONES);
            self.save();
        }
    }

    /// What this app was searched for, most recent first.
    pub fn searches(&self, app: &str) -> Vec<String> {
        self.state.searches.iter().filter(|(a, _)| a == app).map(|(_, text)| text.clone()).take(4).collect()
    }

    pub fn add_search(&mut self, app: &str, text: &str) {
        let entry = (app.to_owned(), text.to_owned());
        self.state.searches.retain(|e| *e != entry);
        self.state.searches.insert(0, entry);
        self.state.searches.truncate(MAX_SEARCHES);
        self.save();
    }

    /// Most recently used first.
    pub fn phones(&self) -> &[RememberedPhone] {
        &self.state.phones
    }

    pub fn token_for(&self, device_id: &str) -> Option<&str> {
        self.state.phones.iter().find(|p| p.device_id == device_id).map(|p| p.token.as_str())
    }

    /// The phone rotates the token on every connection, so this must reach disk before the next one.
    pub fn remember(&mut self, phone: RememberedPhone) {
        self.state.phones.retain(|p| p.device_id != phone.device_id);
        self.state.phones.insert(0, phone);
        self.state.phones.truncate(MAX_REMEMBERED_PHONES);
        self.save();
    }

    pub fn forget(&mut self, device_id: &str) {
        self.state.phones.retain(|p| p.device_id != device_id);
        self.state.silent_by_choice.retain(|id| id != device_id);
        self.save();
    }

    fn save(&self) {
        if let Err(e) = self.try_save() {
            tracing::error!("cannot save {}: {e}", self.path.display());
        }
    }

    fn try_save(&self) -> std::io::Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut file = opts.open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(&self.state)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &self.path)
    }
}

fn random_chars(len: usize, alphabet: &[u8]) -> String {
    // Rejection sampling keeps every character equally likely.
    let limit = 256 - 256 % alphabet.len();
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 32];
    while out.len() < len {
        getrandom::getrandom(&mut buf).expect("operating system randomness");
        for b in buf {
            if usize::from(b) < limit && out.len() < len {
                out.push(alphabet[usize::from(b) % alphabet.len()] as char);
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("evui-{tag}-{}", random_chars(12, b"abcdef0123456789")));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_and_paired_phones_survive_a_restart() {
        let dir = scratch_dir("store");
        let mut a = DeviceStore::open(&dir);
        let id = a.client_id().to_owned();
        // `LocalPairingRegistry.validClientId`: [A-Za-z0-9_-]{32,64}
        assert!((32..=64).contains(&id.len()));
        assert!(id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        let phone = |id: &str, token: &str| RememberedPhone {
            device_id: id.into(),
            name: "小米 17".into(),
            token: token.into(),
            last_connected_ms: 1,
        };
        a.remember(phone("p1", "old"));
        a.remember(phone("p2", "x"));
        a.remember(phone("p1", "new"));

        let mut b = DeviceStore::open(&dir);
        assert_eq!(b.client_id(), id);
        assert_eq!(b.hotspot(), a.hotspot());
        assert_eq!(b.token_for("p1"), Some("new"));
        assert_eq!(b.phones().iter().map(|p| p.device_id.as_str()).collect::<Vec<_>>(), ["p1", "p2"]);
        b.forget("p1");
        assert_eq!(DeviceStore::open(&dir).token_for("p1"), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("receiver.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn each_car_gets_its_own_identity_and_hotspot_password() {
        let (d1, d2) = (scratch_dir("a"), scratch_dir("b"));
        let (a, b) = (DeviceStore::open(&d1), DeviceStore::open(&d2));
        assert_ne!(a.client_id(), b.client_id());
        assert_ne!(a.hotspot().1, b.hotspot().1);
        std::fs::remove_dir_all(d1).unwrap();
        std::fs::remove_dir_all(d2).unwrap();
    }
}
