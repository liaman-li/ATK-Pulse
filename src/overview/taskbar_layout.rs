// SPDX-License-Identifier: GPL-3.0-or-later
use super::wide;
use std::{iter, mem::size_of, ptr::null_mut, time::Instant};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_SUCCESS, HWND, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{
                GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
                MONITORINFO, MonitorFromWindow,
            },
        },
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        UI::{
            HiDpi::GetDpiForWindow,
            Shell::{
                QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
            },
            WindowsAndMessaging::*,
        },
    },
    core::PCWSTR,
};

const DEFAULT_DPI: u32 = 96;
const MIN_VISIBLE_HEIGHT: i32 = 20;
const MAX_Z_ORDER_STEPS: usize = 256;
const DESKTOP_HOST_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "SHELLDLL_DefView",
    "SysListView32",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "XamlExplorerHostIslandWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "TaskListThumbnailWnd",
    "Shell_InputSwitchTopLevelWindow",
    "Windows.UI.Input.InputSite.WindowClass",
    "EdgeUiInputTopWndClass",
    "NativeHWNDHost",
    "#32768",
    "#32769",
];

#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub raise_badge: bool,
    pub rect: RECT,
    pub dpi: u32,
    notify: RECT,
    rebar: Option<RECT>,
}

impl Layout {
    pub fn placement(&self, width: i32, height: i32, custom_x: Option<i32>) -> Option<RECT> {
        if !horizontal_bar(&self.rect)
            || width <= 0
            || width > self.rect.right - self.rect.left
            || height <= 0
            || height > self.rect.bottom - self.rect.top
        {
            return None;
        }
        let x = if let Some(logical) = custom_x {
            let margin = scale(4, self.dpi).max(2);
            let min = self.rect.left + margin;
            let max = self.rect.right - width - margin;
            if max < min {
                return None;
            }
            self.rect
                .left
                .saturating_add(scale(logical, self.dpi))
                .clamp(min, max)
        } else {
            if !has_area(&self.notify)
                || self.notify.left <= self.rect.left
                || self.notify.left > self.rect.right
            {
                return None;
            }
            let gap = scale(5, self.dpi).max(3);
            let x = self.notify.left - gap - width;
            if x < self.rect.left + 2 {
                return None;
            }
            if self.rebar.is_some_and(|rebar| {
                has_area(&rebar)
                    && rebar.right < self.notify.left
                    && x < rebar.right + scale(4, self.dpi).max(3)
            }) {
                return None;
            }
            x
        };
        let y = self.rect.top + (self.rect.bottom - self.rect.top - height) / 2;
        Some(RECT {
            left: x,
            top: y,
            right: x + width,
            bottom: y + height,
        })
    }

    pub fn logical_x(&self, physical_x: i32) -> i32 {
        let relative = i64::from(physical_x) - i64::from(self.rect.left);
        let dpi = i64::from(self.dpi.max(DEFAULT_DPI));
        round_ratio(relative * i64::from(DEFAULT_DPI), dpi).max(0)
    }

    pub fn height(&self) -> i32 {
        let height = self.rect.bottom - self.rect.top;
        let preferred = (height - scale(10, self.dpi).max(8))
            .max(24)
            .min(scale(36, self.dpi).max(28));
        preferred.min(height)
    }
}

fn round_ratio(value: i64, divisor: i64) -> i32 {
    let absolute = value.abs();
    let whole = absolute / divisor;
    let twice_remainder = (absolute % divisor) * 2;
    let round_up = twice_remainder > divisor || (twice_remainder == divisor && whole % 2 != 0);
    ((whole + i64::from(round_up)) * value.signum()).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
        as i32
}

fn scale(value: i32, dpi: u32) -> i32 {
    round_ratio(
        i64::from(value) * i64::from(dpi.max(DEFAULT_DPI)),
        i64::from(DEFAULT_DPI),
    )
}

fn has_area(rect: &RECT) -> bool {
    rect.right > rect.left && rect.bottom > rect.top
}

fn horizontal_bar(rect: &RECT) -> bool {
    let h = rect.bottom - rect.top;
    h >= MIN_VISIBLE_HEIGHT && rect.right - rect.left > h
}

