// SPDX-License-Identifier: GPL-3.0-or-later
//! The plot is filtered by period. The table always uses the last 50 received samples.
use super::*;
use crate::overview::{
    chart,
    view::{FIRMWARE, SCALE},
};
use crate::trend::{self, Plot};
use chrono::Local;

fn period_label(period: Period) -> &'static str {
    match period {
        Period::Hour => "最近 1 小时",
        Period::Day => "最近 24 小时",
        Period::Week => "最近 7 天",
        Period::Month => "最近 30 天",
        Period::All => "全部记录",
        Period::Cycle => "本周期",
    }
}
pub(super) fn buttons(view: &View) -> Vec<Button> {
    let state = view.history();
    let mut items = vec![
        (
            settings_view::EXPORT_CYCLE,
            [705, 83, 112, 27],
            "导出本周期 CSV",
        ),
        (
            settings_view::EXPORT_HISTORY,
            [825, 83, 100, 27],
            "导出全部 CSV",
        ),
        (settings_view::FOLDER, [933, 83, 108, 27], "打开记录文件夹"),
        (PERIOD_MENU, [39, 118, 112, 28], period_label(state.period)),
        (
            METRIC_MENU,
            [159, 118, 80, 28],
            if state.metric == Metric::Voltage {
                "电压 V"
            } else {
                "电量 %"
            },
        ),
        (SCALE, [247, 122, 109, 19], "Y 轴自动缩放"),
    ];
    if state.metric == Metric::Percent {
        items.push((FIRMWARE, [364, 122, 86, 19], "固件对照"));
    }
    items
}
fn toggle(c: &Canvas, b: Box4, name: &str, on: bool, enabled: bool) -> Result<()> {
    let [x, y, w, h] = b;
    c.panel(
        [x + 1, y + 1, 28, 17],
        8.5,
        if on { 0xffd66853 } else { 0xffe4e0ec },
        0,
    );
    c.panel(
        [x + if on { 15 } else { 3 }, y + 3, 13, 13],
        6.5,
        0xffffffff,
        0,
    );
    c.text(
        name,
        [x + 35, y, w - 35, h],
        12,
        400,
        if enabled { INK } else { MUTED },
        false,
    )
}
fn controls(c: &Canvas, view: &View) -> Result<()> {
    let state = view.history();
    let items = buttons(view);
    let hover = view
        .cursor
        .get()
        .and_then(|p| hit(&items, view.dpi.get(), p));
    for (id, b, name) in items {
        let [x, y, w, h] = b;
        let bg = if view.pressed.get() == Some(id) {
            0xffe4deee
        } else if hover == Some(id) {
            0xcceae5f2
        } else {
            0xa8f1eff6
        };
        match id {
            SCALE => toggle(
                c,
                b,
                name,
                state.scale.unwrap_or_else(|| state.period.auto_scale()),
                true,
            )?,
            FIRMWARE => toggle(c, b, name, state.firmware_enabled(), true)?,
            PERIOD_MENU | METRIC_MENU => {
                c.panel(b, 9., bg, if hover == Some(id) { IRIS } else { 0 });
                c.text(name, [x + 11, y, w - 30, h], 12, 600, INK, false)?;
                let cx = (x + w - 13) as f32;
                unsafe {
                    for dx in [-4., 4.] {
                        c.target
                            .DrawLine(pt(cx + dx, 130.), pt(cx, 134.), c.color(SUB), 1.5, None);
                    }
                }
            }
            _ => {
                c.panel(b, 9., bg, 0);
                c.text(name, b, 12, 600, INK, true)?;
            }
        }
        if view.key_focus.get() == Some(id) {
            c.panel(b, 9., 0, IRIS);
        }
    }
    if state.metric == Metric::Voltage {
        toggle(c, [364, 122, 86, 19], "固件对照", false, false)?;
    }
    Ok(())
}
fn graph<'a>(view: &View, history: &'a [Point], plot: &'a Plot) -> chart::Graph<'a> {
    let state = view.history();
    chart::Graph::new(
        state,
        history,
        plot,
        state.scale.unwrap_or_else(|| state.period.auto_scale()),
    )
}
fn axes(c: &Canvas, view: &View, history: &[Point], plot: &Plot) -> Result<()> {
    let state = view.history();
    let g = graph(view, history, plot);
    for i in 0..5 {
        let y = 166 + 48 * i;
        let value = g.high - (g.high - g.low) * i as f64 / 4.;
        let text = match state.metric {
            Metric::Voltage => format!("{:.2}V", value / 1000.),
            Metric::Percent => format!("{value:.0}%"),
        };
        c.chart_text(&text, [39, y - 8, 39, 16], true, true)?;
        unsafe {
            c.target.DrawLine(
                pt(chart::LEFT, y as f32),
                pt(chart::RIGHT, y as f32),
                c.color(0x38d8d2e4),
                1.,
                None,
            );
        }
    }
    if let Some((start, end)) = g.range {
        for &(a, b) in &plot.gaps {
            let left = g.x(a).round() as i32;
            let width = g.x(b).round() as i32 - left;
            if width < 3 {
                continue;
            }
            let [r, g, b, _] = chart::GAP.to_le_bytes();
            c.panel(
                [left, 166, width, 192],
                0.,
                u32::from_be_bytes([255, r, g, b]),
                0,
            );
            if width >= 38 {
                c.text(
                    "休眠",
                    [left, 170, width, 16],
                    font_pt(8),
                    400,
                    0x91867e96,
                    true,
                )?;
            }
        }
        c.chart_text(
            &start
                .with_timezone(&Local)
                .format("%m/%d %H:%M")
                .to_string(),
            [85, 363, 160, 14],
            true,
            false,
        )?;
        c.chart_text(
            &end.with_timezone(&Local).format("%m/%d %H:%M").to_string(),
            [867, 363, 160, 14],
            true,
            true,
        )?;
    } else {
        let msg = if state.metric == Metric::Voltage && plot.had_samples {
            "当前设备协议不上报电池电压，仅记录固件电量"
        } else {
            "尚无有效记录，连接鼠标后会自动采集"
        };
        c.text(msg, [85, 166, 942, 192], font_pt(10), 400, MUTED, true)?;
    }
    let label = period_label(state.period);
    let desc = if let Some((lo, hi)) = trend::extremes(g.rows) {
        format!("{label} 共 {} 条记录 · 峰谷 {hi}%/{lo}%", g.rows.len())
    } else {
        format!("{label} 暂无有效记录")
    };
    c.chart_text(&desc, [39, 390, 780, 14], false, false)?;
    c.chart_text(g.series.legend(), [825, 390, 216, 14], false, true)
}
fn table(c: &Canvas, view: &View, history: &[Point]) -> Result<()> {
    let pages = chart::pages(history);
    let mut state = view.history();
    view.pages.set(pages);
    if state.page >= pages {
        state.page = pages - 1;
        view.history.set(state);
    }
    let page = state.page;
    let width = if pages > 1 { 996 } else { 1002 };
    let dpi = view.dpi.get();
    let over = |x: i32, y: i32, w: i32, h: i32| {
        view.cursor.get().is_some_and(|(a, b)| {
            (px(x, dpi)..px(x + w, dpi)).contains(&a) && (px(y, dpi)..px(y + h, dpi)).contains(&b)
        })
    };
    let column = |i: usize| 39 + (i as i32) * (width / 5) + (i as i32).min(width % 5);
    c.panel([39, 468, width, 35], 8., 0xa8f1eff6, 0);
    for (i, name) in ["本机接收时间", "电压估算", "固件原报", "原始电压", "来源"]
        .into_iter()
        .enumerate()
    {
        c.text(
            name,
            [column(i), 468, column(i + 1) - column(i), 35],
            12,
            700,
            SUB,
            true,
        )?;
    }
    if pages > 1 {
        let (y, h) = chart::thumb(pages, page);
        c.panel(
            [1035, y, 6, h],
            3.,
            if over(1035, y, 6, h) {
                IRIS
            } else {
                0x99c8b9e8
            },
            0,
        );
    }
    let lut = history
        .iter()
        .rev()
        .take(50)
        .any(|row| row.estimated_percent.is_some());
    for (i, row) in chart::page_rows(history, page).enumerate() {
        let y = 503 + i as i32 * 30;
        let height = (649 - y).min(30);
        let index = page + i;
        if state.row == Some(index) || over(39, y, width, height) {
            c.panel([39, y, width, height], 6., 0xcceae5f2, 0);
        } else if index % 2 == 1 {
            c.panel([39, y, width, height], 0., 0x66eae5f2, 0);
        }
        let mut estimate = chart::estimate(row);
        if lut && row.estimated_percent.is_none() {
            estimate.push_str(" (回退)");
        }
        if row.charge_held {
            estimate.push_str(" 暂缓");
        }
        let mut source = chart::source(row);
        if row.sag_pending {
            source.push_str(" · 压降待确认");
        }
        let values = [
            row.at
                .with_timezone(&Local)
                .format("%m/%d %H:%M:%S")
                .to_string(),
            estimate,
            percentage(row.firmware_percent),
            chart::mv(row.mv),
            source,
        ];
        for (j, text) in values.iter().enumerate() {
            let pad = if j == 0 { 10 } else { 0 };
            c.text(
                text,
                [column(j) + pad, y, column(j + 1) - column(j) - pad, 30],
                12,
                400,
                INK,
                j != 0,
            )?;
        }
    }
    Ok(())
}
pub(super) fn paint(
    c: &Canvas,
    view: &View,
    _: &Snapshot,
    history: &[Point],
    plot: &Plot,
) -> Result<()> {
    for b in [[20, 68, 1040, 349], [20, 429, 1040, 233]] {
        c.panel(b, 16., 0xdcffffff, 0xf7ffffff);
    }
    c.text("历史走势与对照", [39, 83, 200, 27], 14, 700, INK, false)?;
    if view.legacy_only.get() {
        c.text(
            "早期记录 · 只读浏览，未关联到当前设备",
            [183, 83, 504, 27],
            12,
            500,
            MUTED,
            false,
        )?;
    }
    c.text(
        "最近 50 条采集明细",
        [39, 442, 220, 18],
        14,
        700,
        INK,
        false,
    )?;
    controls(c, view)?;
    axes(c, view, history, plot)?;
    table(c, view, history)
}
pub(super) fn overlay(dc: g::HDC, view: &View, s: &Snapshot, history: &[Point], plot: &Plot) {
    let period = view.history().period;
    let short =
        period.auto_scale() && (period != Period::Cycle || s.cycle_minutes.unwrap_or(0) < 167 * 60);
    graph(view, history, plot).draw(
        dc,
        view.dpi.get(),
        view.cursor.get(),
        short,
        view.fonts.borrow().tooltip,
    );
}
