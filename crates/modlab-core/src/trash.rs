//! The internal trash (`<data root>/trash`, plus the `ModLab-trash` folder of
//! each other disk that holds an instance, see [`files::trash_dirs`]): what is
//! in it, how it goes to the operating system's recycle bin, and the one
//! permanent deletion ModLab allows itself. Every rule below applies the same
//! way to each of these trashes.
//!
//! Everything ModLab removes lands in the internal trash first
//! ([`crate::files::move_to_trash`]). Two things leave it:
//!
//! - [`empty`] sends each top-level item to the system recycle bin through a
//!   [`Recycler`] the host supplies (the Core knows no operating system). The
//!   user can still take an item back from there. An item the system cannot
//!   receive stays here and is listed; nothing is ever deleted by this call.
//! - [`delete_unrecyclable`] is the **only permanent deletion in the project**
//!   (decision 2026-11-29, « Corbeille (exception) »). It exists for one case:
//!   an item the recycle bin refuses (too big for its capacity, volume without
//!   a bin), and only when the user asks for it after a dedicated
//!   confirmation. It takes item names, never paths, works on direct children
//!   of the trash only, and journals every item. Only the host command
//!   `delete_unrecyclable_trash` calls it.
//!
//! Neither runs while something may still need a file back from the trash
//! (the rollback guards of installs and archive verification): the host checks
//! its own activity, [`empty`] and [`delete_unrecyclable`] check the verification
//! of archives.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::transaction::Transaction;
use crate::{archives, files, mod_measure, Core, CoreError, Result};

/// One top-level entry of the internal trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    /// File or folder name inside its trash. Unique in a listing: an item of
    /// another disk's trash whose name is already taken gets the disk added
    /// (`sodium.jar (D:\)`), so a name designates one item.
    pub name: String,
    pub path: PathBuf,
    /// Size of the file, or total size of the files in the folder.
    pub bytes: u64,
    pub is_dir: bool,
}

/// What the trash holds: top-level items and their total size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrashSummary {
    pub items: usize,
    pub bytes: u64,
}

/// The top-level items of every trash (the data folder's and those of other
/// disks), sorted by name. A missing trash folder is an empty trash. Walks
/// every folder to add up sizes: call it off the UI thread.
pub fn list_items(data_root: &Path) -> Result<Vec<TrashItem>> {
    list_with_warnings(data_root).map(|(items, _)| items)
}

/// [`list_items`], plus the French warnings of what could not be read: a
/// registered trash of another disk that cannot be listed (rights) is skipped
/// with a warning instead of failing the whole list, and a damaged registry is
/// reported. Only the data folder's own trash failing is an error.
pub fn list_with_warnings(data_root: &Path) -> Result<(Vec<TrashItem>, Vec<String>)> {
    list_from(data_root, list_one)
}

fn list_from(
    data_root: &Path,
    read: impl Fn(&Path, &mut Vec<TrashItem>) -> Result<()>,
) -> Result<(Vec<TrashItem>, Vec<String>)> {
    let mut items = Vec::new();
    let mut warnings: Vec<String> = files::registry_warning(data_root).into_iter().collect();
    for (index, dir) in files::trash_dirs(data_root).iter().enumerate() {
        let mut part = Vec::new();
        match read(dir, &mut part) {
            Ok(()) => items.append(&mut part),
            Err(err) if index > 0 => warnings.push(format!(
                "La corbeille « {} » n'a pas pu être lue ({err}) : elle est ignorée pour l'instant.",
                dir.display()
            )),
            Err(err) => return Err(err),
        }
    }
    // A name designates one item: later duplicates carry their disk.
    let mut seen = HashSet::new();
    for item in &mut items {
        if !seen.insert(item.name.clone()) {
            let disk = item
                .path
                .parent()
                .and_then(Path::parent)
                .map_or_else(String::new, |root| root.display().to_string());
            let base = format!("{} ({disk})", item.name);
            let mut name = base.clone();
            let mut n = 2;
            while !seen.insert(name.clone()) {
                name = format!("{base} {n}");
                n += 1;
            }
            item.name = name;
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((items, warnings))
}

/// The top-level items of one trash folder, added to `items`.
fn list_one(dir: &Path, items: &mut Vec<TrashItem>) -> Result<()> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(CoreError::Io(err)),
    };
    for entry in read {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        let (bytes, is_dir) = if kind.is_symlink() {
            (0, false)
        } else if kind.is_dir() {
            let total = mod_measure::dir_size(&path).unwrap_or(0);
            (u64::try_from(total).unwrap_or(0), true)
        } else {
            (entry.metadata()?.len(), false)
        };
        items.push(TrashItem {
            name: entry.file_name().to_string_lossy().into_owned(),
            path,
            bytes,
            is_dir,
        });
    }
    Ok(())
}

