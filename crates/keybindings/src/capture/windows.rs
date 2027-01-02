//! Raw HID (SetupAPI, hid.dll) for sticks, throttles and pedals, XInput for
//! Xbox compatible pads. The game names inputs after HID usages too.

use super::logic::*;
use super::{Listening, Motion};
use anyhow::{Context, Result};
use sctoolbox_core::keybinding::{ConnectedDevice, ProductId};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_BUTTON_CAPS, HIDP_CAPS, HIDP_DATA, HIDP_STATUS_SUCCESS, HIDP_VALUE_CAPS,
    HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid, HidD_GetPreparsedData, HidD_GetProductString,
    HidP_GetButtonCaps, HidP_GetCaps, HidP_GetData, HidP_GetValueCaps, HidP_Input, HidP_MaxDataListLength,
    PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, ERROR_SUCCESS, GENERIC_READ, HANDLE, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadFile,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};
use windows::core::{HRESULT, PCWSTR};

/// Reports received during this window after opening a device only establish the baseline
/// (held buttons / hats, axis rest values) and never fire.
const WARM_UP: Duration = Duration::from_millis(250);
/// Read timeout used to poll the stop flag.
const READ_TIMEOUT_MS: u32 = 100;
/// How often newly connected HID devices are picked up.
const RESCAN_INTERVAL: Duration = Duration::from_secs(2);
const XINPUT_POLL: Duration = Duration::from_millis(8);
/// Disconnected XInput slots are expensive to poll; only re-check them this often.
const XINPUT_DISCONNECTED_POLL: Duration = Duration::from_secs(1);

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct DeviceSet(HDEVINFO);

