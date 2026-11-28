//! Where a game's slots really point: a human override stored by the Core
//! wins over what the adapter's own detection finds.
//!
//! Every command that *uses* a path (launching, deploying, reading saves)
//! goes through here. Calling adapter detection directly would silently
//! ignore an override set from Réglages → Jeux.

use std::path::PathBuf;

use crate::adapter_registry::AdapterRegistry;
use crate::game_adapter::{fuse_path, FusedPath, GameAdapter, PathKind, PathSlot, SlotPath};
use crate::transaction::Transaction;
use crate::{Core, CoreError, Result};

/// One slot's effective value: the stored override, else the adapter's
/// detection. A database error falls through to detection: a settings read
/// must not hide a path the adapter can still see.
pub fn resolve_slot(core: &Core, adapter: &dyn GameAdapter, slot_id: &str) -> Option<PathBuf> {
    let detected = adapter
        .path_slots()
        .into_iter()
        .find(|slot| slot.id == slot_id)
        .and_then(|slot| slot.detected);
    let override_path = core
        .game_path_override(adapter.id(), slot_id)
        .ok()
        .flatten()
        .map(PathBuf::from);
    fuse_path(detected, override_path).effective
}

/// Every slot that has an effective path, given the overrides already read
/// from the database (`Core::game_path_overrides`). Takes the overrides
/// instead of the `Core` so a caller can read them under the database lock
/// and resolve after releasing it.
#[must_use]
pub fn effective_slot_paths(
    adapter: &dyn GameAdapter,
    overrides: &[(String, String)],
) -> Vec<SlotPath> {
    merged_slots(adapter, overrides)
        .into_iter()
        .filter_map(|(slot, fused)| {
            Some(SlotPath {
                id: slot.id.to_string(),
                path: fused.effective?,
            })
        })
        .collect()
}

/// Each declared slot with its override applied. The one place the
/// override-else-detection merge is done for a whole adapter.
fn merged_slots(
    adapter: &dyn GameAdapter,
    overrides: &[(String, String)],
) -> Vec<(PathSlot, FusedPath)> {
    adapter
        .path_slots()
        .into_iter()
        .map(|slot| {
            let override_path = overrides
                .iter()
                .find(|(id, _)| id == slot.id)
                .map(|(_, path)| PathBuf::from(path));
            let fused = fuse_path(slot.detected.clone(), override_path);
            (slot, fused)
        })
        .collect()
}

/// One slot as a client shows it: what the adapter detected, what a human
/// forced, and the value to use. The JSON shape is what Réglages → Jeux
/// reads, so the keys must not change.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GamePathSlotDto {
    pub id: String,
    pub label: String,
    pub kind: PathKind,
    pub detected: Option<String>,
    pub override_path: Option<String>,
    /// `detected` unless `override_path` is set, in which case the override
    /// wins: the single value a client uses (to launch, to deploy into...),
    /// so it never re-implements this precedence itself.
    pub effective: Option<String>,
}

/// The adapter of `game_id`, or the French "unknown game" error every path
/// command reports.
pub fn require_adapter(
    registry: &AdapterRegistry,
    game_id: &str,
) -> Result<&'static dyn GameAdapter> {
    registry
        .get(game_id)
        .ok_or_else(|| CoreError::Message(format!("jeu inconnu : {game_id}")))
}

/// Trim a path typed or picked by a human. An empty path is an error.
pub fn clean_path(path: &str) -> Result<&str> {
    let path = path.trim();
    if path.is_empty() {
        return Err(CoreError::Message(
            "Le chemin ne peut pas être vide.".into(),
        ));
    }
    Ok(path)
}

/// Every slot the adapter declares, each merged with its stored override.
pub fn game_path_slots(
    core: &Core,
    registry: &AdapterRegistry,
    game_id: &str,
) -> Result<Vec<GamePathSlotDto>> {
    let adapter = require_adapter(registry, game_id)?;
    let overrides = core.game_path_overrides(game_id)?;
    let show = |path: PathBuf| path.display().to_string();
    Ok(merged_slots(adapter, &overrides)
        .into_iter()
        .map(|(slot, fused)| GamePathSlotDto {
            id: slot.id.to_string(),
            label: slot.label.to_string(),
            kind: slot.kind,
            detected: fused.detected.map(show),
            override_path: fused.override_path.map(show),
            effective: fused.effective.map(show),
        })
        .collect())
}

/// Store a human override for one slot and journal it. The path was already
/// checked by the host (`ipc_paths`). Nothing is written for an unknown
/// game, and nothing on disk moves.
pub fn set_game_path(
    core: &Core,
    registry: &AdapterRegistry,
    game_id: &str,
    slot_id: &str,
    path: &str,
) -> Result<()> {
    require_adapter(registry, game_id)?;
    let path = clean_path(path)?;
    core.set_game_path_override(game_id, slot_id, path)?;
    let mut tx = Transaction::new(core, "game.path");
    tx.step(format!("chemin « {slot_id} » du jeu {game_id} : {path}"));
    tx.commit()?;
    Ok(())
}