/// Number of top-level items and their total size. Off the UI thread.
pub fn summary(data_root: &Path) -> Result<TrashSummary> {
    let items = list_items(data_root)?;
    Ok(TrashSummary {
        items: items.len(),
        bytes: items.iter().map(|item| item.bytes).sum(),
    })
}

/// Why the recycle bin did not take an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecycleError {
    /// The system says this item can never go to its bin (too big for the
    /// bin's capacity, volume without a bin, « supprimer directement »).
    /// Nothing was deleted.
    CannotRecycle(String),
    /// Any other failure (file in use, access denied, system error). Nothing
    /// was deleted.
    Failed(String),
    /// **Incident**: the system answered « done » but the item did not reach
    /// the bin, so it was deleted for good. The host's safeguards are meant to
    /// make this impossible; if it happens it is reported loudly, never as a
    /// success nor as an item that « had already gone ».
    Lost(String),
}

/// The system's recycle bin, supplied by the host. **Contract**: `recycle`
/// either moves the item to the bin or fails and leaves it exactly where it
/// was. It never deletes for good. An implementation that cannot promise this
/// must not be passed to this module.
/// Why the bin would refuse an item, known before sending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The bin can never take this item (too big for its capacity, volume
    /// without a bin, « supprimer directement »). Only these may be offered for
    /// permanent deletion, after the dedicated confirmation.
    Unrecyclable(String),
    /// The bin could take it if it had room: it is full, or the batch has
    /// filled it. Never offered for deletion: the user empties the Windows
    /// bin and tries again.
    NoRoom(String),
}

impl Refusal {
    /// The reason, in French.
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Unrecyclable(why) | Self::NoRoom(why) => why,
        }
    }
}

pub trait Recycler {
    /// Known **before** sending: would the bin refuse this item? `Some` keeps
    /// the item in the trash, as unrecyclable or for lack of room. `None` means
    /// no known reason, not a promise. `sent_in_batch` is how many bytes the
    /// current run has already sent to the bin: the bin's room is shared by the
    /// whole batch (and by what the bin already holds), not by each item alone.
    /// A reason that rests on an estimate says so in its text.
    fn refusal_in_advance(&self, path: &Path, bytes: u64, sent_in_batch: u64) -> Option<Refusal>;

    /// Send one item (file or folder) to the bin.
    fn recycle(&self, path: &Path) -> std::result::Result<(), RecycleError>;
}

/// One item in a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemOutcome {
    pub name: String,
    pub bytes: u64,
    /// Why it stayed or why it is unrecyclable. `None` when it went through.
    pub reason: Option<String>,
}

impl ItemOutcome {
    fn new(item: &TrashItem, reason: Option<String>) -> Self {
        Self {
            name: item.name.clone(),
            bytes: item.bytes,
            reason,
        }
    }
}

/// The result of [`empty`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmptyReport {
    /// Left the trash for the system bin (verified: the item is gone).
    pub sent: Vec<ItemOutcome>,
    /// Still in the trash: the system refused for another reason.
    pub stayed: Vec<ItemOutcome>,
    /// Still in the trash: the bin cannot receive them (too big, no bin).
    /// The user may ask to delete them for good ([`delete_unrecyclable`]).
    pub too_big: Vec<ItemOutcome>,
    /// Still in the trash: the bin has no room left for them (it is full, or
    /// the batch filled it). NOT offered for deletion: empty the Windows bin
    /// and try again.
    pub no_room: Vec<ItemOutcome>,
    /// Gone from the trash before ModLab tried to send it, not by us.
    pub vanished: Vec<ItemOutcome>,
    /// **Incident**: gone from the trash during the send without having
    /// reached the bin (deleted for good by the system, or missing after a
    /// failed send). Distinct from `vanished`; journaled as an incident.
    pub lost: Vec<ItemOutcome>,
    /// `trashed` archives that forgot their place in the trash.
    pub archives_released: usize,
    /// The journal could not be written (the items have already moved).
    pub journal_error: Option<String>,
    /// What could not be read while listing (a trash skipped, a damaged
    /// registry), in French. Filled by [`empty`] and by the host.
    pub warnings: Vec<String>,
}

