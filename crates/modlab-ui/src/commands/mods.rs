#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use modlab_ai::{diagnose, llm_phrase, rules_answer, LoadoutFacts, ModFact};
#[allow(unused_imports)]
use modlab_core::dependencies::{self, DependencyScan};
#[allow(unused_imports)]
use modlab_core::game_adapter::{
    fuse_path, DependencyMod, GameAdapter, GameSection, ModDependencyReport, PathKind,
    ResolvedDependency, SlotPath, ToolClassifyQuery,
};
#[allow(unused_imports)]
use modlab_core::{conflicts, download, install_flow, loadout, transaction, Core};
#[allow(unused_imports)]
use modlab_game_minecraft::MinecraftAdapter;
#[allow(unused_imports)]
use modlab_game_skyrim::fomod;
#[allow(unused_imports)]
use modlab_game_skyrim::fomod_wizard::{self, FomodModuleDto};
#[allow(unused_imports)]
use modlab_game_skyrim::installer::ArchiveShape;
#[allow(unused_imports)]
use modlab_game_skyrim::plugins;
#[allow(unused_imports)]
use modlab_game_skyrim::vanilla;
#[allow(unused_imports)]
use modlab_game_skyrim::SkyrimAdapter;
#[allow(unused_imports)]
use serde::Serialize;
#[allow(unused_imports)]
use std::path::{Component, Path, PathBuf};
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, Ordering};
#[allow(unused_imports)]
use std::sync::Mutex;
#[allow(unused_imports)]
#[cfg(windows)]
use std::time::{Duration, SystemTime};
#[allow(unused_imports)]
use tauri::{Emitter, Manager, State};

/// Activer / Désactiver. Same Core orchestration for every game
/// (`mod_lifecycle::set_enabled`); the host keeps what only it knows: the
/// mod's busy claim, a running Minecraft session, and the SKSE copy in the
/// game folder (guard → Core → commit).
#[tauri::command]
pub(crate) fn set_mod_enabled(
    state: State<AppState>,
    loadout_id: i64,
    mod_id: i64,
    enabled: bool,
) -> Result<Vec<ModRowDto>, String> {
    run_set_enabled(&state, loadout_id, mod_id, enabled)
}

/// The body of `set_mod_enabled`, without the Tauri wrapper.
pub(crate) fn run_set_enabled(
    state: &AppState,
    loadout_id: i64,
    mod_id: i64,
    enabled: bool,
) -> Result<Vec<ModRowDto>, String> {
    let _busy = state.claim_mod(mod_id)?;
    let core = state.core.lock().map_err(|e| e.to_string())?;
    // Renaming a jar under a running JVM fails on Windows; refuse early.
    refuse_during_minecraft_session(&core, state, loadout_id, "activés ou désactivés")?;
    // Disk under RAII guard; commit only after the Core succeeds so a failed
    // set_enabled never leaves the install root out of sync.
    let mut guard = sync_engine_mod_direct_install(&core, state, loadout_id, mod_id, enabled)?;
    modlab_core::mod_lifecycle::set_enabled(
        &core,
        registry(),
        &state.data_root,
        loadout_id,
        mod_id,
        enabled,
    )
    .map_err(|e| e.to_string())?;
    if let Some(g) = guard.as_mut() {
        g.commit();
    }
    entries_dto(&core, loadout_id)
}

/// Change the priority order: move `mod_ids` so the block lands at index `to`
/// of the list (the last mod wins conflicts). Transactional in the Core.
#[tauri::command]
pub(crate) fn move_mods(
    state: State<AppState>,
    loadout_id: i64,
    mod_ids: Vec<i64>,
    to: usize,
) -> Result<Vec<ModRowDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    loadout::move_mods(&core, loadout_id, &mod_ids, to).map_err(|e| e.to_string())?;
    entries_dto(&core, loadout_id)
}

/// File walk of every enabled mod. The database lock is dropped before the
/// walk, and the walk itself runs off the UI thread.
#[tauri::command]
pub(crate) async fn get_loadout_conflicts(
    app: tauri::AppHandle,
    loadout_id: i64,
) -> Result<conflicts::ConflictSummary, String> {
    off_ui(move || {
        let rows = virtual_rows_of(&app, loadout_id)?;
        Ok(conflicts::summary_for_entries(&rows))
    })
    .await
}

/// The loadout's rows as the game will see them. The database lock is held
/// only for the read.
fn virtual_rows_of(
    app: &tauri::AppHandle,
    loadout_id: i64,
) -> Result<Vec<loadout::LoadoutEntryRow>, String> {
    let state = app.state::<AppState>();
    let core = state.core.lock().map_err(|e| e.to_string())?;
    registry()
        .virtual_entries(&core, loadout_id)
        .map_err(|e| e.to_string())
}

async fn dependency_reports(
    app: tauri::AppHandle,
    loadout_id: i64,
) -> Result<Vec<ModDependencyReport>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let scan = {
            let core = state.core.lock().map_err(|e| e.to_string())?;
            DependencyScan::gather(&core, loadout_id).map_err(|e| e.to_string())?
        };
        Ok(scan.resolve(registry()))
    })
    .await
}

/// Dependencies of the active branch, from that game's adapter.
/// Read-only. Recalculated when a mod is enabled or disabled, same as conflicts.
/// An empty list means the adapter found nothing to report — not that the
/// scan was skipped.
#[tauri::command]
pub(crate) async fn get_loadout_dependencies(
    app: tauri::AppHandle,
    loadout_id: i64,
) -> Result<Vec<ModDependencyReport>, String> {
    dependency_reports(app, loadout_id).await
}

/// Dependencies of one mod. Same computation as [`get_loadout_dependencies`].
#[tauri::command]
pub(crate) async fn mod_dependencies(
    app: tauri::AppHandle,
    loadout_id: i64,
    mod_id: i64,
) -> Result<Vec<ResolvedDependency>, String> {
    let reports = dependency_reports(app, loadout_id).await?;
    Ok(dependencies::for_mod(&reports, mod_id))
}

/// Config files of one mod, read from its own folder. Read-only.
/// An unknown mod, an archive not yet extracted, or a folder with no
/// config file returns an empty list — not an error.
/// The folder walk runs off the UI thread, after the database lock is dropped.
#[tauri::command]
pub(crate) async fn mod_config_files(
    app: tauri::AppHandle,
    loadout_id: i64,
    mod_id: i64,
) -> Result<Vec<modlab_core::mod_config::ModConfigFile>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let rows = {
            let core = state.core.lock().map_err(|e| e.to_string())?;
            loadout::entries(&core, loadout_id).map_err(|e| e.to_string())?
        };
        modlab_core::mod_config::for_mod(&rows, &state.data_root, mod_id)
            .map_err(|e| format!("lecture des fichiers de config : {e}"))
    })
    .await
}

/// The Répertoire tab: every path the enabled mods provide, resolved to
/// whichever one wins — logically "what Data/ looks like", without needing
/// a live USVFS session to ask the real one. Read-only (Lecture tier, §7.2).
#[tauri::command]
pub(crate) fn loadout_directory(
    state: State<AppState>,
    loadout_id: i64,
) -> Result<Vec<conflicts::DirectoryEntry>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let rows = registry()
        .virtual_entries(&core, loadout_id)
        .map_err(|e| e.to_string())?;
    Ok(conflicts::merged_view_for_entries(&rows))
}

