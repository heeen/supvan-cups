//! macOS USB HID backend on top of IOKit.
//!
//! macOS has no hidraw: interfaces are IOKit objects, output reports go through
//! `IOHIDDeviceSetReport`, and input reports arrive on a run loop. The same
//! four-method shape as the Linux backend keeps `usb_transport` platform-blind.
//!
//! A `CFRunLoop` runs only on the thread that owns it, so one thread per open
//! device owns the buffer and pumps it; reports reach `read_report` over a
//! channel, and an unplug drops the sender — a broken pipe, not a timeout.

use crate::error::{Error, Result};
use crate::usb_target::{UsbTarget, parse};
use crate::usb_transport::HID_REPORT_SIZE;
use std::ffi::{CStr, c_void};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const KCF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kCFNumberSInt64Type`. Reading through 64 bits also preserves a LocationID
/// with the high bit set.
const KCF_NUMBER_SINT64: isize = 4;
const KIORETURN_SUCCESS: i32 = 0;
const KIO_HID_REPORT_TYPE_OUTPUT: i32 = 1;

/// Seconds a single run loop pass may sleep.
const RUN_LOOP_SLICE: f64 = 0.25;

/// Reports buffered for `read_report` before new ones are dropped.
const REPORT_QUEUE: usize = 64;

/// Ceiling on the buffer a device can make us allocate via `MaxInputReportSize`.
const MAX_INPUT_REPORT: usize = 4096;

const READ_POLL: Duration = Duration::from_millis(50);

/// Raw CoreFoundation and IOKit entry points, bound by hand so the crate keeps
/// its dependency list unchanged.
mod ffi {
    #![allow(non_camel_case_types, non_upper_case_globals)]

    use std::ffi::{c_char, c_int, c_void};

    pub type CFIndex = isize;
    pub type CFTypeRef = *const c_void;
    pub type CFStringRef = *const c_void;
    pub type CFNumberRef = *const c_void;
    pub type CFAllocatorRef = *const c_void;
    pub type CFDictionaryRef = *const c_void;
    pub type CFRunLoopRef = *mut c_void;
    pub type CFStringEncoding = u32;
    pub type CFNumberType = isize;
    pub type CFTypeID = usize;
    pub type Boolean = u8;
    pub type IOReturn = i32;
    pub type KernReturn = i32;
    pub type IoObject = u32;
    pub type IoService = u32;
    pub type IoIterator = u32;
    pub type IOHIDDeviceRef = *mut c_void;

    /// The report type parameter is a C enum, i.e. an `int` on this ABI.
    pub type IOHIDReportType = c_int;

    pub type IOHIDReportCallback = Option<
        unsafe extern "C" fn(
            *mut c_void,
            IOReturn,
            *mut c_void,
            IOHIDReportType,
            u32,
            *mut u8,
            CFIndex,
        ),
    >;
    pub type IOHIDCallback = Option<unsafe extern "C" fn(*mut c_void, IOReturn, *mut c_void)>;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub static kCFAllocatorDefault: CFAllocatorRef;
        pub static kCFRunLoopDefaultMode: CFStringRef;

        pub fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        pub fn CFRunLoopRunInMode(
            mode: CFStringRef,
            seconds: f64,
            return_after_source_handled: Boolean,
        ) -> i32;
        pub fn CFRunLoopStop(run_loop: CFRunLoopRef);

        pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        pub fn CFRelease(cf: CFTypeRef);
        pub fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        pub fn CFStringGetTypeID() -> CFTypeID;
        pub fn CFNumberGetTypeID() -> CFTypeID;
        pub fn CFStringCreateWithCString(
            allocator: CFAllocatorRef,
            c_str: *const c_char,
            encoding: CFStringEncoding,
        ) -> CFStringRef;
        pub fn CFStringGetLength(string: CFStringRef) -> CFIndex;
        pub fn CFStringGetCString(
            string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: CFStringEncoding,
        ) -> Boolean;
        pub fn CFNumberGetValue(
            number: CFNumberRef,
            number_type: CFNumberType,
            value: *mut c_void,
        ) -> Boolean;
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        pub fn IOHIDDeviceCreate(allocator: CFAllocatorRef, service: IoService) -> IOHIDDeviceRef;
        pub fn IOHIDDeviceGetProperty(device: IOHIDDeviceRef, key: CFStringRef) -> CFTypeRef;
        pub fn IOHIDDeviceOpen(device: IOHIDDeviceRef, options: u32) -> IOReturn;
        pub fn IOHIDDeviceClose(device: IOHIDDeviceRef, options: u32) -> IOReturn;
        pub fn IOHIDDeviceSetReport(
            device: IOHIDDeviceRef,
            report_type: IOHIDReportType,
            report_id: CFIndex,
            report: *const u8,
            report_length: CFIndex,
        ) -> IOReturn;
        pub fn IOHIDDeviceRegisterInputReportCallback(
            device: IOHIDDeviceRef,
            report: *mut u8,
            report_length: CFIndex,
            callback: IOHIDReportCallback,
            context: *mut c_void,
        );
        pub fn IOHIDDeviceRegisterRemovalCallback(
            device: IOHIDDeviceRef,
            callback: IOHIDCallback,
            context: *mut c_void,
        );
        pub fn IOHIDDeviceScheduleWithRunLoop(
            device: IOHIDDeviceRef,
            run_loop: CFRunLoopRef,
            run_loop_mode: CFStringRef,
        );
        pub fn IOHIDDeviceUnscheduleFromRunLoop(
            device: IOHIDDeviceRef,
            run_loop: CFRunLoopRef,
            run_loop_mode: CFStringRef,
        );

        pub fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        pub fn IOServiceGetMatchingServices(
            main_port: u32,
            matching: CFDictionaryRef,
            existing: *mut IoIterator,
        ) -> KernReturn;
        pub fn IOIteratorNext(iterator: IoIterator) -> IoObject;
        pub fn IOObjectRelease(object: IoObject) -> KernReturn;
        pub fn IORegistryEntryGetRegistryEntryID(entry: u32, entry_id: *mut u64) -> KernReturn;
    }
}

/// One USB HID interface as reported by IOKit.
pub struct UsbDeviceInfo {
    pub vid: u16,
    pub pid: u16,
    pub serial: Option<String>,
    /// Stable identity of the physical port, used to tell identical printers
    /// apart in discovery.
    pub port_key: String,
    /// The `usb://` target that reopens this interface.
    pub locator: String,
}

