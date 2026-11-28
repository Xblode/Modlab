//! Dependencies of a loadout's mods, resolved by the game's own adapter.
//!
//! The scan reads everything it needs from the database in one step
//! ([`DependencyScan::gather`]) and resolves afterwards
//! ([`DependencyScan::resolve`]), so a client can drop its database lock
//! before the adapter reads mod folders from disk.

use crate::adapter_registry::AdapterRegistry;
use crate::game_adapter::{
    DependencyMod, ModDependencyReport, ResolvedDependency, ToolClassifyQuery,
};
use crate::game_paths::effective_slot_paths;
use crate::loadout::{self, LoadoutEntryRow};
use crate::{download, Core, Result};

pub struct DependencyScan {
    game_id: Option<String>,
    rows: Vec<LoadoutEntryRow>,
    /// `(mod id, url, file name)` of every captured download, for
    /// `classify_tool`.
    captures: Vec<(Option<i64>, String, String)>,
    /// `(slot id, path)` overrides stored for this game.
    overrides: Vec<(String, String)>,
}

impl DependencyScan {
    /// Read the branch, its rows, the download ledger and the game's path
    /// overrides. Cheap: no mod folder is opened.
    pub fn gather(core: &Core, loadout_id: i64) -> Result<Self> {
        let game_id = loadout::list(core)?
            .into_iter()
            .find(|branch| branch.id == loadout_id)
            .map(|branch| branch.game_id);
        let rows = loadout::entries(core, loadout_id)?;
        let captures = download::list(core)?
            .into_iter()
            .map(|item| (item.mod_id, item.url, item.file_name))
            .collect();
        let overrides = match &game_id {
            Some(id) => core.game_path_overrides(id).unwrap_or_default(),
            None => Vec::new(),
        };
        Ok(Self {
            game_id,
            rows,
            captures,
            overrides,
        })
    }

    /// The game of the branch, `None` when the branch is gone.
    #[must_use]
    pub fn game_id(&self) -> Option<&str> {
        self.game_id.as_deref()
    }

    /// Ask the branch's adapter what each mod depends on. A missing branch,
    /// or a game with no adapter, reports nothing. May read mod folders.
    #[must_use]
    pub fn resolve(self, registry: &AdapterRegistry) -> Vec<ModDependencyReport> {
        let Some(adapter) = self.game_id.as_deref().and_then(|id| registry.get(id)) else {
            return Vec::new();
        };
        let mods = self
            .rows
            .iter()
            .map(|row| {
                let capture = self
                    .captures
                    .iter()
                    .find(|(mod_id, _, _)| *mod_id == Some(row.mod_id));
                let mark = adapter.classify_tool(&ToolClassifyQuery {
                    name: &row.name,
                    source_path: &row.source_path,
                    archive_path: row.archive_path.as_deref(),
                    stored_version: row.version.as_deref(),
                    source_url: capture.map(|(_, url, _)| url.as_str()).unwrap_or(""),
                    download_file_name: capture.map(|(_, _, name)| name.as_str()).unwrap_or(""),
                });
                DependencyMod {
                    mod_id: row.mod_id,
                    name: row.name.clone(),
                    source_path: row.source_path.clone(),
                    archive_path: row.archive_path.clone(),
                    enabled: row.enabled,
                    position: row.position,
                    tool: mark.map(|found| found.tool),
                    dependencies: row.dependencies.clone(),
                }
            })
            .collect::<Vec<_>>();
        let paths = effective_slot_paths(adapter, &self.overrides);
        adapter.resolve_dependencies(&mods, &paths)
    }
}