/// Whether the branch's game declares this page. A page that belongs to
/// one game answers with an empty list for a branch of another game.
pub(crate) fn has_page(core: &Core, loadout_id: i64, section: GameSection) -> Result<bool, String> {
    Ok(adapter_for_loadout(core, loadout_id)?
        .is_some_and(|adapter| adapter.capabilities().sections.contains(&section)))
}

/// The Plugins tab: the load order ModLab will hand the game at launch —
/// computed from the enabled mods' plugins (winner of each conflict), with
/// masters first and missing masters reported. Read-only (Lecture tier,
/// §7.2): nothing is written here, `launch_skse` writes `plugins.txt`.
#[tauri::command]
pub(crate) fn loadout_plugins(
    state: State<AppState>,
    loadout_id: i64,
) -> Result<plugins::PluginsView, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    if !has_page(&core, loadout_id, GameSection::Plugins)? {
        return Ok(plugins::view_of(&plugins::LoadOrder::default()));
    }
    let rows = registry()
        .virtual_entries(&core, loadout_id)
        .map_err(|e| e.to_string())?;
    Ok(plugins::loadout_view(&core, &rows))
}

/// The Archives tab: the merged view filtered to the game's archive files.
/// Which files exist and which mod provides each, not an inventory of what
/// is packed inside them.
#[tauri::command]
pub(crate) fn loadout_archives(
    state: State<AppState>,
    loadout_id: i64,
) -> Result<Vec<conflicts::DirectoryEntry>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    if !has_page(&core, loadout_id, GameSection::Archives)? {
        return Ok(Vec::new());
    }
    let rows = registry()
        .virtual_entries(&core, loadout_id)
        .map_err(|e| e.to_string())?;
    Ok(modlab_game_skyrim::bsa::list_archives(&rows))
}

/// Read-only (Lecture tier, §7.2). An empty list — missing saves folder or
/// none written yet — is not an error, same rule `minecraft_content` follows.
#[tauri::command]
pub(crate) fn skyrim_saves(
    state: State<AppState>,
) -> Result<Vec<modlab_game_skyrim::saves::SaveFile>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    Ok(resolve_slot(&core, &SkyrimAdapter, "saves_dir")
        .map(|dir| modlab_game_skyrim::saves::list_saves(&dir))
        .unwrap_or_default())
}

#[tauri::command]
pub(crate) fn set_mod_category(
    state: State<AppState>,
    mod_id: i64,
    category: Option<String>,
) -> Result<(), String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let cleaned = category.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let patch = match cleaned {
        Some(value) => modlab_core::mod_meta::Patch {
            category: Some(value.to_string()),
            ..modlab_core::mod_meta::Patch::default()
        },
        None => modlab_core::mod_meta::Patch {
            clear_category: true,
            ..modlab_core::mod_meta::Patch::default()
        },
    };
    // `user` is the top provenance layer: a later automatic fill cannot replace it.
    modlab_core::mod_meta::apply_layer(
        &core,
        mod_id,
        modlab_core::mod_meta::Layer::User,
        &patch,
        &[],
        false,
    )
    .map_err(|e| e.to_string())
}

/// The active game's fixed category list. The shell does not keep a copy.
#[tauri::command]
pub(crate) fn game_categories(
    game_id: String,
) -> Result<Vec<modlab_core::game_adapter::GameCategory>, String> {
    Ok(crate::adapter_by_id(&game_id)
        .map(|adapter| adapter.categories().to_vec())
        .unwrap_or_default())
}

#[tauri::command]
pub(crate) fn rename_mod(
    state: State<AppState>,
    mod_id: i64,
    loadout_id: i64,
    name: String,
) -> Result<Vec<ModRowDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    download::rename(&core, mod_id, &name).map_err(|e| e.to_string())?;
    entries_dto(&core, loadout_id)
}

/// Replay filename and local archive metadata on one mod. Info calls this
/// when it opens, so a mod filed under its download name picks up the
/// parsed title without a separate button.
#[tauri::command]
pub(crate) fn refresh_mod_metadata(
    state: State<AppState>,
    mod_id: i64,
    loadout_id: i64,
) -> Result<Vec<ModRowDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    crate::refresh_mod_metadata(&core, loadout_id, mod_id)?;
    entries_dto(&core, loadout_id)
}

/// Supprimer: the mod and, once no instance uses it, its archive. The installed
/// files and the archive go to the data root's trash (never deleted); the line
/// is hidden but its sheet and link stay in the library. Same Core
/// orchestration for every game (`mod_lifecycle::remove`).
/// Runs off the UI thread; the database lock is held for the whole call.
#[tauri::command]
pub(crate) async fn delete_mod(
    app: tauri::AppHandle,
    mod_id: i64,
    loadout_id: i64,
) -> Result<Vec<ModRowDto>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        run_delete(&state, mod_id, loadout_id)
    })
    .await
}

/// The body of `delete_mod`, without the Tauri wrapper. The host keeps what
/// only it knows: the mod's busy claim, a running Minecraft session, and the
/// SKSE copy in the game folder (taken out before the Core moves the mod's
/// folder, put back if the Core fails).
pub(crate) fn run_delete(
    state: &AppState,
    mod_id: i64,
    loadout_id: i64,
) -> Result<Vec<ModRowDto>, String> {
    let _busy = state.claim_mod(mod_id)?;
    let core = state.core.lock().map_err(|e| e.to_string())?;
    refuse_during_minecraft_session(&core, state, loadout_id, "supprimés")?;
    // Another branch that still lists the mod keeps it installed: only this
    // branch's entry goes, so SKSE's copy in the game folder must stay.
    let shared = !modlab_core::mod_lifecycle::branches_also_listing(&core, loadout_id, mod_id)
        .map_err(|e| e.to_string())?
        .is_empty();
    let mut engine_guard = if shared {
        None
    } else {
        sync_engine_mod_direct_install(&core, state, loadout_id, mod_id, false)?
    };
    modlab_core::mod_lifecycle::remove(&core, registry(), &state.data_root, loadout_id, mod_id)
        .map_err(|e| e.to_string())?;
    // engine_guard drops without commit on the error above → SKSE restored.
    if let Some(g) = engine_guard.as_mut() {
        g.commit();
    }
    entries_dto(&core, loadout_id)
}

/// The other branches that still list the mod (labels, empty when this branch
/// is the last): lets the UI say where the mod stays before Supprimer.
#[tauri::command]
pub(crate) fn mod_other_branches(
    state: State<AppState>,
    mod_id: i64,
    loadout_id: i64,
) -> Result<Vec<String>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    modlab_core::mod_lifecycle::other_branch_labels(&core, loadout_id, mod_id)
        .map_err(|e| e.to_string())
}

