//! « Déplacer les données » : move the whole data root to another folder, then
//! tell the database and the setting.
//!
//! Same engine as the move of one instance ([`crate::relocate`]), with what is
//! specific to the root: the database lives inside it, and the setting that
//! remembers it lives outside.
//!
//! Order, and what a failure leaves (the old root and the old setting are
//! always intact and usable):
//!
//! 1. [`plan_data_move`] (the dry run) changes nothing and reports.
//! 2. [`transfer_data_root`] moves the folder: a rename on one disk, a verified
//!    copy on another (the old root is kept). A copy gives back the hard links
//!    between two names that are both inside the root (a download and the jar
//!    placed from it), so the room taken does not double. A partial copy goes
//!    to the internal trash of its own disk.
//! 3. [`commit_data_move`] opens the database of the NEW place (the copy, never
//!    the old file), takes a safety copy of it, writes every path that began
//!    with the old root again under the new one (one SQL transaction with the
//!    journal entry [`MOVED`]; the `placed/` registers likewise), and only then
//!    writes the setting. When anything fails the transfer is undone.
//! 4. After a copy the old root waits. At the next start, once the engine runs
//!    on the new root, [`release_old_data_root`] sends it to the Windows
//!    recycle bin by itself (decision of 2026-11-30), once; ModLab never
//!    deletes it: when the bin refuses, it is kept and said.
//!
//! The caller must have closed its own handle on the database of the old root
//! before step 2 (a folder holding an open file cannot be renamed on Windows,
//! and a copy must see a quiet file). [`move_data_root`] does so by taking the
//! [`Core`] by value.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};

use crate::data_root;
use crate::instance_move::{has_dot_segment, release_folder, same_or_inside, ReleasedFolder};
use crate::path_repair;
use crate::progress::ProgressFn;
use crate::relocate::{self, Transfer, TransferOps, TreeListing};
use crate::trash::{format_size, Recycler};
use crate::{Core, CoreError, Result};

/// Journal kind (written in the database of the new place): the data moved.
/// Payload: `from`, `to`, `mode` (`rename` or `copy`), `keptOld`, `files`,
/// `bytes`, `rows`.
pub const MOVED: &str = "data.moved";
/// Journal kind: an old data root left for the Windows recycle bin.
pub const OLD_RELEASED: &str = "data.old_released";
/// Journal kind: an old data root stays where it is (the bin refused it, or it
/// must not be touched); it is not tried again.
pub const OLD_KEPT: &str = "data.old_kept";

const BACKUP_TAG: &str = "data-move";

fn say(text: impl Into<String>) -> CoreError {
    CoreError::Message(text.into())
}

/// Where a running move is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataPhase {
    /// Files are being copied.
    Copy,
    /// Copies are being checked (size and BLAKE3).
    Verify,
    /// The database and the registers are being written.
    Database,
}

/// `(phase, done, total)` in bytes; for [`DataPhase::Database`] `(0, 1)` then
/// `(1, 1)`.
pub type PhaseFn<'a> = dyn Fn(DataPhase, u64, u64) + 'a;

/// The dry run: what a move would do, and whether it is allowed.
#[derive(Debug, Clone)]
pub struct DataMovePlan {
    pub from: PathBuf,
    pub to: PathBuf,
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// Of `bytes`, the internal trash (`trash/`), counted apart.
    pub trash_bytes: u64,
    /// One disk: the move is a rename and takes no room.
    pub same_volume: bool,
    pub free_bytes: Option<u64>,
    /// Room the copy needs on the destination disk (0 for a rename).
    pub needed_bytes: u64,
    /// Extra names of a file that are recreated as hard links in a copy (a jar
    /// placed from a download, both inside the root): they take no room. 0 for
    /// a rename, which keeps every link.
    pub relinked_files: u64,
    pub relinked_bytes: u64,
    /// Files with another name OUTSIDE the root (or whose identity is not
    /// known): a copy makes them plain files. Their size is already in
    /// `needed_bytes`. 0 for a rename.
    pub unlinked_files: u64,
    pub unlinked_bytes: u64,
    /// Database values and register lines that would be written again.
    pub rows: usize,
    pub register_lines: usize,
    /// Why the move is not allowed (French). `None`: it can go ahead.
    pub refusal: Option<String>,
    listing: TreeListing,
}

