//! Emptying the internal trash into the system bin, and the one permanent
//! deletion. A fake recycler stands in for Windows: it moves items into a
//! folder that plays the bin, and can be told to refuse, to lie, or to lose
//! an item. Nothing here touches a real trash, a real bin or a real database.

use super::*;
use crate::archives::{self, ArchiveState};
use std::cell::RefCell;
use std::collections::HashMap;

const NO_ROOM: &str = "Pas assez de place dans la corbeille Windows : vide-la, puis réessaie.";

#[derive(Clone)]
enum Behavior {
    /// Move the item into the fake bin.
    Take,
    /// `Failed`: the system said no, the item stays.
    Refuse(String),
    /// `CannotRecycle` after trying: the item stays.
    CannotRecycle(String),
    /// Answer Ok without moving anything.
    Lie,
    /// Take the item and also make another trash item disappear.
    TakeAndLose(String),
    /// Lose the item itself and answer an error.
    LoseAndFail,
    /// Delete the item for good and answer `Lost` (the incident the host's
    /// safeguards are meant to prevent).
    DeletedForGood,
}

struct Fake {
    bin: PathBuf,
    /// Items refused before any attempt: name -> reason.
    advance: HashMap<String, String>,
    behavior: RefCell<HashMap<String, Behavior>>,
    /// Every call to `recycle`, by item name.
    attempts: RefCell<Vec<String>>,
    trash: PathBuf,
    /// Room left in the fake bin, shared by the whole batch.
    room: Option<u64>,
}

impl Fake {
    fn new(root: &Path) -> Self {
        let bin = root.join("fake-bin");
        fs::create_dir_all(&bin).unwrap();
        Self {
            bin,
            advance: HashMap::new(),
            behavior: RefCell::new(HashMap::new()),
            attempts: RefCell::new(Vec::new()),
            trash: files::trash_dir(root),
            room: None,
        }
    }

    fn with(self, name: &str, behavior: Behavior) -> Self {
        self.behavior
            .borrow_mut()
            .insert(name.to_string(), behavior);
        self
    }

    fn with_room(mut self, bytes: u64) -> Self {
        self.room = Some(bytes);
        self
    }

    fn too_big(mut self, name: &str, why: &str) -> Self {
        self.advance.insert(name.to_string(), why.to_string());
        self
    }

    fn in_bin(&self, name: &str) -> bool {
        self.bin.join(name).exists()
    }

    fn tried(&self, name: &str) -> bool {
        self.attempts.borrow().iter().any(|n| n == name)
    }
}