/// `usb://<vid>:<pid>` plus the serial when the interface publishes one.
///
/// Discovery advertises it and `open` parses it back, so it must round-trip.
fn locator_for(vid: u16, pid: u16, serial: Option<&str>) -> String {
    UsbTarget {
        vid,
        pid,
        serial: serial.filter(|serial| !serial.is_empty()),
    }
    .to_string()
}

/// Serial first, then the physical location, then the registry ID (which only
/// survives until reboot, hence last).
fn port_key_for(serial: Option<&str>, location_id: Option<u32>, registry_id: u64) -> String {
    match serial {
        Some(serial) if !serial.is_empty() => serial.to_string(),
        _ => match location_id {
            Some(location) if location != 0 => format!("loc-{location:08x}"),
            _ => format!("registry-{registry_id:016x}"),
        },
    }
}

fn matches(device: &UsbDeviceInfo, vid: u16, pid: u16, serial: Option<&str>) -> bool {
    device.vid == vid
        && device.pid == pid
        && serial.is_none_or(|serial| device.serial.as_deref() == Some(serial))
}

/// Zero-pad or truncate to a full report; no report-ID prefix, since IOKit
/// takes that separately.
fn report_payload(data: &[u8]) -> [u8; HID_REPORT_SIZE] {
    let mut report = [0u8; HID_REPORT_SIZE];
    let len = data.len().min(HID_REPORT_SIZE);
    report[..len].copy_from_slice(&data[..len]);
    report
}

fn broken_pipe() -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "USB device disconnected",
    ))
}

/// Owns one IOKit device reference and releases it exactly once.
struct DeviceHandle(ffi::IOHIDDeviceRef);

