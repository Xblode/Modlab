//! Starts the Core's background pass over the archives already on disk
//! (`modlab_core::archives::run_pass`) once the app is up, and stops it when the
//! app closes. All the logic is in the Core; this only gives it a thread, the
//! three facts only the host knows (the app is closing, a game is running, a
//! transfer is under way) and a way to tell the interface to read again.

use modlab_core::archives::{self, Control};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

use crate::AppState;

/// How long closing the app waits for the pass to notice it must stop. It
/// checks between two 64 KiB reads, so this is a ceiling, not an expectation.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// Managed next to [`AppState`]: the stop flag and the end-of-pass signal.
#[derive(Default)]
pub struct ReconcileTask {
    stop: AtomicBool,
    /// True while the pass is between its start and its end (it also waits
    /// there during a game). Emptying the trash is refused meanwhile: the pass
    /// moves duplicates to the trash and may need one back.
    running: AtomicBool,
    done: Mutex<Option<Receiver<()>>>,
}

impl ReconcileTask {
    /// Is the background pass over the archives still going?
    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

/// Run the pass on its own thread, at low priority. Called once, when the app
/// is set up (the Core is open and `AppState` is managed).
pub fn start(app: &AppHandle) {
    let (finished, done) = mpsc::channel();
    if let Some(task) = app.try_state::<ReconcileTask>() {
        if let Ok(mut slot) = task.done.lock() {
            *slot = Some(done);
        }
        // Raised before the thread exists: no gap in which a caller sees « idle ».
        task.running.store(true, Ordering::SeqCst);
    }
    let app = app.clone();
    let for_thread = app.clone();
    let spawned = std::thread::Builder::new()
        .name("archives-reconcile".to_string())
        .spawn(move || {
            run(&for_thread);
            if let Some(task) = for_thread.try_state::<ReconcileTask>() {
                task.running.store(false, Ordering::SeqCst);
            }
            let _ = finished.send(());
        });
    if let Err(e) = spawned {
        eprintln!("[archives] passe de fond non démarrée : {e}");
        if let Some(task) = app.try_state::<ReconcileTask>() {
            task.running.store(false, Ordering::SeqCst);
        }
    }
}

/// The app is closing: ask the pass to stop and give it a moment to do so.
/// What it did is journaled by the pass itself; the rest resumes next time.
pub fn shutdown(app: &AppHandle) {
    let Some(task) = app.try_state::<ReconcileTask>() else {
        return;
    };
    task.stop.store(true, Ordering::SeqCst);
    let done = task.done.lock().ok().and_then(|mut slot| slot.take());
    if let Some(done) = done {
        let _ = done.recv_timeout(STOP_WAIT);
    }
}

fn run(app: &AppHandle) {
    let (Some(state), Some(task)) = (
        app.try_state::<AppState>(),
        app.try_state::<ReconcileTask>(),
    ) else {
        return;
    };
    if state.game_running.load(Ordering::SeqCst) {
        eprintln!(
            "[archives] une partie est en cours : la vérification des archives attend sa fin"
        );
    }
    let game_running = || state.game_running.load(Ordering::SeqCst);
    // A poisoned list is read as "a transfer may be running": nothing is judged.
    let live_transfer = |download_id: i64| {
        state.in_flight.lock().map_or(true, |list| {
            list.iter().any(|t| t.download_id == download_id)
        })
    };
    let control = Control::new(&task.stop)
        .pause_while(&game_running)
        .live_transfers(&live_transfer)
        .background_mode(&set_background_mode);
    match archives::run_pass(&state.core, &state.data_root, &control) {
        Ok(report) => {
            if !report.is_empty() {
                eprintln!(
                    "[archives] {} hachée(s), {} doublon(s) fusionné(s), {} coupée(s), {} introuvable(s), \
                     {} mod(s) resté(s) en téléchargement réglé(s){}",
                    report.hashed,
                    report.merged.len(),
                    report.cut.len(),
                    report.missing.len(),
                    report.promoted.len() + report.to_redownload.len(),
                    if report.interrupted {
                        " (passe interrompue, elle reprendra)"
                    } else {
                        ""
                    }
                );
                let _ = app.emit("archives://reconciled", ());
            }
        }
        Err(e) => eprintln!("[archives] passe de fond arrêtée : {e}"),
    }
}

/// Windows "background mode" for this thread, only while the pass reads a file
/// (low CPU priority and a very low disk priority, so reading gigabytes never
/// slows the interface). It is off again before the pass takes the database
/// lock, so a wait for the lock never happens at low priority.
#[cfg(windows)]
fn set_background_mode(on: bool) {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        THREAD_MODE_BACKGROUND_END,
    };
    let mode = if on {
        THREAD_MODE_BACKGROUND_BEGIN
    } else {
        THREAD_MODE_BACKGROUND_END
    };
    // SAFETY: only the current thread's own handle is used.
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), mode) } {
        eprintln!("[archives] mode arrière-plan non changé ({on}) : {e}");
    }
}

#[cfg(not(windows))]
fn set_background_mode(_on: bool) {}
