// SPDX-License-Identifier: GPL-3.0-or-later
#[path = "frame.rs"]
mod frame;
#[path = "home.rs"]
pub(super) mod home;
use super::{
    REFRESH,
    settings_view::{self, Panel},
    wide,
};
use super::{chart, fonts::Fonts};
use crate::{
    live::observe::Snapshot,
    trend::{Metric, Period, Plot, Point},
};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    fs::OpenOptions,
    io::{self, Read, Write},
    mem::{size_of, zeroed},
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Gdi::*, GdiPlus as gp},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

pub(super) const WIDTH: i32 = 1080;
pub(super) const HEIGHT: i32 = 700;
const LABELS: usize = 19;
const POWER: usize = 3;
const VOLTAGE: usize = 6;
const LINK: usize = 8;
const CYCLE_AGE: usize = 11;
const CYCLE_START: usize = 13;
const CYCLE_USED: usize = 15;

pub(super) const OVERVIEW: usize = 205;
pub(super) const HISTORY: usize = 206;
pub(super) const DAY: usize = 207;
pub(super) const WEEK: usize = 208;
pub(super) const CYCLE: usize = 209;
pub(super) const PERCENT: usize = 210;
pub(super) const VOLTAGE_TREND: usize = 211;
pub(super) const HOUR: usize = 212;
pub(super) const MONTH: usize = 213;
pub(super) const ALL: usize = 214;
pub(super) const FIRMWARE: usize = 215;
pub(super) const SCALE: usize = 216;
pub(super) const RECENT: usize = 217;
pub(super) const PREV: usize = 218;
pub(super) const NEXT: usize = 219;
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct HistoryView {
    pub visible: bool,
    pub period: Period,
    pub metric: Metric,
    pub row: Option<usize>,
    pub page: usize,
    hide_firmware: bool,
    scale: Option<bool>,
}

impl HistoryView {
    pub(super) fn dashboard() -> Self {
        // Python starts with the comparison off on the dashboard and on in history.
        Self {
            hide_firmware: true,
            ..Default::default()
        }
    }

    pub(super) fn firmware_enabled(self) -> bool {
        self.metric == Metric::Percent && !self.hide_firmware
    }
}

const BACK: u32 = rgb(240, 245, 248);
const INK: u32 = rgb(19, 39, 59);
const NAVY: u32 = rgb(21, 45, 65);
pub(super) const FADED: u32 = rgb(69, 91, 111);
const CYAN: u32 = rgb(115, 228, 212);
pub(super) const WHITE: u32 = rgb(255, 255, 255);
const TRACK: u32 = rgb(49, 76, 93);
pub(super) const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

pub(super) fn px(n: i32, dpi: u32) -> i32 {
    (n * i32::try_from(dpi).unwrap_or(96) + 48) / 96
}
pub(super) fn percentage(percent: Option<i32>) -> String {
    percent.map_or_else(|| "—".into(), |p| format!("{p}%"))
}
pub(super) fn connection(s: &Snapshot) -> &'static str {
    match s.wired {
        Some(true) => "有线 USB",
        Some(false) => "2.4G 无线",
        None if s.sleeping() => "2.4G 无线",
        None if s.last_read_at.is_some() => "等待连接",
        None => "—",
    }
}
fn voltage(s: &Snapshot) -> String {
    s.voltage_mv
        .map_or_else(|| "—".into(), |v| format!("{}.{:03} V", v / 1000, v % 1000))
}
fn duration(minutes: Option<i64>) -> String {
    match minutes {
        None => "—".into(),
        Some(m) if m >= 1440 => format!("{} 天 {} 小时", m / 1440, m % 1440 / 60),
        Some(m) if m >= 60 => format!("{} 小时 {} 分", m / 60, m % 60),
        Some(m) => format!("{m} 分钟"),
    }
}
pub(super) fn tooltip(s: &Snapshot) -> String {
    tooltip_at(s, chrono::Local::now().fixed_offset())
}
fn tooltip_at(s: &Snapshot, now: crate::estimate::Time) -> String {
    let name = if s.model_name.is_empty() {
        "ATK-Pulse"
    } else {
        &s.model_name
    };
    if s.status == "unregistered_ecosystem_device" {
        return format!("ATK-Pulse · {name} · 可导出脱敏诊断包反馈");
    }
    if s.status == "protocol_pending_capture" {
        return format!("ATK-Pulse · {name} · 电量待适配");
    }
    if s.display_percent.is_none() {
        return if s.sleeping() {
            format!("{name} · 疑似休眠，暂无电量读数")
        } else if s.model_name.is_empty() {
            "ATK-Pulse · 未检测到已适配设备".into()
        } else {
            format!("{name} · 等待设备回复")
        };
    }
    let fw = percentage(s.firmware_percent);
    let mv = s.voltage_mv.map_or_else(
        || "—".into(),
        |v| format!("{:.3} V ({v} mV)", v as f64 / 1000.),
    );
    let (head, detail) = if let Some(p) = s.estimated_percent {
        let mut head = format!("电压估算 {p}%");
        if s.extrapolated_low {
            head.push_str("（低段外推）");
        }
        if s.charge_held {
            head.push_str("（估算暂缓）");
        }
        (head, format!("原始电压 {mv} · 固件原报 {fw}"))
    } else if s.voltage_mv.is_some() {
        (
            format!("固件原报 {fw}"),
            format!("原始电压 {mv} · 未标定曲线"),
        )
    } else {
        (
            format!("固件电量 {fw}"),
            "当前协议仅上报固件电量（无电压字段）".into(),
        )
    };
    let received = s.last_read_at.map_or_else(
        || "接收时间 —".into(),
        |at| {
            format!(
                "接收时间 {} · 距今 {} 秒",
                at.format("%m/%d %H:%M:%S"),
                (now - at).num_seconds().max(0)
            )
        },
    );
    let state = if s.sleeping() {
        "疑似休眠，显示上次读数"
    } else if s.cached {
        "历史读数，本次查询未成功"
    } else {
        "最近取得的回复"
    };
    format!("{name} · {head}\n{detail}\n{received} · {state}；充电状态 unknown")
}

