// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    Result,
    estimate::Time,
    input::{F1_MODEL, parse_time},
};
use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

pub(crate) const SAMPLES: &str = "battery_samples.v2.csv";
const EVENTS: &str = "query_events.v1.jsonl";
const LOG_BYTES: u64 = 1_000_000;
const LOG_BACKUPS: usize = 3;
const HEADER: [&str; 30] = [
    "schema_version",
    "query_id",
    "request_id",
    "timestamp_local",
    "query_started_at",
    "query_completed_at",
    "model",
    "device_id",
    "device_identity_basis",
    "percent_reported",
    "packet_valid",
    "percent_valid",
    "voltage_raw",
    "voltage_mv",
    "voltage_validation",
    "charging_state",
    "status_byte",
    "link_byte",
    "query_mode",
    "recovered",
    "consecutive_failures_before",
    "elapsed_ms",
    "response_freshness",
    "app_version",
    "device_uid",
    "vid_pid",
    "model_id",
    "protocol_family",
    "link_mode",
    "battery_source_mode",
];

#[derive(Clone, Debug)]
pub(crate) struct Record {
    pub at: Time,
    pub timestamp_raw: String,
    pub query_id: String,
    pub uid: String,
    pub model_id: String,
    pub model_name: String,
    pub vid_pid: String,
    pub protocol: String,
    pub link_mode: String,
    pub firmware: i32,
    pub voltage_raw: Option<i32>,
    pub voltage: Option<i32>,
    pub voltage_validation: String,
    pub link_byte: Option<i32>,
    pub source: (u32, u32),
    pub legacy_f1: bool,
    pub recovered: bool,
    pub query_mode: String,
    pub source_name: String,
    pub source_file: &'static str,
    pub source_line: usize,
    pub battery_source_mode: String,
}

