// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::time::{Duration, Instant};

pub(super) const TIMER: usize = 13;
pub(super) enum Trigger {
    Reading,
    Timer,
    Allowed(usize),
}
const RETRIES: [u64; 2] = [30, 60];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Alert {
    submitted: bool,
    failures: usize,
    due: Option<Instant>,
    probe: Option<usize>,
}

impl Alert {
    pub(super) fn deferred(&self) -> bool {
        self.due.is_some() && (self.failures == 0 || self.probe.is_some())
    }

    fn cancel(&mut self) {
        self.due = None;
        self.probe = None;
    }

    // A reply from an earlier profile, power session or canceled timer is obsolete.
    fn allowed(&mut self, ticket: usize) -> bool {
        if self.probe != Some(ticket) {
            return false;
        }
        self.cancel();
        true
    }

    // Only a new, usable reading can end a low-battery episode. Cached values
    // and charge transients cancel a pending attempt without rearming the latch.
    pub(super) fn ready(&mut self, prefs: Preferences, s: &Snapshot, now: Instant) -> bool {
        if !prefs.alerts {
            *self = Self::default();
            return false;
        }
        let Some(percent) = s
            .display_percent
            .filter(|_| s.status == "success" && !s.cached && !s.charge_held)
        else {
            self.cancel();
            return false;
        };
        if percent >= prefs.threshold + 5 {
            *self = Self::default();
        }
        if percent > prefs.threshold {
            self.cancel();
            return false;
        }
        !self.submitted && self.failures <= RETRIES.len() && self.due.is_none_or(|at| now >= at)
    }

    fn attempt(&mut self, now: Instant, fullscreen: bool, send: impl FnOnce() -> bool) {
        if fullscreen {
            self.due = Some(now + Duration::from_secs(15));
        } else if send() {
            self.submitted = true;
            self.due = None;
        } else {
            self.due = RETRIES
                .get(self.failures)
                .map(|&seconds| now + Duration::from_secs(seconds));
            self.failures += 1;
        }
    }
}

impl App {
    pub(super) fn cancel_alert_timer(&self, hwnd: HWND) {
        let mut state = self.alert.get();
        if state.due.is_some() && !hwnd.is_null() {
            unsafe {
                KillTimer(hwnd, TIMER);
            }
        }
        state.cancel();
        self.alert.set(state);
    }

    pub(super) fn reset_alert(&self, hwnd: HWND) {
        self.cancel_alert_timer(hwnd);
        self.alert.set(Alert::default());
    }

    pub(super) fn check_alert(&self, hwnd: HWND, trigger: Trigger) {
        let mut state = self.alert.get();
        let checked = match trigger {
            Trigger::Timer if state.due.is_none() => return,
            Trigger::Allowed(id) => {
                if !state.allowed(id) {
                    return;
                }
                true
            }
            _ => false,
        };
        let now = Instant::now();
        let prefs = self.configuration.borrow().prefs;
        let message = {
            let sample = self.snapshot.borrow();
            if state.ready(prefs, &sample, now) {
                sample
                    .display_percent
                    .map(|p| tray::alert_message(&sample, p))
            } else {
                None
            }
        };
        if let Some(message) = message {
            state.probe = None;
            // While the background check is outstanding, the 15-second timer
            // is also the fallback for a busy shell or a dropped reply.
            let defer =
                !checked && self.shell.get().is_some() && self.panel().quiet_fullscreen.get();
            if defer && let Some(shell) = self.shell.get() {
                state.probe = shell.check_alert();
            }
            state.attempt(now, defer, || {
                self.send_notice(hwnd, "ATK 鼠标低电量", &message)
            });
            if !defer && !state.submitted {
                if let Some(shell) = self.shell.get() {
                    shell.alert_failed(state.failures);
                }
                if state.due.is_none() {
                    self.notice.set(Some("低电提醒提交失败，请检查系统通知"));
                }
            }
        }
        if state.due != self.alert.get().due {
            self.cancel_alert_timer(hwnd);
            if let Some(due) = state.due {
                let ms = due.saturating_duration_since(Instant::now()).as_millis() as u32 + 1;
                if unsafe { SetTimer(hwnd, TIMER, ms, None) } == 0 {
                    // The next valid sample will retry, even if Windows has no timer slots.
                    state.cancel();
                }
            }
        }
        self.alert.set(state);
    }

