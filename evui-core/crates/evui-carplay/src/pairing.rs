//! HAP / CarPlay `/pair-setup` (SRP-6a M1..M6) & `/pair-verify` (Curve25519 M1..M4)
//! plus persistent controller pairing store (`carplay_pairings.json`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::crypto::{
    AccessoryIdentity, CryptoError, EphemeralX25519, Srp6aServer, chacha20_poly1305_open_64,
    chacha20_poly1305_seal_64, hkdf_sha512, verify_ed25519,
};
use crate::tlv8::{decode_tlv8, encode_tlv8};

const TLV_IDENTIFIER: u8 = 0x01;
const TLV_SALT: u8 = 0x02;
const TLV_PUBLIC_KEY: u8 = 0x03;
const TLV_PROOF: u8 = 0x04;
const TLV_ENCRYPTED_DATA: u8 = 0x05;
const TLV_STATE: u8 = 0x06;
const TLV_ERROR: u8 = 0x07;
const TLV_SIGNATURE: u8 = 0x0A;

const ERR_AUTH: u8 = 0x02;

#[derive(Debug, Error)]
pub enum PairingError {
    #[error("TLV8 decode error: {0}")]
    Tlv(&'static str),
    #[error("missing required TLV tag 0x{0:02x}")]
    MissingTag(u8),
    #[error("unexpected pairing state {0}")]
    UnexpectedState(u8),
    #[error("cryptographic failure: {0}")]
    Crypto(#[from] CryptoError),
}

fn find_tlv<'a>(items: &'a [(u8, Vec<u8>)], tag: u8) -> Result<&'a [u8], PairingError> {
    items
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, v)| v.as_slice())
        .ok_or(PairingError::MissingTag(tag))
}

#[derive(Default, Serialize, Deserialize)]
struct StoredPairings {
    controllers: BTreeMap<String, String>,
}

/// Persistent map of paired iOS controller IDs -> 32-byte Ed25519 long-term public keys.
#[derive(Clone, Default)]
pub struct PairingStore {
    inner: Arc<Mutex<PairingStoreInner>>,
}

#[derive(Default)]
struct PairingStoreInner {
    path: Option<PathBuf>,
    controllers: BTreeMap<String, [u8; 32]>,
}

impl PairingStore {
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn open(path: PathBuf) -> Self {
        let mut controllers = BTreeMap::new();
        if let Ok(raw) = std::fs::read(&path)
            && let Ok(parsed) = serde_json::from_slice::<StoredPairings>(&raw)
        {
            for (id, hex_pk) in parsed.controllers {
                if let Some(pk) = decode_hex_32(&hex_pk) {
                    controllers.insert(id, pk);
                }
            }
        }
        Self {
            inner: Arc::new(Mutex::new(PairingStoreInner {
                path: Some(path),
                controllers,
            })),
        }
    }

    pub fn lookup(&self, controller_id: &str) -> Option<[u8; 32]> {
        self.inner.lock().unwrap().controllers.get(controller_id).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().controllers.is_empty()
    }

    pub fn count(&self) -> usize {
        self.inner.lock().unwrap().controllers.len()
    }

