// SPDX-License-Identifier: GPL-3.0-or-later
//! Settings geometry follows the Qt reference in logical pixels.
use super::*;
use settings_view as ui;

const RED: u32 = 0xffde664d;
const PANEL: u32 = 0xfff5f3f8;
const WHITE: u32 = 0xffffffff;

fn controls(view: &View) -> [Button; 19] {
    let panel = &view.settings;
    let linked = panel.can_unlink.get();
    [
        (ui::TASKBAR_BADGE, [476, 114, 38, 20], ""),
        (
            tray::LOCK_BADGE,
            [443, 147, 72, 27],
            if panel.unlocked.get() {
                "锁定位置"
            } else {
                "解锁拖动"
            },
        ),
        (ui::POSITION, [327, 184, 90, 27], ""),
        (ui::OFFSET_UP, [417, 184, 20, 13], ""),
        (ui::OFFSET_DOWN, [417, 197, 20, 14], ""),
        (tray::RESET_BADGE, [443, 184, 72, 27], "恢复默认"),
        (ui::TEST_NOTICE, [380, 222, 78, 27], "测试通知"),
        (ui::ALERT_TOGGLE, [476, 225, 38, 20], ""),
        (ui::THRESHOLD_PICK, [423, 258, 72, 30], ""),
        (ui::THRESHOLD_UP, [495, 258, 20, 15], ""),
        (ui::THRESHOLD_DOWN, [495, 273, 20, 15], ""),
        (ui::INTERVAL_PICK, [925, 111, 116, 28], ""),
        (ui::STARTUP_TOGGLE, [1002, 152, 38, 20], ""),
        (ui::QUIET_FULLSCREEN, [1002, 190, 38, 20], ""),
        (ui::BIND, [39, 482, 72, 27], "重选型号"),
        (ui::PICTURE, [117, 482, 84, 27], "自定义图片"),
        (ui::CLEAR_PICTURE, [207, 482, 84, 27], "纯数据圆环"),
        (ui::FOLDER, [39, 521, 96, 27], "打开数据目录"),
        (
            if linked { ui::UNLINK } else { ui::PICK_LINK },
            [295, 521, 108, 27],
            if linked {
                "解除有线与无线"
            } else {
                "关联有线与无线"
            },
        ),
    ]
}
const EXPORT: Button = (
    ui::EXPORT_DIAGNOSTICS,
    [141, 519, 148, 31],
    "导出脱敏诊断包 (ZIP)",
);

fn available(view: &View, id: usize) -> bool {
    let panel = &view.settings;
    match id {
        tray::LOCK_BADGE | tray::RESET_BADGE | ui::POSITION | ui::OFFSET_UP | ui::OFFSET_DOWN => {
            panel.badge_checked()
        }
        ui::STARTUP_TOGGLE => panel.startup_available(),
        ui::PICK_LINK => panel.can_link(),
        ui::FOLDER => panel.data_available.get(),
        _ => true,
    }
}

pub(super) fn buttons(view: &View) -> Vec<Button> {
    controls(view)
        .into_iter()
        .chain([EXPORT])
        .filter(|b| available(view, b.0))
        .collect()
}

fn arrow(c: &Canvas, x: f32, y: f32, up: bool) {
    let d = if up { 1.5 } else { -1.5 };
    unsafe {
        for dx in [-3., 3.] {
            c.target
                .DrawLine(pt(x + dx, y + d), pt(x, y - d), c.color(SUB), 1.4, None);
        }
    }
}

