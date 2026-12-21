// SPDX-License-Identifier: GPL-3.0-or-later
use super::wide;
use std::{
    cell::{Cell, RefCell},
    mem::{size_of, zeroed},
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT},
    UI::{Shell::*, WindowsAndMessaging::*},
};

pub(super) const MESSAGE: u32 = WM_APP + 5;
pub(super) const OPEN: usize = 300;
pub(super) const REFRESH: usize = 301;
pub(super) const EXIT: usize = 302;
pub(super) const TOGGLE_BADGE: usize = 303;
pub(super) const LOCK_BADGE: usize = 304;
pub(super) const RESET_BADGE: usize = 305;
pub(super) const FOLDER: usize = 306;
const ICON_ID: u32 = 1;
const ICON: &[u8] = include_bytes!("../../data/atk_pulse.ico");

pub(super) fn icon(size: u8) -> HICON {
    icon_data(ICON, size).map_or(ptr::null_mut(), |picture| {
        let mut aligned = vec![0u32; picture.len().div_ceil(4)];
        // The resource API expects an aligned bitmap or PNG from the ICO directory.
        unsafe {
            ptr::copy_nonoverlapping(picture.as_ptr(), aligned.as_mut_ptr().cast(), picture.len());
            CreateIconFromResourceEx(
                aligned.as_ptr().cast(),
                picture.len() as u32,
                1,
                0x0003_0000,
                i32::from(size),
                i32::from(size),
                0,
            )
        }
    })
}
fn icon_data(data: &[u8], size: u8) -> Option<&[u8]> {
    if data.get(..4)? != [0, 0, 1, 0] {
        return None;
    }
    let count = u16::from_le_bytes(data.get(4..6)?.try_into().ok()?) as usize;
    let entries = data.get(6..6 + 16 * count)?;
    let entry = entries.chunks_exact(16).min_by_key(|entry| {
        if entry[0] == 0 {
            256 - u16::from(size)
        } else {
            u16::from(entry[0]).abs_diff(u16::from(size))
        }
    })?;
    let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
    let len = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
    data.get(offset..offset.checked_add(len)?)
}

// Explorer can report both a mouse release and NIN_SELECT for one click.
// A new press always starts another gesture, even for rapid clicks.
#[derive(Default)]
pub(super) struct Activation(Cell<Option<(u32, Instant)>>);
impl Activation {
    pub fn toggle(&self, event: u32, now: Instant) -> bool {
        if event == WM_LBUTTONDOWN || event == super::NIN_KEYSELECT {
            self.0.set(None);
            return event == super::NIN_KEYSELECT;
        }
        if event == WM_LBUTTONDBLCLK {
            self.0.set(Some((event, now)));
            return false;
        }
        if let Some((previous, at)) = self.0.get()
            && previous != event
            && now.saturating_duration_since(at)
                < Duration::from_millis(if previous == WM_LBUTTONDBLCLK {
                    750
                } else {
                    120
                })
        {
            if previous != WM_LBUTTONDBLCLK {
                self.0.set(None);
            }
            return false;
        }
        self.0.set(Some((event, now)));
        true
    }
}

pub(super) fn alert_message(s: &super::Snapshot, percent: i32) -> String {
    if s.estimated_percent.is_some() {
        let source = s
            .firmware_percent
            .map_or_else(String::new, |p| format!("（固件原报 {p}%）"));
        format!("电压估算电量 {percent}%{source}，请留意充电。")
    } else {
        format!("当前电量 {percent}%（固件原报），请留意充电。")
    }
}

