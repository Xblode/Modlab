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
use modlab_core::{conflicts, download, loadout, transaction, Core};
#[allow(unused_imports)]
use modlab_game_minecraft::MinecraftAdapter;
#[allow(unused_imports)]
use modlab_game_skyrim::fomod;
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

#[tauri::command]
pub(crate) fn set_mod_enabled(
    state: State<AppState>,
    loadout_id: i64,
    mod_id: i64,
    enabled: bool,
) -> Result<Vec<ModRowDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let game_id = loadout::list(&core)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|l| l.id == loadout_id)
        .map(|l| l.game_id);
    if game_id.as_deref() == Some(MinecraftAdapter.id()) {
        // Renaming a jar under a running JVM fails on Windows; refuse early.
        if state.game_running.load(Ordering::SeqCst) {
            return Err(
                "Une partie est en cours : les mods ne peuvent pas être activés ou désactivés avant sa fin."
                    .into(),
            );
        }
        // Minecraft: `foo.jar` ↔ `foo.jar.disabled` in the instance mods/, then DB.
        modlab_game_minecraft::instance::set_mod_enabled(&core, loadout_id, mod_id, enabled)?;
    } else {
        // Disk under RAII guard; commit only after the Plan DB succeeds so a
        // failed set_enabled never leaves the install root out of sync.
        let mut guard = sync_engine_mod_direct_install(&core, &state, loadout_id, mod_id, enabled)?;
        loadout::set_enabled(&core, loadout_id, mod_id, enabled).map_err(|e| e.to_string())?;
        if let Some(g) = guard.as_mut() {
            g.commit();
        }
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
fn has_page(core: &Core, loadout_id: i64, section: GameSection) -> Result<bool, String> {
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

/// Soft-delete the mod from every loadout table. Minecraft also moves the
/// jar out of the instance `mods/` (`.jar` or `.jar.disabled`) into the
/// data-root trash. Skyrim stays soft-delete-only — managed folders are not
/// deleted here (USVFS / internal trash on uninstall is a separate path).
#[tauri::command]
pub(crate) fn delete_mod(
    state: State<AppState>,
    mod_id: i64,
    loadout_id: i64,
) -> Result<Vec<ModRowDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let game_id = loadout::list(&core)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|l| l.id == loadout_id)
        .map(|l| l.game_id);
    if game_id.as_deref() == Some(MinecraftAdapter.id()) {
        if state.game_running.load(Ordering::SeqCst) {
            return Err(
                "Une partie est en cours : les mods ne peuvent pas être supprimés avant sa fin."
                    .into(),
            );
        }
        modlab_game_minecraft::instance::remove_mod(&core, &state.data_root, loadout_id, mod_id)?;
    } else {
        // Disk under guard; commit only after the Plan DB soft-delete succeeds.
        let mut guard = sync_engine_mod_direct_install(&core, &state, loadout_id, mod_id, false)?;
        download::remove(&core, mod_id).map_err(|e| e.to_string())?;
        if let Some(g) = guard.as_mut() {
            g.commit();
        }
    }
    entries_dto(&core, loadout_id)
}

