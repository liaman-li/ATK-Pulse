// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    preferences::{INTERVALS, MAX_THRESHOLD, MIN_THRESHOLD, Preferences},
    view::{child, px},
    wide,
};
use crate::{
    input::Link,
    live::observe::{Catalog, Endpoint, Profile},
};
use std::{
    cell::{Cell, RefCell},
    io,
};
use windows_sys::Win32::{Foundation::*, UI::WindowsAndMessaging::*};

pub(super) const PAGE: usize = 220;
pub(super) const SELECT_PROFILE: usize = 221;
pub(super) const LINK: usize = 222;
pub(super) const UNLINK: usize = 223;
pub(super) const APPLY: usize = 224;
pub(super) const AUTO: usize = 225;
pub(super) const FOLDER: usize = 226;
pub(super) const TASKBAR_BADGE: usize = 227;

pub(super) const EXPORT_HISTORY: usize = 228;
pub(super) const EXPORT_CYCLE: usize = 229;
pub(super) const EXPORT_DIAGNOSTICS: usize = 230;
pub(super) const POSITION: usize = 231;
pub(super) const PICTURE: usize = 232;
pub(super) const BIND: usize = 233;

pub(super) const ALERT_TOGGLE: usize = 260;
pub(super) const STARTUP_TOGGLE: usize = 261;
pub(super) const INTERVAL_PICK: usize = 262;
pub(super) const THRESHOLD_PICK: usize = 263;
pub(super) const THRESHOLD_UP: usize = 264;
pub(super) const THRESHOLD_DOWN: usize = 265;
pub(super) const OFFSET_UP: usize = 266;
pub(super) const OFFSET_DOWN: usize = 267;
pub(super) const CLEAR_PICTURE: usize = 268;
pub(super) const PICK_LINK: usize = 269;
pub(super) const TEST_NOTICE: usize = 270;
pub(super) const QUIET_FULLSCREEN: usize = 271;

const INTERVAL: usize = 0;
const THRESHOLD: usize = 1;
const PROFILES: usize = 2;
const COUNT: usize = 3;
const PICKER: u32 = CBS_DROPDOWNLIST as u32 | CBS_HASSTRINGS as u32 | WS_VSCROLL;
const SAMPLES: [&str; 4] = ["30 秒", "1 分钟", "2 分钟", "5 分钟（推荐）"];

#[derive(Default)]
struct Choices {
    profiles: Vec<Profile>,
    wired: Vec<(String, String)>,
    wireless: Vec<(String, String)>,
    selected_pair: Option<(usize, usize)>,
}

pub(super) struct Panel {
    pub controls: [HWND; COUNT],
    choices: RefCell<Choices>,
    alerts: Cell<bool>,
    pub quiet_fullscreen: Cell<bool>,
    startup: Cell<Option<bool>>,
    badge: Cell<bool>,
    pub offset: Cell<Option<i32>>,
    pub unlocked: Cell<bool>,
    pub data_available: Cell<bool>,
    pub can_unlink: Cell<bool>,
    pub message: RefCell<String>,
}

fn select(combo: HWND, index: Option<usize>) {
    unsafe {
        SendMessageW(combo, CB_SETCURSEL, index.unwrap_or(usize::MAX), 0);
    }
}
fn selection(combo: HWND) -> Option<usize> {
    usize::try_from(unsafe { SendMessageW(combo, CB_GETCURSEL, 0, 0) }).ok()
}
fn items(combo: HWND, labels: impl IntoIterator<Item = String>, selected: Option<usize>) {
    unsafe {
        SendMessageW(combo, CB_RESETCONTENT, 0, 0);
        for label in labels {
            SendMessageW(combo, CB_ADDSTRING, 0, wide(&label).as_ptr() as LPARAM);
        }
    }
    select(combo, selected);
}
fn endpoint_label(endpoint: &Endpoint) -> String {
    let short: String = endpoint
        .uid
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let last = endpoint
        .last_at
        .map(|at| at.format("%m/%d %H:%M").to_string())
        .unwrap_or_default();
    format!("{short} · {}   {last}", endpoint.model_name)
}

