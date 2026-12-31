//! Wireless Android Auto Bluetooth RFCOMM Wi-Fi bootstrap (`4de17a00-52cb-11e6-bdf4-0800200c9a66`).
//!
//! Framing over RFCOMM is big-endian `[payload_len: u16][msg_id: u16][protobuf]`.

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

use crate::proto::{
    WPP_WIFI_CONNECT_STATUS, WPP_WIFI_INFO_REQUEST, WPP_WIFI_INFO_RESPONSE,
    WPP_WIFI_PING_REQUEST, WPP_WIFI_PING_RESPONSE, WPP_WIFI_START_REQUEST,
    WPP_WIFI_START_RESPONSE, WPP_WIFI_VERSION_REQUEST, WPP_WIFI_VERSION_RESPONSE,
    decode_wifi_connect_status, encode_wifi_info_response, encode_wifi_start_request,
    encode_wifi_version_response,
};

/// Official 128-bit Bluetooth Service Class UUID for Wireless Android Auto RFCOMM bootstrap.
pub const ANDROID_AUTO_RFCOMM_UUID: &str = "4de17a00-52cb-11e6-bdf4-0800200c9a66";
/// Standard TCP port for Wireless Android Auto AAP sessions.
pub const DEFAULT_ANDROID_AUTO_PORT: u16 = 5277;

const MAX_WPP_FRAME: usize = 64 * 1024;
const BOOTSTRAP_STEP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AaTriggerStage {
    Starting,
    WifiRequested,
    WifiSent,
    StartAccepted,
    WifiConnected,
}

#[derive(Clone, Debug)]
pub struct WirelessAaTriggerConfig {
    pub headunit_ip: Ipv4Addr,
    pub tcp_port: u16,
    pub ssid: String,
    pub passphrase: String,
    /// Uppercase colon-separated AP BSSID (e.g. `"02:00:00:DD:EE:FF"`).
    pub bssid: String,
}

async fn write_wpp_frame<W: AsyncWrite + Unpin>(w: &mut W, msg_id: u16, payload: &[u8]) -> io::Result<()> {
    let mut pkt = Vec::with_capacity(4 + payload.len());
    pkt.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&msg_id.to_be_bytes());
    pkt.extend_from_slice(payload);
    w.write_all(&pkt).await?;
    w.flush().await
}

async fn read_wpp_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<(u16, Vec<u8>)> {
    let mut hdr = [0u8; 4];
    r.read_exact(&mut hdr).await?;
    let len = u16::from_be_bytes([hdr[0], hdr[1]]) as usize;
    let msg_id = u16::from_be_bytes([hdr[2], hdr[3]]);
    if len > MAX_WPP_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("WPP frame too large: {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut buf).await?;
    }
    Ok((msg_id, buf))
}

