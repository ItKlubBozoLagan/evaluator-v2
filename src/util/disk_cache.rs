//! Helpers shared by the on-disk caches.
//!
//! Every entry is a file or a directory placed directly in the cache directory, named by its key.
//! Entries are written under a temporary name and renamed into place, so an entry is either
//!  complete or absent, even when multiple evaluators share the directory.

use crate::util::temp_file::{TEMP_FILE_PREFIX, temp_path_in};
use std::collections::HashMap;
use std::fs::{self, DirBuilder, Metadata};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, TryLockError, Weak};
use std::time::{Duration, UNIX_EPOCH};

// temporary files older than this are leftovers from a crashed evaluator
const STALE_TEMP_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug)]
pub struct DiskCache {
    pub cache_dir: PathBuf,
    pub max_size_bytes: u64,
}

impl DiskCache {
    pub fn create_dir(&self) -> io::Result<()> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.cache_dir)
    }

    // renamed away first so readers never observe a partially removed entry
    pub fn remove_entry(&self, entry: &Path) {
        let trash = temp_path_in(&self.cache_dir);
        if fs::rename(entry, &trash).is_ok() {
            let _ = remove(&trash);
        }
    }

    // removes stale temporary files, then least recently used entries until the cache fits its size limit
    pub fn evict(&self, eviction_lock: &Mutex<()>) -> io::Result<()> {
        let _guard = match eviction_lock.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(()),
        };

        let mut entries = Vec::new();
        let mut total_size = 0;

        for dir_entry in fs::read_dir(&self.cache_dir)? {
            let dir_entry = dir_entry?;
            let path = dir_entry.path();

            // removed concurrently
            let Ok(metadata) = dir_entry.metadata() else {
                continue;
            };

            if dir_entry
                .file_name()
                .to_string_lossy()
                .starts_with(TEMP_FILE_PREFIX)
            {
                if is_stale(&metadata) {
                    let _ = remove(&path);
                }
                continue;
            }

            let size = entry_size(&path, &metadata).unwrap_or(0);
            total_size += size;
            entries.push((metadata.modified()?, size, path));
        }

        entries.sort_unstable();

        for (_, size, path) in entries {
            if total_size <= self.max_size_bytes {
                break;
            }

            self.remove_entry(&path);
            total_size -= size;
        }

        Ok(())
    }
}

/// One lock per key, so concurrent evaluations don't do the same work twice.
#[derive(Default)]
pub struct KeyLocks(Mutex<HashMap<[u8; 32], Weak<Mutex<()>>>>);

impl KeyLocks {
    pub fn lock_for(&self, key: [u8; 32]) -> Arc<Mutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);

        locks.retain(|_, lock| lock.strong_count() > 0);

        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }

        let lock = Arc::new(Mutex::new(()));
        locks.insert(key, Arc::downgrade(&lock));

        lock
    }
}

fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

// uses ctime because hard links share the mtime of the cached binary, while linking updates ctime
fn is_stale(metadata: &Metadata) -> bool {
    let changed = UNIX_EPOCH + Duration::from_secs(metadata.ctime().max(0) as u64);
    changed.elapsed().is_ok_and(|age| age > STALE_TEMP_AGE)
}

fn entry_size(entry: &Path, metadata: &Metadata) -> io::Result<u64> {
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }

    fs::read_dir(entry)?
        .map(|file| Ok(file?.metadata()?.len()))
        .sum()
}
