//! The one-time repair of relative paths, on a real database file in a
//! temporary folder (never the real data root).

use super::*;
use std::fs;

struct Setup {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    launch: PathBuf,
    core: Core,
}

fn setup() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let launch = tmp.path().join("launch");
    fs::create_dir_all(&launch).unwrap();
    let core = crate::open_at(&root).unwrap();
    Setup {
        _tmp: tmp,
        root,
        launch,
        core,
    }
}

fn value(core: &Core, sql: &str) -> String {
    core.db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn add_archive(core: &Core, path: &str, key: &str) {
    core.db
        .execute(
            "INSERT INTO archive (path, path_key, file_name, state) VALUES (?1, ?2, 'a.zip', 'ready')",
            (path, key),
        )
        .unwrap();
}

/// Make `rel` exist under the launch folder, as the files of a real install do.
fn exists_in_launch(s: &Setup, rel: &str) {
    let path = s.launch.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"x").unwrap();
}

/// A row in every table the repair reads, half relative and half not.
fn fill(s: &Setup) -> (String, String) {
    // Most relative paths point at real things (one, `trash/x.zip`, does not).
    for rel in [
        ".modlab-dev/mods/1",
        "downloads/x.zip",
        "instances/i",
        "rel/game",
    ] {
        exists_in_launch(s, rel);
    }
    let external = if cfg!(windows) {
        r"C:\Games\Skyrim"
    } else {
        "/games/skyrim"
    }
    .to_string();
    let abs_data = s.root.join("downloads").join("keep.zip");
    let abs = abs_data.to_string_lossy().into_owned();
    let db = &s.core.db;
    db.execute(
        "INSERT INTO mod_ (name, source_path, archive_path) VALUES ('a', ?1, ?2)",
        (".modlab-dev/mods/1", "downloads/x.zip"),
    )
    .unwrap();
    db.execute(
        "INSERT INTO mod_ (name, source_path, archive_path) VALUES ('b', ?1, NULL)",
        [&external],
    )
    .unwrap();
    db.execute(
        "INSERT INTO download (url, file_name, path) VALUES ('u', 'x.zip', ?1)",
        ["downloads/x.zip"],
    )
    .unwrap();
    add_archive(
        &s.core,
        "downloads/x.zip",
        &archives::path_key(Path::new("downloads/x.zip")),
    );
    add_archive(&s.core, &abs, &archives::path_key(&abs_data));
    db.execute(
        "UPDATE archive SET trashed_to = 'trash/x.zip' WHERE file_name = 'a.zip' AND path = 'downloads/x.zip'",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO instance (game_id, name, root_path) VALUES ('g', 'i', 'instances/i')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO instance_path_override (instance_id, slot_id, path) VALUES (1, 's', ?1)",
        [&external],
    )
    .unwrap();
    db.execute(
        "INSERT INTO game_path_override (game_id, slot_id, path) VALUES ('g', 's', 'rel/game')",
        [],
    )
    .unwrap();
    (external, abs)
}

