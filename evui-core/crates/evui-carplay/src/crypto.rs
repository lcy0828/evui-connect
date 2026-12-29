//! Pure-Rust cryptographic primitives for Wireless CarPlay (AirPlay 2 / HAP):
//! - Ed25519 persistent accessory identity (`AccessoryIdentity` with stable `device_id` + `pi` UUID)
//! - Curve25519 ECDH key agreement (`x25519-dalek`)
//! - Pure-Rust SHA-1 (for AirPlay `/auth-setup` AES-128-CTR key/IV derivation)
//! - HKDF-SHA512 key derivation
//! - RFC 5054 3072-bit SRP-6a server (`Srp6aServer`, SHA-512, `"Pair-Setup:3939"`) for `/pair-setup`
//! - ChaCha20-Poly1305 AEAD (both 96-bit IETF nonce and 64-bit LE counter nonce)
//! - Bidirectional HAP `HapControlCipher` (supports both `Control-Salt` and `Events-Salt`)
//! - HAP AirPlay screen (`type=110`) and audio (`type=100/101/102`) ChaCha20-Poly1305 AEAD decryptors.

use std::path::Path;

use aes::Aes128;
use bytes::{BufMut, Bytes, BytesMut};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, KeyInit, Nonce, Tag,
    aead::AeadInPlace,
};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use thiserror::Error;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519Secret};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("OS CSPRNG error")]
    Rng,
    #[error("AEAD authentication failed")]
    AeadAuthFailed,
    #[error("invalid public key or signature length")]
    InvalidKeyMaterial,
    #[error("Ed25519 signature verification failed")]
    SignatureInvalid,
    #[error("I/O error persisting accessory identity: {0}")]
    Io(#[from] std::io::Error),
}

pub fn random_bytes<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut buf = [0u8; N];
    getrandom::getrandom(&mut buf).map_err(|_| CryptoError::Rng)?;
    Ok(buf)
}

/// Pure-Rust FIPS 180-4 SHA-1 (used strictly by Apple AirPlay `/auth-setup` AES-KEY/AES-IV KDF).
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// Apply AES-128-CTR in place (used by AirPlay `/auth-setup` to encrypt the MFi signature).
pub fn aes128_ctr_apply(key: &[u8; 16], iv: &[u8; 16], data: &mut [u8]) {
    let mut cipher = Aes128Ctr::new_from_slices(key, iv).expect("16-byte AES-128-CTR key/IV");
    cipher.apply_keystream(data);
}

fn generate_uuid_v4() -> Result<String, CryptoError> {
    let mut b = random_bytes::<16>()?;
    b[6] = (b[6] & 0x0F) | 0x40;
    b[8] = (b[8] & 0x3F) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

fn generate_synthetic_mac() -> Result<String, CryptoError> {
    let mut b = random_bytes::<6>()?;
    b[0] = (b[0] | 0x02) & 0xFE; // locally administered unicast
    Ok(format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    ))
}

#[derive(Serialize, Deserialize)]
struct IdentityMeta {
    pi: String,
    device_id: String,
}

/// Persistent Ed25519 long-term identity for the CarPlay headunit (`pk`, `pi`, and `deviceID`).
#[derive(Clone)]
pub struct AccessoryIdentity {
    signing_key: SigningKey,
    /// HAP pairing identifier (`pi` UUID), used in `/info`, Bonjour TXT, `/pair-setup`, and `/pair-verify`.
    pub accessory_id: String,
    /// Persistent synthetic MAC identifier (`AA:BB:CC:DD:EE:FF`) advertised as `deviceID` / `deviceid`.
    pub device_id: String,
}

impl AccessoryIdentity {
    pub fn generate(accessory_id: impl Into<String>) -> Result<Self, CryptoError> {
        let seed = random_bytes::<32>()?;
        let id = accessory_id.into();
        let device_id = if looks_like_mac(&id) {
            id.to_ascii_uppercase()
        } else {
            generate_synthetic_mac()?
        };
        Ok(Self {
            signing_key: SigningKey::from_bytes(&seed),
            accessory_id: id,
            device_id,
        })
    }

