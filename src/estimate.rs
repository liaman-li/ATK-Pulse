// SPDX-License-Identifier: GPL-3.0-or-later
use chrono::{DateTime, FixedOffset, TimeDelta};

pub type Time = DateTime<FixedOffset>;
const ANCHORS: [(i32, i32); 15] = [
    (4340, 100),
    (4300, 95),
    (4255, 90),
    (4180, 82),
    (4105, 73),
    (4030, 64),
    (3960, 56),
    (3880, 47),
    (3820, 38),
    (3795, 32),
    (3770, 25),
    (3745, 19),
    (3722, 12),
    (3660, 5),
    (3500, 0),
];
const CHARGE_WINDOW: TimeDelta = TimeDelta::minutes(30);
const SETTLE_WINDOW: TimeDelta = TimeDelta::minutes(5);

fn percent_at(voltage: i32) -> i32 {
    if voltage >= ANCHORS[0].0 {
        return 100;
    }
    for pair in ANCHORS.windows(2) {
        let [(high_mv, high_pct), (low_mv, low_pct)] = [pair[0], pair[1]];
        if voltage >= low_mv {
            let fraction = f64::from(voltage - low_mv) / f64::from(high_mv - low_mv);
            // Python round() uses ties to even.
            return (f64::from(low_pct) + fraction * f64::from(high_pct - low_pct)).round_ties_even()
                as i32;
        }
    }
    0
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Estimate {
    pub filtered_mv: Option<i32>,
    pub estimated_percent: Option<i32>,
    pub charge_held: bool,
    pub sag_pending: bool,
    pub full_qualified: bool,
}

#[derive(Default)]
pub struct Estimator {
    filtered: Option<i32>,
    sag_pending: bool,
    rising_samples: u8,
    last_sample: Option<(Time, i32, i32)>,
    held_percent: Option<i32>,
    settling_sample: Option<(Time, i32)>,
}

impl Estimator {
    fn filter(&mut self, voltage: i32, link: Option<i32>) -> i32 {
        let Some(previous) = self.filtered else {
            self.filtered = Some(voltage);
            return voltage;
        };
        let filtered = if link == Some(1) || voltage >= previous + 25 {
            self.rising_samples = 0;
            self.sag_pending = false;
            voltage
        } else if voltage >= previous + 15 {
            self.rising_samples += 1;
            self.sag_pending = false;
            if self.rising_samples == 2 {
                self.rising_samples = 0;
                voltage
            } else {
                previous
            }
        } else {
            self.rising_samples = 0;
            if self.sag_pending {
                self.sag_pending = false;
                previous.min(voltage)
            } else if previous - voltage >= 25 {
                self.sag_pending = true;
                previous
            } else {
                previous.min(voltage)
            }
        };
        self.filtered = Some(filtered);
        filtered
    }

    pub fn step(
        &mut self,
        at: Time,
        voltage: Option<i32>,
        firmware_percent: i32,
        link: Option<i32>,
    ) -> Estimate {
        let Some(voltage) = voltage else {
            self.settling_sample = None;
            return Estimate {
                filtered_mv: None,
                estimated_percent: self.held_percent,
                charge_held: self.held_percent.is_some(),
                sag_pending: false,
                full_qualified: false,
            };
        };
        let filtered = self.filter(voltage, link);
        let full = firmware_percent == 100 && voltage.min(filtered) >= 4300;
        let percent = if full {
            100
        } else {
            percent_at(filtered).min(99)
        };
        if full {
            self.held_percent = None;
        } else if self.held_percent.is_none()
            && link == Some(1)
            && let Some((previous_at, previous_voltage, previous_percent)) = self.last_sample
            && at > previous_at
            && at - previous_at <= CHARGE_WINDOW
            && voltage - previous_voltage >= 50
            && previous_percent < 100
        {
            self.held_percent = Some(previous_percent);
        }

        if self.held_percent.is_none() || link != Some(0) {
            self.settling_sample = None;
        } else {
            match self.settling_sample {
                Some((since, stable_mv))
                    if at - since <= CHARGE_WINDOW && (voltage - stable_mv).abs() <= 20 =>
                {
                    if at - since >= SETTLE_WINDOW {
                        self.held_percent = None;
                        self.settling_sample = None;
                    }
                }
                _ => self.settling_sample = Some((at, voltage)),
            }
        }

        let display = self.held_percent.unwrap_or(percent);
        self.last_sample = Some((at, voltage, display));
        Estimate {
            filtered_mv: Some(filtered),
            estimated_percent: Some(display),
            charge_held: self.held_percent.is_some(),
            sag_pending: self.sag_pending,
            full_qualified: full,
        }
    }
}

/// Match the elapsed wall-clock basis of the desktop reference, including sleep.
pub fn daily_drain(start: Time, end: Time, drop: i32) -> String {
    let elapsed = end - start;
    if elapsed < TimeDelta::hours(1) || drop < 1 {
        return "样本积累中".into();
    }
    let daily = f64::from(drop) / (elapsed.as_seconds_f64() / 86400.0);
    format!("每日约 {daily:.1}%")
}

pub struct Cycle {
    pub start: Time,
    low_percent: i32,
    start_percent: i32,
    previous_percent: i32,
    previously_held: bool,
    reported: Option<ReportedStep>,
}

// A confirmed profile has at most one USB and one radio endpoint.
struct ReportedStep {
    at: Time,
    wired: bool,
    following_peak: bool,
}

impl Cycle {
    pub fn new(at: Time, percent: i32, held: bool) -> Self {
        Self {
            start: at,
            low_percent: percent,
            start_percent: percent,
            previous_percent: percent,
            previously_held: held,
            reported: None,
        }
    }

    pub fn start_percent(&self) -> i32 {
        self.start_percent
    }

    /// Return whether this sample started a new cycle, even if two timestamps coincide.
    pub fn step(&mut self, at: Time, display: i32, estimate: Estimate) -> bool {
        self.reported = None;
        if !estimate.charge_held && estimate.estimated_percent.is_some() {
            let full_recharge = estimate.full_qualified && display - self.low_percent >= 15;
            let partial_recharge = self.previously_held && display - self.previous_percent >= 15;
            if full_recharge || partial_recharge {
                *self = Self::new(at, display, false);
                return true;
            }
            self.low_percent = self.low_percent.min(display);
        }
        self.previous_percent = display;
        self.previously_held = estimate.charge_held;
        false
    }

    /// Firmware-only profiles follow a jump through its rising or flat samples.
    /// The four-hour limit applies to subsequent steps, not the initial jump.
    pub fn step_reported(&mut self, at: Time, percent: i32, wired: bool) -> bool {
        let delta = percent - self.previous_percent;
        let following_peak = self.reported.as_ref().is_some_and(|prev| {
            prev.wired == wired
                && (delta >= 15
                    || (prev.following_peak
                        && delta >= 0
                        && (TimeDelta::zero()..=TimeDelta::hours(4)).contains(&(at - prev.at))))
        });
        if following_peak {
            *self = Self::new(at, percent, false);
        }
        self.reported = Some(ReportedStep {
            at,
            wired,
            following_peak,
        });
        self.previous_percent = percent;
        self.previously_held = false;
        following_peak
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> Time {
        Time::parse_from_rfc3339("2026-12-11T00:00:00+08:00").unwrap() + TimeDelta::minutes(minutes)
    }

    #[test]
    fn wireless_small_rise_retains_each_historys_estimate() {
        for (previous, expected) in [(4303, 95), (4308, 96)] {
            let mut est = Estimator::default();
            est.step(at(0), Some(previous), 95, Some(0));
            let sample = est.step(at(120), Some(4308), 95, Some(0));
            assert_eq!(sample.filtered_mv, Some(previous));
            assert_eq!(sample.estimated_percent, Some(expected));
        }
    }
    #[test]
    fn sag_is_reported_only_while_confirming_a_voltage_drop() {
        let mut est = Estimator::default();
        assert!(!est.step(at(0), Some(4000), 60, Some(0)).sag_pending);
        let pending = est.step(at(1), Some(3975), 60, Some(0));
        assert!(pending.sag_pending);
        assert_eq!(pending.filtered_mv, Some(4000));
        assert!(!est.step(at(2), None, 60, Some(0)).sag_pending);
        let confirmed = est.step(at(3), Some(3974), 60, Some(0));
        assert!(!confirmed.sag_pending);
        assert_eq!(confirmed.filtered_mv, Some(3974));
    }

    #[test]
    fn voltage_and_firmware_must_both_qualify() {
        let mut est = Estimator::default();
        assert_eq!(
            est.step(at(0), Some(3831), 40, Some(0)).estimated_percent,
            Some(40)
        );
        let raised = est.step(at(5), Some(3995), 65, Some(1));
        assert_eq!(raised.filtered_mv, Some(3995));
        assert!(raised.charge_held);
        assert!(!est.step(at(10), Some(4358), 95, Some(1)).full_qualified);
        assert!(!est.step(at(15), Some(4299), 100, Some(1)).full_qualified);
        assert!(est.step(at(20), Some(4308), 100, Some(1)).full_qualified);
        assert_eq!(
            est.step(at(25), Some(4358), 95, Some(1)).estimated_percent,
            Some(99)
        );
    }

    #[test]
    fn partial_cycle_waits_for_settling_and_counts_retained_gain() {
        let mut est = Estimator::default();
        let mut cycle = Cycle::new(at(0), 20, false);
        for (t, mv, fw, link) in [
            (0, 3750, 30, 0),
            (5, 3900, 55, 1),
            (10, 4080, 70, 1),
            (11, 3990, 55, 0),
            (12, 3990, 55, 0),
            (16, 3990, 55, 0),
        ] {
            let estimate = est.step(at(t), Some(mv), fw, Some(link));
            cycle.step(at(t), estimate.estimated_percent.unwrap(), estimate);
            assert_eq!(cycle.start, if t < 16 { at(0) } else { at(16) });
        }
    }

    #[test]
    fn percent_rounds_half_to_even() {
        assert_eq!(percent_at(4320), 98);
        assert_eq!(percent_at(3682), 7);
    }
}