#[test]
fn relative_paths_become_absolute_and_absolute_or_external_ones_stay() {
    let s = setup();
    let (external, abs) = fill(&s);
    let events_before = s.core.event_count().unwrap();

    let report = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert!(!report.already_done);
    assert!(report.collisions.is_empty());
    // mod_ x2, download, archive path, trashed_to, instance, game override.
    assert_eq!(report.rewritten, 7);

    let want = |rel: &str| {
        absolute(&s.launch.join(rel))
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(
        value(&s.core, "SELECT source_path FROM mod_ WHERE name = 'a'"),
        want(".modlab-dev/mods/1")
    );
    assert_eq!(
        value(&s.core, "SELECT archive_path FROM mod_ WHERE name = 'a'"),
        want("downloads/x.zip")
    );
    assert_eq!(
        value(&s.core, "SELECT source_path FROM mod_ WHERE name = 'b'"),
        external
    );
    assert_eq!(
        value(&s.core, "SELECT path FROM download"),
        want("downloads/x.zip")
    );
    let moved = want("downloads/x.zip");
    assert_eq!(
        value(
            &s.core,
            "SELECT path FROM archive WHERE trashed_to IS NOT NULL"
        ),
        moved
    );
    assert_eq!(
        value(
            &s.core,
            "SELECT path_key FROM archive WHERE trashed_to IS NOT NULL"
        ),
        archives::path_key(Path::new(&moved))
    );
    assert_eq!(
        value(
            &s.core,
            "SELECT trashed_to FROM archive WHERE trashed_to IS NOT NULL"
        ),
        want("trash/x.zip")
    );
    assert_eq!(
        value(
            &s.core,
            &format!("SELECT path FROM archive WHERE path = '{abs}'")
        ),
        abs
    );
    assert_eq!(
        value(&s.core, "SELECT root_path FROM instance"),
        want("instances/i")
    );
    assert_eq!(
        value(&s.core, "SELECT path FROM instance_path_override"),
        external
    );
    assert_eq!(
        value(&s.core, "SELECT path FROM game_path_override"),
        want("rel/game")
    );
    // The journal only grew by the marker.
    assert_eq!(s.core.event_count().unwrap(), events_before + 1);
}

#[test]
fn a_safety_copy_is_made_and_the_second_pass_does_nothing() {
    let s = setup();
    fill(&s);
    let db_path = s.root.join("db").join("modlab.db");
    let mut backup = db_path.as_os_str().to_os_string();
    backup.push(".before-absolute-paths.bak");
    let backup = PathBuf::from(backup);
    assert!(!backup.exists());

    let first = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert!(first.rewritten > 0);
    assert!(backup.is_file(), "the copy exists after the first pass");
    // The copy holds the state before: its paths are still relative.
    let copy = rusqlite::Connection::open(&backup).unwrap();
    let old: String = copy
        .query_row("SELECT path FROM game_path_override", [], |r| r.get(0))
        .unwrap();
    assert_eq!(old, "rel/game");

    let events = s.core.event_count().unwrap();
    let second = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert!(second.already_done);
    assert_eq!(second.rewritten, 0);
    assert_eq!(s.core.event_count().unwrap(), events);
}

#[test]
fn a_collision_writes_nothing_and_is_journaled_once() {
    let s = setup();
    exists_in_launch(&s, "downloads/x.zip");
    exists_in_launch(&s, "rel/game");
    // A relative archive and the absolute spelling of the same file.
    let twin = absolute(&s.launch.join("downloads/x.zip")).unwrap();
    add_archive(
        &s.core,
        "downloads/x.zip",
        &archives::path_key(Path::new("downloads/x.zip")),
    );
    add_archive(&s.core, &twin.to_string_lossy(), &archives::path_key(&twin));
    s.core
        .db
        .execute(
            "INSERT INTO game_path_override (game_id, slot_id, path) VALUES ('g', 's', 'rel/game')",
            [],
        )
        .unwrap();

    let report = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert_eq!(report.collisions.len(), 1);
    assert_eq!(report.rewritten, 0);
    assert!(report.notice().unwrap().contains("Rien n'a été modifié"));
    assert_eq!(
        value(&s.core, "SELECT path FROM game_path_override"),
        "rel/game"
    );
    assert_eq!(
        value(
            &s.core,
            "SELECT path FROM archive WHERE path = 'downloads/x.zip'"
        ),
        "downloads/x.zip"
    );
    let db_path = s.root.join("db").join("modlab.db");
    let mut backup = db_path.as_os_str().to_os_string();
    backup.push(".before-absolute-paths.bak");
    assert!(
        !PathBuf::from(backup).exists(),
        "no copy: nothing was written"
    );
    let marker: i64 = s
        .core
        .db
        .query_row(
            "SELECT COUNT(*) FROM event WHERE kind = ?1",
            [MARKER],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marker, 0, "no marker: the next start tries again");

    // Asked again: still refused, still a single journal line.
    let again = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert_eq!(again.collisions.len(), 1);
    let blocked: i64 = s
        .core
        .db
        .query_row(
            "SELECT COUNT(*) FROM event WHERE kind = ?1",
            [BLOCKED],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(blocked, 1);
}

#[test]
fn relative_lines_of_the_minecraft_registers_are_made_absolute() {
    let s = setup();
    exists_in_launch(&s, "inst/mods/b.jar");
    let placed = s.root.join("placed");
    fs::create_dir_all(&placed).unwrap();
    let abs = s.root.join("inst").join("mods").join("a.jar");
    fs::write(
        placed.join("mod-4.txt"),
        format!("{}\ninst/mods/b.jar", abs.display()),
    )
    .unwrap();
    fs::write(placed.join("mod-5.txt"), format!("{}", abs.display())).unwrap();

    let report = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert_eq!(report.register_lines, 1);
    let text = fs::read_to_string(placed.join("mod-4.txt")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], abs.to_string_lossy());
    assert!(Path::new(lines[1]).is_absolute());
    assert!(lines[1].ends_with("b.jar"));
    assert!(!text.ends_with('\n'), "no newline was added");
    assert!(placed.join("mod-4.txt.before-absolute-paths.bak").is_file());
    assert!(
        !placed.join("mod-5.txt.before-absolute-paths.bak").exists(),
        "a register with only absolute lines is not touched"
    );
}

#[test]
fn an_empty_database_just_gets_the_marker() {
    let s = setup();
    let report = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert_eq!(report.rewritten, 0);
    assert!(
        repair_relative_paths(&s.core, &s.root, &s.launch)
            .unwrap()
            .already_done
    );
}

#[test]
fn registers_keep_their_line_endings_and_their_final_newline() {
    let s = setup();
    exists_in_launch(&s, "inst/mods/b.jar");
    exists_in_launch(&s, "inst/mods/c.jar");
    let placed = s.root.join("placed");
    fs::create_dir_all(&placed).unwrap();
    let abs = s.root.join("inst").join("mods").join("a.jar");
    let abs = abs.display();
    // Windows endings with a final newline, Unix endings with one, mixed
    // endings without one.
    fs::write(
        placed.join("mod-1.txt"),
        format!("{abs}\r\ninst/mods/b.jar\r\n"),
    )
    .unwrap();
    fs::write(
        placed.join("mod-2.txt"),
        format!("inst/mods/b.jar\n{abs}\n"),
    )
    .unwrap();
    fs::write(
        placed.join("mod-3.txt"),
        format!("inst/mods/b.jar\r\n{abs}\ninst/mods/c.jar"),
    )
    .unwrap();

    let report = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert_eq!(report.register_lines, 4);
    let full = |rel: &str| {
        absolute(&s.launch.join(rel))
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(
        fs::read_to_string(placed.join("mod-1.txt")).unwrap(),
        format!("{abs}\r\n{}\r\n", full("inst/mods/b.jar"))
    );
    assert_eq!(
        fs::read_to_string(placed.join("mod-2.txt")).unwrap(),
        format!("{}\n{abs}\n", full("inst/mods/b.jar"))
    );
    assert_eq!(
        fs::read_to_string(placed.join("mod-3.txt")).unwrap(),
        format!(
            "{}\r\n{abs}\n{}",
            full("inst/mods/b.jar"),
            full("inst/mods/c.jar")
        )
    );
}

#[test]
fn a_wrong_launch_folder_writes_nothing_and_the_right_one_repairs_later() {
    let s = setup();
    fill(&s);
    let wrong = s._tmp.path().join("somewhere-else");
    fs::create_dir_all(&wrong).unwrap();
    let placed = s.root.join("placed");
    fs::create_dir_all(&placed).unwrap();
    fs::write(placed.join("mod-1.txt"), "inst/mods/b.jar\r\n").unwrap();
    let register_before = fs::read(placed.join("mod-1.txt")).unwrap();
    let rows_before = value(&s.core, "SELECT source_path FROM mod_ WHERE name = 'a'");

    let report = repair_relative_paths(&s.core, &s.root, &wrong).unwrap();
    assert!(report.unverified);
    assert_eq!(report.rewritten, 0);
    assert!(report
        .notice()
        .unwrap()
        .contains("n'ont pas pu être vérifiés depuis ce dossier de lancement"));
    assert_eq!(
        value(&s.core, "SELECT source_path FROM mod_ WHERE name = 'a'"),
        rows_before,
        "the database is untouched"
    );
    assert_eq!(fs::read(placed.join("mod-1.txt")).unwrap(), register_before);
    let db_path = s.root.join("db").join("modlab.db");
    let mut backup = db_path.as_os_str().to_os_string();
    backup.push(".before-absolute-paths.bak");
    assert!(!PathBuf::from(backup).exists(), "no copy: nothing written");
    assert!(!placed.join("mod-1.txt.before-absolute-paths.bak").exists());
    let count = |kind: &str| -> i64 {
        s.core
            .db
            .query_row("SELECT COUNT(*) FROM event WHERE kind = ?1", [kind], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(count(MARKER), 0, "no marker: the next start tries again");
    assert_eq!(count(UNVERIFIED), 1);

    // Asked again from the wrong folder: still refused, still one journal line.
    assert!(
        repair_relative_paths(&s.core, &s.root, &wrong)
            .unwrap()
            .unverified
    );
    assert_eq!(count(UNVERIFIED), 1);

    // Started from the right folder, the repair goes through.
    let report = repair_relative_paths(&s.core, &s.root, &s.launch).unwrap();
    assert!(!report.unverified);
    assert!(report.rewritten > 0);
    assert_eq!(count(MARKER), 1);
}