enum Verdict {
    Sent,
    Vanished,
    Lost(String),
    TooBig(String),
    NoRoom(String),
    Stayed(String),
}

fn present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn refuse_if_archives_are_verified(core: &Core) -> Result<()> {
    if archives::any_verifying(core)? {
        return Err(CoreError::Message(
            "Une vérification d'archive est en cours : la corbeille ne peut pas être vidée pour l'instant."
                .to_string(),
        ));
    }
    Ok(())
}

fn send_one(recycler: &dyn Recycler, item: &TrashItem, sent_in_batch: u64) -> Verdict {
    if !present(&item.path) {
        return Verdict::Vanished;
    }
    match recycler.refusal_in_advance(&item.path, item.bytes, sent_in_batch) {
        Some(Refusal::Unrecyclable(why)) => return Verdict::TooBig(why),
        Some(Refusal::NoRoom(why)) => return Verdict::NoRoom(why),
        None => {}
    }
    let result = recycler.recycle(&item.path);
    // The Recycler's word is not enough: the item must have left the trash.
    match (result, present(&item.path)) {
        (Ok(()), false) => Verdict::Sent,
        (Ok(()), true) => Verdict::Stayed(
            "Windows a répondu l'avoir reçu, mais l'élément est toujours dans la corbeille de ModLab."
                .to_string(),
        ),
        (Err(RecycleError::CannotRecycle(why)), true) => Verdict::TooBig(why),
        (Err(RecycleError::Failed(why) | RecycleError::Lost(why)), true) => Verdict::Stayed(why),
        // Not in the trash and not reported as sent: it did not reach the bin
        // as far as ModLab can tell. An incident, not a quiet disappearance.
        (Err(RecycleError::CannotRecycle(why) | RecycleError::Failed(why)), false) => {
            Verdict::Lost(format!(
                "Windows a signalé un échec ({why}) et l'élément n'est plus dans la corbeille de ModLab"
            ))
        }
        (Err(RecycleError::Lost(why)), false) => Verdict::Lost(why),
    }
}

/// What a run would do, before any action: what goes to the bin and what
/// cannot (and why). The same decision as [`empty`], without sending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    /// Everything in the trash.
    pub total: TrashSummary,
    /// What would be sent.
    pub going: TrashSummary,
    /// What the bin can never receive, with the reason (« estimée » when the
    /// reason rests on an estimate). Offered for deletion after a dedicated
    /// confirmation.
    pub blocked: Vec<ItemOutcome>,
    /// What the bin would take if it had room (full, or filled by the items
    /// before). Never offered for deletion.
    pub no_room: Vec<ItemOutcome>,
    /// What could not be read while listing, in French.
    pub warnings: Vec<String>,
}

/// Decide, item by item and in the order [`empty`] uses, what the bin would
/// refuse, counting what the bin already holds and what the items before
/// would take. Sends and deletes nothing. Walks the folders: off the UI thread.
pub fn preview(data_root: &Path, recycler: &dyn Recycler) -> Result<Preview> {
    let (items, warnings) = list_with_warnings(data_root)?;
    let mut out = Preview {
        warnings,
        ..Preview::default()
    };
    let mut going_bytes = 0_u64;
    for item in &items {
        out.total.items += 1;
        out.total.bytes += item.bytes;
        match recycler.refusal_in_advance(&item.path, item.bytes, going_bytes) {
            Some(Refusal::Unrecyclable(why)) => {
                out.blocked.push(ItemOutcome::new(item, Some(why)));
            }
            Some(Refusal::NoRoom(why)) => out.no_room.push(ItemOutcome::new(item, Some(why))),
            None => {
                out.going.items += 1;
                out.going.bytes += item.bytes;
                going_bytes += item.bytes;
            }
        }
    }
    Ok(out)
}