/// True while a Minecraft session runs on the instance `loadout_id` belongs
/// to: another game's session, or another instance's, does not count. When
/// the session's branch is not known yet (the very start of a launch), a
/// Minecraft branch is treated as concerned: refusing is the safe side.
pub(crate) fn minecraft_session_on(
    core: &Core,
    state: &AppState,
    loadout_id: i64,
) -> Result<bool, String> {
    if !state.game_running.load(Ordering::SeqCst) {
        return Ok(false);
    }
    let session = state
        .active_session_loadout
        .lock()
        .map_err(|e| e.to_string())
        .map(|slot| *slot)?;
    let loadouts = loadout::list(core).map_err(|e| e.to_string())?;
    let Some(target) = loadouts
        .iter()
        .find(|l| l.id == loadout_id && l.game_id == MinecraftAdapter.id())
    else {
        return Ok(false);
    };
    Ok(match session {
        None => true,
        Some(running) => loadouts
            .iter()
            .any(|l| l.id == running && l.instance_id == target.instance_id),
    })
}

/// Minecraft holds its jars open while a session runs: moving them then
/// fails or corrupts the run. Only the running game's instance is concerned.
fn refuse_during_minecraft_session(
    core: &Core,
    state: &AppState,
    loadout_id: i64,
    what: &str,
) -> Result<(), String> {
    if minecraft_session_on(core, state, loadout_id)? {
        return Err(format!(
            "Une partie est en cours : les mods ne peuvent pas être {what} avant sa fin."
        ));
    }
    Ok(())
}

/// Désinstaller: back to the archive. The installed files go to the data
/// root's trash — they are not deleted. The archive itself is never touched.
/// If the database update fails, the files are put back. Same Core
/// orchestration for every game (`mod_lifecycle::uninstall`).
/// Runs off the UI thread. The database lock is held for the whole call:
/// the trash renames and the transaction roll back together, and a rename on
/// the same volume is short.
#[tauri::command]
pub(crate) async fn uninstall_mod(
    app: tauri::AppHandle,
    mod_id: i64,
    loadout_id: i64,
) -> Result<Vec<ModRowDto>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        run_uninstall(&state, mod_id, loadout_id)
    })
    .await
}

/// The body of `uninstall_mod`, without the Tauri wrapper.
pub(crate) fn run_uninstall(
    state: &AppState,
    mod_id: i64,
    loadout_id: i64,
) -> Result<Vec<ModRowDto>, String> {
    let _busy = state.claim_mod(mod_id)?;
    let core = state.core.lock().map_err(|e| e.to_string())?;
    refuse_during_minecraft_session(&core, state, loadout_id, "désinstallés")?;
    // Before the SKSE guard touches the game folder.
    modlab_core::mod_lifecycle::refuse_if_shared(&core, loadout_id, mod_id)
        .map_err(|e| e.to_string())?;
    // Before the mod's folder goes: the engine's root files are taken out of
    // the game's install root while their source still exists. Commit the
    // engine guard only after the Core uninstall succeeds.
    let mut engine_guard = sync_engine_mod_direct_install(&core, state, loadout_id, mod_id, false)?;
    modlab_core::mod_lifecycle::uninstall(&core, registry(), &state.data_root, loadout_id, mod_id)
        .map_err(|e| e.to_string())?;
    // engine_guard drops without commit on the error above → SKSE restored.
    if let Some(g) = engine_guard.as_mut() {
        g.commit();
    }
    entries_dto(&core, loadout_id)
}

/// Move an archived mod (not-yet-extracted only) to a different instance.
#[tauri::command]
pub(crate) fn reassign_mod(
    state: State<AppState>,
    mod_id: i64,
    from_loadout_id: i64,
    to_loadout_id: i64,
) -> Result<Vec<ModRowDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    download::reassign(&core, mod_id, from_loadout_id, to_loadout_id).map_err(|e| e.to_string())?;
    entries_dto(&core, from_loadout_id)
}

#[tauri::command]
pub(crate) fn mod_categories(state: State<AppState>) -> Result<Vec<String>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    download::categories(&core).map_err(|e| e.to_string())
}

/// What an archive turns out to contain, once extracted to staging — the
/// shell needs this to know whether it can install silently or must run the
/// FOMOD wizard first.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivePlanDto {
    pub mod_id: i64,
    pub name: String,
    /// `"fomod"`, `"bare-data"`, `"wrapped-data"`, `"engine-root"` or `"unknown"`.
    pub shape: String,
    /// True only for a FOMOD: nothing lands in the loadout until the human
    /// has answered the installer's own questions.
    pub needs_wizard: bool,
    /// Where the archive was unpacked, and where inside that the real
    /// content starts (an archive often wraps everything in one folder).
    pub staged_path: String,
    pub content_root: String,
    /// French sentence when this game cannot install the file. The shell
    /// shows it and does not continue.
    pub refusal: Option<String>,
}

/// Unpack an archived mod into the data root's staging area and classify it.
/// Stops there on purpose: extracting is reversible and touches nothing the
/// game can see, while *installing* is the step that needs a decision.
/// The archive lookup takes the database lock; extraction does not.
#[tauri::command]
pub(crate) async fn inspect_archived_mod(
    app: tauri::AppHandle,
    mod_id: i64,
) -> Result<ArchivePlanDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let _busy = state.claim_mod(mod_id)?;
        let inspection = {
            let core = state.core.lock().map_err(|e| e.to_string())?;
            install_flow::begin_inspection(&core, registry(), mod_id)?
        };
        let report = crate::install_progress::reporter(&app, mod_id);
        let staged = inspection.stage(&state.data_root, mod_id, Some(&report))?;
        Ok(ArchivePlanDto {
            mod_id,
            name: staged.name,
            shape: staged.shape,
            needs_wizard: staged.needs_wizard,
            staged_path: staged.staged_path.display().to_string(),
            content_root: staged.content_root.display().to_string(),
            refusal: staged.refusal,
        })
    })
    .await
}

/// Finish the install of an archive that does not need a wizard.
///
/// The copy runs without the database lock. The lock is taken again for
/// plan → apply → commit. A directory install rolls back through `DirSwap`;
/// a file install moves the new files to the trash. Two installs of
/// different mods may copy at the same time; a second install of this mod
/// is refused. `content_root` has to be this mod's own temporary folder.
#[tauri::command]
pub(crate) async fn install_archived_mod(
    app: tauri::AppHandle,
    mod_id: i64,
    loadout_id: i64,
    content_root: String,
) -> Result<Vec<ModRowDto>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let _busy = state.claim_mod(mod_id)?;
        let report = crate::install_progress::reporter(&app, mod_id);
        run_install(
            &state,
            mod_id,
            loadout_id,
            &content_root,
            &[],
            false,
            Some(&report),
        )
    })
    .await
}

/// The FOMOD wizard's view of the branch. The caller holds the database lock.
/// Where Skyrim's executable is stays a launch-code lookup; the Skyrim crate
/// only receives the path.
fn fomod_branch(core: &Core, loadout_id: i64) -> Result<fomod_wizard::Branch, String> {
    let exe = super::launch::skyrim_install_paths(core).map(|(_, exe)| exe);
    fomod_wizard::Branch::read(core, loadout_id, exe.as_deref())
}

