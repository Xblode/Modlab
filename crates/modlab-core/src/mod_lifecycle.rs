//! Désinstaller, Supprimer and Activer/Désactiver, one orchestration for every game.
//!
//! - **Désinstaller** is the return to the archive: the files ModLab put in
//!   place go to the internal trash, the row is `archived` again, the archive
//!   is not touched.
//! - **Supprimer** removes the mod and its archive, on the instance where it
//!   is clicked: the installed files go to the trash, the row is hidden (a
//!   soft delete: the sheet and the link stay in the library), and then, if
//!   no instance uses the archive any more, the archive file goes to the trash
//!   too and its row becomes `trashed`.
//!
//! What "the files ModLab put in place" are is the game's business
//! ([`GameAdapter::retract_files`]; a game that returns nothing has only the
//! managed `mods/<id>` folder). The Core never knows a game, nor a file
//! extension.
//!
//! Nothing here deletes: every file goes through [`files::trash_for_rollback`].
//! The order is files first (each move is held by a guard that puts the file
//! back when dropped), database second (plan → approval → snapshot → apply →
//! verification, see [`crate::transaction::Plan`]), guards committed last.
//! Any failure puts the files and the database back as they were.
//!
//! **Branches.** A fork copies the list of mods but shares each `mod_` row, so
//! its installed files, its status and its archive. Supprimer in a branch that
//! is not the last to list the mod only takes the mod out of that branch's
//! list (a journaled, reversible plan): files, row and archive stay for the
//! others. The full removal happens when the last branch removes it.
//! Désinstaller acts on the shared row: see [`uninstall`].
//!
//! The caller holds the database lock for the whole call (the archive decision
//! is read after the row is hidden, under that same lock) and checks the
//! things only a host knows: another operation on the mod, a game running.

use std::path::{Path, PathBuf};

use crate::adapter_registry::AdapterRegistry;
use crate::archives::{self, ArchiveState};
use crate::files::{self, TrashGuard};
use crate::game_adapter::EnabledChange;
use crate::loadout::{self, LoadoutEntryRow, STATUS_DOWNLOADING, STATUS_INSTALLED};
use crate::transaction::Plan;
use crate::{install, Core, CoreError, Result};

/// What happened to the archive file when a mod was removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveOutcome {
    /// The mod had no archive on record.
    NoArchive,
    /// Another line (another instance, or another line of the same one) still
    /// uses the archive: it stays where it is.
    Kept,
    /// Nobody uses it any more but its file is not on disk (`missing`): there
    /// was nothing to move.
    NotOnDisk,
    /// The archive went to the internal trash, to this path.
    Trashed(PathBuf),
}

/// The result of [`remove`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    /// Files and folders of the mod that went to the trash.
    pub installed_trashed: usize,
    pub archive: ArchiveOutcome,
    /// True when another branch still lists the mod: only this branch's entry
    /// was removed, nothing else changed.
    pub only_this_branch: bool,
}

/// Désinstaller: back to the archive. See the module documentation.
///
/// The status and the installed files belong to the `mod_` row, which every
/// branch that forked the list shares: uninstalling would archive the mod and
/// take the files away from all of them. So it is refused, before anything is
/// touched, while another branch still lists the mod ([`refuse_if_shared`]).
///
/// Refused (nothing moved) when the mod is not installed, has no archive to
/// go back to, is still downloading, or its archive is being verified.
pub fn uninstall(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    loadout_id: i64,
    mod_id: i64,
) -> Result<()> {
    let row = read_row(core, loadout_id, mod_id)?;
    if row.status != STATUS_INSTALLED {
        return Err(CoreError::Message(format!(
            "« {} » n'est pas installé (statut : {})",
            row.name, row.status
        )));
    }
    if row.archive_path.is_none() {
        return Err(CoreError::Message(format!(
            "« {} » n'a pas d'archive source enregistrée — rien à quoi revenir",
            row.name
        )));
    }
    refuse_if_busy(core, &row)?;
    refuse_if_shared(core, loadout_id, mod_id)?;

    let placed = placed_files(core, registry, data_root, loadout_id, mod_id, &row)?;
    let guards = trash_all(data_root, &placed)?;
    if let Some(path) = placed.iter().find(|path| path.exists()) {
        // `guards` drops here and puts every moved file back.
        return Err(CoreError::Message(format!(
            "vérification échouée : {} est encore sur le disque",
            path.display()
        )));
    }
    // The managed folder (`mods/<id>`) and the database follow in one Plan;
    // when it fails the row is put back and the guards give the files back.
    install::uninstall_mod(
        core,
        data_root,
        loadout_id,
        mod_id,
        &install::mod_dir(data_root, mod_id),
    )?;
    commit_all(guards);
    Ok(())
}

