// SPDX-License-Identifier: GPL-3.0-or-later
#[cfg(windows)]
use std::collections::BTreeMap;
use std::{
    collections::HashSet,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

use chrono::{Local, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};

use crate::{Result, estimate::Time};

pub(crate) const F1_MODEL: &str = "atk_f1_v2_ultimate";

#[cfg(windows)]
#[derive(Clone, Deserialize)]
pub(crate) struct Binding {
    pub selected_model_id: String,
    #[serde(default)]
    pub include_legacy_v1_v01_v02: bool,
}

// Only the optional, read-only import uses this fallback. Explicit replay
// inputs and the preview's own saved settings must still report errors.
#[cfg(windows)]
fn legacy_file<T: serde::de::DeserializeOwned>(
    data: &Path,
    name: &str,
    warnings: &mut Vec<String>,
) -> Option<T> {
    let bytes = match std::fs::read(data.join(name)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            warnings.push(format!("{name} 读取失败，已跳过"));
            return None;
        }
    };
    serde_json::from_slice(&bytes)
        .map_err(|_| warnings.push(format!("{name} 格式无效，已跳过")))
        .ok()
}

#[cfg(windows)]
pub(crate) fn legacy_bindings(
    data: &Path,
    warnings: &mut Vec<String>,
) -> BTreeMap<String, Binding> {
    const NAME: &str = "device_bindings.json";
    let Some(mut raw) = legacy_file::<BTreeMap<String, serde_json::Value>>(data, NAME, warnings)
    else {
        return BTreeMap::new();
    };
    let Some(serde_json::Value::Object(bindings)) = raw.remove("bindings") else {
        warnings.push(format!("{NAME} 格式无效，已跳过"));
        return BTreeMap::new();
    };
    let count = bindings.len();
    let valid: BTreeMap<_, _> = bindings
        .into_iter()
        .filter(|(_, entry)| entry.is_object())
        .filter_map(|(uid, entry)| {
            let binding = serde_json::from_value::<Binding>(entry).ok()?;
            (!uid.trim().is_empty() && !binding.selected_model_id.trim().is_empty())
                .then_some((uid, binding))
        })
        .collect();
    let skipped = count - valid.len();
    if skipped > 0 {
        warnings.push(format!("{NAME} 已跳过 {skipped} 条无效绑定"));
    }
    valid
}

pub fn parse_time(text: &str) -> Result<Time> {
    if let Ok(at) = Time::parse_from_rfc3339(text) {
        return Ok(at);
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|time| time.fixed_offset())
        .ok_or_else(|| format!("Cannot resolve local timestamp {text}").into())
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub wired_uid: String,
    pub wireless_uid: String,
    pub wired_model_id: String,
    pub wireless_model_id: String,
}

impl Link {
    pub fn read_all(path: &Path) -> Result<Vec<Self>> {
        let entries = serde_json::from_reader(File::open(path)?)?;
        Ok(Self::disjoint(entries, |_| true))
    }

    #[cfg(windows)]
    pub(crate) fn import_legacy(
        data: &Path,
        bindings: &BTreeMap<String, String>,
        warnings: &mut Vec<String>,
    ) -> Vec<Self> {
        const NAME: &str = "device_links.json";
        let Some(entries) = legacy_file::<Vec<_>>(data, NAME, warnings) else {
            return Vec::new();
        };
        let count = entries.len();
        let links = Self::disjoint(entries, |link| {
            [&link.wired_uid, &link.wireless_uid]
                .into_iter()
                .all(|uid| {
                    bindings
                        .get(uid)
                        .is_none_or(|model| link.model_for(uid) == Some(model.as_str()))
                })
        });
        let skipped = count - links.len();
        if skipped > 0 {
            warnings.push(format!("{NAME} 已跳过 {skipped} 条无效或冲突关联"));
        }
        links
    }

