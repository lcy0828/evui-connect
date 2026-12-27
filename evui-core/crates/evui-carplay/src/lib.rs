//! Clean-room Wireless CarPlay Enhanced Protocol Core (`evui-carplay`).
//!
//! Includes:
//! - `bplist`: Apple `bplist00` binary property list serializer & parser
//! - `tlv8`: TLV8 fragmented codec for HAP pairing
//! - `crypto`: Ed25519 identity (`pi` + `deviceID`), Curve25519 ECDH, SHA-1, HKDF-SHA512,
//!   RFC 5054 3072-bit SRP-6a, ChaCha20-Poly1305 `HapControlCipher` (Control & Events),
//!   HAP screen (`type=110`) & audio (`type=100/101/102`) AEAD decryptors
//! - `pairing`: `/pair-setup` (M1..M6 SRP-6a + LTPK store) & `/pair-verify` (M1..M4)
//! - `mfi`: Dual-source MFi 3.0 authenticator (Tesla AMD MP2 `/dev/i2c-2@0x10` chip + P-256 PKCS#8 files) with local ECDSA self-test
//! - `iap2`: Full iAP2 Link Engine (detect, SYNC/ACK, retransmit, CSM) & Wireless CarPlay Trigger (`0x1D01`, MFi `0xAA01/0xAA03`, `0x5703`, `0x4301`, keepalive)
//! - `mdns`: RFC 6762/6763 DNS-SD advertiser (`_airplay._tcp` & `_carplay-ctrl._tcp`) with Chinese-Tesla raw-packet `:5353` bypass
//! - `airplay_info`: Enhanced CarPlay `/info` bplist (`1920x1040` & `1180x1040` `viewAreas`, `hidDevices`, `modes`, HEVC, BT audio passthrough / direct audio)
//! - `hid_events`: 12-byte 2-finger HID Digitizer, media/telephony keys, Siri, `updateViewArea`, `setNightMode`, `forceKeyFrame`
//! - `video_stream`: AirPlay `type=110/111` ChaCha20-Poly1305 H.264/HEVC screen stream receiver
//! - `rtsp`: Full async AirPlay/CarPlay RTSP `:7000` server (`/info`, `/auth-setup`, `/pair-setup`, `/pair-verify`, `SETUP`, `RECORD`, `/feedback`, `TEARDOWN`, encrypted `eventPort`, NTP `timingPort`).

pub mod airplay_info;
pub mod bplist;
pub mod crypto;
pub mod hid_events;
pub mod iap2;
pub mod mdns;
pub mod mfi;
pub mod pairing;
pub mod rtsp;
pub mod tlv8;
pub mod vehicle_telemetry;
pub mod video_stream;