/// Supprimer: the mod, and its archive when no instance uses it any more.
/// See the module documentation.
///
/// Refused (nothing moved) when the mod is not in this instance, is still
/// downloading, or its archive is being verified or written.
pub fn remove(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    loadout_id: i64,
    mod_id: i64,
) -> Result<Removal> {
    let row = read_row(core, loadout_id, mod_id)?;
    refuse_if_busy(core, &row)?;
    let archive = archives::for_mod(core, mod_id)?;
    let others = branches_also_listing(core, loadout_id, mod_id)?;
    if !others.is_empty() {
        return remove_from_this_branch(core, &row, loadout_id, archive.is_some());
    }

    // The files ModLab put in place, then the managed folder.
    let mut to_trash = placed_files(core, registry, data_root, loadout_id, mod_id, &row)?;
    let managed = install::mod_dir(data_root, mod_id);
    if managed.exists() && !to_trash.contains(&managed) {
        to_trash.push(managed);
    }

    let mut plan = Plan::new(core, loadout_id, "mod.remove");
    plan.step(format!(
        "« {} » retiré de la liste (la fiche et le lien restent dans la bibliothèque)",
        row.name
    ));
    if !to_trash.is_empty() {
        plan.step(format!(
            "{} fichier(s) ou dossier(s) installé(s) déplacé(s) dans la corbeille",
            to_trash.len()
        ));
    }
    if archive.is_some() {
        plan.step("archive déplacée dans la corbeille si plus aucune instance ne s'en sert");
    }
    if plan.describe().is_empty() {
        return Err(CoreError::Message(
            "plan de suppression illisible".to_string(),
        ));
    }

    // 1. Files. A failure here (a trash on another volume, a locked file)
    //    leaves everything where it was: the guards already taken put back.
    let file_guards = trash_all(data_root, &to_trash)?;

    // 2. Database, with the archive decision taken after the row is hidden.
    let before = archive.as_ref().map(|a| (a.id, a.state));
    let archive_path = archive.as_ref().map(|a| a.path.clone());
    let outcome = plan.approve().apply(
        |core| -> Result<ArchiveMove> {
            archives::in_sql_transaction(core, || {
                core.soft_delete_mod(mod_id)?;
                let Some(archive) = archive.as_ref() else {
                    return Ok(ArchiveMove::NoArchive);
                };
                if !archives::instances_using(core, archive.id)?.is_empty() {
                    return Ok(ArchiveMove::Kept);
                }
                // The file moves while the row change is still open: if the
                // trash refuses, or the write below fails, the guard puts the
                // file back and the transaction is rolled back.
                let Some(guard) = files::trash_for_rollback(data_root, &archive.path)? else {
                    return Ok(ArchiveMove::NotOnDisk);
                };
                archives::trash_archive(core, archive.id, guard.trashed_path())?;
                Ok(ArchiveMove::Trashed(archive.id, guard))
            })
        },
        |core, moved| {
            let still_listed = loadout::entries(core, loadout_id)?
                .iter()
                .any(|entry| entry.mod_id == mod_id);
            if still_listed {
                return Err(CoreError::Message(
                    "vérification échouée : le mod est encore dans la liste".to_string(),
                ));
            }
            if let Some(path) = to_trash.iter().find(|path| path.exists()) {
                return Err(CoreError::Message(format!(
                    "vérification échouée : {} est encore sur le disque",
                    path.display()
                )));
            }
            if let ArchiveMove::Trashed(archive_id, guard) = moved {
                let row = archives::get(core, *archive_id)?;
                let recorded = row
                    .as_ref()
                    .is_some_and(|row| row.state == ArchiveState::Trashed);
                let in_trash = guard.trashed_path().exists()
                    && archive_path.as_ref().is_some_and(|path| !path.exists());
                if !recorded || !in_trash {
                    return Err(CoreError::Message(
                        "vérification échouée : l'archive n'est pas dans la corbeille".to_string(),
                    ));
                }
            }
            Ok(())
        },
    );

    match outcome {
        Ok(moved) => {
            // Everything is done: nothing below may fail the call.
            let archive_outcome = match moved {
                ArchiveMove::NoArchive => ArchiveOutcome::NoArchive,
                ArchiveMove::Kept => ArchiveOutcome::Kept,
                ArchiveMove::NotOnDisk => ArchiveOutcome::NotOnDisk,
                ArchiveMove::Trashed(archive_id, guard) => {
                    let to = guard.trashed_path().to_path_buf();
                    guard.commit();
                    let payload = serde_json::json!({
                        "archive": archive_id,
                        "trashed_to": to.display().to_string(),
                    });
                    // The journal is a record, not a condition: the move is done.
                    let _ = core.log_event("archive.trashed", &payload.to_string());
                    ArchiveOutcome::Trashed(to)
                }
            };
            let installed_trashed = file_guards.len();
            commit_all(file_guards);
            Ok(Removal {
                installed_trashed,
                archive: archive_outcome,
                only_this_branch: false,
            })
        }
        Err(err) => {
            // The plan restored the branch's entries; the rows it does not
            // know about are put back here, then the guards give the files back.
            let _ = core.restore_mod(mod_id);
            if let Some((archive_id, state)) = before {
                let _ = archives::untrash_archive(core, archive_id, state);
            }
            drop(file_guards);
            Err(err)
        }
    }
}