    fn disjoint(entries: Vec<serde_json::Value>, allowed: impl Fn(&Self) -> bool) -> Vec<Self> {
        let mut used = HashSet::new();
        let mut links = Vec::new();
        for entry in entries.into_iter().filter(serde_json::Value::is_object) {
            let Ok(link) = serde_json::from_value::<Self>(entry) else {
                continue;
            };
            if !link.valid()
                || !allowed(&link)
                || used.contains(&link.wired_uid)
                || used.contains(&link.wireless_uid)
            {
                continue;
            }
            used.insert(link.wired_uid.clone());
            used.insert(link.wireless_uid.clone());
            links.push(link);
        }
        links
    }

    pub fn read(path: &Path, endpoint: Option<&str>) -> Result<Self> {
        let mut links = Self::read_all(path)?;
        links.retain(|link| endpoint.is_none_or(|uid| link.model_for(uid).is_some()));
        if links.len() != 1 {
            return Err(
                "Select one confirmed link with --endpoint (the wired or wireless UID).".into(),
            );
        }
        let link = links.pop().unwrap();
        if link.wired_model_id != F1_MODEL || link.wireless_model_id != F1_MODEL {
            return Err("This replay stage supports paired F1 V2 Ultimate endpoints.".into());
        }
        Ok(link)
    }

    pub fn valid(&self) -> bool {
        !self.wired_uid.trim().is_empty()
            && !self.wireless_uid.trim().is_empty()
            && !self.wired_model_id.trim().is_empty()
            && !self.wireless_model_id.trim().is_empty()
            && self.wired_uid != self.wireless_uid
    }

    pub fn endpoint(&self, wired: bool) -> &str {
        if wired {
            &self.wired_uid
        } else {
            &self.wireless_uid
        }
    }

