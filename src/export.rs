// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    Result,
    live::Registry,
    storage::{Record, Store},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

const REDACTED_HEADER: [&str; 15] = [
    "timestamp_local",
    "device_uid",
    "vid_pid",
    "model_id",
    "protocol_family",
    "link_mode",
    "battery_source_mode",
    "display_percent",
    "percent_reported",
    "voltage_mv",
    "voltage_raw",
    "link_byte",
    "charging_state",
    "query_mode",
    "source",
];

fn destination(store: &Store, target: &Path, ext: &str) -> Result<PathBuf> {
    let original_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("请指定导出文件名")?;
    if original_name.contains(':') {
        return Err("请选择独立的普通文件".into());
    }
    const PROTECTED: [&str; 9] = [
        "battery_samples.v1.csv",
        "battery_samples.v2.csv",
        "battery_history.csv",
        "device_bindings.json",
        "device_links.json",
        "settings.json",
        "query_events.v1.jsonl",
        "device_events.v2.jsonl",
        "app.log",
    ];
    if PROTECTED
        .iter()
        .any(|name| name.eq_ignore_ascii_case(original_name))
    {
        return Err("请选择新的导出文件，采样、设置和日志文件不能作为导出目标".into());
    }
    if target
        .extension()
        .and_then(|value| value.to_str())
        .is_none_or(|value| !value.eq_ignore_ascii_case(ext))
    {
        return Err(format!("请选择 .{ext} 文件").into());
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let root = parent.canonicalize()?;
    if store.protects_export_root(&root) {
        return Err("导出文件需放在记录目录以外".into());
    }
    Ok(root.join(original_name))
}

fn new_export(store: &Store, target: &Path, ext: &str, data: &[u8]) -> Result<()> {
    let target = destination(store, target, ext)?;
    // Never truncate an existing export, original input or hard link.
    let mut file = File::create_new(&target)?;
    let written = file.write_all(data).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(&target);
        return Err(error.into());
    }
    Ok(())
}

fn sheet_text(text: &str) -> String {
    if text.starts_with(['\t', '\r', '\n'])
        || text
            .trim_start()
            .starts_with(['=', '+', '-', '@', '\t', '\r'])
    {
        format!("'{text}")
    } else {
        text.to_owned()
    }
}

pub(crate) fn all_csv(store: &Store, target: &Path, rows: &[Record]) -> Result<()> {
    let mut writer = csv::Writer::from_writer(b"\xEF\xBB\xBF".to_vec());
    writer.write_record([
        "原时间戳",
        "时区依据",
        "型号",
        "设备报告百分比",
        "候选电压原始值",
        "电压验证状态",
        "充电状态",
        "来源",
        "来源文件",
        "来源行",
        "查询编号",
    ])?;
    for row in rows {
        writer.write_record([
            sheet_text(&row.timestamp_raw),
            if chrono::DateTime::parse_from_rfc3339(&row.timestamp_raw.replace(' ', "T")).is_ok() {
                "recorded".into()
            } else {
                "unknown_assumed_local_for_display".into()
            },
            sheet_text(&row.model_name),
            row.firmware.to_string(),
            num(row.voltage_raw),
            sheet_text(&row.voltage_validation),
            "unknown".into(),
            row.source_name.clone(),
            row.source_file.into(),
            row.source_line.to_string(),
            sheet_text(&row.query_id),
        ])?;
    }
    new_export(store, target, "csv", &writer.into_inner()?)
}

fn num(value: Option<i32>) -> String {
    value.map(|n| n.to_string()).unwrap_or_default()
}

fn digest(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let hash = Sha256::digest(format!("atk-pulse-offline-v1:{value}"));
    hash[..8]
        .iter()
        .fold(String::with_capacity(16), |mut out, byte| {
            use std::fmt::Write;
            let _ = write!(&mut out, "{byte:02x}");
            out
        })
}

