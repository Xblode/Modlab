//! Before a download: is this file already in the library?
//!
//! When the human clicks « download », the browser tells us the file name it
//! proposes and, usually, the size it announces. If an archive we already hold
//! has the same name (a Windows ` (n)` copy suffix aside) and exactly that
//! size, fetching it again would only end in a duplicate, so the host cancels
//! the transfer and this module says what to do instead:
//!
//! - a live line of the same instance already uses it: nothing to add
//!   ([`PreDownload::AlreadyInInstance`]);
//! - otherwise the archive is reused for a new line of this instance
//!   ([`PreDownload::Reuse`], applied by `download::reuse_known`).
//!
//! The decision is deliberately timid. Without an announced size, or when the
//! name is not one no other file is likely to share (see
//! `filename_meta::carries_a_mod_id`), or when the known file is not on disk
//! at that size, the answer is [`PreDownload::NoMatch`] and the download goes
//! on as usual: the content hash computed afterwards (`verify`) is the safety
//! net. A name and a size are a strong hint, not a proof; the choice is
//! journaled by the caller so it can be found again.

use std::path::PathBuf;

use super::{
    disk_size, instance_of_loadout, live_lines_in_instance, read_archive, ArchiveState, COLUMNS,
};
use crate::filename_meta;
use crate::{Core, Result};

/// An archive the library already holds, found by name and size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownArchive {
    pub archive_id: i64,
    pub path: PathBuf,
    pub file_name: String,
    pub size: i64,
}

/// What to do about a download that is about to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreDownload {
    /// Download as usual.
    NoMatch,
    /// A live line of this instance (`mod_name`) already uses the archive.
    AlreadyInInstance {
        known: KnownArchive,
        mod_name: String,
    },
    /// The archive is known but this instance has no live line for it.
    Reuse(KnownArchive),
}

/// The `ready` (or being verified) archive with this size whose file name,
/// cleaned of ` (n)`, is the requested one, and whose file is on disk with
/// exactly that size. `None` when the size is not announced, the name is not
/// reliable, or nothing matches.
pub fn find_known(
    core: &Core,
    file_name: &str,
    announced_size: Option<u64>,
) -> Result<Option<KnownArchive>> {
    let Some(size) = announced_size
        .filter(|size| *size > 0)
        .and_then(|size| i64::try_from(size).ok())
    else {
        return Ok(None);
    };
    if !filename_meta::carries_a_mod_id(file_name) {
        return Ok(None);
    }
    let wanted = filename_meta::without_copy_suffix(file_name).to_lowercase();
    let mut stmt = core.db.prepare(&format!(
        "SELECT {COLUMNS} FROM archive \
         WHERE size_bytes = ?1 AND state IN ('ready', 'hashing') ORDER BY id"
    ))?;
    let candidates = stmt
        .query_map([size], read_archive)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(candidates
        .into_iter()
        .filter(|archive| {
            matches!(archive.state, ArchiveState::Ready | ArchiveState::Hashing)
                && filename_meta::without_copy_suffix(&archive.file_name).to_lowercase() == wanted
                && disk_size(&archive.path) == Some(size)
        })
        .map(|archive| KnownArchive {
            archive_id: archive.id,
            path: archive.path,
            file_name: archive.file_name,
            size,
        })
        .next())
}

/// Decide, for the branch `loadout_id` the download would be filed into.
pub fn decide_before_download(
    core: &Core,
    loadout_id: i64,
    file_name: &str,
    announced_size: Option<u64>,
) -> Result<PreDownload> {
    let Some(known) = find_known(core, file_name, announced_size)? else {
        return Ok(PreDownload::NoMatch);
    };
    if let Some(instance_id) = instance_of_loadout(core, loadout_id)? {
        if let Some((_, mod_name)) = live_lines_in_instance(core, instance_id, known.archive_id)?
            .into_iter()
            .next()
        {
            return Ok(PreDownload::AlreadyInInstance { known, mod_name });
        }
    }
    Ok(PreDownload::Reuse(known))
}
