//! Where a game's slots really point: a human override stored by the Core
//! wins over what the adapter's own detection finds.
//!
//! Every command that *uses* a path (launching, deploying, reading saves)
//! goes through here. Calling adapter detection directly would silently
//! ignore an override set from Réglages → Jeux.

use std::path::PathBuf;

use crate::game_adapter::{fuse_path, GameAdapter, SlotPath};
use crate::Core;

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
    adapter
        .path_slots()
        .into_iter()
        .filter_map(|slot| {
            let override_path = overrides
                .iter()
                .find(|(id, _)| id == slot.id)
                .map(|(_, path)| PathBuf::from(path));
            let path = fuse_path(slot.detected, override_path).effective?;
            Some(SlotPath {
                id: slot.id.to_string(),
                path,
            })
        })
        .collect()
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
}
