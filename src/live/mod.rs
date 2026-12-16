// SPDX-License-Identifier: GPL-3.0-or-later
mod codec;
mod discovery;
pub(crate) mod observe;
mod profiles;
mod registry;
mod win32;

use crate::{
    Result,
    estimate::{Cycle, Estimate, Estimator, Time},
    input::{self, Binding, F1_MODEL as MODEL, Link},
};
use chrono::{Local, SecondsFormat};
use codec::{Family, Reading};
use registry::Caps;
pub(crate) use registry::Registry;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs::File,
    io::{self, BufWriter, Write},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

const HELP: &str = "atk-pulse-hid --samples V2.csv --links device_links.json --bindings device_bindings.json [--endpoint UID] [--seconds 1..180] [--interval-ms 1000..10000]\nNative HID validation for a confirmed F1 V2 Ultimate pair. JSON Lines are sent to stdout. History and bindings are read-only.";

#[derive(Clone, Debug)]
struct Collection {
    vid: u16,
    pid: u16,
    path: Vec<u16>,
    uid: Option<String>,
    caps: Caps,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Open,
    Write,
    Read,
    Timeout,
    Io,
    Busy,
    Changed,
    Cancelled,
}
impl Fault {
    fn name(self) -> &'static str {
        match self {
            Self::Open => "open_error",
            Self::Write => "write_error",
            Self::Read => "read_error",
            Self::Timeout => "timeout",
            Self::Io => "io_error",
            Self::Busy => "device_busy",
            Self::Changed => "device_changed",
            Self::Cancelled => "cancelled",
        }
    }
}
trait Transport {
    fn cancelled(&self) -> bool {
        false
    }
    fn identify(
        &mut self,
        _target: &Collection,
        _family: Family,
        _wired: bool,
    ) -> std::result::Result<(u32, u32), Fault> {
        Err(Fault::Io)
    }
    fn enumerate(&mut self) -> io::Result<Vec<Collection>>;
    fn transact(
        &mut self,
        target: &Collection,
        family: Family,
        wired: bool,
    ) -> std::result::Result<Vec<u8>, Fault>;
}
#[derive(Clone, Deserialize, Default)]
struct Bindings {
    bindings: BTreeMap<String, Binding>,
}

fn eligible<'a>(
    registry: &Registry,
    expected: Option<&str>,
    bindings: &Bindings,
    scan: &'a [Collection],
    wired: bool,
) -> Option<(&'a Collection, Family)> {
    let expected = expected?;
    let mut hits = scan
        .iter()
        .flat_map(|item| {
            registry
                .rules(item.vid, item.pid)
                .filter(move |rule| rule.wired == wired && rule.caps.matches(item.caps))
                .map(move |rule| (item, rule))
        })
        .filter(|(item, rule)| {
            item.uid.as_deref() == Some(expected) && rule.models.iter().any(|id| id == MODEL)
        });
    let (target, rule) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    // An ambiguous collection for this receiver must never be opened for communication.
    if scan
        .iter()
        .filter(|item| {
            item.vid == target.vid
                && item.pid == target.pid
                && rule.caps.matches(item.caps)
                && item.uid.as_deref().is_none_or(|uid| uid == expected)
        })
        .count()
        != 1
    {
        return None;
    }
    let binding = bindings.bindings.get(expected);
    if binding.is_some_and(|b| b.selected_model_id != MODEL) || (rule.shared && binding.is_none()) {
        return None;
    }
    Some((target, rule.family?))
}

fn once(
    io: &mut impl Transport,
    registry: &Registry,
    expected: Option<&str>,
    bindings: &Bindings,
    target: &Collection,
    family: Family,
    wired: bool,
) -> std::result::Result<std::result::Result<Reading, &'static str>, Fault> {
    let response = io.transact(target, family, wired);
    let present = io.enumerate().map_err(|_| Fault::Io)?;
    if !eligible(registry, expected, bindings, &present, wired)
        .is_some_and(|(item, kind)| item.path == target.path && kind == family)
    {
        return Err(Fault::Changed);
    }
    response.map(|frame| family.parse(&frame, wired))
}

