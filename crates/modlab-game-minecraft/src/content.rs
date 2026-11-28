//! What a Minecraft instance holds besides its mods — what the Packs,
//! Worlds and Servers pages list. Plain directory listings, nothing parsed.

use serde::Serialize;
use std::path::Path;

/// Folder names inside an instance root. The same layout the adapter
/// creates (`LAYOUT` in `lib.rs`).
const RESOURCE_PACKS_DIR: &str = "resourcepacks";
const SHADER_PACKS_DIR: &str = "shaderpacks";
const WORLDS_DIR: &str = "saves";
const SERVERS_FILE: &str = "servers.dat";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MinecraftContent {
    pub resource_packs: Vec<String>,
    pub shader_packs: Vec<String>,
    pub worlds: Vec<String>,
    /// Whether `servers.dat` exists. Its contents are **not** read: that
    /// file is binary NBT, and ModLab has no NBT parser — the Servers view
    /// says so out loud rather than showing an empty list that would read
    /// as "you have no servers".
    pub servers_dat_present: bool,
}

/// List an instance's resource packs, shader packs and worlds. A missing
/// folder is an empty list, not an error — a fresh instance simply has none
/// yet.
#[must_use]
pub fn list_content(root: &Path) -> MinecraftContent {
    MinecraftContent {
        resource_packs: list_dir_names(&root.join(RESOURCE_PACKS_DIR)),
        shader_packs: list_dir_names(&root.join(SHADER_PACKS_DIR)),
        worlds: list_dir_names(&root.join(WORLDS_DIR)),
        servers_dat_present: root.join(SERVERS_FILE).is_file(),
    }
}

/// Entry names directly inside `dir`, sorted, hidden entries skipped.
/// Unreadable or missing directory → empty list: these feed views that
/// should show "nothing here" rather than an error nobody can act on.
fn list_dir_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn names_are_sorted_without_case_and_hidden_entries_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("resourcepacks")).unwrap();
        let packs = dir.path().join("resourcepacks");
        fs::write(packs.join("b-pack.zip"), b"x").unwrap();
        fs::write(packs.join("A-pack.zip"), b"x").unwrap();
        fs::write(packs.join(".cache"), b"x").unwrap();
        fs::create_dir(packs.join("c-folder")).unwrap();

        let content = list_content(dir.path());

        assert_eq!(
            content.resource_packs,
            vec!["A-pack.zip", "b-pack.zip", "c-folder"]
        );
    }

    #[test]
    fn a_fresh_instance_lists_nothing_and_has_no_servers_file() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(list_content(dir.path()), MinecraftContent::default());
        assert_eq!(
            list_content(Path::new("C:/no/such/modlab-root")),
            MinecraftContent::default()
        );
    }

    #[test]
    fn the_servers_file_is_only_detected_and_worlds_and_shaders_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("servers.dat"), b"binary nbt").unwrap();
        fs::create_dir_all(dir.path().join("saves/New World")).unwrap();
        fs::create_dir_all(dir.path().join("shaderpacks")).unwrap();
        fs::write(dir.path().join("shaderpacks/Complementary.zip"), b"x").unwrap();

        let content = list_content(dir.path());

        assert!(content.servers_dat_present);
        assert_eq!(content.worlds, vec!["New World"]);
        assert_eq!(content.shader_packs, vec!["Complementary.zip"]);
    }

    #[test]
    fn the_content_json_has_the_keys_the_interface_reads() {
        let content = MinecraftContent {
            resource_packs: vec!["r".into()],
            shader_packs: vec!["s".into()],
            worlds: vec!["w".into()],
            servers_dat_present: true,
        };

        assert_eq!(
            serde_json::to_value(&content).unwrap(),
            serde_json::json!({
                "resourcePacks": ["r"],
                "shaderPacks": ["s"],
                "worlds": ["w"],
                "serversDatPresent": true,
            })
        );
    }
}