/// Send every top-level item of the trash to the system recycle bin.
///
/// One item at a time. An item the bin cannot take stays, the rest goes on.
/// Each item is checked afterwards: it counts as sent only if it is no longer
/// in `trash/`. `trashed` archives whose file was in the trash forget its
/// place (`trashed_to` becomes NULL, the state stays `trashed`). The whole run
/// is one journaled [`Transaction`] (`trash.empty`) with a step per item.
///
/// Refused while an archive is being verified. The host adds its own checks
/// (a mod operation, a transfer, the background pass).
pub fn empty(core: &Core, data_root: &Path, recycler: &dyn Recycler) -> Result<EmptyReport> {
    let (items, warnings) = list_with_warnings(data_root)?;
    let mut report = empty_listed(core, recycler, &items)?;
    report.warnings = warnings;
    Ok(report)
}

/// [`empty`] on items already listed by [`list_items`]. The host lists first
/// (the size walk can be long) and only then takes the database lock for this.
pub fn empty_listed(
    core: &Core,
    recycler: &dyn Recycler,
    items: &[TrashItem],
) -> Result<EmptyReport> {
    refuse_if_archives_are_verified(core)?;
    let mut report = EmptyReport::default();
    if items.is_empty() {
        return Ok(report);
    }

    let mut tx = Transaction::new(core, "trash.empty");
    let mut gone = HashSet::new();
    let mut sent_bytes = 0_u64;
    for item in items {
        let size = format_size(item.bytes);
        match send_one(recycler, item, sent_bytes) {
            Verdict::Sent => {
                tx.step(format!(
                    "envoyé à la corbeille Windows : {} ({size})",
                    item.name
                ));
                gone.insert(archives::path_key(&item.path));
                sent_bytes = sent_bytes.saturating_add(item.bytes);
                report.sent.push(ItemOutcome::new(item, None));
            }
            Verdict::Vanished => {
                tx.step(format!(
                    "disparu de la corbeille de ModLab avant l'envoi : {}",
                    item.name
                ));
                gone.insert(archives::path_key(&item.path));
                report.vanished.push(ItemOutcome::new(item, None));
            }
            Verdict::Lost(why) => {
                tx.step(format!(
                    "INCIDENT, perdu pendant l'envoi (pas dans la corbeille Windows) : {} ({size}) : {why}",
                    item.name
                ));
                let payload = serde_json::json!({
                    "item": item.name,
                    "bytes": item.bytes,
                    "reason": why,
                });
                // Its own event, so an incident is findable in the journal.
                if let Err(err) = core.log_event("trash.lost_during_send", &payload.to_string()) {
                    report.journal_error = Some(err.to_string());
                }
                gone.insert(archives::path_key(&item.path));
                report.lost.push(ItemOutcome::new(item, Some(why)));
            }
            Verdict::TooBig(why) => {
                tx.step(format!(
                    "gardé, la corbeille Windows ne peut pas le recevoir : {} ({size}) : {why}",
                    item.name
                ));
                report.too_big.push(ItemOutcome::new(item, Some(why)));
            }
            Verdict::NoRoom(why) => {
                tx.step(format!(
                    "gardé, pas assez de place dans la corbeille Windows : {} ({size}) : {why}",
                    item.name
                ));
                report.no_room.push(ItemOutcome::new(item, Some(why)));
            }
            Verdict::Stayed(why) => {
                tx.step(format!(
                    "gardé, envoi refusé : {} ({size}) : {why}",
                    item.name
                ));
                report.stayed.push(ItemOutcome::new(item, Some(why)));
            }
        }
    }

    // The rows follow what already happened on the disk. A failure here
    // cannot take the items back out of the bin: it is reported, not hidden.
    match archives::forget_trash_locations(core, &gone) {
        Ok(count) => report.archives_released = count,
        Err(err) => {
            tx.step(format!(
                "les archives n'ont pas pu oublier leur place dans la corbeille : {err}"
            ));
            report.journal_error = Some(err.to_string());
        }
    }
    if let Err(err) = tx.commit() {
        report.journal_error = Some(err.to_string());
    }
    Ok(report)
}

