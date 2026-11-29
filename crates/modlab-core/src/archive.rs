//! Archive extraction — generic, any game, any provider. `.7z` via
//! `sevenz-rust` (spiked in Phase 0: extracts real Nexus archives cleanly,
//! no dependency on `7z.dll`). `.zip` via the `zip` crate. RAR isn't
//! supported — not spiked, and no real archive needing it has come up yet;
//! add it if that changes rather than guessing a library now.

use std::fs;
use std::io::Read;
use std::path::Path;

use crate::progress::{CountingReader, ProgressFn, Tally};
use crate::{CoreError, Result};

/// A 7z larger than this is not opened for a metadata peek. Solid archives
/// cannot skip ahead, and Info must stay responsive.
const SEVENZ_PEEK_MAX: u64 = 64 * 1024 * 1024;
const PEEK_ENTRY_MAX: u64 = 256 * 1024;

/// One small text entry pulled out of a zip or 7z.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekedEntry {
    pub path: String,
    pub bytes: Vec<u8>,
}

/// Read entries whose path ends with one of `suffixes` (`fomod/info.xml`,
/// `meta.ini`). Missing files, RAR and oversized 7z yield an empty list —
/// the caller still has the installed folder.
#[must_use]
pub fn peek_named_entries(archive_path: &Path, suffixes: &[&str]) -> Vec<PeekedEntry> {
    if !archive_path.is_file() || suffixes.is_empty() {
        return Vec::new();
    }
    let ext = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "zip" | "jar" => peek_zip(archive_path, suffixes),
        "7z" => peek_7z(archive_path, suffixes),
        _ => Vec::new(),
    }
}