/// Revert an installed mod to its archive. The extracted copy is moved to
/// the data root's trash — it is not deleted. The archive itself is never
/// touched. If the database update fails, the folder is put back.
/// Runs off the UI thread. The database lock is held for the whole call:
/// the trash rename and the transaction roll back together, and a directory
/// rename on the same volume is short.
#[tauri::command]
pub(crate) async fn uninstall_mod(
    app: tauri::AppHandle,
    mod_id: i64,
    loadout_id: i64,
) -> Result<Vec<ModRowDto>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let _busy = state.claim_mod(mod_id)?;
        let core = state.core.lock().map_err(|e| e.to_string())?;
        // Before the mod's folder goes: the engine's root files are taken out of
        // the game's install root while their source still exists. Commit the
        // engine guard only after the Core uninstall Plan succeeds.
        let mut engine_guard =
            sync_engine_mod_direct_install(&core, &state, loadout_id, mod_id, false)?;
        let source = loadout::entries(&core, loadout_id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|row| row.mod_id == mod_id)
            .map(|row| row.source_path);
        let placed = source.as_ref().and_then(|source| {
            crate::adapter_for_loadout(&core, loadout_id)
                .ok()
                .flatten()
                .and_then(|adapter| adapter.retract_files(&state.data_root, mod_id, source))
        });
        let mut guards = Vec::new();
        if let Some(paths) = placed {
            for path in paths {
                if let Some(guard) = modlab_core::files::trash_for_rollback(&state.data_root, &path)
                    .map_err(|e| e.to_string())?
                {
                    guards.push(guard);
                }
            }
        }
        let uninstalled = modlab_core::install::uninstall_mod(
            &core,
            &state.data_root,
            loadout_id,
            mod_id,
            &mod_dest_dir(&state, mod_id),
        );
        if let Err(err) = uninstalled {
            drop(guards);
            // engine_guard drops without commit → restores SKSE root files
            return Err(err.to_string());
        }
        if let Some(g) = engine_guard.as_mut() {
            g.commit();
        }
        for guard in guards {
            guard.commit();
        }
        entries_dto(&core, loadout_id)
    })
    .await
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
        let (pending, adapter) = {
            let core = state.core.lock().map_err(|e| e.to_string())?;
            let pending =
                modlab_core::download::archived_mod(&core, mod_id).map_err(|e| e.to_string())?;
            let adapter = adapter_for_mod(&core, mod_id)?;
            (pending, adapter)
        };
        let staged = adapter.stage_archive(
            &state.data_root,
            mod_id,
            &modlab_core::game_adapter::ArchiveSource {
                name: &pending.name,
                archive_path: &pending.archive_path,
            },
        )?;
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

fn mod_dest_dir(state: &AppState, mod_id: i64) -> PathBuf {
    state.data_root.join("mods").join(mod_id.to_string())
}

fn adapter_for_mod(
    core: &Core,
    mod_id: i64,
) -> Result<&'static dyn modlab_core::game_adapter::GameAdapter, String> {
    let loadout_id = core
        .loadout_id_for_mod(mod_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Ce mod n'est dans aucune instance.".to_string())?;
    crate::adapter_for_loadout(core, loadout_id)?
        .ok_or_else(|| "Ce jeu ne sait pas installer une archive.".to_string())
}

fn commit_prepared(
    core: &Core,
    data_root: &Path,
    loadout_id: i64,
    mod_id: i64,
    prepared: modlab_core::game_adapter::PreparedMod,
) -> Result<(), String> {
    use modlab_core::game_adapter::PreparedMod;
    match prepared {
        PreparedMod::Directory {
            dest,
            swap,
            adjustments,
        } => modlab_core::install::commit_prepared_install(
            core,
            loadout_id,
            mod_id,
            &dest,
            adjustments,
            swap,
        )
        .map_err(|e| e.to_string()),
        PreparedMod::Files {
            primary,
            placed,
            adjustments,
        } => {
            let committed = modlab_core::install::commit_placed_path(
                core,
                loadout_id,
                mod_id,
                &primary,
                adjustments,
            );
            if let Err(err) = committed {
                for path in &placed {
                    if path.exists() {
                        let _ = modlab_core::files::move_to_trash(data_root, path);
                    }
                }
                return Err(err.to_string());
            }
            Ok(())
        }
    }
}

/// The mod must still be an archived row of this loadout. Called again
/// after the file copy, which runs without the database lock.
fn require_pending_archive(core: &Core, loadout_id: i64, mod_id: i64) -> Result<(), String> {
    let rows = loadout::entries(core, loadout_id).map_err(|e| e.to_string())?;
    if rows
        .iter()
        .any(|row| row.mod_id == mod_id && row.status == loadout::STATUS_ARCHIVED)
    {
        Ok(())
    } else {
        Err(
            "Ce mod n'est plus une archive en attente dans cette instance — installation annulée."
                .into(),
        )
    }
}

