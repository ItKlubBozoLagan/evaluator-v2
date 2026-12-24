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
use std::time::{Duration, Instant, UNIX_EPOCH};

// temporary files older than this are leftovers from a crashed evaluator
const STALE_TEMP_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug)]
pub struct DiskCache {
    pub cache_dir: PathBuf,
    max_size_bytes: u64,
    // held while entries are being evicted, contains when room was last made on a full disk
    eviction: Mutex<Option<Instant>>,
}

impl DiskCache {
    pub fn new(cache_dir: PathBuf, max_size_bytes: u64) -> Self {
        Self {
            cache_dir,
            max_size_bytes,
            eviction: Mutex::new(None),
        }
    }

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
    pub fn evict(&self) -> io::Result<()> {
        let _guard = match self.eviction.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(()),
        };

        self.shrink(|_| self.max_size_bytes)
    }

    /// Removes the less recently used half of the cache, for when the disk is full even though the
    ///  cache is within its size limit. Does nothing if that has already been done after `since`.
    pub fn make_room(&self, since: Instant) -> io::Result<()> {
        let mut last_made_room = self.eviction.lock().unwrap_or_else(PoisonError::into_inner);

        if last_made_room.is_some_and(|it| it > since) {
            return Ok(());
        }

        self.shrink(|size| size / 2)?;
        *last_made_room = Some(Instant::now());

        Ok(())
    }

    fn shrink(&self, size_limit: impl FnOnce(u64) -> u64) -> io::Result<()> {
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

        let size_limit = size_limit(total_size);

        for (_, size, path) in entries {
            if total_size <= size_limit {
                break;
            }

            self.remove_entry(&path);
            total_size -= size;
        }

        Ok(())
    }
}

/// One lock per key, so concurrent evaluations don't do the same work twice.
/// The value is shared by everyone who holds or waits for the lock at the same time.
#[derive(Default)]
pub struct KeyLocks<T>(Mutex<HashMap<[u8; 32], Weak<Mutex<T>>>>);

impl<T: Default> KeyLocks<T> {
    pub fn lock_for(&self, key: [u8; 32]) -> Arc<Mutex<T>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);

        locks.retain(|_, lock| lock.strong_count() > 0);

        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }

        let lock = Arc::new(Mutex::new(T::default()));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::general::random_bytes;
    use std::fs::File;
    use std::time::SystemTime;

    #[test]
    fn making_room_removes_the_least_recently_used_half_once() {
        let dir = std::env::temp_dir().join(format!("disk-cache-{}", random_bytes(8)));
        let cache = DiskCache::new(dir.clone(), 1 << 30);
        cache.create_dir().unwrap();

        for age in 0..10 {
            fs::write(dir.join(age.to_string()), [0; 100]).unwrap();
            let used_at = SystemTime::now() - Duration::from_secs(age * 60);
            File::open(dir.join(age.to_string()))
                .unwrap()
                .set_modified(used_at)
                .unwrap();
        }
        let names = || {
            let mut names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|it| it.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };

        cache.evict().unwrap();
        assert_eq!(names().len(), 10);

        // several downloads fail at the same time when the disk is full
        let failed_at = Instant::now();
        cache.make_room(failed_at).unwrap();
        cache.make_room(failed_at).unwrap();
        assert_eq!(names(), ["0", "1", "2", "3", "4"]);

        cache.make_room(Instant::now()).unwrap();
        assert_eq!(names(), ["0", "1"]);

        fs::remove_dir_all(&dir).unwrap();
    }
}
