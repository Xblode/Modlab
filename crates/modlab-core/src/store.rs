//! Content-addressed store (CAS) — see .bframe/ARCHITECTURE.md.
//!
//! Every unique file content is stored exactly once, named by its hash.
//! Two mods that ship the same texture share one blob. This is the
//! foundation dedup, provenance and instant snapshots all build on later.
//!
//! Hashing choice: BLAKE3 for now (fast, single dependency, no unsafe FFI).
//! The architecture doc mentions xxHash3/xxHash64 for Wabbajack-manifest
//! compatibility — that can be layered on as an additional hash column if
//! that interop is ever actually needed; not worth the extra dependency
//! before there's a real reason for it.
//!
//! Writes are streamed and hashed in one pass (never load a whole file into
//! RAM — real Skyrim archives run into the gigabytes) and land via a temp
//! file + atomic rename, so a crash or a kill mid-import can never leave a
//! half-written blob claiming a hash it doesn't actually have.

use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

const COPY_BUFFER_SIZE: usize = 64 * 1024;

/// Read `reader` to its end in fixed-size chunks, hashing each chunk with
/// BLAKE3 and, when `sink` is given, writing it there too. Returns the
/// hex-encoded hash, or `None` when `stop` said so between two chunks. The one
/// hashing loop of the crate: [`Store::put_file`] (hash and copy in one pass),
/// [`hash_file`] and [`hash_file_until`] (hash only) all run it.
fn hash_stream(
    reader: &mut impl Read,
    mut sink: Option<&mut dyn Write>,
    stop: &dyn Fn() -> bool,
) -> io::Result<Option<String>> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; COPY_BUFFER_SIZE];
    loop {
        if stop() {
            return Ok(None);
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        if let Some(sink) = sink.as_mut() {
            sink.write_all(&buf[..n])?;
        }
    }
    Ok(Some(hasher.finalize().to_hex().to_string()))
}

/// The content hash of a file (hex-encoded BLAKE3), the same value
/// [`Store::put_file`] returns for it. Streams the file, never loads it whole,
/// and writes nothing. Blocking and as slow as the disk: call it off any lock.
pub fn hash_file(path: &Path) -> io::Result<String> {
    // `stop` never fires here, so there is always a hash.
    hash_file_until(path, &|| false)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::Interrupted, "hash interrupted"))
}

