// SPDX-License-Identifier: GPL-3.0-or-later
//! Coordinates are logical pixels from the Qt 1080 x 700 dashboard.
use super::{
    CYCLE, DAY, HISTORY, Metric, OVERVIEW, PERCENT, Period, Point, Snapshot, VOLTAGE_TREND, View,
    WEEK, connection, daily_drain, percentage, px, voltage,
};
use crate::overview::receiver::Hint;
use crate::overview::{REFRESH, fonts::pt as font_pt, overview_chart, settings_view, tray};
use std::cell::RefCell;
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct2D::{Common::*, *},
            DirectWrite::*,
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::HDC,
        },
    },
    core::{Interface, Result, w},
};
use windows_numerics::{Matrix3x2, Vector2};
use windows_sys::Win32::Graphics::{Gdi as g, GdiPlus as gp};

#[path = "history_body.rs"]
mod history_body;
#[path = "settings_body.rs"]
mod settings_body;
pub(in crate::overview) const PERIOD_MENU: usize = 250;
pub(in crate::overview) const METRIC_MENU: usize = 251;
type Button = (usize, Box4, &'static str);
type Box4 = [i32; 4];
const INK: u32 = 0xff1b1922;
const SUB: u32 = 0xff5b5768;
const MUTED: u32 = 0xff867e96;
const IRIS: u32 = 0xff7c64b8;
const PALE: u32 = 0x206e58ad;
const VIOLET: u32 = 0xff6e58ad;
pub(in crate::overview) const DEVICE: usize = 240;
pub(in crate::overview) const QUERY_DETAIL: usize = 242;
pub(in crate::overview) const PICK_MODEL: usize = 243;
pub(in crate::overview) const CONFIRM_MODEL: usize = 244;
pub(in crate::overview) const FEEDBACK: usize = 245;
const MODEL_BOX: Box4 = [41, 171, 211, 29];
const CONFIRM_BOX: Box4 = [259, 171, 80, 29];
const FEEDBACK_BOX: Box4 = [41, 171, 165, 29];
const BUTTONS: [(usize, Box4, &str); 11] = [
    (DEVICE, [137, 14, 190, 28], ""),
    (OVERVIEW, [485, 13, 86, 30], "总览"),
    (HISTORY, [575, 13, 86, 30], "历史趋势"),
    (settings_view::PAGE, [665, 13, 86, 30], "偏好设置"),
    (tray::TOGGLE_BADGE, [909, 13, 89, 30], "任务栏直显"),
    (REFRESH, [1008, 13, 52, 30], "刷新"),
    (DAY, [793, 91, 43, 22], "24h"),
    (WEEK, [838, 91, 38, 22], "7天"),
    (CYCLE, [878, 91, 53, 22], "本周期"),
    (PERCENT, [947, 91, 44, 22], "电量"),
    (VOLTAGE_TREND, [993, 91, 42, 22], "电压"),
];

fn buttons(view: &View) -> Vec<Button> {
    let mut items = BUTTONS[..6].to_vec();
    if view.refresh_busy.get().is_some() {
        items.retain(|item| item.0 != REFRESH);
    }
    if view.settings_visible() {
        items.extend(settings_body::buttons(view));
    } else if view.history().visible {
        items.extend(history_body::buttons(view));
    } else {
        items.extend_from_slice(&BUTTONS[6..]);
        match view.receiver.borrow().as_ref() {
            Some(Hint::Confirm { .. }) => items.extend([
                (PICK_MODEL, MODEL_BOX, "选择型号"),
                (CONFIRM_MODEL, CONFIRM_BOX, "确认型号"),
            ]),
            Some(Hint::Unknown(_)) => items.push((FEEDBACK, FEEDBACK_BOX, "导出脱敏诊断包")),
            None => {}
        }
    }
    if !view.warnings.borrow().is_empty() {
        items.push((
            crate::overview::READ_WARNINGS,
            [20, 674, 395, 24],
            "查看读取提示",
        ));
    }
    if !view.details.borrow().is_empty() {
        let left = if view.warnings.borrow().is_empty() {
            20
        } else {
            425
        };
        items.push((QUERY_DETAIL, [left, 674, 806 - left, 24], "查询详情"));
    }
    items
}
pub(super) fn target(view: &View, pos: (i32, i32)) -> Option<usize> {
    if view.is_home()
        && view.refresh_busy.get().is_none()
        && pos.1 < px(674, view.dpi.get())
        && view.receiver.borrow().is_none()
    {
        hit(&BUTTONS, view.dpi.get(), pos)
    } else {
        hit(&buttons(view), view.dpi.get(), pos)
    }
}
fn hit(items: &[Button], dpi: u32, (x, y): (i32, i32)) -> Option<usize> {
    items
        .iter()
        .find(|(_, [l, t, w, h], _)| {
            (px(*l, dpi)..px(l + w, dpi)).contains(&x) && (px(*t, dpi)..px(t + h, dpi)).contains(&y)
        })
        .map(|b| b.0)
}
fn rgba(c: u32) -> D2D1_COLOR_F {
    let [a, r, g, b] = c.to_be_bytes();
    D2D1_COLOR_F {
        a: a as f32 / 255.,
        r: r as f32 / 255.,
        g: g as f32 / 255.,
        b: b as f32 / 255.,
    }
}
fn pt(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}
fn rect([x, y, w, h]: Box4) -> D2D_RECT_F {
    D2D_RECT_F {
        left: x as f32,
        top: y as f32,
        right: (x + w) as f32,
        bottom: (y + h) as f32,
    }
}
pub(super) fn reading_age(s: &Snapshot, now: crate::estimate::Time) -> String {
    match s.last_read_at.map(|at| (now - at).num_minutes()) {
        None => "暂无更新".into(),
        Some(m) if m < 1 => "刚刚".into(),
        Some(m) if m < 60 => format!("{m} 分钟前"),
        Some(m) if m < 1440 => format!("{} 小时前", m / 60),
        Some(m) => format!("{} 天前", m / 1440),
    }
}

pub(in crate::overview) struct Canvas {
    factory: ID2D1Factory,
    target: ID2D1DCRenderTarget,
    write: IDWriteFactory,
    brush: ID2D1SolidColorBrush,
    background_cache: RefCell<Option<ID2D1Bitmap>>,
}
impl Canvas {
    fn new() -> Result<Self> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let target = factory.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                ..Default::default()
            })?;
            let write = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let brush = target.CreateSolidColorBrush(&rgba(INK), None)?;
            Ok(Self {
                factory,
                target,
                write,
                brush,
                background_cache: Default::default(),
            })
        }
    }
    fn color(&self, c: u32) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&rgba(c)) }
        &self.brush
    }
    fn panel(&self, b: Box4, r: f32, c: u32, edge: u32) {
        let mut rr = D2D1_ROUNDED_RECT {
            rect: rect(b),
            radiusX: r,
            radiusY: r,
        };
        unsafe {
            self.target.FillRoundedRectangle(&rr, self.color(c));
            if edge != 0 {
                rr.rect.left += 0.5;
                rr.rect.top += 0.5;
                rr.rect.bottom -= 0.5;
                rr.rect.right -= 0.5;
                self.target
                    .DrawRoundedRectangle(&rr, self.color(edge), 1., None);
            }
        }
    }
    fn text(&self, s: &str, b: Box4, size: i32, weight: i32, c: u32, center: bool) -> Result<()> {
        let align = if center {
            DWRITE_TEXT_ALIGNMENT_CENTER
        } else {
            DWRITE_TEXT_ALIGNMENT_LEADING
        };
        self.draw_text(s, b, (size, weight), c, align, false)
    }
    pub(in crate::overview) fn chart_text(
        &self,
        s: &str,
        b: Box4,
        axis: bool,
        right: bool,
    ) -> Result<()> {
        let align = if right {
            DWRITE_TEXT_ALIGNMENT_TRAILING
        } else {
            DWRITE_TEXT_ALIGNMENT_LEADING
        };
        self.draw_text(
            s,
            b,
            (if axis { font_pt(8) } else { 11 }, 400),
            MUTED,
            align,
            axis,
        )
    }
    fn draw_text(
        &self,
        s: &str,
        b: Box4,
        (size, weight): (i32, i32),
        c: u32,
        align: DWRITE_TEXT_ALIGNMENT,
        axis: bool,
    ) -> Result<()> {
        if s.is_empty() {
            return Ok(());
        }
        unsafe {
            let f = self.write.CreateTextFormat(
                if axis {
                    w!("Segoe UI")
                } else {
                    w!("Microsoft YaHei UI")
                },
                None,
                DWRITE_FONT_WEIGHT(weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size as f32,
                w!("zh-CN"),
            )?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            f.SetTextAlignment(align)?;
            let text = s.encode_utf16().collect::<Vec<_>>();
            // Qt rounds advances in logical pixels for compact labels. Keep the
            // large ring number and the chart axes on natural DirectWrite metrics.
            let compact = !axis && matches!((size, weight), (12, 600) | (15, 600) | (11, 400));
            let layout = if compact {
                self.write.CreateGdiCompatibleTextLayout(
                    &text,
                    &f,
                    b[2] as f32,
                    b[3] as f32,
                    1.,
                    None,
                    false,
                )?
            } else {
                self.write
                    .CreateTextLayout(&text, &f, b[2] as f32, b[3] as f32)?
            };
            if let Ok(advanced) = layout.cast::<IDWriteTextLayout1>() {
                let range = DWRITE_TEXT_RANGE {
                    startPosition: 0,
                    length: text.len() as u32,
                };
                if !compact {
                    advanced.SetPairKerning(true, range)?;
                }
                if weight == 800 {
                    advanced.SetCharacterSpacing(0., 0.4, 0., range)?;
                }
                if s == "MOUSE" {
                    advanced.SetCharacterSpacing(0., 6., 0., range)?;
                }
            }
            self.target.DrawTextLayout(
                pt(
                    b[0] as f32,
                    b[1] as f32 + if compact && weight == 600 { 0.6 } else { 0. },
                ),
                &layout,
                self.color(c),
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
            Ok(())
        }
    }
    fn gradient(&self, colors: &[(f32, u32)]) -> Result<ID2D1GradientStopCollection> {
        let stops = colors
            .iter()
            .map(|&(position, c)| D2D1_GRADIENT_STOP {
                position,
                color: rgba(c),
            })
            .collect::<Vec<_>>();
        unsafe {
            self.target
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
        }
    }
    fn background(&self, home: bool) -> Result<()> {
        let area = rect([0, 0, 1080, 700]);
        unsafe {
            let stops = self.gradient(&[(0., 0xfff9f7fa), (0.52, 0xfff8f6f3), (1., 0xfff2f7f5)])?;
            let base = self.target.CreateLinearGradientBrush(
                &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: pt(0., 0.),
                    endPoint: pt(1080., 700.),
                },
                None,
                &stops,
            )?;
            self.target.FillRectangle(&area, &base);
            for (x, y, c) in [
                (64.8, 56., 0x34eec99e),
                (1015.2, 70., 0x34c8b9e8),
                (972., 644., 0x36a4d4c4),
                (108., 644., 0x31f0b2a2),
            ] {
                let stops = self.gradient(&[(0., c), (1., c & 0xffffff)])?;
                let glow = self.target.CreateRadialGradientBrush(
                    &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                        center: pt(x, y),
                        radiusX: 540.6,
                        radiusY: 540.6,
                        ..Default::default()
                    },
                    None,
                    &stops,
                )?;
                self.target.FillRectangle(&area, &glow);
            }
        }
        self.panel([0, 0, 1080, 56], 0., 0xb8faf8fc, 0);
        self.panel([0, 55, 1080, 1], 0., 0xeeffffff, 0);
        self.panel([0, 672, 1080, 28], 0., 0xb0f6f4f9, 0);
        self.panel([0, 672, 1080, 1], 0., 0xeeffffff, 0);
        if home {
            for b in [[20, 68, 340, 594], [374, 68, 686, 594]] {
                self.panel(b, 16., 0xdcffffff, 0xf7ffffff)
            }
        }
        self.panel([480, 8, 276, 40], 13., 0xc3f1eff6, 0x78d4cde2);
        if home {
            for b in [[789, 87, 146, 30], [943, 87, 96, 30]] {
                self.panel(b, 10., 0xaff1eff6, 0x78d4cde2)
            }
        }
        for (x, y) in [(28, 23), (23, 28), (33, 28), (28, 33)] {
            unsafe {
                self.target.SetTransform(&Matrix3x2 {
                    M11: 0.707,
                    M12: 0.707,
                    M21: -0.707,
                    M22: 0.707,
                    M31: x as f32,
                    M32: y as f32,
                });
            }
            self.panel([-2, -2, 4, 4], 0., IRIS, 0);
        }
        unsafe {
            self.target.SetTransform(&Matrix3x2 {
                M11: 1.,
                M22: 1.,
                ..Default::default()
            });
        }
        self.text("ATK-Pulse", [46, 8, 90, 40], 16, 700, INK, false)?;
        if !home {
            return Ok(());
        }
        unsafe {
            self.target.SetTransform(&Matrix3x2 {
                M12: 1.,
                M21: -1.,
                M31: 342.,
                M32: 322.,
                ..Default::default()
            })
        }
        self.text(
            "MOUSE",
            [-70, -14, 140, 28],
            font_pt(11),
            700,
            0x0c5b5768,
            true,
        )?;
        unsafe {
            self.target.SetTransform(&Matrix3x2 {
                M11: 1.,
                M22: 1.,
                ..Default::default()
            })
        }
        self.text("电量走势", [395, 87, 120, 30], 14, 700, INK, false)?;
        Ok(())
    }
    fn ring(&self, s: &Snapshot) -> Result<()> {
        let circle = D2D1_ELLIPSE {
            point: pt(190., 329.),
            radiusX: 92.,
            radiusY: 92.,
        };
        let n = s.display_percent.unwrap_or(0).clamp(0, 100);
        unsafe {
            self.target
                .DrawEllipse(&circle, self.color(0xdce3e0eb), 3.8, None);
            if n > 0 {
                let path = self.factory.CreatePathGeometry()?;
                let sink = path.Open()?;
                sink.BeginFigure(pt(190., 237.), D2D1_FIGURE_BEGIN_HOLLOW);
                // Two arcs also handle a fully charged cell (coincident arc endpoints).
                let mut end = pt(190., 237.);
                for i in 1..=2 {
                    let a = std::f32::consts::PI * n as f32 * i as f32 / 100.;
                    end = pt(190. + 92. * a.sin(), 329. - 92. * a.cos());
                    sink.AddArc(&D2D1_ARC_SEGMENT {
                        point: end,
                        size: D2D_SIZE_F {
                            width: 92.,
                            height: 92.,
                        },
                        sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                        arcSize: D2D1_ARC_SIZE_SMALL,
                        rotationAngle: 0.,
                    });
                }
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                sink.Close()?;
                let c = if s.cached {
                    MUTED
                } else if n <= 20 {
                    0xffd66853
                } else {
                    IRIS
                };
                let low = !s.cached && n <= 20;
                if low {
                    let stops = self.gradient(&[(0., 0xffde725c), (1., 0xffc45545)])?;
                    let grad = self.target.CreateLinearGradientBrush(
                        &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                            startPoint: pt(98., 237.),
                            endPoint: pt(282., 421.),
                        },
                        None,
                        &stops,
                    )?;
                    self.target.DrawGeometry(&path, &grad, 3.8, None);
                } else {
                    self.target.DrawGeometry(&path, self.color(c), 3.8, None);
                }
                for point in [pt(190., 237.), end] {
                    self.target.FillEllipse(
                        &D2D1_ELLIPSE {
                            point,
                            radiusX: 1.9,
                            radiusY: 1.9,
                        },
                        self.color(c),
                    );
                }
            }
        }
        let pct = if s.display_percent.is_some() {
            percentage(s.display_percent)
        } else {
            "--%".into()
        };
        self.text(
            &pct,
            [105, 285, 170, 72],
            font_pt(34),
            600,
            if s.display_percent.is_some() {
                INK
            } else {
                MUTED
            },
            true,
        )?;
        let v = if s.voltage_mv.is_some() {
            voltage(s)
        } else if s.display_percent.is_some() {
            "固件电量".into()
        } else if s.sleeping() {
            "暂无读数".into()
        } else {
            "等待连接".into()
        };
        self.text(&v, [115, 344, 150, 26], font_pt(11), 600, SUB, true)?;
        let sub = if s.charge_held {
            "估算暂缓"
        } else if s.extrapolated_low {
            "低段外推"
        } else if s.estimated_percent.is_none() && s.voltage_mv.is_some() {
            "固件原报"
        } else {
            ""
        };
        self.text(sub, [115, 366, 150, 23], font_pt(9), 500, MUTED, true)
    }

    fn controls(&self, view: &View, s: &Snapshot, badge: bool) -> Result<()> {
        let sel = view.home.get();
        let hover = view.cursor.get().and_then(|p| target(view, p));
        for (id, b, name) in BUTTONS {
            if !view.is_home() && b[1] > 55 {
                break;
            }
            let over = hover == Some(id);
            let active = match id {
                OVERVIEW => view.is_home(),
                HISTORY => view.history().visible,
                settings_view::PAGE => view.settings_visible(),
                DAY => sel.period == Period::Day,
                WEEK => sel.period == Period::Week,
                CYCLE => sel.period == Period::Cycle,
                PERCENT => sel.metric == Metric::Percent,
                VOLTAGE_TREND => sel.metric == Metric::Voltage,
                _ => false,
            };
            let bg = if view.pressed.get() == Some(id) {
                0xffe4deee
            } else if over {
                0xffeae5f2
            } else {
                0xa8f1eff6
            };
            match id {
                DEVICE => {
                    self.panel(b, 10., bg, if over { IRIS } else { 0 });
                    let model = if s.model_name.is_empty() {
                        "选择设备"
                    } else {
                        &s.model_name
                    };
                    let label = if model.chars().count() > 23 {
                        format!("{}…", model.chars().take(20).collect::<String>())
                    } else {
                        model.to_owned()
                    };
                    self.text(&label, [148, 14, 153, 28], 12, 600, INK, false)?;
                    unsafe {
                        for x in [310., 318.] {
                            self.target.DrawLine(
                                pt(x, 26.),
                                pt(314., 30.),
                                self.color(SUB),
                                1.5,
                                None,
                            );
                        }
                    }
                }
                tray::TOGGLE_BADGE => {
                    self.panel(
                        b,
                        10.,
                        if badge && !over { 0x187c64b8 } else { bg },
                        0x487c64b8,
                    );
                    self.text(
                        if badge {
                            "● 任务栏直显"
                        } else {
                            "○ 任务栏直显"
                        },
                        b,
                        11,
                        if badge { 700 } else { 600 },
                        if badge { 0xff5e489d } else { MUTED },
                        true,
                    )?;
                }
                REFRESH => {
                    if let Some(label) = view.refresh_busy.get() {
                        self.panel(b, 10., 0xa8f1eff6, 0x65d4cde2);
                        self.text(label, b, 11, 600, MUTED, true)?;
                    } else {
                        self.panel(b, 10., if over { bg } else { 0xd2ffffff }, 0x9bd4cde2);
                        self.text(name, b, 11, 700, SUB, true)?;
                    }
                }
                _ => {
                    let nav = b[1] == 13;
                    if active {
                        self.panel(b, 9., 0xf5ffffff, 0x2a7c64b8);
                        if nav {
                            self.panel([b[0] + 33, 38, 20, 3], 1.5, 0xffd66853, 0);
                        } else {
                            self.panel([b[0] + 6, 111, b[2] - 12, 2], 1., 0x477c64b8, 0);
                        }
                    } else if over {
                        self.panel(b, 9., bg, 0);
                    }
                    self.text(
                        name,
                        if nav && active {
                            [b[0], b[1] - 1, b[2], b[3] - 1]
                        } else {
                            b
                        },
                        if nav { font_pt(10) } else { 11 },
                        if active { 700 } else { 600 },
                        if active { INK } else { SUB },
                        true,
                    )?;
                }
            }
            if view.key_focus.get() == Some(id) {
                self.panel(b, 9., 0, IRIS);
            }
        }
        Ok(())
    }
    fn receiver_hint(&self, view: &View) -> Result<()> {
        let hint = view.receiver.borrow();
        let Some(hint) = hint.as_ref() else {
            return Ok(());
        };
        let hover = view.cursor.get().and_then(|p| target(view, p));
        let over = |id| hover == Some(id) || view.key_focus.get() == Some(id);
        match hint {
            Hint::Confirm {
                choice,
                model,
                from_history,
            } => {
                let suffix = if choice.recommended_model_id.as_ref() == Some(model) {
                    if *from_history {
                        "历史记录推荐"
                    } else {
                        "推荐型号"
                    }
                } else {
                    "请选择型号"
                };
                let text = format!("共用接收器 {} · {suffix}", choice.vid_pid);
                self.text(&text, [41, 143, 298, 22], 12, 600, VIOLET, false)?;
                self.panel(
                    MODEL_BOX,
                    8.,
                    0xfffcfbff,
                    if over(PICK_MODEL) { VIOLET } else { 0xffcec5de },
                );
                let name = choice
                    .candidates
                    .iter()
                    .find(|m| m.id == *model)
                    .map_or("选择型号", |m| m.name.as_str());
                self.text(name, [50, 171, 176, 29], 12, 600, INK, false)?;
                self.text("▾", [226, 171, 22, 29], 12, 600, SUB, true)?;
                self.panel(
                    CONFIRM_BOX,
                    8.,
                    if over(CONFIRM_MODEL) { VIOLET } else { IRIS },
                    0,
                );
                self.text("确认型号", CONFIRM_BOX, 12, 600, 0xffffffff, true)?;
            }
            Hint::Unknown(id) => {
                self.text(
                    &format!("尚未收录 {id} · 可导出诊断包反馈"),
                    [41, 143, 298, 22],
                    12,
                    600,
                    VIOLET,
                    false,
                )?;
                self.panel(
                    FEEDBACK_BOX,
                    8.,
                    if over(FEEDBACK) { VIOLET } else { IRIS },
                    0,
                );
                self.text("导出脱敏诊断包…", FEEDBACK_BOX, 12, 600, 0xffffffff, true)?;
            }
        }
        Ok(())
    }
    fn content(
        &self,
        view: &View,
        s: &Snapshot,
        (badge, low_threshold): (bool, i32),
    ) -> Result<()> {
        // Keep the gradient, glows and cards until the DPI changes or the window hides.
        unsafe {
            let mut cache = self.background_cache.borrow_mut();
            if let Some(bitmap) = cache.as_ref() {
                self.target.DrawBitmap(
                    bitmap,
                    None,
                    1.,
                    D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    None,
                );
            } else {
                self.background(view.is_home())?;
                let dpi = view.dpi.get() as f32;
                let props = D2D1_BITMAP_PROPERTIES {
                    pixelFormat: self.target.GetPixelFormat(),
                    dpiX: dpi,
                    dpiY: dpi,
                };
                if let Ok(bitmap) =
                    self.target
                        .CreateBitmap(self.target.GetPixelSize(), None, 0, &props)
                    && bitmap
                        .CopyFromRenderTarget(None, &self.target, None)
                        .is_ok()
                {
                    *cache = Some(bitmap);
                }
            }
        }
        self.controls(view, s, badge)?;
        self.footer(view)?;
        if !view.is_home() {
            return Ok(());
        }
        let (brand, model) = if s.model_name.is_empty() {
            ("ATK-Pulse", "未检测到已适配设备")
        } else {
            s.model_name
                .split_once(' ')
                .unwrap_or(("ATK", &s.model_name))
        };
        self.text(brand, [41, 87, 218, 28], 22, 800, INK, false)?;
        self.text(model, [41, 117, 288, 16], 13, 600, SUB, false)?;
        self.receiver_hint(view)?;
        let pending = s.status == "protocol_pending_capture";
        let estimated = s.estimated_percent.is_some() && !pending;
        self.panel([267, 87, 72, 20], 8., PALE, 0);
        self.text(
            if pending {
                "● 待适配"
            } else if s.display_percent.is_none() {
                "● 暂无读数"
            } else if estimated {
                "● 电压估算"
            } else {
                "● 固件原报"
            },
            [267, 87, 72, 20],
            11,
            700,
            if estimated { VIOLET } else { MUTED },
            true,
        )?;
        self.ring(s)?;
        let elapsed = match s.cycle_minutes {
            Some(m) if m >= 1440 => format!("{}天 {}小时", m / 1440, m % 1440 / 60),
            Some(m) if m >= 60 => format!("{}小时 {}分", m / 60, m % 60),
            Some(m) => format!("{m}分钟"),
            None => "样本积累中".into(),
        };
        let age = reading_age(s, chrono::Local::now().fixed_offset());
        let link = if s.wired.is_none() && !s.sleeping() {
            "未连接"
        } else {
            connection(s)
        };
        let updated = if s.cached && s.last_read_at.is_some() {
            "上次读数"
        } else {
            "最近更新"
        };
        for (b, title, value) in [
            ([41, 525, 117, 53], "连接方式", link.to_owned()),
            ([166, 525, 173, 53], "本周期已用", elapsed),
            ([41, 586, 117, 57], "耗电参考", daily_drain(s)),
            ([166, 586, 173, 57], updated, age),
        ] {
            let [x, y, w, _] = b;
            self.panel(b, 12., 0x8cf4f2f8, 0xe4ffffff);
            let (header_height, value_height) = match title {
                "耗电参考" => (17, 17),
                "最近更新" | "上次读数" => (14, 20),
                _ => (14, 16),
            };
            self.text(
                title,
                [x + 13, y + 10, w - 20, header_height],
                11,
                600,
                MUTED,
                false,
            )?;
            self.text(
                &value,
                [x + 13, y + 13 + header_height, w - 19, value_height],
                13,
                700,
                INK,
                false,
            )?;
        }
        let state = super::reading_state(s, low_threshold);
        let pill = match state.chars().count() {
            0..=2 => [288, 613, 40, 20],
            3 => [278, 613, 50, 20],
            _ => [268, 613, 60, 20],
        };
        let (bg, fg) = match state {
            "实时" => (PALE, VIOLET),
            "低电" => (0x22d66853, 0xffc45545),
            _ => (0xfff1eff6, MUTED),
        };
        self.panel(pill, 8., bg, 0);
        self.text(state, pill, 11, 700, fg, true)?;
        Ok(())
    }
    fn status_tip(&self, view: &View) -> Result<()> {
        if !view
            .cursor
            .get()
            .is_some_and(|p| target(view, p) == Some(QUERY_DETAIL))
            && view.key_focus.get() != Some(QUERY_DETAIL)
        {
            return Ok(());
        }
        let lines = view.details.borrow();
        if lines.is_empty() {
            return Ok(());
        }
        let h = lines.len() as i32 * 21 + 16;
        self.panel([20, 666 - h, 660, h], 9., 0xfffdfbff, 0xffc6bbdc);
        for (i, line) in lines.iter().enumerate() {
            self.text(
                line,
                [33, 674 - h + i as i32 * 21, 634, 21],
                12,
                if i == 0 { 700 } else { 500 },
                if i == 0 { VIOLET } else { SUB },
                false,
            )?;
        }
        Ok(())
    }
    fn footer(&self, view: &View) -> Result<()> {
        let status = view.status.borrow();
        let warnings = view.warnings.borrow();
        let left = if let Some(first) = warnings.first() {
            let label = format!("{first}  ·  查看提示 ({})", warnings.len());
            self.text(&label, [20, 674, 395, 24], 11, 600, 0xffb34838, false)?;
            425
        } else {
            20
        };
        self.text(
            &status,
            [left, 674, 806 - left, 24],
            11,
            400,
            if status.contains("失败") {
                0xffc45545
            } else {
                MUTED
            },
            false,
        )?;
        self.text(
            concat!(
                "ATK-Pulse V",
                env!("CARGO_PKG_VERSION"),
                " · by @liaman-li · 永久免费开源"
            ),
            [815, 674, 253, 24],
            11,
            400,
            MUTED,
            false,
        )
    }
}

