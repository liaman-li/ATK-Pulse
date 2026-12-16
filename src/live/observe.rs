// SPDX-License-Identifier: GPL-3.0-or-later
use std::{
    collections::BTreeMap,
    os::windows::io::OwnedHandle,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

pub(crate) use super::discovery::{
    DeviceDetail, Discovery, FailedAttempt, ModelChoice, WiredFailure,
};
pub(crate) use super::profiles::{Catalog, Endpoint, Profile};
use super::{Binding, Bindings, Meter, Poll, Registry, Session, Transport, discovery, win32};
use crate::{
    Result,
    estimate::Time,
    input::F1_MODEL,
    storage::{Record, Store},
    trend::Point,
};
use chrono::{Local, TimeDelta};

pub(crate) const F1_NAME: &str = "ATK F1 V2 Ultimate (8K)";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub profile: Option<String>,
    pub model_name: String,
    pub firmware_percent: Option<i32>,
    pub estimated_percent: Option<i32>,
    pub filtered_mv: Option<i32>,
    pub extrapolated_low: bool,
    pub recovered: bool,
    pub display_percent: Option<i32>,
    pub voltage_mv: Option<i32>,
    pub wired: Option<bool>,
    pub cycle_start: Option<Time>,
    pub cycle_minutes: Option<i64>,
    pub cycle_used: Option<i32>,
    pub last_read_at: Option<Time>,
    pub cached: bool,
    pub wireless_idle: bool,
    pub charge_held: bool,
    pub sag_pending: bool,
    pub tier: Option<String>,
    pub status: &'static str,
    pub query_id: String,
    pub query_mode: String,
    pub elapsed_ms: Option<u128>,
    pub fallback: Option<&'static str>,
}

impl Snapshot {
    pub(crate) fn pending(discovery: &Discovery) -> Self {
        // A pending device has no readings. Keep the selected mouse's session
        // intact for reconnection, but never present its cache as this device.
        Self {
            model_name: discovery
                .pending
                .first()
                .map_or_else(|| "待适配设备".into(), |device| device.name.clone()),
            status: "protocol_pending_capture",
            ..Self::default()
        }
    }

    pub fn sleeping(&self) -> bool {
        self.cached && self.wireless_idle && matches!(self.status, "timeout" | "device_asleep")
    }
}

#[derive(Clone)]
pub(crate) struct Observation {
    pub sleep_path: Option<Vec<u16>>,
    pub wired_failure: Option<WiredFailure>,
    pub failure: Option<FailedAttempt>,
    pub snapshot: Snapshot,
    pub point: Option<Point>,
    pub sample: Option<LiveSample>,
    pub discovery: Option<Discovery>,
}

fn snapshot(session: &Session, profile: &str, last_at: Option<Time>, result: &Poll) -> Snapshot {
    let cycle = session.cycle.as_ref();
    let current = session.latest;
    Snapshot {
        profile: Some(profile.into()),
        model_name: F1_NAME.into(),
        firmware_percent: session.firmware,
        estimated_percent: current.and_then(|r| r.2.estimated_percent),
        filtered_mv: current.and_then(|r| r.2.filtered_mv),
        extrapolated_low: current
            .and_then(|r| r.2.filtered_mv)
            .is_some_and(|v| v < 3722),
        recovered: false,
        display_percent: current.map(|r| r.0),
        voltage_mv: current.and_then(|r| r.1),
        wired: result.wired.filter(|_| result.reading.is_some()),
        cycle_start: cycle.map(|c| c.start),
        cycle_minutes: cycle
            .zip(last_at)
            .map(|(c, last)| (last - c.start).num_minutes().max(0)),
        cycle_used: cycle
            .zip(current)
            .map(|(c, r)| (c.start_percent() - r.0).max(0)),
        last_read_at: last_at,
        cached: result.reading.is_none(),
        wireless_idle: false,
        tier: None,
        sag_pending: current.is_some_and(|r| r.2.sag_pending),
        charge_held: current.is_some_and(|r| r.2.charge_held),
        status: result.outcome,
        ..Snapshot::default()
    }
}

#[derive(Clone, Copy)]
struct RawReading<'a> {
    at: Time,
    percent: i32,
    mv: Option<i32>,
    raw_mv: Option<i32>,
    model_id: &'a str,
    query_mode: &'a str,
    link_byte: Option<i32>,
    source: Option<(u32, u32)>,
}

impl<'a> RawReading<'a> {
    fn from_record(row: &'a Record) -> Self {
        Self {
            at: row.at,
            percent: row.firmware,
            mv: row.voltage,
            raw_mv: row.voltage_raw,
            model_id: &row.model_id,
            query_mode: &row.query_mode,
            link_byte: row.link_byte,
            source: Some(row.source),
        }
    }
    fn estimate(self, session: &mut Session, meter: Meter, recovered: bool) -> (Point, bool) {
        let (percent, restarted) =
            session.accept(self.at, self.percent, self.mv, self.link_byte, meter);
        let (_, _, estimate) = session.latest.unwrap();
        let point = Point {
            at: self.at,
            percent,
            mv: self.mv,
            source: self.source,
            firmware_percent: Some(self.percent),
            estimated_percent: estimate.estimated_percent,
            filtered_mv: estimate.filtered_mv,
            extrapolated_low: estimate.filtered_mv.is_some_and(|v| v < 3722),
            charge_held: estimate.charge_held,
            sag_pending: estimate.sag_pending,
            query_mode: self.query_mode.into(),
            fallback_reason: match meter {
                _ if estimate.estimated_percent.is_some() || estimate.charge_held => None,
                Meter::F1 if self.raw_mv.is_some() && self.mv.is_none() => Some("out_of_range"),
                Meter::F1 => Some("no_voltage"),
                Meter::Reported { .. } if self.model_id.starts_with("unbound_") => Some("unbound"),
                Meter::Reported { .. } => Some("uncalibrated"),
            },
            recovered,
        };
        (point, restarted)
    }
}

