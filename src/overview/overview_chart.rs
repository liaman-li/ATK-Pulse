// SPDX-License-Identifier: GPL-3.0-or-later
//! The dashboard has its own scale and period. The history comparison
//! switch controls its firmware overlay too.
use super::{
    chart,
    fonts::Fonts,
    view::{HistoryView, home::Canvas, px, rgb},
};
use crate::{
    estimate::Time,
    live::observe::Snapshot,
    trend::{self, Metric, Period, Point},
};
use chrono::Local;
use gp::PointF;
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::{POINT, RECT},
    Graphics::{Gdi::*, GdiPlus as gp},
};

const LEFT: f32 = 441.;
const TOP: f32 = 139.;
const RIGHT: f32 = 1025.;
const BOTTOM: f32 = 599.;
const IRIS: u32 = 0xff7c64b8;
const MUTED: u32 = rgb(134, 126, 150);

pub(super) fn bounds(metric: Metric, auto: bool, values: impl Iterator<Item = i32>) -> (f64, f64) {
    let range = values.fold(None, |acc, v| {
        let (a, b): (i32, i32) = acc.unwrap_or((v, v));
        Some((a.min(v), b.max(v)))
    });
    match (metric, auto, range) {
        (Metric::Percent, true, Some((a, b))) => {
            let pad = ((b - a + 9) / 10).max(2);
            let mut lo = (a - pad).max(0) / 2 * 2;
            let mut hi = ((b + pad + 1) / 2 * 2).min(100);
            if hi - lo < 12 {
                lo = ((a + b - 12) / 4 * 2).clamp(0, 88);
                hi = lo + 12;
            }
            if (hi - lo) % 4 != 0 {
                if hi <= 98 {
                    hi += 2;
                } else {
                    lo -= 2;
                }
            }
            (lo as f64, hi as f64)
        }
        (Metric::Percent, ..) => (0., 100.),
        (Metric::Voltage, _, None) => (3200., 4400.),
        (Metric::Voltage, false, _) => (3300., 4400.),
        (Metric::Voltage, true, Some((a, b))) => {
            let (a, b) = (a as f64, b as f64);
            let pad = ((b - a) * 0.1).max(40.);
            let round = |v: f64| (v / 10.).round_ties_even() * 10.;
            let mut lo = round(a - pad).max(2500.);
            let mut hi = round(b + pad).min(4500.);
            if hi - lo < 160. {
                let mid = (a + b) / 2.;
                lo = round(mid - 80.).max(2500.);
                hi = round(mid + 80.).min(4500.);
            }
            if lo < hi { (lo, hi) } else { (3200., 4400.) }
        }
    }
}

fn note(rows: &[Point], period: Period, s: &Snapshot) -> String {
    if s.status == "protocol_pending_capture" {
        return "当前设备电量待适配".into();
    }
    if rows.len() < 2 {
        return "持续记录中".into();
    }
    let prefix = if s.cached {
        "截至上次读数 · "
    } else {
        ""
    };
    let window = match period {
        Period::Week => "近 7 天",
        Period::Cycle => "本周期",
        Period::Hour => "近 1 小时",
        _ => "近 24 小时",
    };
    let delta = rows[0].percent - rows[rows.len() - 1].percent;
    if delta >= 0 {
        format!("{prefix}{window}耗电 {delta}%")
    } else {
        let (a, b) = trend::extremes(rows).unwrap();
        format!("{prefix}{window}区间 {a}% ~ {b}%")
    }
}

