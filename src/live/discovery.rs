// SPDX-License-Identifier: GPL-3.0-or-later
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

pub(crate) use super::registry::{ModelInfo, PendingDevice};
use super::{
    Bindings, Collection, Fault, Registry, Transport,
    codec::{Family, Reading},
    profiles::{Endpoint, Profile},
};

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ModelChoice {
    pub uid: String,
    pub vid_pid: String,
    pub candidates: Vec<ModelInfo>,
    pub selected_model_id: Option<String>,
    pub recommended_model_id: Option<String>,
    pub wired: bool,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HidDescriptor {
    pub vendor_id: u16,
    pub product_id: u16,
    pub usage_page: Option<u16>,
    pub usage: Option<u16>,
    pub interface_number: Option<u16>,
    pub input_report_length: Option<u16>,
    pub output_report_length: Option<u16>,
    pub feature_report_length: Option<u16>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Discovery {
    pub endpoints: Vec<Endpoint>,
    pub choices: Vec<ModelChoice>,
    pub pending: Vec<PendingDevice>,
    pub descriptors: Vec<HidDescriptor>,
    pub unregistered: Vec<String>,
    pub preferred_uid: Option<String>,
    identities: IdentityCache,
    pub(super) devices: DeviceSet,
    holtek_pairs: Vec<(String, String)>,
    pub status: &'static str,
}

impl Discovery {
    // A scan may describe other devices even when the selected profile is absent.
    // Keep pending-protocol and interface diagnostics when no route is available.
    pub(crate) fn missing_profile_status(&self) -> &'static str {
        match self.status {
            "ready" | "model_confirmation_required" | "unregistered_ecosystem_device" => {
                "receiver_absent"
            }
            status => status,
        }
    }

    // Select a standalone USB profile temporarily. Never merge its history with the radio.
    pub fn holtek_preferred(&self, selected: &Profile) -> Option<&str> {
        if selected.linked() {
            return None;
        }
        let uid = selected.wireless.as_deref()?;
        let mut hits = self
            .holtek_pairs
            .iter()
            .filter(|(radio, usb)| radio == uid && !selected.linked_usb.contains(usb));
        let (_, usb) = hits.next()?;
        hits.next().is_none().then_some(usb.as_str())
    }
}

type PathKey = (String, Vec<u16>);
pub(super) type IdentityCache = BTreeMap<PathKey, (u32, u32)>;

// Compare only known interfaces, even before a receiver is bound. Never log
// paths or UIDs. The order returned by SetupDi is not stable across scans.
pub(super) type DeviceSet = BTreeSet<(u16, u16, Option<String>, Vec<u16>)>;
pub(super) fn device_set(registry: &Registry, scan: &[Collection]) -> DeviceSet {
    scan.iter()
        .filter(|item| {
            registry.known(item.vid, item.pid)
                && (registry.pending.contains_key(&(item.vid, item.pid))
                    || registry
                        .rules(item.vid, item.pid)
                        .any(|r| r.caps.matches(item.caps)))
        })
        .map(|item| (item.vid, item.pid, item.uid.clone(), item.path.clone()))
        .collect()
}

#[derive(Clone)]
struct Route<'a> {
    target: &'a Collection,
    family: Family,
    wired: bool,
    role: &'a str,
    protocol: &'a str,
    uid: &'a str,
    info: ModelInfo,
    choice: ModelChoice,
    state: &'static str,
    may_query: bool,
    cid_mid: Option<(u32, u32)>,
}
impl Route<'_> {
    fn detail(&self) -> DeviceDetail {
        DeviceDetail {
            uid: self.uid.into(),
            vid_pid: self.choice.vid_pid.clone(),
            model: self.info.clone(),
            binding: self.state,
            link_mode: self.role.into(),
            cid_mid: self.cid_mid,
        }
    }

    fn path_key(&self) -> PathKey {
        (self.uid.into(), self.target.path.clone())
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint {
            uid: self.uid.into(),
            wired: self.wired,
            last_at: None,
            model_id: self.info.id.clone(),
            model_name: self.info.name.clone(),
        }
    }

    fn matches(&self, uid: Option<&str>, model: Option<&str>, wired: bool) -> bool {
        self.wired == wired
            && Some(self.uid) == uid
            && self.may_query
            && model == Some(self.info.id.as_str())
    }
}