impl Record {
    pub fn clean_time(&self) -> String {
        self.at.to_rfc3339_opts(SecondsFormat::Millis, false)
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    original: PathBuf,
    legacy_v01: Option<PathBuf>,
    records: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub(crate) struct ReadHistory {
    pub rows: Vec<Record>,
    pub warnings: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReadRow {
    schema_version: String,
    query_id: String,
    timestamp_local: String,
    model: String,
    device_id: String,
    device_uid: String,
    model_id: String,
    vid_pid: String,
    protocol_family: String,
    link_mode: String,
    app_version: String,
    percent_reported: Option<i32>,
    packet_valid: String,
    percent_valid: String,
    voltage_raw: Option<i32>,
    voltage_mv: Option<i32>,
    voltage_validation: String,
    link_byte: Option<i32>,
    recovered: String,
    query_mode: String,
    battery_source_mode: String,
}

fn version(value: &str) -> (u32, u32) {
    let mut parts = value.trim_start_matches(['v', 'V']).split('.');
    parts
        .next()
        .and_then(|v| v.parse().ok())
        .zip(parts.next().and_then(|v| v.parse().ok()))
        .unwrap_or((0, 8))
}

fn record(
    row: ReadRow,
    schema: u8,
    source_name: &str,
    file: &'static str,
    line: usize,
) -> Option<Record> {
    if schema != 0
        && (row.schema_version != schema.to_string()
            || row.query_id.is_empty()
            || row.packet_valid != "1"
            || row.percent_valid != "1")
    {
        return None;
    }
    let at = parse_time(&row.timestamp_local)
        .or_else(|_| {
            if row.timestamp_local.as_bytes().get(10) != Some(&b' ') {
                return parse_time(&row.timestamp_local);
            }
            parse_time(&row.timestamp_local.replacen(' ', "T", 1))
        })
        .ok()?;
    let firmware = row.percent_reported.filter(|p| (0..=100).contains(p))?;
    let legacy_f1 = if schema == 1 {
        row.device_id.to_ascii_lowercase().starts_with("373b:11d9:")
            || row
                .model
                .to_ascii_lowercase()
                .contains("atk f1 v2 ultimate")
    } else if schema == 0 {
        let model = row.model.to_ascii_lowercase();
        model.is_empty() || model.contains("atk") || model.contains("target")
    } else {
        false
    };
    let (uid, model_id, vid_pid, protocol, link_mode) = if schema == 2 {
        (
            if row.device_uid.is_empty() {
                row.device_id
            } else {
                row.device_uid
            },
            row.model_id,
            row.vid_pid,
            row.protocol_family,
            if row.link_mode.is_empty() {
                "unknown".into()
            } else {
                row.link_mode
            },
        )
    } else if legacy_f1 {
        (
            if row.device_id.is_empty() {
                format!("legacy:373b:11d9:{source_name}")
            } else {
                row.device_id
            },
            F1_MODEL.into(),
            "373B:11D9".into(),
            "nordic52".into(),
            "wireless_dongle".into(),
        )
    } else {
        (
            row.device_id,
            String::new(),
            String::new(),
            String::new(),
            "unknown".into(),
        )
    };
    let raw = if schema == 0 {
        row.voltage_mv
    } else {
        row.voltage_raw
    };
    let source = version(if schema == 2 {
        &row.app_version
    } else {
        source_name
    });
    Some(Record {
        at,
        timestamp_raw: row.timestamp_local,
        uid,
        model_id,
        model_name: row.model,
        vid_pid,
        protocol,
        link_mode,
        firmware,
        voltage_raw: raw,
        voltage: raw.filter(|mv| (2500..=4500).contains(mv)),
        // Preserve the recorder's label for export, never as proof of a valid voltage.
        voltage_validation: if row.voltage_validation.is_empty() {
            "legacy_candidate_unverified".into()
        } else {
            row.voltage_validation
        },
        source,
        legacy_f1,
        query_id: row.query_id,
        link_byte: row.link_byte,
        query_mode: row.query_mode,
        recovered: row.recovered == "1",
        source_name: if schema == 2 {
            format!("V{}.{}", source.0, source.1)
        } else {
            source_name.into()
        },
        source_file: file,
        source_line: line,
        battery_source_mode: match schema {
            0 => "legacy_inferred".into(),
            1 => "legacy_v1".into(),
            _ if row.battery_source_mode.is_empty() => "firmware_reported".into(),
            _ => row.battery_source_mode,
        },
    })
}

fn read_file(
    history: &mut ReadHistory,
    path: &Path,
    schema: u8,
    source: &str,
    label: &'static str,
    preview: bool,
) {
    let location = if preview {
        "新版"
    } else if source == "V0.1" {
        "V0.1"
    } else {
        "旧版"
    };
    let name = format!("{location} {label}");
    let mut reader = match csv::ReaderBuilder::new().flexible(!preview).from_path(path) {
        Ok(reader) => reader,
        Err(error) => {
            if !matches!(error.kind(), csv::ErrorKind::Io(e) if e.kind() == io::ErrorKind::NotFound)
            {
                history.warnings.push(format!("{name} 读取失败"));
            }
            return;
        }
    };
    let headers = match reader.headers() {
        Ok(headers) => headers,
        Err(_) => {
            history.warnings.push(format!("{name} 无法读取表头"));
            return;
        }
    };
    let has = |key: &str| headers.iter().any(|h| h == key);
    if headers.is_empty() {
        return;
    }
    if !has("timestamp_local")
        || !has("percent_reported")
        || (schema > 0
            && ![
                "schema_version",
                "query_id",
                "packet_valid",
                "percent_valid",
            ]
            .into_iter()
            .all(has))
    {
        history.warnings.push(format!("{name} 表头缺少必要字段"));
        return;
    }
    if preview && headers.iter().ne(HEADER) {
        history.warnings.push(format!("{name} 表头与当前格式不符"));
    }
    let mut malformed = 0;
    for (idx, row) in reader.deserialize::<ReadRow>().enumerate() {
        if row
            .as_ref()
            .is_err_and(|e| matches!(e.kind(), csv::ErrorKind::Io(_)))
        {
            history.warnings.push(format!("{name} 读取中断"));
            break;
        }
        if let Some(row) = row
            .ok()
            .filter(|r| !preview || valid_source(&r.battery_source_mode))
            .and_then(|row| record(row, schema, source, label, idx + 2))
        {
            history.rows.push(row);
        } else {
            malformed += 1;
        }
    }
    if malformed > 0 {
        history
            .warnings
            .push(format!("{name} 跳过 {malformed} 条无效记录"));
    } else if preview {
        // csv also accepts a complete-looking record ending at EOF. Check
        // this writer's line endings using the same open file as the read.
        let mut file = reader.into_inner();
        if file
            .metadata()
            .map_or(true, |m| validate_tail(&mut file, m.len()).is_err())
        {
            history.warnings.push(format!("{name} 尾行可能不完整"));
        }
    }
}

fn plain(path: &Path, directory: bool) -> io::Result<()> {
    let info = fs::symlink_metadata(path)?;
    if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || if directory {
            !info.is_dir()
        } else {
            !info.is_file()
        }
    {
        Err(io::Error::other("记录位置必须是普通文件或目录"))
    } else {
        Ok(())
    }
}

fn append_file(path: &Path) -> io::Result<File> {
    let mut open = OpenOptions::new();
    open.read(true)
        .append(true)
        .create(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = open.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("记录文件指向了快捷方式或重解析点"));
    }
    use std::{mem::zeroed, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut details: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut details) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if details.nNumberOfLinks != 1 {
        return Err(io::Error::other("拒绝向硬链接记录文件追加"));
    }
    Ok(file)
}

pub(crate) fn valid_source(mode: &str) -> bool {
    matches!(
        mode,
        "voltage_lut_1pct"
            | "voltage_lut"
            | "firmware_reported"
            | "firmware_fallback_no_voltage"
            | "legacy_inferred"
            | "legacy_v1"
    )
}

// V2 rows emitted here are one physical line. Check only the end of the file
// before an append, even for multi-year histories. A final newline alone is
// insufficient: editor recovery can leave a shortened row followed by CRLF.
fn validate_tail(file: &mut File, bytes: u64) -> Result<()> {
    let size = bytes.min(65536);
    file.seek(SeekFrom::End(-(size as i64)))?;
    let mut tail = vec![0; size as usize];
    file.read_exact(&mut tail)?;
    let failure = "V2 记录尾行截断或格式不符，停止追加";
    if !tail.ends_with(b"\n") {
        return Err(failure.into());
    }
    let mut lines = tail
        .rsplit(|b| *b == b'\n')
        .filter(|line| !line.is_empty() && *line != b"\r");
    let line = lines.next().ok_or(failure)?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    // csv accepts EOF inside a quoted field. On a single physical line,
    // delimiters and doubled quotes must always occur in pairs.
    if line.contains(&b'\r') || line.iter().filter(|&&b| b == b'"').count() % 2 != 0 {
        return Err(failure.into());
    }
    if size < bytes && !tail[..tail.len() - 1].contains(&b'\n') {
        return Err(failure.into());
    }
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(line);
    let last = reader.records().next().ok_or(failure)??;
    if last.iter().eq(HEADER) && size == bytes && lines.next().is_none() {
        return Ok(());
    }
    if last.len() != HEADER.len()
        || last.get(0) != Some("2")
        || last.get(1).is_none_or(str::is_empty)
        || !last.get(HEADER.len() - 1).is_some_and(valid_source)
    {
        return Err(failure.into());
    }
    Ok(())
}
#[derive(Default)]
pub(crate) struct Capture<'a> {
    pub request_id: &'a str,
    pub started: Option<Time>,
    pub completed: Option<Time>,
    pub elapsed_ms: u128,
    pub failures_before: u32,
    pub status_byte: Option<i32>,
    pub identity_basis: &'a str,
}

impl Store {
    pub fn new(original: PathBuf, legacy_v01: Option<PathBuf>, records: Option<PathBuf>) -> Self {
        Self {
            original,
            legacy_v01,
            records,
        }
    }

