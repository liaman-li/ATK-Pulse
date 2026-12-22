// SPDX-License-Identifier: GPL-3.0-or-later
//! One-shot Raw Input notification for the receiver that stopped replying.
use std::{mem::size_of, ptr::null_mut, sync::mpsc::Sender};
use windows_sys::Win32::{
    Devices::{DeviceAndDriverInstallation::*, Properties::*},
    Foundation::{HANDLE, HWND},
    UI::Input::*,
};

// A receiver exposes separate battery and mouse collections. VID/PID alone
// cannot distinguish two identical receivers. Do this lookup off the UI thread.
fn container(path: &[u16]) -> Option<[u8; 16]> {
    if path.last() != Some(&0) {
        return None;
    }
    let mut instance = [0u16; MAX_DEVICE_ID_LEN as usize];
    let mut kind = 0;
    let mut bytes = size_of_val(&instance) as u32;
    let mut node = 0;
    let mut id = [0u8; 16];
    unsafe {
        if CM_Get_Device_Interface_PropertyW(
            path.as_ptr(),
            &DEVPKEY_Device_InstanceId,
            &mut kind,
            instance.as_mut_ptr().cast(),
            &mut bytes,
            0,
        ) != CR_SUCCESS
            || kind != DEVPROP_TYPE_STRING
            || instance[0] == 0
            || !instance.contains(&0)
            || CM_Locate_DevNodeW(&mut node, instance.as_ptr(), CM_LOCATE_DEVNODE_NORMAL)
                != CR_SUCCESS
        {
            return None;
        }
        bytes = id.len() as u32;
        if CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_ContainerId,
            &mut kind,
            id.as_mut_ptr(),
            &mut bytes,
            0,
        ) != CR_SUCCESS
            || kind != DEVPROP_TYPE_GUID
            || bytes != 16
        {
            return None;
        }
    }
    // Reject unassigned IDs and the shared system container.
    (id != [0; 16]
        && id != [255; 16]
        && id
            != [
                0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255,
            ])
    .then_some(id)
}

pub(super) fn sources(path: &[u16]) -> Vec<usize> {
    let Some(target) = container(path) else {
        return vec![];
    };
    let mut count = 0;
    let size = size_of::<RAWINPUTDEVICELIST>() as u32;
    if unsafe { GetRawInputDeviceList(null_mut(), &mut count, size) } != 0 || count == 0 {
        return vec![];
    }
    let mut list = vec![RAWINPUTDEVICELIST::default(); count as usize];
    let n = unsafe { GetRawInputDeviceList(list.as_mut_ptr(), &mut count, size) };
    let Some(devices) = list.get(..n as usize) else {
        return vec![];
    };
    devices
        .iter()
        .filter(|d| d.dwType == RIM_TYPEMOUSE && !d.hDevice.is_null())
        .filter_map(|d| {
            let mut name = [0u16; 1024];
            let mut len = name.len() as u32;
            let n = unsafe {
                GetRawInputDeviceInfoW(
                    d.hDevice,
                    RIDI_DEVICENAME,
                    name.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            (n > 0 && n < name.len() as u32 && container(&name) == Some(target))
                .then_some(d.hDevice as usize)
        })
        .collect()
}

fn register(hwnd: HWND, flags: u32) -> bool {
    let device = RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: 2,
        dwFlags: flags,
        hwndTarget: hwnd,
    };
    unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

// Only a successful Raw Input registration may acknowledge a long sleep.
// A stale generation or failed registration drops the sender without a reply.
pub(super) struct Request {
    pub handles: Vec<usize>,
    pub ready: Option<Sender<()>>,
}

#[derive(Default)]
pub(super) struct Watch {
    ticket: u64,
    handles: Vec<usize>,
}
impl Watch {
    pub fn arm(&mut self, hwnd: HWND, ticket: u64, request: Request) {
        self.stop();
        let Request { handles, ready } = request;
        if !handles.is_empty() && register(hwnd, RIDEV_INPUTSINK | RIDEV_DEVNOTIFY) {
            self.ticket = ticket;
            self.handles = handles;
            if let Some(ready) = ready {
                let _ = ready.send(());
            }
        }
    }
    pub fn stop(&mut self) {
        if !self.handles.is_empty() {
            self.handles.clear();
            register(null_mut(), RIDEV_REMOVE);
        }
    }
    pub fn removed(&mut self, handle: HANDLE) -> bool {
        if !self.handles.contains(&(handle as usize)) {
            return false;
        }
        self.stop();
        true
    }
    fn matches(&self, header: &RAWINPUTHEADER) -> bool {
        header.dwType == RIM_TYPEMOUSE && self.handles.contains(&(header.hDevice as usize))
    }
    // Read only the header. Never inspect movements, buttons or coordinates.
    pub fn input(&mut self, raw: HRAWINPUT) -> Option<u64> {
        if self.handles.is_empty() {
            return None;
        }
        let mut header = RAWINPUTHEADER::default();
        let size = size_of::<RAWINPUTHEADER>() as u32;
        let mut len = size;
        if unsafe {
            GetRawInputData(
                raw,
                RID_HEADER,
                (&mut header as *mut RAWINPUTHEADER).cast(),
                &mut len,
                size,
            )
        } == size
            && self.matches(&header)
        {
            self.stop();
            return Some(self.ticket);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_mouse_cannot_confirm_a_long_sleep_watch() {
        let mut watch = Watch::default();
        let (tx, rx) = std::sync::mpsc::channel();
        watch.arm(
            null_mut(),
            1,
            Request {
                handles: vec![],
                ready: Some(tx),
            },
        );
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn only_the_selected_mouse_can_wake() {
        let mut watch = Watch {
            ticket: 1,
            handles: vec![12, 15],
        };
        let mut header = RAWINPUTHEADER {
            hDevice: 14 as HANDLE,
            dwType: RIM_TYPEMOUSE,
            ..Default::default()
        };
        assert!(!watch.removed(header.hDevice));
        assert!(!watch.matches(&header));
        header.hDevice = 15 as HANDLE;
        assert!(watch.matches(&header));
        header.dwType = RIM_TYPEKEYBOARD;
        assert!(!watch.matches(&header));
        watch.handles.clear();
        header.dwType = RIM_TYPEMOUSE;
        assert!(!watch.matches(&header));
        assert!(container(&[1, 2]).is_none());
    }
}