/// [`hash_file`] that asks `stop` before every chunk (64 KiB) and gives up with
/// `Ok(None)` as soon as it says true: a background pass uses it to stop within
/// milliseconds when the app closes, instead of finishing a multi-gigabyte read.
pub fn hash_file_until(path: &Path, stop: &dyn Fn() -> bool) -> io::Result<Option<String>> {
    let mut reader = BufReader::new(fs::File::open(path)?);
    hash_stream(&mut reader, None, stop)
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    /// `root` is the store's blob directory, e.g. `F:\ModLab\store\blobs`.
    /// Created if it doesn't exist yet.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// Hash a file's content and copy it into the store if it isn't already
    /// there. Returns the content hash (hex-encoded BLAKE3), which is the
    /// blob's permanent identity — callers store this hash, not a path.
    ///
    /// Streams the source in fixed-size chunks (hashing and writing each
    /// chunk as it's read) rather than buffering the whole file, and writes
    /// through a temp file that's only renamed into place — atomically, on
    /// the same volume — once the content and its hash are both known. A
    /// blob path either doesn't exist yet or is a complete, correct copy;
    /// there is no in-between state a reader could observe.
    pub fn put_file(&self, source: &Path) -> io::Result<String> {
        let mut reader = BufReader::new(fs::File::open(source)?);
        let mut tmp = tempfile::NamedTempFile::new_in(&self.root)?;
        let hash = hash_stream(&mut reader, Some(&mut tmp), &|| false)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::Interrupted, "hash interrupted"))?;
        let dest = self.blob_path(&hash);
        if !dest.exists() {
            fs::create_dir_all(dest.parent().expect("blob path always has a parent"))?;
            tmp.persist(&dest).map_err(|e| e.error)?;
        }
        // If `dest` already exists, `tmp` is dropped here and cleans itself
        // up — we already have this content, the freshly-hashed copy was
        // redundant the moment the hash matched.
        Ok(hash)
    }

    /// Whether a blob with this hash is already in the store.
    #[must_use]
    pub fn contains(&self, hash: &str) -> bool {
        self.blob_path(hash).exists()
    }

    /// Path to a blob on disk, given its hash. Two-level sharding
    /// (`ab/abcdef...`) keeps any one directory from holding too many
    /// entries once a real modlist (thousands of files) lands in here.
    #[must_use]
    pub fn blob_path(&self, hash: &str) -> PathBuf {
        let (prefix, rest) = hash.split_at(2.min(hash.len()));
        self.root.join(prefix).join(rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_temp_file(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn stores_and_dedups_by_content() {
        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();

        let file_a = write_temp_file(src_dir.path(), "a.txt", b"same content");
        let file_b = write_temp_file(src_dir.path(), "b.txt", b"same content");
        let file_c = write_temp_file(src_dir.path(), "c.txt", b"different content");

        let hash_a = store.put_file(&file_a).unwrap();
        let hash_b = store.put_file(&file_b).unwrap();
        let hash_c = store.put_file(&file_c).unwrap();

        assert_eq!(
            hash_a, hash_b,
            "identical content must hash the same and dedup"
        );
        assert_ne!(hash_a, hash_c);
        assert!(store.contains(&hash_a));
        assert!(store.blob_path(&hash_a).exists());
    }

    #[test]
    fn streams_content_spanning_multiple_buffer_chunks() {
        // 3.5x the copy buffer size, so put_file's read loop must run
        // several iterations — proves the streaming tee (hash + write per
        // chunk) reassembles identical content to a direct in-memory hash,
        // not just for single-chunk toy inputs.
        let content: Vec<u8> = (0..COPY_BUFFER_SIZE * 7 / 2)
            .map(|i| (i % 256) as u8)
            .collect();
        let expected_hash = blake3::hash(&content).to_hex().to_string();

        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let file = write_temp_file(src_dir.path(), "big.bin", &content);

        let hash = store.put_file(&file).unwrap();

        assert_eq!(hash, expected_hash);
        let stored = fs::read(store.blob_path(&hash)).unwrap();
        assert_eq!(stored, content);
    }

    #[test]
    fn reimporting_identical_content_leaves_no_stray_temp_files() {
        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let file = write_temp_file(src_dir.path(), "dup.txt", b"dedup me");

        store.put_file(&file).unwrap();
        store.put_file(&file).unwrap();

        // Only the two-level blob dir (e.g. "ab") should exist directly
        // under the store root — no leftover ".tmp*" siblings from the
        // discarded second temp file.
        let entries: Vec<_> = fs::read_dir(store_dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "expected only the sharded blob dir, found: {entries:?}"
        );
    }

    /// A deterministic pseudo-random body, several buffers long, with a tail
    /// that is not a whole buffer.
    fn big_body() -> Vec<u8> {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        (0..(5 * 1024 * 1024 + 123))
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn hash_file_is_deterministic_and_matches_what_the_store_names_the_blob() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let a = write_temp_file(dir.path(), "a.bin", b"same content");
        let b = write_temp_file(dir.path(), "b.bin", b"same content");
        let c = write_temp_file(dir.path(), "c.bin", b"other content");
        let empty = write_temp_file(dir.path(), "empty.bin", b"");

        let hash = hash_file(&a).unwrap();
        assert_eq!(hash, hash_file(&a).unwrap(), "same file, same hash");
        assert_eq!(hash, hash_file(&b).unwrap(), "same bytes, same hash");
        assert_ne!(hash, hash_file(&c).unwrap());
        assert_eq!(
            hash,
            store.put_file(&a).unwrap(),
            "same value as the store's"
        );
        assert_eq!(
            hash_file(&empty).unwrap(),
            blake3::hash(b"").to_hex().to_string()
        );
        assert!(hash_file(&dir.path().join("missing.bin")).is_err());
    }

    #[test]
    fn hash_file_streams_a_multi_megabyte_file_to_the_same_hash_as_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let body = big_body();
        let file = write_temp_file(dir.path(), "big.bin", &body);

        assert_eq!(
            hash_file(&file).unwrap(),
            blake3::hash(&body).to_hex().to_string()
        );

        // One flipped byte in the last buffer changes the hash.
        let mut other = body.clone();
        *other.last_mut().unwrap() ^= 1;
        let changed = write_temp_file(dir.path(), "big2.bin", &other);
        assert_ne!(hash_file(&file).unwrap(), hash_file(&changed).unwrap());
    }
}