    pub fn load_or_create(path: &Path, fallback_device_id: impl Into<String>) -> Result<Self, CryptoError> {
        let fallback_dev = fallback_device_id.into();
        let meta_path = path.with_extension("meta.json");

        let signing_key = if let Ok(raw) = std::fs::read(path)
            && raw.len() == 32
        {
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&raw);
            SigningKey::from_bytes(&seed)
        } else {
            let seed = random_bytes::<32>()?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, seed)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
            SigningKey::from_bytes(&seed)
        };

        let meta = std::fs::read(&meta_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<IdentityMeta>(&raw).ok())
            .filter(|m| !m.pi.is_empty() && looks_like_mac(&m.device_id));

        let meta = match meta {
            Some(m) => m,
            None => {
                let device_id = if looks_like_mac(&fallback_dev) {
                    fallback_dev.to_ascii_uppercase()
                } else {
                    generate_synthetic_mac()?
                };
                let created = IdentityMeta {
                    pi: generate_uuid_v4()?,
                    device_id,
                };
                if let Some(parent) = meta_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if let Ok(bytes) = serde_json::to_vec_pretty(&created) {
                    let _ = std::fs::write(&meta_path, bytes);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o600));
                    }
                }
                created
            }
        };

        Ok(Self {
            signing_key,
            accessory_id: meta.pi,
            device_id: meta.device_id,
        })
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    pub fn public_key_hex(&self) -> String {
        self.public_key_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        let sig: Signature = self.signing_key.sign(message);
        sig.to_bytes()
    }
}

fn looks_like_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn verify_ed25519(pubkey: &[u8], message: &[u8], signature: &[u8]) -> Result<(), CryptoError> {
    let pk_arr: [u8; 32] = pubkey.try_into().map_err(|_| CryptoError::InvalidKeyMaterial)?;
    let sig_arr: [u8; 64] = signature.try_into().map_err(|_| CryptoError::InvalidKeyMaterial)?;
    let vk = VerifyingKey::from_bytes(&pk_arr).map_err(|_| CryptoError::InvalidKeyMaterial)?;
    let sig = Signature::from_bytes(&sig_arr);
    vk.verify(message, &sig).map_err(|_| CryptoError::SignatureInvalid)
}

pub struct EphemeralX25519 {
    secret: X25519Secret,
    pub public: [u8; 32],
}

impl EphemeralX25519 {
    pub fn generate() -> Result<Self, CryptoError> {
        let seed = random_bytes::<32>()?;
        let secret = X25519Secret::from(seed);
        let public = X25519PublicKey::from(&secret).to_bytes();
        Ok(Self { secret, public })
    }

    pub fn diffie_hellman(&self, peer_pub: &[u8]) -> Result<[u8; 32], CryptoError> {
        let arr: [u8; 32] = peer_pub.try_into().map_err(|_| CryptoError::InvalidKeyMaterial)?;
        let peer = X25519PublicKey::from(arr);
        Ok(self.secret.diffie_hellman(&peer).to_bytes())
    }
}

pub fn hkdf_sha512(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let hk = Hkdf::<Sha512>::new(Some(salt), ikm);
    let mut okm = [0u8; 32];
    hk.expand(info, &mut okm).expect("32-byte HKDF-SHA512 output always valid");
    okm
}

pub fn sha512(data: &[u8]) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(data);
    h.finalize().into()
}

/// RFC 5054 3072-bit SRP-6a server (group 15, g = 5, SHA-512, `"Pair-Setup:3939"`).
pub struct Srp6aServer {
    n: BigUint,
    g: BigUint,
    v: BigUint,
    b: BigUint,
    pub salt: [u8; 16],
    pub public_b: [u8; 384],
}

const SRP_N_HEX: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74",
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437",
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05",
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB",
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF695581718",
    "3995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33",
    "A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7",
    "ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864",
    "D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E2",
    "08E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
);

pub fn srp_n_bytes() -> [u8; 384] {
    let mut out = [0u8; 384];
    let hex = SRP_N_HEX.as_bytes();
    for i in 0..384 {
        let hi = hex_nibble(hex[i * 2]);
        let lo = hex_nibble(hex[i * 2 + 1]);
        out[i] = (hi << 4) | lo;
    }
    out
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'A'..=b'F' => b - b'A' + 10,
        b'a'..=b'f' => b - b'a' + 10,
        _ => 0,
    }
}

