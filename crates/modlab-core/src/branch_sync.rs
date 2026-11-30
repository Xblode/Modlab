//! Put the files of an instance in line with its active branch.
//!
//! Branches of one instance share one game folder and one `mod_` row per mod,
//! but each branch keeps its own enabled flag. The folder can only show one
//! of them, so it follows the branch the human is on: [`sync_branch_files`]
//! is called when the branch changes and just before the game starts.
//!
//! For every mod installed in the instance (listed by any branch, trashed
//! branches included: their files are still in the folder):
//! - the active branch lists it enabled: its files are switched on;
//! - the active branch lists it disabled, or does not list it: switched off
//!   (a mod absent from the launched branch is disabled).
//!
//! What "switched on" means on disk is the game's business
//! ([`GameAdapter::set_enabled_files`]); a game that answers "nothing to do"
//! (Skyrim: the flag is all) is left alone. Nothing is deleted or moved: the
//! only file change is the one the adapter makes, and the row's `source_path`
//! follows it. The enabled flags are never written here.
//!
//! One mod failing (a locked file) does not stop the others: the call goes on
//! and reports each failure, so a client can refuse to launch and say which
//! file to free. Running it again is harmless: a mod already right is skipped.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::adapter_registry::AdapterRegistry;
use crate::loadout::{self, LoadoutEntryRow, STATUS_INSTALLED};
use crate::{Core, CoreError, Result};

/// A mod whose files could not be put in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFailure {
    pub mod_id: i64,
    pub name: String,
    /// The game's own reason (the operating system's, for a locked file).
    pub reason: String,
}

/// What [`sync_branch_files`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchSync {
    /// Mods whose files were changed.
    pub changed: usize,
    /// Mods left as they were because their files could not be changed.
    pub failed: Vec<SyncFailure>,
}

impl BranchSync {
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty()
    }
}

/// Make the instance folder of `loadout_id` show that branch. See the module
/// documentation. Fails only when the branch does not exist; a file that
/// cannot be changed is reported in [`BranchSync::failed`].
///
/// The caller holds the database lock and checks what only a host knows (a
/// game running: its files are held open and cannot be renamed).
pub fn sync_branch_files(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    loadout_id: i64,
) -> Result<BranchSync> {
    let live = loadout::list(core)?;
    let active = live
        .iter()
        .find(|branch| branch.id == loadout_id)
        .ok_or_else(|| CoreError::Message(format!("branche {loadout_id} introuvable")))?;
    let Some(adapter) = registry.for_loadout(core, loadout_id)? else {
        return Ok(BranchSync::default());
    };

    let wanted: HashMap<i64, bool> = loadout::entries(core, loadout_id)?
        .iter()
        .map(|row| (row.mod_id, row.enabled))
        .collect();

    // Every installed mod of the instance, once, whichever branch lists it.
    let mut installed: BTreeMap<i64, LoadoutEntryRow> = BTreeMap::new();
    let trashed = loadout::list_trash(core)?;
    let siblings = live
        .iter()
        .chain(trashed.iter())
        .filter(|branch| branch.instance_id == active.instance_id)
        .map(|branch| branch.id);
    for branch_id in siblings {
        for row in loadout::entries(core, branch_id)? {
            if row.status == STATUS_INSTALLED {
                installed.entry(row.mod_id).or_insert(row);
            }
        }
    }

    let mut report = BranchSync::default();
    for (mod_id, row) in installed {
        let enabled = wanted.get(&mod_id).copied().unwrap_or(false);
        let change = match adapter.set_enabled_files(data_root, mod_id, &row.source_path, enabled) {
            Ok(Some(change)) => change,
            Ok(None) => continue,
            Err(reason) => {
                report.failed.push(SyncFailure {
                    mod_id,
                    name: row.name,
                    reason,
                });
                continue;
            }
        };
        if change.source != row.source_path {
            if let Err(err) =
                core.update_mod_source_path(mod_id, &change.source.display().to_string())
            {
                // The files must not disagree with the row: put them back.
                for (from, to) in change.renames.iter().rev() {
                    if to.exists() && !from.exists() {
                        let _ = std::fs::rename(to, from);
                    }
                }
                report.failed.push(SyncFailure {
                    mod_id,
                    name: row.name,
                    reason: err.to_string(),
                });
                continue;
            }
        }
        report.changed += 1;
    }
    if report.changed > 0 {
        // A record, not a condition: the files are already in place.
        let payload = serde_json::json!({
            "loadout": loadout_id,
            "changed": report.changed,
            "failed": report.failed.len(),
        });
        let _ = core.log_event("branch.files_synced", &payload.to_string());
    }
    Ok(report)
}

#[cfg(test)]
#[path = "branch_sync_tests.rs"]
mod tests;
