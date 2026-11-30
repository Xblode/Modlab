//! Characterization of the Mods table rows (`entries_dto`) and of the
//! `ToolClassifyQuery` shapes. They pin what the interface receives, so a
//! move of the code cannot change it.

use crate::entries_dto;
use modlab_core::download;
use modlab_core::game_adapter::{GameAdapter, ToolClassifyQuery};
use modlab_core::loadout::{self, ImportEntry};
use modlab_core::mod_meta::{self, Layer, Patch};
use modlab_core::Core;
use modlab_game_minecraft::MinecraftAdapter;
use modlab_game_skyrim::SkyrimAdapter;
use std::fs;
use std::path::{Path, PathBuf};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("modlab-ui-table-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn import(core: &Core, loadout_id: i64, name: &str, dir: &Path, version: Option<&str>) -> i64 {
    loadout::import_mods(
        core,
        loadout_id,
        &[ImportEntry {
            name: name.into(),
            source_path: dir.to_path_buf(),
            enabled: true,
            version: version.map(str::to_string),
        }],
    )
    .unwrap();
    loadout::entries(core, loadout_id)
        .unwrap()
        .into_iter()
        .find(|row| row.name == name)
        .unwrap()
        .mod_id
}

fn json_of(core: &Core, loadout_id: i64) -> Vec<serde_json::Value> {
    entries_dto(core, loadout_id)
        .unwrap()
        .iter()
        .map(|row| serde_json::to_value(row).unwrap())
        .collect()
}

#[test]
fn an_ordinary_row_copies_every_field_the_table_shows() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "T").unwrap();
    let dir = scratch("plain");
    let mod_id = import(&core, lo.id, "Plain", &dir, Some("1.2"));

    let rows = json_of(&core, lo.id);

    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["modId"], mod_id);
    assert_eq!(row["name"], "Plain");
    assert_eq!(row["sourcePath"], dir.display().to_string());
    assert_eq!(row["enabled"], true);
    assert_eq!(row["position"], 0);
    assert_eq!(row["version"], "1.2");
    assert_eq!(row["status"], "installed");
    assert!(row["archivePath"].is_null());
    assert!(row["tool"].is_null());
    assert_eq!(row["gameVersions"], serde_json::json!([]));
    assert_eq!(row["categoryUserSet"], false);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_capture_named_like_a_loader_gets_its_tool_from_the_games_adapter() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "minecraft", "T").unwrap();
    download::begin(
        &core,
        "https://cdn.example.invalid/x",
        "fabric-loader-0.15.11.jar",
        Path::new("C:/no/such/fabric-loader-0.15.11.jar"),
        lo.id,
    )
    .unwrap();

    let rows = json_of(&core, lo.id);

    assert_eq!(rows[0]["tool"], "fabric");
    assert_eq!(rows[0]["toolVersion"], "0.15.11");
}

#[test]
fn a_game_without_an_adapter_classifies_nothing_and_does_not_fail() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "no-such-game", "T").unwrap();
    let dir = scratch("nogame");
    import(&core, lo.id, "fabric-loader-0.15.11", &dir, None);

    let rows = json_of(&core, lo.id);

    assert!(rows[0]["tool"].is_null());
    assert!(rows[0]["toolVersion"].is_null());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_row_still_downloading_shows_no_versions_loaders_or_install_date() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "minecraft", "T").unwrap();
    let started = download::begin(
        &core,
        "https://cdn.example.invalid/y",
        "sodium-fabric-0.5.8.jar",
        Path::new("C:/no/such/sodium.jar"),
        lo.id,
    )
    .unwrap();
    mod_meta::apply_layer(
        &core,
        started.mod_id,
        Layer::Filename,
        &Patch {
            game_versions: Some(vec!["1.21".into()]),
            loaders: Some(vec!["fabric".into()]),
            ..Patch::default()
        },
        &[],
        false,
    )
    .unwrap();
    let stored = loadout::entries(&core, lo.id).unwrap();
    assert_eq!(stored[0].status, "downloading");
    assert!(
        !stored[0].game_versions.is_empty(),
        "the database does hold them"
    );

    let rows = json_of(&core, lo.id);

    assert_eq!(rows[0]["gameVersions"], serde_json::json!([]));
    assert_eq!(rows[0]["loaders"], serde_json::json!([]));
    assert!(rows[0]["installedAt"].is_null());
}