fn name_of(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

impl Recycler for Fake {
    fn refusal_in_advance(&self, path: &Path, bytes: u64, sent_in_batch: u64) -> Option<Refusal> {
        if let Some(why) = self.advance.get(&name_of(path)) {
            return Some(Refusal::Unrecyclable(why.clone()));
        }
        match self.room {
            Some(room) if sent_in_batch + bytes > room => {
                Some(Refusal::NoRoom(NO_ROOM.to_string()))
            }
            _ => None,
        }
    }

    fn recycle(&self, path: &Path) -> std::result::Result<(), RecycleError> {
        let name = name_of(path);
        self.attempts.borrow_mut().push(name.clone());
        let behavior = self
            .behavior
            .borrow()
            .get(&name)
            .cloned()
            .unwrap_or(Behavior::Take);
        match behavior {
            Behavior::Take => {
                fs::rename(path, self.bin.join(&name)).unwrap();
                Ok(())
            }
            Behavior::Refuse(why) => Err(RecycleError::Failed(why)),
            Behavior::CannotRecycle(why) => Err(RecycleError::CannotRecycle(why)),
            Behavior::Lie => Ok(()),
            Behavior::TakeAndLose(other) => {
                fs::rename(path, self.bin.join(&name)).unwrap();
                let lost = self.trash.join(other);
                if lost.is_dir() {
                    fs::remove_dir_all(lost).unwrap();
                } else {
                    fs::remove_file(lost).unwrap();
                }
                Ok(())
            }
            Behavior::DeletedForGood => {
                if path.is_dir() {
                    fs::remove_dir_all(path).unwrap();
                } else {
                    fs::remove_file(path).unwrap();
                }
                Err(RecycleError::Lost("supprimé sans corbeille".into()))
            }
            Behavior::LoseAndFail => {
                if path.is_dir() {
                    fs::remove_dir_all(path).unwrap();
                } else {
                    fs::remove_file(path).unwrap();
                }
                Err(RecycleError::Failed("introuvable".into()))
            }
        }
    }
}

struct Env {
    core: Core,
    data: tempfile::TempDir,
}

fn env() -> Env {
    Env {
        core: Core::open_in_memory().unwrap(),
        data: tempfile::tempdir().unwrap(),
    }
}

impl Env {
    fn root(&self) -> &Path {
        self.data.path()
    }

    fn trash(&self) -> PathBuf {
        files::trash_dir(self.root())
    }

    fn file(&self, name: &str, bytes: usize) -> PathBuf {
        fs::create_dir_all(self.trash()).unwrap();
        let path = self.trash().join(name);
        fs::write(&path, vec![b'x'; bytes]).unwrap();
        path
    }

    /// A folder with two files, one nested: `a` + `b` bytes.
    fn folder(&self, name: &str, a: usize, b: usize) -> PathBuf {
        let path = self.trash().join(name);
        fs::create_dir_all(path.join("deep")).unwrap();
        fs::write(path.join("one.bin"), vec![b'x'; a]).unwrap();
        fs::write(path.join("deep").join("two.bin"), vec![b'y'; b]).unwrap();
        path
    }

    fn names_in_trash(&self) -> Vec<String> {
        list_items(self.root())
            .unwrap()
            .into_iter()
            .map(|item| item.name)
            .collect()
    }

    /// An archive row whose file sits in the trash at `trashed_to`.
    fn trashed_archive(&self, file_name: &str, trashed_to: &Path) -> i64 {
        let downloads = self.root().join("downloads").join(file_name);
        let id = archives::register(&self.core, &downloads, file_name, Some(10)).unwrap();
        archives::trash_archive(&self.core, id, trashed_to).unwrap();
        id
    }

    fn archive(&self, id: i64) -> archives::Archive {
        archives::get(&self.core, id).unwrap().unwrap()
    }

    fn journal(&self, kind: &str) -> Vec<Vec<String>> {
        crate::transaction::list(&self.core, 50)
            .unwrap()
            .into_iter()
            .filter(|record| record.kind == kind)
            .map(|record| record.steps)
            .collect()
    }

    fn event_count(&self, kind: &str) -> i64 {
        self.core
            .db
            .query_row("SELECT COUNT(*) FROM event WHERE kind = ?1", [kind], |r| {
                r.get(0)
            })
            .unwrap()
    }
}

// ---------------------------------------------------------------------------
// Summary
// ---------------------------------------------------------------------------

#[test]
fn a_missing_or_empty_trash_has_nothing() {
    let env = env();
    assert_eq!(summary(env.root()).unwrap(), TrashSummary::default());
    fs::create_dir_all(env.trash()).unwrap();
    assert_eq!(summary(env.root()).unwrap(), TrashSummary::default());
    assert!(list_items(env.root()).unwrap().is_empty());
}

#[test]
fn the_summary_counts_top_level_items_and_adds_up_folder_contents() {
    let env = env();
    env.file("a.zip", 100);
    env.folder("mod-folder", 30, 70);
    let items = list_items(env.root()).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].name, "a.zip");
    assert!(!items[0].is_dir);
    assert_eq!(items[1].name, "mod-folder");
    assert!(items[1].is_dir);
    assert_eq!(items[1].bytes, 100);
    assert_eq!(
        summary(env.root()).unwrap(),
        TrashSummary {
            items: 2,
            bytes: 200
        }
    );
}

#[test]
fn sizes_are_written_the_way_the_interface_writes_them() {
    assert_eq!(format_size(0), "0 octets");
    assert_eq!(format_size(1023), "1023 octets");
    assert_eq!(format_size(1536), "1,5 Ko");
    assert_eq!(format_size(5 * 1024 * 1024), "5,0 Mo");
    assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3,0 Go");
}

// ---------------------------------------------------------------------------
// Emptying
// ---------------------------------------------------------------------------

#[test]
fn every_item_goes_to_the_bin_and_the_trash_is_left_empty() {
    let env = env();
    env.file("a.zip", 10);
    env.folder("mod-folder", 5, 5);
    let fake = Fake::new(env.root());

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert_eq!(report.sent.len(), 2);
    assert!(report.stayed.is_empty() && report.too_big.is_empty() && report.vanished.is_empty());
    assert!(env.names_in_trash().is_empty());
    assert!(fake.in_bin("a.zip") && fake.in_bin("mod-folder"));
    // The folder travelled whole.
    assert!(fake
        .bin
        .join("mod-folder")
        .join("deep")
        .join("two.bin")
        .exists());
    assert!(report.journal_error.is_none());
}