/// Finish the install of an archive that does not need a wizard.
///
/// The copy runs without the database lock. The lock is taken again for
/// plan → apply → commit. A directory install rolls back through `DirSwap`;
/// a file install moves the new files to the trash. Two installs of
/// different mods may copy at the same time; a second install of this mod
/// is refused.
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
        let prepared = prepare_for(&state, mod_id, loadout_id, &content_root, &[], false)?;
        let rows = finish_install(&state, mod_id, loadout_id, prepared)?;
        Ok(rows)
    })
    .await
}

fn prepare_for(
    state: &AppState,
    mod_id: i64,
    loadout_id: i64,
    content_root: &str,
    picked: &[String],
    guided: bool,
) -> Result<modlab_core::game_adapter::PreparedMod, String> {
    let content_root = PathBuf::from(content_root);
    let dest = mod_dest_dir(state, mod_id);
    let (adapter, pending, target, snapshot, version) = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        let pending =
            modlab_core::download::archived_mod(&core, mod_id).map_err(|e| e.to_string())?;
        let adapter = crate::adapter_for_loadout(&core, loadout_id)?
            .ok_or_else(|| "Ce jeu ne sait pas installer une archive.".to_string())?;
        let target = crate::paths::install_target_for_loadout(&core, &state.data_root, loadout_id)?;
        let (snapshot, version) = if guided {
            let pair = fomod_branch(&core, loadout_id)?;
            (Some(pair.0), pair.1)
        } else {
            (None, None)
        };
        (adapter, pending, target, snapshot, version)
    };
    let branch_file = |file: &str| match &snapshot {
        Some(snapshot) => branch_file_state(snapshot, file),
        None => modlab_core::game_adapter::BranchFileState::Missing,
    };
    let job = modlab_core::game_adapter::PrepareInstall {
        data_root: &state.data_root,
        mod_id,
        name: &pending.name,
        archive_path: &pending.archive_path,
        content_root: &content_root,
        dest: &dest,
        instance_root: target.as_ref().map(|target| target.instance_root.as_path()),
        mods_dir: target.as_ref().map(|target| target.mods_dir.as_path()),
        resource_packs: target
            .as_ref()
            .map(|target| target.resource_packs.as_path()),
        shader_packs: target.as_ref().map(|target| target.shader_packs.as_path()),
        picked,
        game_version: version.as_deref(),
        branch_file: &branch_file,
    };
    if guided {
        adapter.prepare_guided(&job)
    } else {
        adapter.prepare_install(&job)
    }
}

fn abandon_prepared(data_root: &Path, prepared: modlab_core::game_adapter::PreparedMod) {
    use modlab_core::game_adapter::PreparedMod;
    match prepared {
        PreparedMod::Directory { swap, .. } => drop(swap),
        PreparedMod::Files { placed, .. } => {
            for path in placed {
                if path.exists() {
                    let _ = modlab_core::files::move_to_trash(data_root, &path);
                }
            }
        }
    }
}

fn finish_install(
    state: &AppState,
    mod_id: i64,
    loadout_id: i64,
    prepared: modlab_core::game_adapter::PreparedMod,
) -> Result<Vec<ModRowDto>, String> {
    let rows = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        if let Err(err) = require_pending_archive(&core, loadout_id, mod_id) {
            abandon_prepared(&state.data_root, prepared);
            return Err(err);
        }
        commit_prepared(&core, &state.data_root, loadout_id, mod_id, prepared)?;
        crate::refresh_mod_metadata_after_install(&core, mod_id)?;
        entries_dto(&core, loadout_id)?
    };
    if let Some(adapter) = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        crate::adapter_for_loadout(&core, loadout_id)?
    } {
        adapter.discard_stage(&state.data_root, mod_id);
    }
    Ok(rows)
}