    pub fn original(&self) -> &Path {
        &self.original
    }
    pub fn records_dir(&self) -> Option<&Path> {
        self.records.as_deref()
    }
    pub fn protects_export_root(&self, path: &Path) -> bool {
        std::iter::once(&self.original)
            .chain(self.legacy_v01.as_ref())
            .chain(self.records.as_ref())
            .filter_map(|directory| directory.canonicalize().ok())
            .any(|directory| path.starts_with(directory))
    }

    pub fn read(&self) -> Result<Vec<Record>> {
        Ok(self.read_with_warnings().rows)
    }

    pub fn read_with_warnings(&self) -> ReadHistory {
        let mut history = ReadHistory::default();
        if let Some(root) = &self.legacy_v01 {
            read_file(
                &mut history,
                &root.join("battery_history.csv"),
                0,
                "V0.1",
                "battery_history.csv",
                false,
            );
        }
        for (file, schema, source) in [
            ("battery_history.csv", 0, "V0.2"),
            ("battery_samples.v1.csv", 1, "V0.2.1"),
            (SAMPLES, 2, ""),
        ] {
            read_file(
                &mut history,
                &self.original.join(file),
                schema,
                source,
                file,
                false,
            );
        }
        if let Some(records) = self.records_dir().filter(|dir| *dir != self.original) {
            read_file(&mut history, &records.join(SAMPLES), 2, "", SAMPLES, true);
        }
        history.rows.sort_by_key(|row| row.at);
        let mut seen = HashSet::new();
        history.rows.retain(|row| {
            row.query_id.is_empty() || seen.insert((row.uid.clone(), row.query_id.clone()))
        });
        history
    }