#[test]
fn the_run_is_one_journaled_transaction_with_a_step_per_item() {
    let env = env();
    env.file("a.zip", 10);
    env.file("b.zip", 2048);
    let fake = Fake::new(env.root()).with("b.zip", Behavior::Refuse("fichier ouvert".into()));

    empty(&env.core, env.root(), &fake).unwrap();

    let runs = env.journal("trash.empty");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].len(), 2);
    assert!(runs[0][0].contains("envoyé à la corbeille Windows : a.zip"));
    assert!(runs[0][1].contains("gardé, envoi refusé : b.zip"));
    assert!(runs[0][1].contains("fichier ouvert"));
    assert!(runs[0][1].contains("2,0 Ko"));
}

#[test]
fn an_empty_trash_journals_nothing_and_calls_nobody() {
    let env = env();
    let fake = Fake::new(env.root());
    let report = empty(&env.core, env.root(), &fake).unwrap();
    assert_eq!(report, EmptyReport::default());
    assert!(env.journal("trash.empty").is_empty());
    assert!(fake.attempts.borrow().is_empty());
}

#[test]
fn a_refused_item_stays_and_the_others_still_go() {
    let env = env();
    env.file("a.zip", 1);
    env.file("b.zip", 1);
    env.file("c.zip", 1);
    let fake = Fake::new(env.root()).with("b.zip", Behavior::Refuse("accès refusé".into()));

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert_eq!(
        report
            .sent
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>(),
        ["a.zip", "c.zip"]
    );
    assert_eq!(report.stayed.len(), 1);
    assert_eq!(report.stayed[0].name, "b.zip");
    assert_eq!(report.stayed[0].reason.as_deref(), Some("accès refusé"));
    assert!(report.too_big.is_empty());
    assert_eq!(env.names_in_trash(), ["b.zip"]);
    assert!(!fake.in_bin("b.zip"));
}

#[test]
fn an_item_the_bin_cannot_hold_is_not_even_sent() {
    let env = env();
    env.file("small.zip", 1);
    env.file("huge.7z", 1);
    let fake = Fake::new(env.root()).too_big("huge.7z", "plus grand que la corbeille");

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert!(!fake.tried("huge.7z"), "no attempt for a known refusal");
    assert!(fake.in_bin("small.zip"));
    assert_eq!(report.too_big.len(), 1);
    assert_eq!(report.too_big[0].name, "huge.7z");
    assert_eq!(
        report.too_big[0].reason.as_deref(),
        Some("plus grand que la corbeille")
    );
    assert_eq!(env.names_in_trash(), ["huge.7z"]);
    assert!(env.journal("trash.empty")[0]
        .iter()
        .any(|step| step.contains("ne peut pas le recevoir : huge.7z")));
}

#[test]
fn a_cannot_recycle_answer_after_the_attempt_lists_the_item_as_too_big() {
    let env = env();
    env.file("odd.bin", 1);
    let fake = Fake::new(env.root()).with(
        "odd.bin",
        Behavior::CannotRecycle("pas de corbeille sur ce disque".into()),
    );

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert!(fake.tried("odd.bin"));
    assert_eq!(report.too_big.len(), 1);
    assert!(report.stayed.is_empty() && report.sent.is_empty());
    assert_eq!(env.names_in_trash(), ["odd.bin"]);
}

#[test]
fn an_item_that_vanishes_between_the_listing_and_its_turn_is_reported_not_failed() {
    let env = env();
    env.file("a.zip", 1);
    env.file("b.zip", 1);
    env.file("c.zip", 1);
    // Taking a.zip makes b.zip disappear before its turn.
    let fake = Fake::new(env.root()).with("a.zip", Behavior::TakeAndLose("b.zip".into()));

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert_eq!(report.sent.len(), 2);
    assert_eq!(report.vanished.len(), 1);
    assert_eq!(report.vanished[0].name, "b.zip");
    assert!(!fake.tried("b.zip"), "nothing is asked for a missing item");
    assert!(env.names_in_trash().is_empty());
}

#[test]
fn an_item_gone_after_a_failed_send_is_an_incident_not_a_quiet_disappearance() {
    let env = env();
    env.file("a.zip", 1);
    let fake = Fake::new(env.root()).with("a.zip", Behavior::LoseAndFail);

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert!(report.vanished.is_empty(), "not \"already gone\"");
    assert_eq!(report.lost.len(), 1);
    assert!(report.lost[0]
        .reason
        .as_deref()
        .unwrap()
        .contains("introuvable"));
    assert!(report.sent.is_empty() && report.stayed.is_empty());
}

