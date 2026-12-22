// SPDX-License-Identifier: GPL-3.0-or-later
//! Shell queries and diagnostic writes must never block the window procedure.
use super::{
    Records,
    taskbar_layout::{self, Layout},
};
use chrono::Local;
use std::{
    cell::Cell,
    sync::mpsc::{self, Receiver, SyncSender},
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};

pub(super) const READY: u32 = WM_APP + 19;
pub(super) const ALERT_ALLOWED: u32 = WM_APP + 21;
pub(super) const SETTLE: usize = 9;
const QUIET: Duration = Duration::from_millis(250);
const RESUME_GRACE: Duration = Duration::from_secs(6);

enum Job {
    CheckAlert(usize),
    AlertFailed(usize),
    Probe {
        generation: u64,
        theme: bool,
        defer_until: Option<Instant>,
    },
    Trace(std::time::SystemTime, u32, usize, Duration),
    Stage(std::time::SystemTime, &'static str, Duration),
}
struct ResultFrame {
    generation: u64,
    layout: Option<Layout>,
    light: Option<bool>,
}
#[derive(Default)]
pub(super) struct Shell {
    tx: Option<SyncSender<Job>>,
    rx: Option<Receiver<ResultFrame>>,
    generation: Cell<u64>,
    pending: Cell<bool>,
    alert_ticket: Cell<usize>,
    theme: Cell<bool>,
    due: Cell<Option<Instant>>,
    first: Cell<Option<Instant>>,
    defer_until: Cell<Option<Instant>>,
    pub layout: Cell<Option<Layout>>,
    debug: bool,
}
impl Shell {
    pub fn start(hwnd: HWND, badge: HWND, records: Option<Records>) -> std::io::Result<Self> {
        let (tx, jobs) = mpsc::sync_channel(64);
        let (frames, rx) = mpsc::sync_channel(1);
        let debug = std::env::var("ATK_PULSE_DEBUG").as_deref() == Ok("1");
        let window = hwnd as isize;
        let badge = badge as isize;
        std::thread::Builder::new().name("atk-shell".into()).spawn(move || {
            let mut notification = None;
            while let Ok(job) = jobs.recv() {
                let event = match job {
                    Job::CheckAlert(ticket) => {
                        if !taskbar_layout::defer_alert() {
                            unsafe { PostMessageW(window as HWND, ALERT_ALLOWED, ticket, 0); }
                        }
                        continue;
                    }
                    Job::AlertFailed(count) => {
                        if let Some(store) = &records {
                            let _ = store.log(Local::now().fixed_offset(),
                                &format!("低电提醒提交失败，第 {count} 次"));
                        }
                        continue;
                    }
                    Job::Probe { generation, theme, defer_until } => {
                        let mut times = taskbar_layout::ProbeTimes::default();
                        let started = Instant::now();
                        let light = theme.then(taskbar_layout::light_theme);
                        times.theme = started.elapsed().as_micros();
                        let layout = taskbar_layout::inspect(badge as HWND, &mut times, || {
                            notification = notification_during_resume(
                                notification, defer_until, Instant::now(), taskbar_layout::notification_state,
                            );
                            notification
                        });
                        let elapsed = started.elapsed();
                        if frames.try_send(ResultFrame { generation, layout, light }).is_err() {
                            break;
                        }
                        unsafe { PostMessageW(window as HWND, READY, 0, 0); }
                        if elapsed < Duration::from_millis(50) && !(theme && debug) {
                            continue;
                        }
                        times.finish(elapsed.as_micros());
                        serde_json::json!({
                            "at":Local::now().to_rfc3339(), "kind":"taskbar_probe",
                            "theme":theme, "elapsed_us":elapsed.as_micros(), "breakdown_us":times
                        })
                    }
                    Job::Stage(at, kind, elapsed) => serde_json::json!({
                        "at":chrono::DateTime::<Local>::from(at).to_rfc3339(),
                        "kind":kind, "elapsed_us":elapsed.as_micros()
                    }),
                    Job::Trace(at, msg, timer, elapsed) => serde_json::json!({
                        "at":chrono::DateTime::<Local>::from(at).to_rfc3339(),
                        "kind":"window_message", "message":msg, "timer":timer, "elapsed_us":elapsed.as_micros()
                    }),
                };
                if let Some(store) = &records {
                    let _ = store.ui_event(&event);
                }
            }
        })?;
        Ok(Self {
            tx: Some(tx),
            rx: Some(rx),
            debug,
            ..Self::default()
        })
    }
    pub fn check_alert(&self) -> Option<usize> {
        if self
            .defer_until
            .get()
            .is_some_and(|until| Instant::now() < until)
        {
            return None;
        }
        let ticket = self.alert_ticket.get().wrapping_add(1);
        self.tx.as_ref()?.try_send(Job::CheckAlert(ticket)).ok()?;
        self.alert_ticket.set(ticket);
        Some(ticket)
    }
    pub fn alert_failed(&self, attempts: usize) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(Job::AlertFailed(attempts));
        }
    }
    pub fn trace_stage(&self, stage: &'static str, elapsed: Duration) {
        if elapsed >= Duration::from_millis(50)
            && let Some(tx) = &self.tx
        {
            let _ = tx.try_send(Job::Stage(std::time::SystemTime::now(), stage, elapsed));
        }
    }
    pub fn trace(&self, msg: u32, w: usize, elapsed: Duration) {
        if let Some(tx) = &self.tx
            && (elapsed >= Duration::from_millis(50)
                || (self.debug
                    && (matches!(
                        msg,
                        WM_DEVICECHANGE
                            | WM_DISPLAYCHANGE
                            | WM_SETTINGCHANGE
                            | WM_THEMECHANGED
                            | WM_POWERBROADCAST
                    ) || (msg == WM_TIMER && matches!(w, SETTLE | super::RESUME)))))
        {
            // Never record message pointers, device paths, key values or user text.
            let _ = tx.try_send(Job::Trace(
                std::time::SystemTime::now(),
                msg,
                if msg == WM_TIMER { w } else { 0 },
                elapsed,
            ));
        }
    }
    pub fn resuming(&self, now: Instant) {
        // Discard any probe started on the previous desktop. Keep computing
        // geometry and foreground coverage while notification services recover.
        self.generation.set(self.generation.get().wrapping_add(1));
        self.defer_until.set(Some(now + RESUME_GRACE));
    }
    pub fn change(&self, hwnd: HWND) {
        let now = Instant::now();
        let first = self.first.get().unwrap_or(now);
        self.first.set(Some(first));
        let due = (now + QUIET).min(first + Duration::from_secs(1));
        self.due.set(Some(due));
        self.generation.set(self.generation.get().wrapping_add(1));
        self.theme.set(true);
        if unsafe {
            SetTimer(
                hwnd,
                SETTLE,
                due.saturating_duration_since(now).as_millis().max(1) as u32,
                None,
            )
        } == 0
        {
            self.due.set(None);
            self.first.set(None);
        }
    }
    pub fn settling(&self) -> bool {
        self.due.get().is_some()
    }
    pub fn settle(&self, hwnd: HWND) -> bool {
        let Some(due) = self.due.get() else {
            return false;
        };
        let left = due.saturating_duration_since(Instant::now());
        if !left.is_zero()
            && unsafe { SetTimer(hwnd, SETTLE, left.as_millis().max(1) as u32, None) } != 0
        {
            return false;
        }
        unsafe {
            KillTimer(hwnd, SETTLE);
        }
        self.first.set(None);
        self.due.set(None);
        true
    }
    pub fn request(&self) {
        if !self.pending.get()
            && !self.settling()
            && let Some(tx) = &self.tx
            && tx
                .try_send(Job::Probe {
                    generation: self.generation.get(),
                    theme: self.theme.get(),
                    defer_until: self.defer_until.get(),
                })
                .is_ok()
        {
            self.pending.set(true);
        }
    }
    pub fn receive(&self, light: &Cell<bool>) -> bool {
        let Some(frame) = self.rx.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return false;
        };
        self.pending.set(false);
        if frame.generation != self.generation.get() {
            self.request();
            return false;
        }
        if let Some(value) = frame.light {
            light.set(value);
            self.theme.set(false);
        }
        self.layout.set(frame.layout);
        true
    }
}

