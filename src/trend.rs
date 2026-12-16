// SPDX-License-Identifier: GPL-3.0-or-later
use chrono::TimeDelta;

use crate::estimate::Time;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    pub at: Time,
    pub percent: i32,
    pub mv: Option<i32>,
    pub source: Option<(u32, u32)>,
    pub query_mode: String,
    pub fallback_reason: Option<&'static str>,
    pub firmware_percent: Option<i32>,
    pub estimated_percent: Option<i32>,
    pub filtered_mv: Option<i32>,
    pub extrapolated_low: bool,
    pub charge_held: bool,
    pub sag_pending: bool,
    pub recovered: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Period {
    Hour,
    #[default]
    Day,
    Week,
    Month,
    All,
    Cycle,
}
impl Period {
    fn cutoff(self, now: Time, cycle_start: Option<Time>) -> Option<Time> {
        match self {
            Self::Hour => Some(now - TimeDelta::hours(1)),
            Self::Day => Some(now - TimeDelta::hours(24)),
            Self::Week => Some(now - TimeDelta::days(7)),
            Self::Month => Some(now - TimeDelta::days(30)),
            Self::All => None,
            Self::Cycle => cycle_start,
        }
    }

    fn gap(self) -> TimeDelta {
        match self {
            Self::Hour => TimeDelta::seconds(450),
            Self::Day => TimeDelta::minutes(45),
            Self::Month | Self::All => TimeDelta::hours(12),
            Self::Week | Self::Cycle => TimeDelta::hours(3),
        }
    }