    pub fn model_for(&self, uid: &str) -> Option<&str> {
        if uid == self.wired_uid {
            Some(&self.wired_model_id)
        } else if uid == self.wireless_uid {
            Some(&self.wireless_model_id)
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
struct CsvRow {
    schema_version: String,
    query_id: String,
    timestamp_local: String,
    #[serde(default)]
    device_uid: String,
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    model_id: String,
    #[serde(default)]
    link_mode: String,
    percent_reported: i32,
    packet_valid: String,
    #[serde(default)]
    app_version: String,
    percent_valid: String,
    #[serde(default)]
    voltage_raw: Option<i32>,
    #[serde(default)]
    link_byte: Option<i32>,
}

pub struct Sample {
    pub at: Time,
    pub source_line: usize,
    pub query_id: String,
    pub endpoint_uid: String,
    pub model_id: String,
    pub link_mode: String,
    pub firmware: i32,
    pub mv: Option<i32>,
    pub link_byte: Option<i32>,
    pub source: (u32, u32),
}

pub fn samples(path: &Path, link: &Link, through: Option<Time>) -> Result<Vec<Sample>> {
    let selected = linked_samples(path, link, through)?;
    if selected.is_empty() {
        return Err("No valid V2 samples matched the selected link.".into());
    }
    Ok(selected)
}

pub(crate) fn linked_samples(
    path: &Path,
    link: &Link,
    through: Option<Time>,
) -> Result<Vec<Sample>> {
    sample_rows(path, through, |uid, model| {
        link.model_for(uid) == Some(model)
    })
}

pub(crate) fn sample_rows(
    path: &Path,
    through: Option<Time>,
    accepts: impl Fn(&str, &str) -> bool,
) -> Result<Vec<Sample>> {
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_path(path)?;
    let headers = reader.headers()?;
    for field in [
        "schema_version",
        "query_id",
        "timestamp_local",
        "device_uid",
        "model_id",
        "percent_reported",
        "packet_valid",
        "percent_valid",
        "voltage_raw",
        "link_byte",
        "link_mode",
    ] {
        if !headers.iter().any(|header| header == field) {
            return Err(format!("The V2 CSV is missing required field {field}.").into());
        }
    }

    let mut selected = Vec::new();
    let mut skipped = 0;
    for (i, raw) in reader.deserialize::<CsvRow>().enumerate() {
        let Ok(row) = raw else {
            skipped += 1;
            continue;
        };
        let uid = if row.device_uid.is_empty() {
            row.device_id
        } else {
            row.device_uid
        };
        if !accepts(&uid, &row.model_id) {
            continue;
        }
        if row.schema_version != "2"
            || row.query_id.is_empty()
            || row.packet_valid != "1"
            || row.percent_valid != "1"
            || !(0..=100).contains(&row.percent_reported)
        {
            skipped += 1;
            continue;
        }
        let Ok(at) = parse_time(&row.timestamp_local) else {
            skipped += 1;
            continue;
        };
        if through.is_some_and(|stop| at > stop) {
            continue;
        }
        selected.push(Sample {
            at,
            source_line: i + 2,
            query_id: row.query_id,
            endpoint_uid: uid,
            model_id: row.model_id,
            link_mode: if row.link_mode.is_empty() {
                "unknown".into()
            } else {
                row.link_mode
            },
            firmware: row.percent_reported,
            mv: row.voltage_raw.filter(|mv| (2500..=4500).contains(mv)),
            link_byte: row.link_byte,
            source: source_version(&row.app_version),
        });
    }
    if skipped > 0 {
        eprintln!("{skipped} invalid CSV records skipped.");
    }
    selected.sort_by_key(|sample| sample.at);
    Ok(selected)
}

fn source_version(app_version: &str) -> (u32, u32) {
    let mut parts = app_version
        .trim()
        .trim_start_matches(['V', 'v'])
        .split('.')
        .filter_map(|part| part.parse().ok());
    parts.next().zip(parts.next()).unwrap_or((0, 8))
}

#[derive(Deserialize)]
pub struct Failure {
    #[serde(deserialize_with = "deserialize_time")]
    pub at: Time,
    pub query_id: String,
    pub outcome: String,
    #[serde(default)]
    pub device_uid: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    pub link_mode: Option<String>,
}

fn deserialize_time<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Time, D::Error> {
    parse_time(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

pub fn failures(
    paths: &[std::path::PathBuf],
    link: &Link,
    since: Time,
    through: Option<Time>,
) -> Result<Vec<Failure>> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        for (i, line) in BufReader::new(File::open(path)?).lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Failure>(&line) else {
                eprintln!("Skipped invalid event record {}", i + 1);
                continue;
            };
            if event.at < since
                || through.is_some_and(|stop| event.at > stop)
                || event.outcome == "success"
                || event.query_id.is_empty()
            {
                continue;
            }
            // During the explicitly requested event window, a no-receiver response
            // with no identity is recorded against the cached reading, not an endpoint.
            let matches =
                if let Some(uid) = event.device_uid.as_deref().filter(|uid| !uid.is_empty()) {
                    link.model_for(uid)
                        .is_some_and(|model| event.model_id.as_deref().is_none_or(|id| id == model))
                } else {
                    event.outcome == "receiver_absent" && event.model_id.is_none()
                };
            if matches && seen.insert(event.query_id.clone()) {
                entries.push(event);
            }
        }
    }
    entries.sort_by_key(|entry| entry.at);
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_endpoints_require_the_confirmed_model() {
        let pair = Link {
            wired_uid: "usb".into(),
            wireless_uid: "radio".into(),
            wired_model_id: F1_MODEL.into(),
            wireless_model_id: F1_MODEL.into(),
        };
        assert_eq!(pair.model_for("usb"), Some(F1_MODEL));
        assert_eq!(pair.model_for("radio"), Some(F1_MODEL));
        assert_eq!(pair.model_for("other-usb"), None);
    }

    #[test]
    fn timestamps_compare_at_the_same_instant() {
        assert_eq!(
            parse_time("2026-12-11T15:31:21.436+08:00").unwrap(),
            parse_time("2026-12-11T07:31:21.436Z").unwrap()
        );
    }
}