/// What a finished move did.
#[derive(Debug, Clone)]
pub struct DataMoveOutcome {
    pub from: PathBuf,
    pub to: PathBuf,
    pub how: Transfer,
    /// A copy keeps the old root until a human lets it go.
    pub kept_old: bool,
    pub rows: usize,
    pub register_lines: usize,
    /// The safety copy of the database, next to the database of the new place.
    pub db_backup: Option<PathBuf>,
}

fn in_trash(entry: &relocate::TreeEntry) -> bool {
    entry
        .rel
        .components()
        .next()
        .is_some_and(|first| first.as_os_str() == "trash")
}

/// Dry run. Reads the database and the disks; writes nothing. A move that is
/// not allowed comes back as `Ok` with [`DataMovePlan::refusal`] set.
pub fn plan_data_move(
    core: &Core,
    data_root: &Path,
    destination: &str,
    ops: &TransferOps<'_>,
) -> Result<DataMovePlan> {
    let from = data_root::absolute(data_root)?;
    let destination = crate::game_paths::clean_path(destination)?;
    let to = PathBuf::from(destination);
    if !from.is_dir() {
        return Err(say(format!(
            "Le dossier de données est introuvable : {}.",
            from.display()
        )));
    }
    let listing = relocate::list_tree_linked(&from, &*ops.link_count, &*ops.file_identity)?;
    let stats = listing.stats.clone();
    let trash_bytes = listing
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && in_trash(entry))
        .map(|entry| entry.bytes)
        .sum();
    let same_volume = (ops.same_volume)(&from, &to);
    let needed_bytes = if same_volume {
        0
    } else {
        stats.bytes.saturating_sub(stats.relinked_bytes)
    };
    let free_bytes = (ops.free_bytes)(&to);
    let (relinked_files, relinked_bytes, unlinked_files, unlinked_bytes) = if same_volume {
        (0, 0, 0, 0)
    } else {
        (
            stats.relinked_files,
            stats.relinked_bytes,
            stats
                .linked_files
                .saturating_sub(stats.relinked_files + stats.link_primaries),
            stats
                .linked_bytes
                .saturating_sub(stats.relinked_bytes + stats.link_primary_bytes),
        )
    };

    let mut refusal: Option<String> = None;
    let refuse = |slot: &mut Option<String>, why: String| {
        if slot.is_none() {
            *slot = Some(why);
        }
    };
    if !to.is_absolute() || has_dot_segment(&to) {
        refuse(
            &mut refusal,
            "Choisis un dossier complet (un chemin absolu, sans « .. »).".into(),
        );
    } else if same_or_inside(&to, &from) {
        refuse(
            &mut refusal,
            "La destination est le dossier actuel ou se trouve dedans : choisis un autre endroit."
                .into(),
        );
    } else if same_or_inside(&from, &to) {
        refuse(
            &mut refusal,
            "La destination contient le dossier actuel des données : choisis un autre endroit."
                .into(),
        );
    } else if to.exists() {
        match fs::read_dir(&to) {
            Ok(mut entries) if to.is_dir() => {
                if entries.next().is_some() {
                    refuse(&mut refusal, "Le dossier de destination n'est pas vide : choisis un dossier vide ou un nouveau nom.".into());
                }
            }
            _ => refuse(
                &mut refusal,
                "La destination existe déjà et n'est pas un dossier utilisable.".into(),
            ),
        }
    }
    if let Some(free) = free_bytes {
        if free < needed_bytes {
            refuse(
                &mut refusal,
                format!(
                "Il n'y a pas assez de place sur le disque de destination : il faut {} et il reste {}.",
                format_size(needed_bytes),
                format_size(free)
            ));
        }
    }
    if refusal.is_none() {
        if let Some(why) = path_repair::incomplete_paths_refusal(core, &from)? {
            refuse(&mut refusal, why);
        }
    }
    let rewrite = if refusal.is_none() {
        let rewrite = relocate::plan_rewrite(core, &from, &from, &to)?;
        if !rewrite.collisions.is_empty() {
            refuse(
                &mut refusal,
                format!(
                "Le déplacement ferait apparaître {} archive(s) en double : rien n'est modifié.",
                rewrite.collisions.len()
            ),
            );
        }
        Some(rewrite)
    } else {
        None
    };

    Ok(DataMovePlan {
        from,
        to,
        files: stats.files,
        dirs: stats.dirs,
        bytes: stats.bytes,
        trash_bytes,
        same_volume,
        free_bytes,
        needed_bytes,
        relinked_files,
        relinked_bytes,
        unlinked_files,
        unlinked_bytes,
        rows: rewrite.as_ref().map_or(0, relocate::RewritePlan::rows),
        register_lines: rewrite
            .as_ref()
            .map_or(0, relocate::RewritePlan::register_lines),
        refusal,
        listing,
    })
}