fn on_screen(tray: &RECT, monitor: &RECT) -> bool {
    horizontal_bar(tray)
        && tray.bottom.min(monitor.bottom) - tray.top.max(monitor.top) >= MIN_VISIBLE_HEIGHT
        && tray.right.min(monitor.right) > tray.left.max(monitor.left)
}

fn covers_monitor(window: &RECT, monitor: &RECT) -> bool {
    has_area(window)
        && has_area(monitor)
        && window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

fn shell_class(class: &str) -> bool {
    DESKTOP_HOST_CLASSES.contains(&class)
}

fn fullscreen(
    notification_state: Option<i32>,
    foreground: Option<&RECT>,
    monitor: &RECT,
    class: &str,
    is_shell_or_background: bool,
    same_monitor: bool,
) -> bool {
    matches!(
        notification_state,
        Some(QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
    ) || (!is_shell_or_background
        && same_monitor
        && !matches!(
            class,
            "" | "Windows.UI.Core.CoreWindow" | "ATK_TaskbarBatteryBadge"
        )
        && !shell_class(class)
        && foreground.is_some_and(|window| covers_monitor(window, monitor)))
}

fn z_order_above<T: Copy>(
    window: T,
    mut previous: impl FnMut(T) -> Option<T>,
) -> impl Iterator<Item = T> {
    iter::successors(Some(window), move |&window| previous(window))
        .skip(1)
        .take(MAX_Z_ORDER_STEPS)
}

fn windows_above(window: HWND) -> impl Iterator<Item = HWND> {
    z_order_above(window, |window| {
        let previous = unsafe { GetWindow(window, GW_HWNDPREV) };
        (!previous.is_null()).then_some(previous)
    })
}

fn tray_above(badge: HWND, tray: HWND) -> bool {
    !badge.is_null() && !tray.is_null() && !windows_above(tray).any(|window| window == badge)
}

fn window_rect(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    (unsafe { GetWindowRect(window, &mut rect) } != 0 && has_area(&rect)).then_some(rect)
}

fn visible_child(parent: HWND, class: PCWSTR) -> Option<HWND> {
    let window = unsafe { FindWindowExW(parent, null_mut(), class, std::ptr::null()) };
    (!window.is_null() && unsafe { IsWindowVisible(window) } != 0).then_some(window)
}

fn class_name(window: HWND) -> String {
    let mut name = [0u16; 128];
    let count = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) }.max(0);
    String::from_utf16_lossy(&name[..count as usize])
}

fn cloaked(window: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let status = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED as _,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    status == 0 && cloaked != 0
}

fn foreground_is_fullscreen(
    tray: HWND,
    taskbar_monitor: HMONITOR,
    monitor: &RECT,
    state: Option<i32>,
) -> bool {
    if fullscreen(state, None, monitor, "", false, false) {
        return true;
    }
    let foreground = unsafe { GetForegroundWindow() };
    let shell = unsafe { GetShellWindow() };
    let desktop = unsafe { GetDesktopWindow() };
    let shell_windows = [tray, shell, desktop];
    if foreground.is_null() || shell_windows.contains(&foreground) {
        return false;
    }
    let Some(rect) = window_rect(foreground).filter(|rect| covers_monitor(rect, monitor)) else {
        return false;
    };
    let monitor_id = unsafe { MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST) };
    if !monitor_id.is_null() && monitor_id != taskbar_monitor {
        return false;
    }
    let name = class_name(foreground);
    if !fullscreen(state, Some(&rect), monitor, &name, false, true) {
        return false;
    }
    if unsafe { IsWindowVisible(foreground) } == 0
        || unsafe { IsIconic(foreground) } != 0
        || cloaked(foreground)
        || unsafe { GetWindowLongPtrW(foreground, GWL_EXSTYLE) } as u32
            & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT)
            != 0
    {
        return false;
    }
    let related = unsafe {
        [
            GetParent(foreground),
            GetAncestor(foreground, GA_ROOT),
            GetAncestor(foreground, GA_ROOTOWNER),
            GetWindow(foreground, GW_OWNER),
        ]
    };
    if related
        .into_iter()
        .filter(|&window| !window.is_null() && window != foreground)
        .any(|window| shell_windows.contains(&window) || shell_class(&class_name(window)))
    {
        return false;
    }
    // Wallpaper layers can cover the whole monitor. A desktop host above them
    // also identifies them when their own class and owner are ordinary app windows.
    let desktop_view = wide("SHELLDLL_DefView");
    let hosts_desktop_view = |window| unsafe {
        !FindWindowExW(window, null_mut(), desktop_view.as_ptr(), std::ptr::null()).is_null()
    };
    !hosts_desktop_view(foreground)
        && !windows_above(foreground).any(|window| window == shell || hosts_desktop_view(window))
}