pub fn pad384(v: &BigUint) -> [u8; 384] {
    let raw = v.to_bytes_be();
    let mut out = [0u8; 384];
    let take = raw.len().min(384);
    out[384 - take..].copy_from_slice(&raw[raw.len() - take..]);
    out
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

impl Srp6aServer {
    pub fn new() -> Result<Self, CryptoError> {
        let salt = random_bytes::<16>()?;
        let b_bytes = random_bytes::<32>()?;
        Ok(Self::from_params(salt, b_bytes))
    }

    pub fn from_params(salt: [u8; 16], b_bytes: [u8; 32]) -> Self {
        let n_bytes = srp_n_bytes();
        let n = BigUint::from_bytes_be(&n_bytes);
        let g = BigUint::from(5u32);

        // k = SHA512(N || pad384(g))
        let mut kh = Sha512::new();
        kh.update(&n_bytes);
        kh.update(pad384(&g));
        let k = BigUint::from_bytes_be(&kh.finalize());

        // x = SHA512(salt || SHA512("Pair-Setup:3939"))
        let inner = sha512(b"Pair-Setup:3939");
        let mut xh = Sha512::new();
        xh.update(salt);
        xh.update(inner);
        let x = BigUint::from_bytes_be(&xh.finalize());

        let v = g.modpow(&x, &n);
        let b = BigUint::from_bytes_be(&b_bytes);

        // B = (k*v + g^b) mod N
        let gb = g.modpow(&b, &n);
        let kv = (&k * &v) % &n;
        let big_b = (kv + gb) % &n;
        let public_b = pad384(&big_b);

        Self {
            n,
            g,
            v,
            b,
            salt,
            public_b,
        }
    }

    /// Verify controller public key `A` (384 B) and proof `M1` (64 B), returning `(K, M2)`.
    pub fn verify(&self, client_a: &[u8], client_m1: &[u8]) -> Option<([u8; 64], [u8; 64])> {
        if client_a.len() != 384 || client_m1.len() != 64 {
            return None;
        }
        let a = BigUint::from_bytes_be(client_a);
        if (&a % &self.n) == BigUint::ZERO {
            return None;
        }

        // u = SHA512(pad384(A) || pad384(B))
        let mut uh = Sha512::new();
        uh.update(client_a);
        uh.update(self.public_b);
        let u = BigUint::from_bytes_be(&uh.finalize());

        // S = (A * v^u)^b mod N
        let vu = self.v.modpow(&u, &self.n);
        let base = (&a * vu) % &self.n;
        let s = base.modpow(&self.b, &self.n);

        // K = SHA512(minimal(S))
        let k_hash = sha512(&s.to_bytes_be());

        // M1 = SHA512((SHA512(N) ^ SHA512(g)) || SHA512("Pair-Setup") || salt || pad(A) || pad(B) || K)
        let hash_n = sha512(&self.n.to_bytes_be());
        let hash_g = sha512(&self.g.to_bytes_be());
        let mut hash_xor = [0u8; 64];
        for i in 0..64 {
            hash_xor[i] = hash_n[i] ^ hash_g[i];
        }
        let h_user = sha512(b"Pair-Setup");
        let mut eh = Sha512::new();
        eh.update(hash_xor);
        eh.update(h_user);
        eh.update(self.salt);
        eh.update(client_a);
        eh.update(self.public_b);
        eh.update(k_hash);
        let expected_m1: [u8; 64] = eh.finalize().into();

        if !ct_eq(&expected_m1, client_m1) {
            return None;
        }

        // M2 = SHA512(pad(A) || M1 || K)
        let mut m2h = Sha512::new();
        m2h.update(client_a);
        m2h.update(client_m1);
        m2h.update(k_hash);
        let m2: [u8; 64] = m2h.finalize().into();

        Some((k_hash, m2))
    }
}

/// Encrypt with ChaCha20-Poly1305 using an 8-byte ASCII/counter nonce padded with 4 leading zero bytes (`[0,0,0,0, n0..n8]`).
#[allow(deprecated)]
pub fn chacha20_poly1305_seal_64(
    key: &[u8; 32],
    nonce8: &[u8; 8],
    aad: &[u8],
    plaintext: &[u8],
) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce12 = [0u8; 12];
    nonce12[4..12].copy_from_slice(nonce8);
    let mut buffer = plaintext.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&nonce12), aad, &mut buffer)
        .expect("ChaCha20-Poly1305 encrypt");
    buffer.extend_from_slice(&tag);
    buffer
}

#[allow(deprecated)]
pub fn chacha20_poly1305_open_64(
    key: &[u8; 32],
    nonce8: &[u8; 8],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if ciphertext_and_tag.len() < 16 {
        return Err(CryptoError::AeadAuthFailed);
    }
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce12 = [0u8; 12];
    nonce12[4..12].copy_from_slice(nonce8);
    let split = ciphertext_and_tag.len() - 16;
    let mut buf = ciphertext_and_tag[..split].to_vec();
    let tag = Tag::from_slice(&ciphertext_and_tag[split..]);
    cipher
        .decrypt_in_place_detached(Nonce::from_slice(&nonce12), aad, &mut buf, tag)
        .map_err(|_| CryptoError::AeadAuthFailed)?;
    Ok(buf)
}