/// Activer / Désactiver: one orchestration for every game.
///
/// Only an INSTALLED line can be switched (a line that is archived or still
/// downloading has no files in place, and its `source_path` is the archive,
/// which is never renamed). Refused while a transfer or a verification works
/// on the mod's file. Returns `false` (nothing written, nothing journaled)
/// when the line is already in the state asked for and its files agree.
///
/// Order: the game's hook puts the files in place
/// ([`GameAdapter::set_enabled_files`]; Skyrim has none, the flag is all),
/// then the new `source_path` and the flag land in ONE journaled plan
/// (verified afterwards). When any step fails the renames are undone and the
/// row and flag put back, so disk and database never disagree.
///
/// **Branches.** The flag is per branch; the files, and so `source_path`,
/// belong to the shared `mod_` row. Switching in one branch renames the
/// shared file and leaves the other branches' flags alone (nothing
/// resynchronises them, see the test
/// `a_forked_branch_keeps_its_flag_when_the_shared_file_is_renamed`). A branch
/// whose flag says "enabled" while the file is disabled is repaired by
/// clicking Activer there: the hook is asked even when the flag already
/// matches.
pub fn set_enabled(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    loadout_id: i64,
    mod_id: i64,
    enabled: bool,
) -> Result<bool> {
    let row = read_row(core, loadout_id, mod_id)?;
    refuse_if_busy(core, &row)?;
    if row.status != STATUS_INSTALLED {
        return Err(CoreError::Message(format!(
            "« {} » n'est pas installé : installe-le d'abord (statut : {}).",
            row.name, row.status
        )));
    }

    let change = match registry.for_loadout(core, loadout_id)? {
        Some(adapter) => adapter
            .set_enabled_files(data_root, mod_id, &row.source_path, enabled)
            .map_err(CoreError::Message)?,
        None => None,
    };
    if row.enabled == enabled && change.is_none() {
        return Ok(false);
    }
    let new_source = change
        .as_ref()
        .map(|change| change.source.clone())
        .filter(|source| *source != row.source_path);
    let renames: Vec<(PathBuf, PathBuf)> = change
        .as_ref()
        .map(|change| change.renames.clone())
        .unwrap_or_default();

    let mut plan = Plan::new(core, loadout_id, "mod.set_enabled");
    plan.step(format!(
        "« {} » → {}",
        row.name,
        if enabled { "activé" } else { "désactivé" }
    ));
    for (from, to) in &renames {
        plan.step(format!(
            "fichier renommé : {} → {}",
            from.display(),
            to.display()
        ));
    }
    if let Some(source) = &new_source {
        plan.step(format!("emplacement du mod : {}", source.display()));
    }

    let before = core.select_loadout_state(loadout_id)?;
    let expected_source = new_source.clone();
    let outcome = plan.approve().apply(
        |core| {
            archives::in_sql_transaction(core, || {
                if let Some(source) = &expected_source {
                    core.update_mod_source_path(mod_id, &source.display().to_string())?;
                }
                core.set_loadout_entry_enabled(loadout_id, mod_id, enabled)?;
                Ok(())
            })
        },
        |core, ()| {
            let now = read_row(core, loadout_id, mod_id)?;
            if now.enabled != enabled {
                return Err(CoreError::Message(format!(
                    "vérification échouée : le mod {mod_id} n'est pas repassé à {enabled} après écriture"
                )));
            }
            if let Some(source) = &expected_source {
                if now.source_path != *source {
                    return Err(CoreError::Message(
                        "vérification échouée : l'emplacement du mod n'a pas été mis à jour"
                            .to_string(),
                    ));
                }
            }
            for (from, to) in &renames {
                if from.exists() || !to.exists() {
                    return Err(CoreError::Message(format!(
                        "vérification échouée : {} n'est pas à sa place",
                        to.display()
                    )));
                }
            }
            Ok(())
        },
    );
    if let Err(err) = outcome {
        // The plan puts the flags back; the rest is put back here: the row's
        // old location, then the files (last rename first).
        let _ = core.replace_loadout_entries(loadout_id, &before);
        if new_source.is_some() {
            let _ = core.update_mod_source_path(mod_id, &row.source_path.display().to_string());
        }
        undo_renames(&change);
        return Err(err);
    }
    Ok(true)
}

