//! Playing Skyrim: the whole launch behind the `GameAdapter` launch contract
//! (`modlab_core::game_adapter`), so the app and the CLI go through the very
//! same steps and USVFS and SKSE stay inside this crate.
//!
//! - **prepare**: SKSE through its manifest (checked, copied, journaled, under
//!   a guard that undoes it), a virtual filesystem (`usvfs::Vfs::create`),
//!   every enabled mod linked into it (the engine mod reduced to its `Data\`
//!   part), then the instance's own `plugins.txt` linked over the game's.
//!   Anything that fails undoes the steps before it.
//! - **start**: the SKSE loader, hooked, visible. The guard commits only once
//!   the process exists.
//! - **follow**: wait for the game to end, reporting the real processes
//!   USVFS has registered (the loader exits at once, the game is its child).
//! - **stop**: close exactly the processes it is given, nothing found by name.
//! - **finish**: a confirmed USVFS disconnect, then what SKSE's journals say.
//!
//! The SKSE files stay in the game folder between two games (decision of
//! 2026-11-30): the manifest is what brings them back out.

use crate::engine::{self, EngineInstallGuard};
use crate::{plugins, skse, SkyrimAdapter};
use modlab_core::game_adapter::{GameAdapter, LaunchContext};
use modlab_core::game_paths::resolve_slot;
use modlab_core::loadout::{self, LoadoutEntryRow};
use modlab_core::session::SessionReport;
use modlab_core::transaction::Transaction;
use modlab_core::Core;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// ModLab's own folder for what it did to the game's install root: the
/// manifest of copied engine files, the originals set aside, the files taken
/// back out (`engine`).
pub fn engine_store_dir(data_root: &Path) -> PathBuf {
    data_root.join("engine").join(SkyrimAdapter.id())
}

/// Where an instance's own `plugins.txt` lives: the data root, keyed by
/// loadout id like `mods/<id>` (a rename must not orphan it).
pub fn instance_plugins_txt(data_root: &Path, loadout_id: i64) -> PathBuf {
    data_root
        .join("loadouts")
        .join(loadout_id.to_string())
        .join("plugins.txt")
}

/// Where the game's install root and executable are, honouring the
/// Réglages → Jeux overrides. `None` when Skyrim is not installed.
pub fn install_paths(core: &Core) -> Option<(PathBuf, PathBuf)> {
    let root = resolve_slot(core, &SkyrimAdapter, "root")?;
    let exe =
        resolve_slot(core, &SkyrimAdapter, "exe").unwrap_or_else(|| root.join("SkyrimSE.exe"));
    Some((root, exe))
}

/// Everything a launch needs to know, read once. The same for every client.
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub loadout_id: i64,
    pub install_root: PathBuf,
    pub game_exe: PathBuf,
    pub data_dir: PathBuf,
    pub usvfs_dll: PathBuf,
    /// Every row of the branch, as stored.
    pub rows: Vec<LoadoutEntryRow>,
    /// The rows USVFS layers: the engine mod reduced to its `Data\` part.
    pub vfs_rows: Vec<LoadoutEntryRow>,
    /// Where SKSE writes its journals, when it can be located.
    pub log_dir: Option<PathBuf>,
    /// The plugin DLLs the branch provides, to spot the ones never looked at.
    pub expected_plugins: Vec<String>,
    pub engine_store: PathBuf,
    /// The instance's own `plugins.txt` (in the data root).
    pub instance_plugins_txt: PathBuf,
    /// The path Skyrim reads its `plugins.txt` from.
    pub game_plugins_txt: Option<PathBuf>,
    /// Deterministic per loadout: two branches never share a VFS session.
    pub instance_name: String,
}