pub(super) fn paint(c: &Canvas, view: &View) -> Result<()> {
    let panel = &view.settings;
    let [interval, threshold, profile] = panel.selected_labels();
    for (x, y, h, title) in [
        (20, 68, 310, "显示与任务栏"),
        (546, 68, 310, "采样与通知"),
        (20, 390, 175, "设备档案与维护"),
        (546, 390, 175, "开源与声明"),
    ] {
        c.panel([x, y, 514, h], 16., 0xdcffffff, 0xf7ffffff);
        c.text(title, [x + 19, y + 14, 240, 20], 14, 700, INK, false)?;
    }
    for (x, y, label) in [
        (39, 124, "Win11 任务栏无侵入透明直显"),
        (39, 160, "任务栏贴片位置"),
        (39, 198, "水平偏移微调"),
        (39, 235, "启用低电量系统托盘通知"),
        (39, 273, "低电量提醒阈值"),
        (39, 312, "界面视觉主题"),
        (565, 125, "后台自动采样间隔"),
        (565, 162, "登录 Windows 时自动启动"),
        (565, 200, "全屏游戏或演示时暂缓低电提醒"),
    ] {
        c.text(label, [x, y - 12, 275, 24], 12, 400, SUB, false)?;
    }
    let custom = panel.offset.get().is_some();
    for (b, label, fill, ink) in [
        (
            [375, 147, 62, 27],
            if custom { "自定义" } else { "自动默认" },
            if custom { PALE } else { PANEL },
            if custom { VIOLET } else { MUTED },
        ),
        ([420, 299, 95, 26], "鸢尾温室 · 浅色", PALE, VIOLET),
        (
            [902, 405, 139, 20],
            "永久免费开源 · 谨防倒卖",
            0x22de664d,
            0xffce5037,
        ),
    ] {
        c.panel(b, 8., fill, 0);
        c.text(label, b, 11, 700, ink, true)?;
    }
    for (x, y, label) in [
        (
            39,
            342,
            "右键贴片可解锁拖动或恢复默认。全屏时自动隐藏贴片。",
        ),
        (
            39,
            357,
            "低电提醒发出后，电量回升至阈值以上 5 个百分点才会重新启用。",
        ),
        (
            565,
            241,
            "无线无响应时，依次等待 15 秒、60 秒和 5 分钟再试。",
        ),
        (
            565,
            260,
            "持续约半小时且能监听鼠标活动时，改为每 15 分钟重试。",
        ),
        (
            565,
            279,
            "移动鼠标可提前查询。接收器断开时每 30 秒检查一次。",
        ),
        (
            565,
            298,
            "关闭主窗口后仍会采样。右键任务栏贴片或托盘图标可退出。",
        ),
        (
            39,
            465,
            "新采样仅追加至 battery_samples.v2.csv，v1/V0.2/V0.1 原始历史严格只读。",
        ),
        (565, 512, "充电状态保持 unknown。"),
    ] {
        c.text(label, [x, y - 9, 476, 18], 11, 400, MUTED, false)?;
    }
    let current = if profile.is_empty() {
        "未检测到已适配接收器或鼠标"
    } else {
        &profile
    };
    c.text(
        &format!("当前档案：{current}"),
        [39, 430, 476, 20],
        12,
        400,
        SUB,
        false,
    )?;
    c.text(
        &panel.message.borrow(),
        [565, 325, 476, 24],
        11,
        400,
        VIOLET,
        false,
    )?;
    let version = concat!(
        "• ATK-Pulse V",
        env!("CARGO_PKG_VERSION"),
        " by Liebe Kiana (@liaman-li)，以 GNU GPL-3.0-or-later 协议"
    );
    for (y, line) in [
        (442, version),
        (457, "永久免费开源。"),
        (
            472,
            "• 项目主页：https://github.com/liaman-li/ATK-Pulse · 100% 本地离线运行，无联网",
        ),
        (487, "与遥测。"),
    ] {
        c.text(line, [565, y - 9, 476, 18], 12, 400, SUB, false)?;
    }
    let hover = view.cursor.get().and_then(|pos| target(view, pos));
    for (id, b, name) in controls(view).into_iter().chain([EXPORT]) {
        let on = available(view, id);
        let focus = view.key_focus.get() == Some(id) && on;
        let over = hover == Some(id);
        let edge = if focus || over { IRIS } else { 0 };
        let fill = if view.pressed.get() == Some(id) {
            0xffe4deee
        } else if over {
            0xffeae5f2
        } else {
            PANEL
        };
        let color = if on { INK } else { MUTED };
        let [x, y, w, h] = b;
        match id {
            ui::TASKBAR_BADGE | ui::ALERT_TOGGLE | ui::STARTUP_TOGGLE | ui::QUIET_FULLSCREEN => {
                let checked = match id {
                    ui::TASKBAR_BADGE => panel.badge_checked(),
                    ui::ALERT_TOGGLE => panel.edited().is_some_and(|prefs| prefs.alerts),
                    ui::QUIET_FULLSCREEN => panel.quiet_fullscreen.get(),
                    _ => panel.startup_edited(),
                };
                c.panel(
                    b,
                    10.,
                    if checked {
                        RED
                    } else if on {
                        0xffe4e0ec
                    } else {
                        PANEL
                    },
                    edge,
                );
                c.panel(
                    [x + if checked { 20 } else { 2 }, y + 2, 16, 16],
                    8.,
                    WHITE,
                    0,
                );
            }
            ui::INTERVAL_PICK => {
                c.panel(b, 8., fill, edge);
                c.text(&interval, [x + 10, y, w - 26, h], 12, 600, color, false)?;
                arrow(c, 1029., 125., false);
            }
            ui::POSITION | ui::THRESHOLD_PICK => {
                let value = if id == ui::POSITION {
                    format!("{} px", panel.offset.get().unwrap_or(0))
                } else {
                    threshold.replace('%', " %")
                };
                c.panel([x, y, w + 20, h], 8., fill, edge);
                c.text(&value, [x + 2, y, w - 2, h], 12, 600, color, false)?;
            }
            ui::OFFSET_UP | ui::OFFSET_DOWN | ui::THRESHOLD_UP | ui::THRESHOLD_DOWN => {
                if over || focus {
                    c.panel(b, 5., fill, edge)
                }
                let up = matches!(id, ui::OFFSET_UP | ui::THRESHOLD_UP);
                arrow(
                    c,
                    (x + 8) as f32,
                    (y + h / 2 + if up { 2 } else { -2 }) as f32,
                    up,
                );
            }
            ui::EXPORT_DIAGNOSTICS => {
                c.panel(b, 10., if over { RED } else { 0xffd35742 }, edge);
                c.text(name, b, 12, 700, WHITE, true)?;
            }
            _ => {
                c.panel(b, 9., fill, edge);
                c.text(name, b, 12, 600, color, true)?;
            }
        }
    }
    Ok(())
}