#[derive(Default, serde::Serialize)]
pub(super) struct ProbeTimes {
    pub theme: u128,
    notification: u128,
    foreground: u128,
    z_order: u128,
    layout: u128,
}

impl ProbeTimes {
    pub fn finish(&mut self, total_us: u128) {
        self.layout = total_us
            .saturating_sub(self.theme + self.notification + self.foreground + self.z_order);
    }
}

pub(super) fn notification_state() -> Option<i32> {
    let mut state = 0;
    (unsafe { SHQueryUserNotificationState(&mut state) } == 0).then_some(state)
}

// A game may be on a different monitor from the taskbar.
pub(super) fn defer_alert() -> bool {
    let state = notification_state();
    if matches!(
        state,
        Some(QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
    ) {
        return true;
    }
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() {
        return false;
    }
    let monitor = unsafe { MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    !monitor.is_null()
        && unsafe { GetMonitorInfoW(monitor, &mut info) } != 0
        && foreground_is_fullscreen(null_mut(), monitor, &info.rcMonitor, state)
}

pub(super) fn probe(badge: HWND) -> Option<Layout> {
    inspect(badge, &mut ProbeTimes::default(), notification_state)
}

pub(super) fn inspect(
    badge: HWND,
    times: &mut ProbeTimes,
    notification: impl FnOnce() -> Option<i32>,
) -> Option<Layout> {
    let tray = unsafe { FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null()) };
    if tray.is_null() || unsafe { IsWindowVisible(tray) } == 0 {
        return None;
    }
    let rect = window_rect(tray).filter(horizontal_bar)?;
    let taskbar_monitor = unsafe { MonitorFromWindow(tray, MONITOR_DEFAULTTOPRIMARY) };
    if taskbar_monitor.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(taskbar_monitor, &mut info) } == 0
        || !on_screen(&rect, &info.rcMonitor)
    {
        return None;
    }
    let started = Instant::now();
    let state = notification();
    times.notification = started.elapsed().as_micros();
    let started = Instant::now();
    let fullscreen = foreground_is_fullscreen(tray, taskbar_monitor, &info.rcMonitor, state);
    times.foreground = started.elapsed().as_micros();
    if fullscreen {
        return None;
    }
    let notify = window_rect(visible_child(tray, wide("TrayNotifyWnd").as_ptr())?)?;
    let rebar = visible_child(tray, wide("ReBarWindow32").as_ptr()).and_then(window_rect);
    let dpi = unsafe { GetDpiForWindow(tray) }.max(DEFAULT_DPI);
    // Only the shell worker should walk other windows. The badge owner still
    // decides whether to show, move or upload the latest pixels.
    let started = Instant::now();
    let raise_badge = tray_above(badge, tray);
    times.z_order = started.elapsed().as_micros();
    Some(Layout {
        raise_badge,
        rect,
        dpi,
        notify,
        rebar,
    })
}

// The EXE smoke check exercises a native layered window outside the virtual screen.
pub(super) fn test_layout(dpi: u32) -> Layout {
    Layout {
        raise_badge: false,
        rect: RECT {
            left: -10000,
            top: -10000,
            right: -9000,
            bottom: -9952,
        },
        dpi: dpi.max(DEFAULT_DPI),
        notify: RECT {
            left: -9220,
            top: -10000,
            right: -9000,
            bottom: -9952,
        },
        rebar: None,
    }
}