impl LaunchPlan {
    /// Read the plan for `ctx`. A human override from Réglages → Jeux wins,
    /// and `ctx.options["usvfs_dll"]` (the CLI's argument) wins over both.
    pub fn build(ctx: &LaunchContext<'_>) -> Result<Self, String> {
        let core = ctx.core;
        let (install_root, game_exe) = install_paths(core)
            .ok_or_else(|| "Skyrim SE introuvable sur cette machine".to_string())?;
        let usvfs_dll = ctx
            .options
            .get("usvfs_dll")
            .and_then(|v| v.as_str())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| resolve_slot(core, &SkyrimAdapter, "usvfs_dll"))
            .ok_or_else(|| {
                "usvfs_x64.dll introuvable — installe MO2, ou renseigne son chemin dans \
                 Réglages → Jeux"
                    .to_string()
            })?;
        let data_dir = resolve_slot(core, &SkyrimAdapter, "data_dir")
            .unwrap_or_else(|| install_root.join("Data"));
        let rows = loadout::entries(core, ctx.loadout_id).map_err(|e| e.to_string())?;
        let vfs_rows = engine::virtual_rows(&rows);
        // SKSE writes its journals next to SkyrimPrefs.ini (Documents).
        let log_dir = resolve_slot(core, &SkyrimAdapter, "prefs_ini")
            .and_then(|p| p.parent().map(|d| d.join("SKSE")))
            .or_else(skse::find_log_dir);
        Ok(Self {
            loadout_id: ctx.loadout_id,
            expected_plugins: skse::expected_plugins(&vfs_rows),
            engine_store: engine_store_dir(ctx.data_root),
            instance_plugins_txt: instance_plugins_txt(ctx.data_root, ctx.loadout_id),
            game_plugins_txt: plugins::find_game_plugins_txt(),
            instance_name: instance_name_for(ctx.loadout_id),
            install_root,
            game_exe,
            data_dir,
            usvfs_dll,
            rows,
            vfs_rows,
            log_dir,
        })
    }
}

fn instance_name_for(loadout_id: i64) -> String {
    #[cfg(windows)]
    {
        crate::usvfs::instance_name(SkyrimAdapter.id(), loadout_id)
    }
    #[cfg(not(windows))]
    {
        format!("modlab-{}-{loadout_id}", SkyrimAdapter.id())
    }
}

fn journal(core: &Core, kind: &str, step: String) -> Result<(), String> {
    let mut tx = Transaction::new(core, kind);
    tx.step(step);
    tx.commit().map(|_| ()).map_err(|e| e.to_string())
}

/// SKSE, checked and put in place for this launch. The returned guard undoes
/// the copy (and what a crashed run left) when dropped without `commit`; a
/// journal that cannot be written drops it here, so nothing is left behind.
pub fn prepare_engine(core: &Core, plan: &LaunchPlan) -> Result<EngineInstallGuard, String> {
    let (report, _status) = skse::prepare_launch(
        &plan.rows,
        &plan.install_root,
        skse::read_exe_version(&plan.game_exe),
        &plan.engine_store,
    )?;
    let guard = EngineInstallGuard::after_install(
        plan.install_root.clone(),
        plan.engine_store.clone(),
        report.guarded(),
    );
    if !report.copied.is_empty()
        || !report.backed_up.is_empty()
        || !report.adopted.is_empty()
        || !report.swept.is_empty()
    {
        journal(
            core,
            "skyrim.engine",
            format!(
                "avant lancement : {} fichier(s) SKSE copié(s), {} mis de côté, {} repris d'un \
                 lancement interrompu, {} reste(s) de copie balayé(s)",
                report.copied.len(),
                report.backed_up.len(),
                report.adopted.len(),
                report.swept.len()
            ),
        )?;
    }
    Ok(guard)
}

/// The generic report of a finished session, from what SKSE's journals said.
/// `details` carries the SKSE facts the window shows (camelCase keys).
pub fn session_report(
    loadout_id: i64,
    report: skse::SessionReport,
    error: Option<String>,
    journal: Vec<String>,
) -> SessionReport {
    let mut out = SessionReport::new("skyrim", loadout_id, error, report.loader_notes);
    out.details = serde_json::json!({
        "logFound": report.log_found,
        "logFresh": report.log_fresh,
        "skseInitialized": report.skse_initialized,
        "skseVersion": report.skse_version,
        "initComplete": report.init_complete,
        "loaded": report.loaded,
        "rejected": report
            .rejected
            .iter()
            .map(|r| serde_json::json!({ "name": r.name, "reason": r.reason }))
            .collect::<Vec<_>>(),
        "notSeen": report.not_seen,
        "loaderLaunched": report.loader_launched,
    });
    out.journal = journal;
    out
}

