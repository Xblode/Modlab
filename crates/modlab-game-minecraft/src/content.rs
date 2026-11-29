//! What a Minecraft instance holds besides its mods — what the Packs,
//! Worlds and Servers pages list. Plain directory listings, nothing parsed.

use modlab_core::archives::path_key;
use modlab_core::loadout::STATUS_INSTALLED;
use modlab_core::mod_table::ModTableRow;
use serde::Serialize;
use std::collections::HashSet;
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

/// Names read from an archive to tell its kind (same cap as the page decision).
const PACK_KIND_LIST_CAP: usize = 50_000;

/// One line of the Packs page: a pack ModLab knows (a line of the table the
/// game filed under Packs) and/or a file sitting in the instance folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackLine {
    /// What the page shows: the line's name, or the file name for a pack
    /// somebody put in the folder by hand.
    pub name: String,
    /// `"resource"` or `"shader"`, read from where the pack sits or, for a
    /// pack not installed yet, from the file names of its archive. `None` only
    /// when neither tells.
    pub kind: Option<String>,
    /// The table line, when ModLab has one: Désinstaller needs it.
    pub mod_id: Option<i64>,
    /// True when the pack is in the instance (installed line, or a file in
    /// the folder). False: archived, waiting for « Installer ».
    pub installed: bool,
}

/// The Packs page: the table lines the game filed under Packs plus the files
/// found in `resourcepacks/` and `shaderpacks/`, **without duplicates** (the
/// key is the normalised path, `archives::path_key`, so one file is one line
/// whichever way it got there). A pack dropped in the folder by hand is
/// always listed; an installed line wins over the file it placed.
#[must_use]
pub fn list_packs(root: &Path, rows: &[ModTableRow]) -> Vec<PackLine> {
    let folders = [
        ("resource", RESOURCE_PACKS_DIR),
        ("shader", SHADER_PACKS_DIR),
    ];
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for row in rows {
        let installed = row.status == STATUS_INSTALLED;
        let source = Path::new(&row.source_path);
        let mut kind = installed
            .then(|| {
                folders.iter().find_map(|(kind, dir)| {
                    let dir_key = path_key(&root.join(dir));
                    path_key(source)
                        .starts_with(&format!("{dir_key}/"))
                        .then_some(*kind)
                })
            })
            .flatten();
        if installed {
            seen.insert(path_key(source));
        }
        // Not installed (or installed somewhere unexpected): the kind comes
        // from the file names of its archive, as soon as the archive is there.
        if kind.is_none() {
            kind = row.archive_path.as_deref().and_then(|archive| {
                let (names, _) = modlab_core::archive::list_entry_names_up_to(
                    Path::new(archive),
                    PACK_KIND_LIST_CAP,
                );
                crate::install::pack_kind(&names)
            });
        }
        lines.push(PackLine {
            name: row.name.clone(),
            kind: kind.map(str::to_string),
            mod_id: Some(row.mod_id),
            installed,
        });
    }
    for (kind, dir) in folders {
        for name in list_dir_names(&root.join(dir)) {
            if seen.insert(path_key(&root.join(dir).join(&name))) {
                lines.push(PackLine {
                    name,
                    kind: Some(kind.to_string()),
                    mod_id: None,
                    installed: true,
                });
            }
        }
    }
    lines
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

    fn row(mod_id: i64, name: &str, status: &str, source_path: &Path) -> ModTableRow {
        serde_json::from_value(serde_json::json!({
            "modId": mod_id, "name": name, "sourcePath": source_path.display().to_string(),
            "enabled": true, "position": 0, "version": null, "status": status,
            "category": null, "archivePath": null, "tool": null, "toolVersion": null,
            "sourceHost": null, "pageUrl": null, "gameVersions": [], "loaders": [],
            "dependencies": [], "categoryUserSet": false, "categoryRaw": null,
            "categoryNexusId": null, "nexusModId": null, "author": null, "website": null,
            "sizeBytes": null, "installedAt": null, "downloadedAt": null, "verifying": false,
            "archiveProblem": null, "page": "packs", "unclassified": false
        }))
        .unwrap()
    }

    #[test]
    fn a_pack_dropped_in_the_folder_by_hand_is_listed_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("resourcepacks")).unwrap();
        fs::create_dir_all(dir.path().join("shaderpacks")).unwrap();
        fs::write(dir.path().join("resourcepacks/Hand.zip"), b"x").unwrap();
        fs::write(dir.path().join("shaderpacks/Sh.zip"), b"x").unwrap();

        let lines = list_packs(dir.path(), &[]);

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].name, "Hand.zip");
        assert_eq!(lines[0].kind.as_deref(), Some("resource"));
        assert!(lines[0].installed && lines[0].mod_id.is_none());
        assert_eq!(lines[1].kind.as_deref(), Some("shader"));
    }

    #[test]
    fn an_installed_line_and_the_file_it_placed_are_one_line() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("resourcepacks")).unwrap();
        let placed = dir.path().join("resourcepacks").join("Faithful.zip");
        fs::write(&placed, b"x").unwrap();
        // The line is spelled with another separator and case.
        let spelled = dir.path().join("RESOURCEPACKS").join("faithful.zip");
        let rows = vec![row(7, "Faithful", "installed", &spelled)];

        let lines = list_packs(dir.path(), &rows);

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].name, "Faithful");
        assert_eq!(lines[0].mod_id, Some(7));
        assert!(lines[0].installed);
        assert_eq!(lines[0].kind.as_deref(), Some("resource"));
    }

    #[test]
    fn an_archived_pack_is_listed_as_not_installed_and_gets_no_kind() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("downloads").join("old.zip");
        let rows = vec![row(3, "Old pack", "archived", &archive)];

        let lines = list_packs(dir.path(), &rows);

        assert_eq!(
            lines,
            vec![PackLine {
                name: "Old pack".into(),
                kind: None,
                mod_id: Some(3),
                installed: false,
            }]
        );
    }

    #[test]
    fn the_kind_of_an_archived_pack_is_read_from_its_archive() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("shaders.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
        zip.start_file("shaders/a.fsh", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"x").unwrap();
        zip.finish().unwrap();
        let mut archived = row(4, "Shaders", "archived", &zip_path);
        archived.archive_path = Some(zip_path.display().to_string());

        let lines = list_packs(dir.path(), &[archived]);

        assert_eq!(lines[0].kind.as_deref(), Some("shader"));
        assert!(!lines[0].installed);
    }
}