    pub fn auto_scale(self) -> bool {
        matches!(self, Self::Hour | Self::Day | Self::Cycle)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Metric {
    #[default]
    Percent,
    Voltage,
}

impl Metric {
    fn value(self, point: &Point) -> Option<i32> {
        match self {
            Self::Percent => Some(point.percent),
            Self::Voltage => point.mv,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plot {
    pub samples: std::ops::Range<usize>,
    pub has_estimate: bool,
    pub firmware: Vec<Vec<(Time, i32)>>,
    pub segments: Vec<Vec<(Time, i32)>>,
    pub gaps: Vec<(Time, Time)>,
    pub time_range: Option<(Time, Time)>,
    pub had_samples: bool,
}

pub(crate) fn extremes(rows: &[Point]) -> Option<(i32, i32)> {
    let first = rows.first()?.percent;
    Some(rows.iter().fold((first, first), |(lo, hi), r| {
        (lo.min(r.percent), hi.max(r.percent))
    }))
}
pub(crate) fn sample_range(
    points: &[Point],
    period: Period,
    now: Time,
    cycle_start: Option<Time>,
) -> std::ops::Range<usize> {
    let end = points.partition_point(|p| p.at <= now);
    let start = match period.cutoff(now, cycle_start) {
        Some(cutoff) => points.partition_point(|p| p.at < cutoff).min(end),
        None if period == Period::Cycle => end,
        None => 0,
    };
    start..end
}

pub(crate) fn plot(
    points: &[Point],
    period: Period,
    metric: Metric,
    now: Time,
    cycle_start: Option<Time>,
) -> Plot {
    let samples = sample_range(points, period, now, cycle_start);
    let rows = &points[samples.clone()];
    let gaps = rows
        .windows(2)
        .filter(|pair| pair[1].at - pair[0].at > period.gap())
        .map(|pair| (pair[0].at, pair[1].at))
        .collect();
    let has_estimate =
        metric == Metric::Percent && rows.iter().any(|r| r.estimated_percent.is_some());
    let firmware = if has_estimate {
        segments(rows, period, |r| r.firmware_percent)
    } else {
        Vec::new()
    };
    Plot {
        samples,
        has_estimate,
        firmware,
        segments: segments(rows, period, |r| metric.value(r)),
        gaps,
        time_range: rows.first().zip(rows.last()).map(|(a, b)| (a.at, b.at)),
        had_samples: !rows.is_empty(),
    }
}

fn segments(
    rows: &[Point],
    period: Period,
    value: impl Fn(&Point) -> Option<i32>,
) -> Vec<Vec<(Time, i32)>> {
    let mut result = Vec::new();
    let mut segment = Vec::new();
    let mut last: Option<&Point> = None;
    for row in rows {
        let value = value(row);
        let discontinuity = last.is_some_and(|previous| {
            row.at - previous.at > period.gap()
                || previous.source.zip(row.source).is_some_and(|(a, b)| a != b)
        });
        if (discontinuity || value.is_none()) && !segment.is_empty() {
            result.push(std::mem::take(&mut segment));
        }
        if let Some(value) = value {
            segment.push((row.at, value));
        }
        last = Some(row);
    }
    if !segment.is_empty() {
        result.push(segment);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> Time {
        Time::parse_from_rfc3339("2026-12-11T23:04:00+08:00").unwrap() + TimeDelta::minutes(minutes)
    }

    fn point(minutes: i64, percent: i32) -> Point {
        Point {
            at: at(minutes),
            percent,
            mv: Some(3800 + percent),
            source: Some((0, 8)),
            query_mode: "auto".into(),
            fallback_reason: None,
            firmware_percent: Some(percent),
            estimated_percent: Some(percent),
            filtered_mv: Some(3800 + percent),
            extrapolated_low: false,
            charge_held: false,
            sag_pending: false,
            recovered: false,
        }
    }

    #[test]
    fn windows_keep_the_exact_cutoff_and_exclude_future_samples() {
        let rows = [
            point(-10_081, 80),
            point(-10_080, 78),
            point(-1_441, 70),
            point(-1_440, 68),
            point(-10, 65),
            point(1, 60),
        ];
        let values = |period| {
            plot(&rows, period, Metric::Percent, at(0), Some(at(-10)))
                .segments
                .into_iter()
                .flatten()
                .map(|(_, value)| value)
                .collect::<Vec<_>>()
        };
        assert_eq!(values(Period::Day), [68, 65]);
        assert_eq!(values(Period::Week), [78, 70, 68, 65]);
        assert_eq!(values(Period::Cycle), [65]);
    }

    #[test]
    fn gaps_use_the_view_threshold_and_do_not_connect_across_sleep() {
        let rows = [
            point(-500, 83),
            point(-455, 82),
            point(-409, 81),
            point(-229, 75),
            point(-48, 73),
            point(-47, 72),
        ];
        for metric in [Metric::Percent, Metric::Voltage] {
            let day = plot(&rows, Period::Day, metric, at(0), None);
            assert_eq!(
                day.gaps,
                [
                    (at(-455), at(-409)),
                    (at(-409), at(-229)),
                    (at(-229), at(-48))
                ]
            );
            assert_eq!(
                day.segments.iter().map(Vec::len).collect::<Vec<_>>(),
                [2, 1, 1, 2]
            );
            for period in [Period::Week, Period::Cycle] {
                let long = plot(&rows, period, metric, at(0), Some(at(-500)));
                assert_eq!(long.gaps, [(at(-229), at(-48))]);
                assert_eq!(
                    long.segments.iter().map(Vec::len).collect::<Vec<_>>(),
                    [4, 2]
                );
            }
        }
    }

    #[test]
    fn long_ranges_and_firmware_overlay_preserve_source_and_gap_boundaries() {
        let mut rows = [
            point(-43_201, 100),
            point(-43_200, 98),
            point(-61, 84),
            point(-60, 82),
            point(-40, 81),
        ];
        rows[4].firmware_percent = Some(75);
        assert_eq!(
            plot(&rows, Period::Hour, Metric::Percent, at(0), None).samples,
            3..5
        );
        let month = plot(&rows, Period::Month, Metric::Percent, at(0), None);
        assert_eq!(month.samples, 1..5);
        assert_eq!(month.gaps, [(at(-43_200), at(-61))]);
        assert_eq!(month.firmware.last().unwrap().last().unwrap().1, 75);
        assert_eq!(
            plot(&rows, Period::All, Metric::Percent, at(0), None).samples,
            0..5
        );
        for row in &mut rows {
            row.estimated_percent = None;
        }
        assert!(
            plot(&rows, Period::All, Metric::Percent, at(0), None)
                .firmware
                .is_empty()
        );
    }

    #[test]
    fn cycle_without_a_start_does_not_inherit_all_history() {
        let rows = [point(-40, 79), point(-10, 82), point(1, 90)];
        assert_eq!(
            plot(&rows, Period::Cycle, Metric::Percent, at(0), None).samples,
            2..2
        );
        let cycle = plot(&rows, Period::Cycle, Metric::Percent, at(0), Some(at(-40)));
        assert_eq!(extremes(&rows[cycle.samples]), Some((79, 82)));
        assert_eq!(extremes(&[]), None);
    }
    #[test]
    fn voltage_uses_raw_samples_and_leaves_missing_readings_blank() {
        let mut rows = [point(-4, 80), point(-3, 70), point(-2, 71), point(-1, 72)];
        rows[1].mv = None;
        rows[3].source = Some((0, 9));
        let voltage = plot(&rows, Period::Day, Metric::Voltage, at(0), None);
        assert_eq!(
            voltage.segments,
            [
                vec![(at(-4), 3880)],
                vec![(at(-2), 3871)],
                vec![(at(-1), 3872)]
            ]
        );
        assert!(voltage.gaps.is_empty());
        let percent = plot(&rows, Period::Day, Metric::Percent, at(0), None);
        assert_eq!(
            percent.segments.iter().map(Vec::len).collect::<Vec<_>>(),
            [3, 1]
        );
        assert!(plot(&rows[1..2], Period::Day, Metric::Voltage, at(0), None).had_samples);
        assert!(!plot(&[], Period::Day, Metric::Voltage, at(0), None).had_samples);
    }
}