fn collect_routes<'a>(
    registry: &'a Registry,
    scan: &'a [Collection],
    bindings: &Bindings,
    identity: &IdentityCache,
) -> Vec<Route<'a>> {
    let mut matched: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for item in scan {
        let Some(uid) = item.uid.as_deref() else {
            continue;
        };
        for rule in registry.rules(item.vid, item.pid) {
            if rule.caps.matches(item.caps) {
                matched.entry(uid).or_default().push((item, rule));
            }
        }
    }
    let mut routes = Vec::new();
    for (uid, hits) in matched {
        let [(target, rule)] = hits.as_slice() else {
            continue;
        };
        let target = *target;
        let rule = *rule;
        let Some(family) = rule.family else {
            continue;
        };
        // An unidentified matching interface of the same VID/PID also makes the hit ambiguous.
        if scan.iter().any(|other| {
            other.vid == target.vid
                && other.pid == target.pid
                && other.uid.is_none()
                && rule.caps.matches(other.caps)
        }) {
            continue;
        }
        let candidates: Vec<_> = rule
            .models
            .iter()
            .filter_map(|id| registry.model(id).cloned())
            .collect();
        if candidates.is_empty() {
            continue;
        }
        let confirmed = bindings.bindings.get(uid).and_then(|bound| {
            candidates
                .iter()
                .find(|candidate| candidate.id == bound.selected_model_id)
        });
        let unique = candidates
            .first()
            .filter(|_| candidates.len() == 1 && !rule.shared);
        let cid_mid = identity.get(&(uid.into(), target.path.clone())).copied();
        let device = (target.vid, target.pid);
        let detected = cid_mid.and_then(|(cid, mid)| registry.identify(family, cid, mid, device));
        let detected = detected.filter(|model| model.protocol == rule.protocol);
        let vid_pid = format!("{:04X}:{:04X}", target.vid, target.pid);
        let proven = confirmed
            .map(|value| (value.clone(), "bound"))
            .or_else(|| {
                detected
                    .as_ref()
                    .filter(|model| {
                        !model.calibrated || unique.is_some_and(|known| known.id == model.id)
                    })
                    .map(|model| (model.clone(), "cid_mid_resolved"))
            })
            .or_else(|| unique.map(|value| (value.clone(), "single_candidate")));
        let (info, state) = proven.unwrap_or_else(|| {
            (
                ModelInfo {
                    id: format!("unbound_{}", rule.protocol),
                    name: format!("{vid_pid}（待确认型号）"),
                    brand: String::new(),
                    protocol: rule.protocol.clone(),
                    tier: "catalog_only".into(),
                    calibrated: false,
                },
                "ambiguous_unbound",
            )
        });
        // Feature requests on shared Holtek receivers require affirmative binding.
        let may_query = !family.feature() || !rule.shared || confirmed.is_some();
        let recommended_model_id = confirmed
            .map(|v| v.id.clone())
            .or_else(|| {
                detected
                    .as_ref()
                    .filter(|item| candidates.iter().any(|m| m.id == item.id))
                    .map(|item| item.id.clone())
            })
            .or_else(|| unique.map(|v| v.id.clone()));
        let selected_model_id = confirmed.map(|v| v.id.clone());
        routes.push(Route {
            target,
            family,
            wired: rule.wired,
            role: &rule.role,
            protocol: &rule.protocol,
            uid,
            info,
            choice: ModelChoice {
                uid: uid.into(),
                vid_pid,
                candidates,
                selected_model_id,
                recommended_model_id,
                wired: rule.wired,
            },
            state,
            may_query,
            cid_mid,
        });
    }
    // Match the old selection order. A ready target outranks any pending confirmation.
    routes.sort_by_key(|row| {
        (
            !row.may_query,
            row.state != "bound",
            row.wired,
            row.target.vid,
            row.target.pid,
        )
    });
    routes
}

