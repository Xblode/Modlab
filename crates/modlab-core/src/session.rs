//! The life of one game session: the single owner of « is a game running,
//! which one, on which branch and instance, which processes, was a stop asked,
//! what did the last one report ».
//!
//! The Core never knows a game: a session holds a game id as an opaque string,
//! and every rule here reads only ids. Hosts (the Tauri app, the CLI) keep one
//! [`Session`] and go through it; nobody owns a private « game running » flag.
//!
//! States: `Free` -> `Preparing` (access taken, the game is being made ready)
//! -> `Running` (the game process exists) -> `Stopping` (a stop was asked) ->
//! `Free`. Only one session at a time, whatever the game (the single access).
//! The way back to `Free` is the drop of the [`SessionGuard`] returned by
//! [`Session::begin`], so every exit (error, early return, panic) frees it.

use crate::loadout;
use crate::Core;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

/// What a launch answers when a stop came before the game was started.
pub const LAUNCH_CANCELLED: &str = "Lancement annulé.";

/// Where the one session is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// No game: nothing holds the access.
    Free,
    /// The access is taken, the game is being made ready (nothing runs yet).
    Preparing,
    /// The game process exists and is followed.
    Running,
    /// A stop was asked; the session ends when the game has gone.
    Stopping,
}

/// Who holds the access, while someone does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub state: SessionState,
    /// The adapter's game id, opaque to the Core.
    pub game_id: String,
    /// The branch being played.
    pub loadout_id: i64,
    /// The instance that branch belongs to.
    pub instance_id: i64,
}

/// What a finished session says, the same shape for every game. The fields
/// that only one game has go in `details`, which the host of that game reads
/// back; the Core never looks inside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionReport {
    /// Which kind of session it was (« skyrim », « minecraft », a game's own
    /// word for a test launch...). A label for the window.
    pub kind: String,
    pub loadout_id: i64,
    /// Unix time in milliseconds.
    pub ended_at: u64,
    /// A problem while following the session, if any.
    pub error: Option<String>,
    /// Short lines worth showing the human (notices, loader notes, log tail).
    pub notes: Vec<String>,
    /// Game-specific facts, opaque to the Core.
    pub details: serde_json::Value,
    /// Steps the game's teardown did, for the host to journal (the adapter
    /// has no database at that point). Empty for a game that has none.
    #[serde(default)]
    pub journal: Vec<String>,
}

impl SessionReport {
    /// A report stamped with the current time and no details.
    pub fn new(kind: &str, loadout_id: i64, error: Option<String>, notes: Vec<String>) -> Self {
        let ended_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        Self {
            kind: kind.to_string(),
            loadout_id,
            ended_at,
            error,
            notes,
            details: serde_json::Value::Null,
            journal: Vec::new(),
        }
    }
}

#[derive(Default)]
struct Inner {
    info: Option<SessionInfo>,
    pids: Vec<u32>,
}

/// The one session of a host. Cheap to build, `Sync`.
#[derive(Default)]
pub struct Session {
    inner: Mutex<Inner>,
    stop: AtomicBool,
    last: Mutex<Option<SessionReport>>,
}