fn cycle_title(s: &Snapshot, history: &[Point]) -> String {
    let Some((start, last)) = s.cycle_start.zip(s.last_read_at) else {
        return "本周期".into();
    };
    let first = history.partition_point(|row| row.at < start);
    let end = history.partition_point(|row| row.at <= last);
    let rows = history.get(first..end).unwrap_or_default();
    match crate::trend::extremes(rows) {
        Some((low, high)) => format!(
            "本周期    ·    {} 条记录    ·    最高 {high}%    ·    最低 {low}%",
            rows.len()
        ),
        None => "本周期".into(),
    }
}
fn daily_drain(s: &Snapshot) -> String {
    match s.cycle_start.zip(s.last_read_at).zip(s.cycle_used) {
        Some(((start, end), drop)) => crate::estimate::daily_drain(start, end, drop),
        None => "样本积累中".into(),
    }
}

pub(super) fn tier_label(tier: &str) -> &'static str {
    match tier {
        "verified_hw" => "实机验证",
        "verified_community" => "社区验证",
        "protocol_known_uncalibrated" => "协议已知，未标定",
        "catalog_only" => "仅目录收录",
        _ => "验证等级未知",
    }
}

fn reading_state(s: &Snapshot, low_threshold: i32) -> &'static str {
    if s.status == "protocol_pending_capture" {
        "待适配"
    } else if s.sleeping() {
        "疑似休眠"
    } else if s.display_percent.is_none() || s.status == "receiver_absent" {
        "未连接"
    } else if s.cached {
        "未更新"
    } else if s.display_percent.is_some_and(|v| v <= low_threshold) {
        "低电"
    } else {
        "实时"
    }
}

