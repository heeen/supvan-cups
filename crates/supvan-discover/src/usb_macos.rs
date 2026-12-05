//! USB HID device discovery via IOKit.
//!
//! Keeps interfaces whose VID/PID resolve in [`models::model_by_usb_ids`]; each
//! target is the `usb://vid:pid[/serial]` locator the proto layer reopens.

use supvan_proto::usb_hid;

use crate::models;
use crate::probe::{self, FoundUsb};

pub use crate::UsbCandidate;

/// One candidate per Supvan device, probed for its name.
pub async fn list_candidates() -> Vec<UsbCandidate> {
    let found = usb_hid::enumerate()
        .into_iter()
        .filter_map(|info| {
            let model = models::model_by_usb_ids(info.vid, info.pid)?;
            Some(FoundUsb {
                target: info.locator,
                port_key: info.port_key,
                model_name: model.name.clone(),
            })
        })
        .collect();
    probe::candidates(found).await
}
