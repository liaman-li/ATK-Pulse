// SPDX-License-Identifier: GPL-3.0-or-later
//! Verify the old executable's isolated fixtures using the normal data paths.
//! Do not start the live window, enumerate devices, or consult the registry.
use super::*;
use crate::{
    input::F1_MODEL,
    storage::{Capture, SAMPLES},
};
use std::io::Write;

pub(super) fn check(output: &Path) -> Result<()> {
    if output.try_exists()? || output.extension().is_none_or(|ext| ext != "json") {
        return Err("需要新的 JSON 升级验收文件".into());
    }
    let base = output.parent().ok_or("缺少升级验收目录")?;
    let (old, root) = user_paths(&base.join("local"));
    let store = Store::new(root.clone());
    let state = store.load(&old, false)?;
    let records = user_records(&old, &root);
    let loaded = records.read_with_warnings();
    let rows = &loaded.rows;
    let catalog = Catalog::from_rows(&records, &state.links, rows)?;
    let profile = active_profile(&catalog, &state).ok_or("升级后丢失档案")?;
    const USB: &str = "373b:11e4:fixtureusb";
    const RADIO: &str = "373b:11d9:fixtureradio";
    // Verify the unmodified 0.9.0 settings as well as the paired scenario.
    let original = Store::new(base.join("settings.fixture/preview")).load(&old, false)?;
    if original.selected.as_deref() != Some(RADIO)
        || !original.links.is_empty()
        || !original.bindings.is_empty()
        || original.badge() != BadgePrefs::default()
        || original.prefs != state.prefs
        || state.prefs
            != (Preferences {
                interval: 60,
                alerts: true,
                threshold: 30,
            })
        || state.badge()
            != (BadgePrefs {
                enabled: true,
                offset: Some(137),
            })
        || !state.import_warnings.is_empty()
        || !store.quiet_fullscreen()?
        || state.selected.as_deref() != Some(USB)
        || state.bindings.get(RADIO).map(String::as_str) != Some(F1_MODEL)
        || state.links.len() != 1
        || profile.wired.as_deref() != Some(USB)
        || profile.wireless.as_deref() != Some(RADIO)
        || !profile.allows_f1_curve()
    {
        return Err("旧版设置、贴片或关联档案不一致".into());
    }
    if !loaded.warnings.is_empty()
        || rows.len() != 4
        || rows[0].source_name != "V0.1"
        || rows[0].firmware != 45
        || rows[1].query_id != "smoke-query"
        || rows[1].source != (0, 9)
        || rows[1].firmware != 45
        || rows[1].voltage != Some(3850)
        || rows[2].query_id != "fixture-usb"
        || rows[2].uid != USB
        || rows[3].query_id != "fixture-radio"
        || rows[3].uid != RADIO
    {
        return Err("跨版本历史记录不一致".into());
    }

    // Exercise the current writer on an independent copy, including a settings round trip.
    let copy = output.with_extension("fixture");
    fs::create_dir(&copy)?;
    let copied = copy.join("records");
    fs::create_dir(&copied)?;
    let prior = fs::read(
        records
            .records_dir()
            .ok_or("未找到升级采样目录")?
            .join(SAMPLES),
    )?;
    let csv = copied.join(SAMPLES);
    fs::write(&csv, &prior)?;
    let saved = Store::new(copy.clone());
    saved.save(&state)?;
    saved.save_quiet(false)?;
    let reopened = saved.load(&old, false)?;
    if saved.quiet_fullscreen()?
        || serde_json::to_value(&reopened)? != serde_json::to_value(&state)?
    {
        return Err("升级后重开设置不一致".into());
    }
    let mut row = rows[3].clone();
    row.at += chrono::TimeDelta::minutes(5);
    row.query_id = "upgrade-query".into();
    row.battery_source_mode = "voltage_lut_1pct".into();
    user_records(&old, &copy).append(&row, &Capture::default())?;
    let after = user_records(&old, &copy).read_with_warnings();
    if !after.warnings.is_empty()
        || after.rows.len() != 5
        || !fs::read(&csv)?.starts_with(&prior)
        || after.rows[4].query_id != row.query_id
        || after.rows[4].uid != RADIO
        || after.rows[4].voltage != row.voltage
        || after.rows[4].at != row.at
    {
        return Err("旧版采样续写或重开失败".into());
    }
    let mut report = fs::File::create_new(output)?;
    report.write_all(br#"{"successful":true,"hardware_access":false,"settings":true,"history":true,"appended":true}"#)?;
    Ok(())
}