/// Step 2: move the folder. Needs no database: the caller has closed its own.
/// Refuses a plan that carries a refusal. Fails: the old root is as it was and
/// nothing of the attempt stays at the destination.
pub fn transfer_data_root(
    plan: &DataMovePlan,
    ops: &TransferOps<'_>,
    progress: Option<&PhaseFn<'_>>,
) -> Result<Transfer> {
    if let Some(why) = &plan.refusal {
        return Err(say(why.clone()));
    }
    // The tally counts three passes over the bytes actually copied: the copy,
    // then the hash of each side. The first third is the copy.
    let adapt = |done: u64, total: u64| {
        if let Some(progress) = progress {
            let phase = if done.saturating_mul(3) <= total {
                DataPhase::Copy
            } else {
                DataPhase::Verify
            };
            progress(phase, done, total);
        }
    };
    let progress_fn: &ProgressFn<'_> = &adapt;
    relocate::transfer_tree(
        &plan.from,
        &plan.from,
        &plan.to,
        &plan.listing,
        ops,
        Some(progress_fn),
    )
}

/// Put the database file and the registers back as they were before the
/// rewrite (only used when the setting could not be written after it).
fn restore_rewrite(db_path: Option<&Path>, backup: Option<&Path>, new_root: &Path) {
    if let (Some(db_path), Some(backup)) = (db_path, backup) {
        let _ = fs::copy(backup, db_path);
    }
    let suffix = format!(".before-{BACKUP_TAG}.bak");
    if let Ok(entries) = fs::read_dir(new_root.join("placed")) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(original) = name.strip_suffix(&suffix) {
                let _ = fs::copy(&path, path.with_file_name(original));
            }
        }
    }
}