// Data arriving through older CSVs is untrusted. Only public registry IDs and
// protocol vocabulary may be carried into a shareable report.
fn public_field(key: &str, value: &str) -> String {
    use std::{collections::HashSet, sync::OnceLock};
    static IDS: OnceLock<HashSet<String>> = OnceLock::new();
    let allowed = match key {
        "model_id" => IDS
            .get_or_init(|| {
                let raw: Value = serde_json::from_str(include_str!("../data/device_registry.json"))
                    .unwrap_or_default();
                let mut ids = HashSet::new();
                if let Some(models) = raw["models"].as_object() {
                    ids.extend(models.keys().cloned());
                }
                if let Some(families) = raw["protocol_families"].as_object() {
                    ids.extend(families.keys().map(|family| format!("unbound_{family}")));
                }
                for catalog in ["compx_cid_mid_catalog", "bitmouse_cid_mid_catalog"] {
                    if let Some(entries) = raw[catalog].as_object() {
                        ids.extend(
                            entries
                                .values()
                                .filter_map(|entry| entry["model_id"].as_str().map(str::to_owned)),
                        );
                    }
                }
                ids
            })
            .contains(value),
        "vid_pid" => {
            return hid_pair(value)
                .map(|(v, p)| format!("{v:04X}:{p:04X}"))
                .unwrap_or_default();
        }
        "protocol_family" => matches!(
            value,
            "nordic52" | "nordic54" | "evision_nearlink" | "holtek_nano8k" | "nano_ff05"
        ),
        "link_mode" => matches!(value, "wired_usb" | "wireless_dongle" | "unknown"),
        "battery_source_mode" => crate::storage::valid_source(value),
        "query_mode" => matches!(
            value,
            "auto" | "manual" | "periodic" | "startup" | "retry" | "resume" | "device_change"
        ),
        "verification_tier" => matches!(
            value,
            "catalog_only" | "protocol_known_uncalibrated" | "verified_community" | "verified_hw"
        ),
        "binding_state" => matches!(
            value,
            "bound"
                | "cid_mid_resolved"
                | "ambiguous_unbound"
                | "single_candidate"
                | "unbound"
                | "pending_protocol"
                | "unknown"
        ),
        "receiver_visibility" => matches!(value, "present" | "absent" | "unknown"),
        "outcome" => matches!(
            value,
            "success"
                | "enumeration_error"
                | "model_confirmation_required"
                | "protocol_pending_capture"
                | "unregistered_ecosystem_device"
                | "interface_or_binding_unavailable"
                | "model_changed"
                | "receiver_absent"
                | "device_busy"
                | "device_changed"
                | "device_asleep"
                | "timeout"
                | "open_error"
                | "write_error"
                | "read_error"
                | "io_error"
                | "cancelled"
                | "invalid_length"
                | "invalid_checksum"
                | "invalid_report"
                | "invalid_percent"
                | "invalid_report_id"
                | "invalid_command"
                | "ready"
                | "none"
                | "prefer_wired"
        ),
        _ => false,
    };
    if allowed {
        value.to_owned()
    } else {
        String::new()
    }
}
fn redacted_csv(rows: &[(&Record, i32)], bom: bool) -> Result<Vec<u8>> {
    let mut writer = csv::Writer::from_writer(if bom {
        b"\xEF\xBB\xBF".to_vec()
    } else {
        Vec::new()
    });
    writer.write_record(REDACTED_HEADER)?;
    for &(row, display) in rows {
        writer.write_record([
            row.clean_time(),
            digest(&row.uid),
            public_field("vid_pid", &row.vid_pid),
            public_field("model_id", &row.model_id),
            public_field("protocol_family", &row.protocol),
            public_field("link_mode", &row.link_mode),
            public_field("battery_source_mode", &row.battery_source_mode),
            display.to_string(),
            row.firmware.to_string(),
            num(row.voltage),
            num(row.voltage_raw),
            num(row.link_byte),
            "unknown".into(),
            public_field("query_mode", &row.query_mode),
            row.source_name
                .strip_prefix('V')
                .filter(|v| v.split('.').all(|n| n.parse::<u32>().is_ok()))
                .map(|_| row.source_name.clone())
                .unwrap_or_default(),
        ])?;
    }
    Ok(writer.into_inner()?)
}

pub(crate) fn cycle_csv(store: &Store, target: &Path, rows: &[(&Record, i32)]) -> Result<()> {
    new_export(store, target, "csv", &redacted_csv(rows, true)?)
}

fn hid_number(value: &Value) -> Option<u16> {
    if let Some(number) = value.as_u64() {
        return u16::try_from(number).ok();
    }
    let text = value.as_str()?.trim();
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16).ok()
    } else {
        text.parse().ok()
    }
}

fn hid_pair(text: &str) -> Option<(u16, u16)> {
    let (vid, pid) = text.split_once(':')?;
    Some((
        u16::from_str_radix(vid, 16).ok()?,
        u16::from_str_radix(pid, 16).ok()?,
    ))
}