// SAFETY: `IOHIDDeviceSetReport` is synchronous, the run loop callbacks are
// confined to the reader thread, and the reference is released only after that
// thread is joined. Exchanges are serialised by `UsbHidTransport`.
unsafe impl Send for DeviceHandle {}
unsafe impl Sync for DeviceHandle {}

impl Drop for DeviceHandle {
    fn drop(&mut self) {
        // SAFETY: the reference came from `IOHIDDeviceCreate` and is released
        // once, when the last `Arc` drops after the reader thread is joined.
        unsafe { ffi::CFRelease(self.0 as ffi::CFTypeRef) };
    }
}

/// A retained `CFRunLoopRef`, kept as an address so `HidrawDevice` stays
/// `Send + Sync`.
#[derive(Clone, Copy)]
struct RunLoopHandle(usize);

// SAFETY: run loops can be stopped and released from any thread, and the retain
// taken by the reader thread keeps this one alive until `HidrawDevice` drops.
unsafe impl Send for RunLoopHandle {}
unsafe impl Sync for RunLoopHandle {}

/// Property keys looked up once per enumeration instead of once per device.
struct PropertyKeys {
    vendor: ffi::CFStringRef,
    product: ffi::CFStringRef,
    serial: ffi::CFStringRef,
    location: ffi::CFStringRef,
    max_input: ffi::CFStringRef,
    max_output: ffi::CFStringRef,
}

impl PropertyKeys {
    /// Treat creation failure as fatal for enumeration: without the keys every
    /// property lookup would fail anyway.
    fn new() -> Option<Self> {
        let keys = Self {
            vendor: cf_string(c"VendorID"),
            product: cf_string(c"ProductID"),
            serial: cf_string(c"SerialNumber"),
            location: cf_string(c"LocationID"),
            max_input: cf_string(c"MaxInputReportSize"),
            max_output: cf_string(c"MaxOutputReportSize"),
        };
        let all = [
            keys.vendor,
            keys.product,
            keys.serial,
            keys.location,
            keys.max_input,
            keys.max_output,
        ];
        all.iter().all(|key| !key.is_null()).then_some(keys)
    }
}

impl Drop for PropertyKeys {
    fn drop(&mut self) {
        for key in [
            self.vendor,
            self.product,
            self.serial,
            self.location,
            self.max_input,
            self.max_output,
        ] {
            if !key.is_null() {
                // SAFETY: created by `CFStringCreateWithCString` above.
                unsafe { ffi::CFRelease(key) };
            }
        }
    }
}

/// Build an owned CFString from a C string.
fn cf_string(name: &CStr) -> ffi::CFStringRef {
    // SAFETY: `name` is a valid C string and the allocator is the process
    // default; the caller owns the returned reference until it releases it.
    unsafe {
        ffi::CFStringCreateWithCString(
            ffi::kCFAllocatorDefault,
            name.as_ptr(),
            KCF_STRING_ENCODING_UTF8,
        )
    }
}

/// Read a CFNumber property as an integer, rejecting anything else.
///
/// # Safety
/// `value` must be a null or borrowed CFTypeRef from IOKit.
unsafe fn cf_number(value: ffi::CFTypeRef) -> Option<i64> {
    if value.is_null() || unsafe { ffi::CFGetTypeID(value) } != unsafe { ffi::CFNumberGetTypeID() }
    {
        return None;
    }
    let mut number = 0i64;
    // SAFETY: the type ID check above guarantees a CFNumber, and SInt64 is one
    // of its fixed-width layouts.
    let ok = unsafe {
        ffi::CFNumberGetValue(
            value as ffi::CFNumberRef,
            KCF_NUMBER_SINT64,
            (&mut number as *mut i64).cast(),
        )
    };
    (ok != 0).then_some(number)
}