#[derive(Default)]
pub(super) struct Renderer {
    canvas: RefCell<Option<Canvas>>,
    pub(super) hover: RefCell<overview_chart::HoverMap>,
    token: std::cell::Cell<usize>,
}
impl Drop for Renderer {
    fn drop(&mut self) {
        if self.token.get() != 0 {
            unsafe { gp::GdiplusShutdown(self.token.get()) }
        }
    }
}
impl Renderer {
    pub(super) fn release_canvas(&self) {
        self.canvas.take();
    }
    pub(super) fn reset(&self) {
        self.release_canvas();
        self.hover.take();
    }
    pub(super) fn draw(
        &self,
        dc: g::HDC,
        view: &View,
        s: &Snapshot,
        history: &[Point],
        indicator: (bool, i32),
        plot: Option<&crate::trend::Plot>,
    ) -> Result<()> {
        let dpi = view.dpi.get();
        let p = |n| px(n, dpi);
        let (w, h) = (p(1080), p(700));
        let mut cache = self.canvas.borrow_mut();
        if cache.is_none() {
            *cache = Some(Canvas::new()?);
        }
        let c = cache.as_ref().unwrap();
        let home_history = if view.legacy_only.get() {
            &[][..]
        } else {
            history
        };
        let trend = view
            .is_home()
            .then(|| overview_chart::Trend::new(view.home.get(), home_history, s));
        unsafe {
            if self.token.get() == 0 {
                let input = gp::GdiplusStartupInput {
                    GdiplusVersion: 1,
                    SuppressExternalCodecs: 1,
                    ..Default::default()
                };
                let mut token = 0;
                if gp::GdiplusStartup(&mut token, &input, std::ptr::null_mut()) != 0 {
                    return Err(windows::core::Error::from_thread());
                }
                self.token.set(token);
            }
            c.target.BindDC(
                HDC(dc),
                &RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                },
            )?;
            c.target.SetDpi(dpi as f32, dpi as f32);
            c.target
                .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            c.target.BeginDraw();
            let result = c
                .content(view, s, indicator)
                .and_then(|_| {
                    if let Some(t) = &trend {
                        return t.labels(c, s);
                    }
                    if let Some(p) = plot {
                        history_body::paint(c, view, s, history, p)
                    } else {
                        settings_body::paint(c, view)
                    }
                })
                .and_then(|_| c.status_tip(view));
            c.target.EndDraw(None, None)?;
            result?;
            if let Some(p) = plot {
                history_body::overlay(dc, view, s, history, p);
            }
            let Some(trend) = trend else { return Ok(()) };
            if let Some(pic) = view.image.borrow().as_ref() {
                let edge = p(126);
                let temp = g::CreateCompatibleDC(dc);
                let bmp = g::CreateCompatibleBitmap(dc, edge, edge);
                if !temp.is_null() && !bmp.is_null() {
                    let prev = g::SelectObject(temp, bmp);
                    let (x, y) = (p(190) - edge / 2, p(329) - edge / 2);
                    g::BitBlt(temp, 0, 0, edge, edge, dc, x, y, g::SRCCOPY);
                    pic.draw(temp, edge / 2, edge / 2, edge);
                    g::GdiAlphaBlend(
                        dc,
                        x,
                        y,
                        edge,
                        edge,
                        temp,
                        0,
                        0,
                        edge,
                        edge,
                        g::BLENDFUNCTION {
                            BlendOp: 0,
                            BlendFlags: 0,
                            SourceConstantAlpha: 61,
                            AlphaFormat: 0,
                        },
                    );
                    g::SelectObject(temp, prev);
                }
                g::DeleteObject(bmp);
                g::DeleteDC(temp);
            }
            trend.paint(
                dc,
                dpi,
                view.cursor.get(),
                &mut self.hover.borrow_mut(),
                s,
                &view.fonts.borrow(),
            );
        }
        Ok(())
    }
}

pub(super) fn focus(view: &View, current: Option<usize>, reverse: bool) -> usize {
    focus_next(&buttons(view), current, reverse)
}
fn focus_next(items: &[Button], current: Option<usize>, reverse: bool) -> usize {
    let n = items.len();
    let i = items.iter().position(|b| Some(b.0) == current);
    items[if reverse {
        (i.unwrap_or(0) + n - 1) % n
    } else {
        i.map_or(0, |v| (v + 1) % n)
    }]
    .0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn buttons_follow_dpi_and_tab_order() {
        for dpi in [96, 120, 144, 192] {
            let mut prev = None;
            for (id, [x, y, w, h], _) in BUTTONS {
                assert_eq!(
                    hit(&BUTTONS, dpi, (px(x + w / 2, dpi), px(y + h / 2, dpi))),
                    Some(id)
                );
                assert_eq!(focus_next(&BUTTONS, prev, false), id);
                prev = Some(id);
            }
            assert_eq!(hit(&BUTTONS, dpi, (px(190, dpi), px(329, dpi))), None);
            assert_eq!(focus_next(&BUTTONS, prev, false), DEVICE);
        }
    }
}