fn tidied_descriptors(data: &[Value]) -> Vec<Value> {
    let mut safe: Vec<Value> = data
        .iter()
        .filter_map(|hid| {
            let (vid, pid) = hid_number(&hid["vendor_id"])
                .zip(hid_number(&hid["product_id"]))
                .or_else(|| hid["vid_pid"].as_str().and_then(hid_pair))?;
            let hexadecimal = |key: &str| hid_number(&hid[key]).map(|n| format!("0x{n:04X}"));
            let report = |key: &str| hid_number(&hid[key]);
            let hashed = hid["path_hash"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(digest);
            Some(json!({
                "vid_pid": format!("{vid:04X}:{pid:04X}"),
                "vendor_id": format!("0x{vid:04X}"),
                "product_id": format!("0x{pid:04X}"),
                "usage_page": hexadecimal("usage_page"), "usage": hexadecimal("usage"),
                "interface_number": report("interface_number"),
                "output_report_length": report("output_report_length"),
                "input_report_length": report("input_report_length"),
                "feature_report_length": report("feature_report_length"),
                "has_serial": hid["has_serial"].as_bool(),
                "path_hash": hashed,
            }))
        })
        .collect();
    safe.sort_by_key(Value::to_string);
    // Identical public capabilities can belong to multiple collections.
    // Number them locally within this snapshot without deriving an ID from a path.
    for (index, descriptor) in safe.iter_mut().enumerate() {
        descriptor["snapshot_index"] = json!(index + 1);
    }
    safe
}

pub(crate) fn diagnostic_zip(
    store: &Store,
    target: &Path,
    rows: &[(&Record, i32)],
    details: &Value,
    descriptors: &[Value],
) -> Result<()> {
    let registry = Registry::load()?;
    let hid = tidied_descriptors(descriptors);
    let text = |key: &str| {
        details[key]
            .as_str()
            .map(|v| public_field(key, v))
            .filter(|s| !s.is_empty())
    };
    let visible = |id: &str| hid.iter().any(|h| h["vid_pid"] == id);
    // Only the fresh descriptor snapshot can establish presence. Labels and
    // roles come from the embedded catalog, never from imported USB strings.
    let pending: Vec<_> = details["pending_devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let pair = hid_pair(value["vid_pid"].as_str()?)?;
            let id = format!("{:04X}:{:04X}", pair.0, pair.1);
            if !visible(&id) {
                return None;
            }
            if let Some(entry) = registry.pending.get(&pair) {
                return Some(json!({
                    "vid_pid":id,"brand":entry.brand,"display_name":entry.name,
                    "protocol_family":entry.protocol_family,"link_role":entry.link_role,
                }));
            }
            let rule = registry
                .rules(pair.0, pair.1)
                .find(|rule| rule.family.is_none())?;
            let model = rule.models.first().and_then(|id| registry.model(id));
            Some(json!({
                "vid_pid":id,"brand":model.map(|m|&m.brand),"display_name":model.map(|m|&m.name),
                "protocol_family":rule.protocol,"link_role":rule.role,
            }))
        })
        .collect();
    let unregistered: std::collections::BTreeSet<_> = details["unregistered_ecosystem_vid_pids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| hid_pair(value.as_str()?))
        .filter(|&(v, p)| !registry.known(v, p) && !registry.is_excluded(v, p))
        .map(|(v, p)| format!("{v:04X}:{p:04X}"))
        .filter(|id| visible(id))
        .collect();
    // A cached profile cannot stand in for a newly detected pending-only device.
    let vid_pid = text("vid_pid").filter(|id| pending.is_empty() || visible(id));
    let pair = vid_pid.as_deref().and_then(hid_pair);
    let pending_only =
        !pending.is_empty() && pair.is_none_or(|id| registry.pending.contains_key(&id));
    let model_id = text("model_id").filter(|_| !pending_only);
    let model = model_id
        .as_deref()
        .and_then(|id| registry.model_for(id, pair));
    let outcome = text("outcome").unwrap_or_else(|| "none".into());
    let binding_state = if pending_only {
        "pending_protocol".into()
    } else {
        text("binding_state").unwrap_or_else(|| "unknown".into())
    };
    let tier = text("verification_tier")
        .filter(|_| !pending_only)
        .or_else(|| model.as_ref().map(|m| m.tier.clone()));
    let display_name = model.as_ref().map(|m| m.name.clone()).or_else(|| {
        model_id
            .as_deref()
            .filter(|id| id.starts_with("unbound_"))
            .and_then(|_| vid_pid.as_ref().map(|id| format!("{id}（待确认型号）")))
    });
    let lut = model
        .as_ref()
        .filter(|m| {
            m.calibrated
                && details["allows_f1_curve"] != false
                && !matches!(
                    binding_state.as_str(),
                    "ambiguous_unbound" | "unbound" | "pending_protocol"
                )
        })
        .map(|_| "atk_f1_v2_ultimate_cycle1_v1");
    let uid = details["device_uid"]
        .as_str()
        .filter(|uid| !uid.is_empty())
        .filter(|_| outcome != "protocol_pending_capture" && binding_state != "pending_protocol")
        .filter(|_| pair.is_none_or(|id| !registry.pending.contains_key(&id)));
    let safe_detail = json!({
        "device_uid":uid.map(digest),
        "vid_pid":vid_pid,
        "model_id":model_id,
        "model_display_name":display_name,
        "lut_profile_id":lut,
        "protocol_family":text("protocol_family").filter(|_|!pending_only),
        "verification_tier":tier,
        "binding_state":binding_state,"outcome":outcome,
        "receiver_visibility":text("receiver_visibility").as_deref().unwrap_or("unknown"),
        "unregistered_ecosystem_vid_pids":unregistered,"pending_devices":pending,
    });
    // Linked profiles span two physical devices. Limit after selecting the
    // matching interface, then restore chronological order for the report.
    let mut safe_rows: Vec<_> = rows
        .iter()
        .rev()
        .copied()
        .filter(|(row, _)| {
            uid == Some(row.uid.as_str())
                && model_id.as_ref().is_some_and(|id| id == &row.model_id)
                && pair.is_some()
                && hid_pair(&row.vid_pid) == pair
        })
        .take(2000)
        .collect();
    safe_rows.reverse();
    let storage = match details["storage_error"].as_bool() {
        Some(true) => "error",
        Some(false) => "ok",
        None => "unknown",
    };
    let notes = format!(
        "refresh_status={outcome}\nstorage_status={storage}\nIdentifiers are redacted. Charging status is unknown.\n"
    );
    let manifest = json!({
        "app_name":"ATK-Pulse Rust","app_version":env!("CARGO_PKG_VERSION"),
        "offline_only":true,"redacted":true,"exported_at_local":chrono::Local::now().to_rfc3339(),
        "sample_count":safe_rows.len(),"hid_descriptor_count":hid.len(),"device_summary":safe_detail,
    });
    let members = [
        ("manifest.json", serde_json::to_vec_pretty(&manifest)?),
        (
            "device_profile_snapshot.json",
            serde_json::to_vec_pretty(&safe_detail)?,
        ),
        (
            "hid_descriptors_sanitized.json",
            serde_json::to_vec_pretty(&hid)?,
        ),
        ("samples_redacted.csv", redacted_csv(&safe_rows, false)?),
        ("diagnostic_notes.txt", notes.into_bytes()),
    ];
    new_export(store, target, "zip", &zip_store(&members)?)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0u32.wrapping_sub(crc & 1) & 0xEDB88320);
        }
    }
    !crc
}