/// The result of [`delete_unrecyclable`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteReport {
    /// Deleted for good, on request.
    pub deleted: Vec<ItemOutcome>,
    /// The bin took them after all: nothing was deleted.
    pub sent: Vec<ItemOutcome>,
    /// Kept in the trash (not unrecyclable, or the deletion failed).
    pub kept: Vec<ItemOutcome>,
    /// Not in the trash any more.
    pub vanished: Vec<String>,
    /// **Incident**: gone during the last try at the bin without having reached it.
    pub lost: Vec<ItemOutcome>,
    pub archives_released: usize,
    pub journal_error: Option<String>,
    /// What could not be read while listing, in French.
    pub warnings: Vec<String>,
}

/// Fail unless `path` is a direct child of one of the known trash folders
/// ([`files::trash_dirs`]), once symbolic links, junctions and `..` are
/// resolved. A link that points outside the trash is therefore never followed.
fn ensure_inside_trash(data_root: &Path, path: &Path) -> Result<PathBuf> {
    let refuse = || {
        CoreError::Message(format!(
            "refusé : « {} » n'est pas directement dans la corbeille de ModLab.",
            path.display()
        ))
    };
    let real = fs::canonicalize(path).map_err(|_| refuse())?;
    let inside = files::trash_dirs(data_root)
        .iter()
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .any(|trash| real.parent() == Some(trash.as_path()));
    if !inside {
        return Err(refuse());
    }
    Ok(real)
}

/// An item that left the trash during the last try at the bin without having
/// reached it: reported as lost and journaled as an incident.
fn record_incident(core: &Core, report: &mut DeleteReport, item: &TrashItem, why: &str) {
    let payload = serde_json::json!({ "item": item.name, "bytes": item.bytes, "reason": why });
    if let Err(err) = core.log_event("trash.lost_during_send", &payload.to_string()) {
        report.journal_error = Some(err.to_string());
    }
    report
        .lost
        .push(ItemOutcome::new(item, Some(why.to_string())));
}

/// **The only permanent deletion in ModLab.** Delete for good the named
/// top-level items of the trash that the system recycle bin cannot receive.
///
/// Safeguards, in order, per item:
/// 1. the name must be that of a direct child of `trash/` (looked up in
///    [`list_items`], no path is built from the input), and its canonical path
///    must still sit directly in the canonical trash;
/// 2. the item must really be unrecyclable: [`Recycler::refusal_in_advance`]
///    says so, or one more try at [`Recycler::recycle`] is refused with
///    [`RecycleError::CannotRecycle`]. If the bin takes it after all, it goes
///    to the bin and nothing is deleted;
/// 3. the intent is journaled **before** the deletion (if the journal cannot be
///    written, nothing is deleted) and the result **after**, one transaction
///    per item (`trash.delete_permanently`).
///
/// The caller (the host command) must have shown the dedicated confirmation.
pub fn delete_unrecyclable(
    core: &Core,
    data_root: &Path,
    recycler: &dyn Recycler,
    names: &[String],
) -> Result<DeleteReport> {
    let (items, warnings) = list_with_warnings(data_root)?;
    let mut report = delete_listed(core, data_root, recycler, &items, names)?;
    report.warnings = warnings;
    Ok(report)
}