    fn prepare_write(&self) -> Result<Option<PathBuf>> {
        let Some(dir) = self.records_dir() else {
            return Ok(None);
        };
        if dir.starts_with(&self.original)
            || self.legacy_v01.as_ref().is_some_and(|p| dir.starts_with(p))
        {
            return Err("写入目录与原始记录重叠".into());
        }
        if let Some(parent) = dir.parent() {
            // Test resolved ancestors before creating any directories. Windows
            // resolves aliases, case differences and junctions before a write.
            let nearest = parent
                .ancestors()
                .find(|p| p.exists())
                .ok_or("无法定位采样目录")?;
            if self
                .original
                .canonicalize()
                .ok()
                .into_iter()
                .chain(self.legacy_v01.as_ref().and_then(|p| p.canonicalize().ok()))
                .any(|old| {
                    nearest
                        .canonicalize()
                        .is_ok_and(|root| root.starts_with(old))
                })
            {
                return Err("写入目录与原始记录重叠".into());
            }
            match plain(parent, true) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(parent)?,
                result => result?,
            }
        }
        match plain(dir, true) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(dir)?,
            result => result?,
        }
        let canonical = dir.canonicalize()?;
        for source in std::iter::once(&self.original).chain(self.legacy_v01.as_ref()) {
            if let Ok(path) = source.canonicalize()
                && canonical.starts_with(path)
            {
                return Err("写入目录与原始记录重叠".into());
            }
        }
        Ok(Some(dir.to_owned()))
    }

    pub fn append(&self, row: &Record, capture: &Capture<'_>) -> Result<()> {
        let Some(dir) = self.prepare_write()? else {
            return Ok(());
        };
        if !(0..=100).contains(&row.firmware) || row.uid.is_empty() || row.query_id.is_empty() {
            return Err("拒绝保存无效采样".into());
        }
        if !valid_source(&row.battery_source_mode) {
            return Err("拒绝保存未知电量来源的采样".into());
        }
        let mut file = append_file(&dir.join(SAMPLES))?;
        let bytes = file.metadata()?.len();
        if bytes > 0 {
            let mut reader = csv::Reader::from_reader(&mut file);
            if reader.headers()?.iter().ne(HEADER) {
                return Err("现有 V2 表头不符，保留记录原样".into());
            }
            drop(reader);
            validate_tail(&mut file, bytes)?;
        }
        let stamp = |value: Option<Time>| {
            value
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, false))
                .unwrap_or_default()
        };
        let optional = |value: Option<i32>| value.map(|v| v.to_string()).unwrap_or_default();
        let fields = [
            "2".into(),
            row.query_id.clone(),
            capture.request_id.into(),
            row.clean_time(),
            stamp(capture.started),
            stamp(capture.completed),
            row.model_name.clone(),
            row.uid.clone(),
            capture.identity_basis.into(),
            row.firmware.to_string(),
            "1".into(),
            "1".into(),
            optional(row.voltage_raw),
            optional(row.voltage),
            row.voltage_validation.clone(),
            "unknown".into(),
            optional(capture.status_byte),
            optional(row.link_byte),
            row.query_mode.clone(),
            u8::from(row.recovered).to_string(),
            capture.failures_before.to_string(),
            capture.elapsed_ms.to_string(),
            "unverified".into(),
            env!("CARGO_PKG_VERSION").into(),
            row.uid.clone(),
            row.vid_pid.clone(),
            row.model_id.clone(),
            row.protocol.clone(),
            row.link_mode.clone(),
            row.battery_source_mode.clone(),
        ];
        if fields.iter().any(|field| field.contains(['\n', '\r'])) {
            return Err("采样字段包含换行符，停止追加".into());
        }
        let mut writer = csv::Writer::from_writer(Vec::new());
        if bytes == 0 {
            writer.write_record(HEADER)?;
        }
        writer.write_record(fields)?;
        file.write_all(&writer.into_inner()?)?;
        file.flush()?;
        Ok(())
    }

    pub fn event(&self, event: &impl Serialize) -> Result<()> {
        if let Some(dir) = self.prepare_write()? {
            let mut line = serde_json::to_vec(event)?;
            line.push(b'\n');
            rotate_append(&dir.join(EVENTS), &line)?;
        }
        Ok(())
    }

    pub fn ui_event(&self, event: &impl Serialize) -> Result<()> {
        if let Some(dir) = self.prepare_write()? {
            let mut line = serde_json::to_vec(event)?;
            line.push(b'\n');
            rotate_append(&dir.join("ui-events.jsonl"), &line)?;
        }
        Ok(())
    }

    pub fn log(&self, at: Time, message: &str) -> Result<()> {
        if let Some(dir) = self.prepare_write()? {
            let line = format!(
                "{} {}\n",
                at.to_rfc3339(),
                message.replace(['\n', '\r'], " ")
            );
            rotate_append(&dir.join("app.log"), line.as_bytes())?;
        }
        Ok(())
    }
}

