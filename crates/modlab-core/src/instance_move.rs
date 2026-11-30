//! « Déplacer l'instance » : move the folder one instance owns to another
//! place, and tell the database.
//!
//! The Core does not know which game has such a folder: the adapter says so
//! through `instance_root_policy` (`PerInstanceRoot`). The heavy work is the
//! generic engine in [`crate::relocate`]; this file decides what to move,
//! refuses what must not be moved, and keeps the old folder until a human
//! agrees to let it go.
//!
//! Order, and what a failure leaves:
//!
//! 1. [`plan_instance_move`] (the dry run) changes nothing and reports.
//! 2. [`transfer_instance_folder`] moves the folder: a rename on one disk, a
//!    verified copy on another (the old folder is kept). Fails: old folder
//!    intact, the database untouched, a partial copy in the internal trash.
//! 3. [`commit_instance_move`] writes the database (safety copy first, one SQL
//!    transaction, journal entry [`MOVED`]). Fails: the transfer is undone.
//! 4. After a copy the old folder waits only for a moment: the host calls
//!    [`release_old_folders`] right after the switch (decision of 2026-11-30),
//!    which sends it to the Windows recycle bin through the host's
//!    [`Recycler`]; ModLab never deletes it: when the bin refuses, it is kept
//!    and said.

use std::fs;
use std::path::{Path, PathBuf};

use crate::adapter_registry::AdapterRegistry;
use crate::game_adapter::InstanceRootPolicy;
use crate::instance_root::{instance_root_paths, instances_base};
use crate::path_repair;
use crate::progress::ProgressFn;
use crate::relocate::{self, Transfer, TransferOps, TreeListing};
use crate::trash::{format_size, RecycleError, Recycler};
use crate::{loadout, Core, CoreError, Result};

/// Journal kind: an instance folder moved. Payload: `instanceId`, `from`, `to`,
/// `mode` (`rename` or `copy`), `keptOld`, `files`, `bytes`, `rows`.
pub const MOVED: &str = "instance.moved";
/// Journal kind: an old folder left for the Windows recycle bin.
pub const OLD_RELEASED: &str = "instance.old_released";

fn say(text: impl Into<String>) -> CoreError {
    CoreError::Message(text.into())
}

