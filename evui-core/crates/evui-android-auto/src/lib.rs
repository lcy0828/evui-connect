//! Native Wireless Android Auto head-unit receiver (Bluetooth RFCOMM Wi-Fi bootstrap + TCP/mTLS AAP).

pub mod frame;
pub mod proto;
pub mod rfcomm;
pub mod session;
pub mod tls;

pub use rfcomm::{
    ANDROID_AUTO_RFCOMM_UUID, AaTriggerStage, DEFAULT_ANDROID_AUTO_PORT, WirelessAaTriggerConfig,
    run_wireless_aa_trigger,
};
pub use session::{
    AndroidAutoCommand, AndroidAutoError, AndroidAutoSessionConfig, run_android_auto_session,
};