/// [`delete_unrecyclable`] on items already listed by [`list_items`] (the host
/// lists before taking the database lock).
pub fn delete_listed(
    core: &Core,
    data_root: &Path,
    recycler: &dyn Recycler,
    items: &[TrashItem],
    names: &[String],
) -> Result<DeleteReport> {
    refuse_if_archives_are_verified(core)?;
    let mut report = DeleteReport::default();
    let mut gone = HashSet::new();
    let mut seen = HashSet::new();

    for name in names {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(item) = items.iter().find(|item| &item.name == name) else {
            report.vanished.push(name.clone());
            continue;
        };
        let size = format_size(item.bytes);
        // A link or a junction in the trash is never deleted by this path:
        // what it points at is not ModLab's to remove.
        let kind = match fs::symlink_metadata(&item.path) {
            Ok(meta) => meta.file_type(),
            Err(_) => {
                report.vanished.push(item.name.clone());
                continue;
            }
        };
        if kind.is_symlink() || !(kind.is_file() || kind.is_dir()) {
            report.kept.push(ItemOutcome::new(
                item,
                Some(
                    "c'est un lien, pas un vrai fichier ou dossier : il n'est pas supprimé."
                        .to_string(),
                ),
            ));
            continue;
        }
        if let Err(err) = ensure_inside_trash(data_root, &item.path) {
            report
                .kept
                .push(ItemOutcome::new(item, Some(err.to_string())));
            continue;
        }

        let why = match recycler.refusal_in_advance(&item.path, item.bytes, 0) {
            // Never for lack of room alone: that is not a reason to delete.
            Some(Refusal::NoRoom(why)) => {
                report.kept.push(ItemOutcome::new(item, Some(why)));
                continue;
            }
            Some(Refusal::Unrecyclable(why)) => why,
            None => match recycler.recycle(&item.path) {
                Ok(()) if !present(&item.path) => {
                    gone.insert(archives::path_key(&item.path));
                    report.sent.push(ItemOutcome::new(item, None));
                    continue;
                }
                Ok(()) => {
                    report.kept.push(ItemOutcome::new(
                        item,
                        Some(
                            "la corbeille Windows peut le recevoir : il n'est pas supprimé."
                                .to_string(),
                        ),
                    ));
                    continue;
                }
                Err(RecycleError::CannotRecycle(why)) => why,
                Err(RecycleError::Failed(why)) => {
                    if present(&item.path) {
                        report.kept.push(ItemOutcome::new(
                            item,
                            Some(format!(
                                "la corbeille Windows n'a pas dit « impossible » : {why}"
                            )),
                        ));
                    } else {
                        record_incident(core, &mut report, item, &why);
                        gone.insert(archives::path_key(&item.path));
                    }
                    continue;
                }
                Err(RecycleError::Lost(why)) => {
                    if present(&item.path) {
                        report.kept.push(ItemOutcome::new(item, Some(why)));
                    } else {
                        record_incident(core, &mut report, item, &why);
                        gone.insert(archives::path_key(&item.path));
                    }
                    continue;
                }
            },
        };
        if !present(&item.path) {
            report.vanished.push(item.name.clone());
            continue;
        }

        // Intent first: no journal, no deletion.
        let intent = format!(
            "suppression définitive demandée : {} ({size}) : {why}",
            item.name
        );
        let payload = serde_json::json!({ "item": item.name, "bytes": item.bytes, "reason": why });
        if let Err(err) = core.log_event("trash.delete_permanently.requested", &payload.to_string())
        {
            report.kept.push(ItemOutcome::new(
                item,
                Some(format!(
                    "le journal n'est pas disponible, rien n'est supprimé : {err}"
                )),
            ));
            continue;
        }

        let removed = if item.is_dir {
            fs::remove_dir_all(&item.path)
        } else {
            fs::remove_file(&item.path)
        };
        let mut tx = Transaction::new(core, "trash.delete_permanently");
        tx.step(intent);
        match removed {
            Ok(()) => {
                tx.step(format!("supprimé définitivement : {} ({size})", item.name));
                gone.insert(archives::path_key(&item.path));
                report.deleted.push(ItemOutcome::new(item, Some(why)));
            }
            Err(err) => {
                let left = if present(&item.path) {
                    "il en reste dans la corbeille de ModLab"
                } else {
                    "il n'en reste rien"
                };
                tx.step(format!(
                    "suppression définitive échouée : {} ({size}) : {err} ; {left}",
                    item.name
                ));
                if !present(&item.path) {
                    gone.insert(archives::path_key(&item.path));
                }
                report.kept.push(ItemOutcome::new(
                    item,
                    Some(format!("la suppression a échoué : {err}")),
                ));
            }
        }
        if let Err(err) = tx.commit() {
            report.journal_error = Some(err.to_string());
        }
    }

    match archives::forget_trash_locations(core, &gone) {
        Ok(count) => report.archives_released = count,
        Err(err) => report.journal_error = Some(err.to_string()),
    }
    Ok(report)
}

/// A size in French, base 1024, the way the interface writes it
/// (`840 octets`, `12,3 Mo`, `1,2 Go`).
#[must_use]
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 3] = ["Ko", "Mo", "Go"];
    if bytes < 1024 {
        return format!("{bytes} octets");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit]).replace('.', ",")
}

#[cfg(test)]
#[path = "trash_tests.rs"]
mod tests;
