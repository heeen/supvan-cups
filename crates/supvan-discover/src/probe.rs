//! Probe and assemble USB candidates, shared by the platform scanners.

use std::collections::HashSet;

use supvan_proto::printer::Printer;

use crate::{UsbCandidate, is_mock_mode};

/// One device a platform scanner found, before it has been probed.
pub(crate) struct FoundUsb {
    pub target: String,
    pub port_key: String,
    pub model_name: String,
}

/// Probe each device for its serial, dropping repeats of the same port.
///
/// A composite device exposes several HID interfaces with identical identity;
/// only the first is worth reporting.
pub(crate) async fn candidates(found: Vec<FoundUsb>) -> Vec<UsbCandidate> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for device in found {
        if !seen.insert(device.port_key.clone()) {
            continue;
        }
        let printer_name = printer_name(&device.target).await;
        out.push(UsbCandidate {
            hidraw_path: device.target,
            port_key: device.port_key,
            model_name: device.model_name,
            printer_name,
        });
    }
    out
}

/// Read the serial from a printer's `RETURN_MAT` response.
///
/// `RD_DEV_NAME` cannot carry a string over USB, but the 64-byte `RETURN_MAT`
/// report does; the serial it holds matches the `Name` BlueZ advertises, so it
/// is the join key between transports.
async fn printer_name(target: &str) -> Option<String> {
    if is_mock_mode() {
        return None;
    }
    let printer = Printer::open_usb(target).ok()?;
    let mat = match printer.query_material().await {
        Ok(Some(m)) => m,
        Ok(None) => {
            log::warn!("usb_discover: {target}: RETURN_MAT returned None");
            return None;
        }
        Err(e) => {
            log::warn!("usb_discover: {target}: RETURN_MAT errored: {e}");
            return None;
        }
    };
    log::info!(
        "usb_discover: probed {target} -> device_sn={:?} remaining={:?}",
        mat.device_sn,
        mat.remaining,
    );
    mat.device_sn
}