impl Panel {
    pub fn new(hwnd: HWND, instance: HINSTANCE) -> io::Result<Self> {
        let mut controls = [std::ptr::null_mut(); COUNT];
        for (i, out) in controls.iter_mut().enumerate() {
            *out = child(
                hwnd,
                instance,
                "COMBOBOX",
                "",
                WS_CHILD | PICKER,
                if i == PROFILES { SELECT_PROFILE } else { 0 },
            )?;
        }
        items(controls[INTERVAL], SAMPLES.map(String::from), Some(3));
        items(
            controls[THRESHOLD],
            (MIN_THRESHOLD..=MAX_THRESHOLD).map(|p| format!("{p}%")),
            Some(15),
        );
        Ok(Self {
            controls,
            choices: RefCell::new(Choices::default()),
            alerts: Cell::default(),
            quiet_fullscreen: Cell::new(true),
            startup: Cell::default(),
            badge: Cell::default(),
            offset: Cell::default(),
            unlocked: Cell::default(),
            data_available: Cell::default(),
            can_unlink: Cell::default(),
            message: RefCell::default(),
        })
    }
    pub fn font(&self, fonts: &super::fonts::Fonts) {
        for control in self.controls {
            unsafe {
                SendMessageW(control, WM_SETFONT, fonts.control as usize, 0);
            }
        }
    }
    // Keep the selectors hidden as the selection model. DirectWrite paints the
    // selected strings and Windows popup menus handle keyboard navigation.
    pub fn layout(&self, left: i32, dpi: u32) {
        for (control, (x, y, w)) in
            self.controls
                .into_iter()
                .zip([(925, 111, 116), (423, 258, 92), (39, 427, 476)])
        {
            unsafe {
                MoveWindow(
                    control,
                    left + px(x, dpi),
                    px(y, dpi),
                    px(w, dpi),
                    px(177, dpi),
                    0,
                );
            }
        }
    }
    pub fn position(&self, offset: Option<i32>, unlocked: bool) {
        self.offset.set(offset);
        self.unlocked.set(unlocked);
    }
    pub fn startup_available(&self) -> bool {
        self.startup.get().is_some()
    }
    pub fn can_link(&self) -> bool {
        let choices = self.choices.borrow();
        !choices.wired.is_empty() && !choices.wireless.is_empty()
    }
    fn pick_pair(&self, hwnd: HWND) -> Option<(usize, usize)> {
        // Popup menus pump window messages. Snapshot the endpoint identities
        // and look up their new indices after both menus have returned.
        let choose = |wired| {
            let entries = {
                let choices = self.choices.borrow();
                if wired {
                    choices.wired.clone()
                } else {
                    choices.wireless.clone()
                }
            };
            if entries.len() <= 1 {
                return entries.into_iter().next();
            }
            let index = super::dialogs::choose_menu(
                hwnd,
                entries.iter().enumerate().map(|(i, (_, text))| {
                    (
                        i + 1,
                        format!("{} · {text}", if wired { "有线" } else { "无线" }),
                    )
                }),
            )?;
            entries.into_iter().nth(index - 1)
        };
        let usb = choose(true)?.0;
        let radio = choose(false)?.0;
        let choices = self.choices.borrow();
        Some((
            choices.wired.iter().position(|e| e.0 == usb)?,
            choices.wireless.iter().position(|e| e.0 == radio)?,
        ))
    }
    pub fn dispatch(&self, hwnd: HWND, id: usize) -> usize {
        match id {
            ALERT_TOGGLE => self.alerts.set(!self.alerts.get()),
            STARTUP_TOGGLE => {
                if let Some(enabled) = self.startup.get() {
                    self.startup.set(Some(!enabled));
                    return AUTO;
                }
                return 0;
            }
            INTERVAL_PICK => {
                let Some(n) = super::dialogs::choose_menu(
                    hwnd,
                    SAMPLES
                        .iter()
                        .enumerate()
                        .map(|(i, s)| (i + 1, s.to_string())),
                ) else {
                    return 0;
                };
                select(self.controls[INTERVAL], Some(n - 1));
            }
            THRESHOLD_PICK | THRESHOLD_UP | THRESHOLD_DOWN => {
                let Some(prefs) = self.edited() else { return 0 };
                let value = match id {
                    THRESHOLD_UP => (prefs.threshold + 1).min(MAX_THRESHOLD),
                    THRESHOLD_DOWN => (prefs.threshold - 1).max(MIN_THRESHOLD),
                    _ => {
                        let Some(n) = super::dialogs::choose_menu(
                            hwnd,
                            (MIN_THRESHOLD..=MAX_THRESHOLD).map(|v| (v as usize, format!("{v} %"))),
                        ) else {
                            return 0;
                        };
                        n as i32
                    }
                };
                select(
                    self.controls[THRESHOLD],
                    Some((value - MIN_THRESHOLD) as usize),
                );
            }
            PICK_LINK => {
                let Some((usb, radio)) = self.pick_pair(hwnd) else {
                    return 0;
                };
                self.choices.borrow_mut().selected_pair = Some((usb, radio));
                return LINK;
            }
            _ => return id,
        }
        APPLY
    }
    pub fn settings(&self, prefs: Preferences) {
        select(
            self.controls[INTERVAL],
            INTERVALS
                .iter()
                .position(|&interval| interval == prefs.interval),
        );
        select(
            self.controls[THRESHOLD],
            usize::try_from(prefs.threshold - MIN_THRESHOLD).ok(),
        );
        self.alerts.set(prefs.alerts);
    }
    pub fn edited(&self) -> Option<Preferences> {
        let interval = *INTERVALS.get(selection(self.controls[INTERVAL])?)?;
        let threshold = MIN_THRESHOLD + i32::try_from(selection(self.controls[THRESHOLD])?).ok()?;
        (MIN_THRESHOLD..=MAX_THRESHOLD)
            .contains(&threshold)
            .then_some(Preferences {
                interval,
                threshold,
                alerts: self.alerts.get(),
            })
    }
    pub fn badge_checked(&self) -> bool {
        self.badge.get()
    }