/// Put renamed files back under their old names, last rename first. Best
/// effort: the caller is already reporting the failure that led here.
fn undo_renames(change: &Option<EnabledChange>) {
    let Some(change) = change else { return };
    for (from, to) in change.renames.iter().rev() {
        if to.exists() && !from.exists() {
            let _ = std::fs::rename(to, from);
        }
    }
}

/// The other branches (any instance) that still list the mod. Empty: this
/// branch is the last one, and Supprimer is the full removal.
pub fn branches_also_listing(core: &Core, loadout_id: i64, mod_id: i64) -> Result<Vec<i64>> {
    core.select_other_loadouts_listing(mod_id, loadout_id)
}

/// The other branches (any instance) that still list the mod, as labels for a
/// message: the branch name, followed by `(instance X)` when it belongs to
/// another instance than `loadout_id`. Empty when this branch is the last one.
pub fn other_branch_labels(core: &Core, loadout_id: i64, mod_id: i64) -> Result<Vec<String>> {
    let others = branches_also_listing(core, loadout_id, mod_id)?;
    if others.is_empty() {
        return Ok(Vec::new());
    }
    let branches = loadout::list(core)?;
    let here = branches
        .iter()
        .find(|branch| branch.id == loadout_id)
        .map(|branch| branch.instance_id);
    Ok(others
        .iter()
        .map(|id| match branches.iter().find(|branch| branch.id == *id) {
            Some(branch) if Some(branch.instance_id) == here => branch.name.clone(),
            Some(branch) => format!("{} (instance {})", branch.name, branch.instance_name),
            None => format!("n°{id} (à la corbeille)"),
        })
        .collect())
}

/// Refuse (French message naming the other branches) when another branch
/// still lists the mod. A client calls it before any action of its own.
pub fn refuse_if_shared(core: &Core, loadout_id: i64, mod_id: i64) -> Result<()> {
    let names = other_branch_labels(core, loadout_id, mod_id)?;
    if names.is_empty() {
        return Ok(());
    }
    Err(CoreError::Message(format!(
        "Installé aussi dans la branche {}. Désinstalle-le d'abord là-bas, ou supprime-le ici seulement.",
        names.join(", ")
    )))
}

/// Another branch still lists the mod: take it out of this branch's list and
/// nothing else. One journaled plan; the branch's entries are snapshotted
/// before and put back if the write or its check fails.
fn remove_from_this_branch(
    core: &Core,
    row: &LoadoutEntryRow,
    loadout_id: i64,
    has_archive: bool,
) -> Result<Removal> {
    let mod_id = row.mod_id;
    let mut plan = Plan::new(core, loadout_id, "mod.remove_entry");
    plan.step(format!(
        "« {} » retiré de cette branche seulement (une autre branche le liste encore : \
         fichiers installés, fiche et archive gardés)",
        row.name
    ));
    let before = core.select_loadout_state(loadout_id)?;
    let outcome = plan.approve().apply(
        |core| core.delete_loadout_entry(loadout_id, mod_id),
        |core, ()| {
            let still_here = loadout::entries(core, loadout_id)?
                .iter()
                .any(|entry| entry.mod_id == mod_id);
            if still_here {
                return Err(CoreError::Message(
                    "vérification échouée : le mod est encore dans la liste".to_string(),
                ));
            }
            if core.select_mod_archive(mod_id)?.is_none() {
                return Err(CoreError::Message(
                    "vérification échouée : la fiche du mod a disparu".to_string(),
                ));
            }
            Ok(())
        },
    );
    if let Err(err) = outcome {
        // The plan puts the list back when the write or the check fails; a
        // failure of the journal entry that comes last is not covered by it.
        let _ = core.replace_loadout_entries(loadout_id, &before);
        return Err(err);
    }
    Ok(Removal {
        installed_trashed: 0,
        archive: if has_archive {
            ArchiveOutcome::Kept
        } else {
            ArchiveOutcome::NoArchive
        },
        only_this_branch: true,
    })
}

