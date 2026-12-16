// SPDX-License-Identifier: GPL-3.0-or-later
use crate::storage::Store;
use sha2::{Digest, Sha256};
use std::{
    io,
    mem::{size_of, zeroed},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{self, null, null_mut},
    sync::atomic::{AtomicBool, AtomicU16, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Devices::{DeviceAndDriverInstallation::*, HumanInterfaceDevice::*},
    Foundation::*,
    Storage::FileSystem::*,
    System::{IO::*, Threading::*},
};
use windows_sys::core::BOOL;

use super::{
    Collection, Fault, Transport,
    codec::Family,
    registry::{Caps, Registry},
};
const OLD_INSTANCE: &str = "Local\\ATK_Battery_Monitor_V02_single_instance";

fn handle(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // Each validated handle is newly returned by Win32 and owned here.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}
fn open(path: &[u16], access: u32, flags: u32) -> io::Result<OwnedHandle> {
    // Every path is a NUL-terminated SetupAPI device interface name.
    handle(unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        )
    })
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub fn prevent_parallel_instance() -> io::Result<OwnedHandle> {
    let name = wide(OLD_INSTANCE);
    // The legacy application's normal singleton uses this exact name.
    let raw = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let owned = handle(raw)?;
    if already_exists {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Exit the current ATK-Pulse instance from its tray before real HID validation.",
        ));
    }
    Ok(owned)
}
struct QueryLock(OwnedHandle);
impl QueryLock {
    fn acquire(vid: u16, pid: u16) -> Result<Self, Fault> {
        let name = wide(&format!("Local\\ATK_Pulse_{vid:04X}_{pid:04X}_query"));
        let lock =
            handle(unsafe { CreateMutexW(null(), 0, name.as_ptr()) }).map_err(|_| Fault::Io)?;
        match unsafe { WaitForSingleObject(lock.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(lock)),
            WAIT_TIMEOUT => Err(Fault::Busy),
            _ => Err(Fault::Io),
        }
    }
}
impl Drop for QueryLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0.as_raw_handle());
        }
    }
}
struct DeviceSet(HDEVINFO);
impl Drop for DeviceSet {
    fn drop(&mut self) {
        unsafe {
            SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

fn member_interface(set: &DeviceSet, dev: &mut SP_DEVINFO_DATA) -> Option<u16> {
    let mut storage = [0u16; 512];
    let ok = unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            set.0,
            dev,
            SPDRP_HARDWAREID,
            null_mut(),
            storage.as_mut_ptr().cast(),
            size_of::<[u16; 512]>() as u32,
            null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    for id in storage.split(|c| *c == 0).take_while(|id| !id.is_empty()) {
        let id = String::from_utf16_lossy(id).to_ascii_lowercase();
        if let Some((_, segment)) = id.split_once("&mi_")
            && let Some(hex) = segment.get(..2)
            && let Ok(n) = u16::from_str_radix(hex, 16)
        {
            return Some(n);
        }
    }
    None
}

fn interface_path(
    set: &DeviceSet,
    item: &mut SP_DEVICE_INTERFACE_DATA,
) -> io::Result<(Vec<u16>, SP_DEVINFO_DATA)> {
    let mut bytes = 0;
    unsafe {
        SetupDiGetDeviceInterfaceDetailW(set.0, item, null_mut(), 0, &mut bytes, null_mut());
    }
    if bytes < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(size_of::<u64>())];
    let detail = buffer
        .as_mut_ptr()
        .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    let mut dev = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..unsafe { zeroed() }
    };
    // SetupAPI writes at most 'bytes'. Its flexible DevicePath array starts after cbSize.
    unsafe {
        (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        if SetupDiGetDeviceInterfaceDetailW(set.0, item, detail, bytes, null_mut(), &mut dev) == 0 {
            return Err(io::Error::last_os_error());
        }
        let path = ptr::addr_of!((*detail).DevicePath).cast::<u16>();
        let units = std::slice::from_raw_parts(path, (bytes as usize - size_of::<u32>()) / 2);
        let last = units
            .iter()
            .position(|&unit| unit == 0)
            .ok_or_else(|| io::Error::other("Unterminated HID path"))?;
        Ok((units[..=last].to_vec(), dev))
    }
}

fn caps(h: HANDLE, interface: Option<u16>) -> Caps {
    let mut preparsed: PHIDP_PREPARSED_DATA = unsafe { zeroed() };
    let mut reported: HIDP_CAPS = unsafe { zeroed() };
    if !unsafe { HidD_GetPreparsedData(h, &mut preparsed) } {
        return Caps {
            interface,
            ..Default::default()
        };
    }
    let status = unsafe { HidP_GetCaps(preparsed, &mut reported) };
    unsafe {
        HidD_FreePreparsedData(preparsed);
    }
    // HIDP_STATUS_SUCCESS uses the HID parser facility, not numeric zero.
    if status != HIDP_STATUS_SUCCESS {
        return Caps {
            interface,
            ..Default::default()
        };
    }
    Caps {
        page: Some(reported.UsagePage),
        usage: Some(reported.Usage),
        interface,
        input: Some(reported.InputReportByteLength),
        output: Some(reported.OutputReportByteLength),
        feature: Some(reported.FeatureReportByteLength),
    }
}

fn uid(h: HANDLE, vid: u16, pid: u16, path: &[u16]) -> String {
    let mut serial = [0u16; 256];
    let ok = unsafe {
        HidD_GetSerialNumberString(
            h,
            serial.as_mut_ptr().cast(),
            size_of::<[u16; 256]>() as u32,
        )
    };
    let end = serial.iter().position(|&c| c == 0).unwrap_or(serial.len());
    let serial = String::from_utf16_lossy(&serial[..end]);
    let identity = if ok && !serial.trim().is_empty() {
        serial.trim().to_owned()
    } else {
        String::from_utf16_lossy(&path[..path.len() - 1])
    };
    let digest = Sha256::digest(identity.as_bytes());
    format!("{vid:04x}:{pid:04x}:{:x}", digest)[..26].to_owned()
}

pub struct Win32<'a> {
    registry: &'a Registry,
    cancel: Option<&'a AtomicBool>,
    debug: Option<HidDebug<'a>>,
}

#[derive(Default)]
struct Transfer {
    written: usize,
    skipped: usize,
    drained: usize,
}

// One Win32 instance spans a single poll, including a possible wireless retry
// and its optional identity lookup. Never persist paths, serials or raw frames.
struct HidDebug<'a> {
    store: &'a Store,
    query: &'a str,
    attempts: u8,
    entries: Vec<(crate::estimate::Time, String)>,
}