/// HAP / AirPlay framed stream cipher (`[block_len:u16_le] || ciphertext || [tag:16]`, max block 1024 B).
pub struct HapControlCipher {
    encrypt_key: [u8; 32],
    decrypt_key: [u8; 32],
    encrypt_seq: u64,
    decrypt_seq: u64,
    rx_buf: BytesMut,
}

impl HapControlCipher {
    /// Control channel (`:7000` RTSP) keys for Accessory side.
    pub fn from_shared_secret(shared_secret: &[u8; 32]) -> Self {
        Self::from_salted_keys(
            shared_secret,
            b"Control-Salt",
            b"Control-Read-Encryption-Key",
            b"Control-Write-Encryption-Key",
        )
    }

    /// Reverse Event channel (`eventPort`) keys for Accessory side.
    /// Accessory writes with `Events-Write-Encryption-Key` and reads with `Events-Read-Encryption-Key`.
    pub fn for_event_channel(shared_secret: &[u8; 32]) -> Self {
        Self::from_salted_keys(
            shared_secret,
            b"Events-Salt",
            b"Events-Write-Encryption-Key",
            b"Events-Read-Encryption-Key",
        )
    }

    /// Construct the symmetric peer (iOS Controller) cipher for testing.
    pub fn from_shared_secret_as_controller(shared_secret: &[u8; 32]) -> Self {
        Self::from_salted_keys(
            shared_secret,
            b"Control-Salt",
            b"Control-Write-Encryption-Key",
            b"Control-Read-Encryption-Key",
        )
    }

    /// Controller side of the reverse Event channel for loopback testing.
    pub fn for_event_channel_as_controller(shared_secret: &[u8; 32]) -> Self {
        Self::from_salted_keys(
            shared_secret,
            b"Events-Salt",
            b"Events-Read-Encryption-Key",
            b"Events-Write-Encryption-Key",
        )
    }

    fn from_salted_keys(
        shared_secret: &[u8; 32],
        salt: &[u8],
        encrypt_info: &[u8],
        decrypt_info: &[u8],
    ) -> Self {
        let encrypt_key = hkdf_sha512(shared_secret, salt, encrypt_info);
        let decrypt_key = hkdf_sha512(shared_secret, salt, decrypt_info);
        Self {
            encrypt_key,
            decrypt_key,
            encrypt_seq: 0,
            decrypt_seq: 0,
            rx_buf: BytesMut::with_capacity(4096),
        }
    }

    pub fn encrypt_bytes(&mut self, plaintext: &[u8]) -> Bytes {
        let mut out = BytesMut::with_capacity(plaintext.len() + 32 * ((plaintext.len() / 1024) + 1));
        for chunk in plaintext.chunks(1024) {
            let len_le = (chunk.len() as u16).to_le_bytes();
            let nonce8 = self.encrypt_seq.to_le_bytes();
            self.encrypt_seq += 1;
            let sealed = chacha20_poly1305_seal_64(&self.encrypt_key, &nonce8, &len_le, chunk);
            out.put_slice(&len_le);
            out.put_slice(&sealed);
        }
        out.freeze()
    }

    pub fn feed_ciphertext(&mut self, incoming: &[u8]) -> Result<Bytes, CryptoError> {
        self.rx_buf.extend_from_slice(incoming);
        let mut plain = BytesMut::new();
        while self.rx_buf.len() >= 2 {
            let block_len = u16::from_le_bytes([self.rx_buf[0], self.rx_buf[1]]) as usize;
            if block_len > 1024 {
                return Err(CryptoError::AeadAuthFailed);
            }
            let frame_total = 2 + block_len + 16;
            if self.rx_buf.len() < frame_total {
                break;
            }
            let frame = self.rx_buf.split_to(frame_total);
            let aad = &frame[0..2];
            let nonce8 = self.decrypt_seq.to_le_bytes();
            self.decrypt_seq += 1;
            let opened = chacha20_poly1305_open_64(&self.decrypt_key, &nonce8, aad, &frame[2..])?;
            plain.extend_from_slice(&opened);
        }
        Ok(plain.freeze())
    }
}

/// AirPlay CarPlay Screen Stream (`type=110`) ChaCha20-Poly1305 AEAD decryptor.
///
/// Key derivation (HAP AirPlay 2):
/// `key = HKDF-SHA512(shared_secret, "DataStream-Salt" + decimal(streamConnectionID), "DataStream-Output-Encryption-Key", 32)`
/// Each `opcode == 0` frame uses a 64-bit little-endian monotonic counter nonce (`[0,0,0,0, counter_le]`)
/// and the 128-byte packet header as AAD.
pub struct AirPlayScreenDecryptor {
    key: [u8; 32],
    counter: u64,
}