fn zip_store(members: &[(&str, Vec<u8>)]) -> io::Result<Vec<u8>> {
    let integer = |v: usize| u32::try_from(v).map_err(io::Error::other);
    let short = |v: usize| u16::try_from(v).map_err(io::Error::other);
    let mut archive = Vec::new();
    let mut directory = Vec::new();
    for (name, content) in members {
        let name = name.as_bytes();
        let len = short(name.len())?;
        let size = integer(content.len())?;
        let offset = integer(archive.len())?;
        let crc = crc32(content);
        let mut entry = Vec::new();
        for v in [20u16, 0, 0, 0, 33] {
            entry.extend(v.to_le_bytes());
        } // 1980-01-01, stored, plain ASCII
        for v in [crc, size, size] {
            entry.extend(v.to_le_bytes());
        }
        for v in [len, 0] {
            entry.extend(v.to_le_bytes());
        }
        archive.extend(0x04034b50u32.to_le_bytes());
        archive.extend(&entry);
        archive.extend(name);
        archive.extend(content);
        directory.extend(0x02014b50u32.to_le_bytes());
        directory.extend(20u16.to_le_bytes());
        directory.extend(&entry);
        for v in [0u16, 0, 0] {
            directory.extend(v.to_le_bytes());
        }
        directory.extend(0u32.to_le_bytes());
        directory.extend(offset.to_le_bytes());
        directory.extend(name);
    }
    let size = integer(directory.len())?;
    let offset = integer(archive.len())?;
    let count = short(members.len())?;
    archive.extend(directory);
    archive.extend(0x06054b50u32.to_le_bytes());
    for v in [0u16, 0, count, count] {
        archive.extend(v.to_le_bytes());
    }
    archive.extend(size.to_le_bytes());
    archive.extend(offset.to_le_bytes());
    archive.extend(0u16.to_le_bytes());
    Ok(archive)
}