fn peek_zip(archive_path: &Path, suffixes: &[&str]) -> Vec<PeekedEntry> {
    let Ok(file) = fs::File::open(archive_path) else {
        return Vec::new();
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for index in 0..zip.len() {
        let Ok(mut entry) = zip.by_index(index) else {
            continue;
        };
        if !entry.is_file() || entry.size() > PEEK_ENTRY_MAX {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        if !suffix_matches(&name, suffixes) {
            continue;
        }
        let mut bytes = Vec::new();
        if entry.read_to_end(&mut bytes).is_ok() {
            found.push(PeekedEntry { path: name, bytes });
        }
    }
    found
}

fn peek_7z(archive_path: &Path, suffixes: &[&str]) -> Vec<PeekedEntry> {
    let Ok(meta) = fs::metadata(archive_path) else {
        return Vec::new();
    };
    if meta.len() > SEVENZ_PEEK_MAX {
        return Vec::new();
    }
    let Ok(mut reader) =
        sevenz_rust::SevenZReader::open(archive_path, sevenz_rust::Password::empty())
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let _ = reader.for_each_entries(|entry, reader| {
        let name = entry.name().replace('\\', "/");
        let take = !entry.is_directory()
            && entry.size <= PEEK_ENTRY_MAX
            && suffix_matches(&name, suffixes);
        if take {
            let mut bytes = Vec::new();
            if reader.read_to_end(&mut bytes).is_ok() {
                found.push(PeekedEntry { path: name, bytes });
            }
        } else if !entry.is_directory() {
            drain(reader);
        }
        Ok(true)
    });
    found
}

fn drain(reader: &mut dyn Read) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// How many entry names [`list_entry_names`] will return. Past this the
/// list is cut and `truncated` is true — a caller must not treat a cut
/// list as "the archive contains only these".
const ENTRY_NAME_CAP: usize = 4_000;

/// File names inside a folder, a zip, a jar, or a 7z header.
///
/// Nothing is extracted and file bytes are not read. A 7z contributes
/// the names stored in its header. A missing path, a RAR, or a file that
/// is not an archive yields an empty list. `truncated` is true when the
/// cap stopped the walk early.
#[must_use]
pub fn list_entry_names(path: &Path) -> (Vec<String>, bool) {
    list_entry_names_up_to(path, ENTRY_NAME_CAP)
}

/// [`list_entry_names`] with the caller's own cap, for a decision that must
/// see the whole list of a big archive (a texture pack easily holds more than
/// [`ENTRY_NAME_CAP`] files). Only names are kept, never bytes.
#[must_use]
pub fn list_entry_names_up_to(path: &Path, cap: usize) -> (Vec<String>, bool) {
    if path.is_dir() {
        return list_dir_names(path, cap);
    }
    if !path.is_file() {
        return (Vec::new(), false);
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "zip" | "jar" => list_zip_names(path, cap),
        "7z" => list_7z_names(path, cap),
        _ => (Vec::new(), false),
    }
}

fn list_zip_names(path: &Path, cap: usize) -> (Vec<String>, bool) {
    let Ok(file) = fs::File::open(path) else {
        return (Vec::new(), false);
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return (Vec::new(), false);
    };
    let mut names = Vec::new();
    let mut truncated = false;
    for index in 0..zip.len() {
        if names.len() >= cap {
            truncated = true;
            break;
        }
        let Ok(entry) = zip.by_index(index) else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        names.push(entry.name().replace('\\', "/"));
    }
    (names, truncated)
}

fn list_7z_names(path: &Path, cap: usize) -> (Vec<String>, bool) {
    let Ok(reader) = sevenz_rust::SevenZReader::open(path, sevenz_rust::Password::empty()) else {
        return (Vec::new(), false);
    };
    let mut names = Vec::new();
    let mut truncated = false;
    for entry in &reader.archive().files {
        if entry.is_directory() {
            continue;
        }
        if names.len() >= cap {
            truncated = true;
            break;
        }
        names.push(entry.name().replace('\\', "/"));
    }
    (names, truncated)
}

fn list_dir_names(root: &Path, cap: usize) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut truncated = false;
    while let Some(dir) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            if names.len() >= cap {
                truncated = true;
                break;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            if let Ok(rel) = entry.path().strip_prefix(root) {
                names.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        if truncated {
            break;
        }
    }
    (names, truncated)
}

fn suffix_matches(path: &str, suffixes: &[&str]) -> bool {
    let path = path.to_ascii_lowercase();
    suffixes.iter().any(|suffix| {
        let suffix = suffix.replace('\\', "/").to_ascii_lowercase();
        path == suffix || path.ends_with(&format!("/{suffix}"))
    })
}

/// Extract every file in `archive_path` into `dest_dir` (created if
/// missing). Dispatches on file extension; anything else is a clean error,
/// not a silent no-op.
pub fn extract(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    extract_with_progress(archive_path, dest_dir, None)
}

/// [`extract`], reporting `(bytes written, total bytes)` to `progress`.
/// The total is the unpacked size announced by the archive's own header, so
/// a percentage is known before the first byte is written.
pub fn extract_with_progress(
    archive_path: &Path,
    dest_dir: &Path,
    progress: Option<&ProgressFn<'_>>,
) -> Result<()> {
    let ext = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_lowercase();

    match ext.as_str() {
        "7z" => extract_7z(archive_path, dest_dir, progress),
        "zip" => extract_zip(archive_path, dest_dir, progress),
        other => Err(CoreError::Archive(format!(
            "unsupported archive format: .{other} (from {})",
            archive_path.display()
        ))),
    }
}

/// Shown instead of the raw library error when the archive ends too early.
const TRUNCATED_MESSAGE: &str = "L'archive semble incomplète ou abîmée. Retélécharge-la.";

/// What [`check_integrity`] found, without extracting anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integrity {
    /// The index of the archive reads and agrees with the file.
    Intact,
    /// The archive cannot be read as a whole: cut short or corrupt. The text
    /// says what failed (for the journal, not for the screen).
    Damaged(String),
    /// Not judged: another format (RAR, anything else), an encrypted or
    /// unsupported 7z, a file another program holds. Never a reason to refuse.
    Unchecked,
}

/// A light integrity check, no extraction and no file content read beyond
/// the archive's own index.
///
/// - zip and jar (a jar is a zip): the central directory must read, and every
///   entry must point at a local header that lies inside the file.
/// - 7z: the signature header and the end header (the file list) must read
///   and pass their checksums.
///
/// Only a failure that extraction would hit too is [`Integrity::Damaged`].
/// The extension decides the format, as in [`extract`].
#[must_use]
pub fn check_integrity(path: &Path) -> Integrity {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "zip" | "jar" => check_zip(path),
        "7z" => check_7z(path),
        _ => Integrity::Unchecked,
    }
}

fn is_cut_or_corrupt(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
    )
}

