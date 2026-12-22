// SPDX-License-Identifier: GPL-3.0-or-later
use super::{UPDATE, activity, device_changes::DeviceChanges};
use crate::{
    live::observe::{DeviceDetail, Discovery, LiveSample, Observation, Observer, Profile},
    storage::{Capture, Record, SAMPLES, Store},
};
use chrono::Local;
use serde_json::json;
use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::PostMessageW};

#[derive(Clone)]
pub(super) struct Active {
    pub generation: u64,
    pub profile: Option<Profile>,
    pub bindings: BTreeMap<String, String>,
    pub interval: u32,
    pub cancelled: Arc<AtomicBool>,
    pub suspended: bool,
    pub pending: Option<Wake>,
}
impl Active {
    pub fn enqueue(&mut self, reason: Wake) {
        self.pending = Some(match (self.pending, reason) {
            (Some(Wake::Interval), Wake::Device) | (Some(Wake::Device), Wake::Interval) => {
                Wake::DeviceInterval
            }
            (Some(old), reason) => old.max(reason),
            (None, reason) => reason,
        });
    }
    pub fn bump(&mut self) {
        self.pending = None;
        self.cancelled.store(true, Ordering::Release);
        self.generation += 1;
        self.cancelled = Arc::new(AtomicBool::new(self.suspended));
    }
}
// Ordered by priority. A generic broadcast cannot suppress an explicit wake.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Wake {
    Interval,
    Device,
    DeviceInterval,
    Activity(u64),
    Hotplug,
    Resume,
    Profile,
    Manual(u64),
}

fn trigger(reason: Option<Wake>, timer: &'static str) -> &'static str {
    match reason {
        Some(Wake::Manual(_)) => "manual",
        Some(Wake::Activity(_)) => "mouse_activity",
        Some(Wake::Hotplug) => "hotplug",
        Some(Wake::Device | Wake::DeviceInterval) => "device_change",
        Some(Wake::Resume) => "resume",
        Some(Wake::Profile) => "profile",
        Some(Wake::Interval) | None => timer,
    }
}
fn timer_after(outcome: &str) -> &'static str {
    match outcome {
        "success" => "interval",
        "receiver_absent" => "receiver_absent",
        _ => "retry",
    }
}

pub(super) enum Update {
    ManualDone(u64),
    Watch(u64, activity::Request),
    Discovery(Discovery),
    History(Vec<crate::trend::Point>, Vec<String>),
    Data(Observation),
    Notice(&'static str),
    Storage(Option<String>),
}

// Tickets expire when a scheduled or manual query wins the race. A failed
// activity probe must not postpone the retry already owed to the user.
fn activity_retry(reason: Option<Wake>, armed: Option<u64>) -> bool {
    matches!(reason, Some(Wake::Activity(id)) if Some(id) == armed)
}

const RETRY: Duration = Duration::from_secs(300);

fn delay(interval: u32, outcome: &str, failures: u32) -> Duration {
    Duration::from_secs(match outcome {
        "success" => u64::from(interval),
        "receiver_absent" => 30,
        _ if failures == 1 => 15,
        _ if failures == 2 => 60,
        _ => RETRY.as_secs(),
    })
}

fn idle_delay(
    normal: Duration,
    pending: Option<Duration>,
    ready: Option<Receiver<()>>,
) -> Duration {
    if let Some(remaining) = pending {
        // A failed activity query consumed the one-shot watch. Keep the
        // previous deadline if earlier, but never leave a long unarmed gap.
        return remaining.min(RETRY);
    }
    // Never wait indefinitely for a busy or closing UI. A late registration
    // still handles movement, but it cannot postpone this retry.
    if normal == RETRY
        && ready.is_some_and(|rx| rx.recv_timeout(Duration::from_millis(100)).is_ok())
    {
        Duration::from_secs(900)
    } else {
        normal
    }
}

// Keep the full outage for the recovery marker and CSV. Only failed reads
// since the last absence count toward the online retry schedule.
#[derive(Default)]
struct Failures {
    total: u32,
    online: u32,
    absent: bool,
    idle_since: Option<Instant>,
}

impl Failures {
    // Count actual elapsed time, not queries. Explicit wakes start a fresh
    // window even if the first reading afterwards times out again.
    fn long_idle(&mut self, now: Instant, idle: bool, reason: Option<Wake>) -> bool {
        if !idle || !matches!(reason, None | Some(Wake::Interval)) {
            self.idle_since = None;
        }
        idle && now.duration_since(*self.idle_since.get_or_insert(now)) >= Duration::from_secs(1800)
    }

