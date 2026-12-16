// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    badge_art::{self, Key, Raster},
    taskbar_layout::Layout,
    view::px,
    wide,
};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    io,
    mem::{size_of, zeroed},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

pub(super) const MESSAGE: u32 = WM_APP + 7;
pub(super) const OPEN: usize = 1;
pub(super) const MENU: usize = 2;
pub(super) const REDRAW: usize = 3;
pub(super) const MOVED: usize = 4;
const CLASS: &str = "ATKPulseV2BatteryBadge";
const TIP_TIMER: usize = 2;
const DRAG_TIMER: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Clone, Copy)]
struct Track {
    origin: i32,
    initial: i32,
    current: Option<i32>,
}

fn moved_to(tray: RECT, dpi: u32, width: i32, track: Track, cursor: i32) -> Option<i32> {
    let delta = cursor.saturating_sub(track.origin);
    if track.current.is_none() && delta.unsigned_abs() < px(4, dpi) as u32 {
        return None;
    }
    let margin = px(4, dpi).max(2);
    let lo = tray.left + margin;
    let hi = tray.right - width - margin;
    (hi >= lo).then(|| track.initial.saturating_add(delta).clamp(lo, hi))
}

struct Interaction {
    main: HWND,
    unlocked: Cell<bool>,
    hovered: Cell<bool>,
    track: Cell<Option<Track>>,
    suppress_button_up: Cell<bool>,
    area: RefCell<Option<Layout>>,
    tip: Cell<HWND>,
    snapshot: RefCell<crate::live::observe::Snapshot>,
}

