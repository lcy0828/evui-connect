//! Hot-reloadable CarPlay MFi authenticator manager combining Tesla's onboard Auth 3.0 chip
//! and user-imported software P-256 certificates (`identity.pk8` + `certificate.p7b`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use evui_carplay::mfi::{
    MfiAuthenticator, MfiError, SoftwareP256Mfi, certificate_sha256_short, load_software_mfi,
    probe_onboard_mfi, verify_mfi_identity,
};
use tokio::sync::watch;

use crate::store::MfiPolicy;

/// Staging filenames written by the Web settings UI via EvuiOS `files.write`.
pub const STAGED_KEY_FILENAME: &str = "mfi_upload_identity.pk8";
pub const STAGED_CERT_FILENAME: &str = "mfi_upload_certificate.p7b";
const MAX_UPLOAD_BYTES: u64 = 32 * 1024;
const USB_MOUNT_ROOTS: [&str; 4] = ["/mnt/usb", "/mnt/media", "/media", "/run/media"];
const KEY_CANDIDATE_NAMES: [&str; 2] = ["identity.pk8", "identity.pem"];
const CERT_CANDIDATE_NAMES: [&str; 4] = ["certificate.p7b", "certificate.cer", "certificate.der", "certificate.pem"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MfiStatusSummary {
    pub source: String,
    pub ready: bool,
    pub policy: MfiPolicy,
    pub chip_available: bool,
    pub custom_installed: bool,
    pub cert_bytes: usize,
    pub cert_sha256: Option<String>,
    pub notice: Option<String>,
    pub notice_error: bool,
}

impl Default for MfiStatusSummary {
    fn default() -> Self {
        Self {
            source: "none".to_owned(),
            ready: false,
            policy: MfiPolicy::Auto,
            chip_available: false,
            custom_installed: false,
            cert_bytes: 0,
            cert_sha256: None,
            notice: None,
            notice_error: false,
        }
    }
}

struct MfiState {
    policy: MfiPolicy,
    software: Option<Arc<dyn MfiAuthenticator>>,
    active: Option<Arc<dyn MfiAuthenticator>>,
    summary: MfiStatusSummary,
}

struct SharedMfiInner {
    hardware: Option<Arc<dyn MfiAuthenticator>>,
    managed_dir: PathBuf,
    search_dirs: Vec<PathBuf>,
    upload_dir: PathBuf,
    io_lock: Mutex<()>,
    state: RwLock<MfiState>,
    watch_tx: watch::Sender<MfiStatusSummary>,
}

/// Thread-safe, hot-reloadable CarPlay MFi identity provider shared across `Hub` and `carplay_bt`.
#[derive(Clone)]
pub struct SharedMfi(Arc<SharedMfiInner>);

impl SharedMfi {
    /// Probe the onboard Tesla hardware MFi chip once and load any persisted software MFi files.
    pub fn probe(
        managed_dir: PathBuf,
        search_dirs: Vec<PathBuf>,
        upload_dir: PathBuf,
        policy: MfiPolicy,
    ) -> Self {
        let hardware = probe_onboard_mfi();
        Self::from_parts(hardware, managed_dir, search_dirs, upload_dir, policy)
    }

    pub fn from_parts(
        hardware: Option<Arc<dyn MfiAuthenticator>>,
        managed_dir: PathBuf,
        search_dirs: Vec<PathBuf>,
        upload_dir: PathBuf,
        policy: MfiPolicy,
    ) -> Self {
        let software = load_software_mfi(&search_dirs);
        let (active, summary) = resolve(&hardware, &software, policy, None, false);
        let (watch_tx, _) = watch::channel(summary.clone());
        Self(Arc::new(SharedMfiInner {
            hardware,
            managed_dir,
            search_dirs,
            upload_dir,
            io_lock: Mutex::new(()),
            state: RwLock::new(MfiState {
                policy,
                software,
                active,
                summary,
            }),
            watch_tx,
        }))
    }

    pub fn current(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        self.0.state.read().expect("mfi state lock").active.clone()
    }

    pub fn status(&self) -> MfiStatusSummary {
        self.0.state.read().expect("mfi state lock").summary.clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<MfiStatusSummary> {
        self.0.watch_tx.subscribe()
    }

    /// Update source priority between onboard chip and imported software certificate immediately.
    pub fn set_policy(&self, policy: MfiPolicy) -> MfiStatusSummary {
        let mut st = self.0.state.write().expect("mfi state lock");
        st.policy = policy;
        let notice = match (policy, self.0.hardware.is_some(), st.software.is_some()) {
            (MfiPolicy::Auto, true, _) => Some("已切换为优先使用车载硬件 MFi 芯片".to_owned()),
            (MfiPolicy::CustomFirst, _, true) => Some("已切换为优先使用自定义 MFi 证书".to_owned()),
            (MfiPolicy::CustomFirst, true, false) => {
                Some("尚未导入自定义证书，当前继续使用车载硬件芯片".to_owned())
            }
            _ => None,
        };
        let (active, summary) = resolve(&self.0.hardware, &st.software, policy, notice, false);
        st.active = active;
        st.summary = summary.clone();
        drop(st);
        self.0.watch_tx.send_replace(summary.clone());
        summary
    }

    /// Record an informational or error feedback notice without modifying installed certificates.
    pub fn set_notice(&self, msg: impl Into<String>, is_error: bool) -> MfiStatusSummary {
        let mut st = self.0.state.write().expect("mfi state lock");
        let (active, summary) = resolve(&self.0.hardware, &st.software, st.policy, Some(msg.into()), is_error);
        st.active = active;
        st.summary = summary.clone();
        drop(st);
        self.0.watch_tx.send_replace(summary.clone());
        summary
    }

    /// Validate raw key + cert bytes (from Web upload, phone QR upload, or USB scan), persist atomically on
    /// success, and hot-reload the active MFi identity without restarting the daemon.
    pub fn import_bytes(&self, key_bytes: &[u8], cert_bytes: &[u8], via_label: &str) -> MfiStatusSummary {
        let _io_guard = self.0.io_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let result: Result<Arc<dyn MfiAuthenticator>, String> = (|| {
            if key_bytes.is_empty() || key_bytes.len() as u64 > MAX_UPLOAD_BYTES {
                return Err("私钥文件大小异常（需为 32 KB 以内的 P-256 PKCS#8 文件）".to_owned());
            }
            if cert_bytes.is_empty() || cert_bytes.len() as u64 > MAX_UPLOAD_BYTES {
                return Err("证书文件大小异常（需为 32 KB 以内的 .p7b / .cer / .pem 文件）".to_owned());
            }
            let sw = SoftwareP256Mfi::from_bytes(key_bytes, cert_bytes).map_err(friendly_mfi_error)?;
            verify_mfi_identity(&sw).map_err(friendly_mfi_error)?;
            let cert_der = sw.certificate_der().map_err(friendly_mfi_error)?;
            std::fs::create_dir_all(&self.0.managed_dir)
                .map_err(|e| format!("无法创建证书目录：{e}"))?;
            write_atomic(&self.0.managed_dir.join("identity.pk8"), key_bytes, 0o600)
                .map_err(|e| format!("保存私钥失败：{e}"))?;
            write_atomic(&self.0.managed_dir.join("certificate.p7b"), &cert_der, 0o644)
                .map_err(|e| format!("保存证书失败：{e}"))?;
            Ok(Arc::new(sw) as Arc<dyn MfiAuthenticator>)
        })();

        let mut st = self.0.state.write().expect("mfi state lock");
        match result {
            Ok(sw) => {
                st.software = Some(sw);
                let notice = if st.policy == MfiPolicy::Auto && self.0.hardware.is_some() {
                    format!(
                        "已通过{via_label}导入自定义证书并通过 P-256 校验（当前策略优先车载芯片，切到「优先自定义证书」可立即切换）"
                    )
                } else {
                    format!("已通过{via_label}导入自定义 MFi 证书，签名校验通过并立即生效")
                };
                let (active, summary) = resolve(&self.0.hardware, &st.software, st.policy, Some(notice), false);
                st.active = active;
                st.summary = summary.clone();
                drop(st);
                tracing::info!(
                    via = via_label,
                    source = %summary.source,
                    cert_bytes = summary.cert_bytes,
                    "imported and verified custom CarPlay MFi certificate"
                );
                self.0.watch_tx.send_replace(summary.clone());
                summary
            }
            Err(err_msg) => {
                tracing::warn!(via = via_label, error = %err_msg, "rejected CarPlay MFi certificate");
                let (active, summary) = resolve(&self.0.hardware, &st.software, st.policy, Some(err_msg), true);
                st.active = active;
                st.summary = summary.clone();
                drop(st);
                self.0.watch_tx.send_replace(summary.clone());
                summary
            }
        }
    }

    /// Validate staged `mfi_upload_identity.pk8` + `mfi_upload_certificate.p7b`, persist on success,
    /// and hot-reload the active MFi identity without restarting the daemon.
    pub fn import_staged_files(&self) -> MfiStatusSummary {
        let staged_key = self.0.upload_dir.join(STAGED_KEY_FILENAME);
        let staged_cert = self.0.upload_dir.join(STAGED_CERT_FILENAME);
        let key_res = read_bounded(&staged_key, MAX_UPLOAD_BYTES);
        let cert_res = read_bounded(&staged_cert, MAX_UPLOAD_BYTES);
        // Always delete temporary upload files immediately so secrets never linger in `files/`.
        let _ = std::fs::remove_file(&staged_key);
        let _ = std::fs::remove_file(&staged_cert);

        let key_bytes = match key_res {
            Ok(b) => b,
            Err(e) => return self.set_notice(format!("未读取到私钥文件 (identity.pk8)：{e}"), true),
        };
        let cert_bytes = match cert_res {
            Ok(b) => b,
            Err(e) => return self.set_notice(format!("未读取到证书文件 (certificate.p7b)：{e}"), true),
        };
        self.import_bytes(&key_bytes, &cert_bytes, "网页")
    }

    /// Scan mounted Tesla USB drives (`/mnt/usb`, `/mnt/media`, `/media`, `/run/media`) for
    /// `identity.pk8` + `certificate.p7b` (in root or `mfi/` / `evui-mfi/`) and import atomically.
    pub fn import_from_usb(&self) -> MfiStatusSummary {
        let roots: Vec<&Path> = USB_MOUNT_ROOTS.iter().map(Path::new).collect();
        self.import_from_usb_roots(&roots)
    }

    pub fn import_from_usb_roots(&self, roots: &[&Path]) -> MfiStatusSummary {
        let Some((key_path, cert_path)) = find_usb_mfi_pair(roots) else {
            return self.set_notice(
                "未在 U 盘中找到证书文件。请将 identity.pk8 与 certificate.p7b 放在 U 盘根目录或 mfi/ 文件夹后重试",
                true,
            );
        };
        let key_bytes = match read_bounded(&key_path, MAX_UPLOAD_BYTES) {
            Ok(b) => b,
            Err(e) => return self.set_notice(format!("读取 U 盘私钥失败：{e}"), true),
        };
        let cert_bytes = match read_bounded(&cert_path, MAX_UPLOAD_BYTES) {
            Ok(b) => b,
            Err(e) => return self.set_notice(format!("读取 U 盘证书失败：{e}"), true),
        };
        self.import_bytes(&key_bytes, &cert_bytes, "U 盘")
    }

    /// Delete user-imported custom MFi files from `<data_dir>/mfi/` and fall back cleanly.
    pub fn clear_custom_files(&self) -> MfiStatusSummary {
        let _ = std::fs::remove_file(self.0.managed_dir.join("identity.pk8"));
        let _ = std::fs::remove_file(self.0.managed_dir.join("certificate.p7b"));
        let software = load_software_mfi(&self.0.search_dirs);
        let mut st = self.0.state.write().expect("mfi state lock");
        st.software = software;
        let notice = if self.0.hardware.is_some() {
            "已删除自定义证书，已切回车载硬件 MFi 芯片".to_owned()
        } else if st.software.is_some() {
            "已删除已导入证书（当前仍存在外部目录中的 MFi 证书）".to_owned()
        } else {
            "已删除自定义证书，当前无可用 CarPlay MFi 认证".to_owned()
        };
        let (active, summary) = resolve(&self.0.hardware, &st.software, st.policy, Some(notice), false);
        st.active = active;
        st.summary = summary.clone();
        drop(st);
        tracing::info!(source = %summary.source, "cleared custom CarPlay MFi certificate");
        self.0.watch_tx.send_replace(summary.clone());
        summary
    }
}

fn resolve(
    hardware: &Option<Arc<dyn MfiAuthenticator>>,
    software: &Option<Arc<dyn MfiAuthenticator>>,
    policy: MfiPolicy,
    notice: Option<String>,
    notice_error: bool,
) -> (Option<Arc<dyn MfiAuthenticator>>, MfiStatusSummary) {
    let active = match policy {
        MfiPolicy::Auto => hardware.clone().or_else(|| software.clone()),
        MfiPolicy::CustomFirst => software.clone().or_else(|| hardware.clone()),
    };
    let (source, ready, cert_bytes, cert_sha256) = match &active {
        Some(auth) => {
            let cert = auth.certificate_der().unwrap_or_default();
            let sha = (!cert.is_empty()).then(|| certificate_sha256_short(&cert));
            (auth.source_kind().as_str().to_owned(), true, cert.len(), sha)
        }
        None => ("none".to_owned(), false, 0, None),
    };
    let summary = MfiStatusSummary {
        source,
        ready,
        policy,
        chip_available: hardware.is_some(),
        custom_installed: software.is_some(),
        cert_bytes,
        cert_sha256,
        notice,
        notice_error,
    };
    (active, summary)
}

fn find_pair_in_dir(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let key = KEY_CANDIDATE_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|p| p.symlink_metadata().is_ok_and(|m| m.is_file()))?;
    let cert = CERT_CANDIDATE_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|p| p.symlink_metadata().is_ok_and(|m| m.is_file()))?;
    Some((key, cert))
}