/// A poisoned lock (a panic while holding it) must never wedge the session
/// in a state nobody can leave: take the data back.
fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take the single access for `loadout_id` (of `instance_id`, playing
    /// `game_id`). Refused when any session — of any game — already holds it.
    /// The returned guard puts the session back to `Free` when dropped.
    pub fn begin(
        &self,
        game_id: &str,
        loadout_id: i64,
        instance_id: i64,
    ) -> Result<SessionGuard<'_>, String> {
        let mut inner = locked(&self.inner);
        if inner.info.is_some() {
            return Err("Une partie est déjà en cours.".to_string());
        }
        inner.info = Some(SessionInfo {
            state: SessionState::Preparing,
            game_id: game_id.to_string(),
            loadout_id,
            instance_id,
        });
        inner.pids.clear();
        self.stop.store(false, Ordering::SeqCst);
        Ok(SessionGuard {
            session: self,
            lock: None,
        })
    }

    /// [`begin`](Self::begin), reading the game and the instance of the
    /// branch from the database.
    pub fn begin_for_loadout(
        &self,
        core: &Core,
        loadout_id: i64,
    ) -> Result<SessionGuard<'_>, String> {
        let branch = loadout::list(core)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|l| l.id == loadout_id)
            .ok_or_else(|| format!("branche {loadout_id} introuvable"))?;
        self.begin(&branch.game_id, loadout_id, branch.instance_id)
    }

    /// [`begin_for_loadout`](Self::begin_for_loadout), and also across
    /// processes: ModLab's window and its command line keep one lock file
    /// (`game-session.lock`) in the data root, held by the OS for as long as
    /// the returned guard lives (and released by the OS if the process dies,
    /// so a crash leaves nothing stale). A game started by one is refused by
    /// the other.
    pub fn begin_for_loadout_locked(
        &self,
        core: &Core,
        data_root: &Path,
        loadout_id: i64,
    ) -> Result<SessionGuard<'_>, String> {
        let mut guard = self.begin_for_loadout(core, loadout_id)?;
        guard.lock = Some(lock_data_root(data_root)?);
        Ok(guard)
    }

    pub fn state(&self) -> SessionState {
        locked(&self.inner)
            .info
            .as_ref()
            .map_or(SessionState::Free, |i| i.state)
    }

    /// True from the moment the access is taken until the guard is dropped.
    pub fn is_active(&self) -> bool {
        self.state() != SessionState::Free
    }

    pub fn info(&self) -> Option<SessionInfo> {
        locked(&self.inner).info.clone()
    }

    /// True while a session runs on `instance_id` (any branch of it). Another
    /// instance's session, or none, does not count.
    pub fn is_on_instance(&self, instance_id: i64) -> bool {
        locked(&self.inner)
            .info
            .as_ref()
            .is_some_and(|i| i.instance_id == instance_id)
    }

    /// True while a session runs on the instance `loadout_id` belongs to.
    /// An unknown branch, another instance or no session: `false`.
    pub fn is_on_loadout_instance(&self, core: &Core, loadout_id: i64) -> Result<bool, String> {
        if !self.is_active() {
            return Ok(false);
        }
        let instance = loadout::list(core)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|l| l.id == loadout_id)
            .map(|l| l.instance_id);
        Ok(instance.is_some_and(|id| self.is_on_instance(id)))
    }

    /// The common rule: refuse `what` (a French end of sentence, « les mods
    /// ne peuvent pas être désinstallés avant sa fin. ») while a session runs
    /// on the instance `loadout_id` belongs to. Another instance, another
    /// game, no session, or an unknown branch: allowed.
    pub fn refuse_if_session_on(
        &self,
        core: &Core,
        loadout_id: i64,
        what: &str,
    ) -> Result<(), String> {
        if self.is_on_loadout_instance(core, loadout_id)? {
            return Err(format!("Une partie est en cours : {what}"));
        }
        Ok(())
    }

    /// Refuse `what` (French end of sentence) while a session of `game_id`
    /// runs, whatever its instance: for a file the game owns outside any
    /// instance (its settings file, rewritten when the game quits). Another
    /// game or no session: allowed.
    pub fn refuse_if_game_running(&self, game_id: &str, what: &str) -> Result<(), String> {
        let running = locked(&self.inner)
            .info
            .as_ref()
            .is_some_and(|i| i.game_id == game_id);
        if running {
            return Err(format!("Une partie est en cours : {what}"));
        }
        Ok(())
    }

    /// The flag the session thread polls; raised by [`request_stop`](Self::request_stop).
    pub fn stop_flag(&self) -> &AtomicBool {
        &self.stop
    }

    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Ask the running session to end. `false` when none is running.
    pub fn request_stop(&self) -> bool {
        let mut inner = locked(&self.inner);
        let Some(info) = inner.info.as_mut() else {
            return false;
        };
        info.state = SessionState::Stopping;
        self.stop.store(true, Ordering::SeqCst);
        true
    }

    /// Start the game with `start(prepared)` unless a stop was asked while it
    /// was being made ready: then `prepared` is dropped (which puts back what
    /// preparing changed), nothing starts, and [`LAUNCH_CANCELLED`] is the
    /// answer. The flag is read as late as possible, right before the start.
    pub fn start_unless_stopped<P, R>(
        &self,
        prepared: P,
        start: impl FnOnce(P) -> Result<R, String>,
    ) -> Result<R, String> {
        if self.stop_requested() {
            drop(prepared);
            return Err(LAUNCH_CANCELLED.to_string());
        }
        start(prepared)
    }

    /// Block until none of the followed processes is alive any more
    /// (`is_alive` answers for one PID, with the caller's own identity check).
    /// For a session whose follow ended while a process it tracks still runs
    /// (the follow failed, or a stop did not reach it): the session must not
    /// be freed as if the game were over. `on_waiting` is told the live
    /// processes once, the first time some remain. A stop asked again meanwhile
    /// is the host's business (it closes them); this only watches.
    pub fn wait_until_tracked_gone(
        &self,
        is_alive: &dyn Fn(u32) -> bool,
        poll: std::time::Duration,
        on_waiting: &mut dyn FnMut(&[u32]),
    ) {
        let mut told = false;
        loop {
            let alive: Vec<u32> = self
                .tracked_pids()
                .into_iter()
                .filter(|p| is_alive(*p))
                .collect();
            if alive.is_empty() {
                return;
            }
            if !told {
                told = true;
                on_waiting(&alive);
            }
            std::thread::sleep(poll);
        }
    }

    /// The processes ModLab started for this session (and only those).
    pub fn tracked_pids(&self) -> Vec<u32> {
        locked(&self.inner).pids.clone()
    }

    /// The last finished session's report, kept for a reloaded window.
    pub fn last_report(&self) -> Option<SessionReport> {
        locked(&self.last).clone()
    }

    pub fn set_last_report(&self, report: SessionReport) {
        *locked(&self.last) = Some(report);
    }

    /// If the session is live but every tracked process is gone, raise the
    /// stop flag so the thread following the game wakes up. Does nothing with
    /// no tracked process (a game that tracks none cannot look stale).
    /// `is_alive` answers for one PID. Returns whether the flag was raised.
    pub fn reconcile_stale(&self, is_alive: &dyn Fn(u32) -> bool) -> bool {
        let pids = {
            let inner = locked(&self.inner);
            if inner.info.is_none() {
                return false;
            }
            inner.pids.clone()
        };
        if pids.is_empty() || pids.iter().any(|p| is_alive(*p)) {
            return false;
        }
        self.stop.store(true, Ordering::SeqCst);
        true
    }
}