/// Step 3: switch the database of the new place and the setting. When this
/// fails the transfer is undone (rename back, or the copy to the internal
/// trash), the database and registers are as they were, and the setting is
/// untouched.
pub fn commit_data_move(
    plan: &DataMovePlan,
    how: Transfer,
    settings_file: &Path,
    ops: &TransferOps<'_>,
    progress: Option<&PhaseFn<'_>>,
) -> Result<DataMoveOutcome> {
    let committed = Cell::new(false);
    let db_path: RefCell<Option<PathBuf>> = RefCell::new(None);
    let backup_path: RefCell<Option<PathBuf>> = RefCell::new(None);
    let switched = (|| {
        if let Some(progress) = progress {
            progress(DataPhase::Database, 0, 1);
        }
        let core = data_root::open_at(&plan.to)?;
        *db_path.borrow_mut() = core
            .db
            .path()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let backup = relocate::backup_database(&core, BACKUP_TAG)?;
        backup_path.borrow_mut().clone_from(&backup);
        let rewrite = relocate::plan_rewrite(&core, &plan.to, &plan.from, &plan.to)?;
        let payload = serde_json::json!({
            "from": plan.from.to_string_lossy(),
            "to": plan.to.to_string_lossy(),
            "mode": if how == Transfer::Renamed { "rename" } else { "copy" },
            "keptOld": how == Transfer::Copied,
            "files": plan.files,
            "bytes": plan.bytes,
            "rows": rewrite.rows(),
        });
        let unwritten = relocate::apply_rewrite(&core, &rewrite, BACKUP_TAG, MOVED, &payload, ops)?;
        committed.set(true);
        // The registers of the new place must not name the old root, which is
        // about to go to the bin: a register that cannot be written fails the move.
        if let Some(file) = unwritten.first() {
            return Err(say(format!(
                "Un registre de la copie n'a pas pu être réécrit ({}).",
                file.display()
            )));
        }
        let counts = (rewrite.rows(), rewrite.register_lines());
        // Close the database before the setting says "use it".
        drop(core);
        // The setting is written LAST: until then the old root is the one in use.
        data_root::write_setting(settings_file, &plan.to)?;
        if let Some(progress) = progress {
            progress(DataPhase::Database, 1, 1);
        }
        Ok::<_, CoreError>((backup, counts))
    })();
    match switched {
        Ok((db_backup, (rows, register_lines))) => Ok(DataMoveOutcome {
            from: plan.from.clone(),
            to: plan.to.clone(),
            how,
            kept_old: how == Transfer::Copied,
            rows,
            register_lines,
            db_backup,
        }),
        Err(err) => {
            if committed.get() {
                restore_rewrite(
                    db_path.borrow().as_deref(),
                    backup_path.borrow().as_deref(),
                    &plan.to,
                );
            }
            let undone = relocate::undo_transfer(&plan.from, &plan.from, &plan.to, how, ops);
            Err(match undone {
                Ok(()) => say(format!(
                    "{err} Le déplacement est annulé : les données sont restées à leur place."
                )),
                Err(undo) => say(format!("{err} {undo}")),
            })
        }
    }
}

/// All three steps in a row. Takes the [`Core`] by value: it is dropped (the
/// database file closed) before the folder moves, whatever the outcome. The
/// caller opens the old root again when this fails.
pub fn move_data_root(
    core: Core,
    data_root: &Path,
    destination: &str,
    settings_file: &Path,
    ops: &TransferOps<'_>,
    progress: Option<&PhaseFn<'_>>,
) -> Result<DataMoveOutcome> {
    let plan = plan_data_move(&core, data_root, destination, ops)?;
    if let Some(why) = &plan.refusal {
        return Err(say(why.clone()));
    }
    drop(core);
    let how = transfer_data_root(&plan, ops, progress)?;
    commit_data_move(&plan, how, settings_file, ops, progress)
}

// ---------------------------------------------------------------------------
// The old root
// ---------------------------------------------------------------------------

