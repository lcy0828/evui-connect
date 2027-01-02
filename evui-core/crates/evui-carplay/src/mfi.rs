//! Dual-source MFi 3.0 Authenticator with local P-256 cryptographic self-verification:
//! 1. Tesla onboard Apple Auth 3.0 I²C hardware coprocessor (`/dev/i2c-2` slave `0x10`, AMD MP2).
//!    Uses separate-phase register select + read retry and paged 128-byte certificate reads (`0x31..0x35`).
//! 2. Offline P-256 ECDSA PKCS#8 (`identity.pk8` DER or PEM + `certificate.p7b`) software fallback.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use p256::ecdsa::{
    Signature, SigningKey, VerifyingKey,
    signature::{Signer, hazmat::PrehashVerifier},
};
use p256::pkcs8::DecodePrivateKey;
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const TESLA_MFI_I2C_DEV: &str = "/dev/i2c-2";
pub const TESLA_MFI_I2C_ADDR: u16 = 0x10;

// Apple Auth 3.0 Coprocessor Register Map (HomeKit ADK HAPMFiHWAuth+Types.h)
const REG_DEVICE_VERSION: u8 = 0x00;
const REG_PROTOCOL_MAJOR: u8 = 0x02;
const REG_ERROR_CODE: u8 = 0x05;
const REG_AUTH_CONTROL_STATUS: u8 = 0x10;
const REG_SIGNATURE_DATA_LEN: u8 = 0x11;
const REG_SIGNATURE_DATA: u8 = 0x12;
const REG_CHALLENGE_DATA: u8 = 0x21;
const REG_CERT_DATA_LEN: u8 = 0x30;
const REG_CERT_DATA_PAGE0: u8 = 0x31;
const REG_SELF_TEST_STATUS: u8 = 0x40;

#[derive(Debug, Error)]
pub enum MfiError {
    #[error("MFi hardware chip unavailable: {0}")]
    HardwareUnavailable(String),
    #[error("MFi identity file error: {0}")]
    IdentityInvalid(String),
    #[error("MFi challenge signing failed: {0}")]
    SigningFailed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MfiSourceKind {
    OnboardHardwareChip,
    SoftwarePkcs8File,
}

impl MfiSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnboardHardwareChip => "chip",
            Self::SoftwarePkcs8File => "files",
        }
    }
}

pub trait MfiAuthenticator: Send + Sync {
    fn source_kind(&self) -> MfiSourceKind;
    fn certificate_der(&self) -> Result<Vec<u8>, MfiError>;
    /// Sign a 32-byte SHA-256 digest (used by both iAP2 `0xAA02` and AirPlay `/auth-setup`).
    fn sign_digest(&self, digest_32: &[u8]) -> Result<Vec<u8>, MfiError>;

    /// Backwards-compatible alias for `sign_digest`.
    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
        self.sign_digest(challenge)
    }
}

/// Software P-256 ECDSA MFi v3 authenticator backed by `identity.pk8` + `certificate.p7b`.
pub struct SoftwareP256Mfi {
    signing_key: SigningKey,
    certificate: Vec<u8>,
}

impl SoftwareP256Mfi {
    pub fn from_bytes(pk8_bytes: &[u8], cert_bytes: &[u8]) -> Result<Self, MfiError> {
        let cert_der = decode_cert_der_or_pem(cert_bytes)?;
        if cert_der.is_empty() || cert_der.len() > 16 * 1024 {
            return Err(MfiError::IdentityInvalid("certificate length out of bounds".into()));
        }
        let signing_key = if let Ok(pem) = std::str::from_utf8(pk8_bytes)
            && pem.contains("-----BEGIN")
        {
            SigningKey::from_pkcs8_pem(pem)
                .map_err(|e| MfiError::IdentityInvalid(format!("invalid P-256 PKCS#8 PEM: {e}")))?
        } else {
            SigningKey::from_pkcs8_der(pk8_bytes)
                .map_err(|e| MfiError::IdentityInvalid(format!("invalid P-256 PKCS#8 DER: {e}")))?
        };
        Ok(Self {
            signing_key,
            certificate: cert_der,
        })
    }

