//! AP5: the decision taken before a download starts. Fixtures and temporary
//! databases only; no transfer, no network.

use super::verify_tests::{archive_of, event_kinds, world, World};
use super::*;
use crate::{download, loadout};
use std::fs;

const NAME: &str = "SkyUI-12604-6-11-1778020881.7z";
const BYTES: &[u8] = b"skyui-archive-bytes";

fn size() -> Option<u64> {
    Some(BYTES.len() as u64)
}

/// SkyUI downloaded and verified in `loadout_id`.
fn skyui_in(w: &World, loadout_id: i64) -> i64 {
    let landed = w.land(loadout_id, "https://example.test/skyui", NAME, BYTES);
    assert_eq!(w.verify(&landed), Verdict::Registered);
    landed.mod_id
}

#[test]
fn a_file_known_in_the_same_instance_is_not_downloaded_again() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    skyui_in(&w, lo.id);

    // The browser proposes the Windows copy name; the size is announced.
    let decision =
        decide_before_download(&w.core, lo.id, "SkyUI-12604-6-11-1778020881 (2).7z", size())
            .unwrap();

    match decision {
        PreDownload::AlreadyInInstance { known, mod_name } => {
            assert_eq!(known.path, w.path(NAME));
            assert_eq!(known.size, BYTES.len() as i64);
            assert_eq!(mod_name, "SkyUI");
        }
        other => panic!("expected AlreadyInInstance, got {other:?}"),
    }
}

#[test]
fn a_file_known_in_another_instance_is_reused_for_a_new_line_here() {
    let w = world();
    let here = loadout::create(&w.core, "skyrimse", "Here").unwrap();
    let there = loadout::create(&w.core, "skyrimse", "There").unwrap();
    let first_mod = skyui_in(&w, there.id);

    let PreDownload::Reuse(known) = decide_before_download(&w.core, here.id, NAME, size()).unwrap()
    else {
        panic!("expected Reuse");
    };
    assert_eq!(known.archive_id, archive_of(&w.core, first_mod).id);

    let origin = download::DownloadOrigin {
        source_host: "nexus".to_string(),
        page_url: Some("https://www.nexusmods.com/skyrimspecialedition/mods/12604".to_string()),
        ..Default::default()
    };
    let mod_id = download::reuse_known(
        &w.core,
        here.id,
        &known,
        "https://example.test/skyui-again",
        NAME,
        Some(&origin),
        None,
    )
    .unwrap();

    // One archive, two lines (one per instance), nothing downloaded or trashed.
    assert_eq!(w.archive_count(), 1);
    assert_eq!(archive_of(&w.core, mod_id).id, known.archive_id);
    let mut expected = vec![here.instance_id, there.instance_id];
    expected.sort_unstable();
    assert_eq!(
        instances_using(&w.core, known.archive_id).unwrap(),
        expected
    );
    let rows = loadout::entries(&w.core, here.id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, loadout::STATUS_ARCHIVED);
    assert!(!rows[0].enabled);
    assert_eq!(
        rows[0].archive_path.as_deref(),
        Some(w.path(NAME).as_path())
    );
    // The ledger row is this click's own: its url and file name.
    let ledger = download::list(&w.core)
        .unwrap()
        .into_iter()
        .find(|row| row.mod_id == Some(mod_id))
        .unwrap();
    assert_eq!(ledger.url, "https://example.test/skyui-again");
    assert_eq!(ledger.file_name, NAME);
    assert_eq!(ledger.path, w.path(NAME));
    assert_eq!(fs::read(w.path(NAME)).unwrap(), BYTES);
    assert!(w.trashed_names().is_empty());
    assert_eq!(
        fs::read_dir(w.downloads.path()).unwrap().count(),
        1,
        "no second file"
    );
    // The choice is journaled with what it rested on.
    let journal = event_kinds(&w.core, "transaction.committed");
    assert!(
        journal.iter().any(
            |p| p.contains("download.reused_known_archive") && p.contains("archive réutilisée")
        ),
        "{journal:?}"
    );
}