    fn persist_locked(inner: &PairingStoreInner) {
        let Some(path) = inner.path.as_ref() else {
            return;
        };
        let disk = StoredPairings {
            controllers: inner
                .controllers
                .iter()
                .map(|(k, v)| (k.clone(), encode_hex(v)))
                .collect(),
        };
        if let Some(parent) = Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&disk) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
                }
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    /// Remove all paired iOS controllers from memory and disk so a fresh `/pair-setup` can proceed cleanly.
    pub fn clear(&self) -> usize {
        let mut inner = self.inner.lock().unwrap();
        let removed = inner.controllers.len();
        inner.controllers.clear();
        Self::persist_locked(&inner);
        removed
    }

    pub fn save(&self, controller_id: String, ltpk: [u8; 32]) {
        let mut inner = self.inner.lock().unwrap();
        inner.controllers.insert(controller_id, ltpk);
        Self::persist_locked(&inner);
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// 6-step HAP `/pair-setup` state machine (SRP-6a M1..M4 + encrypted Ed25519 exchange M5..M6).
pub struct PairSetupState {
    identity: AccessoryIdentity,
    srp: Option<Srp6aServer>,
    session_key: Option<[u8; 64]>,
}

impl PairSetupState {
    pub fn new(identity: AccessoryIdentity) -> Self {
        Self {
            identity,
            srp: None,
            session_key: None,
        }
    }

    pub fn handle_pair_setup(&mut self, body: &[u8], store: &PairingStore) -> Result<Bytes, PairingError> {
        let items = decode_tlv8(body).map_err(PairingError::Tlv)?;
        let state = *find_tlv(&items, TLV_STATE)?
            .first()
            .ok_or(PairingError::MissingTag(TLV_STATE))?;

        match state {
            1 => {
                let srp = Srp6aServer::new()?;
                let resp = encode_tlv8(&[
                    (TLV_STATE, &[2]),
                    (TLV_PUBLIC_KEY, &srp.public_b),
                    (TLV_SALT, &srp.salt),
                ]);
                self.srp = Some(srp);
                self.session_key = None;
                Ok(resp)
            }
            3 => {
                let Some(srp) = self.srp.as_ref() else {
                    return Ok(encode_tlv8(&[(TLV_STATE, &[4]), (TLV_ERROR, &[ERR_AUTH])]));
                };
                let client_a = find_tlv(&items, TLV_PUBLIC_KEY)?;
                let client_m1 = find_tlv(&items, TLV_PROOF)?;
                let Some((k, m2)) = srp.verify(client_a, client_m1) else {
                    return Ok(encode_tlv8(&[(TLV_STATE, &[4]), (TLV_ERROR, &[ERR_AUTH])]));
                };
                self.session_key = Some(k);
                Ok(encode_tlv8(&[(TLV_STATE, &[4]), (TLV_PROOF, &m2)]))
            }
            5 => {
                let Some(session_key) = self.session_key else {
                    return Ok(encode_tlv8(&[(TLV_STATE, &[6]), (TLV_ERROR, &[ERR_AUTH])]));
                };
                let enc = find_tlv(&items, TLV_ENCRYPTED_DATA)?;
                let enc_key = hkdf_sha512(
                    &session_key,
                    b"Pair-Setup-Encrypt-Salt",
                    b"Pair-Setup-Encrypt-Info",
                );
                let Ok(sub_bytes) = chacha20_poly1305_open_64(&enc_key, b"PS-Msg05", &[], enc) else {
                    return Ok(encode_tlv8(&[(TLV_STATE, &[6]), (TLV_ERROR, &[ERR_AUTH])]));
                };
                let sub = decode_tlv8(&sub_bytes).map_err(PairingError::Tlv)?;
                let cid = find_tlv(&sub, TLV_IDENTIFIER)?;
                let ltpk_raw = find_tlv(&sub, TLV_PUBLIC_KEY)?;
                let csig = find_tlv(&sub, TLV_SIGNATURE)?;
                let Ok(ltpk): Result<[u8; 32], _> = ltpk_raw.try_into() else {
                    return Ok(encode_tlv8(&[(TLV_STATE, &[6]), (TLV_ERROR, &[ERR_AUTH])]));
                };

                let c_sign_key = hkdf_sha512(
                    &session_key,
                    b"Pair-Setup-Controller-Sign-Salt",
                    b"Pair-Setup-Controller-Sign-Info",
                );
                let mut sign_data = Vec::with_capacity(32 + cid.len() + 32);
                sign_data.extend_from_slice(&c_sign_key);
                sign_data.extend_from_slice(cid);
                sign_data.extend_from_slice(&ltpk);
                if verify_ed25519(&ltpk, &sign_data, csig).is_err() {
                    return Ok(encode_tlv8(&[(TLV_STATE, &[6]), (TLV_ERROR, &[ERR_AUTH])]));
                }

                let controller_id = String::from_utf8_lossy(cid).into_owned();
                store.save(controller_id, ltpk);

                // Accessory proof M6
                let a_sign_key = hkdf_sha512(
                    &session_key,
                    b"Pair-Setup-Accessory-Sign-Salt",
                    b"Pair-Setup-Accessory-Sign-Info",
                );
                let acc_id = self.identity.accessory_id.as_bytes();
                let acc_pub = self.identity.public_key_bytes();
                let mut a_data = Vec::with_capacity(32 + acc_id.len() + 32);
                a_data.extend_from_slice(&a_sign_key);
                a_data.extend_from_slice(acc_id);
                a_data.extend_from_slice(&acc_pub);
                let a_sig = self.identity.sign(&a_data);

                let sub_out = encode_tlv8(&[
                    (TLV_IDENTIFIER, acc_id),
                    (TLV_PUBLIC_KEY, &acc_pub),
                    (TLV_SIGNATURE, &a_sig),
                ]);
                let sealed = chacha20_poly1305_seal_64(&enc_key, b"PS-Msg06", &[], &sub_out);
                Ok(encode_tlv8(&[(TLV_STATE, &[6]), (TLV_ENCRYPTED_DATA, &sealed)]))
            }
            other => Err(PairingError::UnexpectedState(other)),
        }
    }
}

pub struct PairVerifyState {
    identity: AccessoryIdentity,
    pending: Option<PendingVerify>,
    completed_secret: Option<[u8; 32]>,
    verified_controller: Option<String>,
}

struct PendingVerify {
    client_ephemeral_pub: [u8; 32],
    server_ephemeral_pub: [u8; 32],
    shared_secret: [u8; 32],
    session_key: [u8; 32],
}

impl PairVerifyState {
    pub fn new(identity: AccessoryIdentity) -> Self {
        Self {
            identity,
            pending: None,
            completed_secret: None,
            verified_controller: None,
        }
    }

    pub fn take_completed_shared_secret(&mut self) -> Option<[u8; 32]> {
        self.completed_secret.take()
    }

    pub fn verified_controller(&self) -> Option<&str> {
        self.verified_controller.as_deref()
    }

    /// Process an incoming `/pair-verify` TLV8 request (`M1` or `M3`) and return the TLV8 response (`M2` or `M4`).
    /// When `require_known_controller` is true, M3 fails with TLV error `0x02` if the controller is not in `lookup`.
    pub fn handle_pair_verify(
        &mut self,
        body: &[u8],
        lookup_controller_ltpk: impl Fn(&str) -> Option<[u8; 32]>,
    ) -> Result<Bytes, PairingError> {
        self.handle_pair_verify_checked(body, false, lookup_controller_ltpk)
    }

    pub fn handle_pair_verify_checked(
        &mut self,
        body: &[u8],
        require_known_controller: bool,
        lookup_controller_ltpk: impl Fn(&str) -> Option<[u8; 32]>,
    ) -> Result<Bytes, PairingError> {
        let items = decode_tlv8(body).map_err(PairingError::Tlv)?;
        let state = *find_tlv(&items, TLV_STATE)?
            .first()
            .ok_or(PairingError::MissingTag(TLV_STATE))?;

        match state {
            1 => {
                let client_pub_raw = find_tlv(&items, TLV_PUBLIC_KEY)?;
                let client_pub: [u8; 32] = client_pub_raw
                    .try_into()
                    .map_err(|_| PairingError::Crypto(CryptoError::InvalidKeyMaterial))?;

                let server_eph = EphemeralX25519::generate()?;
                let shared_secret = server_eph.diffie_hellman(&client_pub)?;
                let session_key = hkdf_sha512(
                    &shared_secret,
                    b"Pair-Verify-Encrypt-Salt",
                    b"Pair-Verify-Encrypt-Info",
                );

                let mut acc_info = Vec::with_capacity(64 + self.identity.accessory_id.len());
                acc_info.extend_from_slice(&server_eph.public);
                acc_info.extend_from_slice(self.identity.accessory_id.as_bytes());
                acc_info.extend_from_slice(&client_pub);
                let signature = self.identity.sign(&acc_info);

                let sub_tlv = encode_tlv8(&[
                    (TLV_IDENTIFIER, self.identity.accessory_id.as_bytes()),
                    (TLV_SIGNATURE, &signature),
                ]);
                let encrypted = chacha20_poly1305_seal_64(&session_key, b"PV-Msg02", &[], &sub_tlv);

                self.pending = Some(PendingVerify {
                    client_ephemeral_pub: client_pub,
                    server_ephemeral_pub: server_eph.public,
                    shared_secret,
                    session_key,
                });

                Ok(encode_tlv8(&[
                    (TLV_STATE, &[2]),
                    (TLV_PUBLIC_KEY, &server_eph.public),
                    (TLV_ENCRYPTED_DATA, &encrypted),
                ]))
            }
            3 => {
                let Some(p) = self.pending.take() else {
                    return Ok(encode_tlv8(&[(TLV_STATE, &[4]), (TLV_ERROR, &[ERR_AUTH])]));
                };
                let enc = find_tlv(&items, TLV_ENCRYPTED_DATA)?;
                let Ok(decrypted) = chacha20_poly1305_open_64(&p.session_key, b"PV-Msg03", &[], enc) else {
                    return Ok(encode_tlv8(&[(TLV_STATE, &[4]), (TLV_ERROR, &[ERR_AUTH])]));
                };
                let sub_items = decode_tlv8(&decrypted).map_err(PairingError::Tlv)?;
                let ctrl_id_bytes = find_tlv(&sub_items, TLV_IDENTIFIER)?;
                let ctrl_id = std::str::from_utf8(ctrl_id_bytes).unwrap_or("");
                let ctrl_sig = find_tlv(&sub_items, TLV_SIGNATURE)?;

                match lookup_controller_ltpk(ctrl_id) {
                    Some(ctrl_ltpk) => {
                        let mut ios_info = Vec::with_capacity(64 + ctrl_id_bytes.len());
                        ios_info.extend_from_slice(&p.client_ephemeral_pub);
                        ios_info.extend_from_slice(ctrl_id_bytes);
                        ios_info.extend_from_slice(&p.server_ephemeral_pub);
                        if verify_ed25519(&ctrl_ltpk, &ios_info, ctrl_sig).is_err() {
                            return Ok(encode_tlv8(&[(TLV_STATE, &[4]), (TLV_ERROR, &[ERR_AUTH])]));
                        }
                    }
                    None if require_known_controller => {
                        return Ok(encode_tlv8(&[(TLV_STATE, &[4]), (TLV_ERROR, &[ERR_AUTH])]));
                    }
                    None => {}
                }

                self.completed_secret = Some(p.shared_secret);
                self.verified_controller = Some(ctrl_id.to_owned());
                Ok(encode_tlv8(&[(TLV_STATE, &[4])]))
            }
            other => Err(PairingError::UnexpectedState(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{pad384, sha512, srp_n_bytes};
    use num_bigint::BigUint;
    use sha2::{Digest, Sha512};

    #[test]
    fn pair_setup_m1_through_m6_persists_controller_and_enables_pair_verify() {
        let acc_id = AccessoryIdentity::generate("11111111-2222-4333-8444-555555555555").unwrap();
        let ctrl_id = AccessoryIdentity::generate("iPhone-Controller-UUID").unwrap();
        let store = PairingStore::in_memory();

        let mut setup = PairSetupState::new(acc_id.clone());
        let m2 = setup.handle_pair_setup(&encode_tlv8(&[(TLV_STATE, &[1])]), &store).unwrap();
        let m2_items = decode_tlv8(&m2).unwrap();
        assert_eq!(find_tlv(&m2_items, TLV_STATE).unwrap(), &[2]);
        let b_bytes = find_tlv(&m2_items, TLV_PUBLIC_KEY).unwrap();
        let salt = find_tlv(&m2_items, TLV_SALT).unwrap();

        // Client SRP-6a
        let n = BigUint::from_bytes_be(&srp_n_bytes());
        let g = BigUint::from(5u32);
        let a_priv = BigUint::from_bytes_be(&[0x55u8; 32]);
        let a_pad = pad384(&g.modpow(&a_priv, &n));
        let mut kh = Sha512::new();
        kh.update(srp_n_bytes());
        kh.update(pad384(&g));
        let k = BigUint::from_bytes_be(&kh.finalize());
        let mut xh = Sha512::new();
        xh.update(salt);
        xh.update(sha512(b"Pair-Setup:3939"));
        let x = BigUint::from_bytes_be(&xh.finalize());
        let mut uh = Sha512::new();
        uh.update(a_pad);
        uh.update(b_bytes);
        let u = BigUint::from_bytes_be(&uh.finalize());
        let b_pub = BigUint::from_bytes_be(b_bytes);
        let kgx = (&k * g.modpow(&x, &n)) % &n;
        let base = if b_pub >= kgx { &b_pub - &kgx } else { &b_pub + &n - &kgx };
        let s = base.modpow(&(&a_priv + &u * &x), &n);
        let k_client = sha512(&s.to_bytes_be());

        let hn = sha512(&n.to_bytes_be());
        let hg = sha512(&g.to_bytes_be());
        let mut hxor = [0u8; 64];
        for i in 0..64 {
            hxor[i] = hn[i] ^ hg[i];
        }
        let mut m1h = Sha512::new();
        m1h.update(hxor);
        m1h.update(sha512(b"Pair-Setup"));
        m1h.update(salt);
        m1h.update(a_pad);
        m1h.update(b_bytes);
        m1h.update(k_client);
        let m1: [u8; 64] = m1h.finalize().into();

        let m3 = encode_tlv8(&[(TLV_STATE, &[3]), (TLV_PUBLIC_KEY, &a_pad), (TLV_PROOF, &m1)]);
        let m4 = setup.handle_pair_setup(&m3, &store).unwrap();
        let m4_items = decode_tlv8(&m4).unwrap();
        assert_eq!(find_tlv(&m4_items, TLV_STATE).unwrap(), &[4]);
        assert!(find_tlv(&m4_items, TLV_ERROR).is_err());

        // M5: controller signs (c_sign_key || cid || ltpk)
        let enc_key = hkdf_sha512(&k_client, b"Pair-Setup-Encrypt-Salt", b"Pair-Setup-Encrypt-Info");
        let c_sign_key = hkdf_sha512(
            &k_client,
            b"Pair-Setup-Controller-Sign-Salt",
            b"Pair-Setup-Controller-Sign-Info",
        );
        let mut sign_data = Vec::new();
        sign_data.extend_from_slice(&c_sign_key);
        sign_data.extend_from_slice(ctrl_id.accessory_id.as_bytes());
        sign_data.extend_from_slice(&ctrl_id.public_key_bytes());
        let c_sig = ctrl_id.sign(&sign_data);
        let sub5 = encode_tlv8(&[
            (TLV_IDENTIFIER, ctrl_id.accessory_id.as_bytes()),
            (TLV_PUBLIC_KEY, &ctrl_id.public_key_bytes()),
            (TLV_SIGNATURE, &c_sig),
        ]);
        let enc5 = chacha20_poly1305_seal_64(&enc_key, b"PS-Msg05", &[], &sub5);
        let m6 = setup
            .handle_pair_setup(&encode_tlv8(&[(TLV_STATE, &[5]), (TLV_ENCRYPTED_DATA, &enc5)]), &store)
            .unwrap();
        let m6_items = decode_tlv8(&m6).unwrap();
        assert_eq!(find_tlv(&m6_items, TLV_STATE).unwrap(), &[6]);
        assert_eq!(store.lookup(&ctrl_id.accessory_id), Some(ctrl_id.public_key_bytes()));

        // Now pair-verify with require_known_controller=true must succeed!
        let mut verifier = PairVerifyState::new(acc_id);
        let client_eph = EphemeralX25519::generate().unwrap();
        let pv2 = verifier
            .handle_pair_verify_checked(
                &encode_tlv8(&[(TLV_STATE, &[1]), (TLV_PUBLIC_KEY, &client_eph.public)]),
                true,
                |id| store.lookup(id),
            )
            .unwrap();
        let pv2_items = decode_tlv8(&pv2).unwrap();
        let server_pub = find_tlv(&pv2_items, TLV_PUBLIC_KEY).unwrap();
        let shared = client_eph.diffie_hellman(server_pub).unwrap();
        let pv_key = hkdf_sha512(&shared, b"Pair-Verify-Encrypt-Salt", b"Pair-Verify-Encrypt-Info");
        let mut ios_info = Vec::new();
        ios_info.extend_from_slice(&client_eph.public);
        ios_info.extend_from_slice(ctrl_id.accessory_id.as_bytes());
        ios_info.extend_from_slice(server_pub);
        let pv_sub3 = encode_tlv8(&[
            (TLV_IDENTIFIER, ctrl_id.accessory_id.as_bytes()),
            (TLV_SIGNATURE, &ctrl_id.sign(&ios_info)),
        ]);
        let pv_enc3 = chacha20_poly1305_seal_64(&pv_key, b"PV-Msg03", &[], &pv_sub3);
        let pv4 = verifier
            .handle_pair_verify_checked(
                &encode_tlv8(&[(TLV_STATE, &[3]), (TLV_ENCRYPTED_DATA, &pv_enc3)]),
                true,
                |id| store.lookup(id),
            )
            .unwrap();
        let pv4_items = decode_tlv8(&pv4).unwrap();
        assert_eq!(find_tlv(&pv4_items, TLV_STATE).unwrap(), &[4]);
        assert!(find_tlv(&pv4_items, TLV_ERROR).is_err());
        assert_eq!(verifier.take_completed_shared_secret(), Some(shared));

        // Verify clear() removes both in-memory and persisted pairings cleanly
        assert_eq!(store.clear(), 1);
        assert!(store.is_empty());
        assert_eq!(store.lookup(&ctrl_id.accessory_id), None);
    }
}