pub(super) fn layer(
    dc: HDC,
    scale: f32,
    draw: impl FnOnce(*mut gp::GpGraphics, *mut gp::GpPen, *mut gp::GpSolidFill),
) {
    unsafe {
        let mut g = null_mut();
        if gp::GdipCreateFromHDC(dc, &mut g) != 0 {
            return;
        }
        gp::GdipSetSmoothingMode(g, gp::SmoothingModeAntiAlias);
        gp::GdipSetPixelOffsetMode(g, gp::PixelOffsetModeHalf);
        gp::GdipScaleWorldTransform(g, scale, scale, gp::MatrixOrderPrepend);
        let mut pen = null_mut();
        let mut brush = null_mut();
        if gp::GdipCreatePen1(0x38d8d2e4, 1., gp::UnitWorld, &mut pen) == 0 {
            if gp::GdipCreateSolidFill(0x16867e96, &mut brush) == 0 {
                draw(g, pen, brush);
                gp::GdipDeleteBrush(brush.cast());
            }
            gp::GdipDeletePen(pen);
        }
        gp::GdipDeleteGraphics(g);
    }
}

pub(super) fn area(g: *mut gp::GpGraphics, points: &mut Vec<PointF>, bottom: f32) {
    let (first, last) = (points[0].X, points[points.len() - 1].X);
    let top = points.iter().map(|p| p.Y).fold(bottom, f32::min);
    if last - first < 12. || top >= bottom {
        return;
    }
    let mut gradient = null_mut();
    unsafe {
        if gp::GdipCreateLineBrush(
            &PointF { X: 0., Y: top },
            &PointF { X: 0., Y: bottom },
            0x247c64b8,
            0x007c64b8,
            gp::WrapModeTileFlipY,
            &mut gradient,
        ) == 0
        {
            points.extend([
                PointF { X: last, Y: bottom },
                PointF {
                    X: first,
                    Y: bottom,
                },
            ]);
            gp::GdipFillPolygon2(g, gradient.cast(), points.as_ptr(), points.len() as i32);
            gp::GdipDeleteBrush(gradient.cast());
            points.truncate(points.len() - 2);
        }
    }
}

// Exactly the same projected samples drive painting and mouse hit testing.
// The indices are meaningful only inside the frame that produced this map.
#[derive(Default)]
pub(super) struct HoverMap(Vec<(f32, f32, usize)>);

impl HoverMap {
    pub(super) fn coordinates(pos: Option<(i32, i32)>, dpi: u32) -> Option<(f32, f32)> {
        let (x, y) = pos?;
        let scale = dpi as f32 / 96.;
        let (mx, my) = (x as f32 / scale, y as f32 / scale);
        if !(LEFT - 46. ..=RIGHT + 14.).contains(&mx) || !(TOP - 12. ..=BOTTOM + 24.).contains(&my)
        {
            return None;
        }
        Some((mx, my))
    }
    pub(super) fn hit(&self, pos: Option<(i32, i32)>, dpi: u32) -> Option<usize> {
        let (mx, my) = Self::coordinates(pos, dpi)?;
        // The history is chronological, including equal timestamps.
        let start = self.0.partition_point(|&(cx, _, _)| mx - cx > 22.);
        let mut best = None;
        let mut score = f32::MAX;
        for (i, &(cx, cy, _)) in self.0.iter().enumerate().skip(start) {
            if cx - mx > 22. {
                break;
            }
            let (dx, dy) = ((mx - cx).abs(), (my - cy).abs());
            let dist = dx * dx + (dy * 0.45).powi(2);
            if dy <= 64. && dist < score {
                score = dist;
                best = Some(i);
            }
        }
        best
    }
}