/// Read a CFString property as UTF-8, rejecting anything else.
///
/// # Safety
/// `value` must be a null or borrowed CFTypeRef from IOKit.
unsafe fn cf_string_value(value: ffi::CFTypeRef) -> Option<String> {
    if value.is_null() || unsafe { ffi::CFGetTypeID(value) } != unsafe { ffi::CFStringGetTypeID() }
    {
        return None;
    }
    let string = value as ffi::CFStringRef;
    // SAFETY: both calls take the CFString checked above.
    let len = unsafe { ffi::CFStringGetLength(string) };
    let len = usize::try_from(len).ok().filter(|len| *len > 0)?;
    // UTF-8 needs at most four bytes per UTF-16 unit.
    let mut buffer = vec![0u8; len.saturating_mul(4).saturating_add(1)];
    // SAFETY: the buffer is large enough for any encoding of this string.
    let ok = unsafe {
        ffi::CFStringGetCString(
            string,
            buffer.as_mut_ptr().cast(),
            buffer.len() as ffi::CFIndex,
            KCF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = buffer.iter().position(|byte| *byte == 0)?;
    String::from_utf8(buffer[..end].to_vec()).ok()
}

/// Read the identity and properties of one IOKit HID device.
///
/// # Safety
/// `device` must be live and `service` the registry entry it was created from.
unsafe fn device_info(
    device: ffi::IOHIDDeviceRef,
    service: ffi::IoService,
    keys: &PropertyKeys,
) -> Option<(UsbDeviceInfo, usize, Option<usize>)> {
    // SAFETY: property lookups return borrowed CF objects owned by the device.
    let vid =
        u16::try_from(unsafe { cf_number(ffi::IOHIDDeviceGetProperty(device, keys.vendor)) }?)
            .ok()?;
    let pid =
        u16::try_from(unsafe { cf_number(ffi::IOHIDDeviceGetProperty(device, keys.product)) }?)
            .ok()?;
    let serial = unsafe { cf_string_value(ffi::IOHIDDeviceGetProperty(device, keys.serial)) }
        .filter(|serial| !serial.is_empty());
    let location = unsafe { cf_number(ffi::IOHIDDeviceGetProperty(device, keys.location)) }
        .map(|location| location as u32);
    // IOKit writes at most `max_input` bytes into the callback buffer, so a
    // device advertising more than 64 needs a larger one — within reason, since
    // the value comes from the device.
    let max_input = unsafe { cf_number(ffi::IOHIDDeviceGetProperty(device, keys.max_input)) }
        .and_then(|size| usize::try_from(size).ok())
        .filter(|size| *size > 0)
        .unwrap_or(HID_REPORT_SIZE)
        .clamp(HID_REPORT_SIZE, MAX_INPUT_REPORT);
    // Only the vendor interface on a composite device takes a full report.
    let max_output = unsafe { cf_number(ffi::IOHIDDeviceGetProperty(device, keys.max_output)) }
        .and_then(|size| usize::try_from(size).ok())
        .filter(|size| *size > 0);

    let mut registry_id = 0u64;
    // SAFETY: `service` is the live registry entry for this device.
    let registry_id =
        if unsafe { ffi::IORegistryEntryGetRegistryEntryID(service, &mut registry_id) }
            == KIORETURN_SUCCESS
        {
            registry_id
        } else {
            0
        };

    Some((
        UsbDeviceInfo {
            vid,
            pid,
            locator: locator_for(vid, pid, serial.as_deref()),
            port_key: port_key_for(serial.as_deref(), location, registry_id),
            serial,
        },
        max_input,
        max_output,
    ))
}

/// One enumerated interface plus the report sizes `open` needs.
struct FoundDevice {
    info: UsbDeviceInfo,
    handle: DeviceHandle,
    max_input: usize,
    max_output: Option<usize>,
}

/// Every IOKit HID interface, with the device reference that keeps it alive.
fn collect_devices() -> Vec<FoundDevice> {
    let mut found = Vec::new();
    // SAFETY: every pointer is null-checked before use, and each IOKit reference
    // is released exactly once — the iterator and service here, the device by
    // the `DeviceHandle` handed back.
    unsafe {
        let matching = ffi::IOServiceMatching(c"IOHIDDevice".as_ptr());
        if matching.is_null() {
            return found;
        }
        // The matching dictionary is consumed by this call, including on error.
        let mut iterator: ffi::IoIterator = 0;
        if ffi::IOServiceGetMatchingServices(0, matching, &mut iterator) != KIORETURN_SUCCESS
            || iterator == 0
        {
            if iterator != 0 {
                ffi::IOObjectRelease(iterator);
            }
            return found;
        }

        let Some(keys) = PropertyKeys::new() else {
            ffi::IOObjectRelease(iterator);
            return found;
        };

        loop {
            let service = ffi::IOIteratorNext(iterator);
            if service == 0 {
                break;
            }
            let device = ffi::IOHIDDeviceCreate(ffi::kCFAllocatorDefault, service);
            if !device.is_null() {
                match device_info(device, service, &keys) {
                    Some((info, max_input, max_output)) => found.push(FoundDevice {
                        info,
                        handle: DeviceHandle(device),
                        max_input,
                        max_output,
                    }),
                    None => ffi::CFRelease(device as ffi::CFTypeRef),
                }
            }
            ffi::IOObjectRelease(service);
        }
        ffi::IOObjectRelease(iterator);
    }
    found
}

/// Enumerate the USB HID interfaces IOKit exposes to this user.
pub fn enumerate() -> Vec<UsbDeviceInfo> {
    collect_devices()
        .into_iter()
        .map(|found| found.info)
        .collect()
}

/// Callback context, owned by the reader thread for the life of the callback
/// registration.
struct ReportContext {
    reports: SyncSender<Vec<u8>>,
    /// Bytes IOKit may write into the registered buffer.
    buffer_len: usize,
    /// Set to stop the reader: by `HidrawDevice::drop`, or by the removal
    /// callback when the printer is unplugged.
    dead: Arc<AtomicBool>,
}

/// Copies one inbound report out of the IOKit buffer and hands it to a reader.
///
/// # Safety
/// `context` must be the live `ReportContext` given to
/// `IOHIDDeviceRegisterInputReportCallback`, and `report` must point to at least
/// `report_length` readable bytes.
unsafe extern "C" fn input_report(
    context: *mut c_void,
    result: ffi::IOReturn,
    _sender: *mut c_void,
    _report_type: ffi::IOHIDReportType,
    _report_id: u32,
    report: *mut u8,
    report_length: ffi::CFIndex,
) {
    if result != KIORETURN_SUCCESS || context.is_null() || report.is_null() {
        return;
    }
    let Ok(length) = usize::try_from(report_length) else {
        return;
    };
    // SAFETY: the reader thread keeps the context alive until it unregisters.
    let context = unsafe { &*(context as *const ReportContext) };
    let length = length.min(context.buffer_len);
    if length == 0 {
        return;
    }
    // SAFETY: the registration promise above covers the whole reported range,
    // and `buffer_len` is the length it was registered with.
    let data = unsafe { std::slice::from_raw_parts(report, length) }.to_vec();
    // A full queue means nobody is reading; dropping the report beats stalling
    // the run loop.
    let _ = context.reports.try_send(data);
}

/// Stops the reader as soon as the device goes away.
///
/// # Safety
/// Registered as an IOKit removal callback with the reader's `ReportContext`.
unsafe extern "C" fn device_removed(
    context: *mut c_void,
    _result: ffi::IOReturn,
    _sender: *mut c_void,
) {
    if !context.is_null() {
        // SAFETY: the reader thread keeps the context alive until it unregisters.
        let context = unsafe { &*(context as *const ReportContext) };
        context.dead.store(true, Ordering::Release);
    }
    // SAFETY: the callback runs on the reader thread's run loop, so the stop
    // lands on the loop that is actually pumping.
    unsafe { ffi::CFRunLoopStop(ffi::CFRunLoopGetCurrent()) };
}

/// Unregister everything pointing at `report` before it is freed.
///
/// # Safety
/// Must run on the reader thread while `report` is still allocated.
unsafe fn unregister(
    device: ffi::IOHIDDeviceRef,
    run_loop: ffi::CFRunLoopRef,
    report: *mut u8,
    report_len: usize,
) {
    unsafe {
        // Unschedule first: a report delivered to a cleared callback is a known
        // IOKit crash (hidapi #116).
        ffi::IOHIDDeviceUnscheduleFromRunLoop(device, run_loop, ffi::kCFRunLoopDefaultMode);
        ffi::IOHIDDeviceRegisterInputReportCallback(
            device,
            report,
            report_len as ffi::CFIndex,
            None,
            std::ptr::null_mut(),
        );
        ffi::IOHIDDeviceRegisterRemovalCallback(device, None, std::ptr::null_mut());
    }
}

fn read_loop(
    device: Arc<DeviceHandle>,
    reports: SyncSender<Vec<u8>>,
    ready: Sender<usize>,
    dead: Arc<AtomicBool>,
    max_input: usize,
) {
    // SAFETY: the run loop belongs to this thread, and the report buffer and
    // context outlive the callback registration by construction below.
    let run_loop = unsafe { ffi::CFRunLoopGetCurrent() };
    if run_loop.is_null() {
        return;
    }
    // Retain before publishing: `open` keeps this handle and must be able to
    // stop the loop even if this thread has already exited.
    // SAFETY: `run_loop` is this thread's live run loop.
    let handle = unsafe { ffi::CFRetain(run_loop as ffi::CFTypeRef) } as usize;

    let mut report = vec![0u8; max_input].into_boxed_slice();
    let mut context = Box::new(ReportContext {
        reports,
        buffer_len: report.len(),
        dead: Arc::clone(&dead),
    });
    // One address handed to both registrations; `Box` keeps it stable.
    let context_ptr = (&mut *context as *mut ReportContext).cast::<c_void>();

    // SAFETY: buffer, context and device all outlive the registration.
    unsafe {
        ffi::IOHIDDeviceRegisterInputReportCallback(
            device.0,
            report.as_mut_ptr(),
            report.len() as ffi::CFIndex,
            Some(input_report),
            context_ptr,
        );
        ffi::IOHIDDeviceRegisterRemovalCallback(device.0, Some(device_removed), context_ptr);
        ffi::IOHIDDeviceScheduleWithRunLoop(device.0, run_loop, ffi::kCFRunLoopDefaultMode);
    }

    if ready.send(handle).is_err() {
        // Nobody will stop or release us, so undo everything here.
        unsafe {
            unregister(device.0, run_loop, report.as_mut_ptr(), report.len());
            ffi::CFRelease(handle as ffi::CFTypeRef);
        }
        return;
    }

    // `CFRunLoopRun` would block until stopped, and a stop issued between
    // scheduling and entering the loop is lost — `Drop` would then hang joining
    // this thread. Bounded passes re-check the flag instead.
    while !dead.load(Ordering::Acquire) {
        // SAFETY: this thread owns the run loop and both the mode and the
        // timeout are valid for the call.
        unsafe {
            ffi::CFRunLoopRunInMode(ffi::kCFRunLoopDefaultMode, RUN_LOOP_SLICE, 1);
        }
    }

    // SAFETY: still on the reader thread, with both buffer and context alive.
    unsafe { unregister(device.0, run_loop, report.as_mut_ptr(), report.len()) };
    // The `CFRetain` above is now owned by `HidrawDevice`, which releases it.
}

/// A USB HID interface opened through IOKit.
pub(crate) struct HidrawDevice {
    device: Arc<DeviceHandle>,
    run_loop: RunLoopHandle,
    reader: Option<JoinHandle<()>>,
    reports: Mutex<Receiver<Vec<u8>>>,
    dead: Arc<AtomicBool>,
}

impl HidrawDevice {
    /// Open the interface named by a `usb://vid:pid[/serial]` locator.
    pub(crate) fn open(target: &str) -> Result<Self> {
        let selector = parse(target)
            .ok_or_else(|| Error::InvalidParam(format!("not a USB locator: {target}")))?;
        let base = locator_for(selector.vid, selector.pid, selector.serial);

        let mut candidates: Vec<_> = collect_devices()
            .into_iter()
            .filter(|found| matches(&found.info, selector.vid, selector.pid, selector.serial))
            .collect();
        // A composite device exposes several HID interfaces with the same
        // serial; the vendor one is the interface that takes a full 64-byte
        // output report. Only narrow when that leaves at least one match.
        if candidates.len() > 1
            && candidates
                .iter()
                .any(|found| found.max_output.is_some_and(|size| size >= HID_REPORT_SIZE))
        {
            candidates.retain(|found| found.max_output.is_some_and(|size| size >= HID_REPORT_SIZE));
        }
        let mut candidates = candidates.into_iter();
        let (info, handle, max_input) = match (candidates.next(), candidates.next()) {
            (None, _) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no USB HID device at {base}"),
                )));
            }
            (Some(_), Some(_)) if selector.serial.is_none() => {
                return Err(Error::InvalidParam(format!(
                    "{base} matches more than one USB HID device; use a serial-qualified locator"
                )));
            }
            (Some(found), _) => (found.info, found.handle, found.max_input),
        };

        // SAFETY: `handle` owns a live IOKit reference until it is moved into
        // the `Arc` below.
        let opened = unsafe { ffi::IOHIDDeviceOpen(handle.0, 0) };
        if opened != KIORETURN_SUCCESS {
            return Err(Error::Io(io::Error::other(format!(
                "IOHIDDeviceOpen({}) failed: 0x{opened:08x}",
                info.locator
            ))));
        }
        let device = Arc::new(handle);

        let (report_tx, report_rx) = mpsc::sync_channel(REPORT_QUEUE);
        let (ready_tx, ready_rx) = mpsc::channel();
        let dead = Arc::new(AtomicBool::new(false));
        let raw = device.0;
        let reader = {
            let device = Arc::clone(&device);
            let dead = Arc::clone(&dead);
            match thread::Builder::new()
                .name("hidraw-macos".into())
                .spawn(move || read_loop(device, report_tx, ready_tx, dead, max_input))
            {
                Ok(reader) => reader,
                Err(err) => {
                    // SAFETY: the closure never ran, so nothing else can be
                    // using the device.
                    unsafe { ffi::IOHIDDeviceClose(raw, 0) };
                    return Err(Error::Io(err));
                }
            }
        };

        let run_loop = match ready_rx.recv() {
            Ok(retained) => RunLoopHandle(retained),
            Err(_) => {
                dead.store(true, Ordering::Release);
                let _ = reader.join();
                // SAFETY: the reader is gone and nothing else holds the device.
                unsafe { ffi::IOHIDDeviceClose(device.0, 0) };
                return Err(Error::Io(io::Error::other(
                    "USB reader thread failed to start",
                )));
            }
        };

        Ok(Self {
            device,
            run_loop,
            reader: Some(reader),
            reports: Mutex::new(report_rx),
            dead,
        })
    }

    /// Write a HID output report, zero-padded and without a report ID.
    pub(crate) fn write_report(&self, data: &[u8]) -> Result<()> {
        if self.dead.load(Ordering::Acquire) {
            return Err(broken_pipe());
        }
        let report = report_payload(data);
        // SAFETY: the device is open and owned by `self`, and the buffer is
        // exactly `HID_REPORT_SIZE` bytes.
        let ret = unsafe {
            ffi::IOHIDDeviceSetReport(
                self.device.0,
                KIO_HID_REPORT_TYPE_OUTPUT,
                0,
                report.as_ptr(),
                HID_REPORT_SIZE as ffi::CFIndex,
            )
        };
        if ret != KIORETURN_SUCCESS {
            return Err(Error::Io(io::Error::other(format!(
                "IOHIDDeviceSetReport failed: 0x{ret:08x}"
            ))));
        }
        Ok(())
    }

    /// Read a HID input report (up to 64 bytes); `None` on timeout.
    pub(crate) fn read_report(&self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        let reports = self
            .reports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let started = Instant::now();
        loop {
            if self.dead.load(Ordering::Acquire) {
                return Err(broken_pipe());
            }
            match reports.try_recv() {
                Ok(report) => return Ok(Some(report)),
                Err(TryRecvError::Disconnected) => return Err(broken_pipe()),
                Err(TryRecvError::Empty) => {}
            }
            let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                return Ok(None);
            };
            // Wait in slices so an unplugged printer fails fast instead of after
            // the full response timeout.
            match reports.recv_timeout(remaining.min(READ_POLL)) {
                Ok(report) => return Ok(Some(report)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(broken_pipe()),
            }
        }
    }

    /// Discard queued input reports so a stale reply cannot answer the next
    /// command.
    pub(crate) fn drain(&self) -> Result<()> {
        if self.dead.load(Ordering::Acquire) {
            return Err(broken_pipe());
        }
        let reports = self
            .reports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            match reports.try_recv() {
                Ok(stale) => log::debug!(
                    "USB drained stale report: {:02x?}",
                    &stale[..stale.len().min(8)]
                ),
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => return Err(broken_pipe()),
            }
        }
    }
}

