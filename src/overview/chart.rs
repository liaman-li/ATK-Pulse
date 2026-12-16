// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    overview_chart,
    view::{HistoryView, px, rgb},
    wide,
};
use crate::{
    estimate::Time,
    trend::{Metric, Plot, Point},
};
use chrono::Local;
use windows_sys::Win32::Graphics::GdiPlus as gp;
use windows_sys::Win32::{
    Foundation::{POINT, RECT, SIZE},
    Graphics::Gdi::*,
};

pub(super) const CURVE: u32 = rgb(124, 100, 184);
pub(super) const GAP: u32 = rgb(244, 241, 248);
const TOOLTIP: u32 = rgb(252, 251, 254);

pub(super) fn label(dc: HDC, text: &str, mut rect: RECT, align: u32) {
    let text = wide(text);
    unsafe {
        DrawTextW(
            dc,
            text.as_ptr(),
            -1,
            &mut rect,
            align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }
}

pub(super) fn mv(value: Option<i32>) -> String {
    value.map_or_else(
        || "—".into(),
        |mv| format!("{:.3} V", f64::from(mv) / 1000.0),
    )
}

fn version(point: &Point) -> String {
    point.source.map_or_else(
        || "当前会话".into(),
        |(major, minor)| format!("V{major}.{minor}"),
    )
}

pub(super) fn source(point: &Point) -> String {
    let version = version(point);
    if point.recovered {
        format!("{version} · 恢复首帧")
    } else {
        version
    }
}

pub(super) fn estimate(point: &Point) -> String {
    point.estimated_percent.map_or_else(
        || "—".into(),
        |percent| {
            let suffix = if point.extrapolated_low {
                "（外推）"
            } else {
                ""
            };
            format!("{percent}%{suffix}")
        },
    )
}

fn tooltip_rows(point: &Point) -> Vec<String> {
    let mode = point.query_mode.trim();
    let mode = if mode.is_empty() || mode.len() > 20 || mode.chars().any(char::is_control) {
        "unknown"
    } else {
        mode
    };
    let percent = point
        .firmware_percent
        .map_or_else(|| "—".into(), |p| format!("{p}%"));
    let mut rows = vec![format!(
        "时间：{}",
        point.at.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S")
    )];
    let voltage = point
        .mv
        .map_or_else(|| "—".into(), |raw| format!("{raw} mV ({})", mv(point.mv)));
    if let Some(reason @ ("uncalibrated" | "unbound")) = point.fallback_reason {
        let note = if reason == "unbound" {
            "型号待确认"
        } else {
            "未标定"
        };
        rows.push(format!("当前口径：固件原报 {percent}（{note}）"));
        rows.push(format!("原始电压：{voltage}"));
    } else {
        rows.push(match point.fallback_reason {
            Some("no_voltage") => format!("电压估算：—（缺少电压读数，回退固件 {percent}）"),
            Some("out_of_range") => format!("电压估算：—（电压超出估算范围，回退固件 {percent}）"),
            _ => format!("电压估算：{}", estimate(point)),
        });
        rows.push(format!("固件原报：{percent}"));
        let filtered = point
            .filtered_mv
            .map_or_else(|| "—".into(), |v| format!("{:.1} mV", f64::from(v)));
        rows.push(format!("原始电压：{voltage} · 滤波电压：{filtered}"));
    }
    rows.push(format!("来源：{} · {mode}", version(point)));
    let mut tags = Vec::new();
    if point.recovered {
        tags.push("恢复后首帧");
    }
    if point.sag_pending {
        tags.push("压降待确认");
    }
    if point.charge_held {
        tags.push("估算暂缓");
    }
    if !tags.is_empty() {
        rows.push(format!("标记：{}", tags.join(" / ")));
    }
    rows
}

pub(super) fn tooltip(
    dc: HDC,
    panel: RECT,
    point: &Point,
    coordinates: POINT,
    dpi: u32,
    font: HFONT,
) {
    let p = |n| px(n, dpi);
    let rows = tooltip_rows(point);
    let pad = p(14);
    let line = p(16);
    let height = 2 * p(8) + line * rows.len() as i32;
    let max_width = panel.right - panel.left - 2 * p(4);
    if max_width <= 2 * pad || panel.bottom - panel.top < height {
        return;
    }
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, rgb(27, 25, 34));
        let width = rows
            .iter()
            .map(|row| {
                let text = wide(row);
                let mut size = SIZE::default();
                if GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32 - 1, &mut size) == 0 {
                    max_width
                } else {
                    size.cx + 2 * pad
                }
            })
            .max()
            .unwrap_or(max_width)
            .min(max_width);
        let x = if coordinates.x + width + p(16) <= panel.right {
            coordinates.x + p(10)
        } else {
            coordinates.x - width - p(10)
        }
        .clamp(panel.left + p(4), panel.right - width - p(4));
        let y = (coordinates.y - height / 2).clamp(panel.top, panel.bottom - height);
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, TOOLTIP);
        SetDCPenColor(dc, CURVE);
        RoundRect(dc, x, y, x + width, y + height, p(12), p(12));
        for (i, text) in rows.iter().enumerate() {
            let top = y + p(8) + line * i as i32;
            label(
                dc,
                text,
                RECT {
                    left: x + pad,
                    top,
                    right: x + width - pad + p(2),
                    bottom: top + line,
                },
                DT_LEFT,
            );
        }
        RestoreDC(dc, saved);
    }
}