/// The dry run: what a move would do, and whether it is allowed.
#[derive(Debug, Clone)]
pub struct MovePlan {
    pub instance_id: i64,
    pub from: PathBuf,
    pub to: PathBuf,
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// One disk: the move is a rename and takes no room.
    pub same_volume: bool,
    /// Free room on the destination disk, when known.
    pub free_bytes: Option<u64>,
    /// Room the copy needs on the destination disk (0 for a rename).
    pub needed_bytes: u64,
    /// Files that are hard links today (a mod jar linked to its download) and
    /// would become copies of their own, and the room those copies add. Only
    /// when the move crosses disks.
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
pub struct MoveOutcome {
    pub from: PathBuf,
    pub to: PathBuf,
    pub how: Transfer,
    /// A copy leaves the old folder in place; the host then sends it to the bin.
    pub kept_old: bool,
    pub rows: usize,
    pub register_lines: usize,
    /// Registers (`placed/`) that could not be written after the switch; they
    /// are repaired at the next start.
    pub registers_unwritten: usize,
    /// The safety copy of the database taken before the switch.
    pub db_backup: Option<PathBuf>,
}

pub(crate) fn has_dot_segment(path: &Path) -> bool {
    path.components().any(|part| {
        matches!(
            part,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    })
}

pub(crate) fn same_or_inside(path: &Path, folder: &Path) -> bool {
    relocate::rebase(&path.to_string_lossy(), folder, Path::new("x")).is_some()
}

/// The folder this instance really uses, when its game gives one.
fn instance_folder(
    core: &Core,
    registry: &AdapterRegistry,
    instance_id: i64,
) -> Result<(String, PathBuf)> {
    let game_id = loadout::list(core)?
        .into_iter()
        .find(|branch| branch.instance_id == instance_id)
        .map(|branch| branch.game_id)
        .ok_or_else(|| say(format!("instance {instance_id} introuvable")))?;
    let adapter = registry
        .get(&game_id)
        .ok_or_else(|| say(format!("jeu inconnu : {game_id}")))?;
    if !matches!(
        adapter.instance_root_policy(),
        InstanceRootPolicy::PerInstanceRoot { .. }
    ) {
        return Err(say(
            "Cette instance n'a pas de dossier à elle : rien à déplacer.",
        ));
    }
    let root = instance_root_paths(core, instance_id)?
        .effective
        .ok_or_else(|| say("Cette instance n'a pas encore de dossier : rien à déplacer."))?;
    Ok((game_id, root))
}

/// Dry run. Reads the database and the disks; writes nothing. A move that is
/// not allowed comes back as `Ok` with [`MovePlan::refusal`] set, so the
/// screen can say why.
pub fn plan_instance_move(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    instance_id: i64,
    destination: &str,
    ops: &TransferOps<'_>,
) -> Result<MovePlan> {
    let (_, from) = instance_folder(core, registry, instance_id)?;
    let destination = crate::game_paths::clean_path(destination)?;
    let to = PathBuf::from(destination);
    if !from.is_dir() {
        return Err(say(format!(
            "Le dossier de l'instance est introuvable : {}.",
            from.display()
        )));
    }
    let listing = relocate::list_tree(&from, &*ops.link_count)?;
    let stats = listing.stats.clone();
    let same_volume = (ops.same_volume)(&from, &to);
    let needed_bytes = if same_volume { 0 } else { stats.bytes };
    let free_bytes = (ops.free_bytes)(&to);
    let (unlinked_files, unlinked_bytes) = if same_volume {
        (0, 0)
    } else {
        (stats.linked_files, stats.linked_bytes)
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
            "La destination est l'ancien dossier ou se trouve dedans : choisis un autre endroit."
                .into(),
        );
    } else if same_or_inside(&from, &to) {
        refuse(
            &mut refusal,
            "La destination contient l'ancien dossier : choisis un autre endroit.".into(),
        );
    } else if same_or_inside(data_root, &from) {
        refuse(&mut refusal, "Le dossier de l'instance contient les données de ModLab : il ne peut pas être déplacé ainsi.".into());
    }
    if refusal.is_none() && to.exists() {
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
    if refusal.is_none() {
        if let Some(free) = free_bytes {
            if free < needed_bytes {
                refuse(&mut refusal, format!(
                    "Il n'y a pas assez de place sur le disque de destination : il faut {} et il reste {}.",
                    format_size(needed_bytes),
                    format_size(free)
                ));
            }
        }
    }
    if refusal.is_none() {
        if let Some(why) = path_repair::incomplete_paths_refusal(core, data_root)? {
            refuse(&mut refusal, why);
        }
    }
    let rewrite = if refusal.is_none() {
        let rewrite = relocate::plan_rewrite(core, data_root, &from, &to)?;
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

    Ok(MovePlan {
        instance_id,
        from,
        to,
        files: stats.files,
        dirs: stats.dirs,
        bytes: stats.bytes,
        same_volume,
        free_bytes,
        needed_bytes,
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

/// Step 2: move the folder. Needs no database, so a host can run it without
/// holding the Core. Refuses a plan that carries a refusal.
pub fn transfer_instance_folder(
    data_root: &Path,
    plan: &MovePlan,
    ops: &TransferOps<'_>,
    progress: Option<&ProgressFn<'_>>,
) -> Result<Transfer> {
    if let Some(why) = &plan.refusal {
        return Err(say(why.clone()));
    }
    relocate::transfer_tree(
        data_root,
        &plan.from,
        &plan.to,
        &plan.listing,
        ops,
        progress,
    )
}

/// Step 3: switch the database to the new folder. When this fails the
/// transfer is undone (rename back, or the copy to the internal trash) and the
/// database is as it was.
pub fn commit_instance_move(
    core: &Core,
    data_root: &Path,
    plan: &MovePlan,
    how: Transfer,
    ops: &TransferOps<'_>,
) -> Result<MoveOutcome> {
    let tag = format!("move-{}", plan.instance_id);
    let switched = (|| {
        let db_backup = relocate::backup_database(core, &tag)?;
        let rewrite = relocate::plan_rewrite(core, data_root, &plan.from, &plan.to)?;
        let payload = serde_json::json!({
            "instanceId": plan.instance_id,
            "from": plan.from.to_string_lossy(),
            "to": plan.to.to_string_lossy(),
            "mode": if how == Transfer::Renamed { "rename" } else { "copy" },
            "keptOld": how == Transfer::Copied,
            "files": plan.files,
            "bytes": plan.bytes,
            "rows": rewrite.rows(),
        });
        // After the commit the move is done: a register that could not be
        // written is repaired at the next start, never a reason to undo.
        let unwritten = relocate::apply_rewrite(core, &rewrite, &tag, MOVED, &payload, ops)?;
        Ok::<_, CoreError>((
            db_backup,
            rewrite.rows(),
            rewrite.register_lines(),
            unwritten.len(),
        ))
    })();
    match switched {
        Ok((db_backup, rows, register_lines, registers_unwritten)) => Ok(MoveOutcome {
            registers_unwritten,
            from: plan.from.clone(),
            to: plan.to.clone(),
            how,
            kept_old: how == Transfer::Copied,
            rows,
            register_lines,
            db_backup,
        }),
        Err(err) => {
            let undone = relocate::undo_transfer(data_root, &plan.from, &plan.to, how, ops);
            Err(match undone {
                Ok(()) => say(format!(
                    "{err} Le déplacement est annulé : l'instance est restée à sa place."
                )),
                Err(undo) => say(format!("{err} {undo}")),
            })
        }
    }
}

/// All three steps in a row, for a client that has no need to split them.
pub fn move_instance(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    instance_id: i64,
    destination: &str,
    ops: &TransferOps<'_>,
    progress: Option<&ProgressFn<'_>>,
) -> Result<MoveOutcome> {
    let plan = plan_instance_move(core, registry, data_root, instance_id, destination, ops)?;
    let how = transfer_instance_folder(data_root, &plan, ops, progress)?;
    commit_instance_move(core, data_root, &plan, how, ops)
}

// ---------------------------------------------------------------------------
// The old folder
// ---------------------------------------------------------------------------

/// The old folders of this instance that a copy kept and nobody released yet,
/// oldest first. Read from the journal.
pub fn pending_old_folders(core: &Core, instance_id: i64) -> Result<Vec<PathBuf>> {
    let mut stmt = core
        .db
        .prepare("SELECT kind, payload FROM event WHERE kind IN (?1, ?2) ORDER BY id")?;
    let rows = stmt
        .query_map([MOVED, OLD_RELEASED], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut pending: Vec<String> = Vec::new();
    for (kind, payload) in rows {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        if json["instanceId"].as_i64() != Some(instance_id) {
            continue;
        }
        let Some(from) = json["from"].as_str() else {
            continue;
        };
        if kind == MOVED {
            if json["keptOld"].as_bool() == Some(true) {
                pending.push(from.to_string());
            }
        } else {
            pending.retain(|kept| kept != from);
        }
    }
    Ok(pending.into_iter().map(PathBuf::from).collect())
}

/// What happened to one old folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedFolder {
    pub path: PathBuf,
    pub bytes: u64,
    /// `None`: it went to the Windows recycle bin (or was already gone).
    /// `Some`: why it stayed where it is (French).
    pub stayed: Option<String>,
}

/// Send the old folders a copy kept to the Windows recycle bin, through the
/// same [`Recycler`] as the internal trash. ModLab deletes nothing: when the
/// bin cannot take a folder it stays, and the report says why. A folder that
/// is, contains or sits inside the instance's current folder or the data root
/// is never touched.
pub fn release_old_folders(
    core: &Core,
    data_root: &Path,
    instance_id: i64,
    recycler: &dyn Recycler,
) -> Result<Vec<ReleasedFolder>> {
    let current = instance_root_paths(core, instance_id)?.effective;
    let mut report = Vec::new();
    for old in pending_old_folders(core, instance_id)? {
        let stay = |why: String, bytes: u64| ReleasedFolder {
            path: old.clone(),
            bytes,
            stayed: Some(why),
        };
        if !old.is_absolute() || old.parent().is_none() || has_dot_segment(&old) {
            report.push(stay("chemin enregistré non valide".into(), 0));
            continue;
        }
        if current
            .as_ref()
            .is_some_and(|now| same_or_inside(now, &old) || same_or_inside(&old, now))
            || same_or_inside(data_root, &old)
        {
            report.push(stay(
                "ce dossier est celui que l'instance utilise (ou contient les données de ModLab) : il n'est pas touché".into(),
                0,
            ));
            continue;
        }
        // Only a folder ModLab made itself (under the instances folder of the
        // data root) goes away by itself. One the person chose or imported (an
        // official `.minecraft`, another game folder) is never sent anywhere.
        let base = instances_base(data_root);
        if !(same_or_inside(&old, &base) && !same_or_inside(&base, &old)) {
            report.push(stay(
                "ce dossier n'a pas été créé par ModLab (tu l'as choisi ou importé) : il n'est pas envoyé à la corbeille tout seul, fais-le toi-même si tu n'en as plus besoin".into(),
                0,
            ));
            continue;
        }
        let journal = |gone: bool| -> Result<()> {
            let payload = serde_json::json!({
                "instanceId": instance_id,
                "from": old.to_string_lossy(),
                "alreadyGone": gone,
            });
            core.log_event(OLD_RELEASED, &payload.to_string())
                .map(|_| ())
        };
        report.push(release_folder(&old, recycler, &journal)?);
    }
    Ok(report)
}

/// Send one old folder to the Windows recycle bin through `recycler`, and say
/// so through `journal(already_gone)`. The caller has checked that the folder
/// is not one in use. Nothing is deleted: when the bin cannot take it, the
/// folder stays and the result says why.
pub(crate) fn release_folder(
    old: &Path,
    recycler: &dyn Recycler,
    journal: &dyn Fn(bool) -> Result<()>,
) -> Result<ReleasedFolder> {
    let stay = |why: String, bytes: u64| ReleasedFolder {
        path: old.to_path_buf(),
        bytes,
        stayed: Some(why),
    };
    if fs::symlink_metadata(old).is_err() {
        journal(true)?;
        return Ok(ReleasedFolder {
            path: old.to_path_buf(),
            bytes: 0,
            stayed: None,
        });
    }
    // A size that cannot be measured must not slip past the bin's size guard:
    // the folder is kept, never sent blind.
    let bytes = match relocate::list_tree(old, &|_| None) {
        Ok(listing) => listing.stats.bytes,
        Err(err) => {
            return Ok(stay(
                format!(
                    "la taille du dossier n'a pas pu être mesurée ({err}) : il est gardé tel quel"
                ),
                0,
            ));
        }
    };
    if let Some(refusal) = recycler.refusal_in_advance(old, bytes, 0) {
        return Ok(stay(refusal.reason().to_string(), bytes));
    }
    Ok(match recycler.recycle(old) {
        Ok(()) if fs::symlink_metadata(old).is_err() => {
            journal(false)?;
            ReleasedFolder {
                path: old.to_path_buf(),
                bytes,
                stayed: None,
            }
        }
        Ok(()) => stay(
            "Windows a répondu l'avoir reçu, mais le dossier est toujours là".into(),
            bytes,
        ),
        Err(
            RecycleError::CannotRecycle(why) | RecycleError::Failed(why) | RecycleError::Lost(why),
        ) => stay(why, bytes),
    })
}

/// At start-up: put right a register (`placed/mod-N.txt`) that still names the
/// folder an instance moved away from. A move writes the database first and
/// the registers just after; if the app stopped in between, the register of a
/// mod of this instance points into a folder that is no longer the database's.
/// Only the LAST move of an instance counts, and only when its destination is
/// the folder the database uses now. Returns the lines put right.
pub fn repair_registers_after_moves(core: &Core, data_root: &Path) -> Result<usize> {
    let mut stmt = core
        .db
        .prepare("SELECT payload FROM event WHERE kind = ?1 ORDER BY id")?;
    let payloads = stmt
        .query_map([MOVED], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let mut latest: std::collections::HashMap<i64, (String, String)> =
        std::collections::HashMap::new();
    for payload in payloads {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        if let (Some(id), Some(from), Some(to)) = (
            json["instanceId"].as_i64(),
            json["from"].as_str(),
            json["to"].as_str(),
        ) {
            latest.insert(id, (from.to_string(), to.to_string()));
        }
    }
    let mut fixed = 0usize;
    for (instance_id, (from, to)) in latest {
        let Some(current) = instance_root_paths(core, instance_id)
            .ok()
            .and_then(|paths| paths.effective)
        else {
            continue;
        };
        if !same_or_inside(&current, Path::new(&to)) {
            continue;
        }
        let mut stmt = core.db.prepare(
            "SELECT DISTINCT le.mod_id FROM loadout_entry le              JOIN loadout l ON l.id = le.loadout_id WHERE l.instance_id = ?1",
        )?;
        let mods = stmt
            .query_map([instance_id], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        drop(stmt);
        let registers =
            relocate::register_rewrites(data_root, Path::new(&from), Path::new(&to), Some(&mods));
        let failed = relocate::write_registers(&registers, "register-repair");
        fixed += registers
            .iter()
            .filter(|(file, _, _)| !failed.contains(file))
            .map(|(_, _, lines)| *lines)
            .sum::<usize>();
    }
    Ok(fixed)
}

#[cfg(test)]
#[path = "instance_move_tests.rs"]
mod tests;