fn meter(profile: &Profile, calibrated: bool, wired: bool) -> Meter {
    if calibrated && profile.allows_f1_curve() {
        Meter::F1
    } else {
        Meter::Reported { wired }
    }
}

fn replay<'a>(
    rows: &'a [Record],
    profile: &Profile,
    session: &mut Session,
    mut emit: impl FnMut(&'a Record, Point, bool),
) {
    for row in rows {
        if row.legacy_f1 {
            if !profile.include_legacy {
                continue;
            }
        } else if !profile.matches_sample(&row.uid, &row.link_mode)
            || profile.model_for(&row.uid) != Some(&row.model_id)
        {
            continue;
        }
        let raw = RawReading::from_record(row);
        let wired = profile.wired.as_deref() == Some(row.uid.as_str());
        let (point, restarted) = raw.estimate(
            session,
            meter(profile, row.model_id == F1_MODEL, wired),
            row.recovered,
        );
        emit(row, point, restarted);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportScope {
    CurrentCycle,
    Profile,
}

pub(crate) fn export_rows<'a>(
    rows: &'a [Record],
    profile: &Profile,
    scope: ExportScope,
) -> Vec<(&'a Record, i32)> {
    let mut result = Vec::new();
    replay(rows, profile, &mut Session::new(), |row, p, restarted| {
        // Compute boundaries in the saved sequence. Live timestamps have
        // finer precision, and a successful reading might not have persisted.
        if restarted && scope == ExportScope::CurrentCycle {
            result.clear();
        }
        result.push((row, p.percent));
    });
    result
}

#[derive(Clone, Debug)]
pub(crate) struct LiveSample {
    pub at: Time,
    pub endpoint_uid: String,
    pub model_id: String,
    pub model_name: String,
    pub vid_pid: String,
    pub protocol_family: String,
    pub link_mode: String,
    pub firmware_pct: i32,
    pub voltage_raw: Option<i32>,
    pub voltage: Option<i32>,
    pub link_byte: i32,
    pub status_byte: Option<i32>,
    pub battery_source_mode: &'static str,
    pub tier: String,
    pub binding_state: &'static str,
    pub cid_mid: Option<(u32, u32)>,
}
impl LiveSample {
    pub fn voltage_validation(&self) -> &'static str {
        match (self.voltage_raw, self.voltage) {
            (_, Some(_)) => "candidate_in_range",
            (Some(_), None) => "candidate_out_of_range",
            _ if self.protocol_family == "nordic54" => "not_supported_on_link",
            _ if self.protocol_family == "evision_nearlink" => "not_supported_on_protocol",
            _ => "unknown",
        }
    }

    fn accept(
        m: discovery::Measurement,
        profile: &Profile,
        session: &mut Session,
    ) -> (Self, Point) {
        let r = m.reading;
        let raw = RawReading {
            at: m.received,
            percent: r.percent,
            mv: r.voltage(),
            raw_mv: r.voltage_raw,
            model_id: &m.model.id,
            query_mode: "",
            link_byte: Some(r.link_byte),
            source: env!("CARGO_PKG_VERSION_MAJOR")
                .parse()
                .ok()
                .zip(env!("CARGO_PKG_VERSION_MINOR").parse().ok()),
        };
        let source = meter(profile, m.model.calibrated, m.wired);
        let (point, _) = raw.estimate(session, source, false);
        let sample = Self {
            at: m.received,
            endpoint_uid: m.uid,
            model_id: m.model.id,
            model_name: m.model.name,
            vid_pid: format!("{:04X}:{:04X}", m.vid, m.pid),
            protocol_family: m.protocol,
            link_mode: m.link_mode,
            firmware_pct: r.percent,
            voltage_raw: r.voltage_raw,
            voltage: r.voltage(),
            link_byte: r.link_byte,
            status_byte: r.status_byte,
            battery_source_mode: match (source, r.voltage()) {
                (Meter::F1, Some(_)) => "voltage_lut_1pct",
                (Meter::F1, None) => "firmware_fallback_no_voltage",
                _ => "firmware_reported",
            },
            tier: m.model.tier,
            binding_state: m.binding_state,
            cid_mid: m.cid_mid,
        };
        (sample, point)
    }
}

fn model_bindings(bindings: &BTreeMap<String, String>) -> Bindings {
    Bindings {
        bindings: bindings
            .iter()
            .map(|(uid, id)| {
                (
                    uid.clone(),
                    Binding {
                        selected_model_id: id.clone(),
                        include_legacy_v1_v01_v02: false,
                    },
                )
            })
            .collect(),
    }
}

pub(crate) fn diagnostic_scan(
    bindings: &BTreeMap<String, String>,
    profile: Option<&Profile>,
    last_uid: Option<&str>,
    previous: &Discovery,
) -> Result<(Discovery, Option<discovery::DeviceDetail>)> {
    let registry = Registry::load()?;
    discovery::diagnostic(
        &mut win32::Win32::new(&registry, None),
        &registry,
        &model_bindings(bindings),
        profile,
        last_uid,
        previous,
    )
    .map_err(|_| "无法重新枚举 HID 设备，未生成诊断包".into())
}