fn reading_note(s: &Snapshot) -> String {
    let mode = if s.display_percent.is_none() {
        "暂无读数"
    } else if s.charge_held {
        "估算暂缓"
    } else if s.estimated_percent.is_none() {
        "固件原报"
    } else if s.extrapolated_low {
        "低段外推"
    } else {
        "电压估算"
    };
    let mut note = mode.to_owned();
    if s.estimated_percent.is_some()
        && let Some(p) = s.firmware_percent
    {
        note.push_str(&format!("  ·  原报 {p}%"));
    }
    if let (Some(raw), Some(filtered)) = (s.voltage_mv, s.filtered_mv)
        && raw != filtered
    {
        note.push_str(&format!("  ·  滤波 {}", chart::mv(Some(filtered))));
    }
    if s.sag_pending {
        note.push_str("  ·  压降待确认");
    }
    if s.sleeping() {
        note.push_str("  ·  疑似休眠");
    } else if s.cached && s.display_percent.is_some() {
        note.push_str("  ·  上次读数");
    } else if s.recovered {
        note.push_str("  ·  恢复首帧");
    }
    note
}
pub(super) struct View {
    renderer: home::Renderer,
    frame: RefCell<Option<frame::Frame>>,
    home: Cell<HistoryView>,
    status: RefCell<String>,
    pub(super) details: RefCell<Vec<String>>,
    pub(super) receiver: RefCell<Option<super::receiver::Hint>>,
    pub(super) refresh_busy: Cell<Option<&'static str>>,
    pub(super) warnings: RefCell<Vec<String>>,
    pub(super) legacy_only: Cell<bool>,
    pressed: Cell<Option<usize>>,
    key_focus: Cell<Option<usize>>,
    labels: [HWND; LABELS],
    scrolling: Cell<bool>,
    image: RefCell<Option<Picture>>,
    cursor: Cell<Option<(i32, i32)>>,
    pages: Cell<usize>,
    pub settings: Panel,
    settings_visible: Cell<bool>,
    history: Cell<HistoryView>,
    pub(super) fonts: RefCell<Fonts>,
    brushes: [HBRUSH; 5],
    dpi: Cell<u32>,
}
impl View {
    pub fn new(hwnd: HWND, instance: HINSTANCE, dpi: u32) -> io::Result<Self> {
        let mut view = Self {
            renderer: Default::default(),
            frame: RefCell::default(),
            home: Cell::new(HistoryView::dashboard()),
            status: Default::default(),
            details: Default::default(),
            receiver: Default::default(),
            refresh_busy: Cell::new(None),
            warnings: RefCell::default(),
            legacy_only: Cell::new(false),
            pressed: Default::default(),
            key_focus: Default::default(),
            labels: [null_mut(); LABELS],
            scrolling: Cell::new(false),
            image: RefCell::new(None),
            cursor: Cell::new(None),
            pages: Cell::new(1),
            settings: Panel::new(hwnd, instance)?,
            settings_visible: Cell::new(false),
            history: Cell::new(HistoryView {
                period: Period::Month,
                ..Default::default()
            }),
            fonts: RefCell::default(),
            brushes: [null_mut(); 5],
            dpi: Cell::new(dpi),
        };
        view.brushes =
            [BACK, WHITE, NAVY, TRACK, CYAN].map(|color| unsafe { CreateSolidBrush(color) });
        if view.brushes.iter().any(|b| b.is_null()) {
            return Err(io::Error::last_os_error());
        }
        for label in &mut view.labels {
            // 0x80 is SS_NOPREFIX. Static child windows preserve native text accessibility.
            *label = child(hwnd, instance, "STATIC", "", WS_CHILD | 0x80, 0)?;
        }
        view.select(hwnd, OVERVIEW);
        view.scale(hwnd, dpi)?;
        Ok(view)
    }
    pub fn scale(&self, hwnd: HWND, dpi: u32) -> io::Result<()> {
        let fonts = Fonts::new(dpi)?;
        self.release_surface();
        self.dpi.set(dpi);
        for (i, hwnd) in self.labels.iter().enumerate() {
            let font = match i {
                0 => fonts.brand,
                1 => fonts.nav,
                18 => fonts.muted,
                _ => fonts.body,
            };
            unsafe {
                SendMessageW(*hwnd, WM_SETFONT, font as usize, 0);
            }
        }
        self.settings.font(&fonts);
        let old = self.fonts.replace(fonts);

        drop(old);
        self.layout(hwnd);
        Ok(())
    }
    pub fn layout(&self, hwnd: HWND) {
        self.settings.layout(0, self.dpi.get());
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
    }
    pub fn over_button(&self) -> bool {
        self.cursor
            .get()
            .and_then(|p| home::target(self, p))
            .is_some()
    }
    pub fn home_selection(&self) -> HistoryView {
        self.home.get()
    }
    pub fn is_home(&self) -> bool {
        !self.history().visible && !self.settings_visible()
    }
    pub fn release_surface(&self) {
        self.invalidate_frame();
        self.renderer.reset();
    }
    pub fn invalidate_frame(&self) {
        if matches!(self.frame.take(), Some(frame::Frame::Hidden(..))) {
            self.renderer.hover.take();
        }
    }
    pub fn hide_surface(&self) {
        let saved = self.frame.take().and_then(frame::Frame::hide);
        if saved.is_some() {
            // The saved chart and its hover map refer to the same sample range.
            self.renderer.release_canvas();
            self.frame.replace(saved);
        } else {
            self.renderer.reset();
        }
    }
    pub fn home_key(&self, hwnd: HWND, key: usize) -> Option<usize> {
        match key as u16 {
            VK_TAB => self.key_focus.set(Some(home::focus(
                self,
                self.key_focus.get(),
                unsafe { GetKeyState(VK_SHIFT as i32) } < 0,
            ))),
            VK_RETURN | VK_SPACE => {
                return self
                    .key_focus
                    .get()
                    .filter(|id| *id != REFRESH || self.refresh_busy.get().is_none());
            }
            VK_DOWN if self.history().visible => return Some(NEXT),
            VK_UP if self.history().visible => return Some(PREV),
            VK_HOME if self.history().visible => return Some(RECENT),
            VK_F5 if self.refresh_busy.get().is_none() => return Some(REFRESH),
            _ => return None,
        }
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
        None
    }
    fn step(id: usize) -> bool {
        matches!(
            id,
            settings_view::OFFSET_UP
                | settings_view::OFFSET_DOWN
                | settings_view::THRESHOLD_UP
                | settings_view::THRESHOLD_DOWN
        )
    }
    pub fn repeat(&self, hwnd: HWND) -> Option<usize> {
        let id = self.pressed.get()?;
        if !Self::step(id) || !self.settings_visible() || unsafe { GetCapture() } != hwnd {
            return None;
        }
        unsafe {
            SetTimer(hwnd, super::STEP_TIMER, 100, None);
        }
        self.cursor
            .get()
            .and_then(|p| home::target(self, p))
            .filter(|&hover| hover == id)
    }
    pub fn click(&self, hwnd: HWND, msg: u32, l: LPARAM) -> Option<usize> {
        let pos = (l as i16 as i32, (l >> 16) as i16 as i32);
        let dpi = self.dpi.get();
        let hit = home::target(self, pos);
        if msg == WM_LBUTTONDOWN && self.history().visible {
            let (x, y) = pos;
            if (px(1035, dpi)..px(1042, dpi)).contains(&x)
                && (px(468, dpi)..px(650, dpi)).contains(&y)
            {
                self.scrolling.set(true);
                unsafe {
                    SetCapture(hwnd);
                }
                self.scroll(hwnd, y);
                return None;
            }
            if (px(39, dpi)..px(1035, dpi)).contains(&x)
                && (px(503, dpi)..px(648, dpi)).contains(&y)
            {
                let mut sel = self.history();
                sel.row = Some(sel.page + ((y * 96 / dpi as i32 - 503).max(0) / 30) as usize);
                self.history.set(sel);
            }
        }
        if matches!(msg, WM_LBUTTONUP | WM_CAPTURECHANGED) {
            unsafe {
                KillTimer(hwnd, super::STEP_TIMER);
            }
        }
        if matches!(msg, WM_LBUTTONUP | WM_CAPTURECHANGED) && self.scrolling.replace(false) {
            unsafe {
                if GetCapture() == hwnd {
                    ReleaseCapture();
                }
            }
            return None;
        }
        self.key_focus.set(None);
        match msg {
            WM_RBUTTONUP
                if self.is_home()
                    && (px(91, dpi)..px(289, dpi)).contains(&pos.0)
                    && (px(230, dpi)..px(428, dpi)).contains(&pos.1) =>
            {
                return Some(settings_view::PICTURE);
            }
            WM_LBUTTONDOWN => {
                self.pressed.set(hit);
                unsafe {
                    if IsWindowVisible(hwnd) != 0 && hit.is_some() {
                        SetFocus(hwnd);
                        SetCapture(hwnd);
                        if hit.is_some_and(Self::step) {
                            SetTimer(hwnd, super::STEP_TIMER, 450, None);
                        }
                    }
                }
                if hit.is_some_and(Self::step) {
                    return hit;
                }
            }
            WM_LBUTTONUP => {
                let was = self.pressed.take();
                // A discovery update can cancel a receiver button mid-gesture.
                unsafe {
                    if GetCapture() == hwnd {
                        ReleaseCapture();
                    }
                }
                if was.is_some() {
                    unsafe {
                        InvalidateRect(hwnd, null(), 0);
                    }
                    return hit.filter(|&id| hit == was && !Self::step(id));
                }
            }
            WM_CAPTURECHANGED => self.pressed.set(None),
            _ => return None,
        }
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
        None
    }
    pub fn history(&self) -> HistoryView {
        self.history.get()
    }
    pub fn settings_visible(&self) -> bool {
        self.settings_visible.get()
    }
    pub fn select(&self, hwnd: HWND, id: usize) {
        if self.is_home() && matches!(id, DAY | WEEK | CYCLE | PERCENT | VOLTAGE_TREND) {
            let mut sel = self.home.get();
            match id {
                DAY => sel.period = Period::Day,
                WEEK => sel.period = Period::Week,
                CYCLE => sel.period = Period::Cycle,
                PERCENT => sel.metric = Metric::Percent,
                _ => sel.metric = Metric::Voltage,
            }
            self.home.set(sel);
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
            return;
        }
        self.key_focus.set(None);
        let mut selected = self.history();
        match id {
            OVERVIEW | HISTORY | settings_view::PAGE => {
                selected.visible = id == HISTORY;
                self.settings_visible.set(id == settings_view::PAGE);
            }
            HOUR | DAY | WEEK | MONTH | ALL | CYCLE => {
                selected.period = match id {
                    HOUR => Period::Hour,
                    DAY => Period::Day,
                    WEEK => Period::Week,
                    MONTH => Period::Month,
                    ALL => Period::All,
                    _ => Period::Cycle,
                };
                selected.scale = None;
            }
            FIRMWARE => {
                selected.hide_firmware = !selected.hide_firmware;
                self.home.set(HistoryView {
                    hide_firmware: selected.hide_firmware,
                    ..self.home.get()
                });
            }
            SCALE => {
                selected.scale = Some(
                    !selected
                        .scale
                        .unwrap_or_else(|| selected.period.auto_scale()),
                )
            }
            RECENT => {
                selected.row = None;
                selected.page = 0;
            }
            PREV => selected.page = selected.page.saturating_sub(1),
            NEXT => selected.page = (selected.page + 1).min(self.pages.get().saturating_sub(1)),
            PERCENT => selected.metric = Metric::Percent,
            VOLTAGE_TREND => selected.metric = Metric::Voltage,
            _ => return,
        }
        self.cursor.set(None);
        self.history.set(selected);
        if matches!(id, OVERVIEW | HISTORY | settings_view::PAGE) {
            self.release_surface();
        }
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
    }
    fn scroll(&self, hwnd: HWND, y: i32) {
        let mut sel = self.history();
        sel.page = chart::scroll(self.dpi.get(), y, self.pages.get());
        self.history.set(sel);
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
    }
    pub fn set_receiver(&self, next: Option<super::receiver::Hint>) {
        use super::receiver::Hint;
        if self.receiver.borrow().as_ref().map(Hint::target) != next.as_ref().map(Hint::target) {
            // A plug event between button down and release must never confirm another mouse.
            for slot in [&self.pressed, &self.key_focus] {
                if matches!(
                    slot.get(),
                    Some(home::PICK_MODEL | home::CONFIRM_MODEL | home::FEEDBACK)
                ) {
                    slot.set(None);
                }
            }
        }
        self.receiver.replace(next);
    }
    pub fn set_legacy(&self, legacy: bool) {
        if !self.legacy_only.replace(legacy) && legacy {
            let mut sel = self.history();
            sel.period = Period::All;
            self.history.set(sel);
        }
    }
    pub fn update(&self, s: &Snapshot, notice: Option<&str>, demo: bool, history: &[Point]) {
        let pages = chart::pages(history);
        self.pages.set(pages);
        let mut selected = self.history();
        selected.page = selected.page.min(pages.saturating_sub(1));
        self.history.set(selected);
        let state = if let Some(notice) = notice {
            notice.into()
        } else if let Some(at) = s.last_read_at {
            let prefix = if s.cached {
                "上次读数"
            } else {
                "最近更新"
            };
            format!(
                "{prefix}  {}",
                at.with_timezone(&chrono::Local).format("%H:%M:%S")
            )
        } else {
            "等待读取".into()
        };
        let state = if demo {
            format!("模拟数据   ·   {state}")
        } else {
            state
        };
        let state = match s.tier.as_deref() {
            Some(tier) => format!("{state}    ·    {}", tier_label(tier)),
            None => state,
        };
        let percent_note = reading_note(s);
        let (line, details) = super::status::query(
            s,
            &state,
            &percent_note,
            notice.is_some(),
            !self.warnings.borrow().is_empty(),
        );
        self.status.replace(line);
        self.details.replace(details);
        let strings = [
            "ATK-Pulse".into(),
            if !s.model_name.is_empty() {
                s.model_name.clone()
            } else {
                "等待读取设备档案".into()
            },
            "电量".into(),
            percentage(s.display_percent),
            percent_note,
            "原始电压".into(),
            voltage(s),
            "连接方式".into(),
            connection(s).into(),
            cycle_title(s, history),
            "经过时间".into(),
            duration(s.cycle_minutes),
            "周期起点".into(),
            s.cycle_start.map_or_else(
                || "—".into(),
                |t| {
                    t.with_timezone(&chrono::Local)
                        .format("%m/%d %H:%M")
                        .to_string()
                },
            ),
            "电量下降".into(),
            s.cycle_used
                .map_or_else(|| "—".into(), |p| format!("{p} 个百分点")),
            "耗电参考".into(),
            daily_drain(s),
            state,
        ];
        for (label, text) in self.labels.iter().zip(strings) {
            unsafe {
                SetWindowTextW(*label, wide(&text).as_ptr());
            }
        }
    }
    pub fn colors(&self, hdc: HDC, control: HWND) -> LRESULT {
        let index = self.labels.iter().position(|&label| label == control);
        let (background, foreground, brush) = match index {
            None if self.settings.controls.contains(&control) => (WHITE, INK, 1),
            Some(2 | 4) => (NAVY, CYAN, 2),
            Some(3) => (NAVY, WHITE, 2),
            Some(5 | 7 | 10 | 12 | 14 | 16) => (WHITE, FADED, 1),
            Some(6 | 8 | 9 | 11 | 13 | 15 | 17) => (WHITE, INK, 1),
            Some(0) => (BACK, INK, 0),
            _ => (BACK, FADED, 0),
        };
        unsafe {
            SetTextColor(hdc, foreground);
            SetBkColor(hdc, background);
            SetBkMode(hdc, OPAQUE as i32);
        }
        self.brushes[brush] as LRESULT
    }
    pub fn paint(
        &self,
        hwnd: HWND,
        hdc: HDC,
        snapshot: &Snapshot,
        samples: &[Point],
        indicator: (bool, i32),
        plot: Option<&Plot>,
    ) {
        let mut bounds: RECT = unsafe { zeroed() };
        unsafe {
            GetClientRect(hwnd, &mut bounds);
        }
        let size = (bounds.right, bounds.bottom);
        let key = frame::Key::current(
            self,
            size,
            snapshot,
            samples,
            indicator,
            chrono::Local::now().fixed_offset(),
        );
        let restored = self.frame.take().and_then(|f| f.restore(key.as_ref()?));
        let reuse = restored.is_some();
        let bitmap = restored.or_else(|| frame::Bitmap::new(size));
        unsafe {
            let mem = CreateCompatibleDC(hdc);
            let old = match &bitmap {
                Some(b) if !mem.is_null() => SelectObject(mem, b.handle),
                _ => null_mut(),
            };
            let buffered = !old.is_null();
            let dc = if buffered { mem } else { hdc };
            let rendered = (buffered && reuse)
                || self
                    .renderer
                    .draw(dc, self, snapshot, samples, indicator, plot)
                    .is_ok();
            if !rendered {
                self.renderer.reset();
                FillRect(dc, &bounds, self.brushes[0]);
                chart::label(dc, "界面绘制失败，请重新打开窗口", bounds, DT_CENTER);
            }
            if buffered {
                BitBlt(hdc, 0, 0, bounds.right, bounds.bottom, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old);
            }
            if !mem.is_null() {
                DeleteDC(mem);
            }
            if rendered
                && buffered
                && let (Some(key), Some(bitmap)) = (key, bitmap)
            {
                self.frame.replace(Some(frame::Frame::Visible(key, bitmap)));
            }
        }
    }
    pub fn set_image(&self, path: Option<&Path>) -> io::Result<()> {
        let image = path.map(Picture::load).transpose()?;
        self.invalidate_frame();
        self.image.replace(image);
        Ok(())
    }
    pub fn mouse(&self, hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) {
        let state = self.history();
        if state.visible && message == WM_MOUSEWHEEL {
            self.select(hwnd, if (w >> 16) as i16 > 0 { PREV } else { NEXT });
            return;
        }
        if self.scrolling.get() && message == WM_MOUSEMOVE {
            self.scroll(hwnd, (l >> 16) as i16 as i32);
            return;
        }
        let pos = match message {
            WM_MOUSEMOVE => {
                if self.cursor.get().is_none() {
                    let mut request = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&mut request) } == 0 {
                        return;
                    }
                }
                Some((l as i16 as i32, (l >> 16) as i16 as i32))
            }
            0x02a3 => None,
            _ => return,
        };
        let prev = self.cursor.replace(pos);
        if prev != pos {
            let dpi = self.dpi.get();
            {
                if self.over_button() {
                    unsafe {
                        SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                    }
                }
                let button = |p: Option<(i32, i32)>| p.and_then(|v| home::target(self, v));
                let chart_changed = if state.visible {
                    [pos, prev].into_iter().flatten().any(|(x, y)| {
                        (px(39, dpi)..px(1041, dpi)).contains(&x)
                            && (px(150, dpi)..px(650, dpi)).contains(&y)
                    })
                } else if self.is_home() {
                    let map = self.renderer.hover.borrow();
                    map.hit(prev, dpi) != map.hit(pos, dpi)
                } else {
                    false
                };
                if button(prev) != button(pos) || chart_changed {
                    unsafe {
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
            }
        }
    }
    pub fn read_controls(&self) -> [String; 9] {
        [
            POWER,
            VOLTAGE,
            LINK,
            CYCLE_AGE,
            CYCLE_START,
            CYCLE_USED,
            17,
            18,
            4,
        ]
        .map(|index| {
            let mut data = [0u16; 96];
            let count =
                unsafe { GetWindowTextW(self.labels[index], data.as_mut_ptr(), data.len() as i32) };
            String::from_utf16_lossy(&data[..count.max(0) as usize])
        })
    }
}
impl Drop for View {
    fn drop(&mut self) {
        for brush in self.brushes {
            if !brush.is_null() {
                unsafe {
                    DeleteObject(brush);
                }
            }
        }
    }
}
pub(super) fn child(
    parent: HWND,
    instance: HINSTANCE,
    class: &str,
    title: &str,
    style: u32,
    id: usize,
) -> io::Result<HWND> {
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(title).as_ptr(),
            style,
            0,
            0,
            1,
            1,
            parent,
            id as HMENU,
            instance,
            null(),
        )
    };
    if hwnd.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(hwnd)
    }
}

