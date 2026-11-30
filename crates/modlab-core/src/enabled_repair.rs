//! One-time repair of the enabled flag of mods installed before
//! [`GameAdapter::enabled_once_installed`] existed.
//!
//! Until then an installed Minecraft mod kept the `enabled = false` it was
//! born with, while its jar was live in the game folder. Branch sync
//! ([`crate::branch_sync`]) trusts the flag, so it would have switched those
//! jars off. This pass sets the flag to match the files, once.
//!
//! Rule: for each installed line (archived lines and soft-deleted mods are not
//! read; trashed branches are left alone) of a game whose adapter answers
//! `enabled_once_installed() = true`, when the adapter says the file is live
//! on disk ([`GameAdapter::live_on_disk`]) and the branch's flag is off, the
//! flag goes on. The flag lives per branch (`loadout_entry`), and every branch
//! that lists the mod is repaired the same way: a flag that was switched off
//! on purpose cannot be told from the default `false`, because the journal
//! does not record which mod and which branch a switch was for. A jar that is
//! disabled on disk keeps its `false`.
//!
//! Once: the journal entry [`MARKER`] says it was done. A safety copy of the
//! database (`<db>.before-enabled-repair.bak`) is taken before the first
//! write; when it cannot be made nothing is changed and no marker is written,
//! so the next start tries again.

use std::path::Path;

use crate::adapter_registry::AdapterRegistry;
use crate::loadout::{self, STATUS_INSTALLED};
use crate::{archives, Core, Result};

/// Journal kind that says the repair has been done.
pub const MARKER: &str = "repair.enabled_once_installed";

const BACKUP_SUFFIX: &str = ".before-enabled-repair.bak";

/// What [`repair_enabled_flags`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnabledRepair {
    /// True when the repair had already been done: nothing was read or written.
    pub already_done: bool,
    /// Flags put back on.
    pub repaired: usize,
}

/// Run the repair if it has not been done. See the module documentation.
pub fn repair_enabled_flags(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
) -> Result<EnabledRepair> {
    let done: i64 = core.db.query_row(
        "SELECT COUNT(*) FROM event WHERE kind = ?1",
        [MARKER],
        |row| row.get(0),
    )?;
    if done > 0 {
        return Ok(EnabledRepair {
            already_done: true,
            repaired: 0,
        });
    }

    let mut todo: Vec<(i64, i64)> = Vec::new();
    for branch in loadout::list(core)? {
        let Some(adapter) = registry.get(&branch.game_id) else {
            continue;
        };
        if !adapter.enabled_once_installed() {
            continue;
        }
        for row in loadout::entries(core, branch.id)? {
            if row.status == STATUS_INSTALLED
                && !row.enabled
                && adapter.live_on_disk(data_root, row.mod_id, &row.source_path) == Some(true)
            {
                todo.push((branch.id, row.mod_id));
            }
        }
    }

    if !todo.is_empty() {
        if let Some(db_path) = core.db.path().filter(|path| !path.is_empty()) {
            crate::db_backup::copy_once(&core.db, Path::new(db_path), BACKUP_SUFFIX)?;
        }
        archives::in_sql_transaction(core, || {
            for (loadout_id, mod_id) in &todo {
                core.set_loadout_entry_enabled(*loadout_id, *mod_id, true)?;
            }
            Ok(())
        })?;
    }
    let payload = serde_json::json!({ "repaired": todo.len() });
    core.log_event(MARKER, &payload.to_string())?;
    Ok(EnabledRepair {
        already_done: false,
        repaired: todo.len(),
    })
}

#[cfg(test)]
#[path = "enabled_repair_tests.rs"]
mod tests;