pub(crate) struct Observer {
    store: Store,
    registry: Registry,
    profile: Profile,
    bindings: Bindings,

    identity: discovery::IdentityCache,
    devices: Option<discovery::DeviceSet>,
    session: Session,
    last_at: Option<Time>,
    model_name: String,
    tier: Option<String>,
    _exclusive: OwnedHandle,
}
impl Observer {
    pub fn open_unselected_store(data: &Path, store: Store) -> Result<Self> {
        if data != store.original() {
            return Err("档案来源不一致".into());
        }
        Ok(Self {
            store,
            registry: Registry::load()?,
            profile: Profile::default(),
            bindings: Bindings::default(),
            identity: Default::default(),
            devices: None,
            session: Session::new(),
            last_at: None,
            model_name: String::new(),
            tier: None,
            _exclusive: win32::prevent_parallel_instance()?,
        })
    }
    pub fn replace_bindings(&mut self, bindings: &BTreeMap<String, String>) {
        self.identity.clear();
        self.bindings = model_bindings(bindings);
    }
    pub fn devices_changed(&self, cancel: &AtomicBool) -> std::io::Result<bool> {
        let Some(previous) = &self.devices else {
            // An incomplete initial scan establishes no baseline. Let the
            // existing startup/retry schedule handle this case.
            return Ok(false);
        };
        let scan = win32::Win32::new(&self.registry, Some(cancel)).enumerate()?;
        Ok(*previous != discovery::device_set(&self.registry, &scan))
    }
    pub fn discover_with_cancel(&mut self, cancel: &AtomicBool) -> Result<Discovery> {
        let result = discovery::discover(
            &mut win32::Win32::new(&self.registry, Some(cancel)),
            &self.registry,
            &self.bindings,
            &mut self.identity,
        )
        .map_err(|fault| fault.name())?;
        self.devices = Some(result.devices.clone());
        Ok(result)
    }
    pub fn select(&mut self, profile: &Profile) -> Result<(Vec<Point>, Vec<String>)> {
        if profile.uid().is_empty()
            || profile.wireless.as_deref() == Some("")
            || profile.wired == profile.wireless
            || profile.wired.is_some() != profile.wired_model.is_some()
            || profile.wireless.is_some() != profile.wireless_model.is_some()
        {
            return Err("无效的设备档案。".into());
        }
        let Restored {
            session,
            points,
            device,
            warnings,
        } = restore_history(&self.store, profile)?;
        self.last_at = points.last().map(|p| p.at);
        let (model_id, pair) = device
            .as_ref()
            .map(|(id, pair)| (id.as_str(), *pair))
            .unwrap_or((profile.model_for(profile.uid()).unwrap(), None));
        let model = self.registry.model_for(model_id, pair);
        self.tier = model.as_ref().map(|m| m.tier.clone());
        self.model_name = model.map_or_else(|| "待确认型号".into(), |model| model.name);
        self.session = session;
        self.profile = profile.clone();
        Ok((points, warnings))
    }
    pub fn query_with_cancel(&mut self, cancel: &AtomicBool, query_id: &str) -> Observation {
        let result = discovery::poll(
            &mut win32::Win32::new(&self.registry, Some(cancel)).with_debug(&self.store, query_id),
            &self.registry,
            Some(&self.profile),
            &self.bindings,
            &mut self.identity,
        );
        // Use the first scan of the actual poll, not an additional HID scan.
        // An enumeration error must not turn into an apparent disconnect.
        if !result.discovery.status.is_empty() && !cancel.load(Ordering::Acquire) {
            self.devices = Some(result.discovery.devices.clone());
        }
        let mut poll = Poll {
            outcome: result.status,
            endpoint: None,
            wired: None,
            reading: None,
            wired_ready: false,
            wireless_ready: false,
            pending: vec![],
        };
        let mut sample = None;
        let mut point = None;
        if cancel.load(Ordering::Acquire) {
            poll.outcome = "cancelled";
        } else if let Some(m) = result.measurement {
            if self.profile.model_for(&m.uid) != Some(m.model.id.as_str()) {
                self.session = Session::new();
            }
            self.last_at = Some(m.received);
            self.model_name.clone_from(&m.model.name);
            self.tier = Some(m.model.tier.clone());
            poll.wired = Some(m.wired);
            poll.reading = Some(m.reading);
            let (live, current) = LiveSample::accept(m, &self.profile, &mut self.session);
            point = Some(current);
            sample = Some(live);
        }
        let snapshot = if poll.outcome == "protocol_pending_capture" {
            Snapshot::pending(&result.discovery)
        } else {
            let mut current = snapshot(&self.session, self.profile.uid(), self.last_at, &poll);
            current.model_name.clone_from(&self.model_name);
            current.tier.clone_from(&self.tier);
            current.wireless_idle = result.sleep_path.is_some();
            current
        };
        Observation {
            sleep_path: result.sleep_path,
            snapshot,
            point,
            sample,
            discovery: Some(result.discovery),
            wired_failure: result.wired_failure,
            failure: result.failure,
        }
    }
}

struct Restored {
    session: Session,
    points: Vec<Point>,
    device: Option<(String, Option<(u16, u16)>)>,
    warnings: Vec<String>,
}