pub(super) fn test_click(view: &View, hwnd: HWND, x: i32, y: i32) {
    let dpi = view.dpi.get();
    let pos = (px(y, dpi) << 16 | px(x, dpi)) as LPARAM;
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDOWN, 1, pos);
        SendMessageW(hwnd, WM_LBUTTONUP, 0, pos);
    }
}
pub(super) fn capture_scroll_test(view: &View, hwnd: HWND) -> io::Result<()> {
    unsafe {
        SendMessageW(hwnd, WM_MOUSEWHEEL, ((-120i32) << 16) as usize, 0);
    }
    if view.history().page != 1 {
        return Err(io::Error::other("Wheel did not move table"));
    }
    test_click(view, hwnd, 155, 515);
    if view.history().row != Some(1) {
        return Err(io::Error::other("Table row selection failed"));
    }
    test_click(view, hwnd, 1038, 647);
    if view.history().page != view.pages.get() - 1 {
        return Err(io::Error::other("Scrollbar did not reach the oldest row"));
    }
    test_click(view, hwnd, 1038, 470);
    if view.history().page != 0 {
        return Err(io::Error::other("Scrollbar did not return to top"));
    }
    view.select(hwnd, RECENT);
    if view.history().page != 0 || view.history().row.is_some() {
        return Err(io::Error::other("Table reset failed"));
    }
    Ok(())
}
pub(super) fn capture(view: &View, hwnd: HWND, output: &Path) -> io::Result<()> {
    let mut bounds: RECT = unsafe { zeroed() };
    unsafe {
        GetClientRect(hwnd, &mut bounds);
    }
    let (width, height) = (bounds.right, bounds.bottom);
    if !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
        return Err(io::Error::other("Invalid preview dimensions"));
    }
    let bytes = (width * height * 4) as usize;
    let dc = unsafe { CreateCompatibleDC(null_mut()) };
    if dc.is_null() {
        return Err(io::Error::last_os_error());
    }
    let bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: bytes as u32,
            ..unsafe { zeroed() }
        },
        ..unsafe { zeroed() }
    };
    let mut bits: *mut c_void = null_mut();
    let bitmap =
        unsafe { CreateDIBSection(dc, &bitmap_info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if bitmap.is_null() || bits.is_null() {
        unsafe {
            DeleteDC(dc);
        }
        return Err(io::Error::last_os_error());
    }
    let old = unsafe { SelectObject(dc, bitmap) };
    unsafe {
        SendMessageW(hwnd, WM_PRINTCLIENT, dc as usize, PRF_CLIENT as isize);
        // A second frame exercises reuse of the cached Direct2D surface.
        SendMessageW(hwnd, WM_PRINTCLIENT, dc as usize, PRF_CLIENT as isize);
        GdiFlush();
    }
    let result = (|| {
        // The bitmap is still selected and remains live while its backing pixels are written.
        let pixels = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), bytes) };
        let count_color = |color: u32| {
            let [red, green, blue, _] = color.to_le_bytes();
            pixels
                .chunks_exact(4)
                .filter(|p| p[..3] == [blue, green, red])
                .count()
        };
        let rendered = if view.settings_visible() {
            count_color(rgb(211, 87, 66)) > 500 && count_color(rgb(222, 102, 77)) > 100
        } else if view.history().visible {
            count_color(super::chart::CURVE) > 100 && count_color(super::chart::GAP) > 500
        } else {
            count_color(rgb(124, 100, 184)) > 250 && count_color(rgb(27, 25, 34)) > 80
        };
        if !rendered {
            return Err(io::Error::other("The requested view was not rendered"));
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)?;
        file.write_all(b"BM")?;
        file.write_all(&((54 + bytes) as u32).to_le_bytes())?;
        file.write_all(&[0; 4])?;
        file.write_all(&54u32.to_le_bytes())?;
        file.write_all(&40u32.to_le_bytes())?;
        file.write_all(&width.to_le_bytes())?;
        file.write_all(&(-height).to_le_bytes())?;
        file.write_all(&[1, 0, 32, 0])?;
        file.write_all(&0u32.to_le_bytes())?;
        file.write_all(&(bytes as u32).to_le_bytes())?;
        file.write_all(&[0; 16])?;
        file.write_all(pixels)
    })();
    unsafe {
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
    }
    result
}