/// If `mod_id` is Skyrim's engine mod (SKSE — recognised by its content, a
/// `skse64_loader.exe` at the top of its folder, never by its name), mirror
/// the enabled state it is about to take onto the real install root: only its
/// root files (loader, `skse64_*.dll`) are concerned, see `engine`. A no-op
/// for every other mod, every other game, and an archived (not yet
/// extracted) row. The launch also copies them when needed
/// (`prepare_engine`), so this is not the only way in. The host refuses it
/// while a game runs, before calling.
///
/// Returns a guard the caller must [`commit`](EngineInstallGuard::commit)
/// only after the Plan DB mutation succeeds. Drop without commit restores the
/// previous install-root state. `Ok(None)` means nothing was done on disk.
pub fn sync_engine_mod(
    core: &Core,
    data_root: &Path,
    loadout_id: i64,
    mod_id: i64,
    enabled: bool,
) -> Result<Option<EngineInstallGuard>, String> {
    let is_skyrim = loadout::list(core)
        .map_err(|e| e.to_string())?
        .into_iter()
        .any(|l| l.id == loadout_id && l.game_id == SkyrimAdapter.id());
    if !is_skyrim {
        return Ok(None);
    }
    let rows = loadout::entries(core, loadout_id).map_err(|e| e.to_string())?;
    let Some(row) = rows.into_iter().find(|r| r.mod_id == mod_id) else {
        return Ok(None);
    };
    if row.status != loadout::STATUS_INSTALLED || !engine::is_engine_content(&row.source_path) {
        return Ok(None);
    }
    let Some(install_root) = resolve_slot(core, &SkyrimAdapter, "root") else {
        return Ok(None);
    };
    let store = engine_store_dir(data_root);
    if enabled {
        // Same rule as at launch: a SKSE built for another game version is
        // never copied over the one the game folder already has.
        let game_version = install_paths(core).and_then(|(_, exe)| skse::read_exe_version(&exe));
        skse::check_engine_matches_game(&row.name, &row.source_path, game_version)?;
    }
    let (summary, guard) = if enabled {
        let report = engine::install_root_files(&row.source_path, &install_root, &store)
            .map_err(|e| e.to_string())?;
        let summary = format!(
            "SKSE : {} fichier(s) copié(s), {} mis de côté, {} déjà identique(s), {} repris",
            report.copied.len(),
            report.backed_up.len(),
            report.identical.len(),
            report.adopted.len()
        );
        let guard = EngineInstallGuard::after_install(install_root, store, report.guarded());
        (summary, guard)
    } else {
        let names = engine::engine_root_files(&row.source_path).map_err(|e| e.to_string())?;
        let report = engine::uninstall_root_files(&install_root, &store, Some(&names))
            .map_err(|e| e.to_string())?;
        let summary = format!(
            "SKSE : {} fichier(s) retiré(s), {} original(aux) remis, {} laissé(s) car modifié(s)",
            report.removed.len(),
            report.restored.len(),
            report.left_alone.len()
        );
        let guard = EngineInstallGuard::after_uninstall(
            install_root,
            store,
            row.source_path,
            report.removed,
        );
        (summary, guard)
    };
    // The journal is the last step: if it cannot be written the guard drops
    // here and puts the folder back.
    journal(core, "skyrim.engine", summary)?;
    Ok(Some(guard))
}

#[cfg(windows)]
pub(crate) use win::{finish, follow, prepare, start, stop};

#[cfg(windows)]
mod win {
    use super::*;
    use crate::usvfs::{self, Vfs};
    use modlab_core::game_adapter::{LaunchOutcome, PreparedLaunch, RunningGame};
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    /// A launch made ready: SKSE in place (under its guard) and the virtual
    /// filesystem connected and filled. Dropped before `start`, it undoes
    /// both (the guard puts the game folder back, the VFS disconnects).
    pub(crate) struct SkyrimPrepared {
        plan: LaunchPlan,
        // Declared before the guard so the VFS goes first on a drop.
        vfs: Vfs,
        engine_guard: EngineInstallGuard,
        notice: Option<String>,
    }