impl Interaction {
    fn hide_tip(&self, hwnd: HWND) {
        unsafe {
            KillTimer(hwnd, TIP_TIMER);
            if !self.tip.get().is_null() {
                ShowWindow(self.tip.get(), SW_HIDE);
            }
        }
    }
    fn show_tip(&self, hwnd: HWND) {
        let tip = self.tip.get();
        if tip.is_null()
            || !self.hovered.get()
            || self.track.get().is_some()
            || unsafe { IsWindowVisible(hwnd) } == 0
        {
            self.hide_tip(hwnd);
            return;
        }
        let dpi = self.area.borrow().as_ref().map_or(96, |l| l.dpi);
        let mut bounds = RECT::default();
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            if GetWindowRect(hwnd, &mut bounds) == 0
                || GetMonitorInfoW(
                    MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                    &mut monitor,
                ) == 0
            {
                return;
            }
        }
        let screen = monitor.rcMonitor;
        let gap = px(4, dpi);
        let text = super::view::tooltip(&self.snapshot.borrow());
        let Ok(frame) = badge_art::render_tip(&text, dpi, screen.right - screen.left - 2 * gap)
        else {
            return;
        };
        let left = (bounds.left + px(22, dpi))
            .min(screen.right - gap - frame.width)
            .max(screen.left);
        let mut top = bounds.top - gap - frame.height;
        if top < screen.top {
            top = bounds.bottom + gap;
        }
        let rect = RECT {
            left,
            top,
            right: left + frame.width,
            bottom: top + frame.height,
        };
        if upload(tip, rect, &frame) {
            unsafe {
                SetWindowPos(
                    tip,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }
}

pub(super) struct Badge {
    hwnd: HWND,
    input: Box<Interaction>,
    cache: RefCell<Option<(Key, Raster)>>,
    uploaded: Cell<Option<Key>>,
}

impl Badge {
    pub fn new(main: HWND, instance: HINSTANCE) -> io::Result<Self> {
        let class = wide(CLASS);
        let cursor = unsafe { LoadCursorW(null_mut(), IDC_ARROW) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: cursor,
            lpszClassName: class.as_ptr(),
            ..unsafe { zeroed() }
        };
        if unsafe { RegisterClassW(&wc) } == 0 {
            let error = unsafe { GetLastError() };
            if error != ERROR_CLASS_ALREADY_EXISTS {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
        }
        let input = Box::new(Interaction {
            main,
            unlocked: Cell::new(false),
            hovered: Cell::new(false),
            track: Cell::new(None),
            suppress_button_up: Cell::new(false),
            area: RefCell::new(None),
            tip: Cell::new(null_mut()),
            snapshot: Default::default(),
        });
        // A popup without an owner remains visible when the overview is hidden.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                class.as_ptr(),
                wide("ATK-Pulse 电量").as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                instance,
                (&*input as *const Interaction).cast(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        // The owned tooltip follows the badge lifetime without activating or intercepting clicks.
        input.tip.set(unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW,
                wide("STATIC").as_ptr(),
                null_mut(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                hwnd,
                null_mut(),
                instance,
                null_mut(),
            )
        });
        Ok(Self {
            hwnd,
            input,
            cache: RefCell::new(None),
            uploaded: Cell::new(None),
        })
    }

    pub fn set_tooltip(&self, s: &crate::live::observe::Snapshot) {
        self.input.snapshot.replace(s.clone());
        let tip = self.input.tip.get();
        if self.hovered() && !tip.is_null() && unsafe { IsWindowVisible(tip) } != 0 {
            self.input.show_tip(self.hwnd);
        }
    }

    pub fn reading_changed(&self, s: &crate::live::observe::Snapshot) -> bool {
        self.uploaded
            .get()
            .is_none_or(|key| key.percent != s.display_percent || key.stale != s.cached)
    }

    pub fn verify_hover(&self) -> io::Result<()> {
        self.input.hovered.set(true);
        unsafe {
            SendMessageW(self.hwnd, WM_TIMER, TIP_TIMER, 0);
        }
        let tip = self.input.tip.get();
        let mut rect = RECT::default();
        let shown = !tip.is_null()
            && unsafe { IsWindowVisible(tip) != 0 && GetWindowRect(tip, &mut rect) != 0 };
        unsafe {
            SendMessageW(self.hwnd, WM_MOUSELEAVE, 0, 0);
        }
        if !shown || rect.bottom - rect.top < 60 || unsafe { IsWindowVisible(tip) } != 0 {
            return Err(io::Error::other("Badge hover failed"));
        }
        Ok(())
    }
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
    pub fn visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }
    pub fn unlocked(&self) -> bool {
        self.input.unlocked.get()
    }
    pub fn hovered(&self) -> bool {
        self.input.hovered.get()
    }
    pub fn tracking(&self) -> bool {
        self.input.track.get().is_some()
    }
    pub fn invalidate_surface(&self) {
        self.uploaded.set(None);
    }
    pub fn set_unlocked(&self, unlocked: bool) {
        if self.input.unlocked.replace(unlocked) != unlocked && !unlocked {
            self.cancel_drag();
        }
        unsafe {
            if self.hovered() {
                SetCursor(LoadCursorW(
                    null_mut(),
                    if unlocked { IDC_SIZEWE } else { IDC_ARROW },
                ));
            }
        }
    }
    fn cancel_drag(&self) {
        self.input.track.set(None);
        unsafe {
            KillTimer(self.hwnd, DRAG_TIMER);
            if GetCapture() == self.hwnd {
                ReleaseCapture();
            }
        }
    }
    pub fn hide(&self) -> bool {
        if self.visible() {
            unsafe {
                self.input.hide_tip(self.hwnd);
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        self.cancel_drag();
        self.input.hovered.set(false);
        !self.visible()
    }
    pub fn placement(&self, layout: &Layout, key: Key, offset: Option<i32>) -> Option<RECT> {
        let mut cache = self.cache.borrow_mut();
        if cache.as_ref().is_none_or(|(saved, _)| *saved != key) {
            let raster = badge_art::render(key).ok()?;
            *cache = Some((key, raster));
        }
        let (_, raster) = cache.as_ref()?;
        layout.placement(raster.width, raster.height, offset)
    }

    pub fn present(&self, layout: Layout, rect: RECT, key: Key) -> bool {
        let refreshed = self.uploaded.get() != Some(key);
        if refreshed {
            let updated = self
                .cache
                .borrow()
                .as_ref()
                .is_some_and(|(cached, raster)| *cached == key && upload(self.hwnd, rect, raster));
            if !updated {
                self.invalidate_surface();
                return false;
            }
            self.uploaded.set(Some(key));
        }
        let mut previous = RECT::default();
        let same_position = unsafe { GetWindowRect(self.hwnd, &mut previous) != 0 }
            && (previous.left, previous.top) == (rect.left, rect.top);
        *self.input.area.borrow_mut() = Some(layout);
        if self.visible() && same_position && !layout.raise_badge {
            return true;
        }
        let ok = unsafe {
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                rect.left,
                rect.top,
                0,
                0,
                SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOSIZE,
            )
        } != 0;
        ok && self.visible()
    }
}

impl Drop for Badge {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

fn upload(hwnd: HWND, rect: RECT, frame: &Raster) -> bool {
    let Some(expected) = usize::try_from(frame.width)
        .ok()
        .zip(usize::try_from(frame.height).ok())
        .and_then(|(w, h)| w.checked_mul(h)?.checked_mul(4))
    else {
        return false;
    };
    if frame.pixels.len() != expected || frame.width <= 0 || frame.height <= 0 {
        return false;
    }
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return false;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: frame.width,
                biHeight: -frame.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            },
            ..zeroed()
        };
        let mut bits: *mut c_void = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let updated = if bitmap.is_null() || bits.is_null() {
            false
        } else {
            let previous = SelectObject(dc, bitmap);
            std::ptr::copy_nonoverlapping(frame.pixels.as_ptr(), bits.cast::<u8>(), expected);
            let location = POINT {
                x: rect.left,
                y: rect.top,
            };
            let size = SIZE {
                cx: frame.width,
                cy: frame.height,
            };
            let origin = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let succeeded = UpdateLayeredWindow(
                hwnd,
                null_mut(),
                &location,
                &size,
                dc,
                &origin,
                0,
                &blend,
                ULW_ALPHA,
            ) != 0;
            SelectObject(dc, previous);
            succeeded
        };
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        DeleteDC(dc);
        updated
    }
}

fn cursor_x() -> Option<i32> {
    let mut pt = POINT::default();
    (unsafe { GetCursorPos(&mut pt) } != 0).then_some(pt.x)
}

impl Interaction {
    fn post(&self, event: usize, data: isize) {
        unsafe {
            PostMessageW(self.main, MESSAGE, event, data);
        }
    }