#[derive(Serialize)]
struct Pending {
    vid_pid: String,
    name: String,
}

struct Poll {
    outcome: &'static str,
    endpoint: Option<String>,
    wired: Option<bool>,
    reading: Option<Reading>,
    wired_ready: bool,
    wireless_ready: bool,
    pending: Vec<Pending>,
}

fn poll(io: &mut impl Transport, registry: &Registry, link: &Link, bindings: &Bindings) -> Poll {
    poll_targets(
        io,
        registry,
        Some(link.endpoint(true)),
        Some(link.endpoint(false)),
        bindings,
    )
}

fn poll_targets(
    io: &mut impl Transport,
    registry: &Registry,
    wired_uid: Option<&str>,
    wireless_uid: Option<&str>,
    bindings: &Bindings,
) -> Poll {
    let mut result = Poll {
        outcome: "enumeration_error",
        endpoint: None,
        wired: None,
        reading: None,
        wired_ready: false,
        wireless_ready: false,
        pending: Vec::new(),
    };
    let Ok(scan) = io.enumerate() else {
        return result;
    };
    result.pending = scan
        .iter()
        .map(|item| (item.vid, item.pid))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|(vid, pid)| {
            registry.pending.get(&(vid, pid)).map(|pending| Pending {
                vid_pid: pending.vid_pid.clone(),
                name: pending.name.clone(),
            })
        })
        .collect();
    let usb = eligible(registry, wired_uid, bindings, &scan, true);
    let radio = eligible(registry, wireless_uid, bindings, &scan, false);
    result.wired_ready = usb.is_some();
    result.wireless_ready = radio.is_some();
    let (target, family, wired) = if let Some((item, family)) = usb {
        (item, family, true)
    } else if let Some((item, family)) = radio {
        (item, family, false)
    } else {
        result.outcome = if scan.iter().any(|c| {
            c.uid.is_some() && (c.uid.as_deref() == wired_uid || c.uid.as_deref() == wireless_uid)
        }) {
            "interface_or_binding_unavailable"
        } else if !result.pending.is_empty() {
            "protocol_pending_capture"
        } else {
            "receiver_absent"
        };
        return result;
    };
    let expected = if wired { wired_uid } else { wireless_uid };
    let mut outcome = once(io, registry, expected, bindings, target, family, wired);
    result.endpoint.clone_from(&target.uid);
    result.wired = Some(wired);
    if wired
        && outcome.as_ref().is_err_and(|fault| *fault != Fault::Busy)
        && let Ok(next) = io.enumerate()
        && let Some((wireless, family)) = eligible(registry, wireless_uid, bindings, &next, false)
    {
        outcome = once(
            io,
            registry,
            wireless_uid,
            bindings,
            wireless,
            family,
            false,
        );
        result.endpoint.clone_from(&wireless.uid);
        result.wired = Some(false);
        result.wireless_ready = true;
    }
    match outcome {
        Ok(Ok(reading)) => {
            result.outcome = "success";
            result.reading = Some(reading);
        }
        Ok(Err(reason)) => result.outcome = reason,
        Err(fault) => result.outcome = fault.name(),
    }
    result
}

#[derive(Default)]
struct Args {
    samples: Option<PathBuf>,
    links: Option<PathBuf>,
    bindings: Option<PathBuf>,
    endpoint: Option<String>,
    seconds: Option<u64>,
    interval_ms: Option<u64>,
}
fn args() -> Result<Option<Args>> {
    let mut input = env::args_os().skip(1);
    let mut args = Args::default();
    fn text(value: OsString) -> Result<String> {
        value
            .into_string()
            .map_err(|_| "Invalid Unicode argument".into())
    }
    while let Some(flag) = input.next() {
        let flag = text(flag)?;
        if matches!(flag.as_str(), "-h" | "--help") {
            return Ok(None);
        }
        let value = input
            .next()
            .ok_or_else(|| format!("Missing value for {flag}"))?;
        match flag.as_str() {
            "--samples" if args.samples.is_none() => args.samples = Some(value.into()),
            "--links" if args.links.is_none() => args.links = Some(value.into()),
            "--bindings" if args.bindings.is_none() => args.bindings = Some(value.into()),
            "--endpoint" if args.endpoint.is_none() => args.endpoint = Some(text(value)?),
            "--seconds" if args.seconds.is_none() => args.seconds = Some(text(value)?.parse()?),
            "--interval-ms" if args.interval_ms.is_none() => {
                args.interval_ms = Some(text(value)?.parse()?)
            }
            _ => return Err(format!("Invalid or repeated flag {flag}").into()),
        }
    }
    if args.samples.is_none() || args.links.is_none() || args.bindings.is_none() {
        return Err("Provide --samples, --links and --bindings.".into());
    }
    if !(1..=180).contains(&args.seconds.unwrap_or(90))
        || !(1000..=10000).contains(&args.interval_ms.unwrap_or(1500))
    {
        return Err("Invalid session or polling duration.".into());
    }
    Ok(Some(args))
}