impl<'a> HidDebug<'a> {
    fn enabled(store: &'a Store, query: &'a str, flag: Option<&str>) -> Option<Self> {
        (flag == Some("1") && store.records_dir().is_some()).then(|| Self {
            store,
            query,
            attempts: 0,
            entries: Vec::new(),
        })
    }

    fn record(
        &mut self,
        target: &Collection,
        family: Family,
        wired: bool,
        identity: bool,
        transfer: &Transfer,
        result: &Result<Vec<u8>, Fault>,
    ) {
        if !identity {
            self.attempts += 1;
        }
        let retry = if self.attempts > 1 { "-2" } else { "" };
        let command = if identity { "cid_mid" } else { "battery" };
        let (len, outcome) = match result {
            Err(error) => (0, error.name()),
            Ok(frame) if identity => (frame.len(), "success"),
            Ok(frame) => (
                frame.len(),
                family.parse(frame, wired).err().unwrap_or("success"),
            ),
        };
        let message = format!(
            "DEBUG HID query={}{} device={:04X}:{:04X} protocol={family:?} wired={wired} command={command} feature={} drained={} write_len={} skipped={} read_len={len} outcome={outcome}",
            self.query,
            retry,
            target.vid,
            target.pid,
            family.feature(),
            transfer.drained,
            transfer.written,
            transfer.skipped,
        );
        self.entries
            .push((chrono::Local::now().fixed_offset(), message));
    }
}

impl Drop for HidDebug<'_> {
    fn drop(&mut self) {
        // Keep filesystem access out of the bounded HID read and retry paths.
        for (at, message) in &self.entries {
            let _ = self.store.log(*at, message);
        }
    }
}

impl<'a> Win32<'a> {
    pub fn new(registry: &'a Registry, cancel: Option<&'a AtomicBool>) -> Self {
        Self {
            registry,
            cancel,
            debug: None,
        }
    }

