//! USB HID device discovery via sysfs.
//!
//! Scans `/sys/class/hidraw/` for devices matching VID 0x1820 and a known
//! Supvan USB PID (see [`models::model_by_usb_ids`]).

use std::fs;
use std::path::Path;

use crate::models;
use crate::probe::{self, FoundUsb};

pub use crate::UsbCandidate;

/// Each entry's HID is briefly opened to read the printer-reported name.
pub async fn list_candidates() -> Vec<UsbCandidate> {
    let found = supvan_hidraw_devices()
        .into_iter()
        .filter_map(|(target, model, ids)| {
            let port_key = ids
                .serial
                .or_else(|| ids.bus_path.map(|path| format!("bus-{path}")))?;
            Some(FoundUsb {
                target,
                port_key,
                model_name: model.name.clone(),
            })
        })
        .collect();
    probe::candidates(found).await
}

/// Every Supvan hidraw node: `(/dev path, model, USB identity)`.
fn supvan_hidraw_devices() -> Vec<(String, &'static models::UsbModel, UsbIds)> {
    let hidraw_dir = Path::new("/sys/class/hidraw");
    let Ok(entries) = fs::read_dir(hidraw_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("hidraw") {
                return None;
            }
            let ids = read_usb_ids(&hidraw_dir.join(&name).join("device"))?;
            let model = models::model_by_usb_ids(ids.vid, ids.pid)?;
            Some((format!("/dev/{name}"), model, ids))
        })
        .collect()
}

/// USB device identity read from sysfs.
struct UsbIds {
    vid: u16,
    pid: u16,
    serial: Option<String>,
    /// Bus topology path, e.g. "1-2.3".
    bus_path: Option<String>,
}

/// Read a sysfs attribute file, trimmed, returning `None` if absent or empty.
fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Read a sysfs attribute file as a hex number.
fn read_hex(path: &Path) -> Option<u16> {
    u16::from_str_radix(&read_trimmed(path)?, 16).ok()
}

/// Max levels to walk up from the hidraw node.
const MAX_SYSFS_WALK_DEPTH: usize = 6;

/// Identity of the USB device at or above `device_path`.
fn read_usb_ids(device_path: &Path) -> Option<UsbIds> {
    let real_path = fs::canonicalize(device_path).ok()?;

    let mut current = real_path.as_path();
    for _ in 0..MAX_SYSFS_WALK_DEPTH {
        let vid_path = current.join("idVendor");
        let pid_path = current.join("idProduct");
        if vid_path.exists() && pid_path.exists() {
            return Some(UsbIds {
                vid: read_hex(&vid_path)?,
                pid: read_hex(&pid_path)?,
                serial: read_trimmed(&current.join("serial")),
                bus_path: read_bus_path(current),
            });
        }
        current = current.parent()?;
    }
    None
}

/// Read the USB bus topology path from sysfs (busnum + devpath).
///
/// Returns e.g. "1-2.3" which is stable across reboots as long as the
/// device stays on the same physical port.
fn read_bus_path(usb_dev_dir: &Path) -> Option<String> {
    let busnum = read_trimmed(&usb_dev_dir.join("busnum"))?;
    let devpath = read_trimmed(&usb_dev_dir.join("devpath"))?;
    Some(format!("{busnum}-{devpath}"))
}
