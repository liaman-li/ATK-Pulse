// SPDX-License-Identifier: GPL-3.0-or-later
use super::{App, RESUME, Wake, wide};
use std::{
    ffi::c_void,
    mem::size_of_val,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::HWND, System::EventLog::*, UI::WindowsAndMessaging::*};

pub(super) const MESSAGE: u32 = WM_APP + 20;
const FILTER: &str =
    "*[System[Provider[@Name='Microsoft-Windows-Kernel-Power'] and (EventID=506 or EventID=507)]]";

// Modern Standby may not broadcast WM_POWERBROADCAST. Subscribe only to future
// transitions. No history scan or polling, and the callback never borrows App.
pub(super) struct Subscription(EVT_HANDLE);

impl Subscription {
    pub(super) fn new(hwnd: HWND) -> Option<Self> {
        let handle = unsafe {
            EvtSubscribe(
                0,
                null_mut(),
                wide("System").as_ptr(),
                wide(FILTER).as_ptr(),
                0,
                hwnd.cast(),
                Some(receive),
                EvtSubscribeToFutureEvents,
            )
        };
        (handle != 0).then(|| Self(handle))
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        unsafe {
            EvtClose(self.0);
        }
    }
}

unsafe extern "system" fn receive(
    action: EVT_SUBSCRIBE_NOTIFY_ACTION,
    hwnd: *const c_void,
    event: EVT_HANDLE,
) -> u32 {
    if action == EvtSubscribeActionDeliver
        && let Some(id @ (506 | 507)) = event_id(event)
    {
        unsafe {
            PostMessageW(hwnd as HWND, MESSAGE, id as usize, 0);
        }
    }
    0
}

fn event_id(event: EVT_HANDLE) -> Option<u16> {
    let context = unsafe { EvtCreateRenderContext(0, null(), EvtRenderContextSystem) };
    if context == 0 {
        return None;
    }
    let mut fields = [EVT_VARIANT::default(); 128];
    let (mut bytes, mut count) = (0, 0);
    let ok = unsafe {
        let ok = EvtRender(
            context,
            event,
            EvtRenderEventValues,
            size_of_val(&fields) as u32,
            fields.as_mut_ptr().cast(),
            &mut bytes,
            &mut count,
        );
        EvtClose(context);
        ok != 0
    };
    let id = fields[EvtSystemEventID as usize];
    (ok && count > EvtSystemEventID as u32 && id.Type == EvtVarTypeUInt16 as u32)
        .then(|| unsafe { id.Anonymous.UInt16Val })
}

#[cfg(all(test, feature = "local-standby"))]
#[test]
fn local_standby_subscription_and_delivery() {
    unsafe {
        let hwnd = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null(),
        );
        assert!(!hwnd.is_null());
        let subscription = Subscription::new(hwnd).expect("System event subscription");
        drop(subscription);
        let query = EvtQuery(
            0,
            wide("System").as_ptr(),
            wide(FILTER).as_ptr(),
            EvtQueryChannelPath | EvtQueryReverseDirection,
        );
        assert_ne!(query, 0);
        let (mut event, mut count) = (0, 0);
        let mut seen = [false; 2];
        for _ in 0..12 {
            if EvtNext(query, 1, &mut event, 2000, 0, &mut count) == 0 {
                break;
            }
            receive(EvtSubscribeActionDeliver, hwnd.cast(), event);
            EvtClose(event);
            let mut msg = MSG::default();
            assert_ne!(PeekMessageW(&mut msg, hwnd, MESSAGE, MESSAGE, PM_REMOVE), 0);
            assert!(matches!(msg.wParam, 506 | 507));
            seen[msg.wParam - 506] = true;
            if seen == [true, true] {
                break;
            }
        }
        EvtClose(query);
        DestroyWindow(hwnd);
        assert_eq!(seen, [true, true]);
    }
}

impl App {
    pub(super) fn power_event(&self, hwnd: HWND, message: u32, code: usize) {
        let now = Instant::now();
        match (message, code) {
            (MESSAGE, 506) => {
                self.cancel_alert_timer(hwnd);
                // A short maintenance wake may immediately return to standby.
                // Do not latch a suspension on log delivery alone: a missing
                // 507 must not permanently disable sampling or cancel a WM wake.
                self.last_resume.set(None);
                if self.resume_at.get().is_some_and(|(_, s0_only)| s0_only) {
                    self.resume_at.set(None);
                    unsafe {
                        KillTimer(hwnd, RESUME);
                    }
                    let mut active = self.active.lock().unwrap();
                    active.suspended = false;
                    active.bump();
                    // Do not query on a maintenance wake. If the next 507
                    // never arrives, the ordinary deadline must still serve
                    // an interrupted manual request.
                    if let Some(id) = self.manual.get() {
                        active.enqueue(Wake::Manual(id));
                    }
                }
                return;
            }
            (WM_POWERBROADCAST, 4) => {
                self.last_resume.set(None);
                self.resume_at.set(None);
                unsafe {
                    KillTimer(hwnd, RESUME);
                }
            }
            (WM_POWERBROADCAST, 6 | 7 | 0x12) | (MESSAGE, 507) => {
                if let Some((due, _)) = self.resume_at.get() {
                    if message == WM_POWERBROADCAST {
                        self.resume_at.set(Some((due, false)));
                    }
                    return;
                }
                if self
                    .last_resume
                    .get()
                    .is_some_and(|t| now.duration_since(t) < Duration::from_secs(5))
                {
                    return;
                }
                let s0_only = message == MESSAGE && !self.active.lock().unwrap().suspended;
                if let Some(shell) = self.shell.get() {
                    shell.resuming(now);
                }
                self.resume_at
                    .set(Some((now + Duration::from_secs(1), s0_only)));
            }
            _ => return,
        }
        self.activity.borrow_mut().stop();
        self.cancel_alert_timer(hwnd);
        let mut active = self.active.lock().unwrap();
        active.suspended = true;
        active.bump();
        drop(active);
        self.devices.clear();
        unsafe {
            if self.resume_at.get().is_some() && SetTimer(hwnd, RESUME, 1000, None) == 0 {
                self.finish_resume(hwnd);
            }
        }
    }

    pub(super) fn finish_resume(&self, hwnd: HWND) {
        self.devices.clear();
        self.resume_at.set(None);
        self.last_resume.set(Some(Instant::now()));
        unsafe {
            KillTimer(hwnd, RESUME);
        }
        let mut active = self.active.lock().unwrap();
        active.suspended = false;
        active.bump();
        drop(active);
        self.wake(Wake::Resume);
    }
}
