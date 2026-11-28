//! The rows of a loadout's Mods table, as a client shows them.
//!
//! One place builds them, for every game: the stored rows, the download
//! ledger and the human's category choices, plus the loader mark the
//! game's own adapter gives a row (`GameAdapter::classify_tool`). The JSON
//! shape is what `ui/src/api.ts` (`ModRow`) reads.

use crate::adapter_registry::AdapterRegistry;
use crate::game_adapter::ToolClassifyQuery;
use crate::loadout::{self, STATUS_DOWNLOADING, STATUS_INSTALLED};
use crate::{download, mod_meta, Core, Result};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModTableRow {
    pub mod_id: i64,
    pub name: String,
    pub source_path: String,
    pub enabled: bool,
    pub position: i64,
    /// The version the mod's own source declared, when it declared one —
    /// a Minecraft jar's manifest does, an MO2 import doesn't. `None`
    /// renders as a dash; the table never invents one.
    pub version: Option<String>,
    /// `"downloading"` (the transfer has started, the file is not here yet),
    /// `"archived"` (captured, nothing extracted yet — the table shows it
    /// but it cannot be enabled) or `"installed"`.
    pub status: String,
    /// The human's own free tag, `None` until they type one.
    pub category: Option<String>,
    pub archive_path: Option<String>,
    /// Free loader id from the loadout's game adapter (`"skse"`,
    /// `"skse-vr"`, `"forge"`, `"fabric"`, `"neoforge"`, …), or absent.
    /// `GameAdapter::classify_tool` decides — nothing here branches on
    /// the game or looks at the file name itself. This flag is
    /// not a metadata cell.
    pub tool: Option<String>,
    /// Version that goes with `tool`. Absent when the adapter has none.
    /// The table's own `version` column is a separate fact.
    pub tool_version: Option<String>,
    /// Opaque host token stored on the mod (`nexus`, `curseforge`,
    /// `modrinth`, `silverlock`, `other`, `unknown`). `None` on rows that
    /// predate the column.
    pub source_host: Option<String>,
    /// Page to reopen in the embedded browser. Not the file URL.
    pub page_url: Option<String>,
    /// Game versions the file declared. Empty when it declared none.
    /// A row still downloading has none yet.
    pub game_versions: Vec<String>,
    /// Loader ids (`fabric`, `forge`, `neoforge`, `quilt`). Empty when the
    /// file did not say, and on a row that is still downloading.
    pub loaders: Vec<String>,
    /// Dependency names or ids the file declared.
    pub dependencies: Vec<String>,
    /// True when `field_sources.category` is `user`. An automatic fill
    /// will not replace that choice.
    pub category_user_set: bool,
    /// Category text as the file wrote it, before the game list translates it.
    pub category_raw: Option<String>,
    /// Nexus category number when the file had one.
    pub category_nexus_id: Option<String>,
    pub nexus_mod_id: Option<String>,
    pub author: Option<String>,
    pub website: Option<String>,
    /// Byte length of the mod file. `None` until it is known. Kept after
    /// the file is removed.
    pub size_bytes: Option<i64>,
    /// When the mod became installed, ISO 8601 UTC. `None` before that,
    /// and while the row is still a download or an archive.
    pub installed_at: Option<String>,
    /// When the mod was downloaded or otherwise obtained, ISO 8601 UTC.
    /// Set as soon as a download starts. `None` when it could not be
    /// recovered. Kept after the file is removed.
    pub downloaded_at: Option<String>,
}

/// The Mods table of one loadout, in priority order. A game with no
/// adapter gets its rows with no loader mark.
pub fn mod_table(
    core: &Core,
    registry: &AdapterRegistry,
    loadout_id: i64,
) -> Result<Vec<ModTableRow>> {
    let downloads = download::list(core)?;
    let rows = loadout::entries(core, loadout_id)?;
    let adapter = registry.for_loadout(core, loadout_id)?;
    let ids: Vec<i64> = rows.iter().map(|row| row.mod_id).collect();
    let user_set: HashMap<i64, bool> = mod_meta::category_user_flags(core, &ids)?
        .into_iter()
        .collect();
    Ok(rows
        .into_iter()
        .map(|row| {
            let installed = row.status == STATUS_INSTALLED;
            let capture = download::capture_for_mod(&downloads, row.mod_id);
            let mark = adapter.and_then(|adapter| {
                adapter.classify_tool(&ToolClassifyQuery::for_row(
                    &row,
                    capture.map(|item| item.url.as_str()).unwrap_or(""),
                    capture.map(|item| item.file_name.as_str()).unwrap_or(""),
                ))
            });
            let downloading = row.status == STATUS_DOWNLOADING;
            ModTableRow {
                mod_id: row.mod_id,
                name: row.name,
                source_path: row.source_path.display().to_string(),
                enabled: row.enabled,
                position: row.position,
                version: row.version,
                status: row.status,
                category: row.category,
                archive_path: row.archive_path.map(|path| path.display().to_string()),
                tool: mark.as_ref().map(|found| found.tool.clone()),
                tool_version: mark.and_then(|found| found.version),
                source_host: row.source_host,
                page_url: row.page_url,
                game_versions: if downloading {
                    Vec::new()
                } else {
                    row.game_versions
                },
                loaders: if downloading { Vec::new() } else { row.loaders },
                dependencies: row.dependencies.into_iter().map(|dep| dep.id).collect(),
                category_user_set: user_set.get(&row.mod_id).copied().unwrap_or(false),
                category_raw: row.category_raw,
                category_nexus_id: row.category_nexus_id,
                nexus_mod_id: row.nexus_mod_id,
                author: row.author,
                website: row.website,
                size_bytes: row.size_bytes,
                installed_at: if installed { row.installed_at } else { None },
                downloaded_at: row.downloaded_at,
            }
        })
        .collect())
}