#[derive(Clone, Copy)]
enum Meter {
    F1,
    Reported { wired: bool },
}

struct Session {
    estimator: Estimator,
    cycle: Option<Cycle>,
    latest: Option<(i32, Option<i32>, Estimate)>,
    firmware: Option<i32>,
}
impl Session {
    fn new() -> Self {
        Self {
            estimator: Estimator::default(),
            cycle: None,
            latest: None,
            firmware: None,
        }
    }
    fn accept(
        &mut self,
        at: Time,
        percent: i32,
        mv: Option<i32>,
        link: Option<i32>,
        meter: Meter,
    ) -> (i32, bool) {
        // Missing voltage on a calibrated F1 must not select the firmware cycle rule.
        let estimate = match meter {
            Meter::F1 => self.estimator.step(at, mv, percent, link),
            Meter::Reported { .. } => Estimate::default(),
        };
        let display = estimate.estimated_percent.unwrap_or(percent);
        let period = self
            .cycle
            .get_or_insert_with(|| Cycle::new(at, display, estimate.charge_held));
        let restarted = match meter {
            Meter::F1 => period.step(at, display, estimate),
            Meter::Reported { wired } => period.step_reported(at, display, wired),
        };
        self.latest = Some((display, mv, estimate));
        self.firmware = Some(percent);
        (display, restarted)
    }
    fn row<'a>(&self, at: Time, link: &'a Link, poll: &'a Poll) -> Report<'a> {
        Report {
            at: stamp(at),
            outcome: poll.outcome,
            profile_uid: &link.wired_uid,
            profile_count: 1,
            endpoint_uid: poll.endpoint.as_deref(),
            link_mode: poll.wired.map(|wired| {
                if wired {
                    "wired_usb"
                } else {
                    "wireless_dongle"
                }
            }),
            wired_ready: poll.wired_ready,
            wireless_ready: poll.wireless_ready,
            cached: poll.reading.is_none(),
            pending: &poll.pending,
            firmware_percent: poll.reading.map(|r| r.percent),
            raw_mv: poll.reading.and_then(|r| r.voltage_raw),
            display_percent: self.latest.map(|r| r.0),
            filtered_mv: self.latest.and_then(|r| r.2.filtered_mv),
            charge_held: self.latest.is_some_and(|r| r.2.charge_held),
            cycle_start: self.cycle.as_ref().map(|r| stamp(r.start)),
        }
    }
}

#[derive(Serialize)]
struct Report<'a> {
    at: String,
    outcome: &'static str,
    profile_uid: &'a str,
    profile_count: u8,
    endpoint_uid: Option<&'a str>,
    link_mode: Option<&'static str>,
    wired_ready: bool,
    wireless_ready: bool,
    cached: bool,
    pending: &'a [Pending],
    firmware_percent: Option<i32>,
    raw_mv: Option<i32>,
    display_percent: Option<i32>,
    filtered_mv: Option<i32>,
    charge_held: bool,
    cycle_start: Option<String>,
}
fn stamp(at: Time) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, false)
}