impl AirPlayScreenDecryptor {
    pub fn new(shared_secret: &[u8; 32], stream_connection_id: u64) -> Self {
        let salt = format!("DataStream-Salt{stream_connection_id}");
        let key = hkdf_sha512(
            shared_secret,
            salt.as_bytes(),
            b"DataStream-Output-Encryption-Key",
        );
        Self { key, counter: 0 }
    }

    pub fn decrypt_frame(&mut self, header_128: &[u8], ciphertext_and_tag: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let nonce8 = self.counter.to_le_bytes();
        let plain = chacha20_poly1305_open_64(&self.key, &nonce8, header_128, ciphertext_and_tag)?;
        self.counter = self.counter.wrapping_add(1);
        Ok(plain)
    }

    /// Encrypt a screen frame (controller side) for end-to-end loopback tests.
    pub fn encrypt_frame(&mut self, header_128: &[u8], plaintext: &[u8]) -> Vec<u8> {
        let nonce8 = self.counter.to_le_bytes();
        self.counter = self.counter.wrapping_add(1);
        chacha20_poly1305_seal_64(&self.key, &nonce8, header_128, plaintext)
    }
}

/// AirPlay CarPlay Audio Stream (`type=100/101/102/103`) RTP ChaCha20-Poly1305 AEAD decryptor.
#[derive(Clone)]
pub struct AirPlayAudioDecryptor {
    key: [u8; 32],
}

impl AirPlayAudioDecryptor {
    pub fn new(shared_secret: &[u8; 32], stream_connection_id: u64) -> Self {
        let salt = format!("DataStream-Salt{stream_connection_id}");
        let key = hkdf_sha512(
            shared_secret,
            salt.as_bytes(),
            b"DataStream-Output-Encryption-Key",
        );
        Self { key }
    }

    /// Decrypt one UDP RTP datagram `[12B RTP header][ciphertext][16B tag][8B nonce]`.
    pub fn decrypt_rtp(&self, datagram: &[u8]) -> Result<(u16, u32, Vec<u8>), CryptoError> {
        if datagram.len() < 12 + 16 + 8 {
            return Err(CryptoError::AeadAuthFailed);
        }
        let seq = u16::from_be_bytes([datagram[2], datagram[3]]);
        let sample = u32::from_be_bytes([datagram[4], datagram[5], datagram[6], datagram[7]]);
        let aad = &datagram[4..12];
        let nonce8: [u8; 8] = datagram[datagram.len() - 8..].try_into().unwrap();
        let ct = &datagram[12..datagram.len() - 8];
        let plain = chacha20_poly1305_open_64(&self.key, &nonce8, aad, ct)?;
        Ok((seq, sample, plain))
    }

    /// Decrypt one TCP buffered audio packet (`type=102/103`, after stripping the 2-byte BE length prefix).
    ///
    /// Accepts `[12B RTP header][ciphertext][16B Poly1305 tag][8B nonce]`, trying both standard CarPlay
    /// AAD (`&packet[4..12]`) and full-header AirPlay 2 buffered AAD (`&packet[0..12]`).
    pub fn decrypt_buffered_packet(&self, packet: &[u8]) -> Result<(u16, u32, Vec<u8>), CryptoError> {
        if packet.len() < 12 + 16 + 8 {
            return Err(CryptoError::AeadAuthFailed);
        }
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let sample = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let nonce8: [u8; 8] = packet[packet.len() - 8..].try_into().unwrap();
        let ct = &packet[12..packet.len() - 8];
        if let Ok(plain) = chacha20_poly1305_open_64(&self.key, &nonce8, &packet[4..12], ct) {
            return Ok((seq, sample, plain));
        }
        let plain = chacha20_poly1305_open_64(&self.key, &nonce8, &packet[0..12], ct)?;
        Ok((seq, sample, plain))
    }