fn find_usb_mfi_pair(roots: &[&Path]) -> Option<(PathBuf, PathBuf)> {
    let subdirs = ["", "mfi", "MFI", "evui-mfi"];
    let mut base_dirs: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        base_dirs.push((*root).to_path_buf());
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten().take(32) {
                let path = entry.path();
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if matches!(name_str.as_ref(), "TeslaCam" | "System Volume Information" | ".Trashes")
                    || name_str.starts_with('.')
                {
                    continue;
                }
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    base_dirs.push(path);
                }
            }
        }
    }
    for base in base_dirs {
        for sub in subdirs {
            let candidate = if sub.is_empty() { base.clone() } else { base.join(sub) };
            if candidate.is_dir()
                && let Some(pair) = find_pair_in_dir(&candidate)
            {
                return Some(pair);
            }
        }
    }
    None
}

fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|_| "文件不存在或上传未完成".to_owned())?;
    if meta.len() == 0 {
        return Err("文件内容为空".to_owned());
    }
    if meta.len() > max_bytes {
        return Err(format!("文件过大（超过 {} KB 限制）", max_bytes / 1024));
    }
    std::fs::read(path).map_err(|e| e.to_string())
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("mfi");
    let tmp = path.with_file_name(format!("{name}.tmp.{}.{seq}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, mode);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn friendly_mfi_error(err: MfiError) -> String {
    let msg = err.to_string();
    if msg.contains("mismatch") {
        "私钥与证书不匹配，已保留原配置".to_owned()
    } else if msg.contains("PKCS#8") {
        "私钥格式无效，请提供 P-256 PKCS#8（identity.pk8 或 PEM）".to_owned()
    } else if msg.contains("SubjectPublicKeyInfo") {
        "证书中未找到有效的 P-256 公钥，请检查 certificate.p7b".to_owned()
    } else if msg.contains("length out of bounds") || msg.contains("length invalid") {
        "证书大小异常（需为 16 KB 以内的有效 DER/PEM 文件）".to_owned()
    } else {
        format!("MFi 证书校验未通过：{msg}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evui_carplay::mfi::MfiSourceKind;
    use p256::ecdsa::SigningKey;
    use p256::pkcs8::EncodePrivateKey;

    struct FakeChip(SoftwareP256Mfi);

    impl MfiAuthenticator for FakeChip {
        fn source_kind(&self) -> MfiSourceKind {
            MfiSourceKind::OnboardHardwareChip
        }
        fn certificate_der(&self) -> Result<Vec<u8>, MfiError> {
            self.0.certificate_der()
        }
        fn sign_digest(&self, digest: &[u8]) -> Result<Vec<u8>, MfiError> {
            self.0.sign_digest(digest)
        }
    }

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
    fn import_verify_switch_policy_and_clear_hot_reloads_cleanly() {
        let dir = crate::store::scratch_dir("mfi-mgr");
        let managed = dir.join("mfi");
        let upload = dir.join("files");
        std::fs::create_dir_all(&upload).unwrap();

        let chip_sk = SigningKey::from_bytes(&[0x11u8; 32].into()).unwrap();
        let chip_cert = synthetic_cert_for(&chip_sk);
        let chip_sw = SoftwareP256Mfi::from_bytes(chip_sk.to_pkcs8_der().unwrap().as_bytes(), &chip_cert).unwrap();
        let chip: Arc<dyn MfiAuthenticator> = Arc::new(FakeChip(chip_sw));

        let custom_sk = SigningKey::from_bytes(&[0x22u8; 32].into()).unwrap();
        let custom_cert = synthetic_cert_for(&custom_sk);

        let mgr = SharedMfi::from_parts(
            Some(chip),
            managed.clone(),
            vec![managed.clone()],
            upload.clone(),
            MfiPolicy::Auto,
        );
        assert_eq!(mgr.status().source, "chip");
        assert!(mgr.status().chip_available);
        assert!(!mgr.status().custom_installed);

        // 1. Mismatched upload is rejected without touching disk and removes staging files.
        std::fs::write(upload.join(STAGED_KEY_FILENAME), custom_sk.to_pkcs8_der().unwrap().as_bytes()).unwrap();
        std::fs::write(upload.join(STAGED_CERT_FILENAME), &chip_cert).unwrap();
        let bad = mgr.import_staged_files();
        assert!(bad.notice_error);
        assert!(!bad.custom_installed);
        assert!(!upload.join(STAGED_KEY_FILENAME).exists());
        assert!(!upload.join(STAGED_CERT_FILENAME).exists());

        // 2. Valid upload installs cleanly; under Auto policy chip remains active until policy switches.
        std::fs::write(upload.join(STAGED_KEY_FILENAME), custom_sk.to_pkcs8_der().unwrap().as_bytes()).unwrap();
        std::fs::write(upload.join(STAGED_CERT_FILENAME), &custom_cert).unwrap();
        let ok = mgr.import_staged_files();
        assert!(!ok.notice_error);
        assert!(ok.custom_installed);
        assert_eq!(ok.source, "chip");

        // 3. Switching policy to CustomFirst immediately flips active source to files.
        let switched = mgr.set_policy(MfiPolicy::CustomFirst);
        assert_eq!(switched.source, "files");
        assert_eq!(switched.policy, MfiPolicy::CustomFirst);
        assert_eq!(mgr.current().unwrap().source_kind(), MfiSourceKind::SoftwarePkcs8File);

        // 4. Clearing custom files deletes persisted files and falls back to onboard chip.
        let cleared = mgr.clear_custom_files();
        assert!(!cleared.custom_installed);
        assert_eq!(cleared.source, "chip");
        assert!(!managed.join("identity.pk8").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