pub fn run() -> Result<()> {
    let Some(args) = args()? else {
        println!("{HELP}");
        return Ok(());
    };
    let link = Link::read(args.links.as_deref().unwrap(), args.endpoint.as_deref())?;
    let bindings: Bindings = serde_json::from_reader(File::open(args.bindings.unwrap())?)?;
    let registry = Registry::load()?;
    let mut session = Session::new();
    for sample in input::samples(args.samples.as_deref().unwrap(), &link, None)? {
        session.accept(
            sample.at,
            sample.firmware,
            sample.mv,
            sample.link_byte,
            Meter::F1,
        );
    }
    let _exclusive = win32::prevent_parallel_instance()?;
    let mut native = win32::Win32::new(&registry, None);
    let end = Instant::now() + Duration::from_secs(args.seconds.unwrap_or(90));
    let interval = Duration::from_millis(args.interval_ms.unwrap_or(1500));
    let mut output = BufWriter::new(io::stdout().lock());
    loop {
        let start = Instant::now();
        let result = poll(&mut native, &registry, &link, &bindings);
        let at = Local::now().fixed_offset();
        if let Some(r) = result.reading {
            session.accept(at, r.percent, r.voltage(), Some(r.link_byte), Meter::F1);
        }
        serde_json::to_writer(&mut output, &session.row(at, &link, &result))?;
        output.write_all(b"\n")?;
        output.flush()?;
        if let Some(stop) = end.checked_duration_since(Instant::now()) {
            thread::sleep(stop.min(interval.saturating_sub(start.elapsed())));
            if Instant::now() >= end {
                break;
            }
        } else {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::codec::compx_frame;
    use super::*;

    struct Fake {
        inventory: Vec<Collection>,
        writes: Vec<u16>,
        bad_wire: bool,
        drop_wire: bool,
    }
    impl Transport for Fake {
        fn enumerate(&mut self) -> io::Result<Vec<Collection>> {
            Ok(self.inventory.clone())
        }
        fn transact(
            &mut self,
            device: &Collection,
            _: Family,
            wired: bool,
        ) -> std::result::Result<Vec<u8>, Fault> {
            self.writes.push(device.pid);
            if wired && self.drop_wire {
                self.inventory.retain(|x| x.pid != 0x11e4);
            }
            if wired && self.bad_wire {
                return Err(Fault::Timeout);
            }
            Ok(compx_frame(100, 4331, i32::from(wired) as u8))
        }
    }
    fn fixture() -> (Registry, Link, Bindings, Fake) {
        let link:Link=serde_json::from_str(r#"{"wired_uid":"usb","wired_model_id":"atk_f1_v2_ultimate","wireless_uid":"radio","wireless_model_id":"atk_f1_v2_ultimate"}"#).unwrap();
        let bindings: Bindings = serde_json::from_str(
            r#"{"bindings":{"radio":{"selected_model_id":"atk_f1_v2_ultimate"}}}"#,
        )
        .unwrap();
        let caps = Caps {
            page: Some(0xff02),
            usage: Some(2),
            interface: Some(1),
            output: Some(17),
            input: Some(17),
            feature: None,
        };
        let collection = |pid, uid: &str, path| Collection {
            vid: 0x373b,
            pid,
            path: vec![path, 0],
            uid: Some(uid.into()),
            caps,
        };
        let fake = Fake {
            inventory: vec![collection(0x11d9, "radio", 1), collection(0x11e4, "usb", 2)],
            writes: Vec::new(),
            bad_wire: false,
            drop_wire: false,
        };
        (Registry::load().unwrap(), link, bindings, fake)
    }
    #[test]
    fn handover_preserves_one_profile_and_cycle() {
        let (registry, link, bindings, mut fake) = fixture();
        let usb = fake.inventory[1].clone();
        let t = input::parse_time("2026-12-11T15:25:00+08:00").unwrap();
        let mut session = Session::new();
        for (i, wired) in [true, false, true].into_iter().enumerate() {
            if i == 1 {
                fake.inventory.pop();
            }
            if i == 2 {
                fake.inventory.push(usb.clone());
            }
            let result = poll(&mut fake, &registry, &link, &bindings);
            assert_eq!(result.wired, Some(wired));
            let r = result.reading.unwrap();
            let at = t + chrono::TimeDelta::seconds(i as i64);
            session.accept(at, r.percent, r.voltage(), Some(r.link_byte), Meter::F1);
            let row = session.row(at, &link, &result);
            assert_eq!(row.profile_count, 1);
            assert_eq!(row.profile_uid, "usb");
            assert_eq!(row.cycle_start, Some(stamp(t)));
        }
        assert_eq!(fake.writes, [0x11e4, 0x11d9, 0x11e4]);
    }
    #[test]
    fn timeout_or_disappearance_falls_back_only_to_approved_wireless() {
        for disappear in [true, false] {
            let (registry, link, bindings, mut fake) = fixture();
            fake.drop_wire = disappear;
            fake.bad_wire = !disappear;
            let result = poll(&mut fake, &registry, &link, &bindings);
            assert_eq!(result.wired, Some(false));
            assert_eq!(result.endpoint.as_deref(), Some("radio"));
            assert_eq!(fake.writes, [0x11e4, 0x11d9]);
        }
    }
    #[test]
    fn pending_excluded_bad_interface_and_unbound_mean_zero_writes() {
        let (registry, link, _bindings, mut fake) = fixture();
        fake.inventory[1].caps.output = Some(64);
        for &(vid, pid) in registry.pending.keys() {
            fake.inventory.push(Collection {
                vid,
                pid,
                path: vec![7, 0],
                uid: None,
                caps: Caps::default(),
            });
        }
        let result = poll(&mut fake, &registry, &link, &Bindings::default());
        assert_eq!(result.outcome, "interface_or_binding_unavailable");
        assert!(fake.writes.is_empty());
        fake.inventory.retain(|r| r.uid.is_none());
        assert!(!registry.known(0x3554, 0xF2FF));
        let duplicate = fake.inventory.last().unwrap().clone();
        fake.inventory.push(duplicate);
        let result = poll(&mut fake, &registry, &link, &Bindings::default());
        assert_eq!(result.outcome, "protocol_pending_capture");
        assert_eq!(result.pending.len(), 14);
        assert!(fake.writes.is_empty());
    }
    #[test]
    fn standalone_profile_polls_only_the_selected_physical_endpoint() {
        let (registry, _link, bindings, mut fake) = fixture();
        let mut identical_other_unit = fake.inventory[1].clone();
        identical_other_unit.uid = Some("another-usb".into());
        identical_other_unit.path = vec![3, 0];
        fake.inventory.push(identical_other_unit.clone());
        let result = poll_targets(&mut fake, &registry, Some("usb"), None, &bindings);
        assert_eq!(result.endpoint.as_deref(), Some("usb"));
        assert!(result.reading.is_some());
        assert!(!result.wireless_ready);
        assert_eq!(fake.writes, [0x11e4]);

        fake.inventory.remove(1);
        fake.writes.clear();
        let result = poll_targets(&mut fake, &registry, Some("usb"), None, &bindings);
        assert_eq!(result.outcome, "receiver_absent");
        assert!(fake.writes.is_empty());

        let result = poll_targets(&mut fake, &registry, None, Some("radio"), &bindings);
        assert_eq!(result.endpoint.as_deref(), Some("radio"));
        assert!(!result.wired_ready);
        assert_eq!(fake.writes, [0x11d9]);

        fake.inventory[1].uid = None;
        identical_other_unit.uid = Some("usb".into());
        identical_other_unit.path = vec![4, 0];
        fake.inventory.push(identical_other_unit);
        fake.writes.clear();
        let result = poll_targets(&mut fake, &registry, Some("usb"), None, &bindings);
        assert_eq!(result.outcome, "interface_or_binding_unavailable");
        assert!(fake.writes.is_empty());
    }

    #[test]
    fn ambiguous_wired_collection_is_never_opened() {
        let (registry, link, bindings, mut fake) = fixture();
        fake.inventory.push(fake.inventory[1].clone());
        let result = poll(&mut fake, &registry, &link, &bindings);
        assert_eq!(result.wired, Some(false));
        assert_eq!(fake.writes, [0x11d9]);
    }
}
