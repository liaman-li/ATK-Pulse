// SPDX-License-Identifier: GPL-3.0-or-later
use super::codec::Family;
use crate::Result;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const REGISTRY: &str = include_str!("../../data/device_registry.json");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    pub page: Option<u16>,
    pub usage: Option<u16>,
    pub interface: Option<u16>,
    pub output: Option<u16>,
    pub input: Option<u16>,
    pub feature: Option<u16>,
}

impl Caps {
    pub fn matches(&self, actual: Self) -> bool {
        [
            (self.page, actual.page),
            (self.usage, actual.usage),
            (self.interface, actual.interface),
            (self.output, actual.output),
            (self.input, actual.input),
            (self.feature, actual.feature),
        ]
        .into_iter()
        .all(|(expected, actual)| expected.is_none() || expected == actual)
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ModelInfo {
    pub id: String,
    pub name: String,
    pub brand: String,
    pub protocol: String,
    pub tier: String,
    pub calibrated: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct PendingDevice {
    pub vid_pid: String,
    pub name: String,
    pub brand: String,
    pub protocol_family: String,
    pub link_role: String,
}

#[derive(Debug)]
pub struct Rule {
    pub vid: u16,
    pub pid: u16,
    pub wired: bool,
    pub family: Option<Family>,
    pub protocol: String,
    pub role: String,
    pub caps: Caps,
    pub models: Vec<String>,
    pub shared: bool,
}

pub struct Registry {
    active: Vec<Rule>,
    pub pending: BTreeMap<(u16, u16), PendingDevice>,
    models: BTreeMap<String, ModelInfo>,
    compx_ids: BTreeMap<(u32, u32), (ModelInfo, Option<(u16, u16)>)>,
    bitmouse_ids: BTreeMap<(u32, u32), ModelInfo>,
    excluded: BTreeSet<(u16, u16)>,
}

fn number(value: &Value) -> Result<Option<u16>> {
    if value.is_null() {
        return Ok(None);
    }
    if let Some(n) = value.as_u64() {
        return Ok(Some(u16::try_from(n)?));
    }
    if let Some(s) = value.as_str() {
        let n = match s.strip_prefix("0x") {
            Some(hex) => u16::from_str_radix(hex, 16)?,
            None => s.parse()?,
        };
        return Ok(Some(n));
    }
    Err("Unexpected registry integer".into())
}
pub(super) fn id(text: &str) -> Result<(u16, u16)> {
    let (vid, pid) = text.split_once(':').ok_or("Missing VID/PID separator")?;
    Ok((u16::from_str_radix(vid, 16)?, u16::from_str_radix(pid, 16)?))
}

fn required(value: &Value, field: &str) -> Result<String> {
    value[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("Missing registry {field}").into())
}

fn model_info(id: &str, item: &Value) -> Result<ModelInfo> {
    Ok(ModelInfo {
        id: id.into(),
        name: required(item, "display_name")?,
        brand: required(item, "brand")?,
        protocol: required(item, "protocol_family")?,
        tier: required(item, "verification_tier")?,
        calibrated: id == crate::input::F1_MODEL
            && item["lut_profile_id"] == "atk_f1_v2_ultimate_cycle1_v1",
    })
}

type IdCatalog = BTreeMap<(u32, u32), (ModelInfo, Option<(u16, u16)>)>;

fn identity_catalog(
    value: &Value,
    protocol: &str,
    models: &BTreeMap<String, ModelInfo>,
) -> Result<IdCatalog> {
    let mut entries = BTreeMap::new();
    for (key, item) in value.as_object().ok_or("Missing CID/MID catalog")? {
        let (cid, mid) = key.split_once(',').ok_or("Invalid CID/MID key")?;
        let id_value = required(item, "model_id")?;
        let name = required(item, "display_name")?;
        let model = models.get(&id_value).cloned().unwrap_or_else(|| ModelInfo {
            id: id_value,
            name,
            brand: item["brand"].as_str().unwrap_or("ATK").into(),
            protocol: protocol.into(),
            tier: "catalog_only".into(),
            calibrated: false,
        });
        let verified_on = item["verified_community_vid_pid"]
            .as_str()
            .map(id)
            .transpose()?;
        entries.insert((cid.parse()?, mid.parse()?), (model, verified_on));
    }
    Ok(entries)
}

fn with_receiver_tier(
    model: &ModelInfo,
    verified_on: Option<(u16, u16)>,
    device: Option<(u16, u16)>,
) -> ModelInfo {
    let mut result = model.clone();
    if verified_on.is_some() && verified_on == device && result.tier == "catalog_only" {
        result.tier = "verified_community".into();
    }
    result
}

impl Registry {
    pub fn load() -> Result<Self> {
        Self::parse(REGISTRY)
    }
    fn parse(text: &str) -> Result<Self> {
        let raw: Value = serde_json::from_str(text)?;
        if raw["schema_version"].as_i64() != Some(2) {
            return Err("Unsupported registry schema".into());
        }
        let protocols = raw["protocol_families"]
            .as_object()
            .ok_or("Missing protocol families")?;
        let mut models = BTreeMap::new();
        for (id, item) in raw["models"].as_object().ok_or("Missing models")? {
            models.insert(id.clone(), model_info(id, item)?);
        }
        let compx_ids = identity_catalog(&raw["compx_cid_mid_catalog"], "nordic52", &models)?;
        let bitmouse_ids = identity_catalog(&raw["bitmouse_cid_mid_catalog"], "nordic54", &models)?
            .into_iter()
            .map(|(key, (model, _))| (key, model))
            .collect();
        let mut active = Vec::new();
        let base = raw["receivers"].as_object().ok_or("Missing receiver map")?;
        let extra = raw["multi_protocol_receivers"]
            .as_array()
            .ok_or("Missing alternate receivers")?;
        let entries = base
            .iter()
            .map(|(key, value)| Some((key.as_str(), value)))
            .chain(
                extra
                    .iter()
                    .map(|value| value["vid_pid"].as_str().map(|key| (key, value))),
            );
        for entry in entries {
            let (key, receiver) = entry.ok_or("Alternate receiver missing VID/PID")?;
            let (vid, pid) = id(key)?;
            if number(&receiver["vid"])? != Some(vid) || number(&receiver["pid"])? != Some(pid) {
                return Err(format!("Mismatched receiver {key}").into());
            }
            let family = receiver["protocol_family"]
                .as_str()
                .ok_or("Missing family")?;
            let protocol = protocols.get(family).ok_or("Unknown family")?;
            let known = if protocol["protocol_status"] == "ready" {
                Some(Family::known(family).ok_or("No codec for a ready family")?)
            } else {
                None
            };
            let field = |name: &str| {
                number(
                    receiver["hid_match_override"]
                        .get(name)
                        .unwrap_or(&protocol["hid_match"][name]),
                )
            };
            let caps = Caps {
                page: field("usage_page")?,
                usage: field("usage")?,
                interface: field("interface_number")?,
                output: field("output_report_length")?,
                input: field("input_report_length")?,
                feature: field("feature_report_length")?,
            };
            active.push(Rule {
                vid,
                pid,
                caps,
                family: known,
                protocol: family.into(),
                role: required(receiver, "link_role")?,
                wired: receiver["link_role"] == "wired_usb",
                shared: receiver["shared_pid_collision"] == true,
                models: serde_json::from_value(receiver["candidate_model_ids"].clone())?,
            });
        }
        let mut pending = BTreeMap::new();
        for (key, entry) in raw["pending_devices"]
            .as_object()
            .ok_or("Missing pending catalog")?
        {
            let device = PendingDevice {
                vid_pid: key.clone(),
                name: required(entry, "display_name")?,
                brand: required(entry, "brand")?,
                protocol_family: required(entry, "protocol_family")?,
                link_role: required(entry, "link_role")?,
            };
            if pending.insert(id(key)?, device).is_some() {
                return Err("Duplicate pending identity".into());
            }
        }
        let mut excluded = BTreeSet::new();
        for item in raw["excluded_vid_pids"]
            .as_array()
            .ok_or("Missing exclusion list")?
        {
            excluded.insert(id(item.as_str().ok_or("Invalid excluded VID/PID")?)?);
        }
        if active
            .iter()
            .any(|r| pending.contains_key(&(r.vid, r.pid)) || excluded.contains(&(r.vid, r.pid)))
            || pending.keys().any(|key| excluded.contains(key))
        {
            return Err("The active, pending and excluded VID/PID sets overlap".into());
        }
        Ok(Self {
            active,
            pending,
            excluded,
            models,
            compx_ids,
            bitmouse_ids,
        })
    }

    pub fn rules(&self, vid: u16, pid: u16) -> impl Iterator<Item = &Rule> {
        self.active
            .iter()
            .filter(move |r| r.vid == vid && r.pid == pid)
    }

    pub fn model(&self, id: &str) -> Option<&ModelInfo> {
        self.models.get(id)
    }

    pub fn model_for(&self, id: &str, device: Option<(u16, u16)>) -> Option<ModelInfo> {
        self.model(id)
            .cloned()
            .or_else(|| {
                self.compx_ids
                    .values()
                    .find(|(model, _)| model.id == id)
                    .map(|(model, verified)| with_receiver_tier(model, *verified, device))
            })
            .or_else(|| {
                self.bitmouse_ids
                    .values()
                    .find(|model| model.id == id)
                    .cloned()
            })
    }

    pub fn identify(
        &self,
        family: Family,
        cid: u32,
        mid: u32,
        device: (u16, u16),
    ) -> Option<ModelInfo> {
        match family {
            Family::Nordic52 => self
                .compx_ids
                .get(&(cid, mid))
                .map(|(model, verified)| with_receiver_tier(model, *verified, Some(device))),
            Family::Nordic54 => self.bitmouse_ids.get(&(cid, mid)).cloned(),
            _ => None,
        }
    }

    pub fn is_excluded(&self, vid: u16, pid: u16) -> bool {
        self.excluded.contains(&(vid, pid))
    }

    pub fn known(&self, vid: u16, pid: u16) -> bool {
        !self.excluded.contains(&(vid, pid))
            && (self.pending.contains_key(&(vid, pid)) || self.rules(vid, pid).next().is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_catalog_and_overrides() {
        let registry = Registry::load().unwrap();
        assert_eq!(registry.active.len(), 294);
        assert_eq!(registry.pending.len(), 14);
        assert_eq!(registry.excluded.len(), 34);
        assert_eq!(
            registry
                .rules(0x373b, 0x11d9)
                .next()
                .unwrap()
                .caps
                .interface,
            Some(1)
        );
        assert_eq!(
            registry
                .rules(0x373b, 0x11e4)
                .next()
                .unwrap()
                .caps
                .interface,
            None
        );
        assert_eq!(
            registry.rules(0x373b, 0x1178).next().unwrap().caps.feature,
            Some(9)
        );
    }
    #[test]
    fn overlapping_registry_is_rejected() {
        let mut raw: Value = serde_json::from_str(REGISTRY).unwrap();
        raw["pending_devices"]["373B:11E4"] = serde_json::json!({"display_name":"overlap"});
        assert!(Registry::parse(&raw.to_string()).is_err());
    }
}