    fn drag(&self, hwnd: HWND) {
        if let Some(mut track) = self.track.get()
            && let Some(x) = cursor_x()
            && let Some(layout) = self.area.borrow().as_ref()
        {
            let mut rect = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut rect) } != 0
                && let Some(target) =
                    moved_to(layout.rect, layout.dpi, rect.right - rect.left, track, x)
            {
                track.current = Some(target);
                self.track.set(Some(track));
                if target != rect.left {
                    unsafe {
                        SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            target,
                            rect.top,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOSIZE,
                        );
                    }
                }
            }
        }
    }

    fn finish(&self, hwnd: HWND) {
        let track = self.track.take();
        unsafe {
            KillTimer(hwnd, DRAG_TIMER);
            if track.is_some() && GetCapture() == hwnd {
                ReleaseCapture();
            }
        }
        if let Some(actual_left) = track.and_then(|track| track.current) {
            if let Some(layout) = self.area.borrow().as_ref() {
                self.post(MOVED, layout.logical_x(actual_left) as isize);
            }
        } else {
            self.post(OPEN, 0);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(l as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        return 1;
    }
    let data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Interaction;
    if data.is_null() {
        return unsafe { DefWindowProcW(hwnd, message, w, l) };
    }
    let data = unsafe { &*data };
    match message {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_SETCURSOR => {
            unsafe {
                SetCursor(LoadCursorW(
                    null_mut(),
                    if data.unlocked.get() {
                        IDC_SIZEWE
                    } else {
                        IDC_ARROW
                    },
                ));
            }
            1
        }
        WM_MOUSEMOVE => {
            if !data.hovered.replace(true) {
                let mut tracking = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if unsafe { TrackMouseEvent(&mut tracking) } == 0 {
                    data.hovered.set(false);
                } else {
                    unsafe {
                        SetTimer(hwnd, TIP_TIMER, 300, None);
                    }
                }
                data.post(REDRAW, 0);
            }
            data.drag(hwnd);
            0
        }
        WM_TIMER if w == TIP_TIMER => {
            unsafe {
                KillTimer(hwnd, TIP_TIMER);
            }
            data.show_tip(hwnd);
            if !data.tip.get().is_null() && unsafe { IsWindowVisible(data.tip.get()) } != 0 {
                unsafe {
                    SetTimer(hwnd, TIP_TIMER, 1000, None);
                }
            }
            0
        }
        WM_MOUSELEAVE => {
            data.hide_tip(hwnd);
            if data.hovered.replace(false) {
                data.post(REDRAW, 0);
            }
            0
        }
        WM_LBUTTONDOWN => {
            data.hide_tip(hwnd);
            data.suppress_button_up.set(false);
            if data.unlocked.get()
                && let Some(origin) = cursor_x()
            {
                let mut rect = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut rect) } != 0 {
                    data.track.set(Some(Track {
                        origin,
                        initial: rect.left,
                        current: None,
                    }));
                    unsafe {
                        SetCapture(hwnd);
                        // A no-activation window can lose mouse messages outside its bounds.
                        SetTimer(hwnd, DRAG_TIMER, 25, None);
                    }
                }
            }
            0
        }
        WM_TIMER if w == DRAG_TIMER && data.track.get().is_some() => {
            let button = unsafe {
                if GetSystemMetrics(SM_SWAPBUTTON) == 0 {
                    VK_LBUTTON
                } else {
                    VK_RBUTTON
                }
            };
            if unsafe { GetAsyncKeyState(button as i32) } < 0 {
                data.drag(hwnd);
            } else {
                data.suppress_button_up.set(true);
                data.finish(hwnd);
            }
            0
        }
        WM_LBUTTONUP => {
            if !data.suppress_button_up.replace(false) {
                data.finish(hwnd);
            }
            0
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            if data.track.take().is_some() {
                data.suppress_button_up.set(true);
                unsafe {
                    KillTimer(hwnd, DRAG_TIMER);
                }
                if message == WM_CANCELMODE && unsafe { GetCapture() } == hwnd {
                    unsafe {
                        ReleaseCapture();
                    }
                }
                data.post(REDRAW, 0);
            }
            0
        }
        WM_RBUTTONUP => {
            data.hide_tip(hwnd);
            data.post(MENU, 0);
            0
        }
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, w, l)
        },
        _ => unsafe { DefWindowProcW(hwnd, message, w, l) },
    }
}

