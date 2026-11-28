//! The list of game adapters a client knows about.
//!
//! The Core never names a game: the host (Tauri app, CLI) builds the
//! registry once at start-up and hands it to whatever needs to find the
//! adapter of a game id or of a loadout.

use crate::game_adapter::GameAdapter;
use crate::loadout::{self, LoadoutEntryRow};
use crate::{Core, Result};

pub struct AdapterRegistry {
    adapters: Vec<&'static dyn GameAdapter>,
}

impl AdapterRegistry {
    #[must_use]
    pub fn new(adapters: Vec<&'static dyn GameAdapter>) -> Self {
        Self { adapters }
    }

    #[must_use]
    pub fn all(&self) -> &[&'static dyn GameAdapter] {
        &self.adapters
    }

    /// The adapter of `game_id`, `None` for a game nobody registered.
    #[must_use]
    pub fn get(&self, game_id: &str) -> Option<&'static dyn GameAdapter> {
        self.adapters
            .iter()
            .copied()
            .find(|adapter| adapter.id() == game_id)
    }

    /// The adapter of a loadout's game. `None` when the loadout is gone or
    /// its game has no adapter.
    pub fn for_loadout(
        &self,
        core: &Core,
        loadout_id: i64,
    ) -> Result<Option<&'static dyn GameAdapter>> {
        let game_id = loadout::list(core)?
            .into_iter()
            .find(|branch| branch.id == loadout_id)
            .map(|branch| branch.game_id);
        Ok(game_id.and_then(|id| self.get(&id)))
    }

    /// The loadout's rows as the game will see them: the game's own
    /// `virtual_rows` rule applied, or the rows as stored when the game has
    /// no adapter. Conflicts, the merged file view and plugin lists all read
    /// this set, so every client shows the same thing.
    pub fn virtual_entries(&self, core: &Core, loadout_id: i64) -> Result<Vec<LoadoutEntryRow>> {
        let rows = loadout::entries(core, loadout_id)?;
        Ok(match self.for_loadout(core, loadout_id)? {
            Some(adapter) => adapter.virtual_rows(&rows),
            None => rows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_adapter::{
        ConfigLocation, GameCapabilities, GameInstall, LocationQuery, ModsLocation, PathSlot,
    };

    struct Fake(&'static str, bool);

    impl GameAdapter for Fake {
        fn id(&self) -> &'static str {
            self.0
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
        fn virtual_rows(&self, rows: &[LoadoutEntryRow]) -> Vec<LoadoutEntryRow> {
            if self.1 {
                Vec::new()
            } else {
                rows.to_vec()
            }
        }
    }

    static PLAIN: Fake = Fake("plain", false);
    static HIDING: Fake = Fake("hiding", true);

    fn registry() -> AdapterRegistry {
        AdapterRegistry::new(vec![&PLAIN, &HIDING])
    }

    #[test]
    fn finds_an_adapter_by_game_id_and_by_loadout() {
        let core = Core::open_in_memory().unwrap();
        let plain = loadout::create(&core, "plain", "A").unwrap();
        let other = loadout::create(&core, "other", "B").unwrap();
        let registry = registry();

        assert_eq!(registry.all().len(), 2);
        assert_eq!(registry.get("hiding").map(|a| a.id()), Some("hiding"));
        assert!(registry.get("nope").is_none());
        let found = registry.for_loadout(&core, plain.id).unwrap();
        assert_eq!(found.map(|a| a.id()), Some("plain"));
        assert!(registry.for_loadout(&core, other.id).unwrap().is_none());
        assert!(registry.for_loadout(&core, 9999).unwrap().is_none());
    }

    #[test]
    fn virtual_entries_apply_the_games_own_rule_and_default_to_the_stored_rows() {
        let core = Core::open_in_memory().unwrap();
        let dir = std::env::temp_dir();
        let entry = |name: &str| loadout::ImportEntry {
            name: name.into(),
            source_path: dir.clone(),
            enabled: true,
            version: None,
        };
        let plain = loadout::create(&core, "plain", "A").unwrap();
        let hiding = loadout::create(&core, "hiding", "B").unwrap();
        let unknown = loadout::create(&core, "other", "C").unwrap();
        for id in [plain.id, hiding.id, unknown.id] {
            loadout::import_mods(&core, id, &[entry("M")]).unwrap();
        }
        let registry = registry();

        assert_eq!(registry.virtual_entries(&core, plain.id).unwrap().len(), 1);
        assert!(registry
            .virtual_entries(&core, hiding.id)
            .unwrap()
            .is_empty());
        assert_eq!(
            registry.virtual_entries(&core, unknown.id).unwrap().len(),
            1
        );
    }
}