    impl PreparedLaunch for SkyrimPrepared {
        fn notice(&self) -> Option<String> {
            self.notice.clone()
        }
        fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
            self
        }
    }

    /// A started game: the VFS stays connected until `finish`.
    pub(crate) struct SkyrimRunning {
        vfs: Vfs,
        instance_name: String,
        started_at: SystemTime,
        log_dir: Option<PathBuf>,
        expected_plugins: Vec<String>,
        /// The real processes USVFS has registered, as last seen.
        pids: Vec<u32>,
        journal: Vec<String>,
    }

    impl RunningGame for SkyrimRunning {
        fn pids(&self) -> Vec<u32> {
            self.pids.clone()
        }
        fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    pub(crate) fn prepare(ctx: &LaunchContext<'_>) -> Result<Box<dyn PreparedLaunch>, String> {
        let plan = LaunchPlan::build(ctx)?;
        // SKSE first, and checked: a refusal costs nothing, no VFS exists yet.
        let engine_guard = prepare_engine(ctx.core, &plan)?;

        let mut vfs =
            Vfs::create(&plan.usvfs_dll, &plan.instance_name).map_err(|e| e.to_string())?;
        // Explicit disconnect on every Err after create: Drop alone cannot
        // confirm teardown, and a half-session must not linger.
        let fail = |vfs: &mut Vfs, why: String| {
            let _ = vfs.disconnect();
            why
        };
        if let Err(e) = journal(
            ctx.core,
            "skyrim.usvfs",
            format!("usvfs instance '{}' connected", plan.instance_name),
        ) {
            return Err(fail(&mut vfs, e));
        }
        if let Err(e) = usvfs::deploy_enabled_mods(&vfs, &plan.vfs_rows, &plan.data_dir) {
            return Err(fail(&mut vfs, e.to_string()));
        }
        // Skyrim loads only the plugins its `Plugins.txt` lists. Write the
        // instance's own (in the data root) and link it onto the game's path
        // for the hooked process only: the real AppData file is never touched.
        let Some(game_plugins_txt) = plan.game_plugins_txt.clone() else {
            return Err(fail(
                &mut vfs,
                "%LOCALAPPDATA% introuvable — impossible de lier plugins.txt".to_string(),
            ));
        };
        let game_ctx = plugins::GameContext {
            install_root: Some(plan.install_root.clone()),
            data_dir: Some(plan.data_dir.clone()),
        };
        let order = match usvfs::deploy_plugins_txt(
            &vfs,
            &plan.vfs_rows,
            &game_ctx,
            &plan.instance_plugins_txt,
            &game_plugins_txt,
        ) {
            Ok(o) => o,
            Err(e) => return Err(fail(&mut vfs, e.to_string())),
        };
        let (full, light) = order.active_counts();
        if let Err(e) = journal(
            ctx.core,
            "skyrim.plugins_txt",
            format!(
                "plugins.txt linked: {full} full + {light} light active, {} issue(s)",
                order.issues.len()
            ),
        ) {
            return Err(fail(&mut vfs, e));
        }
        Ok(Box::new(SkyrimPrepared {
            plan,
            vfs,
            engine_guard,
            notice: None,
        }))
    }

    pub(crate) fn start(prepared: Box<dyn PreparedLaunch>) -> Result<Box<dyn RunningGame>, String> {
        let prepared = prepared
            .into_any()
            .downcast::<SkyrimPrepared>()
            .map_err(|_| "Préparation de lancement inattendue pour Skyrim.".to_string())?;
        let SkyrimPrepared {
            plan,
            mut vfs,
            mut engine_guard,
            ..
        } = *prepared;
        let loader = plan.install_root.join(engine::LOADER_FILE);
        let started_at = SystemTime::now();
        // The id returned is the loader's: it exits as soon as it has started
        // the game, so it is not the game and is not followed.
        if let Err(e) =
            vfs.launch_hooked_visible(&format!("\"{}\"", loader.display()), &plan.install_root)
        {
            let _ = vfs.disconnect();
            return Err(e.to_string()); // the guard undoes the SKSE copy
        }
        engine_guard.commit();
        Ok(Box::new(SkyrimRunning {
            vfs,
            instance_name: plan.instance_name,
            started_at,
            log_dir: plan.log_dir,
            expected_plugins: plan.expected_plugins,
            pids: Vec::new(),
            journal: Vec::new(),
        }))
    }

    pub(crate) fn follow(
        running: &mut dyn RunningGame,
        stop: &AtomicBool,
        on_pids: &mut dyn FnMut(&[u32]),
    ) -> Result<LaunchOutcome, String> {
        let running = running
            .as_any_mut()
            .downcast_mut::<SkyrimRunning>()
            .ok_or_else(|| "Partie inattendue pour Skyrim.".to_string())?;
        let SkyrimRunning { vfs, pids, .. } = running;
        let result = vfs.wait_for_session_end_tracking(
            Duration::from_millis(500),
            Duration::from_secs(60),
            Some(stop),
            &mut |now| {
                *pids = now.to_vec();
                on_pids(now);
            },
        );
        let (stopped, error) = match result {
            Ok(()) => (false, None),
            Err(usvfs::UsvfsError::SessionStopRequested) => (true, None),
            Err(e) => (false, Some(e.to_string())),
        };
        if stopped || error.is_some() {
            // The wait ended without the game having gone (a stop, a lost
            // registration, a read error): look once more so the host knows
            // exactly which processes are really still there, and neither
            // closes nor forgets anything else.
            if let Ok(now) = vfs.tracked_pids() {
                let alive: Vec<u32> = now
                    .into_iter()
                    .filter(|p| {
                        usvfs::remember_process(*p);
                        usvfs::process_pid_alive(*p)
                    })
                    .collect();
                *pids = alive.clone();
                on_pids(&alive);
            }
        }
        Ok(LaunchOutcome {
            stopped,
            exit_code: None,
            error,
        })
    }

    /// Close exactly `pids` (their trees). Nothing is looked up by name; a
    /// process that is already gone is not a problem; ModLab's own id never
    /// is a target. A number is only closed while it is still the very
    /// process ModLab saw under it (same creation time): a recycled PID, or
    /// one whose identity was never recorded, is left alone.
    pub(crate) fn stop(pids: &[u32]) -> Vec<String> {
        let mut problems = Vec::new();
        for &pid in pids {
            if pid == 0 || pid == std::process::id() || !usvfs::process_pid_alive(pid) {
                continue;
            }
            if !usvfs::process_pid_is_remembered(pid) {
                problems.push(format!(
                    "Le processus {pid} n'a pas pu être reconnu : laissé ouvert."
                ));
                continue;
            }
            match std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .status()
            {
                Ok(s) if s.success() => {}
                Ok(_) => problems.push(format!(
                    "Impossible de fermer le processus {pid} (déjà arrêté ou accès refusé)."
                )),
                Err(e) => problems.push(format!("taskkill : {e}")),
            }
        }
        problems
    }

    pub(crate) fn finish(
        running: Box<dyn RunningGame>,
        outcome: LaunchOutcome,
        loadout_id: i64,
    ) -> SessionReport {
        let Ok(running) = running.into_any().downcast::<SkyrimRunning>() else {
            return SessionReport::new(
                "skyrim",
                loadout_id,
                Some("Partie inattendue pour Skyrim.".to_string()),
                Vec::new(),
            );
        };
        let SkyrimRunning {
            mut vfs,
            instance_name,
            started_at,
            log_dir,
            expected_plugins,
            mut journal,
            ..
        } = *running;
        let mut problem = outcome.error.clone();

        // After a stop, the processes are being closed by the host right now:
        // give them a moment to go before asking USVFS to confirm.
        if outcome.stopped {
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline
                && vfs
                    .tracked_pids()
                    .is_ok_and(|p| p.iter().any(|pid| usvfs::process_pid_alive(*pid)))
            {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        // Explicit, verified disconnect rather than leaving it to `Drop`:
        // `Drop` can't propagate an error, so a teardown that silently fails
        // there could leave a stale session for the next launch to collide with.
        match vfs.disconnect() {
            Ok(()) => journal.push(format!(
                "usvfs instance '{instance_name}' disconnected (confirmed)"
            )),
            Err(e) => {
                journal.push(format!(
                    "usvfs instance '{instance_name}' disconnect FAILED: {e}"
                ));
                problem.get_or_insert_with(|| e.to_string());
            }
        }

        let skse_report = match &log_dir {
            Some(dir) => skse::read_session_report(dir, started_at, &expected_plugins),
            None => skse::SessionReport::default(),
        };
        session_report(loadout_id, skse_report, problem, journal)
    }
}

#[cfg(test)]
#[path = "launch_tests.rs"]
mod launch_tests;