/// The old data roots that a copy kept and nobody settled yet, oldest first,
/// each with the second (Unix time, UTC) at which the move was written in the
/// journal. Read from the journal of the database in use.
fn pending_dated(core: &Core) -> Result<Vec<(PathBuf, i64)>> {
    let mut stmt = core.db.prepare(
        "SELECT kind, payload, CAST(strftime('%s', occurred_at) AS INTEGER)          FROM event WHERE kind IN (?1, ?2, ?3) ORDER BY id",
    )?;
    let rows = stmt
        .query_map([MOVED, OLD_RELEASED, OLD_KEPT], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?.unwrap_or(0),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut pending: Vec<(String, i64)> = Vec::new();
    for (kind, payload, at) in rows {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        let Some(from) = json["from"].as_str() else {
            continue;
        };
        if kind == MOVED {
            if json["keptOld"].as_bool() == Some(true) {
                pending.push((from.to_string(), at));
            }
        } else {
            pending.retain(|(kept, _)| kept != from);
        }
    }
    Ok(pending
        .into_iter()
        .map(|(path, at)| (PathBuf::from(path), at))
        .collect())
}

/// The old data roots that a copy kept and nobody settled yet, oldest first.
pub fn pending_old_data_roots(core: &Core) -> Result<Vec<PathBuf>> {
    Ok(pending_dated(core)?
        .into_iter()
        .map(|(path, _)| path)
        .collect())
}

/// Seconds a database file may be younger than the journal line before it
/// counts as « written after the copy ».
const NEWER_SLACK_SECS: i64 = 2;

/// Does the old root hold a database written after the copy was made? Then
/// someone used the old root since, and what it holds is not in the new one.
fn has_newer_database(old: &Path, moved_at: i64) -> bool {
    [
        old.join("db").join("modlab.db"),
        old.join("db").join("modlab.db-wal"),
        old.join("modlab.db"),
        old.join("modlab.db-wal"),
    ]
    .iter()
    .filter_map(|file| fs::metadata(file).ok()?.modified().ok())
    .filter_map(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
    .any(|age| i64::try_from(age.as_secs()).unwrap_or(i64::MAX) > moved_at + NEWER_SLACK_SECS)
}

/// Send the old data roots a copy kept to the Windows recycle bin, through the
/// same [`Recycler`] as the internal trash. The host calls it once, at the
/// start that follows a successful move (the engine opened on the new root
/// without error). ModLab deletes nothing: when the bin cannot take a folder it
/// stays and the report says why.
///
/// Each old root is settled ONCE: sent (`data.old_released`) or kept
/// (`data.old_kept`), so a refused folder is not tried again at every start.
/// Never touched, and kept with a reason: the root in use, a folder that
/// contains it or sits inside it, and an old root whose database is newer than
/// the copy (it was used after the move).
pub fn release_old_data_root(
    core: &Core,
    active_root: &Path,
    recycler: &dyn Recycler,
) -> Result<Vec<ReleasedFolder>> {
    let mut report = Vec::new();
    for (old, moved_at) in pending_dated(core)? {
        let kept = |why: &str| -> Result<ReleasedFolder> {
            let payload = serde_json::json!({
                "from": old.to_string_lossy(),
                "reason": why,
            });
            core.log_event(OLD_KEPT, &payload.to_string())?;
            Ok(ReleasedFolder {
                path: old.clone(),
                bytes: 0,
                stayed: Some(why.to_string()),
            })
        };
        if !old.is_absolute() || old.parent().is_none() || has_dot_segment(&old) {
            report.push(kept("chemin enregistré non valide")?);
            continue;
        }
        if same_or_inside(active_root, &old) || same_or_inside(&old, active_root) {
            report.push(kept(
                "ce dossier est celui que ModLab utilise (ou il le contient) : il n'est pas touché",
            )?);
            continue;
        }
        if has_newer_database(&old, moved_at) {
            report.push(kept(
                "il contient une base plus récente que la copie : il n'est pas touché, vérifie-le avant d'en faire quoi que ce soit",
            )?);
            continue;
        }
        let journal = |gone: bool| -> Result<()> {
            let payload = serde_json::json!({
                "from": old.to_string_lossy(),
                "alreadyGone": gone,
            });
            core.log_event(OLD_RELEASED, &payload.to_string())
                .map(|_| ())
        };
        let released = release_folder(&old, recycler, &journal)?;
        if let Some(why) = &released.stayed {
            let payload = serde_json::json!({
                "from": old.to_string_lossy(),
                "reason": why,
            });
            core.log_event(OLD_KEPT, &payload.to_string())?;
        }
        report.push(released);
    }
    Ok(report)
}

#[cfg(test)]
#[path = "data_move_tests.rs"]
mod tests;