#[test]
fn an_ok_answer_is_not_believed_if_the_item_is_still_in_the_trash() {
    let env = env();
    env.file("liar.zip", 1);
    let fake = Fake::new(env.root()).with("liar.zip", Behavior::Lie);

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert!(report.sent.is_empty(), "never counted as sent");
    assert_eq!(report.stayed.len(), 1);
    assert_eq!(env.names_in_trash(), ["liar.zip"]);
}

#[test]
fn a_trashed_archive_forgets_its_place_but_stays_trashed() {
    let env = env();
    let sent = env.file("sent.zip", 3);
    let kept = env.file("kept.zip", 3);
    let sent_id = env.trashed_archive("sent.zip", &sent);
    let kept_id = env.trashed_archive("kept.zip", &kept);
    let fake = Fake::new(env.root()).with("kept.zip", Behavior::Refuse("occupé".into()));

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert_eq!(report.archives_released, 1);
    let sent_row = env.archive(sent_id);
    assert_eq!(sent_row.state, ArchiveState::Trashed);
    assert_eq!(sent_row.trashed_to, None);
    // The file that did not go keeps its place.
    let kept_row = env.archive(kept_id);
    assert_eq!(kept_row.state, ArchiveState::Trashed);
    assert_eq!(kept_row.trashed_to.as_deref(), Some(kept.as_path()));
}

#[test]
fn emptying_is_refused_while_an_archive_is_being_verified() {
    let env = env();
    env.file("a.zip", 1);
    let row = archives::register(
        &env.core,
        &env.root().join("d").join("v.zip"),
        "v.zip",
        Some(1),
    )
    .unwrap();
    env.core
        .db
        .execute("UPDATE archive SET state = 'hashing' WHERE id = ?1", [row])
        .unwrap();
    let fake = Fake::new(env.root());

    let err = empty(&env.core, env.root(), &fake).unwrap_err().to_string();

    assert!(err.contains("vérification"));
    assert!(fake.attempts.borrow().is_empty());
    assert_eq!(env.names_in_trash(), ["a.zip"]);
    assert!(env.journal("trash.empty").is_empty());
}

// ---------------------------------------------------------------------------
// Permanent deletion on request
// ---------------------------------------------------------------------------

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn only_the_named_unrecyclable_item_is_deleted_for_good() {
    let env = env();
    env.file("huge.7z", 50);
    env.file("other.zip", 50);
    let fake = Fake::new(env.root()).too_big("huge.7z", "trop gros");

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["huge.7z"])).unwrap();

    assert_eq!(report.deleted.len(), 1);
    assert_eq!(report.deleted[0].name, "huge.7z");
    assert_eq!(env.names_in_trash(), ["other.zip"], "the rest is untouched");
    assert!(!fake.in_bin("huge.7z"), "it is not in the bin either");
}

#[test]
fn a_folder_is_deleted_whole() {
    let env = env();
    env.folder("pack", 10, 10);
    let fake = Fake::new(env.root()).too_big("pack", "trop gros");

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["pack"])).unwrap();

    assert_eq!(report.deleted.len(), 1);
    assert!(!env.trash().join("pack").exists());
}

#[test]
fn an_item_the_bin_can_take_is_never_deleted() {
    let env = env();
    env.file("fine.zip", 5);
    let fake = Fake::new(env.root());

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["fine.zip"])).unwrap();

    assert!(report.deleted.is_empty());
    assert_eq!(report.sent.len(), 1, "it went to the bin instead");
    assert!(fake.in_bin("fine.zip"));
    assert_eq!(env.event_count("trash.delete_permanently.requested"), 0);
}

#[test]
fn an_item_the_bin_refuses_for_another_reason_is_kept() {
    let env = env();
    env.file("locked.zip", 5);
    let fake = Fake::new(env.root()).with("locked.zip", Behavior::Refuse("fichier ouvert".into()));

    let report =
        delete_unrecyclable(&env.core, env.root(), &fake, &names(&["locked.zip"])).unwrap();

    assert!(report.deleted.is_empty());
    assert_eq!(report.kept.len(), 1);
    assert_eq!(env.names_in_trash(), ["locked.zip"]);
}

#[test]
fn a_last_cannot_recycle_answer_makes_an_item_eligible() {
    let env = env();
    env.file("nobin.zip", 5);
    let fake = Fake::new(env.root()).with(
        "nobin.zip",
        Behavior::CannotRecycle("pas de corbeille".into()),
    );

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["nobin.zip"])).unwrap();

    assert_eq!(report.deleted.len(), 1);
    assert!(env.names_in_trash().is_empty());
}