    /// Encrypt one TCP buffered audio frame prefixed with its 2-byte big-endian total length (`2 + pkt.len()`).
    pub fn encrypt_buffered_frame(
        &self,
        seq: u16,
        sample: u32,
        ssrc: u32,
        nonce8: [u8; 8],
        plaintext: &[u8],
        full_header_aad: bool,
    ) -> Vec<u8> {
        let mut hdr = [0u8; 12];
        hdr[0] = 0x80;
        hdr[1] = 0x67; // PT=103 buffered audio
        hdr[2..4].copy_from_slice(&seq.to_be_bytes());
        hdr[4..8].copy_from_slice(&sample.to_be_bytes());
        hdr[8..12].copy_from_slice(&ssrc.to_be_bytes());
        let aad = if full_header_aad { &hdr[0..12] } else { &hdr[4..12] };
        let sealed = chacha20_poly1305_seal_64(&self.key, &nonce8, aad, plaintext);
        let total_len = (2 + 12 + sealed.len() + 8) as u16;
        let mut out = Vec::with_capacity(usize::from(total_len));
        out.extend_from_slice(&total_len.to_be_bytes());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&sealed);
        out.extend_from_slice(&nonce8);
        out
    }

    pub fn encrypt_rtp(&self, seq: u16, sample: u32, ssrc: u32, nonce8: [u8; 8], plaintext: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 12];
        hdr[0] = 0x80;
        hdr[1] = 0x60;
        hdr[2..4].copy_from_slice(&seq.to_be_bytes());
        hdr[4..8].copy_from_slice(&sample.to_be_bytes());
        hdr[8..12].copy_from_slice(&ssrc.to_be_bytes());
        let sealed = chacha20_poly1305_seal_64(&self.key, &nonce8, &hdr[4..12], plaintext);
        let mut out = Vec::with_capacity(12 + sealed.len() + 8);
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&sealed);
        out.extend_from_slice(&nonce8);
        out
    }
}

/// AirPlay CarPlay Microphone Uplink (`type=100`, `input=true`, car -> iPhone) RTP AEAD encryptor.
///
/// Key derivation:
/// `key = HKDF-SHA512(shared_secret, "DataStream-Salt" + decimal(streamConnectionID), "DataStream-Input-Encryption-Key", 32)`
pub struct AirPlayAudioEncryptor {
    key: [u8; 32],
    seq: u16,
    sample_ts: u32,
    ssrc: u32,
    counter: u64,
}

impl AirPlayAudioEncryptor {
    pub fn new(shared_secret: &[u8; 32], stream_connection_id: u64) -> Self {
        let salt = format!("DataStream-Salt{stream_connection_id}");
        let key = hkdf_sha512(
            shared_secret,
            salt.as_bytes(),
            b"DataStream-Input-Encryption-Key",
        );
        let seed = random_bytes::<12>().unwrap_or([0x5A; 12]);
        let ssrc = u32::from_le_bytes([seed[0], seed[1], seed[2], seed[3]]);
        let counter = u64::from_le_bytes([
            seed[4], seed[5], seed[6], seed[7], seed[8], seed[9], seed[10], seed[11],
        ]);
        Self { key, seq: 0, sample_ts: 0, ssrc, counter }
    }

    /// Encrypt one microphone frame (Opus or big-endian LPCM) into `[12B RTP][ciphertext+tag][8B nonce]`.
    pub fn encrypt_frame(&mut self, samples: u32, payload: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 12];
        hdr[0] = 0x80;
        hdr[1] = 0x60;
        hdr[2..4].copy_from_slice(&self.seq.to_be_bytes());
        hdr[4..8].copy_from_slice(&self.sample_ts.to_be_bytes());
        hdr[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        let nonce8 = self.counter.to_le_bytes();
        self.seq = self.seq.wrapping_add(1);
        self.sample_ts = self.sample_ts.wrapping_add(samples);
        self.counter = self.counter.wrapping_add(1);
        let sealed = chacha20_poly1305_seal_64(&self.key, &nonce8, &hdr[4..12], payload);
        let mut out = Vec::with_capacity(12 + sealed.len() + 8);
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&sealed);
        out.extend_from_slice(&nonce8);
        out
    }

    #[cfg(test)]
    pub fn decrypt_for_test(&self, datagram: &[u8]) -> Result<(u16, u32, Vec<u8>), CryptoError> {
        if datagram.len() < 12 + 16 + 8 {
            return Err(CryptoError::AeadAuthFailed);
        }
        let seq = u16::from_be_bytes([datagram[2], datagram[3]]);
        let sample = u32::from_be_bytes([datagram[4], datagram[5], datagram[6], datagram[7]]);
        let aad = &datagram[4..12];
        let nonce8: [u8; 8] = datagram[datagram.len() - 8..].try_into().unwrap();
        let ct = &datagram[12..datagram.len() - 8];
        let plain = chacha20_poly1305_open_64(&self.key, &nonce8, aad, ct)?;
        Ok((seq, sample, plain))
    }
}