pub(super) fn light_theme() -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = wide("SystemUsesLightTheme");
    let mut value = 0u32;
    let mut len = size_of::<u32>() as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut value as *mut u32).cast(),
            &mut len,
        )
    };
    result == ERROR_SUCCESS && len == size_of::<u32>() as u32 && value != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn auto_dock_avoids_notification_area_and_occupied_rebar() {
        let mut layout = Layout {
            raise_badge: false,
            rect: rect(0, 1380, 2560, 1440),
            dpi: 120,
            notify: rect(2200, 1380, 2560, 1440),
            rebar: Some(rect(1143, 1380, 1308, 1440)),
        };
        assert_eq!(layout.height(), 45);
        let position = layout.placement(88, 44, None).unwrap();
        assert_eq!(
            (position.left, position.top, position.right, position.bottom),
            (2106, 1388, 2194, 1432)
        );
        layout.rebar = Some(rect(1143, 1380, 2130, 1440));
        assert!(layout.placement(88, 44, None).is_none());
        assert!(layout.placement(88, 44, Some(420)).is_some());
    }

    #[test]
    fn drag_clamps_with_dpi_and_can_round_trip_a_negative_origin() {
        let layout = Layout {
            raise_badge: false,
            rect: rect(-1920, 1032, 0, 1080),
            dpi: 144,
            notify: rect(-420, 1032, 0, 1080),
            rebar: None,
        };
        assert_eq!(layout.placement(100, 36, Some(-200)).unwrap().left, -1914);
        assert_eq!(layout.placement(100, 36, Some(i32::MAX)).unwrap().right, -6);
        let position = layout.placement(100, 36, Some(420)).unwrap();
        assert_eq!(layout.logical_x(position.left), 420);
        assert!(layout.placement(2100, 36, Some(50)).is_none());
        assert!(layout.placement(100, 50, Some(50)).is_none());
    }

    #[test]
    fn hidden_or_vertical_taskbars_do_not_get_a_badge() {
        let monitor = rect(0, 0, 2560, 1440);
        assert!(!on_screen(&rect(0, 1438, 2560, 1486), &monitor));
        assert!(!on_screen(&rect(2512, 0, 2560, 1440), &monitor));
        assert!(!on_screen(&rect(3000, 1380, 5560, 1440), &monitor));
        assert!(on_screen(&rect(0, 1380, 2560, 1440), &monitor));
        assert!(on_screen(&rect(0, 0, 2560, 60), &monitor));
    }

    #[test]
    fn fullscreen_on_this_monitor_respects_shell_desktop_and_other_monitor() {
        let monitor = rect(0, 0, 2560, 1440);
        let fullscreen_app = Some(&monitor);
        assert!(fullscreen(
            Some(2),
            fullscreen_app,
            &monitor,
            "Chrome_WidgetWin_1",
            false,
            true
        ));
        assert!(!fullscreen(
            Some(2),
            fullscreen_app,
            &monitor,
            "Chrome_WidgetWin_1",
            false,
            false
        ));
        assert!(!fullscreen(
            Some(2),
            fullscreen_app,
            &monitor,
            "CefBrowserWindow",
            true,
            true
        ));
        assert!(!fullscreen(
            Some(2),
            Some(&rect(0, 0, 2560, 1380)),
            &monitor,
            "Chrome_WidgetWin_1",
            false,
            true
        ));
        for class in DESKTOP_HOST_CLASSES {
            assert!(!fullscreen(
                Some(2),
                fullscreen_app,
                &monitor,
                class,
                false,
                true
            ));
        }
        assert!(fullscreen(
            Some(QUNS_RUNNING_D3D_FULL_SCREEN),
            None,
            &monitor,
            "",
            true,
            false
        ));
        assert!(fullscreen(
            Some(QUNS_PRESENTATION_MODE),
            None,
            &monitor,
            "",
            true,
            false
        ));
    }

    #[test]
    fn z_order_search_drops_after_shell_and_is_bounded() {
        assert!(z_order_above(100, |i| (i > 0).then_some(i - 1)).any(|i| i == 10));
        assert!(!z_order_above(10, |i| (i > 0).then_some(i - 1)).any(|i| i == 100));
        assert_eq!(z_order_above(100, Some).count(), MAX_Z_ORDER_STEPS);
    }
}