pub(super) struct Trend<'a> {
    plot: trend::Plot,
    series: chart::Series,
    rows: &'a [Point],
    low: f64,
    high: f64,
    start: Time,
    end: Time,
    period: Period,
    metric: Metric,
}
impl<'a> Trend<'a> {
    pub fn new(state: HistoryView, history: &'a [Point], s: &Snapshot) -> Self {
        let metric = state.metric;
        let period = state.period;
        let now = Local::now().fixed_offset();
        let history = if s.status == "protocol_pending_capture" {
            &[][..]
        } else {
            history
        };
        let cycle = s.cycle_start.or_else(|| history.first().map(|p| p.at));
        let plot = trend::plot(history, period, metric, now, cycle);
        let rows = &history[plot.samples.clone()];
        let series = chart::Series::new(state, &plot);
        let (low, high) = series.bounds(&plot, period.auto_scale());
        let start = plot.segments.first().map_or(now, |seg| seg[0].0);
        let end = plot
            .segments
            .last()
            .and_then(|seg| seg.last())
            .map_or(start, |p| p.0);

        Self {
            plot,
            series,
            rows,
            low,
            high,
            start,
            end,
            period,
            metric,
        }
    }
    // Place labels in the same DirectWrite pass as the rest of the dashboard.
    pub fn labels(&self, c: &Canvas, s: &Snapshot) -> windows::core::Result<()> {
        for i in 0..5 {
            let y = TOP + (BOTTOM - TOP) * i as f32 / 4.;
            let v = self.high - (self.high - self.low) * i as f64 / 4.;
            let text = match self.metric {
                Metric::Percent => format!("{v:.0}%"),
                Metric::Voltage => format!("{:.2}V", v / 1000.),
            };
            c.chart_text(&text, [395, y.round() as i32 - 8, 39, 16], true, true)?;
        }
        if !self.plot.segments.is_empty() {
            let fmt = |t: Time| t.with_timezone(&Local).format("%m/%d %H:%M").to_string();
            c.chart_text(&fmt(self.start), [441, 604, 160, 14], true, false)?;
            c.chart_text(&fmt(self.end), [865, 604, 160, 14], true, true)?;
        }
        c.chart_text(
            &note(self.rows, self.period, s),
            [395, 633, 420, 14],
            false,
            false,
        )?;
        c.chart_text(self.series.legend(), [823, 633, 216, 14], false, true)
    }
    pub fn paint(
        self,
        dc: HDC,
        dpi: u32,
        hover: Option<(i32, i32)>,
        map: &mut HoverMap,
        s: &Snapshot,
        fonts: &Fonts,
    ) {
        let scale = dpi as f32 / 96.;
        let Self {
            plot,
            series,
            rows,
            low,
            high,
            start,
            end,
            period,
            metric,
        } = self;
        let span = (end - start).num_milliseconds() as f32;
        let x = |t: Time| {
            LEFT + (RIGHT - LEFT)
                * if span > 0. {
                    ((t - start).num_milliseconds() as f32 / span).clamp(0., 1.)
                } else {
                    0.5
                }
        };
        let y = |v: i32| {
            BOTTOM - (BOTTOM - TOP) * (((v as f64).clamp(low, high) - low) / (high - low)) as f32
        };
        let grid = |i: i32| TOP + (BOTTOM - TOP) * i as f32 / 4.;
        let gaps: Vec<_> = plot
            .gaps
            .iter()
            .map(|&(a, b)| (x(a), x(b)))
            .filter(|(a, b)| b - a >= 3.)
            .collect();
        map.0.clear();
        map.0
            .extend(rows.iter().enumerate().filter_map(|(index, row)| {
                let value = match metric {
                    Metric::Percent => row.percent,
                    Metric::Voltage => row.mv?,
                };
                Some((x(row.at), y(value), index))
            }));
        let best = map.hit(hover, dpi).map(|i| {
            let (cx, cy, index) = map.0[i];
            (cx, cy, &rows[index])
        });
        layer(dc, scale, |g, pen, brush| unsafe {
            for i in 0..5 {
                gp::GdipDrawLine(g, pen, LEFT, grid(i), RIGHT, grid(i));
            }
            for &(a, b) in &gaps {
                gp::GdipFillRectangle(g, brush.cast(), a, TOP, b - a, BOTTOM - TOP);
            }
            let widths = plot
                .segments
                .iter()
                .filter(|seg| seg.len() > 1)
                .map(|seg| x(seg[seg.len() - 1].0) - x(seg[0].0));
            let (sum, n) = widths.fold((0., 0), |(sum, n), width| (sum + width, n + 1));
            let fill = period.auto_scale()
                && (period != Period::Cycle || s.cycle_minutes.unwrap_or(0) < 167 * 60)
                && plot.segments.len() <= 12
                && n > 0
                && sum >= 12. * n as f32;
            let mut points = Vec::new();
            series.draw_firmware(g, pen, &mut points, &plot, |t, v| PointF {
                X: x(t),
                Y: y(v),
            });
            gp::GdipSetPenColor(pen, IRIS);
            gp::GdipSetSolidFillColor(brush, IRIS);
            gp::GdipSetPenWidth(pen, if fill { 2. } else { 1.8 });
            gp::GdipSetPenLineJoin(pen, gp::LineJoinRound);
            gp::GdipSetPenStartCap(pen, gp::LineCapRound);
            gp::GdipSetPenEndCap(pen, gp::LineCapRound);
            for seg in &plot.segments {
                points.clear();
                points.extend(seg.iter().map(|&(t, v)| PointF { X: x(t), Y: y(v) }));
                if let [p] = points.as_slice() {
                    gp::GdipFillEllipse(g, brush.cast(), p.X - 2.5, p.Y - 2.5, 5., 5.);
                } else {
                    if fill {
                        area(g, &mut points, BOTTOM);
                    }
                    gp::GdipDrawLines(g, pen, points.as_ptr(), points.len() as i32);
                }
            }
            if let Some((cx, cy, row)) = best {
                gp::GdipSetPenWidth(pen, 1.);
                gp::GdipSetPenColor(pen, 0x557c64b8);
                gp::GdipSetPenDashStyle(pen, gp::DashStyleDash);
                gp::GdipDrawLine(g, pen, cx, TOP, cx, BOTTOM);
                gp::GdipSetSolidFillColor(brush, 0x337c64b8);
                gp::GdipFillEllipse(g, brush.cast(), cx - 7., cy - 7., 14., 14.);
                gp::GdipSetSolidFillColor(brush, 0xffffffff);
                gp::GdipFillEllipse(g, brush.cast(), cx - 4., cy - 4., 8., 8.);
                gp::GdipSetPenWidth(pen, 2.2);
                gp::GdipSetPenDashStyle(pen, gp::DashStyleSolid);
                gp::GdipSetPenColor(pen, if row.recovered { 0xffd66853 } else { IRIS });
                gp::GdipDrawEllipse(g, pen, cx - 4., cy - 4., 8., 8.);
            }
        });

        let label = |value: &str, l: f32, t: f32, r: f32, b: f32, align: u32| {
            let pos = |n: f32| (n * scale).round() as i32;
            chart::label(
                dc,
                value,
                RECT {
                    left: pos(l),
                    top: pos(t),
                    right: pos(r),
                    bottom: pos(b),
                },
                align,
            );
        };
        let small = fonts.muted;
        unsafe {
            let saved = SaveDC(dc);
            if saved == 0 {
                return;
            }
            SetBkMode(dc, TRANSPARENT as i32);
            SelectObject(dc, small);
            SetTextColor(dc, rgb(181, 175, 191));
            for &(a, b) in &gaps {
                if b - a >= 38. {
                    label("休眠", a, TOP + 4., b, TOP + 20., DT_CENTER);
                }
            }
            if plot.segments.is_empty() {
                SelectObject(dc, fonts.empty);
                SetTextColor(dc, MUTED);
                let message = if metric == Metric::Voltage && plot.had_samples {
                    "当前设备协议不上报电池电压，仅记录固件电量"
                } else {
                    "尚无有效记录，连接鼠标后会自动采集"
                };
                label(message, LEFT, TOP, RIGHT, BOTTOM, DT_CENTER);
                SelectObject(dc, small);
            }
            if let Some((cx, cy, row)) = best {
                let p = |n| px(n, dpi);
                chart::tooltip(
                    dc,
                    RECT {
                        left: p(395),
                        top: p(127),
                        right: p(1039),
                        bottom: p(622),
                    },
                    row,
                    POINT {
                        x: (cx * scale) as i32,
                        y: (cy * scale) as i32,
                    },
                    dpi,
                    fonts.tooltip,
                );
            }
            RestoreDC(dc, saved);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_charts_scale_only_visible_series_and_share_the_legend() {
        let (mut rows, _) = crate::live::observe::demo_history();
        let s = Snapshot::default();
        for row in &mut rows {
            row.percent = 88;
            row.estimated_percent = Some(88);
            row.firmware_percent = Some(20);
        }
        let home = Trend::new(HistoryView::dashboard(), &rows, &s);
        assert!(home.low > 20.);
        assert!(home.series.legend().contains("电量变化"));

        let mut selected = HistoryView::default();
        let both = Trend::new(selected, &rows, &s);
        let history = chart::Graph::new(selected, &rows, &both.plot, true);
        assert!(both.low <= 20. && both.high >= 88.);
        assert_eq!((both.low, both.high), (history.low, history.high));
        assert_eq!(both.series.legend(), history.series.legend());
        assert!(both.series.legend().contains("固件原报"));
        assert!(both.plot.firmware.len() > 1);
        assert_eq!(both.plot.firmware.len(), both.plot.segments.len());

        selected.metric = Metric::Voltage;
        let voltage = Trend::new(selected, &rows, &s);
        assert!(voltage.low > 3000.);
        assert!(voltage.plot.firmware.is_empty());
        assert!(voltage.series.legend().contains("电压变化"));

        selected.metric = Metric::Percent;
        for row in &mut rows {
            row.percent = 20;
            row.estimated_percent = None;
        }
        let reported = Trend::new(selected, &rows, &s);
        assert!(reported.plot.firmware.is_empty());
        assert!(reported.series.legend().contains("固件电量"));
        let empty = Trend::new(selected, &[], &s);
        assert!(!empty.series.legend().contains("固件"));
    }

    #[test]
    fn hover_skips_empty_space_and_preserves_tooltip_thresholds_and_ties() {
        let map = HoverMap(vec![(500., 200., 0), (500., 400., 2), (540., 200., 3)]);
        assert_eq!(map.hit(None, 96), None);
        assert_eq!(map.hit(Some((477, 200)), 96), None);
        assert_eq!(map.hit(Some((478, 264)), 96), Some(0));
        assert_eq!(map.hit(Some((500, 265)), 96), None);
        assert_eq!(map.hit(Some((520, 200)), 96), Some(0));
        assert_eq!(map.hit(Some((521, 200)), 96), Some(2));
        assert_eq!(map.hit(Some((625, 500)), 120), Some(1));
        assert_eq!(map.hit(Some((810, 300)), 144), Some(2));
        assert_eq!(HoverMap::default().hit(Some((500, 200)), 96), None);
    }

    #[test]
    fn dashboard_bounds_match_qt_padding_and_ticks() {
        assert_eq!(
            bounds(Metric::Percent, false, [80, 90].into_iter()),
            (0., 100.)
        );
        assert_eq!(
            bounds(Metric::Percent, true, [100, 65].into_iter()),
            (60., 100.)
        );
        assert_eq!(
            bounds(Metric::Percent, true, [100].into_iter()),
            (88., 100.)
        );
        assert_eq!(bounds(Metric::Percent, true, [0].into_iter()), (0., 12.));
        assert_eq!(
            bounds(Metric::Voltage, true, [4008].into_iter()),
            (3930., 4090.)
        );
        assert_eq!(
            bounds(Metric::Voltage, false, [4008].into_iter()),
            (3300., 4400.)
        );
    }
}