/// The dependencies of one mod out of a branch's reports. A mod with
/// nothing to report is absent from the reports: that gives an empty list.
#[must_use]
pub fn for_mod(reports: &[ModDependencyReport], mod_id: i64) -> Vec<ResolvedDependency> {
    reports
        .iter()
        .find(|report| report.mod_id == mod_id)
        .map(|report| report.dependencies.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_adapter::{
        ClassifiedTool, ConfigLocation, DependencyKind, DependencyState, GameAdapter,
        GameCapabilities, GameInstall, LocationQuery, ModsLocation, PathSlot, SlotPath,
    };

    /// Reports, for every mod, one dependency named after its tool (or "none").
    struct Fake;

    impl GameAdapter for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn capabilities(&self) -> GameCapabilities {
            GameCapabilities {
                short_name: "F",
                sections: Vec::new(),
                deployment_label: "",
                script_extender: None,
                load_order_tool: None,
                import_source: None,
            }
        }
        fn detect(&self) -> Option<GameInstall> {
            None
        }
        fn path_slots(&self) -> Vec<PathSlot> {
            Vec::new()
        }
        fn mods_location(&self, _query: &LocationQuery<'_>) -> ModsLocation {
            unreachable!("not used")
        }
        fn config_location(&self, _query: &LocationQuery<'_>) -> ConfigLocation {
            unreachable!("not used")
        }
        fn classify_tool(&self, query: &ToolClassifyQuery<'_>) -> Option<ClassifiedTool> {
            (query.name == "Loader").then(|| ClassifiedTool {
                tool: "loader".into(),
                version: None,
            })
        }
        fn resolve_dependencies(
            &self,
            mods: &[DependencyMod],
            _paths: &[SlotPath],
        ) -> Vec<ModDependencyReport> {
            mods.iter()
                .filter(|m| m.enabled)
                .map(|m| ModDependencyReport {
                    mod_id: m.mod_id,
                    dependencies: vec![ResolvedDependency {
                        name: m.tool.clone().unwrap_or_else(|| "none".into()),
                        state: DependencyState::Missing,
                        provider_mod_id: None,
                        provider_name: None,
                        kind: DependencyKind::Required,
                    }],
                })
                .collect()
        }
    }

    static FAKE: Fake = Fake;

    fn entry(name: &str, enabled: bool) -> loadout::ImportEntry {
        loadout::ImportEntry {
            name: name.into(),
            source_path: std::env::temp_dir(),
            enabled,
            version: None,
        }
    }

    #[test]
    fn the_adapter_of_the_branch_resolves_with_the_classified_tool() {
        let core = Core::open_in_memory().unwrap();
        let branch = loadout::create(&core, "fake", "A").unwrap();
        loadout::import_mods(
            &core,
            branch.id,
            &[
                entry("Loader", true),
                entry("Plain", true),
                entry("Off", false),
            ],
        )
        .unwrap();
        let registry = AdapterRegistry::new(vec![&FAKE]);

        let scan = DependencyScan::gather(&core, branch.id).unwrap();
        assert_eq!(scan.game_id(), Some("fake"));
        let reports = scan.resolve(&registry);

        assert_eq!(
            reports.len(),
            2,
            "the adapter decides which mods are listed"
        );
        let names: Vec<&str> = reports
            .iter()
            .map(|r| r.dependencies[0].name.as_str())
            .collect();
        assert_eq!(names, vec!["loader", "none"]);
        assert!(for_mod(&reports, 9999).is_empty());
        assert_eq!(for_mod(&reports, reports[0].mod_id).len(), 1);
    }

    #[test]
    fn an_unregistered_game_or_a_missing_branch_reports_nothing() {
        let core = Core::open_in_memory().unwrap();
        let other = loadout::create(&core, "other", "A").unwrap();
        loadout::import_mods(&core, other.id, &[entry("Loader", true)]).unwrap();
        let registry = AdapterRegistry::new(vec![&FAKE]);

        assert!(DependencyScan::gather(&core, other.id)
            .unwrap()
            .resolve(&registry)
            .is_empty());
        let missing = DependencyScan::gather(&core, 9999).unwrap();
        assert_eq!(missing.game_id(), None);
        assert!(missing.resolve(&registry).is_empty());
    }
}