fn rotate_append(path: &Path, data: &[u8]) -> io::Result<()> {
    match plain(path, false) {
        Ok(()) if fs::metadata(path)?.len().saturating_add(data.len() as u64) > LOG_BYTES => {
            let backup = |i: usize| {
                let mut name = path.as_os_str().to_owned();
                name.push(format!(".{i}"));
                PathBuf::from(name)
            };
            for i in (1..=LOG_BACKUPS).rev() {
                let target = backup(i);
                match plain(&target, false) {
                    Ok(()) if i == LOG_BACKUPS => fs::remove_file(&target)?,
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                let from = if i == 1 {
                    path.to_owned()
                } else {
                    backup(i - 1)
                };
                match plain(&from, false) {
                    Ok(()) => fs::rename(from, target)?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut file = append_file(path)?;
    file.write_all(data)?;
    file.flush()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fixture() -> io::Result<PathBuf> {
        static UNIQUE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "atk-store-{}-{}-{}",
            UNIQUE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir(&dir)?;
        Ok(dir)
    }

    #[test]
    fn appends_and_reopens_with_original_schema_and_excludes_invalid_tail() -> Result<()> {
        let dir = fixture()?;
        let original = dir.join("previous");
        fs::create_dir(&original)?;
        let legacy = original.join("battery_history.csv");
        let old = b"timestamp_local,percent_reported,voltage_mv,model\n2026-01-01T12:00:00+08:00,45,3850,ATK\n";
        fs::write(&legacy, old)?;
        let target = dir.join("records");
        let store = Store::new(original, None, Some(target.clone()));
        let mut row = store.read()?.remove(0);
        assert!(row.legacy_f1);
        assert_eq!(row.voltage_validation, "legacy_candidate_unverified");
        row.query_id = "test-q1".into();
        row.uid = "373b:11d9:0123456789abcdef".into();
        row.battery_source_mode = "voltage_lut".into();
        row.voltage_raw = Some(7000);
        row.voltage = None;
        row.voltage_validation = "candidate_in_range".into();
        store.append(&row, &Capture::default())?;
        row.query_id = "test-q2".into();
        store.append(&row, &Capture::default())?;
        let rows = store.read()?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].voltage_raw, Some(7000));
        assert_eq!(rows[2].voltage, None);
        assert_eq!(rows[2].voltage_validation, "candidate_in_range");
        assert_eq!(rows[2].query_id, "test-q2");
        assert_eq!(fs::read(&legacy)?, old);
        let path = target.join(SAMPLES);
        let mut file = fs::OpenOptions::new().append(true).open(&path)?;
        file.write_all(b"broken")?;
        drop(file);
        let before = fs::read(&path)?;
        assert!(store.append(&row, &Capture::default()).is_err());
        assert_eq!(fs::read(&path)?, before);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"\r\n")?;
        let damaged = fs::read(&path)?;
        assert!(store.append(&row, &Capture::default()).is_err());
        assert_eq!(fs::read(&path)?, damaged);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn reject_damaged_source_without_changing_csv_and_accept_escaped_quotes() -> Result<()> {
        let dir = fixture()?;
        let store = Store::new(dir.join("old"), None, Some(dir.clone()));
        let mut row = record(
            ReadRow {
                timestamp_local: "2026-01-01T01:00:00Z".into(),
                percent_reported: Some(25),
                ..ReadRow::default()
            },
            0,
            "V0.1",
            "battery_history.csv",
            2,
        )
        .unwrap();
        row.uid = "mouse".into();
        row.query_id = "query,\"one\"".into();
        row.battery_source_mode = "voltage_lut_1pct".into();
        store.append(&row, &Capture::default())?;
        let path = dir.join(SAMPLES);
        let good = fs::read_to_string(&path)?;
        let prefix = good.rsplit_once(',').unwrap().0;
        row.query_id = "two".into();
        for suffix in ["\"voltage_lut_1pct", "volta", "", "voltage_lut\rjunk"] {
            let damaged = format!("{prefix},{suffix}\r\n");
            fs::write(&path, &damaged)?;
            assert!(store.append(&row, &Capture::default()).is_err());
            assert!(!store.read_with_warnings().warnings.is_empty());
            assert_eq!(fs::read_to_string(&path)?, damaged);
        }
        fs::write(&path, good.trim_end())?;
        let unterminated = store.read_with_warnings();
        assert_eq!(unterminated.rows.len(), 1);
        assert_eq!(
            unterminated.warnings,
            ["新版 battery_samples.v2.csv 尾行可能不完整"]
        );
        fs::write(&path, format!("{prefix},\"voltage_lut_1pct\"\r\n"))?;
        store.append(&row, &Capture::default())?;
        let rows = store.read()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].query_id, "query,\"one\"");
        assert_eq!(rows[1].query_id, "two");
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn wrong_header_and_original_directories_remain_intact() -> Result<()> {
        let dir = fixture()?;
        let safe = dir.join("safe");
        fs::create_dir(&safe)?;
        fs::write(safe.join(SAMPLES), b"wrong,header\nanything,else\n")?;
        let mut row = record(
            ReadRow {
                timestamp_local: "2026-01-01T01:00:00Z".into(),
                percent_reported: Some(25),
                ..ReadRow::default()
            },
            0,
            "V0.1",
            "battery_history.csv",
            2,
        )
        .unwrap();
        row.uid = "mouse".into();
        row.query_id = "query".into();
        let store = Store::new(dir.join("old"), None, Some(safe.clone()));
        assert!(store.append(&row, &Capture::default()).is_err());
        assert_eq!(
            fs::read(safe.join(SAMPLES))?,
            b"wrong,header\nanything,else\n"
        );
        let protected = Store::new(safe.clone(), None, Some(safe.clone()));
        assert!(protected.append(&row, &Capture::default()).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn refuses_case_alias_before_creating_records() -> Result<()> {
        let dir = fixture()?;
        let original = dir.join("Original");
        fs::create_dir(&original)?;
        let store = Store::new(
            original.clone(),
            None,
            Some(dir.join("original").join("nested")),
        );
        assert!(store.prepare_write().is_err());
        assert!(!original.join("nested").exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn rotates_with_three_backups() -> Result<()> {
        let dir = fixture()?;
        let path = dir.join(EVENTS);
        for byte in b'a'..=b'e' {
            rotate_append(&path, &vec![byte; 700_000])?;
        }
        assert_eq!(fs::read(&path)?[0], b'e');
        assert_eq!(fs::read(dir.join(format!("{EVENTS}.3")))?[0], b'b');
        assert!(!dir.join(format!("{EVENTS}.4")).exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
