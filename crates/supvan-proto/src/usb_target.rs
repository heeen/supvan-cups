//! `usb://<vid>:<pid>[/<serial>]` target locator.
//!
//! Linux names a USB HID printer by its `/dev/hidrawN` node; macOS has none, so
//! the target carries the device identity instead.

use std::fmt;

/// A parsed `usb://` locator.
pub(crate) struct UsbTarget<'a> {
    pub vid: u16,
    pub pid: u16,
    pub serial: Option<&'a str>,
}

impl fmt::Display for UsbTarget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "usb://{:04x}:{:04x}", self.vid, self.pid)?;
        match self.serial {
            Some(serial) => write!(f, "/{serial}"),
            None => Ok(()),
        }
    }
}

/// Whether `target` claims the `usb://` scheme, valid or not.
pub(crate) fn looks_like(target: &str) -> bool {
    target.starts_with("usb://")
}

/// Parse a locator, `None` if it is malformed.
///
/// Each id is 1–4 hex digits with an optional `0x`/`0X` prefix. The serial is
/// everything after the first `/`, so spaces and slashes survive; an empty one
/// means the device has no serial to match on.
pub(crate) fn parse(target: &str) -> Option<UsbTarget<'_>> {
    let rest = target.strip_prefix("usb://")?;
    let (ids, serial) = match rest.split_once('/') {
        Some((ids, serial)) => (ids, (!serial.is_empty()).then_some(serial)),
        None => (rest, None),
    };
    let (vid, pid) = ids.split_once(':')?;
    Some(UsbTarget {
        vid: parse_id(vid)?,
        pid: parse_id(pid)?,
        serial,
    })
}

/// One 1–4 digit hex field, with an optional `0x`/`0X` prefix.
fn parse_id(field: &str) -> Option<u16> {
    let digits = field
        .strip_prefix("0x")
        .or_else(|| field.strip_prefix("0X"))
        .unwrap_or(field);
    if digits.is_empty() || digits.len() > 4 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_locator_has_no_serial() {
        let t = parse("usb://1820:2073").expect("bare locator");
        assert_eq!((t.vid, t.pid), (0x1820, 0x2073));
        assert_eq!(t.serial, None);
    }

    #[test]
    fn serial_is_kept_verbatim() {
        let t = parse("usb://1820:2073/some serial/with slashes").expect("serial locator");
        assert_eq!(t.serial, Some("some serial/with slashes"));
    }

    #[test]
    fn ids_accept_prefixes_and_either_case() {
        let t = parse("usb://0X18aB:0x207C").expect("prefixed locator");
        assert_eq!((t.vid, t.pid), (0x18ab, 0x207c));
    }

    #[test]
    fn empty_serial_is_none() {
        let t = parse("usb://1820:2073/").expect("empty serial");
        assert_eq!(t.serial, None);
    }

    #[test]
    fn parsed_locators_round_trip() {
        for target in [
            "usb://1820:2073",
            "usb://1820:2073/T50M0001",
            "usb://1820:2073/some serial",
        ] {
            assert_eq!(parse(target).unwrap().to_string(), target);
        }
    }

    #[test]
    fn malformed_locators_are_rejected() {
        assert!(parse("usb://18202073").is_none(), "missing colon");
        assert!(parse("usb://1820:").is_none(), "empty pid");
        assert!(parse("usb://:2073").is_none(), "empty vid");
        assert!(parse("usb://18g0:2073").is_none(), "bad hex");
        assert!(parse("usb://1820:2073:01").is_none(), "extra colon");
        assert!(parse("usb://10000:2073").is_none(), "overflow");
        assert!(parse("usb:// 1820:2073").is_none(), "whitespace");
        assert!(parse("usb://").is_none(), "empty ids");
    }

    #[test]
    fn other_schemes_are_not_usb() {
        assert!(parse("/dev/hidraw0").is_none());
        assert!(parse("ble://A4:93:40:AF:B0:B5").is_none());
        assert!(parse("").is_none());
        assert!(parse("   ").is_none());
    }
}