pub(super) const LEFT: f32 = 85.;
pub(super) const RIGHT: f32 = 1027.;
pub(super) const TOP: f32 = 166.;
pub(super) const BOTTOM: f32 = 358.;

// The visible series determine both the legend and which values affect the axis.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Series {
    Voltage,
    Percent,
    FirmwareOnly,
    Comparison,
}
impl Series {
    pub(super) fn new(state: HistoryView, plot: &Plot) -> Self {
        if state.metric == Metric::Voltage {
            Self::Voltage
        } else if plot.had_samples && !plot.has_estimate {
            Self::FirmwareOnly
        } else if state.firmware_enabled() && !plot.firmware.is_empty() {
            Self::Comparison
        } else {
            Self::Percent
        }
    }

    pub(super) fn legend(self) -> &'static str {
        match self {
            Self::Voltage => "— 电压变化   ■ 休眠空窗",
            Self::FirmwareOnly => "— 固件电量   ■ 休眠空窗",
            Self::Comparison => "— 电压估算   - - 固件原报   ■ 休眠空窗",
            Self::Percent => "— 电量变化   ■ 休眠空窗",
        }
    }

    pub(super) fn bounds(self, plot: &Plot, auto: bool) -> (f64, f64) {
        let metric = match self {
            Self::Voltage => Metric::Voltage,
            _ => Metric::Percent,
        };
        let reference = if self == Self::Comparison {
            plot.firmware.as_slice()
        } else {
            &[]
        };
        let values = plot.segments.iter().chain(reference).flatten().map(|p| p.1);
        overview_chart::bounds(metric, auto, values)
    }

    // The graphics and pen must be live handles from the current drawing layer.
    pub(super) unsafe fn draw_firmware(
        self,
        g: *mut gp::GpGraphics,
        pen: *mut gp::GpPen,
        points: &mut Vec<gp::PointF>,
        plot: &Plot,
        project: impl Fn(Time, i32) -> gp::PointF,
    ) {
        if self != Self::Comparison {
            return;
        }
        unsafe {
            gp::GdipSetPenColor(pen, 0x66867e96);
            gp::GdipSetPenDashStyle(pen, gp::DashStyleDash);
            gp::GdipSetPenWidth(pen, 1.2);
            for seg in plot.firmware.iter().filter(|s| s.len() > 1) {
                points.clear();
                points.extend(seg.iter().map(|&(t, v)| project(t, v)));
                gp::GdipDrawLines(g, pen, points.as_ptr(), points.len() as i32);
            }
            gp::GdipSetPenDashStyle(pen, gp::DashStyleSolid);
        }
    }
}