/// What the removal did to the archive, before its guard is committed.
enum ArchiveMove {
    NoArchive,
    Kept,
    NotOnDisk,
    Trashed(i64, TrashGuard),
}

/// The mod's row in this instance, hidden rows excluded.
fn read_row(core: &Core, loadout_id: i64, mod_id: i64) -> Result<LoadoutEntryRow> {
    loadout::entries(core, loadout_id)?
        .into_iter()
        .find(|row| row.mod_id == mod_id)
        .ok_or_else(|| {
            CoreError::Message("Ce mod n'est plus dans la liste de cette instance.".to_string())
        })
}

/// Refuse while a transfer or a verification works on the mod's file.
fn refuse_if_busy(core: &Core, row: &LoadoutEntryRow) -> Result<()> {
    if row.status == STATUS_DOWNLOADING {
        return Err(CoreError::Message(format!(
            "« {} » est en cours de téléchargement : attends la fin du transfert.",
            row.name
        )));
    }
    if let Some(archive) = archives::for_mod(core, row.mod_id)? {
        if archive.state == ArchiveState::Hashing {
            return Err(CoreError::Message(format!(
                "« {} » est en cours de vérification : attends un instant.",
                row.name
            )));
        }
        if archives::transfer_under_way(core, archive.id)? {
            return Err(CoreError::Message(format!(
                "Un téléchargement de « {} » est en cours : attends la fin du transfert.",
                row.name
            )));
        }
    }
    Ok(())
}

/// The files the game's adapter put in place for an installed mod. Nothing
/// for a row that is not installed: its `source_path` is then the archive,
/// which must never be taken for an installed file.
fn placed_files(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    loadout_id: i64,
    mod_id: i64,
    row: &LoadoutEntryRow,
) -> Result<Vec<PathBuf>> {
    if row.status != STATUS_INSTALLED {
        return Ok(Vec::new());
    }
    // The folder the instance really uses, wherever it sits, so a game can
    // check its record of placed files against it.
    let instance_root = loadout::list(core)?
        .into_iter()
        .find(|branch| branch.id == loadout_id)
        .and_then(|branch| crate::instance_root::effective_instance_root(core, branch.instance_id));
    let listed = registry
        .for_loadout(core, loadout_id)?
        .and_then(|adapter| {
            adapter.retract_files(
                data_root,
                mod_id,
                &row.source_path,
                instance_root.as_deref(),
            )
        })
        .unwrap_or_default();
    // A safety belt on the game's answer: the line's own archive and anything
    // in the downloads folder is never an installed file, whatever the game
    // says (a row whose `source_path` is its archive would otherwise send the
    // archive to the trash as if it were installed).
    let mut protected: Vec<String> = Vec::new();
    if let Some(archive) = archives::for_mod(core, mod_id)? {
        protected.push(archives::path_key(&archive.path));
    }
    if let Some(path) = &row.archive_path {
        protected.push(archives::path_key(path));
    }
    let downloads = archives::path_key(&crate::download_dirs::resolve_downloads_root(
        core, data_root,
    ));
    let downloads = downloads.trim_end_matches('/').to_string();
    let mut unique: Vec<PathBuf> = Vec::new();
    for path in listed {
        let key = archives::path_key(&path);
        let in_downloads = !downloads.is_empty() && key.starts_with(&format!("{downloads}/"));
        if protected.contains(&key) || in_downloads || unique.contains(&path) {
            continue;
        }
        unique.push(path);
    }
    Ok(unique)
}

/// Move each path to the trash, holding a guard on every move. If one move
/// fails, the guards already taken are dropped: the earlier files come back.
fn trash_all(data_root: &Path, paths: &[PathBuf]) -> Result<Vec<TrashGuard>> {
    let mut guards = Vec::new();
    for path in paths {
        if let Some(guard) = files::trash_for_rollback(data_root, path)? {
            guards.push(guard);
        }
    }
    Ok(guards)
}

fn commit_all(guards: Vec<TrashGuard>) {
    for guard in guards {
        guard.commit();
    }
}

#[cfg(test)]
#[path = "mod_lifecycle_tests.rs"]
mod tests;