pub(super) struct Tray {
    icon: HICON,
    registered: Cell<bool>,
    hover: Cell<Option<(i32, i32)>>,
    tooltip: RefCell<String>,
    pub activation: Activation,
    mock_shell: bool,
    pub restart_message: u32,
}
impl Tray {
    pub fn new(mock_shell: bool) -> Self {
        Self {
            icon: icon(32),
            registered: Cell::new(false),
            hover: Cell::new(None),
            tooltip: Default::default(),
            activation: Default::default(),
            mock_shell,
            restart_message: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
        }
    }
    pub fn register(&self, hwnd: HWND, tooltip: &str) -> bool {
        let mut info = self.info(hwnd, tooltip);
        if self.icon.is_null() {
            return false;
        }
        let ok = self.mock_shell || unsafe { Shell_NotifyIconW(NIM_ADD, &info) } != 0;
        if ok && !self.mock_shell {
            info.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            unsafe {
                Shell_NotifyIconW(NIM_SETVERSION, &info);
            }
        }
        if ok {
            self.tooltip.replace(tooltip.to_owned());
            self.registered.set(true);
        }
        ok
    }
    pub fn update(&self, hwnd: HWND, tooltip: &str) {
        if !self.is_present() || self.tooltip.borrow().as_str() == tooltip {
            return;
        }
        let mut info = self.info(hwnd, tooltip);
        info.uFlags = NIF_TIP | NIF_SHOWTIP;
        if self.mock_shell || unsafe { Shell_NotifyIconW(NIM_MODIFY, &info) } != 0 {
            self.tooltip.replace(tooltip.to_owned());
        } else {
            self.register(hwnd, tooltip);
        }
    }
    pub fn alert(&self, hwnd: HWND, title: &str, message: &str) -> bool {
        if !self.is_present() {
            return false;
        }
        if self.mock_shell {
            return true;
        }
        let mut info = self.info(hwnd, "");
        info.uFlags = NIF_INFO;
        info.dwInfoFlags = NIIF_WARNING | NIIF_RESPECT_QUIET_TIME;
        for (to, from) in info.szInfoTitle.iter_mut().zip(title.encode_utf16()) {
            *to = from;
        }
        for (to, from) in info.szInfo.iter_mut().zip(message.encode_utf16()) {
            *to = from;
        }
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &info) != 0 }
    }
    fn cursor() -> Option<(i32, i32)> {
        let mut p = POINT { x: 0, y: 0 };
        (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
    }
    pub fn begin_hover(&self, hwnd: HWND) -> bool {
        self.hover_at(hwnd, Self::cursor())
    }
    fn hover_at(&self, hwnd: HWND, pos: Option<(i32, i32)>) -> bool {
        if !self.is_present() {
            return false;
        }
        let Some(pos) = pos else {
            return true;
        };
        if self.hover.replace(Some(pos)).is_some() {
            return false;
        }
        if unsafe { SetTimer(hwnd, super::TRAY_AGE, 1000, None) } == 0 {
            self.hover.set(None);
        }
        true
    }
    pub fn still_hovering(&self, hwnd: HWND) -> bool {
        self.check_hover(hwnd, Self::cursor())
    }
    fn check_hover(&self, hwnd: HWND, pos: Option<(i32, i32)>) -> bool {
        // Explorer forwards mouse moves over the icon but not WM_MOUSELEAVE.
        // A move without a corresponding icon callback ends the timer.
        if self.is_present() && pos.is_some() && self.hover.get() == pos {
            return true;
        }
        self.end_hover(hwnd);
        false
    }
    pub fn end_hover(&self, hwnd: HWND) {
        if self.hover.take().is_some() {
            unsafe {
                KillTimer(hwnd, super::TRAY_AGE);
            }
        }
    }
    pub fn forget_after_explorer_restart(&self, hwnd: HWND) {
        self.end_hover(hwnd);
        self.registered.set(false);
    }

    pub fn unregister(&self, hwnd: HWND) -> bool {
        if !self.is_present() {
            return true;
        }
        let info = self.info(hwnd, "");
        let removed = self.mock_shell || unsafe { Shell_NotifyIconW(NIM_DELETE, &info) != 0 };
        if removed {
            self.end_hover(hwnd);
            self.registered.set(false);
        }
        removed
    }
    pub fn is_present(&self) -> bool {
        self.registered.get()
    }
    pub fn handle(&self) -> HICON {
        self.icon
    }
    fn info(&self, hwnd: HWND, tooltip: &str) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: MESSAGE,
            hIcon: self.icon,
            ..unsafe { zeroed() }
        };
        for (to, from) in data.szTip.iter_mut().take(127).zip(tooltip.encode_utf16()) {
            *to = from;
        }
        data
    }
    pub fn menu(
        &self,
        hwnd: HWND,
        badge_enabled: bool,
        unlocked: Option<bool>,
        refreshing: bool,
    ) -> usize {
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return 0;
        }
        unsafe {
            AppendMenuW(menu, MF_STRING, OPEN, wide("打开主界面").as_ptr());
            if refreshing {
                AppendMenuW(
                    menu,
                    MF_STRING | MF_GRAYED,
                    REFRESH,
                    wide("刷新中…").as_ptr(),
                );
            } else {
                AppendMenuW(menu, MF_STRING, REFRESH, wide("立即刷新").as_ptr());
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(
                menu,
                MF_STRING
                    | if badge_enabled {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    },
                TOGGLE_BADGE,
                wide("任务栏直显").as_ptr(),
            );
            if let Some(unlocked) = unlocked {
                let text = if unlocked {
                    "锁定位置"
                } else {
                    "解锁拖动位置"
                };
                AppendMenuW(menu, MF_STRING, LOCK_BADGE, wide(text).as_ptr());
            }
            if badge_enabled {
                AppendMenuW(menu, MF_STRING, RESET_BADGE, wide("恢复默认位置").as_ptr());
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(menu, MF_STRING, FOLDER, wide("打开记录文件夹").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(menu, MF_STRING, EXIT, wide("退出").as_ptr());
            SetForegroundWindow(hwnd);
            let mut at = POINT { x: 0, y: 0 };
            GetCursorPos(&mut at);
            let action = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                at.x,
                at.y,
                0,
                hwnd,
                ptr::null(),
            );
            DestroyMenu(menu);
            PostMessageW(hwnd, WM_NULL, 0, 0);
            action as usize
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        if !self.icon.is_null() {
            unsafe {
                DestroyIcon(self.icon);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tooltip_clock_only_runs_over_registered_icon() {
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        assert!(!hwnd.is_null());
        let tray = Tray::new(true);
        let first = Some((-100, 50));
        let second = Some((-101, 50));
        assert!(!tray.hover_at(hwnd, first));
        assert!(tray.register(hwnd, "ready"));
        assert!(tray.hover_at(hwnd, first));
        assert!(!tray.hover_at(hwnd, second));
        assert!(tray.check_hover(hwnd, second));
        assert!(!tray.check_hover(hwnd, first));
        assert!(!tray.check_hover(hwnd, second));
        assert!(tray.hover_at(hwnd, first));
        tray.forget_after_explorer_restart(hwnd);
        assert!(tray.hover.get().is_none());
        assert!(tray.register(hwnd, "new"));
        assert!(tray.hover_at(hwnd, first));
        assert!(!tray.check_hover(hwnd, None));
        assert!(tray.hover_at(hwnd, first));
        assert!(tray.unregister(hwnd));
        assert!(tray.hover.get().is_none());
        unsafe {
            DestroyWindow(hwnd);
        }
    }
    #[test]
    fn one_toggle_per_activation_and_double_click_stays_open() {
        let clicks = Activation::default();
        let now = Instant::now();
        assert!(clicks.toggle(WM_LBUTTONUP, now));
        assert!(!clicks.toggle(NIN_SELECT, now));
        assert!(!clicks.toggle(WM_LBUTTONDBLCLK, now));
        assert!(!clicks.toggle(WM_LBUTTONUP, now));
        assert!(!clicks.toggle(NIN_SELECT, now));
        assert!(!clicks.toggle(WM_LBUTTONDOWN, now));
        assert!(clicks.toggle(NIN_SELECT, now));
        assert!(!clicks.toggle(WM_LBUTTONUP, now));
        assert!(clicks.toggle(super::super::NIN_KEYSELECT, now));
        assert!(!clicks.toggle(WM_LBUTTONDBLCLK, now));
        assert!(clicks.toggle(NIN_SELECT, now + Duration::from_secs(1)));
    }
    #[test]
    fn notification_explains_the_source_and_mock_tip_tracks_age() {
        let mut s = crate::live::observe::Snapshot {
            firmware_percent: Some(12),
            ..Default::default()
        };
        assert_eq!(
            alert_message(&s, 12),
            "当前电量 12%（固件原报），请留意充电。"
        );
        s.estimated_percent = Some(9);
        assert_eq!(
            alert_message(&s, 9),
            "电压估算电量 9%（固件原报 12%），请留意充电。"
        );
        let tray = Tray::new(true);
        let hwnd = ptr::null_mut();
        assert!(!tray.alert(hwnd, "测试", "尚未注册"));
        assert!(tray.register(hwnd, "距今 1 秒"));
        assert!(tray.alert(hwnd, "测试", "已注册"));
        tray.update(hwnd, "距今 2 秒");
        assert_eq!(tray.tooltip.borrow().as_str(), "距今 2 秒");
        tray.unregister(hwnd);
        tray.update(hwnd, "距今 3 秒");
        assert_eq!(tray.tooltip.borrow().as_str(), "距今 2 秒");
    }
    #[test]
    fn tray_uses_existing_icon_and_rejects_truncated_asset() {
        assert!(icon_data(ICON, 32).is_some());
        assert!(icon_data(&ICON[..8], 32).is_none());
    }
}