/// Read, copy, commit: the three steps of `modlab_core::install_flow`, with
/// the database lock taken only around the first and the last.
pub(crate) fn run_install(
    state: &AppState,
    mod_id: i64,
    loadout_id: i64,
    content_root: &str,
    picked: &[String],
    guided: bool,
    progress: Option<&modlab_core::progress::ProgressFn<'_>>,
) -> Result<Vec<ModRowDto>, String> {
    let job = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        let read_branch = |core: &Core| Ok(fomod_branch(core, loadout_id)?.into_guided());
        install_flow::InstallJob::load(
            &core,
            registry(),
            &state.data_root,
            mod_id,
            loadout_id,
            if guided { Some(&read_branch) } else { None },
        )?
    };
    let prepared = job.prepare(&state.data_root, Path::new(content_root), picked, progress)?;
    let rows = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        job.commit(&core, &state.data_root, prepared)?;
        entries_dto(&core, loadout_id)?
    };
    job.discard_stage(&state.data_root);
    Ok(rows)
}

/// What the wizard asks, for a `content_root` `inspect_archived_mod` already
/// reported as `"fomod"`. Recommended options start checked.
#[tauri::command]
pub(crate) async fn get_fomod_module(
    app: tauri::AppHandle,
    mod_id: i64,
    content_root: String,
    loadout_id: i64,
) -> Result<FomodModuleDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        present_fomod(
            &state,
            mod_id,
            &content_root,
            loadout_id,
            &[],
            fomod::SelectionMode::Defaults,
        )
    })
    .await
}

/// Same screen after the human changes a tick. `Recommended` is not put back.
#[tauri::command]
pub(crate) async fn preview_fomod(
    app: tauri::AppHandle,
    mod_id: i64,
    content_root: String,
    loadout_id: i64,
    picked: Vec<String>,
) -> Result<FomodModuleDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        present_fomod(
            &state,
            mod_id,
            &content_root,
            loadout_id,
            &picked,
            fomod::SelectionMode::Strict,
        )
    })
    .await
}

fn present_fomod(
    state: &AppState,
    mod_id: i64,
    content_root: &str,
    loadout_id: i64,
    picked: &[String],
    mode: fomod::SelectionMode,
) -> Result<FomodModuleDto, String> {
    let root = Path::new(content_root);
    install_flow::ensure_under_staging(&state.data_root, mod_id, root, None)?;
    let branch = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        fomod_branch(&core, loadout_id)?
    };
    branch.present(root, picked, mode)
}

/// One image from the extracted archive, as a data URL. The path has to
/// resolve inside that archive, and the archive has to be this mod's own
/// temporary folder.
#[tauri::command]
pub(crate) async fn fomod_image(
    app: tauri::AppHandle,
    mod_id: i64,
    content_root: String,
    path: String,
) -> Result<Option<String>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let root = PathBuf::from(&content_root);
        install_flow::ensure_under_staging(&state.data_root, mod_id, &root, None)?;
        match fomod::read_fomod_image(&root, &path) {
            Ok(bytes) => Ok(Some(fomod::image_data_url(&bytes, &path))),
            Err(err) if image_refusal(&err) => Err(err),
            Err(_) => Ok(None),
        }
    })
    .await
}

fn image_refusal(err: &str) -> bool {
    err.contains("refusé") || err.contains("non pris en charge") || err.contains("volumineuse")
}

/// Finish a FOMOD install: `picked` is every plugin id the wizard's answers
/// checked. Group rules are re-checked here — the wizard UI enforces them
/// too, but a real mutation never trusts the frontend alone for that.
/// Same lock split as `install_archived_mod`: the copy is outside the
/// database lock, the transaction is inside it.
#[tauri::command]
pub(crate) async fn install_fomod(
    app: tauri::AppHandle,
    mod_id: i64,
    loadout_id: i64,
    content_root: String,
    picked: Vec<String>,
) -> Result<Vec<ModRowDto>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let _busy = state.claim_mod(mod_id)?;
        let report = crate::install_progress::reporter(&app, mod_id);
        run_install(
            &state,
            mod_id,
            loadout_id,
            &content_root,
            &picked,
            true,
            Some(&report),
        )
    })
    .await
}