/// Drop a human override: the adapter's own detection applies again.
pub fn clear_game_path(
    core: &Core,
    registry: &AdapterRegistry,
    game_id: &str,
    slot_id: &str,
) -> Result<()> {
    require_adapter(registry, game_id)?;
    core.clear_game_path_override(game_id, slot_id)?;
    let mut tx = Transaction::new(core, "game.path");
    tx.step(format!("chemin « {slot_id} » du jeu {game_id} rétabli"));
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_adapter::{
        ConfigLocation, GameCapabilities, GameInstall, LocationQuery, ModsLocation, PathKind,
        PathSlot,
    };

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
            let slot = |id, detected: Option<&str>| PathSlot {
                id,
                label: id,
                kind: PathKind::Dir,
                detected: detected.map(PathBuf::from),
            };
            vec![
                slot("root", Some("/detected/root")),
                slot("data", Some("/detected/data")),
                slot("nothing", None),
            ]
        }
        fn mods_location(&self, _query: &LocationQuery<'_>) -> ModsLocation {
            unreachable!("not used")
        }
        fn config_location(&self, _query: &LocationQuery<'_>) -> ConfigLocation {
            unreachable!("not used")
        }
    }

    #[test]
    fn an_override_wins_over_detection_and_an_unknown_slot_is_none() {
        let core = Core::open_in_memory().unwrap();
        assert_eq!(
            resolve_slot(&core, &Fake, "root"),
            Some(PathBuf::from("/detected/root"))
        );
        core.set_game_path_override("fake", "root", "/mine")
            .unwrap();
        assert_eq!(
            resolve_slot(&core, &Fake, "root"),
            Some(PathBuf::from("/mine"))
        );
        assert_eq!(resolve_slot(&core, &Fake, "nothing"), None);
        assert_eq!(resolve_slot(&core, &Fake, "missing"), None);
    }

    #[test]
    fn effective_paths_skip_slots_with_no_value_and_prefer_the_override() {
        let overrides = vec![
            ("data".to_string(), "/mine".to_string()),
            ("nothing".to_string(), "/forced".to_string()),
        ];

        let paths = effective_slot_paths(&Fake, &overrides);

        let by_id = |id: &str| paths.iter().find(|p| p.id == id).map(|p| p.path.clone());
        assert_eq!(by_id("root"), Some(PathBuf::from("/detected/root")));
        assert_eq!(by_id("data"), Some(PathBuf::from("/mine")));
        assert_eq!(by_id("nothing"), Some(PathBuf::from("/forced")));
        assert_eq!(paths.len(), 3);
        assert!(effective_slot_paths(&Fake, &[])
            .iter()
            .all(|p| p.id != "nothing"));
    }

    fn registry() -> AdapterRegistry {
        AdapterRegistry::new(vec![&Fake])
    }

    #[test]
    fn setting_a_path_stores_it_journals_it_and_clearing_restores_detection() {
        let core = Core::open_in_memory().unwrap();
        let before = core.event_count().unwrap();

        set_game_path(&core, &registry(), "fake", "root", "  /mine  ").unwrap();

        assert_eq!(core.event_count().unwrap(), before + 1);
        let slots = game_path_slots(&core, &registry(), "fake").unwrap();
        let root = slots.iter().find(|slot| slot.id == "root").unwrap();
        assert_eq!(root.override_path.as_deref(), Some("/mine"));
        assert_eq!(root.effective.as_deref(), Some("/mine"));
        assert_eq!(root.detected.as_deref(), Some("/detected/root"));
        let json = serde_json::to_value(root).unwrap();
        assert_eq!(json["overridePath"], "/mine");

        clear_game_path(&core, &registry(), "fake", "root").unwrap();
        assert_eq!(core.event_count().unwrap(), before + 2);
        let slots = game_path_slots(&core, &registry(), "fake").unwrap();
        let root = slots.iter().find(|slot| slot.id == "root").unwrap();
        assert_eq!(root.override_path, None);
        assert_eq!(root.effective.as_deref(), Some("/detected/root"));
    }

    #[test]
    fn an_unknown_game_or_an_empty_path_writes_nothing() {
        let core = Core::open_in_memory().unwrap();
        let before = core.event_count().unwrap();

        let err = set_game_path(&core, &registry(), "nope", "root", "/x").unwrap_err();
        assert_eq!(err.to_string(), "jeu inconnu : nope");
        assert!(core.game_path_override("nope", "root").unwrap().is_none());
        assert!(clear_game_path(&core, &registry(), "nope", "root").is_err());
        let err = set_game_path(&core, &registry(), "fake", "root", "   ").unwrap_err();
        assert_eq!(err.to_string(), "Le chemin ne peut pas être vide.");
        assert_eq!(core.event_count().unwrap(), before);
        assert!(game_path_slots(&core, &registry(), "nope").is_err());
    }
}