impl Drop for DeviceSet {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

struct PreparsedData(PHIDP_PREPARSED_DATA);

impl Drop for PreparsedData {
    fn drop(&mut self) {
        if self.0.0 != 0 {
            unsafe {
                let _ = HidD_FreePreparsedData(self.0);
            }
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_hid(path: &str, access: u32, flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<OwnedHandle> {
    let wide = to_wide(path);
    let handle = unsafe {
        CreateFileW(PCWSTR(wide.as_ptr()), access, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, flags, None)
    }?;
    Ok(OwnedHandle(handle))
}

fn enumerate_hid_paths() -> Result<Vec<String>> {
    let guid = unsafe { HidD_GetHidGuid() };
    let set = unsafe {
        SetupDiGetClassDevsW(Some(&guid as *const _), PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE)
    }?;
    let set = DeviceSet(set);

    let mut paths = Vec::new();
    for index in 0.. {
        let mut iface =
            SP_DEVICE_INTERFACE_DATA { cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
        if unsafe { SetupDiEnumDeviceInterfaces(set.0, None, &guid, index, &mut iface) }.is_err() {
            break; // ERROR_NO_MORE_ITEMS
        }
        let mut required = 0u32;
        let _ = unsafe { SetupDiGetDeviceInterfaceDetailW(set.0, &iface, None, 0, Some(&mut required), None) };
        if (required as usize) < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
            continue;
        }
        // u32 backing storage keeps the struct aligned.
        let mut buf = vec![0u32; (required as usize).div_ceil(4)];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        unsafe {
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }
        if unsafe { SetupDiGetDeviceInterfaceDetailW(set.0, &iface, Some(detail), required, None, None) }.is_err() {
            continue;
        }
        let path = unsafe {
            let start = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let offset = start as usize - detail as usize;
            let max_chars = (required as usize).saturating_sub(offset) / 2;
            let chars = std::slice::from_raw_parts(start, max_chars);
            let len = chars.iter().position(|&c| c == 0).unwrap_or(max_chars);
            String::from_utf16_lossy(&chars[..len])
        };
        if !path.is_empty() {
            paths.push(path);
        }
    }
    Ok(paths)
}

#[derive(Debug, Clone)]
enum ValueRole {
    Axis(String),
    /// 1-based hat index.
    Hat(u32),
}

#[derive(Debug, Clone)]
struct ButtonSpec {
    data_index: u16,
    usage: u16,
    report_id: u8,
}

#[derive(Debug, Clone)]
struct ValueSpec {
    data_index: u16,
    range: ValueRange,
    role: ValueRole,
}

#[derive(Debug, Clone)]
struct HidDeviceDesc {
    path: String,
    device: ConnectedDevice,
    input_report_len: usize,
    buttons: Vec<ButtonSpec>,
    values: Vec<ValueSpec>,
}

fn product_string(handle: HANDLE) -> Option<String> {
    let mut buf = [0u16; 256];
    let ok = unsafe { HidD_GetProductString(handle, buf.as_mut_ptr() as *mut _, size_of_val(&buf) as u32) };
    if !ok {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let name = String::from_utf16_lossy(&buf[..len]).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Reads attributes and capabilities of an open HID interface. Returns `None` for devices
/// that are not joystick-like.
fn describe(handle: HANDLE, path: &str) -> Option<(HidDeviceDesc, PreparsedData)> {
    let mut ppd = PHIDP_PREPARSED_DATA::default();
    if !unsafe { HidD_GetPreparsedData(handle, &mut ppd) } {
        return None;
    }
    let ppd = PreparsedData(ppd);

    let mut caps = HIDP_CAPS::default();
    if unsafe { HidP_GetCaps(ppd.0, &mut caps) } != HIDP_STATUS_SUCCESS {
        return None;
    }
    if !is_controller(caps.UsagePage, caps.Usage) {
        return None;
    }

    let mut attrs = HIDD_ATTRIBUTES { Size: size_of::<HIDD_ATTRIBUTES>() as u32, ..Default::default() };
    if !unsafe { HidD_GetAttributes(handle, &mut attrs) } {
        return None;
    }

    let mut button_caps = vec![HIDP_BUTTON_CAPS::default(); caps.NumberInputButtonCaps as usize];
    let mut len = caps.NumberInputButtonCaps;
    if len > 0
        && unsafe { HidP_GetButtonCaps(HidP_Input, button_caps.as_mut_ptr(), &mut len, ppd.0) } == HIDP_STATUS_SUCCESS
    {
        button_caps.truncate(len as usize);
    } else {
        button_caps.clear();
    }

    let mut value_caps = vec![HIDP_VALUE_CAPS::default(); caps.NumberInputValueCaps as usize];
    let mut len = caps.NumberInputValueCaps;
    if len > 0
        && unsafe { HidP_GetValueCaps(HidP_Input, value_caps.as_mut_ptr(), &mut len, ppd.0) } == HIDP_STATUS_SUCCESS
    {
        value_caps.truncate(len as usize);
    } else {
        value_caps.clear();
    }

    let mut buttons = Vec::new();
    for cap in button_caps.iter().filter(|c| c.UsagePage == USAGE_PAGE_BUTTON) {
        let (usage_min, usage_max, data_min) = unsafe {
            if cap.IsRange {
                let r = cap.Anonymous.Range;
                (r.UsageMin, r.UsageMax, r.DataIndexMin)
            } else {
                let n = cap.Anonymous.NotRange;
                (n.Usage, n.Usage, n.DataIndex)
            }
        };
        if usage_max < usage_min {
            continue;
        }
        for k in 0..=(usage_max - usage_min) {
            buttons.push(ButtonSpec {
                data_index: data_min.wrapping_add(k),
                usage: usage_min + k,
                report_id: cap.ReportID,
            });
        }
    }

    // (usage, data index, range) of every generic desktop axis / hat, in descriptor order.
    let mut raw_values: Vec<(u16, u16, ValueRange)> = Vec::new();
    for cap in value_caps.iter().filter(|c| c.UsagePage == USAGE_PAGE_GENERIC_DESKTOP) {
        let range = ValueRange::new(cap.LogicalMin, cap.LogicalMax, cap.BitSize);
        let (usage_min, usage_max, data_min) = unsafe {
            if cap.IsRange {
                let r = cap.Anonymous.Range;
                (r.UsageMin, r.UsageMax, r.DataIndexMin)
            } else {
                let n = cap.Anonymous.NotRange;
                (n.Usage, n.Usage, n.DataIndex)
            }
        };
        if usage_max < usage_min {
            continue;
        }
        for k in 0..=(usage_max - usage_min) {
            let usage = usage_min + k;
            if is_axis_usage(usage) || usage == USAGE_HAT {
                raw_values.push((usage, data_min.wrapping_add(k), range));
            }
        }
    }

    let axis_usages: Vec<u16> = raw_values.iter().filter(|(u, _, _)| *u != USAGE_HAT).map(|(u, _, _)| *u).collect();
    let mut axis_names = assign_axis_names(&axis_usages).into_iter();
    let mut values = Vec::new();
    let mut hat_count = 0u32;
    for (usage, data_index, range) in raw_values {
        let role = if usage == USAGE_HAT {
            hat_count += 1;
            Some(ValueRole::Hat(hat_count))
        } else {
            axis_names.next().flatten().map(ValueRole::Axis)
        };
        if let Some(role) = role {
            values.push(ValueSpec { data_index, range, role });
        }
    }

    let name = product_string(handle).unwrap_or_else(|| format!("{:04X}:{:04X}", attrs.VendorID, attrs.ProductID));

    Some((
        HidDeviceDesc {
            path: path.to_string(),
            device: ConnectedDevice {
                id: stable_device_id(path),
                name,
                product: ProductId { vendor: attrs.VendorID, product: attrs.ProductID },
                is_xinput: false,
            },
            input_report_len: caps.InputReportByteLength as usize,
            buttons,
            values,
        },
        ppd,
    ))
}

fn enumerate_hid_joysticks() -> Result<Vec<HidDeviceDesc>> {
    let mut out = Vec::new();
    for path in enumerate_hid_paths()? {
        if is_xinput_hid_path(&path) {
            continue;
        }
        // Access 0: attributes / caps only, works even for devices opened exclusively.
        let Ok(handle) = open_hid(&path, 0, FILE_FLAGS_AND_ATTRIBUTES(0)) else {
            continue;
        };
        if let Some((desc, _ppd)) = describe(handle.0, &path) {
            out.push(desc);
        }
    }
    Ok(out)
}

fn xinput_state(slot: u32) -> Option<XINPUT_STATE> {
    let mut state = XINPUT_STATE::default();
    (unsafe { XInputGetState(slot, &mut state) } == ERROR_SUCCESS.0).then_some(state)
}

fn pad(slot: u32) -> ConnectedDevice {
    ConnectedDevice {
        id: format!("xinput{slot}"),
        name: format!("Xbox Controller {}", slot + 1),
        product: ProductId { vendor: 0, product: 0 },
        is_xinput: true,
    }
}

pub fn connected() -> Result<Vec<ConnectedDevice>> {
    let sticks = enumerate_hid_joysticks()?.into_iter().map(|d| d.device);
    Ok(sticks.chain((0..4).filter(|slot| xinput_state(*slot).is_some()).map(pad)).collect())
}

/// A thread for the pads, one that looks for sticks, and one per stick.
pub fn listen(listening: Arc<Listening>) -> Result<()> {
    let thread = |name: &str| std::thread::Builder::new().name(name.into());
    let pads = listening.clone();
    thread("pads").spawn(move || run_xinput(&pads))?;
    thread("sticks").spawn(move || watch_sticks(&listening))?;
    Ok(())
}

pub fn is_running(name: &str) -> bool {
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return false;
    };
    let snapshot = OwnedHandle(snapshot);
    let mut process = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut process) }.is_ok();
    while more {
        let file = &process.szExeFile;
        let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
        if String::from_utf16_lossy(&file[..len]).eq_ignore_ascii_case(name) {
            return true;
        }
        more = unsafe { Process32NextW(snapshot.0, &mut process) }.is_ok();
    }
    false
}

fn watch_sticks(listening: &Arc<Listening>) {
    let open: Arc<Mutex<HashSet<String>>> = Arc::default();
    while listening.goes_on() {
        let sticks = enumerate_hid_joysticks()
            .inspect_err(|error| tracing::warn!(%error, "listing HID devices"))
            .unwrap_or_default();
        for stick in sticks {
            if !open.lock().unwrap_or_else(PoisonError::into_inner).insert(stick.path.clone()) {
                continue;
            }
            let (path, listening, now_open) = (stick.path.clone(), listening.clone(), open.clone());
            let read = move || {
                if let Err(error) = run_hid_device(&listening, &stick) {
                    tracing::warn!(%error, name = stick.device.name, "stick not read");
                }
                now_open.lock().unwrap_or_else(PoisonError::into_inner).remove(&stick.path);
            };
            if let Err(error) = std::thread::Builder::new().name("stick".into()).spawn(read) {
                tracing::warn!(%error, "no thread for a stick");
                open.lock().unwrap_or_else(PoisonError::into_inner).remove(&path);
            }
        }
        listening.sleep(RESCAN_INTERVAL);
    }
}

struct HidReader<'a> {
    desc: &'a HidDeviceDesc,
    button_by_index: HashMap<u16, usize>,
    value_by_index: HashMap<u16, usize>,
    pressed: Vec<bool>,
    axes: Vec<AxisDetector>,
    hats: Vec<HatTracker>,
}

impl<'a> HidReader<'a> {
    fn new(desc: &'a HidDeviceDesc) -> Self {
        Self {
            desc,
            button_by_index: desc.buttons.iter().enumerate().map(|(i, b)| (b.data_index, i)).collect(),
            value_by_index: desc.values.iter().enumerate().map(|(i, v)| (v.data_index, i)).collect(),
            pressed: vec![false; desc.buttons.len()],
            axes: desc.values.iter().map(|v| AxisDetector::new(v.range.min as f64, v.range.max as f64)).collect(),
            hats: vec![HatTracker::default(); desc.values.len()],
        }
    }

    fn process(&mut self, data: &[HIDP_DATA], report_id: u8, warm_up: bool, listening: &Listening) {
        let mut down = vec![false; self.pressed.len()];
        for item in data {
            if let Some(&i) = self.button_by_index.get(&item.DataIndex) {
                down[i] = unsafe { item.Anonymous.On };
            } else if let Some(&i) = self.value_by_index.get(&item.DataIndex) {
                let spec = &self.desc.values[i];
                let raw = unsafe { item.Anonymous.RawValue };
                let v = spec.range.decode(raw);
                match &spec.role {
                    ValueRole::Axis(name) => {
                        if warm_up {
                            self.axes[i].set_rest(v as f64);
                        } else if let Some((value, far)) = self.axes[i].turn(v as f64) {
                            listening.emit(&self.desc.device, name.clone(), Motion::Turn { value, far });
                        }
                    }
                    ValueRole::Hat(n) => {
                        let change = self.hats[i].feed(hat_position(v, &spec.range));
                        let edges = [(change.released, Motion::Release), (change.pressed, Motion::Press)];
                        for (direction, motion) in edges {
                            if let Some(direction) = direction.filter(|_| !warm_up) {
                                listening.emit(&self.desc.device, hat_token(*n, direction), motion);
                            }
                        }
                    }
                }
            }
        }
        // Buttons only change state for the report they belong to.
        for (i, spec) in self.desc.buttons.iter().enumerate() {
            if spec.report_id != report_id {
                continue;
            }
            if down[i] && !self.pressed[i] && !warm_up {
                listening.emit(&self.desc.device, button_token(spec.usage), Motion::Press);
            }
            if !down[i] && self.pressed[i] && !warm_up {
                listening.emit(&self.desc.device, button_token(spec.usage), Motion::Release);
            }
            self.pressed[i] = down[i];
        }
    }
}

fn run_hid_device(listening: &Listening, listed: &HidDeviceDesc) -> Result<()> {
    let handle = open_hid(&listed.path, GENERIC_READ.0, FILE_FLAG_OVERLAPPED).context("opening it")?;
    let (desc, ppd) = describe(handle.0, &listed.path).context("its capabilities changed")?;
    if desc.input_report_len == 0 {
        return Ok(());
    }
    let event = OwnedHandle(unsafe { CreateEventW(None, true, false, PCWSTR::null()) }?);

    let max_data = unsafe { HidP_MaxDataListLength(HidP_Input, ppd.0) } as usize;
    let mut data = vec![HIDP_DATA::default(); max_data.max(1)];
    let mut report = vec![0u8; desc.input_report_len];
    let mut reader = HidReader::new(&desc);
    let opened = Instant::now();
    let timeout = HRESULT::from_win32(WAIT_TIMEOUT.0);

    let mut overlapped = OVERLAPPED::default();
    let mut pending = false;
    let mut result = Ok(());
    while listening.goes_on() {
        if !pending {
            overlapped = OVERLAPPED { hEvent: event.0, ..Default::default() };
            match unsafe { ReadFile(handle.0, Some(report.as_mut_slice()), None, Some(&mut overlapped as *mut _)) } {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                Err(e) => {
                    result = Err(e.into());
                    break;
                }
            }
            pending = true;
        }
        let mut read = 0u32;
        match unsafe { GetOverlappedResultEx(handle.0, &overlapped, &mut read, READ_TIMEOUT_MS, false) } {
            Ok(()) => pending = false,
            Err(e) if e.code() == timeout => continue,
            Err(e) => {
                // Typically ERROR_DEVICE_NOT_CONNECTED after unplugging.
                pending = false;
                result = Err(e.into());
                break;
            }
        }
        let read = (read as usize).min(report.len());
        if read == 0 {
            continue;
        }
        let mut len = data.len() as u32;
        let status = unsafe { HidP_GetData(HidP_Input, data.as_mut_ptr(), &mut len, ppd.0, &mut report[..read]) };
        if status != HIDP_STATUS_SUCCESS {
            continue;
        }
        let warm_up = opened.elapsed() < WARM_UP;
        let report_id = report[0];
        reader.process(&data[..len as usize], report_id, warm_up, listening);
    }

    if pending {
        unsafe {
            let _ = CancelIoEx(handle.0, Some(&overlapped as *const _));
            let mut read = 0u32;
            // Wait for the cancelled read so the kernel no longer references `report`.
            let _ = GetOverlappedResult(handle.0, &overlapped, &mut read, true);
        }
    }
    drop(ppd);
    if result.is_err() {
        listening.emit(&desc.device, "", Motion::Gone);
    }
    result
}

#[derive(Default)]
struct XInputSlot {
    connected: bool,
    last_check: Option<Instant>,
    /// From the previous poll; `None` until there was one.
    buttons: Option<u16>,
    triggers: (bool, bool),
    sticks: Vec<AxisDetector>,
}

fn run_xinput(listening: &Listening) {
    let mut slots: Vec<XInputSlot> = (0..4).map(|_| XInputSlot::default()).collect();
    while listening.goes_on() {
        let now = Instant::now();
        for (slot_index, slot) in slots.iter_mut().enumerate() {
            if !slot.connected && slot.last_check.is_some_and(|t| now.duration_since(t) < XINPUT_DISCONNECTED_POLL) {
                continue;
            }
            slot.last_check = Some(now);
            let Some(state) = xinput_state(slot_index as u32) else {
                if slot.connected {
                    listening.emit(&pad(slot_index as u32), "", Motion::Gone);
                }
                *slot = XInputSlot { last_check: Some(now), ..Default::default() };
                continue;
            };
            slot.connected = true;
            let now = state.Gamepad;
            let buttons = now.wButtons.0;
            let triggers = (xinput_trigger_pressed(now.bLeftTrigger), xinput_trigger_pressed(now.bRightTrigger));
            let sticks = [now.sThumbLX, now.sThumbLY, now.sThumbRX, now.sThumbRY];

            let device = pad(slot_index as u32);
            let emit = |input: &str, motion| listening.emit(&device, input, motion);
            let edge = |down| if down { Motion::Press } else { Motion::Release };

            match slot.buttons {
                None => {
                    // First poll: baseline only.
                    slot.sticks = sticks
                        .iter()
                        .map(|&v| {
                            let mut d = AxisDetector::new(i16::MIN as f64, i16::MAX as f64);
                            d.set_rest(v as f64);
                            d
                        })
                        .collect();
                }
                Some(prev) => {
                    for token in xinput_pressed_edges(prev, buttons) {
                        emit(token, Motion::Press);
                    }
                    for token in xinput_released_edges(prev, buttons) {
                        emit(token, Motion::Release);
                    }
                    if triggers.0 != slot.triggers.0 {
                        emit("triggerl_btn", edge(triggers.0));
                    }
                    if triggers.1 != slot.triggers.1 {
                        emit("triggerr_btn", edge(triggers.1));
                    }
                    for (i, &v) in sticks.iter().enumerate() {
                        if let Some((value, far)) = slot.sticks[i].turn(v as f64) {
                            emit(XINPUT_AXES[i], Motion::Turn { value, far });
                        }
                    }
                }
            }
            slot.buttons = Some(buttons);
            slot.triggers = triggers;
        }
        std::thread::sleep(XINPUT_POLL);
    }
}
