// SPDX-License-Identifier: GPL-3.0-or-later
use std::collections::{BTreeMap, HashSet};

use super::{Registry, discovery::Discovery, observe::LiveSample};
use crate::{Result, estimate::Time, input::Link, storage::Store};

#[derive(Clone, Debug)]
pub(crate) struct Endpoint {
    pub uid: String,
    pub wired: bool,
    pub last_at: Option<Time>,
    pub model_id: String,
    pub model_name: String,
}
impl Endpoint {
    pub fn profile(&self) -> Profile {
        Profile {
            wired: self.wired.then(|| self.uid.clone()),
            wireless: (!self.wired).then(|| self.uid.clone()),
            wired_model: self.wired.then(|| self.model_id.clone()),
            wireless_model: (!self.wired).then(|| self.model_id.clone()),
            include_legacy: false,
            linked_usb: Vec::new(),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Profile {
    pub wired: Option<String>,
    pub wireless: Option<String>,
    pub wired_model: Option<String>,
    pub wireless_model: Option<String>,
    pub include_legacy: bool,
    pub(super) linked_usb: Vec<String>,
}
impl Profile {
    pub fn uid(&self) -> &str {
        self.wired
            .as_deref()
            .or(self.wireless.as_deref())
            .unwrap_or_default()
    }
    pub fn linked(&self) -> bool {
        self.wired.is_some() && self.wireless.is_some()
    }
    pub(crate) fn allows_f1_curve(&self) -> bool {
        // Older manually paired profiles may cover two different models.
        // Only F1 has a calibrated curve, and both ends must share it.
        !self.linked()
            || (self.wired_model.as_deref() == Some(crate::input::F1_MODEL)
                && self.wireless_model.as_deref() == Some(crate::input::F1_MODEL))
    }
    pub fn model_for(&self, uid: &str) -> Option<&str> {
        if self.wired.as_deref() == Some(uid) {
            self.wired_model.as_deref()
        } else if self.wireless.as_deref() == Some(uid) {
            self.wireless_model.as_deref()
        } else {
            None
        }
    }
    pub fn contains(&self, uid: &str) -> bool {
        self.model_for(uid).is_some()
    }
    pub fn matches_sample(&self, uid: &str, mode: &str) -> bool {
        (self.wired.as_deref() == Some(uid) && matches!(mode, "wired_usb" | "unknown"))
            || (self.wireless.as_deref() == Some(uid)
                && matches!(mode, "wireless_dongle" | "unknown"))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Catalog {
    pub endpoints: Vec<Endpoint>,
    imported_f1_history: BTreeMap<String, bool>,
}

fn role(mode: &str) -> Option<bool> {
    match mode {
        "wired_usb" => Some(true),
        "wireless_dongle" => Some(false),
        _ => None,
    }
}

impl Catalog {
    #[cfg(test)]
    pub fn load(data: &std::path::Path, links: &[Link]) -> Result<Self> {
        Self::load_store(&Store::new(data.into(), None, None), links)
    }
    #[cfg(test)]
    pub fn load_store(store: &Store, links: &[Link]) -> Result<Self> {
        Self::from_rows(store, links, &store.read()?)
    }
    pub fn from_rows(
        store: &Store,
        links: &[Link],
        rows: &[crate::storage::Record],
    ) -> Result<Self> {
        let registry = Registry::load()?;
        let bindings = crate::input::legacy_bindings(store.original(), &mut Vec::new());
        let models = bindings
            .iter()
            .map(|(uid, b)| (uid.clone(), b.selected_model_id.clone()))
            .collect();
        let original = Link::import_legacy(store.original(), &models, &mut Vec::new());
        let mut latest: BTreeMap<&str, (&str, Option<bool>, Option<Time>, &str)> = BTreeMap::new();
        for row in rows.iter().filter(|r| !r.legacy_f1 && !r.uid.is_empty()) {
            let mode = role(&row.link_mode).or_else(|| {
                latest
                    .get(row.uid.as_str())
                    .filter(|previous| previous.0 == row.model_id)
                    .and_then(|previous| previous.1)
            });
            latest.insert(
                &row.uid,
                (&row.model_id, mode, Some(row.at), &row.model_name),
            );
        }
        for link in links.iter().chain(&original).filter(|link| link.valid()) {
            for wired in [true, false] {
                let uid = link.endpoint(wired);
                let model = link.model_for(uid).unwrap();
                let current = latest.entry(uid).or_insert((model, None, None, ""));
                if current.0 == model && current.1.is_none() {
                    current.1 = Some(wired);
                }
            }
        }
        let endpoints = latest
            .into_iter()
            .filter_map(|(uid, (model_id, wired, last_at, name))| {
                let model_name = if model_id.starts_with("unbound_") {
                    if name.is_empty() {
                        "待确认型号".into()
                    } else {
                        name.to_owned()
                    }
                } else {
                    registry.model_for(model_id, None)?.name
                };
                Some(Endpoint {
                    uid: uid.into(),
                    wired: wired?,
                    last_at,
                    model_id: model_id.into(),
                    model_name,
                })
            })
            .collect();
        let imported_f1_history = bindings
            .into_iter()
            .filter_map(|(uid, b)| {
                (b.selected_model_id == crate::input::F1_MODEL)
                    .then_some((uid, b.include_legacy_v1_v01_v02))
            })
            .collect();
        Ok(Self {
            endpoints,
            imported_f1_history,
        })
    }

    fn upsert(&mut self, mut endpoint: Endpoint) {
        if let Some(old) = self.endpoints.iter_mut().find(|e| e.uid == endpoint.uid) {
            if old.wired == endpoint.wired && old.model_id == endpoint.model_id {
                endpoint.last_at = endpoint.last_at.or(old.last_at);
            }
            *old = endpoint;
        } else {
            self.endpoints.push(endpoint);
        }
    }
    pub fn merge(&mut self, discovery: &Discovery) {
        for endpoint in &discovery.endpoints {
            self.upsert(endpoint.clone());
        }
    }
    pub fn record(&mut self, sample: &LiveSample) {
        self.upsert(Endpoint {
            uid: sample.endpoint_uid.clone(),
            wired: sample.link_mode == "wired_usb",
            model_id: sample.model_id.clone(),
            model_name: sample.model_name.clone(),
            last_at: Some(sample.at),
        });
    }
    pub fn name(&self, profile: &Profile) -> &str {
        self.endpoints
            .iter()
            .find(|e| e.uid == profile.uid())
            .map_or("待确认型号", |e| e.model_name.as_str())
    }

    pub fn profiles(&self, links: &[Link]) -> Vec<Profile> {
        self.profiles_with_legacy(links, |uid| self.imported_history(uid).unwrap_or(false))
    }

    pub fn imported_history(&self, uid: &str) -> Option<bool> {
        self.imported_f1_history.get(uid).copied()
    }

    pub fn profiles_with_legacy(
        &self,
        links: &[Link],
        include: impl Fn(&str) -> bool,
    ) -> Vec<Profile> {
        let mut profiles = Vec::new();
        let mut used = HashSet::new();
        for link in links {
            if !link.valid()
                || ![true, false].into_iter().all(|wired| {
                    let uid = link.endpoint(wired);
                    !used.contains(uid)
                        && self.endpoints.iter().any(|e| {
                            e.uid == uid
                                && e.wired == wired
                                && link.model_for(uid) == Some(e.model_id.as_str())
                                && !e.model_id.starts_with("unbound_")
                        })
                })
            {
                continue;
            }
            used.insert(link.wired_uid.as_str());
            used.insert(link.wireless_uid.as_str());
            profiles.push(Profile {
                wired: Some(link.wired_uid.clone()),
                wireless: Some(link.wireless_uid.clone()),
                wired_model: Some(link.wired_model_id.clone()),
                wireless_model: Some(link.wireless_model_id.clone()),
                include_legacy: false,
                linked_usb: Vec::new(),
            });
        }
        profiles.extend(
            self.endpoints
                .iter()
                .filter(|e| !used.contains(e.uid.as_str()))
                .map(Endpoint::profile),
        );
        for profile in &mut profiles {
            if profile.wired.is_none() {
                profile.linked_usb = links.iter().map(|link| link.wired_uid.clone()).collect();
            }
            // Unnamed historical rows can only belong to a standalone F1 radio.
            profile.include_legacy = !profile.linked()
                && profile.wireless_model.as_deref() == Some(crate::input::F1_MODEL)
                && profile.wireless.as_deref().is_some_and(&include);
        }
        profiles
    }
    pub fn link(&self, links: &[Link], wired: &str, wireless: &str) -> Result<Link> {
        let find = |uid: &str, role: bool| {
            self.endpoints.iter().find(|e| {
                e.uid == uid
                    && e.wired == role
                    && e.last_at.is_some()
                    && !e.model_id.starts_with("unbound_")
            })
        };
        let (Some(usb), Some(radio)) = (find(wired, true), find(wireless, false)) else {
            return Err("请选择分别有成功采样且已确认型号的有线和 2.4G 无线档案。".into());
        };
        // X1 Nearlink has distinct, role-specific registry IDs. Do not infer
        // pairs from similar display names or suffixes on unrelated devices.
        const X1_USB: &str = "atk_x1_nearlink_wired";
        const X1_RADIO: &str = "atk_x1_nearlink_dongle";
        let compatible = match (usb.model_id.as_str(), radio.model_id.as_str()) {
            (X1_USB, X1_RADIO) => true,
            (X1_USB | X1_RADIO, _) => false,
            (a, b) => a == b,
        };
        if wired.is_empty() || wireless.is_empty() || wired == wireless || !compatible {
            return Err("请选择相同型号的两个独立连接。".into());
        }
        if links
            .iter()
            .any(|link| link.model_for(wired).is_some() || link.model_for(wireless).is_some())
        {
            return Err("每个连接只能属于一组关联，请先取消已有的关联。".into());
        }
        Ok(Link {
            wired_uid: wired.into(),
            wireless_uid: wireless.into(),
            wired_model_id: usb.model_id.clone(),
            wireless_model_id: radio.model_id.clone(),
        })
    }
}