fn describe(registry: &Registry, scan: &[Collection], routes: &[Route<'_>]) -> Discovery {
    let ids: BTreeSet<_> = scan.iter().map(|item| (item.vid, item.pid)).collect();
    let mut pending: Vec<_> = ids
        .iter()
        .filter_map(|id| registry.pending.get(id).cloned())
        .collect();
    let mut unregistered = Vec::new();
    for &(vid, pid) in &ids {
        if registry.is_excluded(vid, pid) || registry.pending.contains_key(&(vid, pid)) {
            continue;
        }
        let mut rules = registry.rules(vid, pid).peekable();
        if rules.peek().is_none() {
            unregistered.push(format!("{vid:04X}:{pid:04X}"));
        } else {
            for rule in rules.filter(|rule| rule.family.is_none()) {
                if scan
                    .iter()
                    .any(|item| item.vid == vid && item.pid == pid && rule.caps.matches(item.caps))
                {
                    let model = rule.models.first().and_then(|id| registry.model(id));
                    pending.push(PendingDevice {
                        vid_pid: format!("{vid:04X}:{pid:04X}"),
                        brand: model.map_or_else(String::new, |model| model.brand.clone()),
                        name: model.map_or_else(
                            || format!("{vid:04X}:{pid:04X}"),
                            |model| model.name.clone(),
                        ),
                        protocol_family: rule.protocol.clone(),
                        link_role: rule.role.clone(),
                    });
                }
            }
        }
    }
    // Preserve distinct collections with identical public capabilities.
    // The local path is only used to skip repeated enumeration entries.
    let mut seen = BTreeSet::new();
    let mut descriptors: Vec<_> = scan
        .iter()
        .filter(|item| !registry.is_excluded(item.vid, item.pid))
        .filter(|item| seen.insert(&item.path))
        .map(|item| HidDescriptor {
            vendor_id: item.vid,
            product_id: item.pid,
            usage_page: item.caps.page,
            usage: item.caps.usage,
            interface_number: item.caps.interface,
            input_report_length: item.caps.input,
            output_report_length: item.caps.output,
            feature_report_length: item.caps.feature,
        })
        .collect();
    descriptors.sort_unstable();
    let endpoints = routes
        .iter()
        .filter(|route| route.may_query)
        .map(Route::endpoint)
        .collect();
    let choices = routes
        .iter()
        .filter(|route| route.choice.candidates.len() > 1 || route.state == "ambiguous_unbound")
        .map(|route| route.choice.clone())
        .collect();
    let first = routes.iter().find(|route| route.may_query);
    let mut holtek_pairs = Vec::new();
    for radio in routes
        .iter()
        .filter(|r| !r.wired && r.family == Family::Holtek && r.state == "bound")
    {
        for usb in routes.iter().filter(|r| {
            r.wired
                && r.family == Family::Holtek
                && r.info.id == radio.info.id
                && r.state == "single_candidate"
                && r.may_query
        }) {
            holtek_pairs.push((radio.uid.into(), usb.uid.into()));
        }
    }
    let preferred_uid = first.map(|route| route.uid.into());
    let status = if preferred_uid.is_some() {
        "ready"
    } else if routes.iter().any(|route| !route.may_query) {
        "model_confirmation_required"
    } else if !pending.is_empty() {
        "protocol_pending_capture"
    } else if scan.iter().any(|item| {
        registry
            .rules(item.vid, item.pid)
            .any(|rule| rule.family.is_some())
    }) {
        "interface_or_binding_unavailable"
    } else if !unregistered.is_empty() {
        "unregistered_ecosystem_device"
    } else {
        "receiver_absent"
    };
    Discovery {
        devices: device_set(registry, scan),
        endpoints,
        choices,
        pending,
        descriptors,
        unregistered,
        preferred_uid,
        identities: routes
            .iter()
            .filter_map(|r| r.cid_mid.map(|code| (r.path_key(), code)))
            .collect(),
        holtek_pairs,
        status,
    }
}

fn scan_devices(
    io: &mut impl Transport,
    identity: &mut IdentityCache,
) -> std::result::Result<Vec<Collection>, Fault> {
    if io.cancelled() {
        return Err(Fault::Cancelled);
    }
    let scan = io.enumerate().map_err(|_| {
        if io.cancelled() {
            Fault::Cancelled
        } else {
            Fault::Io
        }
    })?;
    identity.retain(|(uid, path), _| {
        scan.iter()
            .any(|item| item.uid.as_ref() == Some(uid) && &item.path == path)
    });
    Ok(scan)
}

pub(super) fn discover(
    io: &mut impl Transport,
    registry: &Registry,
    bindings: &Bindings,
    identity: &mut IdentityCache,
) -> std::result::Result<Discovery, Fault> {
    let scan = scan_devices(io, identity)?;
    Ok(describe(
        registry,
        &scan,
        &collect_routes(registry, &scan, bindings, identity),
    ))
}

#[derive(Clone)]
pub(crate) struct DeviceDetail {
    pub uid: String,
    pub vid_pid: String,
    pub model: ModelInfo,
    pub binding: &'static str,
    pub link_mode: String,
    pub cid_mid: Option<(u32, u32)>,
}

// Re-enumerate descriptors only. Never query the battery or CID/MID for an export.
pub(super) fn diagnostic(
    io: &mut impl Transport,
    registry: &Registry,
    bindings: &Bindings,
    profile: Option<&Profile>,
    last_uid: Option<&str>,
    previous: &Discovery,
) -> Result<(Discovery, Option<DeviceDetail>), Fault> {
    // Discard any cached identity whose UID and HID path no longer match.
    let mut identity = previous.identities.clone();
    let scan = scan_devices(io, &mut identity)?;
    let routes = collect_routes(registry, &scan, bindings, &identity);
    let discovery = describe(registry, &scan, &routes);
    let route = routes
        .iter()
        .filter(|r| profile.map_or(!r.may_query, |p| p.contains(r.uid)))
        .min_by_key(|r| (Some(r.uid) != last_uid, !r.wired));
    let detail = route.map(Route::detail);
    Ok((discovery, detail))
}

pub(super) struct Measurement {
    pub received: crate::estimate::Time,
    pub reading: Reading,
    pub model: ModelInfo,
    pub uid: String,
    pub vid: u16,
    pub pid: u16,
    pub link_mode: String,
    pub binding_state: &'static str,
    pub protocol: String,
    pub cid_mid: Option<(u32, u32)>,
    pub wired: bool,
}

#[derive(Clone)]
pub(crate) struct WiredFailure {
    pub device: DeviceDetail,
    pub outcome: &'static str,
    pub completed: crate::estimate::Time,
    pub elapsed: std::time::Duration,
    pub retry_started: crate::estimate::Time,
    pub retry_timer: std::time::Instant,
}

#[derive(Clone)]
pub(crate) struct FailedAttempt {
    pub device: DeviceDetail,
    pub packet_valid: bool,
}

pub(super) struct PollResult {
    pub failure: Option<FailedAttempt>,
    pub sleep_path: Option<Vec<u16>>,
    pub wired_failure: Option<WiredFailure>,
    pub status: &'static str,
    pub measurement: Option<Measurement>,
    pub discovery: Discovery,
}

fn verified<'a>(route: &Route, routes: &'a [Route]) -> Option<&'a Route<'a>> {
    routes.iter().find(|item| {
        item.uid == route.uid
            && item.wired == route.wired
            && item.family == route.family
            && item.target.path == route.target.path
            && item.may_query
    })
}

struct RejectedReading {
    status: &'static str,
    packet_valid: bool,
}