fn check_zip(path: &Path) -> Integrity {
    let Ok(file) = fs::File::open(path) else {
        return Integrity::Unchecked;
    };
    let Ok(file_len) = file.metadata().map(|meta| meta.len()) else {
        return Integrity::Unchecked;
    };
    let judge = |error: zip::result::ZipError, what: &str| match error {
        zip::result::ZipError::InvalidArchive(why) => Integrity::Damaged(format!("{what} : {why}")),
        zip::result::ZipError::Io(io) if is_cut_or_corrupt(&io) => {
            Integrity::Damaged(format!("{what} : {io}"))
        }
        _ => Integrity::Unchecked,
    };
    let mut zip = match zip::ZipArchive::new(file) {
        Ok(zip) => zip,
        Err(error) => return judge(error, "répertoire central illisible"),
    };
    for index in 0..zip.len() {
        let entry = match zip.by_index_raw(index) {
            Ok(entry) => entry,
            Err(error) => return judge(error, "entrée illisible"),
        };
        if entry.data_start().saturating_add(entry.compressed_size()) > file_len {
            return Integrity::Damaged(format!(
                "l'entrée « {} » dépasse la fin du fichier",
                entry.name()
            ));
        }
    }
    Integrity::Intact
}

fn check_7z(path: &Path) -> Integrity {
    match sevenz_rust::SevenZReader::open(path, sevenz_rust::Password::empty()) {
        Ok(_) => Integrity::Intact,
        Err(error) => judge_7z_error(&error),
    }
}

/// What a 7z reading error says about the file. Only a file that ends too soon
/// or whose headers do not add up is damaged; a limit of the library
/// ("Cannot handle…", "Not implemented…", "unsupported…", a password, a method
/// it does not know) says nothing about the file and is not judged.
fn judge_7z_error(error: &sevenz_rust::Error) -> Integrity {
    use sevenz_rust::Error;
    match error {
        Error::BadSignature(_)
        | Error::ChecksumVerificationFailed
        | Error::NextHeaderCrcMismatch
        | Error::BadTerminatedStreamsInfo(_)
        | Error::BadTerminatedUnpackInfo
        | Error::BadTerminatedPackInfo(_)
        | Error::BadTerminatedSubStreamsInfo
        | Error::BadTerminatedheader(_) => Integrity::Damaged(format!("{error}")),
        Error::Io(io, _) if is_cut_or_corrupt(io) => Integrity::Damaged(format!("{error}")),
        // The one `Other` this reader raises for a start header it cannot repair.
        Error::Other(why) if why.contains("corrupt") => Integrity::Damaged(format!("{error}")),
        _ => Integrity::Unchecked,
    }
}

/// Refuse an archive that cannot be unpacked whole: smaller on disk than the
/// size recorded when it was downloaded, or failing [`check_integrity`] (a
/// transfer cut short records the cut size, so the size alone proves nothing).
/// A size never known (`None`) skips the size test only; a file that is not
/// there is left to the extraction, which says so in its own words.
pub fn ensure_complete(archive_path: &Path, recorded_size: Option<i64>) -> Result<()> {
    let Ok(meta) = fs::metadata(archive_path) else {
        // Missing file: the extraction reports it with its own message.
        return Ok(());
    };
    if let Some(expected) = recorded_size.filter(|n| *n > 0) {
        if meta.len() < expected as u64 {
            const MIB: f64 = 1_048_576.0;
            return Err(CoreError::Archive(format!(
                "L'archive est incomplète ({:.1} Mo sur {:.1} Mo). Retélécharge-la.",
                meta.len() as f64 / MIB,
                expected as f64 / MIB
            )));
        }
    }
    if matches!(check_integrity(archive_path), Integrity::Damaged(_)) {
        return Err(CoreError::Archive(TRUNCATED_MESSAGE.to_string()));
    }
    Ok(())
}

fn is_unexpected_eof(message: &str) -> bool {
    message.contains("UnexpectedEof") || message.contains("unexpected end of file")
}

fn extract_7z(
    archive_path: &Path,
    dest_dir: &Path,
    progress: Option<&ProgressFn<'_>>,
) -> Result<()> {
    let map_err = |e: sevenz_rust::Error| {
        let detail = e.to_string();
        if is_unexpected_eof(&detail) || is_unexpected_eof(&format!("{e:?}")) {
            CoreError::Archive(TRUNCATED_MESSAGE.to_string())
        } else {
            CoreError::Archive(format!("7z extraction failed: {detail}"))
        }
    };
    // The header lists every entry's unpacked size: read it first for the total.
    let total: u64 = sevenz_rust::SevenZReader::open(archive_path, sevenz_rust::Password::empty())
        .map_err(map_err)?
        .archive()
        .files
        .iter()
        .filter(|entry| !entry.is_directory())
        .map(|entry| entry.size())
        .sum();
    let tally = Tally::new(total, progress);
    sevenz_rust::decompress_file_with_extract_fn(archive_path, dest_dir, |entry, reader, dest| {
        let mut counted = CountingReader::new(reader, &tally);
        sevenz_rust::default_entry_extract_fn(entry, &mut counted, dest)
    })
    .map_err(map_err)?;
    tally.finish();
    Ok(())
}