// No current device or saved association. These points are for browsing only:
// they cannot create a profile, supply a live reading or enter another cycle.
pub(crate) fn legacy_history(rows: &[Record]) -> Vec<Point> {
    let mut calibrated = Session::new();
    let mut reported = Session::new();
    let mut points = std::collections::VecDeque::new();
    for row in rows
        .iter()
        .filter(|r| r.source_file != crate::storage::SAMPLES)
    {
        let (session, meter) = if row.legacy_f1 {
            (&mut calibrated, Meter::F1)
        } else {
            (&mut reported, Meter::Reported { wired: false })
        };
        let (point, _) = RawReading::from_record(row).estimate(session, meter, row.recovered);
        if points.len() == 50_000 {
            points.pop_front();
        }
        points.push_back(point);
    }
    points.into()
}

fn restore_history(store: &Store, profile: &Profile) -> Result<Restored> {
    let history = store.read_with_warnings();
    let mut session = Session::new();
    let mut points = std::collections::VecDeque::new();
    let mut last = None;
    replay(&history.rows, profile, &mut session, |row, point, _| {
        last = Some(row);
        if points.len() == 50_000 {
            points.pop_front();
        }
        points.push_back(point);
    });
    // Community verification may apply to only one of the receiver variants.
    let device = last.map(|r| (r.model_id.clone(), super::registry::id(&r.vid_pid).ok()));
    Ok(Restored {
        session,
        points: points.into(),
        device,
        warnings: history.warnings,
    })
}
pub(crate) fn demo_history() -> (Vec<Point>, [Observation; 4]) {
    let at = Local::now().fixed_offset() - TimeDelta::minutes(364);
    let mut session = Session::new();
    let history = [
        (0, 100, 4328, 1),
        (20, 96, 4270, 0),
        (90, 88, 4213, 0),
        (100, 86, 4182, 0),
        (354, 67, 4050, 0),
        (360, 65, 4045, 0),
    ]
    .into_iter()
    .map(|(minutes, firmware, mv, link)| {
        let at = at + TimeDelta::minutes(minutes);
        RawReading {
            at,
            percent: firmware,
            mv: Some(mv),
            raw_mv: Some(mv),
            model_id: F1_MODEL,
            query_mode: "auto",
            link_byte: Some(link),
            source: Some((0, 8)),
        }
        .estimate(&mut session, Meter::F1, false)
        .0
    })
    .collect::<Vec<_>>();
    let mut last = history.last().map(|p| p.at);
    let frames = [
        (0, Some(true), 4040, 65, "success"),
        (1, None, 4040, 65, "receiver_absent"),
        (2, Some(false), 4008, 65, "success"),
        (3, Some(true), 4031, 65, "success"),
    ]
    .map(|(seconds, wired, voltage, percent, status)| {
        let at = at + TimeDelta::minutes(363) + TimeDelta::seconds(seconds);
        let reading = wired.map(|mode| super::Reading {
            percent,
            voltage_raw: Some(voltage),
            link_byte: i32::from(mode),
            status_byte: None,
        });
        let point = reading.map(|r| {
            let mv = r.voltage();
            last = Some(at);
            RawReading {
                at,
                percent: r.percent,
                mv,
                raw_mv: r.voltage_raw,
                model_id: F1_MODEL,
                query_mode: "auto",
                link_byte: Some(r.link_byte),
                source: None,
            }
            .estimate(&mut session, Meter::F1, false)
            .0
        });
        let result = Poll {
            outcome: status,
            endpoint: None,
            wired,
            reading,
            wired_ready: wired == Some(true),
            wireless_ready: wired.is_some(),
            pending: Vec::new(),
        };
        Observation {
            sleep_path: None,
            failure: None,
            snapshot: Snapshot {
                tier: Some("verified_hw".into()),
                ..snapshot(&session, "demo-profile", last, &result)
            },
            sample: None,
            discovery: None,
            wired_failure: None,
            point,
        }
    });
    (history, frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cycle_export_uses_saved_rows_even_at_submillisecond_boundaries() -> Result<()> {
        use crate::storage::Capture;
        let root = crate::storage::tests::fixture()?;
        let old = root.join("old");
        fs::create_dir(&old)?;
        fs::write(
            old.join("battery_history.csv"),
            "timestamp_local,percent_reported,voltage_mv,model\n2026-01-01T08:00:00+08:00,35,3800,ATK\n",
        )?;
        let mut row = Store::new(old.clone(), None, None).read()?.remove(0);
        row.uid = "radio".into();
        row.battery_source_mode = "voltage_lut_1pct".into();
        let profile = Profile {
            wireless: Some("radio".into()),
            wireless_model: Some(F1_MODEL.into()),
            ..Default::default()
        };
        for fraction in ["276", "2762536"] {
            let dir = root.join(fraction);
            let store = Store::new(old.clone(), None, Some(dir.clone()));
            let start = Time::parse_from_rfc3339(&format!("2026-01-01T12:00:00.{fraction}+08:00"))?;
            for (n, id) in ["first", "second"].into_iter().enumerate() {
                row.query_id = id.into();
                row.at = start + TimeDelta::minutes(n as i64 * 5);
                store.append(&row, &Capture::default())?;
                let saved = store.read()?;
                let rows = export_rows(&saved, &profile, ExportScope::CurrentCycle);
                assert_eq!(rows.len(), n + 1);
                assert_eq!(rows[0].0.query_id, "first");
                let path = root.join(format!("cycle-{fraction}-{n}.csv"));
                crate::export::cycle_csv(&store, &path, &rows)?;
                let written = csv::Reader::from_path(&path)?
                    .records()
                    .collect::<csv::Result<Vec<_>>>()?;
                assert_eq!(written.len(), n + 1);
                assert_eq!(written[0].get(0), Some("2026-01-01T12:00:00.276+08:00"));
            }
            // A full reading rejected by storage cannot change a saved cycle.
            row.firmware = 100;
            row.voltage_raw = Some(4310);
            row.voltage = row.voltage_raw;
            row.query_id.clear();
            assert!(store.append(&row, &Capture::default()).is_err());
            let saved = store.read()?;
            assert_eq!(
                export_rows(&saved, &profile, ExportScope::CurrentCycle).len(),
                2
            );
            // The full reading and its predecessor now share the exact stored timestamp.
            row.query_id = "full".into();
            store.append(&row, &Capture::default())?;
            let reopened = Store::new(old.clone(), None, Some(dir));
            let saved = reopened.read()?;
            let rows = export_rows(&saved, &profile, ExportScope::CurrentCycle);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].0.query_id, "full");
            assert_eq!(rows[0].1, 100);
            assert_eq!(export_rows(&saved, &profile, ExportScope::Profile).len(), 3);
            row.firmware = 35;
            row.voltage_raw = Some(3800);
            row.voltage = row.voltage_raw;
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn reported_cycles_follow_peaks_only_on_the_same_endpoint() {
        let start = Time::parse_from_rfc3339("2026-01-01T08:00:00+08:00").unwrap();
        let radio = Meter::Reported { wired: false };
        let usb = Meter::Reported { wired: true };
        let run = |samples: &[(i64, i32, Meter)]| {
            let mut session = Session::new();
            for &(minute, percent, meter) in samples {
                session.accept(
                    start + TimeDelta::minutes(minute),
                    percent,
                    None,
                    Some(0),
                    meter,
                );
            }
            let cycle = session.cycle.unwrap();
            (
                (cycle.start - start).num_minutes(),
                (cycle.start_percent() - session.latest.unwrap().0).max(0),
            )
        };
        let sequence = |levels: &[i32], meter| {
            run(&levels
                .iter()
                .enumerate()
                .map(|(i, &v)| (i as i64 * 5, v, meter))
                .collect::<Vec<_>>())
        };
        assert_eq!(sequence(&[35, 65, 80, 75], radio), (10, 5));
        assert_eq!(sequence(&[35, 50, 50, 45], usb), (10, 5));
        assert_eq!(sequence(&[35, 49, 45], radio), (0, 0));
        assert_eq!(sequence(&[75, 70, 60], radio), (0, 15));
        assert_eq!(sequence(&[35, 65, 80, 75], Meter::F1), (0, 0));
        assert_eq!(run(&[(0, 35, radio), (5, 85, usb), (10, 84, usb)]), (0, 0));
        assert_eq!(
            run(&[(0, 35, radio), (5, 70, radio), (10, 80, usb)]),
            (5, 0)
        );
        assert_eq!(
            run(&[(0, 35, radio), (400, 70, radio), (640, 78, radio)]),
            (640, 0)
        );
        assert_eq!(
            run(&[(0, 35, radio), (5, 70, radio), (246, 78, radio)]),
            (5, 0)
        );
    }

    #[test]
    fn nearlink_pair_requires_confirmed_samples_in_registry_order() -> Result<()> {
        use crate::input::Link;
        let registry = Registry::load()?;
        let root = crate::storage::tests::fixture()?;
        let mut catalog = Catalog::default();
        for (uid, pid, wired) in [("usb", 0x108b, true), ("radio", 0x108c, false)] {
            let rule = registry.rules(0x373b, pid).next().unwrap();
            assert_eq!(rule.wired, wired);
            assert_eq!(rule.protocol, "evision_nearlink");
            assert_eq!(rule.models.len(), 1);
            let model = registry.model(&rule.models[0]).unwrap();
            catalog.endpoints.push(Endpoint {
                uid: uid.into(),
                wired,
                last_at: Some(Local::now().fixed_offset()),
                model_id: model.id.clone(),
                model_name: model.name.clone(),
            });
        }
        assert_eq!(catalog.profiles(&[]).len(), 2);
        let link = catalog.link(&[], "usb", "radio")?;
        assert_eq!(link.wired_model_id, "atk_x1_nearlink_wired");
        assert_eq!(link.wireless_model_id, "atk_x1_nearlink_dongle");
        let path = root.join("device_links.json");
        fs::write(&path, serde_json::to_vec(&[link.clone()])?)?;
        let imported = Link::read_all(&path)?;
        assert_eq!(imported, [link]);
        let profiles = Catalog::load(&root, &imported)?.profiles(&imported);
        assert_eq!(profiles.len(), 1);
        assert!(profiles[0].linked());
        assert_eq!(profiles, catalog.profiles(&imported));
        assert!(catalog.link(&imported, "usb", "radio").is_err());
        assert!(catalog.link(&[], "radio", "usb").is_err());
        let [usb, radio] = &mut catalog.endpoints[..] else {
            unreachable!()
        };
        std::mem::swap(&mut usb.model_id, &mut radio.model_id);
        assert!(catalog.link(&[], "usb", "radio").is_err());
        catalog.endpoints[0].model_id = imported[0].wired_model_id.clone();
        assert!(catalog.link(&[], "usb", "radio").is_err());
        catalog.endpoints[1].model_id = imported[0].wireless_model_id.clone();
        catalog.endpoints[0].last_at = None;
        assert!(catalog.link(&[], "usb", "radio").is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn mixed_import_uses_firmware_for_live_history_and_cycle_export() -> Result<()> {
        use crate::input::Link;
        let root = crate::storage::tests::fixture()?;
        let links = root.join("device_links.json");
        fs::write(
            &links,
            r#"[{"wired_uid":"usb","wireless_uid":"radio","wired_model_id":"atk_f1_v2_ultimate","wireless_model_id":"compx_cid_2_46"}]"#,
        )?;
        fs::write(
            root.join("battery_samples.v2.csv"),
            concat!(
                "schema_version,query_id,timestamp_local,device_uid,model_id,link_mode,percent_reported,packet_valid,percent_valid,voltage_raw,link_byte,query_mode\n",
                "2,a,2026-01-01T08:00:00+08:00,radio,compx_cid_2_46,wireless_dongle,40,1,1,3880,0,auto\n",
                "2,b,2026-01-01T08:05:00+08:00,usb,atk_f1_v2_ultimate,wired_usb,65,1,1,3960,1,manual\n",
                "2,c,2026-01-01T08:10:00+08:00,usb,atk_f1_v2_ultimate,wired_usb,80,1,1,4030,1,auto\n",
                "2,d,2026-01-01T08:15:00+08:00,radio,compx_cid_2_46,wireless_dongle,75,1,1,3960,0,\n",
            ),
        )?;
        let store = Store::new(root.clone(), None, None);
        let imported = Link::read_all(&links)?;
        let catalog = Catalog::load(&root, &imported)?;
        assert!(catalog.link(&[], "usb", "radio").is_err());
        let profile = catalog.profiles(&imported).remove(0);
        assert!(profile.linked());
        let restored = restore_history(&store, &profile)?;
        let rows = store.read()?;
        let registry = Registry::load()?;
        let mut session = Session::new();
        assert_eq!(restored.points.len(), 4);
        assert_eq!(restored.points[0].query_mode, "auto");
        assert_eq!(restored.points[1].query_mode, "manual");
        assert!(restored.points[3].query_mode.is_empty());
        for (row, history) in rows.iter().zip(&restored.points) {
            let wired = row.link_mode == "wired_usb";
            let measurement = discovery::Measurement {
                received: row.at,
                reading: crate::live::codec::Reading {
                    percent: row.firmware,
                    voltage_raw: row.voltage_raw,
                    link_byte: row.link_byte.unwrap(),
                    status_byte: None,
                },
                model: registry.model_for(&row.model_id, None).unwrap(),
                uid: row.uid.clone(),
                vid: 0x373b,
                pid: if wired { 0x11e4 } else { 0x101b },
                link_mode: row.link_mode.clone(),
                binding_state: "bound",
                protocol: "nordic52".into(),
                cid_mid: None,
                wired,
            };
            let (sample, live) = LiveSample::accept(measurement, &profile, &mut session);
            assert_eq!(sample.battery_source_mode, "firmware_reported");
            for point in [&live, history] {
                assert_eq!(point.percent, row.firmware);
                assert_eq!(point.fallback_reason, Some("uncalibrated"));
                assert_eq!(point.mv, row.voltage_raw);
                assert_eq!(point.estimated_percent, None);
                assert_eq!(point.filtered_mv, None);
                assert!(!point.charge_held);
            }
        }
        assert_eq!(session.cycle.unwrap().start, rows[2].at);
        assert_eq!(restored.session.cycle.unwrap().start, rows[2].at);
        let cycle = export_rows(&rows, &profile, ExportScope::CurrentCycle);
        assert_eq!(cycle.iter().map(|(_, p)| *p).collect::<Vec<_>>(), [80, 75]);
        let usb = catalog
            .profiles(&[])
            .into_iter()
            .find(|p| p.uid() == "usb")
            .unwrap();
        assert_eq!(
            restore_history(&store, &usb)?.points[0].estimated_percent,
            Some(56)
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn restored_firmware_history_and_csv_share_the_same_peak() -> Result<()> {
        let root = crate::storage::tests::fixture()?;
        fs::write(
            root.join("battery_samples.v2.csv"),
            concat!(
                "schema_version,query_id,timestamp_local,device_uid,model_id,link_mode,percent_reported,packet_valid,percent_valid\n",
                "2,a,2026-01-01T08:00:00+08:00,radio,compx_cid_2_46,wireless_dongle,35,1,1\n",
                "2,b,2026-01-01T08:05:00+08:00,radio,compx_cid_2_46,wireless_dongle,65,1,1\n",
                "2,c,2026-01-01T08:10:00+08:00,radio,compx_cid_2_46,wireless_dongle,80,1,1\n",
                "2,d,2026-01-01T08:15:00+08:00,radio,compx_cid_2_46,wireless_dongle,75,1,1\n",
            ),
        )?;
        let store = Store::new(root.clone(), None, None);
        let profile = Profile {
            wireless: Some("radio".into()),
            wireless_model: Some("compx_cid_2_46".into()),
            ..Default::default()
        };
        let saved = store.read()?;
        let restored = restore_history(&store, &profile)?;
        let cycle = restored.session.cycle.unwrap();
        assert_eq!(cycle.start, saved[2].at);
        assert_eq!(cycle.start_percent(), 80);
        let rows = export_rows(&saved, &profile, ExportScope::CurrentCycle);
        assert_eq!(
            rows.iter()
                .map(|(r, p)| (r.query_id.as_str(), *p))
                .collect::<Vec<_>>(),
            [("c", 80), ("d", 75)]
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn restored_community_tier_tracks_the_physical_receiver() -> Result<()> {
        let root = crate::storage::tests::fixture()?;
        fs::write(
            root.join("battery_samples.v2.csv"),
            concat!(
                "schema_version,query_id,timestamp_local,device_uid,model_id,link_mode,percent_reported,packet_valid,percent_valid,vid_pid\n",
                "2,r,2026-12-11T10:25:00+08:00,radio,compx_cid_2_46,wireless_dongle,73,1,1,373B:101B\n"
            ),
        )?;
        let profile = Profile {
            wireless: Some("radio".into()),
            wireless_model: Some("compx_cid_2_46".into()),
            ..Default::default()
        };
        let restored = restore_history(&Store::new(root.clone(), None, None), &profile)?;
        let (id, pair) = restored.device.unwrap();
        assert_eq!(
            Registry::load()?.model_for(&id, pair).unwrap().tier,
            "verified_community"
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn reads_only_the_linked_pair_and_preserves_its_cycle() -> Result<()> {
        use crate::{
            input::Link,
            trend::{self, Metric, Period},
        };
        let data = std::env::temp_dir().join(format!("atk-linked-history-{}", std::process::id()));
        fs::create_dir(&data)?;
        let csv = data.join("battery_samples.v2.csv");
        let isolated = data.with_extension("records");
        let original = Store::new(data.clone(), None, None);
        let store = Store::new(data.clone(), None, Some(isolated.clone()));
        let links = data.join("device_links.json");
        // Include a shared-receiver sample for a different model and a second unit of the same model.
        let rows = concat!(
            "schema_version,query_id,timestamp_local,device_uid,model_id,link_mode,percent_reported,packet_valid,percent_valid,voltage_raw,link_byte,app_version\n",
            "2,r,2026-12-11T10:27:00+08:00,usb,atk_f1_v2_ultimate,wired_usb,98,1,1,4281,1,0.8.8\n",
            "2,a,2026-12-11T10:23:00+08:00,usb,atk_f1_v2_ultimate,wired_usb,100,1,1,4322,1,V0.8.8\n",
            "2,b,2026-12-11T10:24:00+08:00,radio,other_mouse,wireless_dongle,71,1,1,3650,0,V0.8.8\n",
            "2,c,2026-12-11T10:25:00+08:00,radio,atk_f1_v2_ultimate,wireless_dongle,99,1,1,4290,0,0.8.6\n",
            "2,d,2026-12-11T10:26:00+08:00,second-unit,atk_f1_v2_ultimate,wired_usb,80,1,1,3970,1,V0.8.8\n",
            "2,e,2026-12-11T10:26:30+08:00,usb,atk_f1_v2_ultimate,wired_usb,91,0,1,4000,1,V0.8.8\n",
        );
        let pair = r#"[{"wired_uid":"usb","wireless_uid":"radio","wired_model_id":"atk_f1_v2_ultimate","wireless_model_id":"atk_f1_v2_ultimate"}]"#;
        let checked = (|| -> Result<()> {
            fs::write(&csv, rows)?;
            fs::write(&links, pair)?;
            let imported = Link::read_all(&links)?;
            let catalog = Catalog::load(&data, &imported)?;
            let profiles = catalog.profiles(&imported);
            assert_eq!(profiles.len(), 2);
            assert_eq!(profiles[0].uid(), "usb");
            assert!(profiles[0].linked());
            let Restored {
                session,
                points: history,
                ..
            } = restore_history(&original, &profiles[0])?;
            let cycle = session.cycle.unwrap();
            assert_eq!(history.len(), 3);
            assert_eq!(cycle.start, history[0].at);
            let now = history[2].at;
            let trend = trend::plot(
                &history,
                Period::Cycle,
                Metric::Voltage,
                now,
                Some(cycle.start),
            );
            assert!(trend.gaps.is_empty());
            assert_eq!(trend.segments.len(), 1);
            assert_eq!(
                trend.segments[0]
                    .iter()
                    .map(|&(_, mv)| mv)
                    .collect::<Vec<_>>(),
                [4322, 4290, 4281]
            );
            let trend = trend::plot(
                &history,
                Period::Cycle,
                Metric::Percent,
                now,
                Some(cycle.start),
            );
            assert_eq!(trend.segments.len(), 1);
            assert_eq!(trend.segments[0][0].1, 100);
            assert_eq!(trend.segments[0][2].1, session.latest.unwrap().0);

            let single = catalog.profiles(&[]);
            assert_eq!(single.len(), 3);
            assert!(single.iter().all(|profile| !profile.linked()));
            let wired = single
                .iter()
                .find(|profile| profile.uid() == "usb")
                .unwrap();
            let wireless = single
                .iter()
                .find(|profile| profile.uid() == "radio")
                .unwrap();
            let input = original.read()?;
            for (uid, after, voltage, firmware) in [("radio", 1, 4210, 90), ("usb", 2, 4180, 88)] {
                let mut row = input
                    .iter()
                    .find(|row| row.uid == uid && row.model_id == F1_MODEL)
                    .unwrap()
                    .clone();
                row.at = now + TimeDelta::minutes(after);
                row.firmware = firmware;
                row.voltage = Some(voltage);
                row.voltage_raw = Some(voltage);
                row.query_id = format!("reopened-{uid}");
                store.append(&row, &crate::storage::Capture::default())?;
            }
            let reopened = Catalog::load_store(&store, &imported)?;
            assert_eq!(reopened.profiles(&imported), profiles);
            let combined = store.read()?;
            let exported = export_rows(&combined, &profiles[0], ExportScope::CurrentCycle);
            assert_eq!(exported.len(), 5);
            assert_eq!(exported[0].1, 100);
            let mv = |profile| -> Result<Vec<Option<i32>>> {
                Ok(restore_history(&store, profile)?
                    .points
                    .into_iter()
                    .map(|p| p.mv)
                    .collect())
            };
            assert_eq!(mv(wired)?, [Some(4322), Some(4281), Some(4180)]);
            assert_eq!(mv(wireless)?, [Some(4290), Some(4210)]);
            assert_eq!(
                mv(&profiles[0])?,
                [Some(4322), Some(4290), Some(4281), Some(4210), Some(4180)]
            );
            assert_eq!(mv(wired)?, [Some(4322), Some(4281), Some(4180)]);
            assert_eq!(catalog.link(&[], "usb", "radio")?, imported[0]);
            assert!(catalog.link(&imported, "second-unit", "radio").is_err());
            assert!(catalog.link(&[], "radio", "usb").is_err());
            assert!(catalog.link(&[], "usb", "unknown").is_err());

            assert_eq!(fs::read_to_string(&csv)?, rows);
            assert_eq!(fs::read_to_string(&links)?, pair);

            let legacy = rows.replace(
                "atk_f1_v2_ultimate,wireless_dongle,99",
                "atk_f1_v2_ultimate,,99",
            );
            fs::write(&csv, &legacy)?;
            let reloaded = Catalog::load(&data, &[])?;
            assert!(reloaded.profiles(&[]).iter().any(|p| p == wireless));
            assert_eq!(restore_history(&original, wireless)?.points.len(), 1);
            assert_eq!(fs::read_to_string(&csv)?, legacy);

            let refitted = format!(
                "{legacy}2,z,2026-12-11T10:28:00+08:00,radio,other_mouse,wireless_dongle,71,1,1,3650,0,V0.8.8\n"
            );
            fs::write(&csv, &refitted)?;
            let catalog = Catalog::load(&data, &imported)?;
            assert!(
                catalog
                    .profiles(&imported)
                    .iter()
                    .all(|p| !p.linked() && p.uid() != "radio")
            );
            assert_eq!(fs::read_to_string(&csv)?, refitted);
            Ok(())
        })();
        for file in [csv, links] {
            if file.exists() {
                fs::remove_file(file)?;
            }
        }
        if isolated.exists() {
            let samples = isolated.join(crate::storage::SAMPLES);
            if samples.exists() {
                fs::remove_file(samples)?;
            }
            fs::remove_dir(isolated)?;
        }
        fs::remove_dir(data)?;
        checked
    }

    #[test]
    fn uncalibrated_voltage_never_triggers_f1_estimate() {
        let mut session = Session::new();
        let raw = RawReading {
            at: Local::now().fixed_offset(),
            percent: 88,
            mv: Some(3900),
            raw_mv: Some(3900),
            model_id: "another_model",
            query_mode: "manual",
            link_byte: Some(0),
            source: None,
        };
        let (point, _) = raw.estimate(&mut session, Meter::Reported { wired: false }, true);
        assert_eq!(point.percent, 88);
        assert_eq!(point.estimated_percent, None);
        assert_eq!(point.mv, Some(3900));
        assert_eq!(point.filtered_mv, None);
        assert!(point.recovered);
        assert_eq!(point.query_mode, "manual");
        assert_eq!(point.fallback_reason, Some("uncalibrated"));
        let unbound = RawReading {
            model_id: "unbound_nordic52",
            ..raw
        };
        let (point, _) = unbound.estimate(&mut session, Meter::Reported { wired: false }, false);
        assert_eq!(point.fallback_reason, Some("unbound"));
        for (raw_mv, reason) in [(None, "no_voltage"), (Some(7000), "out_of_range")] {
            let f1 = RawReading {
                model_id: F1_MODEL,
                raw_mv,
                mv: None,
                ..raw
            };
            let (point, _) = f1.estimate(&mut Session::new(), Meter::F1, false);
            assert_eq!(point.fallback_reason, Some(reason));
        }
    }

    #[test]
    fn display_snapshot_remains_one_profile_during_handover() {
        let (_, observations) = demo_history();
        let frames = observations.map(|row| row.snapshot);
        assert_eq!(
            frames.each_ref().map(|f| f.wired),
            [Some(true), None, Some(false), Some(true)]
        );
        assert!(
            frames
                .iter()
                .all(|f| f.profile == frames[0].profile && f.cycle_start == frames[0].cycle_start)
        );
        assert_eq!(frames[1].last_read_at, frames[0].last_read_at);
        assert_eq!(frames[1].cycle_minutes, frames[0].cycle_minutes);
        assert_eq!(frames[1].display_percent, frames[0].display_percent);
        assert_eq!(frames[1].voltage_mv, frames[0].voltage_mv);
        assert!(frames[1].cached);
        assert_eq!(frames[2].voltage_mv, Some(4008));
        assert!(!frames[3].cached);
        assert_eq!(frames[3].cycle_minutes, Some(363));
        assert!(frames[3].cycle_used.unwrap() > 0);
    }
}