pub(super) struct Graph<'a> {
    pub rows: &'a [Point],
    pub low: f64,
    pub high: f64,
    pub range: Option<(Time, Time)>,
    pub series: Series,
    plot: &'a Plot,
    metric: Metric,
}
impl<'a> Graph<'a> {
    pub fn new(state: HistoryView, history: &'a [Point], plot: &'a Plot, auto: bool) -> Self {
        let rows = &history[plot.samples.clone()];
        let series = Series::new(state, plot);
        let (low, high) = series.bounds(plot, auto);
        let range = plot
            .segments
            .first()
            .and_then(|s| s.first())
            .zip(plot.segments.last().and_then(|s| s.last()))
            .map(|(a, b)| (a.0, b.0));
        Self {
            rows,
            low,
            high,
            range,
            series,
            plot,
            metric: state.metric,
        }
    }
    pub fn x(&self, t: Time) -> f32 {
        let frac = match self.range {
            Some((first, last)) if last > first => ((t - first).num_milliseconds() as f32
                / (last - first).num_milliseconds().max(1) as f32)
                .clamp(0., 1.),
            _ => 0.5,
        };
        LEFT + (RIGHT - LEFT) * frac
    }
    fn point(&self, t: Time, value: i32) -> gp::PointF {
        let frac = ((value as f64 - self.low) / (self.high - self.low)).clamp(0., 1.);
        gp::PointF {
            X: self.x(t),
            Y: BOTTOM - (BOTTOM - TOP) * frac as f32,
        }
    }
    fn hover(&self, (cx, cy): (i32, i32), scale: f32) -> Option<(gp::PointF, &Point)> {
        let (cx, cy) = (cx as f32 / scale, cy as f32 / scale);
        if !(39. ..=1041.).contains(&cx) || !(154. ..=382.).contains(&cy) {
            return None;
        }
        let i = self.rows.partition_point(|p| self.x(p.at) < cx - 22.);
        let j = self.rows.partition_point(|p| self.x(p.at) <= cx + 22.);
        self.rows[i..j]
            .iter()
            .filter_map(|row| {
                let value = match self.metric {
                    Metric::Percent => row.percent,
                    Metric::Voltage => row.mv?,
                };
                let p = self.point(row.at, value);
                let (dx, dy) = (p.X - cx, p.Y - cy);
                (dy.abs() <= 64.).then_some((dx * dx + (dy * 0.45).powi(2), p, row))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, p, row)| (p, row))
    }
    pub fn draw(&self, dc: HDC, dpi: u32, cursor: Option<(i32, i32)>, short: bool, font: HFONT) {
        if self.range.is_none() {
            return;
        }
        let scale = dpi as f32 / 96.;
        let hover = cursor.and_then(|pos| self.hover(pos, scale));
        let segments = &self.plot.segments;
        let (width, n) = segments
            .iter()
            .filter(|s| s.len() > 1)
            .fold((0., 0), |(sum, n), s| {
                (sum + self.x(s[s.len() - 1].0) - self.x(s[0].0), n + 1)
            });
        let fill = short && segments.len() <= 12 && n > 0 && width >= 12. * n as f32;
        overview_chart::layer(dc, scale, |g, pen, brush| unsafe {
            let mut points = Vec::new();
            self.series
                .draw_firmware(g, pen, &mut points, self.plot, |t, v| self.point(t, v));
            gp::GdipSetPenColor(pen, 0xff7c64b8);
            gp::GdipSetSolidFillColor(brush, 0xff7c64b8);
            gp::GdipSetPenWidth(pen, if fill { 2. } else { 1.8 });
            gp::GdipSetPenLineJoin(pen, gp::LineJoinRound);
            gp::GdipSetPenStartCap(pen, gp::LineCapRound);
            gp::GdipSetPenEndCap(pen, gp::LineCapRound);
            for seg in segments {
                points.clear();
                points.extend(seg.iter().map(|&(t, v)| self.point(t, v)));
                if let [p] = points.as_slice() {
                    gp::GdipFillEllipse(g, brush.cast(), p.X - 2.5, p.Y - 2.5, 5., 5.);
                } else {
                    if fill {
                        overview_chart::area(g, &mut points, BOTTOM);
                    }
                    gp::GdipDrawLines(g, pen, points.as_ptr(), points.len() as i32);
                }
            }
            if let Some((p, row)) = hover {
                gp::GdipSetPenWidth(pen, 1.);
                gp::GdipSetPenColor(pen, 0x557c64b8);
                gp::GdipSetPenDashStyle(pen, gp::DashStyleDash);
                gp::GdipDrawLine(g, pen, p.X, TOP, p.X, BOTTOM);
                gp::GdipSetSolidFillColor(brush, 0xffffffff);
                gp::GdipFillEllipse(g, brush.cast(), p.X - 4., p.Y - 4., 8., 8.);
                gp::GdipSetPenWidth(pen, 2.2);
                gp::GdipSetPenDashStyle(pen, gp::DashStyleSolid);
                gp::GdipSetPenColor(
                    pen,
                    if row.recovered {
                        0xffd66853
                    } else {
                        0xff7c64b8
                    },
                );
                gp::GdipDrawEllipse(g, pen, p.X - 4., p.Y - 4., 8., 8.);
            }
        });
        if let Some((p, row)) = hover {
            tooltip(
                dc,
                RECT {
                    left: px(39, dpi),
                    top: px(154, dpi),
                    right: px(1041, dpi),
                    bottom: px(382, dpi),
                },
                row,
                POINT {
                    x: (p.X * scale) as i32,
                    y: (p.Y * scale) as i32,
                },
                dpi,
                font,
            );
        }
    }
}

