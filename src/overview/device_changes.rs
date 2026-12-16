// SPDX-License-Identifier: GPL-3.0-or-later
//! Device broadcasts are synchronous. The window only records a deadline,
//! and the HID worker waits on it alongside the normal sampling deadline.
use super::Wake;
use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::{Duration, Instant},
};

const QUIET: Duration = Duration::from_secs(4);
const HOTPLUG: u64 = 1 << 63;

pub(super) struct DeviceChanges {
    start: Instant,
    // Microseconds since start, zero when idle. Publish the deadline and
    // priority together so draining a batch cannot lose a later arrival.
    pending: AtomicU64,
}

impl DeviceChanges {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            pending: AtomicU64::new(0),
        }
    }

    pub fn clear(&self) {
        self.pending.store(0, Relaxed);
    }

    // Only the first event in a burst needs to interrupt recv_timeout.
    pub fn push(&self, now: Instant, hotplug: bool) -> bool {
        let due = (now.duration_since(self.start) + QUIET).as_micros() as u64;
        self.pending.try_update(Relaxed, Relaxed, |old| {
            Some(due | if hotplug { HOTPLUG } else { old & HOTPLUG })
        }) == Ok(0)
    }

    fn deadline(&self, value: u64) -> Instant {
        self.start + Duration::from_micros(value & !HOTPLUG)
    }

    pub fn next(&self, sample: Instant) -> Instant {
        let value = self.pending.load(Relaxed);
        if value == 0 {
            sample
        } else {
            sample.min(self.deadline(value))
        }
    }

    pub fn take_due(&self, now: Instant) -> Option<Wake> {
        let value = self.pending.load(Relaxed);
        if value == 0 || now < self.deadline(value) {
            return None;
        }
        self.pending
            .compare_exchange(value, 0, Relaxed, Relaxed)
            .ok()?;
        Some(if value & HOTPLUG != 0 {
            Wake::Hotplug
        } else {
            Wake::Device
        })
    }

    // A scheduled scan may see the receiver before the four seconds expire.
    // Keep the topology check, but don't force a second query for that arrival.
    pub fn observed_return(&self, scan_started: Instant) {
        let value = self.pending.load(Relaxed);
        if value & HOTPLUG != 0 && self.deadline(value) <= scan_started + QUIET {
            let _ = self
                .pending
                .compare_exchange(value, value & !HOTPLUG, Relaxed, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_extend_only_device_deadline_and_keep_hotplug_priority() {
        let changes = DeviceChanges::new();
        let t = changes.start;
        assert!(changes.push(t, false));
        assert!(!changes.push(t + Duration::from_secs(1), true));
        for _ in 0..100 {
            assert!(!changes.push(t + Duration::from_secs(2), false));
        }
        assert_eq!(changes.next(t + QUIET), t + QUIET);
        assert!(changes.take_due(t + QUIET).is_none());
        let due = t + Duration::from_secs(6);
        assert_eq!(changes.next(t + Duration::from_secs(300)), due);
        assert!(matches!(changes.take_due(due), Some(Wake::Hotplug)));
        assert!(changes.take_due(due).is_none());
        assert!(changes.push(due, true));
        changes.clear();
        assert!(changes.take_due(due + QUIET).is_none());
    }

    #[test]
    fn scan_covers_only_arrivals_before_it_started() {
        let changes = DeviceChanges::new();
        let t = changes.start;
        changes.push(t, true);
        changes.observed_return(t);
        assert!(matches!(changes.take_due(t + QUIET), Some(Wake::Device)));
        changes.push(t + Duration::from_secs(1), true);
        changes.observed_return(t);
        assert!(matches!(
            changes.take_due(t + QUIET * 2),
            Some(Wake::Hotplug)
        ));
    }
}