#[test]
fn an_installed_row_keeps_its_install_date() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "T").unwrap();
    let dir = scratch("dated");
    import(&core, lo.id, "Dated", &dir, None);

    let rows = json_of(&core, lo.id);

    assert!(rows[0]["installedAt"].is_string());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_category_the_human_chose_is_flagged_as_theirs() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "T").unwrap();
    let dir = scratch("cat");
    let mod_id = import(&core, lo.id, "Cat", &dir, None);
    mod_meta::apply_layer(
        &core,
        mod_id,
        Layer::User,
        &Patch {
            category: Some("Armor".into()),
            ..Patch::default()
        },
        &[],
        false,
    )
    .unwrap();

    let rows = json_of(&core, lo.id);

    assert_eq!(rows[0]["category"], "Armor");
    assert_eq!(rows[0]["categoryUserSet"], true);
    let _ = fs::remove_dir_all(dir);
}

/// The keys `ui/src/api.ts` (`ModRow`) reads, exactly.
#[test]
fn the_row_json_has_exactly_the_keys_the_interface_reads() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "T").unwrap();
    let dir = scratch("keys");
    import(&core, lo.id, "Keys", &dir, None);

    let rows = json_of(&core, lo.id);

    let mut keys: Vec<&str> = rows[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected = vec![
        "modId",
        "name",
        "sourcePath",
        "enabled",
        "position",
        "version",
        "status",
        "category",
        "archivePath",
        "tool",
        "toolVersion",
        "sourceHost",
        "pageUrl",
        "gameVersions",
        "loaders",
        "dependencies",
        "categoryUserSet",
        "categoryRaw",
        "categoryNexusId",
        "nexusModId",
        "author",
        "website",
        "sizeBytes",
        "installedAt",
        "downloadedAt",
        "verifying",
        "archiveProblem",
        "archiveGone",
        "page",
        "unclassified",
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected);
    let _ = fs::remove_dir_all(dir);
}

/// What `refresh_mod_metadata` used to pass for a row with no capture: the
/// archive or source file name stood in for the capture's file name. Kept
/// here to measure the gap with the aligned shape.
fn refresh_shape<'a>(name: &'a str, source: &'a Path, file_name: &'a str) -> ToolClassifyQuery<'a> {
    ToolClassifyQuery {
        name,
        source_path: source,
        archive_path: None,
        stored_version: None,
        source_url: "",
        download_file_name: file_name,
    }
}

/// What the table, the dependency scan and now `refresh_mod_metadata` pass
/// for a row with no capture (`ToolClassifyQuery::for_row`).
fn table_shape<'a>(name: &'a str, source: &'a Path) -> ToolClassifyQuery<'a> {
    ToolClassifyQuery {
        name,
        source_path: source,
        archive_path: None,
        stored_version: None,
        source_url: "",
        download_file_name: "",
    }
}

/// `refresh_mod_metadata` only keeps `is_some()` of the verdict, and the set
/// of labels both shapes show an adapter is the same, so the decision is the
/// same. Only the order of the labels differs.
#[test]
fn a_row_without_a_capture_gets_the_same_keep_decision_from_both_query_shapes() {
    let cases = [
        ("Forge", "forge-1.20.1-47.2.0-installer.jar"),
        ("Fabric Loader", "fabric-loader-0.15.11.jar"),
        ("Sodium", "sodium-fabric-0.5.8.jar"),
        ("SKSE64", "skse64_2_02_08.7z"),
        (
            "Address Library",
            "Address Library for SKSE Plugins-32444.zip",
        ),
    ];
    for (name, file) in cases {
        let source = PathBuf::from("C:/no/such").join(file);
        for adapter in [&SkyrimAdapter as &dyn GameAdapter, &MinecraftAdapter] {
            let old = adapter.classify_tool(&refresh_shape(name, &source, file));
            let new = adapter.classify_tool(&table_shape(name, &source));
            assert_eq!(
                old.is_some(),
                new.is_some(),
                "{name} / {file} / {}",
                adapter.id()
            );
        }
    }
}

/// The one visible difference of the old shape: a Minecraft row whose name
/// and file point to two different loaders. The old shape let the file win,
/// the aligned shape lets the name win, as the table does. Nothing reads
/// which one: only whether a loader was recognized is kept.
#[test]
fn only_the_label_order_differs_for_a_row_whose_name_and_file_disagree() {
    let source = PathBuf::from("C:/no/such/forge-1.20.1-47.2.0-installer.jar");
    let name = "fabric-loader-0.15.11";
    let file = "forge-1.20.1-47.2.0-installer.jar";

    let old = MinecraftAdapter
        .classify_tool(&refresh_shape(name, &source, file))
        .unwrap();
    let new = MinecraftAdapter
        .classify_tool(&table_shape(name, &source))
        .unwrap();

    assert_eq!(old.tool, "forge");
    assert_eq!(new.tool, "fabric");
}