#[test]
fn names_that_are_not_direct_children_of_the_trash_delete_nothing_outside() {
    let env = env();
    env.file("inside.zip", 1);
    let outside = env.root().join("outside.txt");
    fs::write(&outside, b"precious").unwrap();
    let outside_dir = env.root().join("outside-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(outside_dir.join("x"), b"precious").unwrap();
    // Even if the host were fooled into calling every item unrecyclable.
    let fake = Fake::new(env.root())
        .too_big("..\\outside.txt", "x")
        .too_big("../outside.txt", "x")
        .too_big("outside.txt", "x")
        .too_big("outside-dir", "x");

    let report = delete_unrecyclable(
        &env.core,
        env.root(),
        &fake,
        &names(&[
            "..\\outside.txt",
            "../outside.txt",
            "outside.txt",
            "outside-dir",
            "..",
            ".",
            "",
            "trash",
        ]),
    )
    .unwrap();

    assert!(report.deleted.is_empty());
    assert_eq!(report.vanished.len(), 8, "none of them is a trash item");
    assert!(outside.exists() && outside_dir.join("x").exists());
    assert_eq!(env.names_in_trash(), ["inside.zip"]);
}

#[test]
fn the_canonical_check_refuses_a_path_outside_the_trash() {
    let env = env();
    env.file("inside.zip", 1);
    let outside = env.root().join("outside.txt");
    fs::write(&outside, b"x").unwrap();
    let nested = env.trash().join("sub");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("deep.txt"), b"x").unwrap();
    let dotdot = env.trash().join("..").join("outside.txt");

    assert!(ensure_inside_trash(env.root(), &env.trash().join("inside.zip")).is_ok());
    assert!(ensure_inside_trash(env.root(), &outside).is_err());
    assert!(ensure_inside_trash(env.root(), &dotdot).is_err());
    assert!(ensure_inside_trash(env.root(), &nested.join("deep.txt")).is_err());
    assert!(ensure_inside_trash(env.root(), &env.trash()).is_err());
    assert!(ensure_inside_trash(env.root(), &env.trash().join("missing")).is_err());
}

#[test]
fn every_permanent_deletion_is_journaled_before_and_after() {
    let env = env();
    env.file("one.7z", 10);
    env.file("two.7z", 20);
    let fake = Fake::new(env.root())
        .too_big("one.7z", "plus grand que la corbeille")
        .too_big("two.7z", "plus grand que la corbeille");

    delete_unrecyclable(&env.core, env.root(), &fake, &names(&["one.7z", "two.7z"])).unwrap();

    assert_eq!(env.event_count("trash.delete_permanently.requested"), 2);
    let done = env.journal("trash.delete_permanently");
    assert_eq!(done.len(), 2, "one transaction per item");
    assert!(done[0]
        .iter()
        .any(|s| s.contains("supprimé définitivement : two.7z")));
    assert!(done[1]
        .iter()
        .any(|s| s.contains("supprimé définitivement : one.7z")));
    assert!(done[1][0].contains("plus grand que la corbeille"));
}

#[test]
fn a_name_given_twice_is_handled_once() {
    let env = env();
    env.file("huge.7z", 1);
    let fake = Fake::new(env.root()).too_big("huge.7z", "trop gros");

    let report = delete_unrecyclable(
        &env.core,
        env.root(),
        &fake,
        &names(&["huge.7z", "huge.7z"]),
    )
    .unwrap();

    assert_eq!(report.deleted.len(), 1);
    assert!(report.vanished.is_empty());
}

#[test]
fn a_deleted_item_makes_its_archive_forget_the_place() {
    let env = env();
    let path = env.file("huge.7z", 5);
    let id = env.trashed_archive("huge.7z", &path);
    let fake = Fake::new(env.root()).too_big("huge.7z", "trop gros");

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["huge.7z"])).unwrap();

    assert_eq!(report.archives_released, 1);
    let row = env.archive(id);
    assert_eq!(row.state, ArchiveState::Trashed);
    assert_eq!(row.trashed_to, None);
}

