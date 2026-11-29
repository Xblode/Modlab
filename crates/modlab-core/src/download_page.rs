//! Which page a downloaded archive belongs to.
//!
//! The game's adapter looks at the names of the files inside the archive
//! (`GameAdapter::download_page`), never at its extension, and this module
//! remembers the answer on the mod's row (`mod_.page`). The Core only ever
//! sees a page (`mods` or `packs`) and a flag for "the game could not tell":
//! what made the game choose it stays in its adapter.
//!
//! Nothing here installs anything. A game that has a Packs page and says a
//! fresh download is a pack gets it installed by the host, through the usual
//! `install_flow`; a row that was filed before this existed is only *shown*
//! on the right page (see [`fill_branch`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::adapter_registry::AdapterRegistry;
use crate::game_adapter::{GameAdapter, GameSection};
use crate::loadout::{self, LoadoutEntryRow, STATUS_DOWNLOADING};
use crate::{archive, Core, Result};

/// What was remembered about one mod's archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// A plain mod: the Mods table.
    Mods,
    /// A pack the game recognised: the Packs page, not the Mods table.
    Packs,
    /// The game could not tell (unknown, mixed, unreadable, cut list, `.rar`):
    /// it stays in the Mods table, flagged "non classé automatiquement".
    Unclassified,
}

impl Placement {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mods => "mods",
            Self::Packs => "packs",
            Self::Unclassified => "unclassified",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "mods" => Some(Self::Mods),
            "packs" => Some(Self::Packs),
            "unclassified" => Some(Self::Unclassified),
            _ => None,
        }
    }
}

/// How many file names are read to decide. Higher than the general listing cap:
/// a big texture pack holds thousands of files and must still be recognised.
const LIST_CAP: usize = 50_000;

/// True when the game sorts downloads between pages at all. Declared by its
/// Packs page: a game without one (Skyrim) is never read nor flagged.
#[must_use]
pub fn classifies_downloads(adapter: &dyn GameAdapter) -> bool {
    adapter
        .capabilities()
        .sections
        .contains(&GameSection::Packs)
}

/// Read the file list of `path` and ask the game. The list is not extracted.
/// A cut list is trusted for "plain mod" only: a pack is never claimed from
/// part of an archive.
#[must_use]
pub fn decide(adapter: &dyn GameAdapter, path: &Path) -> Placement {
    let (names, truncated) = archive::list_entry_names_up_to(path, LIST_CAP);
    if names.is_empty() {
        return Placement::Unclassified;
    }
    match (adapter.download_page(&names), truncated) {
        (Some(GameSection::Mods), _) => Placement::Mods,
        (Some(GameSection::Packs), false) => Placement::Packs,
        _ => Placement::Unclassified,
    }
}

impl Core {
    pub(crate) fn set_mod_page(&self, mod_id: i64, placement: Placement) -> Result<()> {
        self.db.execute(
            "UPDATE mod_ SET page = ?1 WHERE id = ?2",
            (placement.as_str(), mod_id),
        )?;
        Ok(())
    }
}

/// Forget the answer for one mod: the next opening of its branch judges it again.
pub fn forget(core: &Core, mod_id: i64) -> Result<()> {
    core.db
        .execute("UPDATE mod_ SET page = NULL WHERE id = ?1", [mod_id])?;
    Ok(())
}

/// Remember an answer for one mod.
pub fn mark(core: &Core, mod_id: i64, placement: Placement) -> Result<()> {
    core.set_mod_page(mod_id, placement)
}

/// What is remembered, by mod id. A mod with nothing stored is absent: it is
/// shown in the Mods table.
pub fn placements(core: &Core) -> Result<HashMap<i64, Placement>> {
    let mut stmt = core
        .db
        .prepare("SELECT id, page FROM mod_ WHERE page IS NOT NULL AND deleted_at IS NULL")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, raw)| Placement::parse(&raw).map(|placement| (id, placement)))
        .collect())
}

/// The file to read for a row: its archive, else what it was installed from.
#[must_use]
pub fn file_to_read(row: &LoadoutEntryRow) -> Option<PathBuf> {
    row.archive_path
        .iter()
        .chain(std::iter::once(&row.source_path))
        .find(|path| path.exists())
        .cloned()
}

/// Judge one row now and remember the answer. `None` when the game does not
/// sort downloads, or when there is nothing on disk to read (nothing is
/// stored then).
pub fn judge_row(
    core: &Core,
    adapter: &dyn GameAdapter,
    row: &LoadoutEntryRow,
) -> Result<Option<Placement>> {
    if !classifies_downloads(adapter) || row.status == STATUS_DOWNLOADING {
        return Ok(None);
    }
    let Some(path) = file_to_read(row) else {
        return Ok(None);
    };
    let placement = decide(adapter, &path);
    core.set_mod_page(row.mod_id, placement)?;
    Ok(Some(placement))
}

/// A line was just added to this instance (download, reused archive, file added
/// by hand, or an install that just finished): decide its page now and
/// remember it. The one place every way in goes through. Returns the answer,
/// `None` when the game does not sort downloads or there is nothing to read.
pub fn arrived(
    core: &Core,
    registry: &AdapterRegistry,
    loadout_id: i64,
    mod_id: i64,
) -> Result<Option<Placement>> {
    let Some(adapter) = registry.for_loadout(core, loadout_id)? else {
        return Ok(None);
    };
    judge_mod(core, adapter, loadout_id, mod_id)
}

/// [`arrived`] for a caller that already holds the adapter.
pub fn judge_mod(
    core: &Core,
    adapter: &dyn GameAdapter,
    loadout_id: i64,
    mod_id: i64,
) -> Result<Option<Placement>> {
    if !classifies_downloads(adapter) {
        return Ok(None);
    }
    let Some(row) = loadout::entries(core, loadout_id)?
        .into_iter()
        .find(|row| row.mod_id == mod_id)
    else {
        return Ok(None);
    };
    judge_row(core, adapter, &row)
}

/// Opening a branch: rows filed before pages existed (nothing stored yet) are
/// read once and remembered, so a pack downloaded earlier moves to the Packs
/// page. **Never installs anything**: a row that is not installed stays
/// archived and gets its "Installer" button there. Returns how many were judged.
pub fn fill_branch(core: &Core, registry: &AdapterRegistry, loadout_id: i64) -> Result<usize> {
    let Some(adapter) = registry.for_loadout(core, loadout_id)? else {
        return Ok(0);
    };
    if !classifies_downloads(adapter) {
        return Ok(0);
    }
    let known = placements(core)?;
    let mut judged = 0;
    for row in loadout::entries(core, loadout_id)? {
        if known.contains_key(&row.mod_id) {
            continue;
        }
        if judge_row(core, adapter, &row)?.is_some() {
            judged += 1;
        }
    }
    Ok(judged)
}
