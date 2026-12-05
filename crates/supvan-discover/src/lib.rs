//! Device discovery and the model registry, shared by the printer application
//! and the CLI.
//!
//! The three transports each have their own scanner — [`usb`] over sysfs on
//! Linux and IOKit on macOS, [`bt`] over BlueZ D-Bus, [`ble`] over an LE scan —
//! and all three agree on what counts as a Supvan printer by going through
//! [`models`]. Keeping them in one crate is what stops the CLI and the daemon
//! disagreeing about which devices exist.

pub mod ble;
pub mod bt;
pub mod models;
mod probe;
#[cfg(target_os = "linux")]
pub mod usb;
#[cfg(target_os = "macos")]
#[path = "usb_macos.rs"]
pub mod usb;

/// Whether `SUPVAN_MOCK=1`: discovery reports a synthetic printer and USB
/// probing is skipped.
pub fn is_mock_mode() -> bool {
    std::env::var("SUPVAN_MOCK").is_ok_and(|v| v == "1")
}

/// One USB-attached Supvan candidate ready for cross-correlation with BT.
pub struct UsbCandidate {
    /// The transport target: a `/dev/hidrawN` node on Linux, a
    /// `usb://vid:pid[/serial]` locator on macOS.
    pub hidraw_path: String,
    /// The USB serial, else the bus/port topology (`bus-1-2.3` on Linux,
    /// `loc-…`/`registry-…` on macOS) — stable across hotplug on the same port.
    /// A grouping key when `printer_name` is missing.
    pub port_key: String,
    pub model_name: String,
    /// The printer's serial from RETURN_MAT; the USB/BT join key.
    pub printer_name: Option<String>,
}

/// Everything one discovery pass found, per transport.
pub struct Candidates {
    pub usb: Vec<UsbCandidate>,
    pub bt: Vec<bt::BtCandidate>,
    pub ble: Vec<ble::BleCandidate>,
}

/// Scan USB, Bluetooth and BLE at once. The Bluetooth scan is blocking D-Bus
/// plus a multi-second inquiry, so it runs on the blocking pool.
pub async fn scan_all() -> Candidates {
    let (usb, bt, ble) = tokio::join!(
        usb::list_candidates(),
        tokio::task::spawn_blocking(bt::list_candidates),
        ble::list_candidates(),
    );
    let bt = bt.unwrap_or_else(|e| {
        log::warn!("discover: BT scan task failed: {e}");
        Vec::new()
    });
    Candidates { usb, bt, ble }
}