/// Name of the cross-process lock file in the data root.
pub const SESSION_LOCK_FILE: &str = "game-session.lock";

/// What another process holding the game lock is told.
pub const SESSION_LOCKED: &str =
    "Une partie est déjà en cours (lancée par ModLab ou par sa ligne de commande).";

fn lock_data_root(data_root: &Path) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(data_root).map_err(|e| e.to_string())?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(data_root.join(SESSION_LOCK_FILE))
        .map_err(|e| e.to_string())?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(SESSION_LOCKED.to_string()),
        Err(std::fs::TryLockError::Error(e)) => Err(e.to_string()),
    }
}

/// Proof that this holder has the single access. Dropping it — on success, on
/// an error return, or while a panic unwinds — frees the session and clears
/// the tracked processes and the stop flag. The last report is kept.
pub struct SessionGuard<'a> {
    session: &'a Session,
    /// The cross-process lock, released with the guard (the OS drops it).
    lock: Option<std::fs::File>,
}

impl SessionGuard<'_> {
    /// The game process exists: `Preparing` -> `Running`.
    pub fn set_running(&self) {
        if let Some(info) = locked(&self.session.inner).info.as_mut() {
            if info.state == SessionState::Preparing {
                info.state = SessionState::Running;
            }
        }
    }

    /// Follow one more process (the game, its launcher...).
    pub fn track_pid(&self, pid: u32) {
        let mut inner = locked(&self.session.inner);
        if !inner.pids.contains(&pid) {
            inner.pids.push(pid);
        }
    }

    /// Replace the followed processes by the ones the game has right now
    /// (a launcher that exited drops out, so its recycled id is never hit).
    pub fn set_pids(&self, pids: &[u32]) {
        locked(&self.session.inner).pids = pids.to_vec();
    }

    /// The branch this session plays.
    pub fn loadout_id(&self) -> i64 {
        locked(&self.session.inner)
            .info
            .as_ref()
            .map_or(0, |i| i.loadout_id)
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        let mut inner = locked(&self.session.inner);
        inner.info = None;
        inner.pids.clear();
        self.session.stop.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_session_at_a_time_whatever_the_game() {
        let s = Session::new();
        assert_eq!(s.state(), SessionState::Free);
        let first = s.begin("a", 1, 10).unwrap();
        assert_eq!(s.state(), SessionState::Preparing);
        let refused = s.begin("b", 2, 20).err().expect("refused");
        assert_eq!(refused, "Une partie est déjà en cours.");
        // The refused attempt took nothing from the running one.
        assert_eq!(s.info().unwrap().loadout_id, 1);
        drop(first);
        assert_eq!(s.state(), SessionState::Free);
        drop(s.begin("b", 2, 20).unwrap());
    }

    #[test]
    fn the_guard_frees_the_session_on_error_and_on_panic() {
        let s = Session::new();
        fn early(s: &Session, fail: bool) -> Result<(), String> {
            let _g = s.begin("a", 1, 10)?;
            if fail {
                return Err("preparation failed".into());
            }
            Ok(())
        }
        assert!(early(&s, true).is_err());
        assert!(!s.is_active());
        assert!(early(&s, false).is_ok());
        assert!(!s.is_active());

        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let g = s.begin("a", 1, 10).unwrap();
            g.track_pid(42);
            s.request_stop();
            panic!("boom");
        }));
        assert!(caught.is_err());
        assert!(!s.is_active());
        assert!(s.tracked_pids().is_empty(), "pids cleared");
        assert!(!s.stop_requested(), "stop flag lowered");
        // And it can be taken again.
        drop(s.begin("a", 1, 10).unwrap());
    }

    #[test]
    fn states_follow_the_life_of_the_session() {
        let s = Session::new();
        assert!(!s.request_stop(), "nothing to stop");
        let g = s.begin("a", 1, 10).unwrap();
        g.set_running();
        assert_eq!(s.state(), SessionState::Running);
        assert!(s.request_stop());
        assert_eq!(s.state(), SessionState::Stopping);
        assert!(s.stop_requested());
        // `set_running` does not undo a stop.
        g.set_running();
        assert_eq!(s.state(), SessionState::Stopping);
        drop(g);
        assert!(!s.stop_requested());
    }

    #[test]
    fn a_new_session_starts_with_a_clean_slate() {
        let s = Session::new();
        let g = s.begin("a", 1, 10).unwrap();
        g.track_pid(7);
        g.track_pid(7);
        g.track_pid(8);
        assert_eq!(s.tracked_pids(), vec![7, 8]);
        s.request_stop();
        drop(g);
        let g = s.begin("a", 2, 20).unwrap();
        assert!(s.tracked_pids().is_empty());
        assert!(!s.stop_requested());
        assert_eq!(g.loadout_id(), 2);
    }

    #[test]
    fn set_pids_replaces_what_was_followed() {
        let s = Session::new();
        let g = s.begin("a", 1, 10).unwrap();
        g.track_pid(7);
        g.set_pids(&[8, 9]);
        assert_eq!(s.tracked_pids(), vec![8, 9]);
        g.set_pids(&[]);
        assert!(s.tracked_pids().is_empty());
    }

    #[test]
    fn a_session_is_on_its_own_instance_only() {
        let s = Session::new();
        assert!(!s.is_on_instance(10));
        let _g = s.begin("a", 1, 10).unwrap();
        assert!(s.is_on_instance(10));
        assert!(!s.is_on_instance(11));
    }

    #[test]
    fn stale_means_tracked_processes_all_gone() {
        let s = Session::new();
        assert!(!s.reconcile_stale(&|_| false), "no session");
        let g = s.begin("a", 1, 10).unwrap();
        assert!(!s.reconcile_stale(&|_| false), "no tracked pid: not stale");
        g.track_pid(1);
        g.track_pid(2);
        assert!(!s.reconcile_stale(&|p| p == 2), "one is alive");
        assert!(!s.stop_requested());
        assert!(s.reconcile_stale(&|_| false));
        assert!(s.stop_requested());
        // Only nudges: the session is still held and the pids remembered.
        assert!(s.is_active());
        assert_eq!(s.tracked_pids(), vec![1, 2]);
    }

    #[test]
    fn a_stop_before_the_start_means_the_game_never_starts() {
        let s = Session::new();
        let g = s.begin("a", 1, 10).unwrap();
        // Not stopped: it starts, with what it was given.
        assert_eq!(s.start_unless_stopped(5, |p| Ok(p + 1)), Ok(6));

        // Stopped while preparing: `start` is never called, `prepared` is
        // dropped (undone), the answer says nothing was launched.
        struct Undo(std::sync::Arc<AtomicBool>);
        impl Drop for Undo {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let undone = std::sync::Arc::new(AtomicBool::new(false));
        s.request_stop();
        let called = std::cell::Cell::new(false);
        let answer = s.start_unless_stopped(Undo(undone.clone()), |_| {
            called.set(true);
            Ok(())
        });
        assert_eq!(answer, Err(LAUNCH_CANCELLED.to_string()));
        assert!(!called.get(), "the game was not started");
        assert!(undone.load(Ordering::SeqCst), "the preparation was undone");
        // The session is still the caller's to release.
        assert!(s.is_active());
        drop(g);
        assert!(!s.is_active());
    }

    #[test]
    fn the_session_is_held_while_a_followed_process_is_still_alive() {
        let s = Session::new();
        let g = s.begin("a", 1, 10).unwrap();
        g.set_pids(&[7, 8]);
        let alive = std::sync::atomic::AtomicI32::new(3);
        let told = std::cell::RefCell::new(Vec::new());
        // 7 dies at once, 8 only after three looks.
        s.wait_until_tracked_gone(
            &|p| p == 8 && alive.fetch_sub(1, Ordering::SeqCst) > 0,
            std::time::Duration::from_millis(1),
            &mut |now| told.borrow_mut().push(now.to_vec()),
        );
        assert_eq!(
            *told.borrow(),
            vec![vec![8]],
            "told once, with the live ones"
        );
        assert!(
            alive.load(Ordering::SeqCst) < 1,
            "it waited for the last one"
        );
        // Nothing tracked: returns at once.
        g.set_pids(&[]);
        s.wait_until_tracked_gone(&|_| true, std::time::Duration::from_millis(1), &mut |_| {
            panic!("nothing to wait for")
        });
    }

    #[test]
    fn a_second_process_is_refused_while_the_lock_is_held() {
        let core = Core::open_in_memory().unwrap();
        let main = loadout::create_instance(&core, "any", "Pack").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let app = Session::new();
        let held = app
            .begin_for_loadout_locked(&core, dir.path(), main.id)
            .unwrap();
        // Another process (here: another Session on the same data root).
        let cli = Session::new();
        assert_eq!(
            cli.begin_for_loadout_locked(&core, dir.path(), main.id)
                .err()
                .as_deref(),
            Some(SESSION_LOCKED)
        );
        assert!(!cli.is_active(), "the refused one holds nothing");
        drop(held);
        assert!(cli
            .begin_for_loadout_locked(&core, dir.path(), main.id)
            .is_ok());
    }
    #[test]
    fn the_last_report_survives_the_session() {
        let s = Session::new();
        assert!(s.last_report().is_none());
        let g = s.begin("a", 1, 10).unwrap();
        s.set_last_report(SessionReport::new("a", 1, None, vec!["n".into()]));
        drop(g);
        let r = s.last_report().unwrap();
        assert_eq!((r.kind.as_str(), r.loadout_id), ("a", 1));
        assert_eq!(r.notes, vec!["n".to_string()]);
    }

    #[test]
    fn a_game_wide_refusal_is_limited_to_that_game() {
        let s = Session::new();
        assert!(s.refuse_if_game_running("a", "x.").is_ok(), "no session");
        let g = s.begin("a", 1, 10).unwrap();
        assert_eq!(
            s.refuse_if_game_running("a", "plus tard.").unwrap_err(),
            "Une partie est en cours : plus tard."
        );
        assert!(s.refuse_if_game_running("b", "x.").is_ok());
        drop(g);
        assert!(s.refuse_if_game_running("a", "x.").is_ok());
    }

    #[test]
    fn the_refusal_is_limited_to_the_instance_being_played() {
        let core = Core::open_in_memory().unwrap();
        let main = loadout::create_instance(&core, "any", "Pack").unwrap();
        let side = loadout::create_branch(&core, main.id, "Side").unwrap();
        let other = loadout::create_instance(&core, "any", "Other").unwrap();
        let s = Session::new();
        assert!(
            s.refuse_if_session_on(&core, main.id, "x.").is_ok(),
            "no session"
        );

        let g = s.begin_for_loadout(&core, main.id).unwrap();
        assert_eq!(s.info().unwrap().instance_id, main.instance_id);
        for id in [main.id, side.id] {
            assert_eq!(
                s.refuse_if_session_on(&core, id, "les mods ne bougent pas.")
                    .unwrap_err(),
                "Une partie est en cours : les mods ne bougent pas."
            );
        }
        assert!(s.refuse_if_session_on(&core, other.id, "x.").is_ok());
        assert!(s.refuse_if_session_on(&core, 9999, "x.").is_ok(), "unknown");
        drop(g);
        assert!(s.refuse_if_session_on(&core, main.id, "x.").is_ok());
        assert_eq!(
            s.begin_for_loadout(&core, 9999).err().as_deref(),
            Some("branche 9999 introuvable")
        );
        assert!(!s.is_active());
    }
}