fn exchange(
    io: &mut impl Transport,
    route: &Route,
    registry: &Registry,
    bindings: &Bindings,
    identity: &mut IdentityCache,
) -> std::result::Result<std::result::Result<Measurement, RejectedReading>, Fault> {
    if io.cancelled() {
        return Err(Fault::Cancelled);
    }
    let reply = io.transact(route.target, route.family, route.wired);
    let received = chrono::Local::now().fixed_offset();
    if io.cancelled() {
        return Err(Fault::Cancelled);
    }
    let current = scan_devices(io, identity)?;
    let routes = collect_routes(registry, &current, bindings, identity);
    if verified(route, &routes).is_none() {
        return Err(Fault::Changed);
    }
    let bytes = reply?;
    let reading = match route.family.parse(&bytes, route.wired) {
        Ok(value) => value,
        Err(status) => {
            if status == "device_asleep" {
                identity.remove(&route.path_key());
            }
            // A recognized sleep reply or a bad percentage still has a valid
            // envelope. Nordic54 also validates payload length after its header.
            let packet_valid = matches!(status, "invalid_percent" | "device_asleep")
                || (route.family == Family::Nordic54
                    && status == "invalid_length"
                    && bytes.len() >= 8);
            return Ok(Err(RejectedReading {
                status,
                packet_valid,
            }));
        }
    };
    let key = route.path_key();
    if !route.wired
        && route.family.identity_request(false).is_some()
        && !identity.contains_key(&key)
    {
        if io.cancelled() {
            return Err(Fault::Cancelled);
        }
        if let Ok(code) = io.identify(route.target, route.family, false) {
            let scan = scan_devices(io, identity)?;
            let verification = collect_routes(registry, &scan, bindings, identity);
            if verified(route, &verification).is_none() {
                return Err(Fault::Changed);
            }
            identity.insert(key, code);
        }
    }
    if io.cancelled() {
        return Err(Fault::Cancelled);
    }
    let routes = collect_routes(registry, &current, bindings, identity);
    let resolved = verified(route, &routes).ok_or(Fault::Changed)?;
    Ok(Ok(Measurement {
        received,
        reading,
        model: resolved.info.clone(),
        uid: resolved.uid.into(),
        vid: resolved.target.vid,
        pid: resolved.target.pid,
        link_mode: resolved.role.into(),
        binding_state: resolved.state,
        protocol: resolved.protocol.into(),
        cid_mid: resolved.cid_mid,
        wired: resolved.wired,
    }))
}