/// One screen of the FOMOD wizard, already settled against the branch:
/// plugin types, which steps are visible, and which options are locked.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodPluginDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub image: Option<String>,
    /// `"required"`, `"optional"`, `"recommended"`, `"not-usable"` or `"could-be-usable"`.
    pub type_name: String,
    pub selected: bool,
    pub locked: bool,
    pub reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodGroupDto {
    pub id: String,
    pub name: String,
    /// `"select-exactly-one"`, `"select-at-most-one"`, `"select-at-least-one"`,
    /// `"select-any"` or `"select-all"`.
    pub group_type: String,
    /// French sentence when the group is visible and its rule is not met.
    pub hint: Option<String>,
    pub plugins: Vec<FomodPluginDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodStepDto {
    pub id: String,
    pub name: String,
    pub visible: bool,
    pub groups: Vec<FomodGroupDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodImageDto {
    pub path: String,
    pub show: bool,
    pub height: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodModuleDto {
    pub name: String,
    pub image: Option<FomodImageDto>,
    pub steps: Vec<FomodStepDto>,
}

fn group_type_id(t: fomod::GroupType) -> &'static str {
    match t {
        fomod::GroupType::SelectExactlyOne => "select-exactly-one",
        fomod::GroupType::SelectAtMostOne => "select-at-most-one",
        fomod::GroupType::SelectAtLeastOne => "select-at-least-one",
        fomod::GroupType::SelectAny => "select-any",
        fomod::GroupType::SelectAll => "select-all",
    }
}

fn read_fomod_module(content_root: &str) -> Result<fomod::Module, String> {
    let root = Path::new(content_root);
    let config_path = fomod::find_module_config(root)
        .ok_or_else(|| "fomod/ModuleConfig.xml introuvable dans l'archive".to_string())?;
    fomod::read_module_config(&config_path)
}

/// Enabled mods and the game `Data/` folder, plus the executable version
/// when it can be read. The database lock is held by the caller.
fn fomod_branch(
    core: &Core,
    loadout_id: i64,
) -> Result<(fomod::BranchSnapshot, Option<String>), String> {
    let rows = loadout::entries(core, loadout_id).map_err(|e| e.to_string())?;
    let mut enabled = Vec::new();
    let mut disabled = Vec::new();
    for row in rows {
        if row.status != loadout::STATUS_INSTALLED {
            continue;
        }
        if row.enabled {
            enabled.push(row.source_path);
        } else {
            disabled.push(row.source_path);
        }
    }
    let data_dir = resolve_slot(core, &SkyrimAdapter, "data_dir");
    let version = super::launch::skyrim_install_paths(core)
        .and_then(|(_, exe)| modlab_game_skyrim::skse::read_exe_version(&exe))
        .map(|version| {
            format!(
                "{}.{}.{}.{}",
                version.major, version.minor, version.build, version.revision
            )
        });
    Ok((
        fomod::BranchSnapshot::new(data_dir, enabled, disabled),
        version,
    ))
}

fn branch_file_state(
    snapshot: &fomod::BranchSnapshot,
    file: &str,
) -> modlab_core::game_adapter::BranchFileState {
    match snapshot.state(file) {
        fomod::FileState::Active => modlab_core::game_adapter::BranchFileState::Active,
        fomod::FileState::Inactive => modlab_core::game_adapter::BranchFileState::Inactive,
        fomod::FileState::Missing => modlab_core::game_adapter::BranchFileState::Missing,
    }
}

fn module_dto(module: &fomod::Module, view: &fomod::View) -> FomodModuleDto {
    FomodModuleDto {
        name: module.name.clone(),
        image: module.image.as_ref().map(|image| FomodImageDto {
            path: image.path.clone(),
            show: image.show,
            height: image.height,
        }),
        steps: module
            .steps
            .iter()
            .map(|step| FomodStepDto {
                id: step.id.clone(),
                name: step.name.clone(),
                visible: view
                    .steps
                    .iter()
                    .find(|item| item.id == step.id)
                    .is_some_and(|item| item.visible),
                groups: step
                    .groups
                    .iter()
                    .map(|group| FomodGroupDto {
                        id: group.id.clone(),
                        name: group.name.clone(),
                        group_type: group_type_id(group.group_type).to_string(),
                        hint: view
                            .groups
                            .iter()
                            .find(|item| item.id == group.id)
                            .and_then(|item| item.hint.clone()),
                        plugins: group
                            .plugins
                            .iter()
                            .map(|plugin| {
                                let state = view.plugins.iter().find(|item| item.id == plugin.id);
                                FomodPluginDto {
                                    id: plugin.id.clone(),
                                    name: plugin.name.clone(),
                                    description: plugin.description.clone(),
                                    image: plugin.image.clone(),
                                    type_name: state
                                        .map(|item| item.type_name.as_str())
                                        .unwrap_or("optional")
                                        .to_string(),
                                    selected: state.is_some_and(|item| item.selected),
                                    locked: state.is_some_and(|item| item.locked),
                                    reason: state.and_then(|item| item.reason.clone()),
                                }
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn present_fomod(
    content_root: &str,
    picked: &[String],
    snapshot: &fomod::BranchSnapshot,
    version: &Option<String>,
    mode: fomod::SelectionMode,
) -> Result<FomodModuleDto, String> {
    let module = read_fomod_module(content_root)?;
    let env = fomod::FomodEnv {
        file_state: &|file| snapshot.state(file),
        game_version: version.as_deref(),
    };
    let view = fomod::evaluate(&module, picked, &env, mode);
    Ok(module_dto(&module, &view))
}

fn fomod_context(
    state: &AppState,
    loadout_id: i64,
) -> Result<(fomod::BranchSnapshot, Option<String>), String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    fomod_branch(&core, loadout_id)
}

/// What the wizard asks, for a `content_root` `inspect_archived_mod` already
/// reported as `"fomod"`. Recommended options start checked.
#[tauri::command]
pub(crate) async fn get_fomod_module(
    app: tauri::AppHandle,
    content_root: String,
    loadout_id: i64,
) -> Result<FomodModuleDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let (snapshot, version) = fomod_context(&state, loadout_id)?;
        present_fomod(
            &content_root,
            &[],
            &snapshot,
            &version,
            fomod::SelectionMode::Defaults,
        )
    })
    .await
}

/// Same screen after the human changes a tick. `Recommended` is not put back.
#[tauri::command]
pub(crate) async fn preview_fomod(
    app: tauri::AppHandle,
    content_root: String,
    loadout_id: i64,
    picked: Vec<String>,
) -> Result<FomodModuleDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let (snapshot, version) = fomod_context(&state, loadout_id)?;
        present_fomod(
            &content_root,
            &picked,
            &snapshot,
            &version,
            fomod::SelectionMode::Strict,
        )
    })
    .await
}

/// One image from the extracted archive, as a data URL. The path has to
/// resolve inside that archive, and the archive has to sit under staging.
#[tauri::command]
pub(crate) async fn fomod_image(
    app: tauri::AppHandle,
    content_root: String,
    path: String,
) -> Result<Option<String>, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let root = PathBuf::from(&content_root);
        ensure_under_staging(&state.data_root, &root)?;
        match fomod::read_fomod_image(&root, &path) {
            Ok(bytes) => Ok(Some(fomod::image_data_url(&bytes, &path))),
            Err(err) if image_refusal(&err) => Err(err),
            Err(_) => Ok(None),
        }
    })
    .await
}

fn ensure_under_staging(data_root: &Path, content_root: &Path) -> Result<(), String> {
    let staging = fs_canonicalize(&data_root.join("staging"))
        .map_err(|_| "dossier de staging introuvable".to_string())?;
    let content =
        fs_canonicalize(content_root).map_err(|_| "archive extraite introuvable".to_string())?;
    if content.starts_with(&staging) {
        Ok(())
    } else {
        Err("chemin d'image refusé".to_string())
    }
}

fn fs_canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path)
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
        let prepared = prepare_for(&state, mod_id, loadout_id, &content_root, &picked, true)?;
        finish_install(&state, mod_id, loadout_id, prepared)
    })
    .await
}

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
        let rows = loadout::entries(&core, loadout_id).unwrap();

        let deployed = virtually_deployed_rows(&rows);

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
