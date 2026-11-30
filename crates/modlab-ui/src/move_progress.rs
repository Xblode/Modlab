//! Progress of a move (an instance folder or the whole data root) for the
//! interface. The Core reports bytes through plain callbacks; this turns them
//! into events, throttled like `install://progress`:
//!
//! - `data-move://progress`: `{ phase, done, total }`, phase being `copy`,
//!   `verify` or `database`.
//! - `instance-move://progress`: `{ loadoutId, phase, done, total }`, phase
//!   being `copy` or `verify`.
//!
//! `done` and `total` are bytes over the whole job (copy then check), so one
//! bar can follow them; `phase` is the label to show. Nothing is stored: the
//! shell forgets the event when the command that was running returns.

use std::time::Instant;

use modlab_core::data_move::DataPhase;
use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::install_progress::Throttle;

/// The name of a phase on the wire.
pub(crate) fn phase_name(phase: DataPhase) -> &'static str {
    match phase {
        DataPhase::Copy => "copy",
        DataPhase::Verify => "verify",
        DataPhase::Database => "database",
    }
}

/// `copy` for the first third of a job's bytes (the copy), `verify` after
/// (the two hashes): the engine's tally counts the three passes together.
pub(crate) fn phase_of(done: u64, total: u64) -> DataPhase {
    if done.saturating_mul(3) <= total {
        DataPhase::Copy
    } else {
        DataPhase::Verify
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct DataMoveProgress {
    phase: &'static str,
    done: u64,
    total: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct InstanceMoveProgress {
    loadout_id: i64,
    phase: &'static str,
    done: u64,
    total: u64,
}

/// The callback for `modlab_core::data_move`.
pub(crate) fn data_reporter(app: &AppHandle) -> impl Fn(DataPhase, u64, u64) {
    let app = app.clone();
    let throttle = Throttle::new(Instant::now());
    move |phase, done, total| {
        // The database step is two events at most: never held back.
        if phase == DataPhase::Database || throttle.allow(done, total, Instant::now()) {
            let _ = app.emit(
                "data-move://progress",
                DataMoveProgress {
                    phase: phase_name(phase),
                    done,
                    total,
                },
            );
        }
    }
}

/// The callback for `modlab_core::instance_move`.
pub(crate) fn instance_reporter(app: &AppHandle, loadout_id: i64) -> impl Fn(u64, u64) {
    let app = app.clone();
    let throttle = Throttle::new(Instant::now());
    move |done, total| {
        if throttle.allow(done, total, Instant::now()) {
            let _ = app.emit(
                "instance-move://progress",
                InstanceMoveProgress {
                    loadout_id,
                    phase: phase_name(phase_of(done, total)),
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

    #[test]
    fn the_first_third_is_the_copy_and_the_rest_the_check() {
        assert_eq!(phase_of(0, 300), DataPhase::Copy);
        assert_eq!(phase_of(100, 300), DataPhase::Copy);
        assert_eq!(phase_of(101, 300), DataPhase::Verify);
        assert_eq!(phase_of(300, 300), DataPhase::Verify);
        assert_eq!(phase_name(DataPhase::Database), "database");
    }
}