#[test]
fn nothing_is_deleted_while_an_archive_is_being_verified() {
    let env = env();
    env.file("huge.7z", 5);
    let row = archives::register(
        &env.core,
        &env.root().join("d").join("v.zip"),
        "v.zip",
        Some(1),
    )
    .unwrap();
    env.core
        .db
        .execute("UPDATE archive SET state = 'hashing' WHERE id = ?1", [row])
        .unwrap();
    let fake = Fake::new(env.root()).too_big("huge.7z", "trop gros");

    assert!(delete_unrecyclable(&env.core, env.root(), &fake, &names(&["huge.7z"])).is_err());
    assert_eq!(env.names_in_trash(), ["huge.7z"]);
}

#[test]
fn an_item_that_vanished_before_the_deletion_is_reported() {
    let env = env();
    let fake = Fake::new(env.root()).too_big("gone.7z", "trop gros");
    fs::create_dir_all(env.trash()).unwrap();

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["gone.7z"])).unwrap();

    assert_eq!(report.vanished, ["gone.7z"]);
    assert!(report.deleted.is_empty());
}

// ---------------------------------------------------------------------------
// Incidents, shared room, links
// ---------------------------------------------------------------------------

#[test]
fn a_permanent_deletion_by_the_system_is_lost_during_the_send_and_journaled_as_an_incident() {
    let env = env();
    let path = env.file("a.zip", 4);
    env.file("b.zip", 4);
    let id = env.trashed_archive("a.zip", &path);
    let fake = Fake::new(env.root()).with("a.zip", Behavior::DeletedForGood);

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert_eq!(report.lost.len(), 1);
    assert_eq!(report.lost[0].name, "a.zip");
    assert!(report.vanished.is_empty(), "never « already gone »");
    assert_eq!(report.sent.len(), 1, "the next item still goes");
    assert_eq!(env.event_count("trash.lost_during_send"), 1);
    let steps = &env.journal("trash.empty")[0];
    assert!(steps[0].starts_with("INCIDENT"), "{steps:?}");
    assert_eq!(
        env.archive(id).trashed_to,
        None,
        "the file is not there any more"
    );
}

#[test]
fn the_bin_room_is_shared_by_the_whole_batch() {
    let env = env();
    env.file("a.zip", 40);
    env.file("b.zip", 40);
    env.file("c.zip", 10);
    // Room for 85 bytes: each item alone fits, a and b together (80) fit,
    // c on top (90) does not.
    let fake = Fake::new(env.root()).with_room(85);

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert_eq!(
        report
            .sent
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>(),
        ["a.zip", "b.zip"]
    );
    assert!(report.too_big.is_empty(), "no room is not « too big »");
    assert_eq!(report.no_room.len(), 1);
    assert_eq!(report.no_room[0].name, "c.zip");
    assert_eq!(env.names_in_trash(), ["c.zip"]);
}

#[test]
fn an_item_that_would_overflow_the_bin_stays_and_is_listed_with_the_reason() {
    let env = env();
    env.file("a.zip", 60);
    env.file("b.zip", 60);
    let fake = Fake::new(env.root()).with_room(100);

    let report = empty(&env.core, env.root(), &fake).unwrap();

    assert_eq!(report.sent.len(), 1);
    assert!(report.too_big.is_empty());
    assert_eq!(report.no_room.len(), 1);
    assert_eq!(report.no_room[0].name, "b.zip");
    assert_eq!(report.no_room[0].reason.as_deref(), Some(NO_ROOM));
    assert!(!fake.tried("b.zip"), "never sent");
    assert_eq!(env.names_in_trash(), ["b.zip"]);
}

#[test]
fn the_preview_tells_the_same_story_without_sending_anything() {
    let env = env();
    env.file("a.zip", 60);
    env.file("b.zip", 60);
    env.file("huge.7z", 1);
    let fake = Fake::new(env.root())
        .with_room(100)
        .too_big("huge.7z", "capacité estimée");

    let p = preview(env.root(), &fake).unwrap();

    assert_eq!(
        p.total,
        TrashSummary {
            items: 3,
            bytes: 121
        }
    );
    assert_eq!(
        p.going,
        TrashSummary {
            items: 1,
            bytes: 60
        }
    );
    let names: Vec<_> = p.blocked.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["huge.7z"]);
    let no_room: Vec<_> = p.no_room.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(no_room, ["b.zip"]);
    assert!(p.blocked[0].reason.as_deref().unwrap().contains("estimée"));
    assert!(fake.attempts.borrow().is_empty());
    assert_eq!(env.names_in_trash().len(), 3);
}

/// A directory junction inside the trash pointing outside of it (no privilege
/// needed, unlike a symbolic link).
#[cfg(windows)]
fn junction(link: &Path, target: &Path) -> bool {
    std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(windows)]