#[test]
fn a_line_removed_in_this_instance_gets_a_new_line_on_the_known_archive() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let old = skyui_in(&w, lo.id);
    download::remove(&w.core, old).unwrap();

    let PreDownload::Reuse(known) = decide_before_download(&w.core, lo.id, NAME, size()).unwrap()
    else {
        panic!("a removed line does not count: expected Reuse");
    };
    let mod_id = download::reuse_known(
        &w.core,
        lo.id,
        &known,
        "https://example.test/x",
        NAME,
        None,
        None,
    )
    .unwrap();

    let rows = loadout::entries(&w.core, lo.id).unwrap();
    assert_eq!(rows.len(), 1, "the removed line stays removed");
    assert_eq!(rows[0].mod_id, mod_id);
    assert_ne!(mod_id, old);
    assert_eq!(rows[0].status, loadout::STATUS_ARCHIVED);
    assert_eq!(w.archive_count(), 1);
    // Now the instance has a live line again.
    assert!(matches!(
        decide_before_download(&w.core, lo.id, NAME, size()).unwrap(),
        PreDownload::AlreadyInInstance { .. }
    ));
}

#[test]
fn without_a_size_a_reliable_name_or_a_match_the_download_goes_on() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let other = loadout::create(&w.core, "skyrimse", "Other").unwrap();
    skyui_in(&w, lo.id);
    let no_match = |name: &str, size: Option<u64>| {
        decide_before_download(&w.core, other.id, name, size).unwrap() == PreDownload::NoMatch
    };

    assert!(no_match(NAME, None), "size not announced");
    assert!(no_match(NAME, Some(0)), "size zero is not an announcement");
    assert!(no_match(NAME, Some(BYTES.len() as u64 + 1)), "other size");
    assert!(
        no_match("SkyUI-12604-6-12-1778020999.7z", size()),
        "other name (another version)"
    );
    assert!(no_match("Other-1-1-1.7z", size()), "other mod");
    // A name no other file is unlikely to share is not a key.
    let generic = w.land(lo.id, "u", "download.zip", b"generic-bytes");
    assert_eq!(w.verify(&generic), Verdict::Registered);
    assert!(no_match(
        "download.zip",
        Some(b"generic-bytes".len() as u64)
    ));
    // And the same name and size is a match, which proves the above.
    assert!(!no_match(NAME, size()));
}

#[test]
fn a_known_archive_whose_file_is_gone_or_cut_does_not_stop_the_download() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let other = loadout::create(&w.core, "skyrimse", "Other").unwrap();
    skyui_in(&w, lo.id);

    fs::write(w.path(NAME), b"cut").unwrap();
    assert_eq!(
        decide_before_download(&w.core, other.id, NAME, size()).unwrap(),
        PreDownload::NoMatch,
        "the file on disk is not that size"
    );
    fs::remove_file(w.path(NAME)).unwrap();
    assert_eq!(
        decide_before_download(&w.core, other.id, NAME, size()).unwrap(),
        PreDownload::NoMatch,
        "no file"
    );
    assert_eq!(
        decide_before_download(&w.core, lo.id, NAME, size()).unwrap(),
        PreDownload::NoMatch,
        "same instance too: a line without its file is not 'already there'"
    );
}

#[test]
fn an_archive_still_being_verified_is_already_known() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let landed = w.land(lo.id, "u", NAME, BYTES);
    assert_eq!(
        archive_of(&w.core, landed.mod_id).state,
        ArchiveState::Hashing
    );

    assert!(matches!(
        decide_before_download(&w.core, lo.id, NAME, size()).unwrap(),
        PreDownload::AlreadyInInstance { .. }
    ));
}

#[test]
fn a_cancelled_transfer_leaves_no_line_no_ledger_row_and_no_file() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let path = w.path(NAME);
    let started =
        download::begin(&w.core, "https://example.test/skyui", NAME, &path, lo.id).unwrap();
    assert_eq!(loadout::entries(&w.core, lo.id).unwrap().len(), 1);

    let loadout_id = download::skip_started(&w.core, started.download_id, "SkyUI.7z").unwrap();

    assert_eq!(loadout_id, Some(lo.id));
    assert!(loadout::entries(&w.core, lo.id).unwrap().is_empty());
    assert!(download::list(&w.core).unwrap().is_empty());
    assert!(!path.exists(), "nothing was written");
    assert_eq!(fs::read_dir(w.downloads.path()).unwrap().count(), 0);
    // Not a transfer in progress any more: a second call does nothing.
    assert_eq!(
        download::skip_started(&w.core, started.download_id, "x").unwrap(),
        None
    );
    let journal = event_kinds(&w.core, "transaction.committed");
    assert!(
        journal
            .iter()
            .any(|p| p.contains("download.skipped") && p.contains("rien n'a été écrit")),
        "{journal:?}"
    );
    // The same name can be downloaded again later: the path is free.
    let again = download::begin(&w.core, "https://example.test/skyui", NAME, &path, lo.id).unwrap();
    assert_ne!(again.mod_id, started.mod_id);
}