/// Bidirectional ChaCha20-Poly1305 framed cipher for CarPlay `type=130` encrypted TCP data streams
/// (e.g. iAP2 Vehicle Status & Motion projection tunnel).
pub struct HapDataStreamCipher {
    read_key: [u8; 32],
    write_key: [u8; 32],
    read_nonce: u64,
    write_nonce: u64,
    rx_buf: BytesMut,
}

impl HapDataStreamCipher {
    /// Accessory side: phone->car uses `Output-Encryption-Key`, car->phone uses `Input-Encryption-Key`.
    pub fn for_accessory(shared_secret: &[u8; 32], seed: u64) -> Self {
        let salt = format!("DataStream-Salt{seed}");
        let read_key = hkdf_sha512(shared_secret, salt.as_bytes(), b"DataStream-Output-Encryption-Key");
        let write_key = hkdf_sha512(shared_secret, salt.as_bytes(), b"DataStream-Input-Encryption-Key");
        Self { read_key, write_key, read_nonce: 0, write_nonce: 0, rx_buf: BytesMut::with_capacity(4096) }
    }

    #[cfg(test)]
    pub fn for_controller(shared_secret: &[u8; 32], seed: u64) -> Self {
        let salt = format!("DataStream-Salt{seed}");
        let write_key = hkdf_sha512(shared_secret, salt.as_bytes(), b"DataStream-Output-Encryption-Key");
        let read_key = hkdf_sha512(shared_secret, salt.as_bytes(), b"DataStream-Input-Encryption-Key");
        Self { read_key, write_key, read_nonce: 0, write_nonce: 0, rx_buf: BytesMut::with_capacity(4096) }
    }

    pub fn encrypt_bytes(&mut self, plaintext: &[u8]) -> Bytes {
        let mut out = BytesMut::with_capacity(plaintext.len() + 32);
        for chunk in plaintext.chunks(1024) {
            let aad = (chunk.len() as u16).to_le_bytes();
            let nonce8 = self.write_nonce.to_le_bytes();
            self.write_nonce = self.write_nonce.wrapping_add(1);
            let sealed = chacha20_poly1305_seal_64(&self.write_key, &nonce8, &aad, chunk);
            out.put_slice(&aad);
            out.put_slice(&sealed);
        }
        out.freeze()
    }

