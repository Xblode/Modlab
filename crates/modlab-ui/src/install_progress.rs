//! Install progress for the interface: the Core and the game adapters report
//! `(done, total)` bytes through a plain callback; this turns it into the
//! `install://progress` event, throttled like `download://progress`.
//!
//! The event is not stored anywhere. The shell shows it in the mod's status
//! badge and forgets it when the command that was running returns.

use std::cell::Cell;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// Nothing is sent during this first stretch: an install that ends sooner
/// (a small archive, a rename) must not flash a percentage.
const QUIET_START: Duration = Duration::from_millis(400);
/// At most one event per this gap.
const MIN_GAP: Duration = Duration::from_millis(150);

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct InstallProgress {
    mod_id: i64,
    done: u64,
    total: u64,
}

/// Decides which samples become events. Owned by one callback, which is its
/// only caller.
pub(crate) struct Throttle {
    started: Instant,
    last_at: Cell<Option<Instant>>,
    last_percent: Cell<Option<u8>>,
}

impl Throttle {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            started: now,
            last_at: Cell::new(None),
            last_percent: Cell::new(None),
        }
    }

    /// `true` when this sample should be emitted: past the quiet start, the
    /// whole percent went up, and the last event is old enough.
    pub(crate) fn allow(&self, done: u64, total: u64, now: Instant) -> bool {
        if total == 0 || now.saturating_duration_since(self.started) < QUIET_START {
            return false;
        }
        let percent = (done.saturating_mul(100) / total).min(100) as u8;
        if self.last_percent.get().is_some_and(|last| percent <= last) {
            return false;
        }
        if let Some(last_at) = self.last_at.get() {
            if now.saturating_duration_since(last_at) < MIN_GAP {
                return false;
            }
        }
        self.last_at.set(Some(now));
        self.last_percent.set(Some(percent));
        true
    }
}

/// The callback to hand to `InstallJob::stage` / `InstallJob::prepare` for
/// one mod. Each step of an install makes its own reporter, so each runs
/// from 0 to 100 on its own.
pub(crate) fn reporter(app: &AppHandle, mod_id: i64) -> impl Fn(u64, u64) {
    let app = app.clone();
    let throttle = Throttle::new(Instant::now());
    move |done, total| {
        if throttle.allow(done, total, Instant::now()) {
            let _ = app.emit(
                "install://progress",
                InstallProgress {
                    mod_id,
                    done,
                    total,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn a_fast_install_sends_nothing() {
        let start = Instant::now();
        let gate = Throttle::new(start);
        assert!(!gate.allow(50, 100, at(start, 100)));
        assert!(!gate.allow(100, 100, at(start, 399)));
    }

    #[test]
    fn sends_when_the_percent_goes_up_and_the_gap_is_respected() {
        let start = Instant::now();
        let gate = Throttle::new(start);
        assert!(gate.allow(10, 100, at(start, 500)));
        // Same percent: no event, however late.
        assert!(!gate.allow(10, 100, at(start, 900)));
        // New percent but too soon after the last event.
        assert!(!gate.allow(11, 100, at(start, 600)));
        assert!(gate.allow(11, 100, at(start, 700)));
    }

    #[test]
    fn an_empty_job_has_no_percentage() {
        let start = Instant::now();
        let gate = Throttle::new(start);
        assert!(!gate.allow(0, 0, at(start, 1_000)));
    }
}