pub(crate) fn smoke(output: &Path) -> Result<()> {
    use crate::storage::Capture;
    if output.try_exists()? || output.extension().and_then(|v| v.to_str()) != Some("json") {
        return Err("需要新的 JSON 数据验收文件".into());
    }
    let dir = output.with_extension("fixture");
    fs::create_dir(&dir)?;
    let original = dir.join("original");
    fs::create_dir(&original)?;
    let old = original.join("battery_history.csv");
    let input=b"timestamp_local,percent_reported,voltage_mv,model\n2026-01-01T12:00:00+08:00,45,3850,ATK\n";
    fs::write(&old, input)?;
    let open = || Store::new(original.clone(), None, Some(dir.join("records")));
    let store = open();
    let mut row = store.read()?.pop().ok_or("历史样本解析失败")?;
    row.uid = "ExampleSerial9876".into();
    row.model_name = "C:\\Users\\ExamplePrivateName\\device".into();
    row.query_id = "smoke-query".into();
    row.query_mode = "manual".into();
    row.battery_source_mode = "voltage_lut_1pct".into();
    row.legacy_f1 = false;
    row.at += chrono::TimeDelta::seconds(300);
    store.append(
        &row,
        &Capture {
            started: Some(row.at),
            completed: Some(row.at),
            ..Capture::default()
        },
    )?;
    drop(store);
    let reopened = open();
    let history = reopened.read_with_warnings();
    let rows = &history.rows;
    if !history.warnings.is_empty()
        || rows.len() != 2
        || rows[1].uid != row.uid
        || rows[1].query_id != row.query_id
        || rows[1].at != row.at
        || rows[1].firmware != 45
        || rows[1].voltage != Some(3850)
        || fs::read(&old)? != input
    {
        return Err("重开后样本不一致".into());
    }
    let all = dir.join("history.csv");
    let cycle = dir.join("cycle.csv");
    let zip = dir.join("diagnostic.zip");
    all_csv(&reopened, &all, rows)?;
    let selected = [(&rows[1], 43)];
    cycle_csv(&reopened, &cycle, &selected)?;
    let details = json!({"device_uid":row.uid,"model_id":row.model_id,"vid_pid":row.vid_pid,
        "protocol_family":row.protocol,"verification_tier":"verified_hw","binding_state":"bound",
        "outcome":"success","receiver_visibility":"present","storage_error":false,
        "pending_devices":[{"vid_pid":"373B:1147","serial":row.uid}]});
    diagnostic_zip(
        &reopened,
        &zip,
        &selected,
        &details,
        &[
            json!({"vid_pid":"373B:11D9","path":row.model_name,"serial_number":row.uid}),
            json!({"vid_pid":"373B:1147"}),
        ],
    )?;
    let id = digest(&row.uid);
    for path in [&cycle, &zip] {
        let bytes = fs::read(path)?;
        let text = String::from_utf8_lossy(&bytes);
        if text.contains(&row.uid)
            || text.contains("ExamplePrivateName")
            || text.contains("smoke-query")
            || !text.contains(&id)
            || !text.contains(",43,45,3850,")
        {
            return Err("导出脱敏检查失败".into());
        }
    }
    let archive = fs::read(zip)?;
    if !archive.starts_with(b"PK\x03\x04")
        || !archive.ends_with(&[0, 0])
        || !String::from_utf8_lossy(&archive).contains("373B:1147")
        || csv::Reader::from_path(all)?
            .records()
            .collect::<csv::Result<Vec<_>>>()?
            .len()
            != 2
    {
        return Err("历史 CSV 或诊断 ZIP 验证失败".into());
    }
    let mut result = File::create_new(output)?;
    serde_json::to_writer_pretty(
        &mut result,
        &json!({"successful":true,"hardware_access":false,"reopened":true,"exported":true}),
    )?;
    result.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_reports_only_use_public_fields_and_never_overwrite_files() -> Result<()> {
        let dir = crate::storage::tests::fixture()?;
        let output = dir.join("smoke.json");
        smoke(&output)?;
        let result = fs::read(&output)?;
        assert!(smoke(&output).is_err());
        assert_eq!(result, fs::read(&output)?);
        let root = output.with_extension("fixture");
        let store = Store::new(root.join("original"), None, Some(root.join("records")));
        let mut row = store.read()?.pop().unwrap();
        row.model_id = "SampleSerial123".into();
        row.protocol = "SampleSerial123".into();
        row.query_mode = "SampleSerial123".into();
        row.source_name = "SampleSerial123".into();
        row.vid_pid = "SampleSerial123".into();
        row.link_mode = "SampleSerial123".into();
        row.battery_source_mode = "SampleSerial123".into();
        row.voltage_validation = "SampleSerial123".into();
        let clean = redacted_csv(&[(&row, 42)], false)?;
        assert!(!String::from_utf8_lossy(&clean).contains("SampleSerial123"));
        assert_eq!(
            public_field("model_id", "atk_f1_v2_ultimate"),
            "atk_f1_v2_ultimate"
        );
        assert!(cycle_csv(&store, &root.join("original").join("report.csv"), &[]).is_err());
        assert!(cycle_csv(&store, &root.join("records").join("report.csv"), &[]).is_err());
        assert!(cycle_csv(&store, &root.join("cycle.csv:report.csv"), &[]).is_err());
        assert_eq!(sheet_text(" =cmd"), "' =cmd");
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn full_history_keeps_recorded_voltage_labels_separate_from_measurements() -> Result<()> {
        let dir = crate::storage::tests::fixture()?;
        let original = dir.join("original");
        fs::create_dir(&original)?;
        fs::write(
            original.join("battery_history.csv"),
            "timestamp_local,percent_reported,voltage_mv,model,voltage_validation\n\
             2026-01-01T12:00:00+08:00,45,3850,ATK,\n\
             2026-01-01T12:01:00+08:00,45,3850,ATK,unknown\n\
             2026-01-01T12:02:00+08:00,45,7000,ATK,custom_label\n\
             2026-01-01T12:03:00+08:00,45,3900,ATK,=formula\n",
        )?;
        let store = Store::new(original, None, Some(dir.join("records")));
        let path = dir.join("history.csv");
        all_csv(&store, &path, &store.read()?)?;
        let mut csv = csv::Reader::from_path(path)?;
        assert_eq!(csv.headers()?.len(), 11);
        let rows = csv.records().collect::<csv::Result<Vec<_>>>()?;
        assert_eq!(rows.len(), 4);
        assert_eq!(&rows[0][5], "legacy_candidate_unverified");
        assert_eq!(&rows[1][5], "unknown");
        assert_eq!(&rows[2][4], "7000");
        assert_eq!(&rows[2][5], "custom_label");
        assert_eq!(&rows[3][5], "'=formula");
        drop(csv);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn identical_descriptors_are_numbered_without_exporting_identity() {
        let a = json!({"vid_pid":"373B:11D9","path":"private1","serial_number":"private1"});
        let b = json!({"vid_pid":"373B:11D9","path":"private2","serial_number":"private2"});
        let safe = tidied_descriptors(&[a, b]);
        assert_eq!(safe.len(), 2);
        assert_eq!(safe[0]["snapshot_index"], 1);
        assert_eq!(safe[1]["snapshot_index"], 2);
        assert!(!json!(safe).to_string().contains("private"));
    }

    #[test]
    fn diagnostics_keep_only_recent_samples_for_the_visible_interface() -> Result<()> {
        let temp = crate::storage::tests::fixture()?;
        let output = temp.join("report.json");
        smoke(&output)?;
        let fixture = output.with_extension("fixture");
        let store = Store::new(
            fixture.join("original"),
            None,
            Some(fixture.join("records")),
        );
        let row = store.read()?.pop().unwrap();
        let mut other = row.clone();
        other.uid = "OtherSerial".into();
        let mut rows = vec![(&row, 76)];
        for _ in 0..2000 {
            rows.extend([(&row, 64), (&other, 88)]);
        }
        let data = json!({
            "device_uid":row.uid, "vid_pid":row.vid_pid, "model_id":row.model_id,
            "protocol_family":row.protocol, "binding_state":"bound","verification_tier":"verified_hw",
            "outcome":"success", "receiver_visibility":"present","storage_error":true,
            "model_display_name":"OtherSerial","lut_profile_id":"OtherSerial",
            "pending_devices":[{"vid_pid":"373B:1147","display_name":"OtherSerial"},{"vid_pid":"373B:1148"}],
            "unregistered_ecosystem_vid_pids":["373b:ffff","OtherSerial","373B:1147","373B:FFFE"]
        });
        let descriptors = [
            json!({"vid_pid":"373B:1147"}),
            json!({"vid_pid":"373B:FFFF"}),
            json!({"vid_pid":row.vid_pid}),
        ];
        let target = temp.join("mixed.zip");
        let mixed_model = temp.join("no-curve.zip");
        let mut uncalibrated = data.clone();
        uncalibrated["allows_f1_curve"] = json!(false);
        diagnostic_zip(&store, &mixed_model, &rows, &uncalibrated, &descriptors)?;
        let archive = fs::read(mixed_model)?;
        let summary = String::from_utf8_lossy(&archive);
        assert!(summary.contains("\"lut_profile_id\": null"));
        assert!(!summary.contains("atk_f1_v2_ultimate_cycle1_v1"));
        diagnostic_zip(&store, &target, &rows, &data, &descriptors)?;
        let bytes = fs::read(target)?;
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("\"sample_count\": 2000"));
        assert_eq!(text.matches(",64,45,3850,").count(), 2000);
        for public in [
            "verified_hw",
            "bound",
            "atk_f1_v2_ultimate_cycle1_v1",
            "ATK F1 V2 Ultimate (8K)",
            "ATK A9 Pro Max HECHI",
            "hechi_pending",
            "wired_usb",
            "373B:FFFF",
            "storage_status=error",
        ] {
            assert!(text.contains(public), "{public}");
        }
        for secret in [
            "OtherSerial",
            &digest(&other.uid),
            &row.uid,
            "373B:1148",
            "373B:FFFE",
            ",76,45,3850,",
            ",88,45,3850,",
        ] {
            assert!(!text.contains(secret), "{secret}");
        }
        let target = temp.join("pending.zip");
        diagnostic_zip(&store, &target, &rows, &data, &descriptors[..1])?;
        let bytes = fs::read(target)?;
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("\"sample_count\": 0"));
        assert!(text.contains("373B:1147"));
        assert!(!text.contains("atk_f1_v2_ultimate"));
        assert!(!text.contains(&digest(&row.uid)));
        fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    fn writes_all_zip_members_and_never_exports_raw_identifier_or_paths() -> Result<()> {
        let temp = crate::storage::tests::fixture()?;
        let store = Store::new(temp.join("original"), None, Some(temp.join("records")));
        let data = json!({"device_uid":"SampleSerialABC", "pending_devices":[{"vid_pid":"373B:1100","path":"C:\\Users\\PrivateName\\sample"}]});
        let descriptors = json!([{"vendor_id":14139,"product_id":4416,"feature_report_length":65,
            "path":"C:\\Users\\PrivateName\\hid","serial_number":"SampleSerialABC"}]);
        let output = temp.join("diagnostic.zip");
        diagnostic_zip(&store, &output, &[], &data, descriptors.as_array().unwrap())?;
        let bytes = fs::read(&output)?;
        let text = String::from_utf8_lossy(&bytes);
        for member in [
            "manifest.json",
            "device_profile_snapshot.json",
            "hid_descriptors_sanitized.json",
            "samples_redacted.csv",
            "diagnostic_notes.txt",
        ] {
            assert!(text.contains(member));
        }
        assert!(text.contains("\"feature_report_length\": 65"));
        assert!(text.contains(&digest("SampleSerialABC")));
        assert!(!text.contains("SampleSerialABC") && !text.contains("PrivateName"));
        assert!(diagnostic_zip(&store, &output, &[], &data, &[]).is_err());
        assert_eq!(fs::read(output)?, bytes);
        assert!(cycle_csv(&store, &temp.join("battery_samples.v2.csv"), &[]).is_err());
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
        fs::remove_dir_all(temp)?;
        Ok(())
    }
}