    pub(super) fn with_debug(mut self, store: &'a Store, query: &'a str) -> Self {
        self.debug = HidDebug::enabled(
            store,
            query,
            std::env::var("ATK_PULSE_DEBUG").ok().as_deref(),
        );
        self
    }

    fn exchange(
        &mut self,
        target: &Collection,
        family: Family,
        wired: bool,
        identity: bool,
    ) -> Result<Vec<u8>, Fault> {
        let mut transfer = Transfer::default();
        let result = self.transfer(target, family, wired, identity, &mut transfer);
        if let Some(debug) = &mut self.debug {
            debug.record(target, family, wired, identity, &transfer, &result);
        }
        result
    }

    fn transfer(
        &self,
        target: &Collection,
        family: Family,
        wired: bool,
        identity: bool,
        transfer: &mut Transfer,
    ) -> Result<Vec<u8>, Fault> {
        if self.cancelled() {
            return Err(Fault::Cancelled);
        }
        if !self.registry.rules(target.vid, target.pid).any(|rule| {
            rule.family == Some(family) && rule.wired == wired && rule.caps.matches(target.caps)
        }) {
            return Err(Fault::Changed);
        }
        let mut request = if identity {
            if wired {
                return Err(Fault::Io);
            }
            family.identity_request(wired).ok_or(Fault::Io)?
        } else {
            family.request(wired)
        };
        if family == Family::Nearlink {
            static SEQUENCE: AtomicU16 = AtomicU16::new(0);
            let previous = SEQUENCE
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                    Some(value.wrapping_add(1).max(1))
                })
                .unwrap();
            request[1..3].copy_from_slice(&previous.wrapping_add(1).max(1).to_le_bytes());
        }

        let _lock = QueryLock::acquire(target.vid, target.pid)?;
        if self.cancelled() {
            return Err(Fault::Cancelled);
        }
        let io = open(
            &target.path,
            GENERIC_READ | GENERIC_WRITE,
            FILE_FLAG_OVERLAPPED,
        )
        .map_err(|_| Fault::Open)?;
        let h = io.as_raw_handle();
        let mut frame = vec![
            0u8;
            usize::from(target.caps.input.unwrap_or(family.reply_len() as u16))
                .max(family.reply_len())
        ];
        if !identity {
            for _ in 0..4 {
                if self.cancelled() {
                    return Err(Fault::Cancelled);
                }
                if read(h, &mut frame, 30).ok().flatten().is_none() {
                    break;
                }
                transfer.drained += 1;
            }
        }
        if self.cancelled() {
            return Err(Fault::Cancelled);
        }
        if family.feature() {
            // The only feature report is the allow-listed Holtek read command.
            if !unsafe { HidD_SetFeature(h, request.as_ptr().cast(), request.len() as u32) } {
                return Err(Fault::Write);
            }
            transfer.written = request.len();
        } else {
            transfer.written = write(h, &request, 250)
                .map_err(|_| Fault::Write)?
                .unwrap_or_default();
            if transfer.written != request.len() {
                return Err(Fault::Write);
            }
        }
        let (delay, budget) = if identity {
            (20, 250)
        } else if family.feature() {
            (50, 700)
        } else {
            (50, 1000)
        };
        thread::sleep(Duration::from_millis(delay));
        let timeout = Duration::from_millis(budget);
        let start = Instant::now();
        while let Some(remaining) = timeout.checked_sub(start.elapsed()) {
            if self.cancelled() {
                return Err(Fault::Cancelled);
            }
            let Some(count) = read(h, &mut frame, remaining.as_millis().clamp(1, 200) as u32)
                .map_err(|_| Fault::Read)?
            else {
                continue;
            };
            if self.cancelled() {
                return Err(Fault::Cancelled);
            }
            let raw = &frame[..count];
            // Win32 includes the zero report ID for unnumbered Holtek reports.
            let resolved = if family.feature() {
                raw.strip_prefix(&[0]).unwrap_or(raw)
            } else {
                raw
            };
            let matches = if identity {
                family.parse_identity(resolved).is_some()
            } else {
                family.accepts(resolved, wired)
            };
            if matches {
                return Ok(resolved.to_vec());
            }
            transfer.skipped += 1;
            if transfer.skipped >= 16 {
                break;
            }
        }
        Err(Fault::Timeout)
    }
}