/// Drives the Wireless Android Auto RFCOMM Wi-Fi credential handshake over an accepted/connected RFCOMM stream.
/// Returns `Ok(true)` once the phone confirms it joined the car's 5 GHz SoftAP (`WifiConnectStatus == 0`).
pub async fn run_wireless_aa_trigger<S, F>(
    mut stream: S,
    cfg: WirelessAaTriggerConfig,
    mut stop: watch::Receiver<bool>,
    mut on_stage: F,
) -> Result<bool, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(AaTriggerStage),
{
    on_stage(AaTriggerStage::Starting);

    let start_req = encode_wifi_start_request(&cfg.headunit_ip.to_string(), cfg.tcp_port);
    write_wpp_frame(&mut stream, WPP_WIFI_START_REQUEST, &start_req)
        .await
        .map_err(|e| format!("send WifiStartRequest: {e}"))?;

    let wifi_info = encode_wifi_info_response(&cfg.ssid, &cfg.passphrase, &cfg.bssid);
    let mut sent_wifi = false;

    for _ in 0..16 {
        let frame = tokio::select! {
            _ = stop.wait_for(|v| *v) => return Ok(false),
            res = tokio::time::timeout(BOOTSTRAP_STEP_TIMEOUT, read_wpp_frame(&mut stream)) => {
                match res {
                    Ok(Ok(f)) => f,
                    Ok(Err(e)) => {
                        // Some phones drop RFCOMM immediately after sending StartResponse once Wi-Fi associates.
                        if sent_wifi && matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset) {
                            return Ok(true);
                        }
                        return Err(format!("read RFCOMM frame: {e}"));
                    }
                    Err(_) => return Err("Wireless Android Auto RFCOMM bootstrap timed out".to_owned()),
                }
            }
        };

        let (msg_id, payload) = frame;
        match msg_id {
            WPP_WIFI_INFO_REQUEST => {
                on_stage(AaTriggerStage::WifiRequested);
                write_wpp_frame(&mut stream, WPP_WIFI_INFO_RESPONSE, &wifi_info)
                    .await
                    .map_err(|e| format!("send WifiInfoResponse: {e}"))?;
                sent_wifi = true;
                on_stage(AaTriggerStage::WifiSent);
            }
            WPP_WIFI_VERSION_REQUEST => {
                let resp = encode_wifi_version_response();
                write_wpp_frame(&mut stream, WPP_WIFI_VERSION_RESPONSE, &resp)
                    .await
                    .map_err(|e| format!("send WifiVersionResponse: {e}"))?;
            }
            WPP_WIFI_START_RESPONSE => {
                on_stage(AaTriggerStage::StartAccepted);
            }
            WPP_WIFI_CONNECT_STATUS => {
                let status = decode_wifi_connect_status(&payload).unwrap_or(-1);
                if status == 0 {
                    on_stage(AaTriggerStage::WifiConnected);
                    return Ok(true);
                }
                return Err(format!("phone failed to join car 5 GHz hotspot (status={status})"));
            }
            WPP_WIFI_PING_REQUEST => {
                let _ = write_wpp_frame(&mut stream, WPP_WIFI_PING_RESPONSE, &payload).await;
            }
            other => {
                tracing::debug!(msg_id = other, len = payload.len(), "ignoring unknown WPP RFCOMM message");
            }
        }
    }
    Ok(sent_wifi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn full_wireless_aa_rfcomm_bootstrap_delivers_wifi_credentials() {
        let (hu, mut phone) = tokio::io::duplex(4096);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let cfg = WirelessAaTriggerConfig {
            headunit_ip: Ipv4Addr::new(192, 168, 49, 1),
            tcp_port: DEFAULT_ANDROID_AUTO_PORT,
            ssid: "EVUI-TEST".into(),
            passphrase: "1234567890".into(),
            bssid: "02:00:00:DD:EE:FF".into(),
        };

        let phone_task = tokio::spawn(async move {
            let (id, payload) = read_wpp_frame(&mut phone).await.unwrap();
            assert_eq!(id, WPP_WIFI_START_REQUEST);
            assert!(String::from_utf8_lossy(&payload).contains("192.168.49.1"));

            write_wpp_frame(&mut phone, WPP_WIFI_INFO_REQUEST, &[]).await.unwrap();
            let (id, payload) = read_wpp_frame(&mut phone).await.unwrap();
            assert_eq!(id, WPP_WIFI_INFO_RESPONSE);
            let txt = String::from_utf8_lossy(&payload);
            assert!(txt.contains("EVUI-TEST"));
            assert!(txt.contains("1234567890"));
            assert!(txt.contains("02:00:00:DD:EE:FF"));

            write_wpp_frame(&mut phone, WPP_WIFI_START_RESPONSE, &[0x08, 0x00]).await.unwrap();
            write_wpp_frame(&mut phone, WPP_WIFI_CONNECT_STATUS, &[0x08, 0x00]).await.unwrap();
        });

        let mut stages = Vec::new();
        let ok = run_wireless_aa_trigger(hu, cfg, stop_rx, |s| stages.push(s))
            .await
            .unwrap();
        phone_task.await.unwrap();
        assert!(ok);
        assert_eq!(
            stages,
            vec![
                AaTriggerStage::Starting,
                AaTriggerStage::WifiRequested,
                AaTriggerStage::WifiSent,
                AaTriggerStage::StartAccepted,
                AaTriggerStage::WifiConnected,
            ]
        );
    }
}