pub(super) fn write_preview(output: &std::path::Path) -> io::Result<()> {
    use std::{fs::OpenOptions, io::Write};
    let preview = Key {
        percent: Some(100),
        stale: false,
        light: true,
        hovered: true,
        unlocked: false,
        dpi: 120,
        height: 48,
        low_threshold: 20,
    };
    let states = [
        Key {
            percent: Some(96),
            ..preview
        },
        preview,
        Key {
            percent: Some(68),
            light: false,
            ..preview
        },
        Key {
            percent: Some(14),
            ..preview
        },
        Key {
            percent: Some(28),
            light: false,
            stale: true,
            unlocked: true,
            ..preview
        },
    ];
    let frames: Vec<Raster> = states
        .into_iter()
        .map(badge_art::render)
        .collect::<io::Result<_>>()?;
    let tip = badge_art::render_tip(
        "ATK F1 V2 Ultimate (8K) · 电压估算 96%\n原始电压 4.308 V (4308 mV) · 固件原报 95%\n接收时间 12/12 13:40:48 · 距今 1 秒 · 最近取得的回复；充电状态 unknown",
        120,
        1200,
    )?;
    let width = tip.width + 12;
    let head = tip.height + 10;
    let height = head + (preview.height + 12) * states.len() as i32;
    let mut pixels = vec![255u8; (width * height * 4) as usize];
    for (n, (frame, state)) in frames.iter().zip(states).enumerate() {
        let bg = if state.light {
            [244u8, 245, 248]
        } else {
            [30, 26, 24]
        };
        let top = head as usize + n * (preview.height as usize + 12);
        let offset = (width - frame.width - 10) as usize;
        for y in 0..(preview.height as usize + 12) {
            for x in 0..width as usize {
                let start = ((top + y) * width as usize + x) * 4;
                let dest = &mut pixels[start..start + 4];
                if (6..6 + frame.height as usize).contains(&y)
                    && (offset..offset + frame.width as usize).contains(&x)
                {
                    let from = ((y - 6) * frame.width as usize + x - offset) * 4;
                    let source = &frame.pixels[from..from + 4];
                    for i in 0..3 {
                        let behind = u16::from(bg[i]) * u16::from(255 - source[3]) / 255;
                        dest[i] = source[i].saturating_add(behind as u8);
                    }
                } else {
                    dest[..3].copy_from_slice(&bg);
                }
            }
        }
    }
    for (i, src) in tip.pixels.chunks_exact(4).enumerate() {
        let j = 4 * ((i / tip.width as usize + 5) * width as usize + i % tip.width as usize + 6);
        for k in 0..3 {
            pixels[j + k] = src[k].saturating_add(255 - src[3]);
        }
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    file.write_all(b"BM")?;
    file.write_all(&(54 + pixels.len() as u32).to_le_bytes())?;
    file.write_all(&[0; 4])?;
    file.write_all(&54u32.to_le_bytes())?;
    file.write_all(&40u32.to_le_bytes())?;
    file.write_all(&width.to_le_bytes())?;
    file.write_all(&(-height).to_le_bytes())?;
    file.write_all(&[1, 0, 32, 0])?;
    file.write_all(&[0; 24])?;
    file.write_all(&pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_badge_updates_and_releases_its_tooltip() {
        let instance =
            unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(null_mut()) };
        let badge = Badge::new(null_mut(), instance).unwrap();
        let tip = badge.input.tip.get();
        assert!(!tip.is_null());
        for value in ["ATK-Pulse 89%", "设备 & 电量"] {
            let snapshot = crate::live::observe::Snapshot {
                model_name: value.into(),
                ..Default::default()
            };
            badge.set_tooltip(&snapshot);
            assert_eq!(badge.input.snapshot.borrow().model_name, value);
            badge.input.show_tip(badge.hwnd());
            assert_eq!(unsafe { IsWindowVisible(tip) }, 0);
            assert!(!badge.visible());
        }
        drop(badge);
        assert_eq!(unsafe { IsWindow(tip) }, 0);
    }

    #[test]
    fn drag_ignores_a_click_and_clamps_against_both_edges_at_scaled_dpi() {
        let tray = RECT {
            left: -400,
            top: 0,
            right: 600,
            bottom: 54,
        };
        let start = Track {
            origin: 100,
            initial: 80,
            current: None,
        };
        assert_eq!(moved_to(tray, 144, 100, start, 104), None);
        assert_eq!(moved_to(tray, 144, 100, start, 106), Some(86));
        assert_eq!(moved_to(tray, 144, 100, start, -900), Some(-394));
        assert_eq!(moved_to(tray, 144, 100, start, 900), Some(494));
        let dragging = Track {
            current: Some(494),
            ..start
        };
        assert_eq!(moved_to(tray, 144, 100, dragging, 100), Some(80));
    }
}