fn notification_during_resume(
    previous: Option<i32>,
    until: Option<Instant>,
    now: Instant,
    query: impl FnOnce() -> Option<i32>,
) -> Option<i32> {
    if until.is_some_and(|deadline| now < deadline) {
        previous
    } else {
        query()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_checks_are_nonblocking_and_pause_during_resume() {
        let (tx, jobs) = mpsc::sync_channel(1);
        let shell = Shell {
            tx: Some(tx),
            ..Default::default()
        };
        let first = shell.check_alert().unwrap();
        assert_eq!(shell.check_alert(), None);
        assert!(matches!(jobs.try_recv(), Ok(Job::CheckAlert(n)) if n == first));
        shell.resuming(Instant::now());
        assert_eq!(shell.check_alert(), None);
        assert!(jobs.try_recv().is_err());
        shell.defer_until.set(None);
        assert_ne!(first, shell.check_alert().unwrap());
    }

    #[test]
    fn resume_only_delays_notification_query_and_rejects_old_layout() {
        let shell = Shell::default();
        let now = Instant::now();
        shell.resuming(now);
        assert_eq!(shell.generation.get(), 1);
        let until = shell.defer_until.get();
        for cached in [None, Some(3)] {
            assert_eq!(
                notification_during_resume(
                    cached,
                    until,
                    now + Duration::from_millis(5999),
                    || panic!("queried during resume")
                ),
                cached
            );
            assert_eq!(
                notification_during_resume(cached, until, now + RESUME_GRACE, || Some(5)),
                Some(5)
            );
            assert_eq!(notification_during_resume(cached, None, now, || None), None);
        }
    }
}