fn is_ecosystem(h: HANDLE, vid: u16) -> bool {
    if matches!(vid, 0x373B | 0x3554 | 0x391D) {
        return true;
    }
    fn contains_keyword(buf: &[u16]) -> bool {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let name = String::from_utf16_lossy(&buf[..end]).to_ascii_lowercase();
        ["atk", "vxe", "vgn", "dragonfly", "blazing"]
            .iter()
            .any(|word| name.contains(word))
    }
    let mut name = [0u16; 128];
    if unsafe { HidD_GetProductString(h, name.as_mut_ptr().cast(), size_of::<[u16; 128]>() as u32) }
        && contains_keyword(&name)
    {
        return true;
    }
    name.fill(0);
    let read = unsafe {
        HidD_GetManufacturerString(h, name.as_mut_ptr().cast(), size_of::<[u16; 128]>() as u32)
    };
    read && contains_keyword(&name)
}

impl Transport for Win32<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn enumerate(&mut self) -> io::Result<Vec<Collection>> {
        let mut guid = unsafe { zeroed() };
        unsafe {
            HidD_GetHidGuid(&mut guid);
        }
        let raw = unsafe {
            SetupDiGetClassDevsW(
                &guid,
                null(),
                null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        if raw == INVALID_HANDLE_VALUE as HDEVINFO {
            return Err(io::Error::last_os_error());
        }
        let set = DeviceSet(raw);
        let mut result = Vec::new();
        for index in 0.. {
            if self.cancelled() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let mut item = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..unsafe { zeroed() }
            };
            if unsafe { SetupDiEnumDeviceInterfaces(set.0, null(), &guid, index, &mut item) } == 0 {
                if unsafe { GetLastError() } == ERROR_NO_MORE_ITEMS {
                    break;
                }
                return Err(io::Error::last_os_error());
            }
            let Ok((path, mut dev)) = interface_path(&set, &mut item) else {
                continue;
            };
            let Ok(metadata) = open(&path, 0, 0) else {
                continue;
            };
            let h = metadata.as_raw_handle();
            let mut attr = HIDD_ATTRIBUTES {
                Size: size_of::<HIDD_ATTRIBUTES>() as u32,
                ..unsafe { zeroed() }
            };
            if !unsafe { HidD_GetAttributes(h, &mut attr) } {
                continue;
            }
            let (vid, pid) = (attr.VendorID, attr.ProductID);
            if self.registry.is_excluded(vid, pid)
                || (!self.registry.known(vid, pid) && !is_ecosystem(h, vid))
            {
                continue;
            }
            // Descriptor attributes use the zero-access handle even for pending
            // and unknown ecosystem devices. Only queryable registry IDs get an UID.
            let device_uid = self
                .registry
                .rules(vid, pid)
                .next()
                .map(|_| uid(h, vid, pid, &path));
            result.push(Collection {
                vid,
                pid,
                path,
                uid: device_uid,
                caps: caps(h, member_interface(&set, &mut dev)),
            });
        }
        Ok(result)
    }

    fn transact(
        &mut self,
        target: &Collection,
        family: Family,
        wired: bool,
    ) -> Result<Vec<u8>, Fault> {
        self.exchange(target, family, wired, false)
    }

    fn identify(
        &mut self,
        target: &Collection,
        family: Family,
        wired: bool,
    ) -> Result<(u32, u32), Fault> {
        let frame = self.exchange(target, family, wired, true)?;
        family.parse_identity(&frame).ok_or(Fault::Io)
    }
}

fn overlapped(
    h: HANDLE,
    timeout: u32,
    start: impl FnOnce(*mut OVERLAPPED) -> BOOL,
) -> io::Result<Option<usize>> {
    let event = handle(unsafe { CreateEventW(null(), 1, 0, null()) })?;
    let mut operation = OVERLAPPED {
        hEvent: event.as_raw_handle(),
        ..unsafe { zeroed() }
    };
    if start(&mut operation) == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(err);
        }
        let wait = unsafe { WaitForSingleObject(event.as_raw_handle(), timeout) };
        if wait != WAIT_OBJECT_0 {
            let wait_error = io::Error::last_os_error();
            let mut count = 0;
            // Wait for cancellation to complete before releasing the buffer or OVERLAPPED.
            unsafe {
                CancelIoEx(h, &operation);
                GetOverlappedResult(h, &operation, &mut count, 1);
            }
            return if wait == WAIT_TIMEOUT {
                Ok(None)
            } else {
                Err(wait_error)
            };
        }
    }
    let mut count = 0;
    if unsafe { GetOverlappedResult(h, &operation, &mut count, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(count as usize))
}