impl Drop for HidrawDevice {
    fn drop(&mut self) {
        self.dead.store(true, Ordering::Release);
        // SAFETY: the retain taken by the reader thread keeps this run loop
        // alive until the release below, even if the reader already exited
        // after a removal.
        unsafe { ffi::CFRunLoopStop(self.run_loop.0 as ffi::CFRunLoopRef) };
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        // SAFETY: the reader unregistered every callback before exiting, so
        // closing and releasing the device cannot race a write or a callback.
        unsafe {
            ffi::IOHIDDeviceClose(self.device.0, 0);
            ffi::CFRelease(self.run_loop.0 as ffi::CFTypeRef);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(serial: Option<&str>) -> UsbDeviceInfo {
        UsbDeviceInfo {
            vid: 0x1820,
            pid: 0x2073,
            serial: serial.map(str::to_string),
            port_key: String::new(),
            locator: String::new(),
        }
    }

    #[test]
    fn short_reports_are_zero_padded() {
        let payload = report_payload(&[0xC0, 0x40, 0x11]);
        assert_eq!(payload.len(), HID_REPORT_SIZE);
        assert_eq!(&payload[..3], &[0xC0, 0x40, 0x11]);
        assert!(payload[3..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn empty_reports_are_all_zero() {
        assert_eq!(report_payload(&[]), [0u8; HID_REPORT_SIZE]);
    }

    #[test]
    fn overlong_reports_are_truncated() {
        let payload = report_payload(&[0xA5; HID_REPORT_SIZE + 8]);
        assert_eq!(payload, [0xA5; HID_REPORT_SIZE]);
    }

    #[test]
    fn locator_carries_the_serial_only_when_there_is_one() {
        assert_eq!(locator_for(0x1820, 0x2073, None), "usb://1820:2073");
        assert_eq!(locator_for(0x1820, 0x2073, Some("")), "usb://1820:2073");
        assert_eq!(
            locator_for(0x1820, 0x2073, Some("T50M0001")),
            "usb://1820:2073/T50M0001"
        );
    }

    #[test]
    fn port_key_prefers_serial_then_location_then_registry() {
        assert_eq!(
            port_key_for(Some("T50M0001"), Some(0x0110_0000), 42),
            "T50M0001"
        );
        assert_eq!(
            port_key_for(Some(""), Some(0x0110_0000), 42),
            "loc-01100000"
        );
        // A zero LocationID is "unset", not a shared port identity.
        assert_eq!(port_key_for(None, Some(0), 42), "registry-000000000000002a");
        assert_eq!(port_key_for(None, None, 42), "registry-000000000000002a");
    }

    #[test]
    fn selection_needs_vid_pid_and_the_serial_when_given() {
        let printer = device(Some("T50M0001"));
        assert!(matches(&printer, 0x1820, 0x2073, None));
        assert!(matches(&printer, 0x1820, 0x2073, Some("T50M0001")));
        assert!(!matches(&printer, 0x1820, 0x2073, Some("T50M0002")));
        assert!(!matches(&printer, 0x1821, 0x2073, None));
        assert!(!matches(&device(None), 0x1820, 0x2073, Some("T50M0001")));
    }

    #[test]
    fn hidraw_device_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<HidrawDevice>();
    }
}