    pub fn feed_ciphertext(&mut self, data: &[u8]) -> Result<Bytes, CryptoError> {
        self.rx_buf.extend_from_slice(data);
        let mut out = BytesMut::new();
        loop {
            if self.rx_buf.len() < 2 {
                break;
            }
            let block_len = u16::from_le_bytes([self.rx_buf[0], self.rx_buf[1]]) as usize;
            let total = 2 + block_len + 16;
            if self.rx_buf.len() < total {
                break;
            }
            let aad = [self.rx_buf[0], self.rx_buf[1]];
            let frame = self.rx_buf.split_to(total);
            let nonce8 = self.read_nonce.to_le_bytes();
            self.read_nonce = self.read_nonce.wrapping_add(1);
            let plain = chacha20_poly1305_open_64(&self.read_key, &nonce8, &aad, &frame[2..])?;
            out.extend_from_slice(&plain);
        }
        Ok(out.freeze())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_fips_test_vector() {
        assert_eq!(
            sha1(b"abc"),
            [
                0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e,
                0x25, 0x71, 0x78, 0x50, 0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d,
            ]
        );
    }

    #[test]
    fn hap_control_and_event_ciphers_roundtrip() {
        let secret = [0x42u8; 32];
        let mut acc_ctrl = HapControlCipher::from_shared_secret(&secret);
        let mut peer_ctrl = HapControlCipher::from_shared_secret_as_controller(&secret);

        let msg = vec![0x7Au8; 2500];
        let wire = peer_ctrl.encrypt_bytes(&msg);
        assert!(acc_ctrl.feed_ciphertext(&wire[..700]).unwrap().is_empty());
        assert_eq!(&acc_ctrl.feed_ciphertext(&wire[700..]).unwrap()[..], &msg[..]);

        let mut acc_ev = HapControlCipher::for_event_channel(&secret);
        let mut peer_ev = HapControlCipher::for_event_channel_as_controller(&secret);
        let ev_wire = acc_ev.encrypt_bytes(b"POST /command RTSP/1.0\r\n\r\n");
        assert_eq!(&peer_ev.feed_ciphertext(&ev_wire).unwrap()[..], b"POST /command RTSP/1.0\r\n\r\n");
    }

    #[test]
    fn airplay_screen_and_audio_aead_roundtrip() {
        let secret = [0x99u8; 32];
        let mut enc = AirPlayScreenDecryptor::new(&secret, 123456789);
        let mut dec = AirPlayScreenDecryptor::new(&secret, 123456789);
        let hdr = [0x11u8; 128];
        let orig = b"Annex-B H.264 IDR slice payload 00 00 00 01 65".to_vec();
        let ct = enc.encrypt_frame(&hdr, &orig);
        assert_ne!(ct, orig);
        assert_eq!(dec.decrypt_frame(&hdr, &ct).unwrap(), orig);

        let audio = AirPlayAudioDecryptor::new(&secret, 555);
        let pkt = audio.encrypt_rtp(7, 48000, 0x1234_5678, [1, 2, 3, 4, 5, 6, 7, 8], b"aac-frame");
        let (seq, sample, plain) = audio.decrypt_rtp(&pkt).unwrap();
        assert_eq!((seq, sample, plain.as_slice()), (7, 48000, b"aac-frame".as_slice()));

        let mut mic = AirPlayAudioEncryptor::new(&secret, 777);
        let up1 = mic.encrypt_frame(480, b"opus-siri-1");
        let up2 = mic.encrypt_frame(480, b"opus-siri-2");
        assert_eq!(mic.decrypt_for_test(&up1).unwrap(), (0, 0, b"opus-siri-1".to_vec()));
        assert_eq!(mic.decrypt_for_test(&up2).unwrap(), (1, 480, b"opus-siri-2".to_vec()));

        let mut acc_t = HapDataStreamCipher::for_accessory(&secret, 9001);
        let mut ctl_t = HapDataStreamCipher::for_controller(&secret, 9001);
        let c2a = ctl_t.encrypt_bytes(b"hello-from-iphone");
        assert_eq!(&acc_t.feed_ciphertext(&c2a).unwrap()[..], b"hello-from-iphone");
        let a2c = acc_t.encrypt_bytes(b"hello-from-tesla");
        assert_eq!(&ctl_t.feed_ciphertext(&a2c).unwrap()[..], b"hello-from-tesla");
    }

    #[test]
    fn srp6a_server_verifies_matching_client() {
        let srv = Srp6aServer::new().unwrap();
        let n = BigUint::from_bytes_be(&srp_n_bytes());
        let g = BigUint::from(5u32);

        // Simulate controller SRP-6a with PIN "3939"
        let a_priv = BigUint::from_bytes_be(&[0x37u8; 32]);
        let a_pub = g.modpow(&a_priv, &n);
        let a_pad = pad384(&a_pub);

        let mut kh = Sha512::new();
        kh.update(srp_n_bytes());
        kh.update(pad384(&g));
        let k = BigUint::from_bytes_be(&kh.finalize());

        let inner = sha512(b"Pair-Setup:3939");
        let mut xh = Sha512::new();
        xh.update(srv.salt);
        xh.update(inner);
        let x = BigUint::from_bytes_be(&xh.finalize());

        let mut uh = Sha512::new();
        uh.update(a_pad);
        uh.update(srv.public_b);
        let u = BigUint::from_bytes_be(&uh.finalize());

        let b_pub = BigUint::from_bytes_be(&srv.public_b);
        let gx = g.modpow(&x, &n);
        let kgx = (&k * gx) % &n;
        let base = if b_pub >= kgx { &b_pub - &kgx } else { &b_pub + &n - &kgx };
        let exp = &a_priv + (&u * &x);
        let s = base.modpow(&exp, &n);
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
        m1h.update(srv.salt);
        m1h.update(a_pad);
        m1h.update(srv.public_b);
        m1h.update(k_client);
        let m1: [u8; 64] = m1h.finalize().into();

        let (k_srv, m2) = srv.verify(&a_pad, &m1).expect("SRP-6a must accept valid proof");
        assert_eq!(k_srv, k_client);
        assert_eq!(m2.len(), 64);
    }

    #[test]
    fn buffered_audio_decryptor_handles_both_carplay_and_full_header_aad() {
        let secret = [0x42u8; 32];
        let dec = AirPlayAudioDecryptor::new(&secret, 9001);
        let aac_payload = b"\x21\x10\x05\x20\xA4\x1B\xCC\xDD";

        for full_aad in [false, true] {
            let framed = dec.encrypt_buffered_frame(42, 48000, 0x11223344, [1, 2, 3, 4, 5, 6, 7, 8], aac_payload, full_aad);
            let total = u16::from_be_bytes([framed[0], framed[1]]) as usize;
            assert_eq!(total, framed.len());
            let (seq, sample, plain) = dec.decrypt_buffered_packet(&framed[2..]).unwrap();
            assert_eq!((seq, sample), (42, 48000));
            assert_eq!(plain, aac_payload);
        }
    }
}