fn extract_zip(
    archive_path: &Path,
    dest_dir: &Path,
    progress: Option<&ProgressFn<'_>>,
) -> Result<()> {
    let file = fs::File::open(archive_path)?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| CoreError::Archive(format!("not a valid zip file: {e}")))?;
    let map_err = |e: &dyn std::fmt::Debug, shown: String| {
        if is_unexpected_eof(&shown) || is_unexpected_eof(&format!("{e:?}")) {
            CoreError::Archive(TRUNCATED_MESSAGE.to_string())
        } else {
            CoreError::Archive(format!("zip extraction failed: {shown}"))
        }
    };
    let mut total = 0_u64;
    for index in 0..zip.len() {
        let entry = zip
            .by_index_raw(index)
            .map_err(|e| map_err(&e, e.to_string()))?;
        total += entry.size();
    }
    let tally = Tally::new(total, progress);
    fs::create_dir_all(dest_dir)?;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|e| map_err(&e, e.to_string()))?;
        // A name that climbs out of `dest_dir` is refused, like `ZipArchive::extract` does.
        let relative = entry
            .enclosed_name()
            .ok_or_else(|| CoreError::Archive("zip extraction failed: invalid file path".into()))?;
        let out = dest_dir.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut writer = fs::File::create(&out)?;
        let mut counted = CountingReader::new(&mut entry, &tally);
        std::io::copy(&mut counted, &mut writer).map_err(|e| map_err(&e, e.to_string()))?;
    }
    tally.finish();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn extracts_a_synthetic_zip() {
        let src_dir = tempfile::tempdir().unwrap();
        let zip_path = src_dir.path().join("test.zip");
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("meshes/thing.nif", options).unwrap();
            writer.write_all(b"fake mesh data").unwrap();
            writer.start_file("textures/thing.dds", options).unwrap();
            writer.write_all(b"fake texture data").unwrap();
            writer.finish().unwrap();
        }

        let dest_dir = tempfile::tempdir().unwrap();
        extract(&zip_path, dest_dir.path()).unwrap();

        assert_eq!(
            fs::read(dest_dir.path().join("meshes/thing.nif")).unwrap(),
            b"fake mesh data"
        );
        assert_eq!(
            fs::read(dest_dir.path().join("textures/thing.dds")).unwrap(),
            b"fake texture data"
        );
    }

    /// Run `extract_with_progress` and keep every `(done, total)` it reports.
    fn collect_progress(archive: &Path, dest: &Path) -> Vec<(u64, u64)> {
        let seen = std::cell::RefCell::new(Vec::new());
        let cb = |done: u64, total: u64| seen.borrow_mut().push((done, total));
        extract_with_progress(archive, dest, Some(&cb)).unwrap();
        seen.into_inner()
    }

    fn assert_growing_to_total(seen: &[(u64, u64)], total: u64) {
        assert!(seen.len() >= 2, "expected several reports: {seen:?}");
        assert!(seen.iter().all(|(_, t)| *t == total), "{seen:?}");
        assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0), "{seen:?}");
        assert_eq!(seen.last(), Some(&(total, total)));
    }

    fn noisy(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed;
        (0..len)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn zip_extraction_reports_growing_progress_ending_at_total() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("mod.zip");
        let (a, b) = (noisy(300_000, 1), noisy(200_000, 2));
        {
            let mut writer = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("a/one.bin", options).unwrap();
            writer.write_all(&a).unwrap();
            writer.start_file("b.bin", options).unwrap();
            writer.write_all(&b).unwrap();
            writer.finish().unwrap();
        }
        let dest = dir.path().join("out");
        let seen = collect_progress(&zip_path, &dest);
        assert_growing_to_total(&seen, 500_000);
        assert_eq!(fs::read(dest.join("a/one.bin")).unwrap(), a);
        assert_eq!(fs::read(dest.join("b.bin")).unwrap(), b);
    }

    #[test]
    fn sevenz_extraction_reports_growing_progress_ending_at_total() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        let (a, b) = (noisy(300_000, 3), noisy(200_000, 4));
        fs::write(src.join("sub/one.bin"), &a).unwrap();
        fs::write(src.join("two.bin"), &b).unwrap();
        let archive = dir.path().join("mod.7z");
        sevenz_rust::compress_to_path(&src, &archive).unwrap();
        let dest = dir.path().join("out");
        let seen = collect_progress(&archive, &dest);
        assert_growing_to_total(&seen, 500_000);
        let root = dest.join("src");
        let base = if root.is_dir() { root } else { dest.clone() };
        assert_eq!(fs::read(base.join("sub/one.bin")).unwrap(), a);
        assert_eq!(fs::read(base.join("two.bin")).unwrap(), b);
    }

    #[test]
    fn a_truncated_7z_reports_an_incomplete_archive_in_french() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        // Pseudo-random bytes so the archive does not compress to nothing.
        let mut x: u32 = 12345;
        let data: Vec<u8> = (0..200_000)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect();
        fs::write(src.join("big.bin"), &data).unwrap();
        let full = dir.path().join("mod.7z");
        sevenz_rust::compress_to_path(&src, &full).unwrap();
        let bytes = fs::read(&full).unwrap();
        let cut = dir.path().join("cut.7z");
        fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();

        let dest = dir.path().join("out");
        let err = extract(&cut, &dest).unwrap_err().to_string();

        assert!(
            err.contains("incomplète ou abîmée"),
            "unexpected message: {err}"
        );
        assert!(!err.contains("UnexpectedEof"));
    }

    /// A small valid zip with one noisy entry.
    fn write_zip(path: &Path, seed: u32) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("a.bin", options).unwrap();
        writer.write_all(&noisy(50_000, seed)).unwrap();
        writer.finish().unwrap();
        fs::read(path).unwrap()
    }

    #[test]
    fn ensure_complete_refuses_a_file_smaller_than_the_recorded_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mod.zip");
        let bytes = write_zip(&path, 3);
        let size = bytes.len() as i64;

        // Smaller than the size recorded at download time: refused on the size.
        let err = ensure_complete(&path, Some(size + 3 * 1_048_576))
            .unwrap_err()
            .to_string();
        assert!(err.contains("incomplète ("), "{err}");
        assert!(err.contains("Retélécharge-la"));

        // The right size, and no recorded size at all: both pass on a whole zip.
        assert!(ensure_complete(&path, Some(size)).is_ok());
        assert!(ensure_complete(&path, None).is_ok());
        assert!(ensure_complete(&dir.path().join("missing.7z"), Some(10)).is_ok());
    }

    #[test]
    fn unsupported_extension_is_a_clean_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("archive.rar");
        fs::write(&fake, b"not really a rar").unwrap();

        let result = extract(&fake, dir.path());

        assert!(matches!(result, Err(CoreError::Archive(_))));
    }

    /// AP0 pinned the old behavior (a cut zip whose recorded size is the cut
    /// size was accepted). AP3 changes it: the central directory is read, so
    /// the cut is found whatever size was recorded.
    #[test]
    fn ensure_complete_refuses_a_cut_zip_whose_recorded_size_is_the_cut_size() {
        let dir = tempfile::tempdir().unwrap();
        let full = dir.path().join("full.zip");
        let bytes = write_zip(&full, 7);
        let cut = dir.path().join("cut.zip");
        fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        let recorded = fs::metadata(&cut).unwrap().len() as i64;

        let err = ensure_complete(&cut, Some(recorded))
            .unwrap_err()
            .to_string();
        assert!(err.contains("incomplète ou abîmée"), "{err}");
        assert!(ensure_complete(&cut, None).is_err());
        // Opening the archive agrees with the check.
        assert!(extract(&cut, &dir.path().join("out")).is_err());
        // Against the size of the full file the size test refuses it as before.
        assert!(ensure_complete(&cut, Some(bytes.len() as i64)).is_err());
        // The whole file still passes.
        assert!(ensure_complete(&full, Some(bytes.len() as i64)).is_ok());
    }

    #[test]
    fn check_integrity_tells_a_whole_zip_from_a_cut_or_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let whole = dir.path().join("whole.zip");
        let bytes = write_zip(&whole, 9);
        assert_eq!(check_integrity(&whole), Integrity::Intact);

        for (name, keep) in [
            ("half.zip", bytes.len() / 2),
            ("one.zip", 1),
            ("none.zip", 0),
        ] {
            let cut = dir.path().join(name);
            fs::write(&cut, &bytes[..keep]).unwrap();
            assert!(
                matches!(check_integrity(&cut), Integrity::Damaged(_)),
                "{name}: {:?}",
                check_integrity(&cut)
            );
        }
        // A zip missing only its last bytes (the end record) is cut too.
        let tail = dir.path().join("tail.zip");
        fs::write(&tail, &bytes[..bytes.len() - 5]).unwrap();
        assert!(matches!(check_integrity(&tail), Integrity::Damaged(_)));
        // A file that is not there is not judged here.
        assert_eq!(
            check_integrity(&dir.path().join("gone.zip")),
            Integrity::Unchecked
        );
    }

    #[test]
    fn a_jar_is_checked_like_a_zip_and_an_unknown_extension_is_not_judged() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("mod.jar");
        let bytes = write_zip(&jar, 11);
        assert_eq!(check_integrity(&jar), Integrity::Intact);
        let cut = dir.path().join("cut.jar");
        fs::write(&cut, &bytes[..bytes.len() / 3]).unwrap();
        assert!(matches!(check_integrity(&cut), Integrity::Damaged(_)));

        let other = dir.path().join("mod.rar");
        fs::write(&other, b"not really a rar").unwrap();
        assert_eq!(check_integrity(&other), Integrity::Unchecked);
        assert!(ensure_complete(&other, None).is_ok());
    }

    #[test]
    fn check_integrity_reads_a_7z_header_and_finds_a_cut_one() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), noisy(200_000, 5)).unwrap();
        let whole = dir.path().join("mod.7z");
        sevenz_rust::compress_to_path(&src, &whole).unwrap();
        let bytes = fs::read(&whole).unwrap();
        assert_eq!(check_integrity(&whole), Integrity::Intact);

        for (name, keep) in [
            ("half.7z", bytes.len() / 2),
            ("nearly.7z", bytes.len() - 3),
            ("tiny.7z", 5),
            ("none.7z", 0),
        ] {
            let cut = dir.path().join(name);
            fs::write(&cut, &bytes[..keep]).unwrap();
            assert!(
                matches!(check_integrity(&cut), Integrity::Damaged(_)),
                "{name}: {:?}",
                check_integrity(&cut)
            );
        }
        // Same through the install-time gate, with the cut size as recorded size.
        let cut = dir.path().join("half.7z");
        let recorded = fs::metadata(&cut).unwrap().len() as i64;
        assert!(ensure_complete(&cut, Some(recorded)).is_err());
        assert!(ensure_complete(&whole, Some(bytes.len() as i64)).is_ok());
    }

    #[test]
    fn a_7z_library_limit_is_not_judged_but_a_cut_header_is() {
        use sevenz_rust::Error;
        let limits = [
            Error::other("Cannot handle next_header_size 99"),
            Error::other("Not implemented:external != 0"),
            Error::other("Additional streams unsupported"),
            Error::other("Broken or unsupported archive: no Header"),
            Error::unsupported("Unsupported method"),
            Error::UnsupportedCompressionMethod("AES".into()),
            Error::PasswordRequired,
            Error::ExternalUnsupported,
            Error::MaxMemLimited {
                max_kb: 1,
                actaul_kb: 2,
            },
        ];
        for error in &limits {
            assert_eq!(judge_7z_error(error), Integrity::Unchecked, "{error}");
        }
        let damaged = [
            Error::ChecksumVerificationFailed,
            Error::NextHeaderCrcMismatch,
            Error::BadSignature([0; 6]),
            Error::other("Start header corrupt and unable to guess end header"),
            Error::io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
        ];
        for error in &damaged {
            assert!(
                matches!(judge_7z_error(error), Integrity::Damaged(_)),
                "{error}"
            );
        }
        // An I/O error that is not an end of file (a busy file) is not judged.
        let busy = Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(judge_7z_error(&busy), Integrity::Unchecked);
    }

    #[test]
    fn list_entry_names_reads_a_zip_and_a_folder_without_extracting() {
        let src_dir = tempfile::tempdir().unwrap();
        let zip_path = src_dir.path().join("test.zip");
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("textures/thing.dds", options).unwrap();
            writer.write_all(b"dds").unwrap();
            writer.finish().unwrap();
        }
        let (names, truncated) = list_entry_names(&zip_path);
        assert!(!truncated);
        assert_eq!(names, vec!["textures/thing.dds".to_string()]);

        let folder = src_dir.path().join("mod");
        fs::create_dir_all(folder.join("SKSE/Plugins")).unwrap();
        fs::write(folder.join("SKSE/Plugins/version.bin"), b"x").unwrap();
        let (names, truncated) = list_entry_names(&folder);
        assert!(!truncated);
        assert_eq!(names, vec!["SKSE/Plugins/version.bin".to_string()]);
    }
}