const RECENT_LIMIT: usize = 50;
const FULL_ROWS: usize = 4;
pub(super) fn pages(history: &[Point]) -> usize {
    history.len().min(RECENT_LIMIT).saturating_sub(FULL_ROWS) + 1
}
pub(super) fn page_rows(history: &[Point], page: usize) -> impl Iterator<Item = &Point> {
    history
        .iter()
        .rev()
        .take(RECENT_LIMIT)
        .skip(page)
        .take(FULL_ROWS + 1)
}
pub(super) fn thumb(pages: usize, page: usize) -> (i32, i32) {
    let height = (177 * FULL_ROWS as i32 / (pages + FULL_ROWS - 1) as i32).max(26);
    let top = 470 + (177 - height) * page as i32 / (pages.saturating_sub(1).max(1) as i32);
    (top, height)
}
pub(super) fn scroll(dpi: u32, y: i32, pages: usize) -> usize {
    if pages <= 1 {
        return 0;
    }
    let (top, height) = thumb(pages, 0);
    let start = px(top + height / 2, dpi);
    let length = px(177 - height, dpi).max(1);
    ((y - start).clamp(0, length) as usize * (pages - 1) + length as usize / 2) / length as usize
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chart_tip_matches_five_line_reference_without_extra_tags() {
        let (mut rows, _) = crate::live::observe::demo_history();
        let row = rows.last_mut().unwrap();
        row.source = Some((0, 8));
        row.query_mode = "auto".into();
        row.mv = Some(4258);
        row.filtered_mv = Some(4258);
        row.estimated_percent = Some(90);
        row.firmware_percent = Some(85);
        row.fallback_reason = None;
        row.extrapolated_low = false;
        row.recovered = false;
        row.charge_held = false;
        row.sag_pending = false;
        let lines = tooltip_rows(row);
        assert!(lines[0].starts_with("时间："));
        assert_eq!(
            &lines[1..],
            [
                "电压估算：90%",
                "固件原报：85%",
                "原始电压：4258 mV (4.258 V) · 滤波电压：4258.0 mV",
                "来源：V0.8 · auto",
            ]
        );
    }

    #[test]
    fn tooltip_shows_query_mode_and_tags_without_losing_raw_voltage() {
        let (mut rows, _) = crate::live::observe::demo_history();
        let row = rows.last_mut().unwrap();
        row.mv = Some(4045);
        row.filtered_mv = Some(4031);
        row.estimated_percent = Some(67);
        row.firmware_percent = Some(65);
        row.query_mode = "manual".into();
        row.charge_held = true;
        row.recovered = true;
        row.sag_pending = true;
        let lines = tooltip_rows(row);
        assert_eq!(lines[1], "电压估算：67%");
        assert_eq!(lines[2], "固件原报：65%");
        assert_eq!(
            lines[3],
            "原始电压：4045 mV (4.045 V) · 滤波电压：4031.0 mV"
        );
        assert!(lines[4].ends_with(" · manual"));
        assert_eq!(lines[5], "标记：恢复后首帧 / 压降待确认 / 估算暂缓");
        row.query_mode.clear();
        assert!(tooltip_rows(row)[4].contains("unknown"));
        row.query_mode = "auto\nmanual".into();
        assert!(tooltip_rows(row)[4].contains("unknown"));
    }

    #[test]
    fn tooltip_distinguishes_failed_estimation_from_firmware_only_devices() {
        let (mut rows, _) = crate::live::observe::demo_history();
        let row = rows.last_mut().unwrap();
        row.estimated_percent = None;
        row.firmware_percent = Some(65);
        row.query_mode = "auto".into();
        for (code, reason, fallback) in [
            ("no_voltage", "缺少电压", true),
            ("out_of_range", "超出估算范围", true),
            ("uncalibrated", "未标定", false),
            ("unbound", "型号待确认", false),
        ] {
            row.fallback_reason = Some(code);
            let lines = tooltip_rows(row);
            assert!(lines.iter().any(|line| line.ends_with(" · auto")));
            assert!(lines[1].contains(reason));
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("固件原报") && line.contains("65%"))
            );
            assert_eq!(lines[1].contains("回退"), fallback);
        }
    }

    #[test]
    fn recent_samples_are_newest_first_and_capped_independently_of_page() {
        let (mut rows, _) = crate::live::observe::demo_history();
        let mut sample = rows.pop().unwrap();
        let all = (0..57)
            .map(|v| {
                sample.percent = v;
                sample.clone()
            })
            .collect::<Vec<_>>();
        assert_eq!(pages(&all), 47);
        assert_eq!(page_rows(&all, 0).next().unwrap().percent, 56);
        assert_eq!(page_rows(&all, 46).last().unwrap().percent, 7);
        assert_eq!(page_rows(&all, 50).count(), 0);
        assert_eq!(pages(&all[..11]), 8);
        assert_eq!(page_rows(&all[..11], 7).count(), 4);
        assert_eq!(pages(&[]), 1);
    }
    #[test]
    fn scroll_reaches_every_row_at_each_dpi() {
        for dpi in [96, 120, 144, 192] {
            for pages in 1..=47 {
                assert_eq!(scroll(dpi, px(468, dpi), pages), 0);
                assert_eq!(scroll(dpi, px(648, dpi), pages), pages - 1);
                for i in 0..pages {
                    let (y, h) = thumb(pages, i);
                    assert_eq!(scroll(dpi, px(y + h / 2, dpi), pages), i);
                }
            }
        }
    }
}