    pub(super) fn send_notice(&self, hwnd: HWND, title: &str, message: &str) -> bool {
        self.alert_host.set(true);
        self.reconcile_indicator(hwnd, None, self.badge_light.get());
        // Smoke runs still exercise tray registration and button dispatch, without a desktop balloon.
        let ok = if self.demo.is_some() && self.store.is_some() {
            self.tray.is_present()
        } else {
            self.tray.alert(hwnd, title, message)
        };
        if !ok || unsafe { SetTimer(hwnd, ALERT_HOST, 4000, None) } == 0 {
            self.alert_host.set(false);
            self.sync_indicator(hwnd);
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(percent: i32) -> Snapshot {
        Snapshot {
            status: "success",
            display_percent: Some(percent),
            ..Default::default()
        }
    }

    #[test]
    fn fresh_only_and_five_point_hysteresis() {
        let mut state = Alert::default();
        let prefs = Preferences::default();
        let now = Instant::now();
        let mut low = sample(20);
        low.cached = true;
        assert!(!state.ready(prefs, &low, now));
        low.cached = false;
        low.charge_held = true;
        assert!(!state.ready(prefs, &low, now));
        low.charge_held = false;
        assert!(state.ready(prefs, &low, now));
        state.attempt(now, false, || true);
        for percent in [20, 21, 24, 19] {
            assert!(!state.ready(prefs, &sample(percent), now));
        }
        let mut transient = sample(90);
        transient.charge_held = true;
        assert!(!state.ready(prefs, &transient, now));
        assert!(!state.ready(prefs, &low, now));
        assert!(!state.ready(prefs, &sample(25), now));
        assert!(state.ready(prefs, &low, now));
        state.attempt(now, false, || true);
        assert!(!state.ready(
            Preferences {
                alerts: false,
                ..prefs
            },
            &low,
            now
        ));
        assert_eq!(state, Alert::default());
    }

    #[test]
    fn deferred_alert_uses_latest_sample_and_never_consumes_a_retry() {
        let mut state = Alert::default();
        let prefs = Preferences::default();
        let now = Instant::now();
        let later = now + Duration::from_secs(15);
        state.attempt(now, true, || panic!("must not send in a game"));
        assert_eq!(state.failures, 0);
        assert!(!state.ready(prefs, &sample(15), now));
        assert!(state.ready(prefs, &sample(14), later));
        state.attempt(later, false, || true);
        assert!(!state.ready(prefs, &sample(14), later));
        for s in [
            sample(21),
            Snapshot {
                cached: true,
                ..sample(10)
            },
            Snapshot {
                charge_held: true,
                ..sample(10)
            },
            Snapshot {
                status: "timeout",
                ..sample(10)
            },
        ] {
            let mut pending = Alert::default();
            pending.attempt(now, true, || false);
            assert!(!pending.ready(prefs, &s, later));
            assert_eq!(pending.due, None);
        }
    }

    #[test]
    fn late_shell_reply_cannot_release_a_different_alert() {
        let mut state = Alert {
            probe: Some(4),
            due: Some(Instant::now()),
            ..Alert::default()
        };
        assert!(!state.allowed(3));
        assert_eq!(state.probe, Some(4));
        assert!(state.allowed(4));
        assert!(!state.allowed(4));
        state.probe = Some(5);
        state.cancel();
        assert!(!state.allowed(5));
        state.probe = Some(6);
        assert!(!state.ready(Preferences::default(), &sample(21), Instant::now()));
        assert!(!state.allowed(6));
    }

    #[test]
    fn suspension_invalidates_inflight_fullscreen_result() -> Result<()> {
        let (_, rx) = mpsc::channel();
        let app = App::new(&Mode::Demo, rx)?;
        for (message, code) in [(power::MESSAGE, 506), (WM_POWERBROADCAST, 4)] {
            app.snapshot.replace(sample(15));
            app.alert.set(Alert {
                due: Some(Instant::now()),
                probe: Some(9),
                ..Alert::default()
            });
            app.power_event(null_mut(), message, code);
            assert_eq!(app.alert.get(), Alert::default());
            app.check_alert(null_mut(), Trigger::Allowed(9));
            assert_eq!(app.alert.get(), Alert::default());
        }
        Ok(())
    }

    #[test]
    fn submission_failures_are_bounded_and_do_not_count_as_delivery() {
        let prefs = Preferences::default();
        let mut now = Instant::now();
        let mut state = Alert::default();
        for seconds in [30, 60] {
            assert!(state.ready(prefs, &sample(10), now));
            state.attempt(now, false, || false);
            assert!(!state.submitted);
            now += Duration::from_secs(seconds);
            assert!(!state.ready(prefs, &sample(10), now - Duration::from_secs(1)));
        }
        assert!(state.ready(prefs, &sample(10), now));
        let mut recovered = state;
        recovered.attempt(now, false, || true);
        assert!(recovered.submitted && recovered.due.is_none());
        state.attempt(now, false, || false);
        assert!(!state.submitted && state.due.is_none());
        assert!(!state.ready(prefs, &sample(10), now + Duration::from_secs(600)));
        assert!(!state.ready(prefs, &sample(25), now));
        assert!(state.ready(prefs, &sample(10), now));
    }
}