    pub fn from_dir(dir: &Path) -> Result<Self, MfiError> {
        let key = std::fs::read(dir.join("identity.pk8"))
            .map_err(|e| MfiError::IdentityInvalid(format!("read identity.pk8: {e}")))?;
        let cert = std::fs::read(dir.join("certificate.p7b"))
            .map_err(|e| MfiError::IdentityInvalid(format!("read certificate.p7b: {e}")))?;
        Self::from_bytes(&key, &cert)
    }

    pub fn certificate_sha256_hex(&self) -> String {
        let digest = Sha256::digest(&self.certificate);
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl MfiAuthenticator for SoftwareP256Mfi {
    fn source_kind(&self) -> MfiSourceKind {
        MfiSourceKind::SoftwarePkcs8File
    }

    fn certificate_der(&self) -> Result<Vec<u8>, MfiError> {
        Ok(self.certificate.clone())
    }

    fn sign_digest(&self, digest: &[u8]) -> Result<Vec<u8>, MfiError> {
        use p256::ecdsa::signature::hazmat::PrehashSigner;
        if digest.is_empty() {
            return Err(MfiError::SigningFailed("empty challenge".into()));
        }
        let sig: Signature = if digest.len() == 32 {
            self.signing_key
                .sign_prehash(digest)
                .map_err(|e| MfiError::SigningFailed(e.to_string()))?
        } else {
            self.signing_key.sign(digest)
        };
        Ok(sig.to_bytes().to_vec())
    }
}

/// Extract all P-256 uncompressed public keys (65 bytes `04 || X || Y`) from a DER X.509 or multi-cert PKCS#7 (`.p7b`) blob.
/// Matches every ASN.1 SubjectPublicKeyInfo sequence containing OID `1.2.840.10045.3.1.7` (`prime256v1`).
pub fn extract_p256_pubkeys_from_cert(cert_der: &[u8]) -> Vec<VerifyingKey> {
    const OID_PRIME256V1: [u8; 10] = [0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
    let mut keys = Vec::new();
    let mut pos = 0;
    while pos + OID_PRIME256V1.len() + 70 <= cert_der.len() {
        let Some(rel) = cert_der[pos..].windows(OID_PRIME256V1.len()).position(|w| w == OID_PRIME256V1) else {
            break;
        };
        let after_oid = pos + rel + OID_PRIME256V1.len();
        // BIT STRING header `03 42 00 04 <64 bytes>` follows immediately (or after AlgorithmIdentifier closing).
        let search_end = (after_oid + 8).min(cert_der.len());
        let mut advanced = after_oid;
        for i in after_oid..search_end {
            if i + 68 <= cert_der.len()
                && cert_der[i] == 0x03
                && cert_der[i + 1] == 0x42
                && cert_der[i + 2] == 0x00
                && cert_der[i + 3] == 0x04
                && let Ok(vk) = VerifyingKey::from_sec1_bytes(&cert_der[i + 3..i + 68])
            {
                keys.push(vk);
                advanced = i + 68;
                break;
            }
        }
        pos = advanced;
    }
    keys
}

/// Extract the first P-256 uncompressed public key from a DER X.509 or PKCS#7 blob.
pub fn extract_p256_pubkey_from_cert(cert_der: &[u8]) -> Option<VerifyingKey> {
    extract_p256_pubkeys_from_cert(cert_der).into_iter().next()
}

/// Locally verify that an MFi authenticator holds the private key matching at least one P-256 certificate
/// in its DER / PKCS#7 (`.p7b`) chain (real `.p7b` bundles frequently place CA certs before the leaf cert).
pub fn verify_mfi_identity(auth: &dyn MfiAuthenticator) -> Result<(), MfiError> {
    let cert = auth.certificate_der()?;
    if cert.is_empty() || cert.len() > 16 * 1024 {
        return Err(MfiError::IdentityInvalid("certificate length invalid".into()));
    }
    let keys = extract_p256_pubkeys_from_cert(&cert);
    if keys.is_empty() {
        return Err(MfiError::IdentityInvalid("no P-256 SubjectPublicKeyInfo found in certificate".into()));
    }
    let mut digest = [0u8; 32];
    getrandom::getrandom(&mut digest).map_err(|_| MfiError::SigningFailed("csprng unavailable".into()))?;
    let raw_sig = auth.sign_digest(&digest)?;
    let sig = Signature::from_slice(&raw_sig)
        .map_err(|e| MfiError::SigningFailed(format!("invalid 64-byte raw ECDSA signature: {e}")))?;
    for vk in &keys {
        if vk.verify_prehash(&digest, &sig).is_ok() {
            return Ok(());
        }
    }
    Err(MfiError::IdentityInvalid(
        "certificate/key mismatch: private key did not match any P-256 certificate in chain".into(),
    ))
}

/// Short grouped uppercase SHA-256 fingerprint (first 6 bytes, e.g. `A3F1·8C02·9E4B`) for UI display.
pub fn certificate_sha256_short(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    format!(
        "{:02X}{:02X}·{:02X}{:02X}·{:02X}{:02X}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

/// Accept either raw DER (`.p7b`/`.cer`/`.der`) or a PEM-armored certificate/PKCS#7 blob.
fn decode_cert_der_or_pem(raw: &[u8]) -> Result<Vec<u8>, MfiError> {
    if raw.is_empty() || raw.len() > 32 * 1024 {
        return Err(MfiError::IdentityInvalid("certificate length out of bounds".into()));
    }
    if let Ok(text) = std::str::from_utf8(raw)
        && text.contains("-----BEGIN")
    {
        let mut b64 = Vec::with_capacity(raw.len());
        let mut in_block = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("-----BEGIN ") {
                in_block = true;
                continue;
            }
            if trimmed.starts_with("-----END ") {
                break;
            }
            if in_block {
                b64.extend_from_slice(trimmed.as_bytes());
            }
        }
        return decode_base64_std(&b64)
            .ok_or_else(|| MfiError::IdentityInvalid("invalid PEM base64 in certificate".into()));
    }
    Ok(raw.to_vec())
}

fn decode_base64_std(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &ch in input {
        if ch.is_ascii_whitespace() {
            continue;
        }
        if ch == b'=' {
            break;
        }
        let val = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Probe and cryptographically verify the Tesla onboard MFi 3.0 hardware chip (`/dev/i2c-2@0x10`).
pub fn probe_onboard_mfi() -> Option<Arc<dyn MfiAuthenticator>> {
    match TeslaHardwareMfiChip::probe_default() {
        Ok(chip) => match verify_mfi_identity(&chip) {
            Ok(()) => {
                tracing::info!(
                    cert_bytes = chip.cached_cert.len(),
                    "MFi source=chip (/dev/i2c-2@0x10) verified locally"
                );
                Some(Arc::new(chip))
            }
            Err(e) => {
                tracing::warn!("onboard MFi chip self-test failed: {e}");
                None
            }
        },
        Err(e) => {
            tracing::debug!("onboard MFi chip unavailable: {e}");
            None
        }
    }
}

/// Load and cryptographically verify software `identity.pk8` + `certificate.p7b` from the first valid directory.
pub fn load_software_mfi(search_dirs: &[PathBuf]) -> Option<Arc<dyn MfiAuthenticator>> {
    for dir in search_dirs {
        match SoftwareP256Mfi::from_dir(dir) {
            Ok(sw) => match verify_mfi_identity(&sw) {
                Ok(()) => {
                    tracing::info!(
                        dir = %dir.display(),
                        cert_bytes = sw.certificate.len(),
                        "MFi source=files verified locally"
                    );
                    return Some(Arc::new(sw));
                }
                Err(e) => tracing::warn!(dir = %dir.display(), "software MFi files failed self-test: {e}"),
            },
            Err(_) => {}
        }
    }
    None
}

/// Try Tesla onboard MFi 3.0 chip first, then software `identity.pk8` + `certificate.p7b` directories.
pub fn select_mfi_identity(search_dirs: &[PathBuf]) -> Option<Arc<dyn MfiAuthenticator>> {
    probe_onboard_mfi().or_else(|| load_software_mfi(search_dirs))
}

/// Serialized Linux `/dev/i2c-2@0x10` onboard MFi 3.0 coprocessor driver for Tesla INFOZ (AMD MP2).
pub struct TeslaHardwareMfiChip {
    #[cfg(target_os = "linux")]
    file: Mutex<std::fs::File>,
    #[cfg(not(target_os = "linux"))]
    _guard: Mutex<()>,
    cached_cert: Vec<u8>,
}

impl TeslaHardwareMfiChip {
    pub fn probe_default() -> Result<Self, MfiError> {
        #[cfg(target_os = "linux")]
        {
            let vendor = std::fs::read_to_string("/sys/class/dmi/id/sys_vendor").unwrap_or_default();
            let adapter = std::fs::read_to_string("/sys/bus/i2c/devices/i2c-2/name").unwrap_or_default();
            if vendor.trim() != "Tesla" || adapter.trim() != "AMD MP2 i2c bus 0" {
                return Err(MfiError::HardwareUnavailable(format!(
                    "not Tesla AMD MP2 bus (vendor={:?}, adapter={:?})",
                    vendor.trim(),
                    adapter.trim()
                )));
            }
        }
        Self::probe_path(TESLA_MFI_I2C_DEV)
    }

    #[cfg(target_os = "linux")]
    pub fn probe_path(dev_path: &str) -> Result<Self, MfiError> {
        use std::fs::OpenOptions;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        use std::time::{Duration, Instant};

        const I2C_SLAVE: libc::Ioctl = 0x0703 as libc::Ioctl;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(dev_path)
            .map_err(|e| MfiError::HardwareUnavailable(format!("open {dev_path}: {e}")))?;
        let fd = file.as_raw_fd();
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(MfiError::HardwareUnavailable(format!("{dev_path} busy (locked)")));
        }
        if unsafe { libc::ioctl(fd, I2C_SLAVE, libc::c_ulong::from(TESLA_MFI_I2C_ADDR)) } < 0 {
            return Err(MfiError::HardwareUnavailable("ioctl I2C_SLAVE 0x10 failed".into()));
        }

        // Apple Auth 3.0 chip enters low-power sleep when idle; give the initial wake-up read up to 600 ms.
        let wake_deadline = Instant::now() + Duration::from_millis(600);
        let init_deadline = Instant::now() + Duration::from_millis(2000);
        let mut dev_ver = [0u8; 1];
        i2c_get_reg(fd, REG_DEVICE_VERSION, &mut dev_ver, wake_deadline)?;
        if dev_ver[0] != 0x07 {
            return Err(MfiError::HardwareUnavailable(format!("unexpected MFi device version 0x{:02x}", dev_ver[0])));
        }
        let mut proto_major = [0u8; 1];
        i2c_get_reg(fd, REG_PROTOCOL_MAJOR, &mut proto_major, init_deadline)?;
        if proto_major[0] != 3 {
            return Err(MfiError::HardwareUnavailable(format!("unexpected MFi protocol major {}", proto_major[0])));
        }
        let mut self_test = [0u8; 1];
        i2c_get_reg(fd, REG_SELF_TEST_STATUS, &mut self_test, init_deadline)?;
        if (self_test[0] & 0xC0) != 0xC0 {
            return Err(MfiError::HardwareUnavailable(format!("MFi self-test failed: 0x{:02x}", self_test[0])));
        }
        let mut err_code = [0u8; 1];
        let _ = i2c_get_reg(fd, REG_ERROR_CODE, &mut err_code, init_deadline);

        let mut len_be = [0u8; 2];
        i2c_get_reg(fd, REG_CERT_DATA_LEN, &mut len_be, init_deadline)?;
        let cert_len = u16::from_be_bytes(len_be) as usize;
        if cert_len == 0 || cert_len > 5 * 128 {
            return Err(MfiError::HardwareUnavailable(format!("invalid onboard cert length {cert_len}")));
        }

        // Apple Auth 3.0 stores certificate across 128-byte pages starting at 0x31..=0x35.
        let mut cert = vec![0u8; cert_len];
        let mut pos = 0usize;
        while pos < cert_len {
            let page_reg = REG_CERT_DATA_PAGE0 + (pos / 128) as u8;
            let chunk = (cert_len - pos).min(128);
            i2c_get_reg(fd, page_reg, &mut cert[pos..pos + chunk], init_deadline)?;
            pos += chunk;
        }
        i2c_get_reg(fd, REG_ERROR_CODE, &mut err_code, init_deadline)?;
        if err_code[0] != 0 {
            return Err(MfiError::HardwareUnavailable(format!("MFi error code 0x{:02x} after cert read", err_code[0])));
        }

        Ok(Self {
            file: Mutex::new(file),
            cached_cert: cert,
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn probe_path(dev_path: &str) -> Result<Self, MfiError> {
        let _ = (
            REG_DEVICE_VERSION,
            REG_PROTOCOL_MAJOR,
            REG_ERROR_CODE,
            REG_AUTH_CONTROL_STATUS,
            REG_SIGNATURE_DATA_LEN,
            REG_SIGNATURE_DATA,
            REG_CHALLENGE_DATA,
            REG_CERT_DATA_LEN,
            REG_CERT_DATA_PAGE0,
            REG_SELF_TEST_STATUS,
        );
        Err(MfiError::HardwareUnavailable(format!(
            "{dev_path} I²C coprocessor is only available on Tesla Linux target"
        )))
    }
}

#[cfg(target_os = "linux")]
fn retry_i2c_phase<F: FnMut() -> bool>(deadline: std::time::Instant, mut op: F) -> Result<(), MfiError> {
    while std::time::Instant::now() < deadline {
        if op() {
            return Ok(());
        }
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if !matches!(
            err,
            libc::EINTR | libc::EIO | libc::EREMOTEIO | libc::EAGAIN | libc::ENXIO | libc::ETIMEDOUT
        ) {
            return Err(MfiError::HardwareUnavailable(format!("I²C errno {err}")));
        }
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    Err(MfiError::HardwareUnavailable("I²C operation timed out".into()))
}

#[cfg(target_os = "linux")]
fn i2c_send(fd: i32, bytes: &[u8], deadline: std::time::Instant) -> Result<(), MfiError> {
    retry_i2c_phase(deadline, || {
        unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) == bytes.len() as isize }
    })
}

/// Separate-phase register select + read retry required by AMD MP2 I²C controller.
#[cfg(target_os = "linux")]
fn i2c_get_reg(fd: i32, reg: u8, out: &mut [u8], deadline: std::time::Instant) -> Result<(), MfiError> {
    i2c_send(fd, &[reg], deadline)?;
    retry_i2c_phase(deadline, || {
        unsafe { libc::read(fd, out.as_mut_ptr().cast(), out.len()) == out.len() as isize }
    })
}

impl MfiAuthenticator for TeslaHardwareMfiChip {
    fn source_kind(&self) -> MfiSourceKind {
        MfiSourceKind::OnboardHardwareChip
    }

    fn certificate_der(&self) -> Result<Vec<u8>, MfiError> {
        Ok(self.cached_cert.clone())
    }

    #[cfg(target_os = "linux")]
    fn sign_digest(&self, digest: &[u8]) -> Result<Vec<u8>, MfiError> {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};

        if digest.len() != 32 {
            return Err(MfiError::SigningFailed(format!("MFi 3.0 requires 32-byte digest, got {}", digest.len())));
        }
        let guard = self.file.lock().unwrap();
        let fd = guard.as_raw_fd();
        let deadline = Instant::now() + Duration::from_millis(1500);

        let mut err_code = [0u8; 1];
        i2c_get_reg(fd, REG_ERROR_CODE, &mut err_code, deadline)
            .map_err(|e| MfiError::SigningFailed(e.to_string()))?;

        let mut challenge_cmd = [0u8; 33];
        challenge_cmd[0] = REG_CHALLENGE_DATA;
        challenge_cmd[1..33].copy_from_slice(digest);
        i2c_send(fd, &challenge_cmd, deadline).map_err(|e| MfiError::SigningFailed(e.to_string()))?;
        i2c_send(fd, &[REG_AUTH_CONTROL_STATUS, 0x01], deadline)
            .map_err(|e| MfiError::SigningFailed(e.to_string()))?;

        let mut status = [0u8; 1];
        loop {
            std::thread::sleep(Duration::from_millis(10));
            if Instant::now() >= deadline {
                return Err(MfiError::SigningFailed("MFi chip signature timed out".into()));
            }
            i2c_get_reg(fd, REG_AUTH_CONTROL_STATUS, &mut status, deadline)
                .map_err(|e| MfiError::SigningFailed(e.to_string()))?;
            if status[0] != 0 && status[0] != 1 {
                break;
            }
        }
        if status[0] != 0x10 {
            return Err(MfiError::SigningFailed(format!("MFi chip status 0x{:02x}", status[0])));
        }

        let mut sig_len_be = [0u8; 2];
        i2c_get_reg(fd, REG_SIGNATURE_DATA_LEN, &mut sig_len_be, deadline)
            .map_err(|e| MfiError::SigningFailed(e.to_string()))?;
        let sig_len = u16::from_be_bytes(sig_len_be) as usize;
        if sig_len != 64 {
            return Err(MfiError::SigningFailed(format!("unexpected MFi signature length {sig_len}")));
        }

        let mut sig = vec![0u8; 64];
        i2c_get_reg(fd, REG_SIGNATURE_DATA, &mut sig, deadline)
            .map_err(|e| MfiError::SigningFailed(e.to_string()))?;
        i2c_get_reg(fd, REG_ERROR_CODE, &mut err_code, deadline)
            .map_err(|e| MfiError::SigningFailed(e.to_string()))?;
        if err_code[0] != 0 {
            return Err(MfiError::SigningFailed(format!("MFi error code 0x{:02x} after sign", err_code[0])));
        }
        Ok(sig)
    }

    #[cfg(not(target_os = "linux"))]
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, MfiError> {
        let _ = &self._guard;
        Err(MfiError::SigningFailed("non-Linux host".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::pkcs8::EncodePrivateKey;

    /// Build a minimal synthetic DER blob containing prime256v1 OID + uncompressed SEC1 public key BIT STRING.
    fn synthetic_cert_for(sk: &SigningKey) -> Vec<u8> {
        let vk_point = sk.verifying_key().to_encoded_point(false);
        let mut der = Vec::new();
        der.extend_from_slice(&[0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01]);
        der.extend_from_slice(&[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]);
        der.extend_from_slice(&[0x03, 0x42, 0x00]);
        der.extend_from_slice(vk_point.as_bytes());
        der
    }

    #[test]
    fn software_mfi_self_test_verifies_matching_key_and_rejects_mismatch() {
        let sk1 = SigningKey::from_bytes(&[0x11u8; 32].into()).unwrap();
        let sk2 = SigningKey::from_bytes(&[0x22u8; 32].into()).unwrap();
        let pk8_der = sk1.to_pkcs8_der().unwrap();
        let cert1 = synthetic_cert_for(&sk1);
        let cert2 = synthetic_cert_for(&sk2);

        let good = SoftwareP256Mfi::from_bytes(pk8_der.as_bytes(), &cert1).unwrap();
        verify_mfi_identity(&good).expect("matching key/cert must pass self-test");

        let bad = SoftwareP256Mfi::from_bytes(pk8_der.as_bytes(), &cert2).unwrap();
        assert!(verify_mfi_identity(&bad).is_err(), "mismatched key/cert must fail self-test");

        // Multi-certificate PKCS#7 chain with CA cert placed BEFORE the matching leaf cert must pass!
        let mut chain = cert2.clone();
        chain.extend_from_slice(&cert1);
        let chained = SoftwareP256Mfi::from_bytes(pk8_der.as_bytes(), &chain).unwrap();
        verify_mfi_identity(&chained).expect("multi-cert .p7b chain with CA first must pass self-test");

        // Also accept PEM-armored certificate blobs transparently.
        let b64_alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut pem_body = String::new();
        for chunk in cert1.chunks(3) {
            let b0 = chunk[0];
            let b1 = *chunk.get(1).unwrap_or(&0);
            let b2 = *chunk.get(2).unwrap_or(&0);
            pem_body.push(b64_alphabet[(b0 >> 2) as usize] as char);
            pem_body.push(b64_alphabet[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
            pem_body.push(if chunk.len() > 1 { b64_alphabet[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char } else { '=' });
            pem_body.push(if chunk.len() > 2 { b64_alphabet[(b2 & 0x3f) as usize] as char } else { '=' });
        }
        let pem_cert = format!("-----BEGIN CERTIFICATE-----\n{pem_body}\n-----END CERTIFICATE-----\n");
        let good_pem = SoftwareP256Mfi::from_bytes(pk8_der.as_bytes(), pem_cert.as_bytes()).unwrap();
        verify_mfi_identity(&good_pem).expect("PEM certificate must decode and verify");
        assert_eq!(certificate_sha256_short(&cert1).chars().count(), 14);
    }
}