pub(super) fn poll(
    io: &mut impl Transport,
    registry: &Registry,
    profile: Option<&Profile>,
    bindings: &Bindings,
    identity: &mut IdentityCache,
) -> PollResult {
    let timer = std::time::Instant::now();
    let mut scan = match scan_devices(io, identity) {
        Ok(scan) => scan,
        Err(fault) => {
            return PollResult {
                failure: None,
                wired_failure: None,
                status: if fault == Fault::Cancelled {
                    "cancelled"
                } else {
                    "enumeration_error"
                },
                measurement: None,
                sleep_path: None,
                discovery: Discovery::default(),
            };
        }
    };
    let routes = collect_routes(registry, &scan, bindings, identity);
    let discovery = describe(registry, &scan, &routes);
    let Some(profile) = profile else {
        return PollResult {
            failure: None,
            wired_failure: None,
            status: discovery.status,
            measurement: None,
            sleep_path: None,
            discovery,
        };
    };
    if discovery.holtek_preferred(profile).is_some() {
        return PollResult {
            failure: None,
            wired_failure: None,
            status: "prefer_wired",
            measurement: None,
            sleep_path: None,
            discovery,
        };
    }
    let wired = routes.iter().find(|r| {
        r.matches(
            profile.wired.as_deref(),
            profile.wired_model.as_deref(),
            true,
        )
    });
    let wireless = routes.iter().find(|r| {
        r.matches(
            profile.wireless.as_deref(),
            profile.wireless_model.as_deref(),
            false,
        )
    });
    let Some(route) = wired.or(wireless) else {
        let status = if routes.iter().any(|r| profile.contains(&r.uid)) {
            if routes
                .iter()
                .any(|r| profile.contains(&r.uid) && !r.may_query)
            {
                "model_confirmation_required"
            } else {
                "model_changed"
            }
        } else {
            discovery.missing_profile_status()
        };
        return PollResult {
            failure: None,
            wired_failure: None,
            status,
            measurement: None,
            sleep_path: None,
            discovery,
        };
    };
    let mut radio = (!route.wired).then(|| route.target.path.clone());
    let mut device = route.detail();
    let mut result = exchange(io, route, registry, bindings, identity);
    let mut wired_failure = None;
    if route.wired
        && let Err(fault) = &result
        && !matches!(fault, Fault::Busy | Fault::Cancelled)
        && profile.linked()
    {
        let completed = chrono::Local::now().fixed_offset();
        let elapsed = timer.elapsed();
        if let Ok(rescan) = scan_devices(io, identity) {
            scan = rescan;
            let routes = collect_routes(registry, &scan, bindings, identity);
            if let Some(fallback) = routes.iter().find(|r| {
                r.matches(
                    profile.wireless.as_deref(),
                    profile.wireless_model.as_deref(),
                    false,
                )
            }) {
                wired_failure = Some(WiredFailure {
                    device,
                    outcome: fault.name(),
                    completed,
                    elapsed,
                    retry_started: chrono::Local::now().fixed_offset(),
                    retry_timer: std::time::Instant::now(),
                });
                radio = Some(fallback.target.path.clone());
                device = fallback.detail();
                result = exchange(io, fallback, registry, bindings, identity);
            }
        }
    }
    let (status, packet_valid) = match &result {
        Ok(Ok(_)) => ("success", true),
        Ok(Err(error)) => (error.status, error.packet_valid),
        Err(error) => (error.name(), false),
    };
    let discovery = describe(
        registry,
        &scan,
        &collect_routes(registry, &scan, bindings, identity),
    );
    PollResult {
        failure: (!matches!(&result, Ok(Ok(_)))).then_some(FailedAttempt {
            device,
            packet_valid,
        }),
        sleep_path: radio.filter(|_| matches!(status, "timeout" | "device_asleep")),
        wired_failure,
        status,
        measurement: result.ok().and_then(|value| value.ok()),
        discovery,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Binding, codec::compx_frame};
    use super::*;
    use std::io;

    #[derive(Default)]
    struct Fake {
        devices: Vec<Collection>,
        calls: Vec<(u16, &'static str)>,
        code: Option<(u32, u32)>,
        cancelled: bool,
        fail_usb: bool,
        fail_radio: bool,
        reply: Option<Vec<u8>>,
    }
    impl Transport for Fake {
        fn cancelled(&self) -> bool {
            self.cancelled
        }
        fn enumerate(&mut self) -> io::Result<Vec<Collection>> {
            Ok(self.devices.clone())
        }
        fn transact(
            &mut self,
            target: &Collection,
            family: Family,
            wired: bool,
        ) -> Result<Vec<u8>, Fault> {
            self.calls.push((target.pid, "battery"));
            if (wired && self.fail_usb) || (!wired && self.fail_radio) {
                return Err(Fault::Timeout);
            }
            if let Some(reply) = &self.reply {
                return Ok(reply.clone());
            }
            Ok(match family {
                Family::Nordic52 => compx_frame(73, 3900, u8::from(wired)),
                Family::Nordic54 => {
                    let mut data = vec![0; 64];
                    data[0] = 8;
                    data[5..8].copy_from_slice(&[7, 1, 73]);
                    data
                }
                Family::Nearlink => {
                    let mut data = vec![0; 64];
                    data[0] = if wired { 4 } else { 5 };
                    data[3] = 0x1a;
                    data[8] = 73;
                    data
                }
                Family::Holtek => {
                    let mut data = vec![0; 64];
                    data[0] = 0x82;
                    data[8] = 73;
                    data[9] = 1;
                    data
                }
            })
        }
        fn identify(
            &mut self,
            target: &Collection,
            _: Family,
            _: bool,
        ) -> Result<(u32, u32), Fault> {
            self.calls.push((target.pid, "identity"));
            self.code.ok_or(Fault::Timeout)
        }
    }
    fn device(registry: &Registry, vid: u16, pid: u16, uid: &str) -> Collection {
        Collection {
            vid,
            pid,
            path: uid.encode_utf16().collect(),
            uid: Some(uid.into()),
            caps: registry
                .rules(vid, pid)
                .next()
                .map(|rule| rule.caps)
                .unwrap_or_default(),
        }
    }

    #[test]
    fn device_set_ignores_other_interfaces_but_detects_unbound_changes() {
        let registry = Registry::load().unwrap();
        let usb = device(&registry, 0x373b, 0x11e4, "usb");
        let receiver = device(&registry, 0x373b, 0x11d9, "radio");
        let other = device(&registry, 0xffff, 0xffff, "other");
        let original = device_set(&registry, &[usb.clone(), receiver.clone()]);
        assert_eq!(original.len(), 2);
        assert_eq!(
            original,
            device_set(&registry, &[other, receiver.clone(), usb.clone()])
        );
        assert_ne!(original, device_set(&registry, std::slice::from_ref(&usb)));
        let mut replacement = receiver;
        replacement.path.push(42);
        assert_ne!(original, device_set(&registry, &[usb, replacement]));
    }

    #[test]
    fn absent_f1_with_unregistered_receiver_keeps_scan_diagnostics_and_recovers() {
        let registry = Registry::load().unwrap();
        let mut other = device(&registry, 0x320f, 0x5088, "other");
        other.uid = None;
        let mut io = Fake {
            devices: vec![other, device(&registry, 0x373b, 0x11d9, "radio")],
            code: Some((1, 8)),
            ..Default::default()
        };
        let mut bindings = Bindings::default();
        let model = crate::input::F1_MODEL;
        bindings.bindings.insert(
            "radio".into(),
            Binding {
                selected_model_id: model.into(),
                include_legacy_v1_v01_v02: false,
            },
        );
        let profile = Profile {
            wired: Some("usb".into()),
            wireless: Some("radio".into()),
            wired_model: Some(model.into()),
            wireless_model: Some(model.into()),
            ..Default::default()
        };
        let mut identity = IdentityCache::new();
        let selected = Some(&profile);
        let first = poll(&mut io, &registry, selected, &bindings, &mut identity);
        assert_eq!(first.measurement.unwrap().uid, "radio");
        let mut radio = io.devices.pop().unwrap();
        io.calls.clear();

        let absent = poll(&mut io, &registry, selected, &bindings, &mut identity);
        assert_eq!(absent.status, "receiver_absent");
        assert!(absent.measurement.is_none() && absent.sleep_path.is_none());
        assert_eq!(absent.discovery.status, "unregistered_ecosystem_device");
        assert_eq!(absent.discovery.unregistered, ["320F:5088"]);
        let scan = poll(&mut io, &registry, None, &bindings, &mut identity);
        assert_eq!(scan.status, "unregistered_ecosystem_device");
        assert!(io.calls.is_empty());

        radio.path.push(42);
        io.devices.push(radio);
        let restored = poll(&mut io, &registry, selected, &bindings, &mut identity);
        assert_eq!(restored.status, "success");
        assert_eq!(restored.measurement.unwrap().uid, "radio");
        assert_eq!(restored.discovery.unregistered, ["320F:5088"]);
        assert_eq!(io.calls, [(0x11d9, "battery"), (0x11d9, "identity")]);
    }

    #[test]
    fn diagnostics_refresh_presence_without_battery_or_identity_requests() {
        let registry = Registry::load().unwrap();
        let wired = device(&registry, 0x373b, 0x11e4, "usb");
        let mut io = Fake {
            devices: vec![wired.clone()],
            ..Default::default()
        };
        let bindings = Bindings::default();
        let previous = discover(&mut io, &registry, &bindings, &mut IdentityCache::new()).unwrap();
        let profile = previous.endpoints[0].profile();
        io.devices = vec![device(&registry, 0x373b, 0x1147, "pending")];
        let (current, detail) = diagnostic(
            &mut io,
            &registry,
            &bindings,
            Some(&profile),
            Some("usb"),
            &previous,
        )
        .unwrap();
        assert!(detail.is_none());
        assert_eq!(current.status, "protocol_pending_capture");
        assert_eq!(current.missing_profile_status(), "protocol_pending_capture");
        assert_eq!(current.pending[0].vid_pid, "373B:1147");
        io.devices.push(wired);
        let (mixed, detail) = diagnostic(
            &mut io,
            &registry,
            &bindings,
            Some(&profile),
            Some("usb"),
            &current,
        )
        .unwrap();
        let detail = detail.unwrap();
        assert_eq!(mixed.pending.len(), 1);
        assert_eq!(mixed.descriptors.len(), 2);
        assert_eq!(detail.uid, "usb");
        assert_eq!(detail.binding, "single_candidate");
        assert_eq!(detail.model.id, crate::input::F1_MODEL);
        assert!(io.calls.is_empty());
    }

    #[test]
    fn first_use_can_discover_and_query_unique_wired_device_from_empty_history() {
        let registry = Registry::load().unwrap();
        let mut io = Fake {
            devices: vec![device(&registry, 0x373b, 0x11e4, "wired")],
            ..Fake::default()
        };
        let mut identity = IdentityCache::new();
        let bindings = Bindings::default();
        let discovery = discover(&mut io, &registry, &bindings, &mut identity).unwrap();
        let profile = discovery.endpoints[0].profile();
        assert!(io.calls.is_empty());
        let poll = poll(&mut io, &registry, Some(&profile), &bindings, &mut identity);
        let sample = poll.measurement.unwrap();
        assert_eq!(sample.model.id, crate::input::F1_MODEL);
        assert!(sample.model.calibrated);
        assert_eq!(sample.reading.percent, 73);
        assert_eq!(io.calls, [(0x11e4, "battery")]);
    }

    #[test]
    fn rejected_packets_report_validity_and_only_the_actual_attempt() {
        let registry = Registry::load().unwrap();
        let wired = device(&registry, 0x373b, 0x11e4, "usb");
        let mut io = Fake {
            devices: vec![wired.clone()],
            ..Default::default()
        };
        let mut identity = IdentityCache::new();
        let bindings = Bindings::default();
        let d = discover(&mut io, &registry, &bindings, &mut identity).unwrap();
        let p = d.endpoints[0].profile();
        for (reply, status, valid) in [
            (compx_frame(101, 3900, 1), "invalid_percent", true),
            (vec![8], "invalid_length", false),
        ] {
            io.reply = Some(reply);
            let result = poll(&mut io, &registry, Some(&p), &bindings, &mut identity);
            assert_eq!(result.status, status);
            let failure = result.failure.unwrap();
            assert_eq!(failure.device.uid, "usb");
            assert_eq!(failure.packet_valid, valid);
        }
        io.devices.clear();
        assert!(
            poll(&mut io, &registry, Some(&p), &bindings, &mut identity)
                .failure
                .is_none()
        );
        assert_eq!(io.calls.len(), 2);

        let other = device(&registry, 0x373b, 0x11e4, "same_specs");
        let d = describe(&registry, &[wired.clone(), wired, other], &[]);
        assert_eq!(d.descriptors.len(), 2);
        assert_eq!(d.descriptors[0], d.descriptors[1]);
    }

    #[test]
    fn shared_holtek_and_pending_devices_do_not_send_before_confirmation() {
        let registry = Registry::load().unwrap();
        let mut io = Fake {
            devices: vec![
                device(&registry, 0x373b, 0x1178, "radio"),
                device(&registry, 0x373b, 0x1147, "pending"),
            ],
            ..Fake::default()
        };
        let mut identity = IdentityCache::new();
        let mut bindings = Bindings::default();
        let discovery = discover(&mut io, &registry, &bindings, &mut identity).unwrap();
        assert_eq!(discovery.status, "model_confirmation_required");
        assert!(discovery.endpoints.is_empty());
        assert_eq!(discovery.choices[0].uid, "radio");
        assert_eq!(discovery.pending[0].vid_pid, "373B:1147");
        assert_eq!(discovery.descriptors.len(), 2);
        assert!(io.calls.is_empty());
        let model = registry.rules(0x373b, 0x1178).next().unwrap().models[0].clone();
        bindings.bindings.insert(
            "radio".into(),
            Binding {
                selected_model_id: model,
                include_legacy_v1_v01_v02: false,
            },
        );
        let discovery = discover(&mut io, &registry, &bindings, &mut identity).unwrap();
        let poll = poll(
            &mut io,
            &registry,
            Some(&discovery.endpoints[0].profile()),
            &bindings,
            &mut identity,
        );
        assert_eq!(poll.measurement.unwrap().reading.voltage(), None);
        assert_eq!(io.calls, [(0x1178, "battery")]);
    }

    #[test]
    fn cid_mid_community_tier_is_receiver_specific_and_can_only_recommend_a_calibrated_model() {
        let registry = Registry::load().unwrap();
        let bindings = Bindings::default();
        let mut io = Fake {
            devices: vec![device(&registry, 0x373b, 0x101b, "radio")],
            code: Some((2, 46)),
            ..Fake::default()
        };
        let mut identity = IdentityCache::new();
        let selected = discover(&mut io, &registry, &bindings, &mut identity)
            .unwrap()
            .endpoints[0]
            .profile();
        let result = poll(
            &mut io,
            &registry,
            Some(&selected),
            &bindings,
            &mut identity,
        );
        let sample = result.measurement.unwrap();
        let sent = io.calls.len();
        let (_, diag) = diagnostic(
            &mut io,
            &registry,
            &bindings,
            Some(&selected),
            Some("radio"),
            &result.discovery,
        )
        .unwrap();
        let diag = diag.unwrap();
        assert_eq!(diag.model.tier, "verified_community");
        assert_eq!(diag.binding, "cid_mid_resolved");
        io.devices[0].path = vec![42];
        let (_, different) = diagnostic(
            &mut io,
            &registry,
            &bindings,
            Some(&selected),
            Some("radio"),
            &result.discovery,
        )
        .unwrap();
        assert_ne!(different.unwrap().binding, "cid_mid_resolved");
        assert_eq!(io.calls.len(), sent);
        assert_eq!(sample.model.id, "compx_cid_2_46");
        assert_eq!(sample.model.tier, "verified_community");
        assert_eq!(sample.binding_state, "cid_mid_resolved");
        assert!(!sample.model.calibrated);
        assert_eq!(
            registry
                .identify(Family::Nordic52, 2, 46, (0x373b, 0x11d9))
                .unwrap()
                .tier,
            "catalog_only"
        );

        io.devices = vec![device(&registry, 0x373b, 0x11d9, "other")];
        io.code = Some((1, 8));
        let selected = discover(&mut io, &registry, &bindings, &mut identity)
            .unwrap()
            .endpoints[0]
            .profile();
        let result = poll(
            &mut io,
            &registry,
            Some(&selected),
            &bindings,
            &mut identity,
        );
        assert!(!result.measurement.unwrap().model.calibrated);
        assert_eq!(
            result.discovery.choices[0].recommended_model_id.as_deref(),
            Some(crate::input::F1_MODEL)
        );
    }

    #[test]
    fn matching_collection_ambiguity_and_cancellation_cannot_trigger_a_report() {
        let registry = Registry::load().unwrap();
        let bindings = Bindings::default();
        let wired = device(&registry, 0x373b, 0x11e4, "wired");
        let mut twin = wired.clone();
        twin.path.push(2);
        let mut io = Fake {
            devices: vec![wired, twin],
            ..Fake::default()
        };
        let mut identity = IdentityCache::new();
        assert_eq!(
            discover(&mut io, &registry, &bindings, &mut identity)
                .unwrap()
                .status,
            "interface_or_binding_unavailable"
        );
        assert!(io.calls.is_empty());
        io.cancelled = true;
        assert_eq!(
            poll(&mut io, &registry, None, &bindings, &mut identity).status,
            "cancelled"
        );
        assert!(io.calls.is_empty());
    }
    #[test]
    fn all_protocols_have_a_discoverable_read_only_route() {
        let registry = Registry::load().unwrap();
        for (pid, family) in [
            (0x11e4, "nordic52"),
            (0x1155, "nordic54"),
            (0x108b, "evision_nearlink"),
            (0x112d, "holtek_nano8k"),
        ] {
            let mut io = Fake {
                devices: vec![device(&registry, 0x373b, pid, "test")],
                ..Default::default()
            };
            let mut identity = IdentityCache::new();
            let bindings = Bindings::default();
            let d = discover(&mut io, &registry, &bindings, &mut identity).unwrap();
            assert_eq!(d.status, "ready", "{family}");
            assert!(io.calls.is_empty());
            let p = d.endpoints[0].profile();
            let m = poll(&mut io, &registry, Some(&p), &bindings, &mut identity)
                .measurement
                .unwrap();
            assert_eq!(m.protocol, family);
            assert_eq!(m.reading.percent, 73);
            assert_eq!(io.calls[0], (pid, "battery"));
        }
    }

    #[test]
    fn gui_poll_falls_back_once_and_does_not_use_unbound_receiver_for_link() {
        let registry = Registry::load().unwrap();
        let mut io = Fake {
            devices: vec![
                device(&registry, 0x373b, 0x11e4, "wired"),
                device(&registry, 0x373b, 0x11d9, "radio"),
            ],
            ..Default::default()
        };
        let mut identity = IdentityCache::new();
        let mut bindings = Bindings::default();
        let model = crate::input::F1_MODEL;
        bindings.bindings.insert(
            "radio".into(),
            Binding {
                selected_model_id: model.into(),
                include_legacy_v1_v01_v02: false,
            },
        );
        let p = Profile {
            wired: Some("wired".into()),
            wireless: Some("radio".into()),
            wired_model: Some(model.into()),
            wireless_model: Some(model.into()),
            ..Default::default()
        };
        let m = poll(&mut io, &registry, Some(&p), &bindings, &mut identity)
            .measurement
            .unwrap();
        assert_eq!(m.uid, "wired");
        assert_eq!(io.calls, [(0x11e4, "battery")]);
        io.calls.clear();
        io.fail_usb = true;
        let retry = poll(&mut io, &registry, Some(&p), &bindings, &mut identity);
        let first = retry.wired_failure.unwrap();
        assert_eq!(first.device.uid, "wired");
        assert_eq!(first.device.vid_pid, "373B:11E4");
        assert_eq!(first.device.model.id, model);
        assert!(retry.failure.is_none());
        assert_eq!(first.outcome, "timeout");
        let m = retry.measurement.unwrap();
        assert_eq!(m.uid, "radio");
        assert_eq!(io.calls.iter().filter(|c| c.1 == "battery").count(), 2);
        io.calls.clear();
        io.fail_radio = true;
        let both = poll(&mut io, &registry, Some(&p), &bindings, &mut identity);
        assert_eq!(both.status, "timeout");
        assert_eq!(both.wired_failure.unwrap().device.uid, "wired");
        let failure = both.failure.unwrap();
        assert_eq!(failure.device.uid, "radio");
        assert_eq!(failure.device.vid_pid, "373B:11D9");
        assert!(!failure.packet_valid);
        assert_eq!(both.sleep_path, Some(io.devices[1].path.clone()));
        io.calls.clear();
        bindings.bindings.clear();
        let usb = poll(&mut io, &registry, Some(&p), &bindings, &mut identity);
        assert_eq!(usb.status, "timeout");
        assert_eq!(usb.failure.unwrap().device.uid, "wired");
        assert!(usb.sleep_path.is_none());
        assert_eq!(io.calls, [(0x11e4, "battery")]);
    }
    #[test]
    fn holtek_prefers_one_free_usb_and_returns_to_bound_radio_without_cross_writes() {
        let registry = Registry::load().unwrap();
        let mut bindings = Bindings::default();
        bindings.bindings.insert(
            "radio".into(),
            Binding {
                selected_model_id: "atk_a9_pro".into(),
                include_legacy_v1_v01_v02: false,
            },
        );
        let mut identity = IdentityCache::new();
        let mut io = Fake {
            devices: vec![
                device(&registry, 0x373b, 0x1178, "radio"),
                device(&registry, 0x373b, 0x112d, "usb"),
            ],
            ..Default::default()
        };
        let d = discover(&mut io, &registry, &bindings, &mut identity).unwrap();
        let mut selected = d.endpoints.iter().find(|e| !e.wired).unwrap().profile();
        let preferred = poll(
            &mut io,
            &registry,
            Some(&selected),
            &bindings,
            &mut identity,
        );
        assert_eq!(preferred.status, "prefer_wired");
        assert_eq!(preferred.discovery.holtek_preferred(&selected), Some("usb"));
        assert!(io.calls.is_empty() && preferred.measurement.is_none());
        let usb = d.endpoints.iter().find(|e| e.wired).unwrap().profile();
        assert_eq!(
            poll(&mut io, &registry, Some(&usb), &bindings, &mut identity)
                .measurement
                .unwrap()
                .uid,
            "usb"
        );
        selected.linked_usb.push("usb".into());
        assert_eq!(d.holtek_preferred(&selected), None);
        selected.linked_usb.clear();
        io.devices.push(device(&registry, 0x373b, 0x112d, "usb2"));
        assert_eq!(
            poll(
                &mut io,
                &registry,
                Some(&selected),
                &bindings,
                &mut identity
            )
            .measurement
            .unwrap()
            .uid,
            "radio"
        );
        io.devices.truncate(1);
        assert_eq!(
            poll(&mut io, &registry, Some(&usb), &bindings, &mut identity).status,
            "receiver_absent"
        );
        assert_eq!(
            poll(
                &mut io,
                &registry,
                Some(&selected),
                &bindings,
                &mut identity
            )
            .measurement
            .unwrap()
            .uid,
            "radio"
        );
    }
}