// A detached thumbnail lets the user move or replace the file while the window is open.
struct Picture {
    token: usize,
    image: *mut gp::GpImage,
    width: i32,
    height: i32,
}
impl Drop for Picture {
    fn drop(&mut self) {
        unsafe {
            if !self.image.is_null() {
                gp::GdipDisposeImage(self.image);
            }
            gp::GdiplusShutdown(self.token);
        }
    }
}
impl Picture {
    const ARGB32: i32 = 0x0026200a;

    fn bad() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "请选择有效的 PNG、JPEG 或 WebP 图片（最大 16 MiB，长宽不超过 4096 像素）",
        )
    }

    fn check_size(width: u32, height: u32) -> io::Result<()> {
        if !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
            return Err(Self::bad());
        }
        Ok(())
    }

    fn webp(file: &mut std::fs::File) -> io::Result<(i32, i32, Vec<u8>)> {
        use std::io::{BufReader, Seek};
        file.rewind()?;
        let mut decoder =
            image_webp::WebPDecoder::new(BufReader::new(file)).map_err(|_| Self::bad())?;
        let (width, height) = decoder.dimensions();
        Self::check_size(width, height)?;
        decoder.set_memory_limit(64 * 1024 * 1024);
        let count = (width * height) as usize;
        let channels = if decoder.has_alpha() { 4 } else { 3 };
        let mut pixels = vec![0u8; count * 4];
        decoder
            .read_image(&mut pixels[..count * channels])
            .map_err(|_| Self::bad())?;
        // GDI+ expects BGRA on Windows. Expand RGB backwards in the same buffer.
        for i in (0..count).rev() {
            let p = i * channels;
            let alpha = if channels == 4 { pixels[p + 3] } else { 255 };
            let bgra = [pixels[p + 2], pixels[p + 1], pixels[p], alpha];
            pixels[i * 4..i * 4 + 4].copy_from_slice(&bgra);
        }
        Ok((width as i32, height as i32, pixels))
    }

    fn load(path: &Path) -> io::Result<Self> {
        use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt};
        let mut file = OpenOptions::new().read(true).share_mode(1).open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || !(24..=16 * 1024 * 1024).contains(&meta.len()) {
            return Err(Self::bad());
        }
        let mut bytes = [0; 24];
        file.read_exact(&mut bytes)?;
        let webp = bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP";
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
            Self::check_size(
                u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
                u32::from_be_bytes(bytes[20..24].try_into().unwrap()),
            )?;
        } else if !webp && !bytes.starts_with(b"\xff\xd8\xff") {
            return Err(Self::bad());
        }
        let input = gp::GdiplusStartupInput {
            GdiplusVersion: 1,
            SuppressExternalCodecs: 1,
            ..Default::default()
        };
        let mut token = 0;
        unsafe {
            if gp::GdiplusStartup(&mut token, &input, null_mut()) != 0 {
                return Err(io::Error::other("无法启动 GDI+"));
            }
            let mut result = Self {
                token,
                image: null_mut(),
                width: 0,
                height: 0,
            };
            let mut original = null_mut();
            // The WebP bitmap borrows these pixels until GdipDisposeImage below.
            let pixels;
            if webp {
                let (w, h, data) = Self::webp(&mut file)?;
                pixels = data;
                let mut bitmap = null_mut();
                if gp::GdipCreateBitmapFromScan0(
                    w,
                    h,
                    w * 4,
                    Self::ARGB32,
                    pixels.as_ptr(),
                    &mut bitmap,
                ) != 0
                {
                    return Err(Self::bad());
                }
                original = bitmap.cast();
            } else {
                let name = path
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>();
                if gp::GdipLoadImageFromFile(name.as_ptr(), &mut original) != 0 {
                    return Err(Self::bad());
                }
            }
            let scaled = result.thumbnail(original);
            gp::GdipDisposeImage(original);
            scaled?;
            Ok(result)
        }
    }

    unsafe fn thumbnail(&mut self, original: *mut gp::GpImage) -> io::Result<()> {
        unsafe {
            let (mut w, mut h) = (0, 0);
            if gp::GdipGetImageWidth(original, &mut w) != 0
                || gp::GdipGetImageHeight(original, &mut h) != 0
            {
                return Err(Self::bad());
            }
            Self::check_size(w, h)?;
            let edge = w.max(h);
            self.width = (w * 384 / edge).max(1) as i32;
            self.height = (h * 384 / edge).max(1) as i32;
            let mut bitmap = null_mut();
            if gp::GdipCreateBitmapFromScan0(
                self.width,
                self.height,
                0,
                Self::ARGB32,
                null(),
                &mut bitmap,
            ) != 0
            {
                return Err(Self::bad());
            }
            self.image = bitmap.cast();
            let mut dc = null_mut();
            if gp::GdipGetImageGraphicsContext(self.image, &mut dc) != 0 {
                return Err(Self::bad());
            }
            gp::GdipSetInterpolationMode(dc, gp::InterpolationModeHighQualityBicubic);
            let status = gp::GdipDrawImageRectI(dc, original, 0, 0, self.width, self.height);
            gp::GdipDeleteGraphics(dc);
            if status != 0 {
                return Err(Self::bad());
            }
            Ok(())
        }
    }
    fn draw(&self, hdc: HDC, x: i32, y: i32, edge: i32) {
        let width = (self.width * edge / 384).max(1);
        let height = (self.height * edge / 384).max(1);
        let mut dc = null_mut();
        unsafe {
            if gp::GdipCreateFromHDC(hdc, &mut dc) == 0 {
                gp::GdipSetInterpolationMode(dc, gp::InterpolationModeHighQualityBicubic);
                gp::GdipDrawImageRectI(
                    dc,
                    self.image,
                    x - width / 2,
                    y - height / 2,
                    width,
                    height,
                );
                gp::GdipDeleteGraphics(dc);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn daily_reference_waits_for_a_full_hour_and_real_drop() {
        let start = chrono::Local::now().fixed_offset();
        let mut s = Snapshot {
            cycle_start: Some(start),
            cycle_used: Some(3),
            ..Default::default()
        };
        s.last_read_at = Some(start + chrono::TimeDelta::seconds(3599));
        assert_eq!(daily_drain(&s), "样本积累中");
        s.last_read_at = Some(start + chrono::TimeDelta::hours(1));
        assert_eq!(daily_drain(&s), "每日约 72.0%");
        s.last_read_at = Some(start + chrono::TimeDelta::hours(7));
        assert_eq!(daily_drain(&s), "每日约 10.3%");
        s.cycle_used = Some(0);
        assert_eq!(daily_drain(&s), "样本积累中");
        assert_eq!(tier_label("verified_community"), "社区验证");
        assert_eq!(tier_label("catalog_only"), "仅目录收录");
    }
    #[test]
    fn tooltip_matches_qt_raw_voltage_and_age() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-12T13:40:48+08:00").unwrap();
        let mut s = Snapshot {
            model_name: "ATK F1 V2 Ultimate (8K)".into(),
            display_percent: Some(95),
            estimated_percent: Some(95),
            firmware_percent: Some(95),
            voltage_mv: Some(4308),
            filtered_mv: Some(4303),
            last_read_at: Some(at),
            ..Default::default()
        };
        assert_eq!(
            tooltip_at(&s, at + chrono::TimeDelta::seconds(1)),
            "ATK F1 V2 Ultimate (8K) · 电压估算 95%\n原始电压 4.308 V (4308 mV) · 固件原报 95%\n接收时间 12/12 13:40:48 · 距今 1 秒 · 最近取得的回复；充电状态 unknown"
        );
        s.cached = true;
        assert!(tooltip_at(&s, at).contains("历史读数"));
        s.estimated_percent = None;
        s.voltage_mv = None;
        assert!(tooltip_at(&s, at).contains("无电压字段"));
    }
    #[test]
    fn home_low_state_matches_the_configured_alert_threshold() {
        use crate::overview::{Preferences, alerts::Alert};
        for threshold in [10, 20, 30] {
            let prefs = Preferences {
                threshold,
                ..Preferences::default()
            };
            for (percent, state) in [
                (threshold - 1, "低电"),
                (threshold, "低电"),
                (threshold + 1, "实时"),
            ] {
                let s = Snapshot {
                    status: "success",
                    display_percent: Some(percent),
                    ..Snapshot::default()
                };
                assert_eq!(reading_state(&s, threshold), state);
                assert_eq!(
                    Alert::default().ready(prefs, &s, std::time::Instant::now()),
                    state == "低电"
                );
            }
        }
        let mut s = Snapshot {
            display_percent: Some(25),
            cached: true,
            ..Snapshot::default()
        };
        assert_eq!(reading_state(&s, 30), "未更新");
        s.status = "protocol_pending_capture";
        assert_eq!(reading_state(&s, 30), "待适配");
    }
    #[test]
    fn wireless_idle_marks_last_reading_without_mislabeling_other_failures() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-12T13:40:48+08:00").unwrap();
        let threshold = crate::overview::Preferences::default().threshold;
        let mut s = Snapshot {
            cached: true,
            wireless_idle: true,
            status: "timeout",
            ..Default::default()
        };
        assert_eq!(reading_state(&s, threshold), "疑似休眠");
        assert!(tooltip_at(&s, at).contains("疑似休眠，暂无电量读数"));
        s.display_percent = Some(18);
        s.firmware_percent = Some(18);
        s.last_read_at = Some(at);
        for status in ["timeout", "device_asleep"] {
            s.status = status;
            assert_eq!(connection(&s), "2.4G 无线");
            assert_eq!(reading_state(&s, threshold), "疑似休眠");
            assert!(reading_note(&s).contains("疑似休眠"));
            let tip = tooltip_at(&s, at + chrono::TimeDelta::seconds(65));
            assert!(tip.contains("固件电量 18%"));
            assert!(tip.contains("距今 65 秒 · 疑似休眠，显示上次读数"));
        }
        s.wireless_idle = false;
        s.status = "timeout";
        s.wired = Some(true);
        assert_eq!(reading_state(&s, threshold), "未更新");
        assert!(!tooltip_at(&s, at).contains("休眠"));
        s.status = "receiver_absent";
        s.wired = None;
        assert_eq!(reading_state(&s, threshold), "未连接");
        s.status = "success";
        s.cached = false;
        s.wired = Some(false);
        assert_eq!(reading_state(&s, threshold), "低电");
        assert!(!tooltip_at(&s, at).contains("休眠"));
    }
    #[test]
    fn overview_distinguishes_unestimated_held_cached_and_extrapolated() {
        let mut s = Snapshot {
            model_name: "测试型号".into(),
            display_percent: Some(43),
            firmware_percent: Some(43),
            ..Default::default()
        };
        assert_eq!(reading_note(&s), "固件原报");
        assert!(tooltip(&s).starts_with("测试型号"));
        s.estimated_percent = Some(34);
        s.filtered_mv = Some(3700);
        s.extrapolated_low = true;
        s.voltage_mv = Some(3705);
        assert!(tooltip(&s).contains("3.705 V (3705 mV)"));
        assert!(reading_note(&s).starts_with("低段外推"));
        s.sag_pending = true;
        assert!(reading_note(&s).contains("压降待确认"));
        s.charge_held = true;
        s.cached = true;
        assert!(reading_note(&s).starts_with("估算暂缓"));
        assert!(reading_note(&s).contains("上次读数"));
    }
    #[test]
    fn picture_jpeg_and_webp_keep_aspect_alpha_and_release_source_files() -> io::Result<()> {
        use image_webp::{ColorType, EncoderParams, WebPEncoder};
        use std::{fs, os::windows::ffi::OsStrExt};
        let dir = crate::storage::tests::fixture()?;
        let path = dir.join("测试 图片.webp");
        for (format, color, lossy) in [
            (ColorType::Rgb8, &[255, 0, 0][..], false),
            (ColorType::Rgba8, &[255, 0, 0, 128][..], false),
            (ColorType::Rgb8, &[255, 0, 0][..], true),
        ] {
            let mut encoder = WebPEncoder::new(fs::File::create(&path)?);
            let mut settings = EncoderParams::default();
            settings.use_lossy = lossy;
            encoder.set_params(settings);
            encoder
                .encode(&color.repeat(32 * 16), 32, 16, format)
                .unwrap();
            let pic = Picture::load(&path)?;
            fs::remove_file(&path)?;
            assert_eq!((pic.width, pic.height), (384, 192));
            let mut pixel = 0;
            assert_eq!(
                unsafe { gp::GdipBitmapGetPixel(pic.image.cast(), 192, 96, &mut pixel) },
                0
            );
            let [alpha, r, g, b] = pixel.to_be_bytes();
            assert!(alpha.abs_diff(*color.get(3).unwrap_or(&255)) <= 1);
            assert!(r > 220 && g < 30 && b < 30);
            if lossy {
                let jpg = path.with_extension("jpg");
                let jpeg = path.with_extension("jpeg");
                let name: Vec<u16> = jpg.as_os_str().encode_wide().chain([0]).collect();
                let encoder =
                    windows_sys::core::GUID::from_u128(0x557cf401_1a04_11d3_9a73_0000f81ef32e);
                assert_eq!(
                    unsafe { gp::GdipSaveImageToFile(pic.image, name.as_ptr(), &encoder, null()) },
                    0
                );
                let first = Picture::load(&jpg)?;
                fs::rename(&jpg, &jpeg)?;
                let second = Picture::load(&jpeg)?;
                fs::remove_file(jpeg)?;
                for img in [first, second] {
                    assert_eq!((img.width, img.height), (384, 192));
                }
            }
        }
        fs::remove_dir(dir)
    }

    #[test]
    fn picture_refuses_oversized_and_damaged_files() -> io::Result<()> {
        use image_webp::{ColorType, WebPEncoder};
        use std::fs;
        let dir = crate::storage::tests::fixture()?;
        let path = dir.join("oversize.webp");
        WebPEncoder::new(fs::File::create(&path)?)
            .encode(&vec![0; 4097 * 3], 4097, 1, ColorType::Rgb8)
            .unwrap();
        assert!(Picture::load(&path).is_err());
        fs::write(&path, b"RIFF\0\0\0\0WEBPVP8L\x05\0\0\0broken")?;
        assert!(Picture::load(&path).is_err());
        WebPEncoder::new(fs::File::create(&path)?)
            .encode(&[0; 16 * 3], 4, 4, ColorType::Rgb8)
            .unwrap();
        drop(Picture::load(&path)?);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_len(16 * 1024 * 1024 + 1)?;
        assert!(Picture::load(&path).is_err());
        fs::remove_file(path)?;
        fs::remove_dir(dir)
    }

    #[test]
    fn png_preview_is_detached_and_invalid_images_are_refused() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "atk-png-{}-{}.png",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap()
        ));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        f.write_all(&[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15,
            0, 1, 5, 1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ])?;
        drop(f);
        let pic = Picture::load(&path);
        std::fs::write(&path, [0u8; 30])?;
        let invalid = Picture::load(&path);
        std::fs::remove_file(path)?;
        assert_eq!(pic?.width, 384);
        assert!(invalid.is_err());
        Ok(())
    }
}