    fn record(&mut self, outcome: &str, keep_deadline: bool) -> bool {
        let returned = self.absent
            && !matches!(
                outcome,
                "receiver_absent" | "enumeration_error" | "device_changed"
            );
        if outcome == "success" {
            *self = Self::default();
        } else if outcome == "receiver_absent" {
            self.absent = true;
            self.total = self.total.saturating_add(1);
            self.online = 0;
        } else if !keep_deadline {
            if returned {
                self.absent = false;
                self.online = 0;
            }
            self.total = self.total.saturating_add(1);
            self.online = self.online.saturating_add(1);
        }
        returned
    }
}

pub(super) fn make_record(
    sample: &LiveSample,
    query_id: &str,
    mode: &str,
    recovered: bool,
) -> Record {
    let mut version = env!("CARGO_PKG_VERSION")
        .split('.')
        .filter_map(|n| n.parse::<u32>().ok());
    let source = (version.next().unwrap_or(0), version.next().unwrap_or(1));
    Record {
        at: sample.at,
        timestamp_raw: sample.at.to_rfc3339(),
        query_id: query_id.into(),
        uid: sample.endpoint_uid.clone(),
        model_id: sample.model_id.clone(),
        model_name: sample.model_name.clone(),
        vid_pid: sample.vid_pid.clone(),
        protocol: sample.protocol_family.clone(),
        link_mode: sample.link_mode.clone(),
        firmware: sample.firmware_pct,
        voltage_raw: sample.voltage_raw,
        voltage: sample.voltage,
        voltage_validation: sample.voltage_validation().into(),
        link_byte: Some(sample.link_byte),
        source,
        legacy_f1: false,
        recovered,
        query_mode: mode.into(),
        source_name: format!("V{}.{}", source.0, source.1),
        source_file: SAMPLES,
        source_line: 0,
        battery_source_mode: sample.battery_source_mode.into(),
    }
}

fn attempt_ids(base: String, retried: bool) -> (Option<String>, String) {
    if retried {
        let retry = format!("{base}-2");
        (Some(base), retry)
    } else {
        (None, base)
    }
}

// Log the endpoint actually used by this attempt. The display snapshot may
// still be showing the last good reading from the other side of a linked profile.
fn record_attempt(
    event: &mut serde_json::Value,
    sample: Option<&LiveSample>,
    failure: Option<(&DeviceDetail, bool)>,
) {
    let device = failure.map(|(d, _)| d);
    event["device_uid"] = json!(
        sample
            .map(|s| &s.endpoint_uid)
            .or_else(|| device.map(|d| &d.uid))
    );
    event["verification_tier"] = json!(
        sample
            .map(|s| &s.tier)
            .or_else(|| device.map(|d| &d.model.tier))
    );
    event["binding_state"] = json!(
        sample
            .map(|s| s.binding_state)
            .or_else(|| device.map(|d| d.binding))
    );
    event["cid_mid"] = json!(
        sample
            .and_then(|s| s.cid_mid)
            .or_else(|| device.and_then(|d| d.cid_mid))
    );
    event["model_id"] = json!(
        sample
            .map(|s| &s.model_id)
            .or_else(|| device.map(|d| &d.model.id))
    );
    event["vid_pid"] = json!(
        sample
            .map(|s| &s.vid_pid)
            .or_else(|| device.map(|d| &d.vid_pid))
    );
    event["link_mode"] = json!(
        sample
            .map(|s| &s.link_mode)
            .or_else(|| device.map(|d| &d.link_mode))
    );
    event["protocol_family"] = json!(
        sample
            .map(|s| &s.protocol_family)
            .or_else(|| device.map(|d| &d.model.protocol))
    );
    event["packet_valid"] = json!(sample.is_some() || failure.is_some_and(|(_, valid)| valid));
    event["percent_valid"] = json!(sample.is_some());
    event["percent"] = json!(sample.map(|s| s.firmware_pct));
    event["voltage_mv"] = json!(sample.and_then(|s| s.voltage));
    event["voltage_raw"] = json!(sample.and_then(|s| s.voltage_raw));
    event["voltage_validation"] = json!(sample.map_or("unknown", LiveSample::voltage_validation));
    event["link_byte"] = json!(sample.map(|s| s.link_byte));
    event["status_byte"] = json!(sample.and_then(|s| s.status_byte));
    event["battery_source_mode"] = json!(sample.map(|s| s.battery_source_mode));
}

pub(super) fn spawn(
    hwnd: HWND,
    store: Store,
    active: Arc<Mutex<Active>>,
    devices: Arc<DeviceChanges>,
    requests: Receiver<()>,
    sender: Sender<(u64, Update)>,
) -> io::Result<JoinHandle<()>> {
    let window = hwnd as isize;
    thread::Builder::new()
        .name("atk-pulse-hid".into())
        .spawn(move || {
            let hwnd = window as HWND;
            let mut observer: Option<Observer> = None;
            let mut previous_profile: Option<Profile> = None;
            let mut previous_bindings = None;
            let mut streak = Failures::default();
            let mut counter = 0u64;
            let mut armed = None;
            let epoch = format!(
                "{:x}-{:x}",
                Local::now().timestamp_micros(),
                std::process::id()
            );
            let mut next_due = Instant::now();
            let mut timer = "startup";
            let debug = std::env::var("ATK_PULSE_DEBUG").as_deref() == Ok("1");
            loop {
                let deadline = devices.next(next_due);
                let wake = requests.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                if matches!(wake, Err(RecvTimeoutError::Disconnected)) {
                    break;
                }
                let (settings, reason) = {
                    let mut guard = active.lock().unwrap();
                    if let Some(change) = devices.take_due(Instant::now()) {
                        guard.enqueue(change);
                    }
                    let reason = guard.pending.take();
                    (guard.clone(), reason)
                };
                // A burst can move its deadline while recv_timeout is waiting.
                // Its old timeout must not start an early battery query.
                if reason.is_none() && (wake.is_ok() || Instant::now() < next_due) {
                    continue;
                }
                let activity = activity_retry(reason, armed);
                if matches!(reason, Some(Wake::Activity(_))) && !activity {
                    continue;
                }
                let manual_id = match reason {
                    Some(Wake::Manual(id)) => Some(id),
                    _ => None,
                };
                let send = |update, terminal: bool| {
                    if sender.send((settings.generation, update)).is_err() {
                        return false;
                    }
                    if terminal && let Some(id) = manual_id
                        && sender.send((settings.generation, Update::ManualDone(id))).is_err()
                    {
                        return false;
                    }
                    unsafe {
                        PostMessageW(hwnd, UPDATE, 0, 0);
                    }
                    true
                };
                let tell = |update| send(update, false);
                let finish = |update| send(update, true);
                if settings.suspended {
                    streak.idle_since = None;
                    next_due = Instant::now() + Duration::from_secs(300);
                    continue;
                }
                if matches!(reason, Some(Wake::Interval | Wake::DeviceInterval)) && next_due > Instant::now() {
                    // A coalesced preferences change can shorten the deadline,
                    // but an unrelated broadcast must never move it later.
                    next_due = next_due
                        .min(Instant::now() + Duration::from_secs(u64::from(settings.interval)));
                    if reason == Some(Wake::Interval) {
                        continue;
                    }
                }
                if observer.is_none() {
                    match Observer::open_unselected_store(store.original(), store.clone()) {
                        Ok(new) => observer = Some(new),
                        Err(error) => {
                            let busy = error
                                .downcast_ref::<io::Error>()
                                .is_some_and(|e| e.kind() == io::ErrorKind::WouldBlock);
                            next_due = Instant::now() + Duration::from_secs(30);
                            timer = "retry";
                            if !finish(Update::Notice(if busy {
                                "另一个 ATK-Pulse 正在采集，请退出后刷新。"
                            } else {
                                "设备采集初始化失败。"
                            })) {
                                break;
                            }
                            continue;
                        }
                    }
                }
                let observer = observer.as_mut().expect("observer initialized");
                if previous_bindings.as_ref() != Some(&settings.bindings) {
                    observer.replace_bindings(&settings.bindings);
                    previous_bindings = Some(settings.bindings.clone());
                    previous_profile = None;
                }
                let cancel = &*settings.cancelled;
                if matches!(reason, Some(Wake::Device | Wake::DeviceInterval)) {
                    let changed = observer.devices_changed(cancel);
                    if debug {
                        let result = match &changed {
                            Ok(true) => "changed",
                            Ok(false) => "ignored",
                            Err(_) => "enumeration_error",
                        };
                        let _ = store.log(Local::now().fixed_offset(), &format!("DEBUG device_change {result}"));
                    }
                    // Do not consume a due interval or reset backoff. A timeout
                    // already due will be picked up immediately on the next loop.
                    if !matches!(changed, Ok(true)) || cancel.load(Ordering::Acquire) {
                        continue;
                    }
                }
                armed = None;
                let trigger = trigger(reason, timer);
                let Some(profile) = settings.profile else {
                    previous_profile = None;
                    if !cancel.load(Ordering::Acquire) {
                        let event = match observer.discover_with_cancel(cancel) {
                            Ok(d) => Update::Discovery(d),
                            Err(_) => Update::Notice("暂时无法枚举 HID 设备"),
                        };
                        if !cancel.load(Ordering::Acquire) && !finish(event) {
                            break;
                        }
                    }
                    next_due = Instant::now() + Duration::from_secs(30);
                    timer = "discovery";
                    continue;
                };
                if previous_profile.as_ref() != Some(&profile) {
                    streak = Failures::default();
                    match observer.select(&profile) {
                        Ok((history, warnings)) => {
                            previous_profile = Some(profile);
                            if !tell(Update::History(history, warnings)) {
                                break;
                            }
                        }
                        Err(_) => {
                            next_due = Instant::now() + Duration::from_secs(30);
                            timer = "retry";
                            if !finish(Update::Notice("无法打开所选档案，请重新检测。"))
                            {
                                break;
                            }
                            continue;
                        }
                    }
                }
                if cancel.load(Ordering::Acquire) {
                    previous_profile = None;
                    continue;
                }
                let started = Local::now().fixed_offset();
                let stopwatch = Instant::now();
                counter += 1;
                let base_id = format!("rust-{epoch}-q{counter:06}");
                let mut observation = observer.query_with_cancel(cancel, &base_id);
                let completed = Local::now().fixed_offset();
                // This is the acceptance point before a suspend or profile switch.
                if cancel.load(Ordering::Acquire)
                    || active.lock().unwrap().generation != settings.generation
                {
                    previous_profile = None;
                    continue;
                }
                if observation.snapshot.status == "prefer_wired" {
                    streak.idle_since = None;
                    let event = observation.discovery.take().map(Update::Discovery)
                        .unwrap_or(Update::Notice("请重新检测有线设备。"));
                    if !finish(event) {
                        break;
                    }
                    next_due = Instant::now() + Duration::from_secs(30);
                    timer = "discovery";
                    continue;
                }
                let (first_id, query_id) = attempt_ids(base_id, observation.wired_failure.is_some());
                let manual = manual_id.is_some();
                let request_id = manual_id.map(|id|format!("rust-{epoch}-r{id:06}")).unwrap_or_default();
                let mode = if manual { "manual" } else { "auto" };
                let outcome = observation.snapshot.status;
                let (started, elapsed_ms, first_event) = if let Some(first) = observation.wired_failure.take() {
                    let retry_elapsed = first.retry_timer.elapsed().as_millis();
                    observation.snapshot.fallback = Some(first.outcome);
                    let mut event = json!({
                        "query_id": first_id, "request_id": manual.then_some(&request_id),
                        "started_at": started.to_rfc3339(), "at": first.completed.to_rfc3339(), "completed_at": first.completed.to_rfc3339(),
                        "elapsed_ms": first.elapsed.as_millis(), "mode":mode, "trigger":trigger, "outcome": first.outcome,
                        "connected":false,
                        "receiver_visibility": if first.outcome=="device_changed" {"unknown"} else {"present"},
                        "response_freshness":"unverified", "charging_state":"unknown",
                        "retry_query_id":query_id, "next_delay_s":0
                    });
                    record_attempt(&mut event, None, Some((&first.device, false)));
                    (first.retry_started, retry_elapsed, Some(event))
                } else {
                    (started, stopwatch.elapsed().as_millis(), None)
                };
                let failures = streak.total;
                let recovered = outcome == "success" && failures > 0;
                let mut write_error = None;
                if let Some(point) = observation.point.as_mut() {
                    point.recovered = recovered;
                    point.query_mode = mode.into();
                }
                observation.snapshot.recovered = recovered;
                observation.snapshot.query_id.clone_from(&query_id);
                observation.snapshot.query_mode = mode.into();
                observation.snapshot.elapsed_ms = Some(elapsed_ms);
                if let Some(sample) = &observation.sample {
                    let row = make_record(sample, &query_id, mode, recovered);
                    let info = Capture {
                        request_id: &request_id,
                        started: Some(started),
                        completed: Some(completed),
                        elapsed_ms,
                        failures_before: failures,
                        status_byte: sample.status_byte,
                        identity_basis: "uid_hash",
                    };
                    if let Err(error) = store.append(&row, &info) {
                        write_error = Some(error.to_string());
                    }
                }
                let sleeping = observation.snapshot.sleeping();
                let now = Instant::now();
                let keep_deadline = activity && sleeping && next_due > now + Duration::from_secs(1);
                if streak.record(outcome, keep_deadline) {
                    devices.observed_return(stopwatch);
                }
                let next_failures = streak.total;
                let long_idle = streak.long_idle(now, sleeping && first_id.is_none(), reason);
                let mut confirmation = None;
                if let Some(path) = observation.sleep_path.take()
                    && !activity && !cancel.load(Ordering::Acquire)
                {
                    let handles = activity::sources(&path);
                    if !handles.is_empty() { armed = Some(counter); }
                    if debug {
                        let _ = store.log(Local::now().fixed_offset(),
                            &format!("DEBUG wireless_idle mouse_interfaces={}", handles.len()));
                    }
                    let mut request = activity::Request { handles, ready: None };
                    if long_idle && armed.is_some() {
                        let (tx, rx) = channel();
                        request.ready = Some(tx);
                        confirmation = Some(rx);
                    }
                    if !tell(Update::Watch(counter, request)) { break; }
                }
                let next_delay = idle_delay(
                    delay(settings.interval, outcome, streak.online),
                    keep_deadline.then(|| next_due.saturating_duration_since(now)),
                    confirmation,
                );
                next_due = now + next_delay;
                timer = timer_after(outcome);
                let mut event = json!({
                    "query_id":query_id,"request_id":if manual {Some(request_id)} else {None},
                    "trigger":if first_id.is_some() {"wired_fallback"} else {trigger},
                    "initial_trigger":trigger,
                    "started_at":started.to_rfc3339(),"at":observation.sample.as_ref().map_or(completed, |s| s.at).to_rfc3339(),
                    "retry_of":first_id,
                    "completed_at":completed.to_rfc3339(),"mode":mode,"outcome":outcome,
                    "connected":outcome=="success","receiver_visibility":match outcome {
                        "receiver_absent"=>"absent","enumeration_error"|"device_changed"=>"unknown",_=>"present"},
                    "wireless_idle":sleeping,
                    "recovered":recovered,"consecutive_failures_before":failures,
                    "consecutive_failures":next_failures,"elapsed_ms":elapsed_ms,
                    "next_delay_s":next_delay.as_secs(),"response_freshness":"unverified",
                    "charging_state":"unknown","storage_error":write_error,
                });
                record_attempt(
                    &mut event,
                    observation.sample.as_ref(),
                    observation.failure.as_ref().map(|f| (&f.device, f.packet_valid)),
                );
                let initial = first_event.as_ref().map(|e|store.event(e)).transpose();
                if let Err(error) = initial.and(store.event(&event)) {
                    let message = format!("{query_id} 诊断日志写入失败: {error}");
                    let _ = store.log(completed, &message);
                    if write_error.is_none() {
                        write_error = Some("诊断日志写入失败".into());
                    }
                } else if let Some(error) = &write_error {
                    let _ = store.log(completed, &format!("{query_id} 原始记录追加失败: {error}"));
                }
                if let Some(d) = observation.discovery.take()
                    && !tell(Update::Discovery(d))
                {
                    break;
                }
                if (write_error.is_some() || observation.sample.is_some())
                    && !tell(Update::Storage(write_error))
                {
                    break;
                }
                if !finish(Update::Data(observation)) {
                    break;
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_trigger_tracks_wake_and_retry_without_losing_priority() {
        assert_eq!(trigger(None, "startup"), "startup");
        assert_eq!(trigger(None, timer_after("success")), "interval");
        assert_eq!(trigger(None, timer_after("timeout")), "retry");
        assert_eq!(
            trigger(None, timer_after("receiver_absent")),
            "receiver_absent"
        );
        for (reason, name) in [
            (Wake::Activity(3), "mouse_activity"),
            (Wake::Hotplug, "hotplug"),
            (Wake::Profile, "profile"),
            (Wake::Resume, "resume"),
            (Wake::Manual(1), "manual"),
        ] {
            assert_eq!(trigger(Some(reason.max(Wake::Device)), "retry"), name);
        }
    }

    #[test]
    fn activity_ticket_expires_after_any_other_query() {
        let reason = Some(Wake::Activity(8));
        assert!(activity_retry(reason, Some(8)));
        assert!(!activity_retry(reason, Some(9)));
        assert!(!activity_retry(reason, None));
        assert!(Wake::Manual(1) > Wake::Activity(8));
        assert!(Wake::Resume > Wake::Activity(8));
    }

    #[test]
    fn observed_idle_only_extends_the_ninth_scheduled_retry_and_later() {
        let mut state = Failures::default();
        let mut now = Instant::now();
        for (i, seconds) in [15, 60, 300, 300, 300, 300, 300, 300, 900, 900]
            .into_iter()
            .enumerate()
        {
            state.record("timeout", false);
            let eligible = state.long_idle(now, true, None);
            assert_eq!(eligible, i >= 8);
            let ready = eligible.then(|| {
                let (tx, rx) = channel();
                tx.send(()).unwrap();
                rx
            });
            let retry = idle_delay(delay(300, "timeout", state.online), None, ready);
            assert_eq!(retry.as_secs(), seconds);
            now += retry;
        }
        assert_eq!(state.total, 10);
        state.record("success", false);
        assert!(!state.long_idle(now, true, None));
    }

    #[test]
    fn long_idle_requires_elapsed_time_and_restarts_after_interruptions() {
        let start = Instant::now();
        let threshold = start + Duration::from_secs(1800);
        for reason in [
            Wake::Activity(5),
            Wake::Hotplug,
            Wake::Device,
            Wake::Manual(1),
            Wake::Profile,
            Wake::Resume,
        ] {
            let mut state = Failures::default();
            for _ in 0..20 {
                assert!(!state.long_idle(start, true, None));
            }
            assert!(!state.long_idle(threshold - Duration::from_secs(1), true, None));
            assert!(state.long_idle(threshold, true, None));
            assert!(!state.long_idle(threshold, true, Some(reason)));
            assert!(!state.long_idle(threshold + RETRY, true, None));
        }
        let mut state = Failures::default();
        assert!(!state.long_idle(start, true, None));
        // An absent receiver, a wired fallback or a non-idle error breaks the run.
        assert!(!state.long_idle(threshold, false, None));
        assert!(!state.long_idle(threshold + RETRY, true, None));
    }

    #[test]
    fn unconfirmed_or_consumed_watches_never_extend_the_retry() {
        assert_eq!(idle_delay(RETRY, None, None), RETRY);
        let (tx, rx) = channel();
        drop(tx);
        assert_eq!(idle_delay(RETRY, None, Some(rx)), RETRY);
        let (late, rx) = channel();
        assert_eq!(idle_delay(RETRY, None, Some(rx)), RETRY);
        assert!(late.send(()).is_err());
        for left in [5, 42, 230, 300, 899] {
            let pending = Duration::from_secs(left);
            assert_eq!(idle_delay(RETRY, Some(pending), None), pending.min(RETRY));
        }
    }

    #[test]
    fn failure_event_uses_attempt_metadata_and_never_reuses_sample_values() {
        let registry = crate::live::Registry::load().unwrap();
        let device = DeviceDetail {
            uid: "attempted-wired".into(),
            model: registry.model(crate::input::F1_MODEL).unwrap().clone(),
            vid_pid: "373B:11E4".into(),
            binding: "single_candidate",
            link_mode: "wired_usb".into(),
            cid_mid: None,
        };
        let mut event = json!({});
        record_attempt(&mut event, None, Some((&device, true)));
        assert_eq!(event["device_uid"], "attempted-wired");
        assert_eq!(event["model_id"], crate::input::F1_MODEL);
        assert_eq!(event["link_mode"], "wired_usb");
        assert_eq!(event["vid_pid"], "373B:11E4");
        assert_eq!(event["packet_valid"], true);
        assert_eq!(event["percent_valid"], false);
        assert!(event["percent"].is_null() && event["voltage_mv"].is_null());
        record_attempt(&mut event, None, None);
        assert!(event["device_uid"].is_null() && event["model_id"].is_null());
        assert_eq!(event["packet_valid"], false);
        assert_eq!(event["percent_valid"], false);
    }

    #[test]
    fn successful_event_and_saved_sample_share_voltage_validation() {
        let mut sample = LiveSample {
            at: Local::now().fixed_offset(),
            endpoint_uid: "radio".into(),
            model_id: crate::input::F1_MODEL.into(),
            model_name: "test".into(),
            vid_pid: "373B:11D9".into(),
            protocol_family: "nordic52".into(),
            link_mode: "wireless_dongle".into(),
            firmware_pct: 53,
            voltage_raw: Some(7000),
            voltage: None,
            link_byte: 0,
            status_byte: Some(3),
            battery_source_mode: "firmware_fallback_no_voltage",
            tier: "verified_hw".into(),
            binding_state: "bound",
            cid_mid: None,
        };
        let row = make_record(&sample, "q42-2", "auto", false);
        assert_eq!(row.voltage_validation, "candidate_out_of_range");
        let mut event = json!({});
        record_attempt(&mut event, Some(&sample), None);
        assert_eq!(event["device_uid"], "radio");
        assert_eq!(event["packet_valid"], true);
        assert_eq!(event["percent_valid"], true);
        assert_eq!(event["percent"], 53);
        assert_eq!(event["voltage_validation"], row.voltage_validation);
        assert_eq!(event["voltage_raw"], 7000);
        assert!(event["voltage_mv"].is_null());
        sample.voltage_raw = None;
        sample.protocol_family = "nordic54".into();
        assert_eq!(sample.voltage_validation(), "not_supported_on_link");
        sample.protocol_family = "evision_nearlink".into();
        assert_eq!(sample.voltage_validation(), "not_supported_on_protocol");
    }

    #[test]
    fn retry_uses_distinct_query_id_without_consuming_next_request() {
        let (first, retry) = attempt_ids("q42".into(), true);
        assert_eq!(first, Some(attempt_ids("q42".into(), false).1));
        assert_ne!(retry, first.unwrap());
        assert_ne!(retry, attempt_ids("q43".into(), false).1);
    }

    #[test]
    fn receiver_return_restarts_online_backoff_without_losing_recovery() {
        let mut state = Failures::default();
        for _ in 0..27 {
            assert!(!state.record("receiver_absent", false));
            assert_eq!(delay(300, "receiver_absent", state.online).as_secs(), 30);
        }
        for (index, seconds) in [15, 60, 300].into_iter().enumerate() {
            assert_eq!(state.record("timeout", false), index == 0);
            assert_eq!(delay(300, "timeout", state.online).as_secs(), seconds);
        }
        assert_eq!(state.total, 30);
        assert!(!state.record("success", false));
        assert_eq!((state.total, state.online), (0, 0));
        state.record("receiver_absent", false);
        assert!(state.record("success", false));
        assert_eq!((state.total, state.online), (0, 0));
    }

    #[test]
    fn undetermined_visibility_and_activity_do_not_skip_retry_steps() {
        let mut state = Failures::default();
        state.record("timeout", false);
        state.record("receiver_absent", false);
        assert!(!state.record("enumeration_error", false));
        assert!(!state.record("device_changed", false));
        assert!(state.record("timeout", false));
        assert!(!state.record("timeout", true));
        assert_eq!((state.total, state.online), (5, 1));
        assert!(!state.record("timeout", false));
        assert_eq!(delay(300, "timeout", state.online).as_secs(), 60);
    }

    #[test]
    fn backoff_and_epoch_preserve_resume_contract() {
        assert_eq!(delay(120, "timeout", 1).as_secs(), 15);
        assert_eq!(delay(120, "timeout", 2).as_secs(), 60);
        assert_eq!(delay(120, "timeout", 8).as_secs(), 300);
        assert_eq!(delay(300, "receiver_absent", 8).as_secs(), 30);
        assert_eq!(delay(120, "success", 0).as_secs(), 120);
        let mut active = Active {
            generation: 0,
            profile: None,
            bindings: BTreeMap::new(),
            interval: 300,
            cancelled: Arc::new(AtomicBool::new(false)),
            suspended: false,
            pending: None,
        };
        active.enqueue(Wake::Interval);
        active.enqueue(Wake::Device);
        assert!(matches!(active.pending, Some(Wake::DeviceInterval)));
        active.enqueue(Wake::Manual(2));
        active.enqueue(Wake::Interval);
        assert!(matches!(active.pending, Some(Wake::Manual(2))));
        let old = active.cancelled.clone();
        active.suspended = true;
        active.bump();
        assert!(old.load(Ordering::Acquire));
        let asleep = active.cancelled.clone();
        active.suspended = false;
        active.bump();
        assert!(asleep.load(Ordering::Acquire));
        assert!(!active.cancelled.load(Ordering::Acquire));
        assert_eq!(active.generation, 2);
    }
}