fn read(h: HANDLE, buf: &mut [u8], ms: u32) -> io::Result<Option<usize>> {
    overlapped(h, ms, |op| unsafe {
        ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, null_mut(), op)
    })
}
fn write(h: HANDLE, buf: &[u8], ms: u32) -> io::Result<Option<usize>> {
    overlapped(h, ms, |op| unsafe {
        WriteFile(h, buf.as_ptr(), buf.len() as u32, null_mut(), op)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{live::codec::compx_frame, storage::tests::fixture};
    use std::fs;

    #[test]
    fn cancelled_transport_respects_process_debug_flag_without_opening_hid() -> crate::Result<()> {
        let root = fixture()?;
        let records = root.join("records");
        let store = Store::new(root.join("old"), None, Some(records.clone()));
        let registry = Registry::load()?;
        let cancelled = AtomicBool::new(true);
        let target = Collection {
            path: wide("unregistered"),
            uid: None,
            vid: 0,
            pid: 0,
            caps: Caps::default(),
        };
        let result = Win32::new(&registry, Some(&cancelled))
            .with_debug(&store, "cancel-test")
            .transact(&target, Family::Nordic52, false);
        assert_eq!(result, Err(Fault::Cancelled));
        if std::env::var("ATK_PULSE_DEBUG").as_deref() == Ok("1") {
            let text = fs::read_to_string(records.join("app.log"))?;
            assert!(text.contains("query=cancel-test"));
            assert!(text.contains("write_len=0 skipped=0 read_len=0 outcome=cancelled"));
        } else {
            assert!(!records.exists());
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn hid_debug_is_opt_in_and_never_targets_read_only_input() -> crate::Result<()> {
        let root = fixture()?;
        let old = root.join("original");
        let records = root.join("records");
        let store = Store::new(old.clone(), None, Some(records.clone()));
        for value in [None, Some(""), Some("0"), Some("true"), Some(" 1")] {
            assert!(HidDebug::enabled(&store, "test", value).is_none());
        }
        let read_only = Store::new(old, None, None);
        assert!(HidDebug::enabled(&read_only, "test", Some("1")).is_none());
        assert!(fs::read_dir(&root)?.next().is_none());
        fs::remove_dir(root)?;
        Ok(())
    }

    #[test]
    fn hid_debug_traces_retry_and_optional_lookup_without_identifiers() -> crate::Result<()> {
        let root = fixture()?;
        let old = root.join("original");
        let records = root.join("records");
        let store = Store::new(old.clone(), None, Some(records.clone()));
        let target = Collection {
            path: wide("private-hid-path"),
            uid: Some("private-device-id".into()),
            vid: 0x373b,
            pid: 0x11d9,
            caps: Caps::default(),
        };
        let mut log = HidDebug::enabled(&store, "q001", Some("1")).unwrap();
        let stats = Transfer {
            written: 17,
            skipped: 3,
            drained: 2,
        };
        log.record(
            &target,
            Family::Nordic52,
            true,
            false,
            &stats,
            &Err(Fault::Timeout),
        );
        log.record(
            &target,
            Family::Nordic52,
            false,
            false,
            &stats,
            &Ok(compx_frame(70, 3940, 0)),
        );
        log.record(
            &target,
            Family::Nordic52,
            false,
            true,
            &stats,
            &Ok(b"private-serial".to_vec()),
        );
        assert!(!records.exists());
        drop(log);
        let text = fs::read_to_string(records.join("app.log"))?;
        assert_eq!(text.lines().count(), 3);
        assert!(text.contains("query=q001 device=373B:11D9"));
        assert!(text.contains("drained=2 write_len=17 skipped=3 read_len=0 outcome=timeout"));
        assert_eq!(text.matches("query=q001-2 ").count(), 2);
        assert!(text.contains("read_len=17 outcome=success"));
        assert!(text.contains("command=cid_mid"));
        assert!(!text.contains("private"));
        assert_eq!(fs::read_dir(&records)?.count(), 1);
        assert!(!old.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