#[test]
fn a_junction_in_the_trash_is_never_deleted_and_its_target_is_never_touched() {
    let env = env();
    env.file("inside.zip", 1);
    let outside = env.root().join("outside-dir");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious.txt"), b"precious").unwrap();
    assert!(
        junction(&env.trash().join("link"), &outside),
        "mklink /J must work in a scratch folder"
    );
    // Even told that « link » is unrecyclable, it is not deleted.
    let fake = Fake::new(env.root()).too_big("link", "trop gros");

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["link"])).unwrap();

    assert!(report.deleted.is_empty());
    assert_eq!(report.kept.len(), 1);
    assert!(report.kept[0].reason.as_deref().unwrap().contains("lien"));
    assert!(
        outside.join("precious.txt").exists(),
        "the target is intact"
    );
    assert!(
        fs::symlink_metadata(env.trash().join("link")).is_ok(),
        "the link stays"
    );
    assert_eq!(env.event_count("trash.delete_permanently.requested"), 0);
}

#[test]
fn an_item_lost_during_the_last_try_at_the_bin_is_an_incident_and_nothing_is_deleted_by_us() {
    let env = env();
    env.file("a.7z", 1);
    let fake = Fake::new(env.root()).with("a.7z", Behavior::DeletedForGood);

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["a.7z"])).unwrap();

    assert!(report.deleted.is_empty());
    assert_eq!(report.lost.len(), 1);
    assert_eq!(env.event_count("trash.lost_during_send"), 1);
    assert_eq!(env.event_count("trash.delete_permanently.requested"), 0);
}

// ---------------------------------------------------------------------------
// No room is not a reason to delete
// ---------------------------------------------------------------------------

#[test]
fn an_item_refused_only_for_lack_of_room_is_never_deleted_for_good() {
    let env = env();
    env.file("big.zip", 60);
    env.file("other.zip", 1);
    // The bin has room for 10 bytes only: big.zip is refused for lack of room.
    let fake = Fake::new(env.root()).with_room(10);

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["big.zip"])).unwrap();

    assert!(report.deleted.is_empty());
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].reason.as_deref(), Some(NO_ROOM));
    assert_eq!(env.names_in_trash(), ["big.zip", "other.zip"]);
    assert!(!fake.tried("big.zip"), "not even sent");
    assert_eq!(env.event_count("trash.delete_permanently.requested"), 0);
    assert!(env.journal("trash.delete_permanently").is_empty());
}

#[test]
fn an_item_that_is_both_unrecyclable_and_short_of_room_is_the_unrecyclable_kind() {
    // The advance answer of a too-big item wins over the room check.
    let env = env();
    env.file("huge.7z", 60);
    let fake = Fake::new(env.root())
        .with_room(10)
        .too_big("huge.7z", "plus grand que la corbeille");

    let emptied = empty(&env.core, env.root(), &fake).unwrap();
    assert_eq!(emptied.too_big.len(), 1);
    assert!(emptied.no_room.is_empty());

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["huge.7z"])).unwrap();
    assert_eq!(report.deleted.len(), 1);
}

#[test]
fn once_the_bin_has_room_again_the_item_goes_to_the_bin_not_to_deletion() {
    let env = env();
    env.file("big.zip", 60);
    let fake = Fake::new(env.root()).with_room(1000);

    let report = delete_unrecyclable(&env.core, env.root(), &fake, &names(&["big.zip"])).unwrap();

    assert!(report.deleted.is_empty());
    assert_eq!(report.sent.len(), 1);
    assert!(fake.in_bin("big.zip"));
}

// ---------------------------------------------------------------------------
// One trash per disk
// ---------------------------------------------------------------------------

/// Put `name` in the trash of another disk (simulated) and return its path.
fn on_another_disk(env: &Env, disk: &Path, name: &str, bytes: usize) -> PathBuf {
    let source = disk.join("instance").join(name);
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, vec![b'z'; bytes]).unwrap();
    let _other = files::simulated_volume::begin(disk.join(files::VOLUME_TRASH_NAME));
    files::move_to_trash(env.root(), &source).unwrap()
}