    pub fn set_badge(&self, selected: bool) {
        self.badge.set(selected);
    }

    pub fn startup(&self, state: Option<bool>) {
        self.startup.set(state);
    }
    pub fn startup_edited(&self) -> bool {
        self.startup.get().unwrap_or(false)
    }
    pub fn profiles(
        &self,
        catalog: &Catalog,
        links: &[Link],
        selected: Option<&str>,
        data_available: bool,
    ) {
        let profile_rows = catalog.profiles(links);
        let active = profile_rows.iter().position(|p| Some(p.uid()) == selected);
        let visible = profile_rows.iter().map(|profile| {
            let role = if profile.linked() {
                "有线 + 无线"
            } else if profile.wired.is_some() {
                "有线 USB"
            } else {
                "2.4G 无线"
            };
            let short: String = profile
                .uid()
                .chars()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{role} · {short} · {}", catalog.name(profile))
        });
        items(self.controls[PROFILES], visible, active);
        let candidates = |wired| {
            catalog
                .endpoints
                .iter()
                .filter(move |e| {
                    e.wired == wired
                        && e.last_at.is_some()
                        && !e.model_id.starts_with("unbound_")
                        && links.iter().all(|pair| pair.model_for(&e.uid).is_none())
                })
                .collect::<Vec<_>>()
        };
        let usb = candidates(true);
        let radio = candidates(false);
        self.data_available.set(data_available);
        // A reidentified endpoint may have an old saved link even when the
        // catalog no longer groups its two profiles. Keep unlink reachable.
        self.can_unlink.set(active.is_some_and(|i| {
            links
                .iter()
                .any(|link| link.model_for(profile_rows[i].uid()).is_some())
        }));
        let endpoint = |e: &Endpoint| (e.uid.clone(), endpoint_label(e));
        *self.choices.borrow_mut() = Choices {
            profiles: profile_rows,
            wired: usb.into_iter().map(endpoint).collect(),
            wireless: radio.into_iter().map(endpoint).collect(),
            selected_pair: None,
        };
        self.status("");
    }
    pub fn current(&self) -> Option<Profile> {
        self.choices
            .borrow()
            .profiles
            .get(selection(self.controls[PROFILES])?)
            .cloned()
    }
    pub fn pair(&self) -> Option<(String, String)> {
        let choices = self.choices.borrow();
        let (wired, radio) = choices.selected_pair.unwrap_or((0, 0));
        Some((
            choices.wired.get(wired)?.0.clone(),
            choices.wireless.get(radio)?.0.clone(),
        ))
    }
    pub fn check_selection_fonts(&self, fonts: &super::fonts::Fonts) -> io::Result<()> {
        use windows_sys::Win32::{
            Graphics::Gdi::*,
            UI::Controls::{COMBOBOXINFO, GetComboBoxInfo},
        };
        for index in [INTERVAL, THRESHOLD, PROFILES] {
            let h = self.controls[index];
            unsafe {
                let font = SendMessageW(h, WM_GETFONT, 0, 0) as HFONT;
                if font != fonts.control {
                    return Err(io::Error::other("Unexpected selector font"));
                }
                let mut info = COMBOBOXINFO {
                    cbSize: std::mem::size_of::<COMBOBOXINFO>() as u32,
                    ..Default::default()
                };
                if GetComboBoxInfo(h, &mut info) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let dc = GetDC(h);
                if dc.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let old = SelectObject(dc, font);
                let mut size = SIZE::default();
                let mut text = [0u16; 256];
                let n = GetWindowTextW(h, text.as_mut_ptr(), text.len() as i32);
                let measured = GetTextExtentPoint32W(dc, text.as_ptr(), n, &mut size);
                SelectObject(dc, old);
                ReleaseDC(h, dc);
                let r = info.rcItem;
                if n == 0
                    || measured == 0
                    || size.cy > r.bottom - r.top
                    || size.cx > r.right - r.left
                {
                    return Err(io::Error::other(format!(
                        "Selector {index} needs {}x{}, got {}x{}",
                        size.cx,
                        size.cy,
                        r.right - r.left,
                        r.bottom - r.top
                    )));
                }
            }
        }
        Ok(())
    }
    pub fn selected_labels(&self) -> [String; 3] {
        [INTERVAL, THRESHOLD, PROFILES].map(|index| {
            let mut buffer = [0u16; 96];
            let length = unsafe {
                GetWindowTextW(
                    self.controls[index],
                    buffer.as_mut_ptr(),
                    buffer.len() as i32,
                )
            };
            String::from_utf16_lossy(&buffer[..length.max(0) as usize])
        })
    }

    pub fn status(&self, status: &str) {
        self.message.replace(status.to_owned());
        unsafe {
            let hwnd = GetParent(self.controls[INTERVAL]);
            if !hwnd.is_null() {
                windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, std::ptr::null(), 0);
            }
        }
    }
}