#[cfg(test)]
#[path = "mods_install_tests.rs"]
mod install_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_core::loadout::ImportEntry;
    use std::fs;

    /// This crate has no `tempfile` dependency, and adding one just for a test
    /// would be a `Cargo.toml` change nobody asked for — so the scratch folder
    /// is made by hand and removed by the test that made it.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("modlab-ui-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A fake SKSE mod folder (loader beside `Data/`) and a fake "Address
    /// Library for SKSE Plugins" (plain Data mod), both imported enabled.
    fn skse_loadout(core: &Core, tag: &str) -> (i64, PathBuf, PathBuf) {
        let loadout = loadout::create(core, "skyrimse", "Test").unwrap();
        let skse = scratch(&format!("skse-engine-{tag}"));
        fs::write(skse.join("skse64_loader.exe"), b"fake loader").unwrap();
        fs::write(skse.join("skse64_1_7_104.dll"), b"fake runtime").unwrap();
        fs::create_dir_all(skse.join("Data/Scripts")).unwrap();
        fs::write(skse.join("Data/Scripts/Actor.pex"), b"fake pex").unwrap();
        let address_library = scratch(&format!("skse-address-library-{tag}"));
        fs::create_dir_all(address_library.join("SKSE/Plugins")).unwrap();
        fs::write(address_library.join("SKSE/Plugins/x.dll"), b"fake plugin").unwrap();
        loadout::import_mods(
            core,
            loadout.id,
            &[
                ImportEntry {
                    name: "SKSE64".into(),
                    source_path: skse.clone(),
                    enabled: false,
                    version: None,
                },
                ImportEntry {
                    name: "Address Library for SKSE Plugins".into(),
                    source_path: address_library.clone(),
                    enabled: true,
                    version: None,
                },
            ],
        )
        .unwrap();
        (loadout.id, skse, address_library)
    }

    fn test_state(core: Core, data_root: PathBuf) -> AppState {
        AppState {
            core: Mutex::new(core),
            data_root,
            game_running: AtomicBool::new(false),
            session_stop: AtomicBool::new(false),
            minecraft_pid: Mutex::new(None),
            active_session_loadout: Mutex::new(None),
            active_game: Mutex::new(None),
            active_loadout: Mutex::new(None),
            in_flight: Mutex::new(Vec::new()),
            browser_page: Mutex::new(None),
            pending_origins: Mutex::new(Vec::new()),
            last_session: Mutex::new(None),
            busy_mods: Mutex::new(std::collections::HashSet::new()),
            msa_pending: Mutex::new(None),
        }
    }

    #[test]
    fn the_same_mod_cannot_start_a_second_install() {
        let root = scratch("busy-mod");
        let core = Core::open_in_memory().unwrap();
        let state = test_state(core, root.clone());
        let first = state.claim_mod(4).unwrap();
        let err = match state.claim_mod(4) {
            Err(err) => err,
            Ok(_guard) => panic!("a second claim on the same mod must be refused"),
        };
        assert!(err.contains("en cours"), "{err}");
        let _other = state.claim_mod(5).unwrap();
        drop(first);
        state.claim_mod(4).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    /// Two mods sharing `interface/config.txt`, plus a third that is disabled
    /// and also provides it. The scan must badge the enabled pair and never
    /// look at the disabled one.
    /// The conflict scan as the command runs it: the rows the game sees.
    fn loadout_conflicts(
        core: &Core,
        loadout_id: i64,
    ) -> Result<conflicts::ConflictSummary, String> {
        let rows = registry()
            .virtual_entries(core, loadout_id)
            .map_err(|e| e.to_string())?;
        Ok(conflicts::summary_for_entries(&rows))
    }

    #[test]
    fn conflicts_dto_tallies_enabled_mods_and_leaves_out_disabled_ones() {
        let core = Core::open_in_memory().unwrap();
        let loadout = loadout::create(&core, "skyrimse", "Test").unwrap();

        let mut folders = Vec::new();
        for (tag, body) in [("losing", "a"), ("winning", "b"), ("disabled", "c")] {
            let dir = scratch(tag);
            fs::create_dir_all(dir.join("interface")).unwrap();
            fs::write(dir.join("interface/config.txt"), body).unwrap();
            folders.push(dir);
        }
        let [losing, winning, disabled] = folders.as_slice() else {
            unreachable!("the loop above always pushes three folders")
        };

        let imported = loadout::import_mods(
            &core,
            loadout.id,
            &[
                ImportEntry {
                    name: "Lux".into(),
                    source_path: losing.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Disabled Overhaul".into(),
                    source_path: disabled.clone(),
                    enabled: false,
                    version: None,
                },
                ImportEntry {
                    name: "SkyUI".into(),
                    source_path: winning.clone(),
                    enabled: true,
                    version: None,
                },
            ],
        )
        .unwrap();
        assert_eq!(imported, 3);

        let dto = loadout_conflicts(&core, loadout.id).unwrap();

        assert_eq!(dto.mods.len(), 2, "only enabled mods take part in a scan");
        let lux = dto.mods.iter().find(|m| m.name == "Lux").unwrap();
        let skyui = dto.mods.iter().find(|m| m.name == "SkyUI").unwrap();
        assert_eq!((lux.wins, lux.loses), (0, 1));
        assert_eq!((skyui.wins, skyui.loses), (1, 0));
        assert!(dto.unreadable.is_empty());

        for dir in folders {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// A mod folder that no longer exists must not swallow the whole answer:
    /// the readable mods are still reported, and the failure is named.
    #[test]
    fn conflicts_dto_reports_a_missing_folder_as_unreadable() {
        let core = Core::open_in_memory().unwrap();
        let loadout = loadout::create(&core, "skyrimse", "Test").unwrap();

        let present = scratch("present");
        fs::write(present.join("readme.txt"), b"x").unwrap();
        let gone = present.join("this-folder-was-renamed");

        loadout::import_mods(
            &core,
            loadout.id,
            &[
                ImportEntry {
                    name: "Present".into(),
                    source_path: present.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Renamed Away".into(),
                    source_path: gone,
                    enabled: true,
                    version: None,
                },
            ],
        )
        .unwrap();

        let dto = loadout_conflicts(&core, loadout.id).unwrap();

        assert_eq!(dto.mods.len(), 1, "the readable mod is still reported");
        assert_eq!(dto.mods[0].name, "Present");
        assert_eq!(dto.unreadable.len(), 1);
        assert!(
            dto.unreadable[0].contains("this-folder-was-renamed"),
            "the payload names the folder that failed: {}",
            dto.unreadable[0]
        );

        let _ = fs::remove_dir_all(present);
    }

    #[test]
    fn skse_named_mods_go_through_usvfs_and_only_the_engine_is_cut_to_its_data() {
        let core = Core::open_in_memory().unwrap();
        let (loadout_id, skse, address_library) = skse_loadout(&core, "virtual");

        let deployed = registry().virtual_entries(&core, loadout_id).unwrap();

        let by_name = |n: &str| deployed.iter().find(|r| r.name == n).unwrap();
        assert_eq!(deployed.len(), 2);
        assert_eq!(by_name("SKSE64").source_path, skse.join("Data"));
        assert_eq!(
            by_name("Address Library for SKSE Plugins").source_path,
            address_library
        );

        for dir in [skse, address_library] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn ticking_the_engine_copies_only_its_root_files_and_unticking_takes_them_out() {
        let core = Core::open_in_memory().unwrap();
        let (loadout_id, skse, address_library) = skse_loadout(&core, "toggle");
        let game = scratch("skse-fake-game");
        let data_root = scratch("skse-data-root");
        core.set_game_path_override("skyrimse", "root", &game.display().to_string())
            .unwrap();
        let rows = loadout::entries(&core, loadout_id).unwrap();
        let engine_id = rows.iter().find(|r| r.name == "SKSE64").unwrap().mod_id;
        let plugin_id = rows
            .iter()
            .find(|r| r.name == "Address Library for SKSE Plugins")
            .unwrap()
            .mod_id;
        let state = test_state(core, data_root.clone());
        let core = state.core.lock().unwrap();

        // A mod merely named after SKSE never reaches the game folder.
        // Copying files and the enabled flag are two steps: the flag is what
        // the Mods list shows, and it is not implied by the copy.
        let plugin_guard =
            sync_engine_mod_direct_install(&core, &state, loadout_id, plugin_id, true).unwrap();
        assert!(plugin_guard.is_none());
        assert_eq!(fs::read_dir(&game).unwrap().count(), 0);
        assert!(loadout::set_enabled(&core, loadout_id, plugin_id, true).unwrap());
        assert!(
            loadout::entries(&core, loadout_id)
                .unwrap()
                .iter()
                .find(|r| r.mod_id == plugin_id)
                .unwrap()
                .enabled
        );

        let mut engine_guard =
            sync_engine_mod_direct_install(&core, &state, loadout_id, engine_id, true).unwrap();
        assert!(game.join("skse64_loader.exe").is_file());
        assert!(game.join("skse64_1_7_104.dll").is_file());
        assert!(!game.join("Data").exists());
        assert!(data_root.join("engine/skyrimse/engine-files.tsv").is_file());
        assert!(loadout::set_enabled(&core, loadout_id, engine_id, true).unwrap());
        if let Some(g) = engine_guard.as_mut() {
            g.commit();
        }
        let rows = loadout::entries(&core, loadout_id).unwrap();
        assert!(rows.iter().find(|r| r.mod_id == engine_id).unwrap().enabled);
        assert!(rows.iter().find(|r| r.mod_id == plugin_id).unwrap().enabled);

        let mut off_guard =
            sync_engine_mod_direct_install(&core, &state, loadout_id, engine_id, false).unwrap();
        assert!(!game.join("skse64_loader.exe").exists());
        assert!(skse.join("skse64_loader.exe").is_file());
        if let Some(g) = off_guard.as_mut() {
            g.commit();
        }

        drop(core);
        for dir in [skse, address_library, game, data_root] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn engine_disk_rolls_back_when_plan_db_is_not_committed() {
        // Mirrors enable/uninstall order: disk under guard, commit only after
        // Plan OK. Dropping the guard without commit must restore the folder.
        let core = Core::open_in_memory().unwrap();
        let (loadout_id, skse, address_library) = skse_loadout(&core, "guard-rollback");
        let game = scratch("skse-fake-game-guard-rollback");
        let data_root = scratch("skse-data-root-guard-rollback");
        core.set_game_path_override("skyrimse", "root", &game.display().to_string())
            .unwrap();
        let rows = loadout::entries(&core, loadout_id).unwrap();
        let engine_id = rows.iter().find(|r| r.name == "SKSE64").unwrap().mod_id;
        let state = test_state(core, data_root.clone());
        let core = state.core.lock().unwrap();

        {
            let _guard =
                sync_engine_mod_direct_install(&core, &state, loadout_id, engine_id, true).unwrap();
            assert!(game.join("skse64_loader.exe").is_file());
            // Simulate Plan DB failure: leave without commit.
        }
        assert!(
            !game.join("skse64_loader.exe").exists(),
            "SKSE files must not linger when the Plan never committed"
        );

        drop(core);
        for dir in [skse, address_library, game, data_root] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[cfg(windows)]
    #[test]
    fn ticking_an_engine_built_for_another_game_version_copies_nothing() {
        // A system DLL stands in for SkyrimSE.exe: it has a file version that
        // is certainly not 1.7.104 (read only, never written).
        let kernel32 = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
            .join(r"System32\kernel32.dll");
        let core = Core::open_in_memory().unwrap();
        let (loadout_id, skse, address_library) = skse_loadout(&core, "wrong-version");
        let game = scratch("skse-fake-game-wrong-version");
        let data_root = scratch("skse-data-root-wrong-version");
        core.set_game_path_override("skyrimse", "root", &game.display().to_string())
            .unwrap();
        core.set_game_path_override("skyrimse", "exe", &kernel32.display().to_string())
            .unwrap();
        let rows = loadout::entries(&core, loadout_id).unwrap();
        let engine_id = rows.iter().find(|r| r.name == "SKSE64").unwrap().mod_id;
        let state = test_state(core, data_root.clone());
        let core = state.core.lock().unwrap();

        let err = match sync_engine_mod_direct_install(&core, &state, loadout_id, engine_id, true) {
            Err(e) => e,
            Ok(_) => panic!("expected an error"),
        };

        assert!(err.contains("1.7.104"), "{err}");
        assert!(err.contains("Rien n'a été copié"), "{err}");
        assert_eq!(fs::read_dir(&game).unwrap().count(), 0);
        assert!(!data_root.join("engine").exists());

        drop(core);
        for dir in [skse, address_library, game, data_root] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn the_engine_is_not_touched_while_a_game_runs() {
        let core = Core::open_in_memory().unwrap();
        let (loadout_id, skse, address_library) = skse_loadout(&core, "running");
        let game = scratch("skse-fake-game-running");
        let data_root = scratch("skse-data-root-running");
        core.set_game_path_override("skyrimse", "root", &game.display().to_string())
            .unwrap();
        let rows = loadout::entries(&core, loadout_id).unwrap();
        let engine_id = rows.iter().find(|r| r.name == "SKSE64").unwrap().mod_id;
        let state = test_state(core, data_root.clone());
        state.game_running.store(true, Ordering::SeqCst);
        let core = state.core.lock().unwrap();

        let err = match sync_engine_mod_direct_install(&core, &state, loadout_id, engine_id, true) {
            Err(e) => e,
            Ok(_) => panic!("expected an error"),
        };

        assert!(err.contains("Une partie est en cours"), "{err}");
        assert_eq!(fs::read_dir(&game).unwrap().count(), 0);

        drop(core);
        for dir in [skse, address_library, game, data_root] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn opening_a_branch_fills_empty_categories_and_leaves_a_user_choice() {
        let core = Core::open_in_memory().unwrap();
        let skyrim = loadout::create(&core, "skyrimse", "Skyrim").unwrap();
        let minecraft = loadout::create(&core, "minecraft", "Minecraft").unwrap();
        let skyui = scratch("cat-skyui");
        fs::write(skyui.join("SkyUI_SE.esp"), b"esp").unwrap();
        let kept = scratch("cat-kept");
        fs::write(kept.join("readme.txt"), b"x").unwrap();
        let cleared = scratch("cat-cleared");
        fs::write(cleared.join("skse64_loader.exe"), b"x").unwrap();
        let vague = scratch("cat-vague");
        fs::write(vague.join("readme.txt"), b"x").unwrap();
        let textures = scratch("cat-textures");
        fs::create_dir_all(textures.join("textures")).unwrap();
        fs::write(textures.join("textures/fur.dds"), b"dds").unwrap();
        let patch = scratch("cat-patch");
        fs::write(patch.join("readme.txt"), b"x").unwrap();
        let mine_dir = scratch("cat-mine");
        fs::write(mine_dir.join("readme.txt"), b"x").unwrap();

        loadout::import_mods(
            &core,
            skyrim.id,
            &[
                ImportEntry {
                    name: "SkyUI".into(),
                    source_path: skyui.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Address Library".into(),
                    source_path: kept.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "SKSE".into(),
                    source_path: cleared.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Cool Dragons".into(),
                    source_path: vague.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Pretty Fur".into(),
                    source_path: textures.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Unofficial Skyrim Special Edition Patch".into(),
                    source_path: patch.clone(),
                    enabled: false,
                    version: None,
                },
            ],
        )
        .unwrap();
        loadout::import_mods(
            &core,
            minecraft.id,
            &[
                ImportEntry {
                    name: "Sodium".into(),
                    source_path: mine_dir.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "jei-26.3-neoforge-31.14.0.72".into(),
                    source_path: mine_dir.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Fabric API".into(),
                    source_path: mine_dir.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Potato Mod".into(),
                    source_path: mine_dir.clone(),
                    enabled: true,
                    version: None,
                },
            ],
        )
        .unwrap();

        let rows = loadout::entries(&core, skyrim.id).unwrap();
        let address = rows
            .iter()
            .find(|row| row.name == "Address Library")
            .unwrap()
            .mod_id;
        let skse_id = rows.iter().find(|row| row.name == "SKSE").unwrap().mod_id;
        modlab_core::mod_meta::apply_layer(
            &core,
            address,
            modlab_core::mod_meta::Layer::User,
            &modlab_core::mod_meta::Patch {
                category: Some("magic".into()),
                ..modlab_core::mod_meta::Patch::default()
            },
            &[],
            false,
        )
        .unwrap();
        modlab_core::mod_meta::apply_layer(
            &core,
            skse_id,
            modlab_core::mod_meta::Layer::User,
            &modlab_core::mod_meta::Patch {
                clear_category: true,
                ..modlab_core::mod_meta::Patch::default()
            },
            &[],
            false,
        )
        .unwrap();

        crate::fill_branch_categories(&core, skyrim.id).unwrap();
        crate::fill_branch_categories(&core, minecraft.id).unwrap();

        let sky = loadout::entries(&core, skyrim.id).unwrap();
        let cat = |name: &str| {
            sky.iter()
                .find(|row| row.name == name)
                .unwrap()
                .category
                .clone()
        };
        assert_eq!(cat("SkyUI").as_deref(), Some("interface"));
        assert_eq!(cat("Address Library").as_deref(), Some("magic"));
        assert_eq!(cat("SKSE").as_deref(), None);
        assert_eq!(cat("Cool Dragons").as_deref(), Some("other"));
        assert_eq!(cat("Pretty Fur").as_deref(), Some("visuals"));
        assert_eq!(
            cat("Unofficial Skyrim Special Edition Patch").as_deref(),
            Some("patches")
        );

        let mine = loadout::entries(&core, minecraft.id).unwrap();
        let mcat = |name: &str| {
            mine.iter()
                .find(|row| row.name == name)
                .unwrap()
                .category
                .clone()
        };
        assert_eq!(mcat("Sodium").as_deref(), Some("performance"));
        assert_eq!(
            mcat("jei-26.3-neoforge-31.14.0.72").as_deref(),
            Some("interface")
        );
        assert_eq!(mcat("Fabric API").as_deref(), Some("library"));
        assert_eq!(mcat("Potato Mod").as_deref(), Some("other"));
        let potato = mine
            .iter()
            .find(|row| row.name == "Potato Mod")
            .unwrap()
            .mod_id;
        assert_eq!(
            modlab_core::mod_meta::recorded_layer(&core, potato, "category").unwrap(),
            Some(modlab_core::mod_meta::Layer::Filename)
        );

        let skyui_id = sky.iter().find(|row| row.name == "SkyUI").unwrap().mod_id;
        assert_eq!(
            modlab_core::mod_meta::recorded_layer(&core, skyui_id, "category").unwrap(),
            Some(modlab_core::mod_meta::Layer::Filename)
        );
        let fur_id = sky
            .iter()
            .find(|row| row.name == "Pretty Fur")
            .unwrap()
            .mod_id;
        assert_eq!(
            modlab_core::mod_meta::recorded_layer(&core, fur_id, "category").unwrap(),
            Some(modlab_core::mod_meta::Layer::Archive)
        );

        for dir in [skyui, kept, cleared, vague, textures, patch, mine_dir] {
            let _ = fs::remove_dir_all(dir);
        }
    }
    // ---- Lot A characterization tests (T1-T13): they freeze what the read
    // ---- paths do today, before the logic moves out of this crate.

    fn entry(name: &str, dir: &Path, enabled: bool) -> ImportEntry {
        ImportEntry {
            name: name.into(),
            source_path: dir.to_path_buf(),
            enabled,
            version: None,
        }
    }

    fn rows_of(core: &Core, loadout_id: i64) -> Vec<loadout::LoadoutEntryRow> {
        loadout::entries(core, loadout_id).unwrap()
    }

    #[test]
    fn t1_unreadable_message_starts_with_the_mod_id_then_the_folder() {
        let core = Core::open_in_memory().unwrap();
        let loadout = loadout::create(&core, "skyrimse", "Test").unwrap();
        let gone = scratch("t1").join("renamed-away");
        loadout::import_mods(&core, loadout.id, &[entry("Gone", &gone, true)]).unwrap();
        let rows = rows_of(&core, loadout.id);

        let dto = conflicts::summary_for_entries(&rows);

        assert!(dto.mods.is_empty());
        assert_eq!(
            dto.unreadable.len(),
            1,
            "an unreadable mod is reported, never silently dropped"
        );
        let prefix = format!("{}: ", rows[0].mod_id);
        assert!(
            dto.unreadable[0].starts_with(&prefix),
            "{}",
            dto.unreadable[0]
        );
        assert!(dto.unreadable[0].contains("renamed-away"));
    }

    #[test]
    fn t2_the_engine_mod_counts_through_its_data_folder_and_other_games_are_untouched() {
        let core = Core::open_in_memory().unwrap();
        let skyrim = loadout::create(&core, "skyrimse", "Skyrim").unwrap();
        let skse = scratch("t2-skse");
        fs::write(skse.join("skse64_loader.exe"), b"loader").unwrap();
        fs::create_dir_all(skse.join("Data/Scripts")).unwrap();
        fs::write(skse.join("Data/Scripts/Actor.pex"), b"engine").unwrap();
        let other = scratch("t2-other");
        fs::create_dir_all(other.join("Scripts")).unwrap();
        fs::write(other.join("Scripts/Actor.pex"), b"other").unwrap();
        loadout::import_mods(
            &core,
            skyrim.id,
            &[
                entry("SKSE64", &skse, true),
                entry("Scripts Mod", &other, true),
            ],
        )
        .unwrap();

        let dto = loadout_conflicts(&core, skyrim.id).unwrap();

        let engine = dto.mods.iter().find(|m| m.name == "SKSE64").unwrap();
        let scripts = dto.mods.iter().find(|m| m.name == "Scripts Mod").unwrap();
        assert_eq!((engine.wins, engine.loses), (0, 1));
        assert_eq!((scripts.wins, scripts.loses), (1, 0));

        let minecraft = loadout::create(&core, "minecraft", "Minecraft").unwrap();
        let a = scratch("t2-mc-a");
        let b = scratch("t2-mc-b");
        fs::write(a.join("shared.jar"), b"a").unwrap();
        fs::write(b.join("shared.jar"), b"b").unwrap();
        loadout::import_mods(
            &core,
            minecraft.id,
            &[entry("Mod A", &a, true), entry("Mod B", &b, true)],
        )
        .unwrap();
        let dto = loadout_conflicts(&core, minecraft.id).unwrap();
        let a_row = dto.mods.iter().find(|m| m.name == "Mod A").unwrap();
        let b_row = dto.mods.iter().find(|m| m.name == "Mod B").unwrap();
        assert_eq!((a_row.wins, a_row.loses), (0, 1));
        assert_eq!((b_row.wins, b_row.loses), (1, 0));
        for dir in [skse, other, a, b] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// Enabled `A` (loses) and `B` (wins) share `textures/x.dds`; `Off` is
    /// disabled and `Gone` points at a missing folder. `A` also holds archives.
    fn directory_fixture(core: &Core, tag: &str) -> (i64, Vec<PathBuf>) {
        let loadout = loadout::create(core, "skyrimse", "Test").unwrap();
        let a = scratch(&format!("{tag}-a"));
        let b = scratch(&format!("{tag}-b"));
        let off = scratch(&format!("{tag}-off"));
        fs::create_dir_all(a.join("textures")).unwrap();
        fs::create_dir_all(b.join("textures")).unwrap();
        fs::write(a.join("textures/x.dds"), b"a").unwrap();
        fs::write(b.join("textures/x.dds"), b"b").unwrap();
        fs::write(a.join("Mine.bsa"), b"a").unwrap();
        fs::write(a.join("Other.BA2"), b"a").unwrap();
        fs::write(a.join("Backup.bsa.bak"), b"a").unwrap();
        fs::write(a.join("Plugin.esp"), b"a").unwrap();
        fs::write(off.join("Hidden.bsa"), b"a").unwrap();
        let gone = a.join("not-here");
        loadout::import_mods(
            core,
            loadout.id,
            &[
                entry("A", &a, true),
                entry("Off", &off, false),
                entry("Gone", &gone, true),
                entry("B", &b, true),
            ],
        )
        .unwrap();
        (loadout.id, vec![a, b, off])
    }

    #[test]
    fn t3_directory_view_keeps_enabled_mods_and_skips_unreadable_ones_silently() {
        let core = Core::open_in_memory().unwrap();
        let (id, dirs) = directory_fixture(&core, "t3");

        let rows = registry().virtual_entries(&core, id).unwrap();
        let view = conflicts::merged_view_for_entries(&rows);

        let dds = view
            .iter()
            .find(|e| e.relative_path.replace('\\', "/") == "textures/x.dds")
            .unwrap();
        assert_eq!(dds.mod_name, "B", "the last enabled mod wins");
        assert_eq!(dds.contributor_count, 2);
        assert!(
            view.iter()
                .all(|e| e.mod_name != "Off" && e.mod_name != "Gone"),
            "a disabled or unreadable mod contributes nothing, and nothing is reported"
        );
        assert!(view.iter().all(|e| e.relative_path != "Hidden.bsa"));
        for dir in dirs {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn t4_archives_tab_keeps_bsa_and_ba2_case_insensitively_only() {
        let core = Core::open_in_memory().unwrap();
        let (id, dirs) = directory_fixture(&core, "t4");

        let rows = registry().virtual_entries(&core, id).unwrap();
        let mut names: Vec<String> = modlab_game_skyrim::bsa::list_archives(&rows)
            .into_iter()
            .map(|e| e.relative_path)
            .collect();
        names.sort();

        assert_eq!(names, vec!["Mine.bsa", "Other.BA2"]);
        for dir in dirs {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn t5_dependency_reports_name_a_missing_engine_and_keep_disabled_mods() {
        let core = Core::open_in_memory().unwrap();
        let loadout = loadout::create(&core, "skyrimse", "Test").unwrap();
        let needs = scratch("t5-needs");
        fs::create_dir_all(needs.join("SKSE/Plugins")).unwrap();
        fs::write(needs.join("SKSE/Plugins/x.dll"), b"dll").unwrap();
        let plain = scratch("t5-plain");
        fs::write(plain.join("readme.txt"), b"x").unwrap();
        loadout::import_mods(
            &core,
            loadout.id,
            &[
                entry("Needs SKSE", &needs, false),
                entry("Plain", &plain, true),
            ],
        )
        .unwrap();
        let rows = rows_of(&core, loadout.id);
        let needs_id = rows.iter().find(|r| r.name == "Needs SKSE").unwrap().mod_id;
        let plain_id = rows.iter().find(|r| r.name == "Plain").unwrap().mod_id;

        let scan = DependencyScan::gather(&core, loadout.id).unwrap();
        assert_eq!(scan.game_id(), Some("skyrimse"));
        let reports = scan.resolve(registry());

        let report = reports
            .iter()
            .find(|r| r.mod_id == needs_id)
            .expect("a disabled mod is still reported");
        assert_eq!(report.dependencies.len(), 1);
        assert_eq!(report.dependencies[0].name, "SKSE");
        assert_eq!(
            report.dependencies[0].state,
            modlab_core::game_adapter::DependencyState::Missing
        );
        // T6: a mod with nothing to report is left out of the list.
        assert!(reports.iter().all(|r| r.mod_id != plain_id));
        for dir in [needs, plain] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn t5_an_unknown_game_or_a_missing_branch_reports_nothing() {
        let core = Core::open_in_memory().unwrap();
        let loadout = loadout::create(&core, "no-such-game", "Test").unwrap();
        assert!(DependencyScan::gather(&core, loadout.id)
            .unwrap()
            .resolve(registry())
            .is_empty());
        let no_branch = DependencyScan::gather(&core, 9999).unwrap();
        assert!(no_branch.game_id().is_none());
        assert!(no_branch.resolve(registry()).is_empty());
    }

    #[test]
    fn t9_pages_of_one_game_are_empty_for_a_branch_of_another_game() {
        // Replaces the old behaviour (a Skyrim order computed for any branch):
        // the adapter's declared sections decide which pages exist.
        let core = Core::open_in_memory().unwrap();
        let minecraft = loadout::create(&core, "minecraft", "Minecraft").unwrap();
        let skyrim = loadout::create(&core, "skyrimse", "Skyrim").unwrap();
        let unknown = loadout::create(&core, "no-such-game", "Other").unwrap();

        assert!(!has_page(&core, minecraft.id, GameSection::Plugins).unwrap());
        assert!(!has_page(&core, minecraft.id, GameSection::Archives).unwrap());
        assert!(has_page(&core, skyrim.id, GameSection::Plugins).unwrap());
        assert!(has_page(&core, skyrim.id, GameSection::Archives).unwrap());
        assert!(!has_page(&core, unknown.id, GameSection::Plugins).unwrap());
        assert!(!has_page(&core, 9999, GameSection::Plugins).unwrap());
    }

    #[test]
    fn t11_game_categories_follow_the_adapter_and_unknown_games_are_empty() {
        assert!(game_categories("no-such-game".into()).unwrap().is_empty());
        for game in ["skyrimse", "minecraft"] {
            let list = game_categories(game.into()).unwrap();
            assert!(list.iter().any(|c| c.id == "other"), "{game} lacks `other`");
        }
    }

    #[test]
    fn t13_ipc_shapes_stay_camel_case() {
        use serde_json::json;
        let summary = conflicts::ConflictSummary {
            mods: vec![conflicts::ModConflictSummary {
                mod_id: 1,
                name: "A".into(),
                wins: 2,
                loses: 3,
            }],
            unreadable: vec!["4: boom".into()],
        };
        assert_eq!(
            serde_json::to_value(&summary).unwrap(),
            json!({"mods": [{"modId": 1, "name": "A", "wins": 2, "loses": 3}], "unreadable": ["4: boom"]})
        );
        let entry = conflicts::DirectoryEntry {
            relative_path: "a/b.dds".into(),
            mod_id: 1,
            mod_name: "A".into(),
            contributor_count: 2,
        };
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            json!({"relativePath": "a/b.dds", "modId": 1, "modName": "A", "contributorCount": 2})
        );
        let save = modlab_game_skyrim::saves::SaveFile {
            file_name: "s.ess".into(),
            size_bytes: 5,
            modified_at: None,
        };
        assert_eq!(
            serde_json::to_value(&save).unwrap(),
            json!({"fileName": "s.ess", "sizeBytes": 5, "modifiedAt": null})
        );
        let config = modlab_core::mod_config::ModConfigFile {
            name: "a.ini".into(),
            relative_path: "MCM/a.ini".into(),
            text: None,
        };
        assert_eq!(
            serde_json::to_value(&config).unwrap(),
            json!({"name": "a.ini", "relativePath": "MCM/a.ini", "text": null})
        );
        let view = plugins::view_of(&plugins::LoadOrder {
            entries: vec![plugins::LoadOrderEntry {
                file_name: "A.esp".into(),
                official: false,
                source: plugins::PluginSource::GameData,
                contributors: 1,
                master: false,
                light: false,
                active: true,
                missing_masters: vec![],
                readable: true,
            }],
            issues: vec![plugins::LoadOrderIssue {
                kind: plugins::IssueKind::Unreadable,
                plugin: "A.esp".into(),
                detail: None,
            }],
        });
        assert_eq!(
            serde_json::to_value(&view).unwrap(),
            json!({
                "plugins": [{
                    "fileName": "A.esp", "official": false, "modId": null, "modName": null,
                    "contributorCount": 1, "master": false, "light": false, "active": true,
                    "missingMasters": [], "readable": true
                }],
                "issues": [{"kind": "unreadable", "plugin": "A.esp", "detail": null}],
                "activeFull": 1, "activeLight": 0,
                "fullLimit": plugins::MAX_FULL_PLUGINS, "lightLimit": plugins::MAX_LIGHT_PLUGINS
            })
        );
    }
}