#[test]
fn the_trash_of_another_disk_is_listed_emptied_and_guarded_like_the_main_one() {
    let env = env();
    let disk = tempfile::tempdir().unwrap();
    env.file("main.zip", 10);
    let far = on_another_disk(&env, disk.path(), "far.jar", 20);
    assert!(far.starts_with(disk.path().join(files::VOLUME_TRASH_NAME)));

    let names = env.names_in_trash();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(
        summary(env.root()).unwrap(),
        TrashSummary {
            items: 2,
            bytes: 30
        }
    );
    assert!(ensure_inside_trash(env.root(), &far).is_ok());
    // A file of that disk that is not in its trash is still refused.
    let stray = disk.path().join("instance").join("keep.jar");
    fs::write(&stray, b"x").unwrap();
    assert!(ensure_inside_trash(env.root(), &stray).is_err());

    let fake = Fake::new(env.root());
    let report = empty(&env.core, env.root(), &fake).unwrap();
    assert_eq!(report.sent.len(), 2);
    assert!(!far.exists() && stray.exists());
    assert!(env.names_in_trash().is_empty());
}

#[test]
fn permanent_deletion_applies_to_the_trash_of_another_disk_too() {
    let env = env();
    let disk = tempfile::tempdir().unwrap();
    let far = on_another_disk(&env, disk.path(), "far.7z", 20);
    let kept = on_another_disk(&env, disk.path(), "room.7z", 5);
    let far_name = name_of(&far);
    let kept_name = name_of(&kept);
    let fake = Fake::new(env.root()).too_big(&far_name, "plus grand que la corbeille");

    // Too big for the bin: deleted on request. Refused for room only: kept.
    let fake = fake.with_room(0);
    let report = delete_unrecyclable(
        &env.core,
        env.root(),
        &fake,
        &names(&[far_name.as_str(), kept_name.as_str()]),
    )
    .unwrap();

    assert_eq!(report.deleted.len(), 1);
    assert!(
        !far.exists(),
        "deleted on request, from its own disk's trash"
    );
    assert_eq!(report.kept.len(), 1);
    assert!(kept.exists(), "no room is not a reason to delete");
}

#[test]
fn two_items_with_the_same_name_in_two_trashes_stay_distinct() {
    let env = env();
    let disk = tempfile::tempdir().unwrap();
    env.file("same.jar", 1);
    let far = disk.path().join(files::VOLUME_TRASH_NAME);
    fs::create_dir_all(&far).unwrap();
    {
        let _other = files::simulated_volume::begin(far.clone());
        let source = disk.path().join("x.jar");
        fs::write(&source, b"x").unwrap();
        files::move_to_trash(env.root(), &source).unwrap();
    }
    // The same name as the main trash's item, on purpose.
    fs::write(far.join("same.jar"), b"y").unwrap();
    let names = env.names_in_trash();
    let unique: HashSet<_> = names.iter().collect();
    assert_eq!(names.len(), unique.len(), "{names:?}");
    assert!(names.iter().any(|name| name == "same.jar"));
    assert!(names.iter().any(|name| name.starts_with("same.jar (")));
}

// ---------------------------------------------------------------------------
// A trash of another disk that cannot be read
// ---------------------------------------------------------------------------

#[test]
fn an_unreadable_registered_trash_is_skipped_with_a_warning_not_a_failure() {
    let env = env();
    env.file("kept.zip", 10);
    let disk = tempfile::tempdir().unwrap();
    let other = disk.path().join(files::VOLUME_TRASH_NAME);
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("far.jar"), b"jar").unwrap();
    fs::write(
        env.root().join("trash-volumes.json"),
        serde_json::to_string(&[other.display().to_string()]).unwrap(),
    )
    .unwrap();

    // The other disk's trash answers « accès refusé »: the main one is still listed.
    let denied = |dir: &Path, items: &mut Vec<TrashItem>| {
        if dir == other {
            Err(CoreError::Io(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            )))
        } else {
            list_one(dir, items)
        }
    };
    let (items, warnings) = list_from(env.root(), denied).unwrap();
    assert_eq!(
        items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
        ["kept.zip"]
    );
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("n'a pas pu être lue"), "{warnings:?}");
    assert!(
        warnings[0].contains(files::VOLUME_TRASH_NAME),
        "{warnings:?}"
    );

    // When the data folder's own trash cannot be read, that stays an error.
    let main_denied = |_: &Path, _: &mut Vec<TrashItem>| {
        Err(CoreError::Io(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        )))
    };
    assert!(list_from(env.root(), main_denied).is_err());

    // The real lister reads both and has nothing to warn about.
    let (all, warnings) = list_with_warnings(env.root()).unwrap();
    assert_eq!(all.len(), 2);
    assert!(warnings.is_empty());

    // Emptying carries the warnings of its listing.
    let fake = Fake::new(env.root());
    let report = empty(&env.core, env.root(), &fake).unwrap();
    assert!(report.warnings.is_empty());
}
