//! On-disk cache of compilation results.
//!
//! Layout of the cache directory:
//!  - `<key>/` a complete entry with `status`, `stderr` and, for successful compilations, `bin`
//!  - `.tmp-*` entries being written or removed, and binaries in use by evaluations
//!
//! See [`crate::util::disk_cache`] for how entries are written and evicted.

use crate::evaluate::compilation::{BINARY_NAME, CompilationError, CompilerOutput};
use crate::messages::EvaluationLanguage;
use crate::util;
use crate::util::disk_cache::{DiskCache, KeyLocks};
use crate::util::temp_file::{TempFile, temp_path_in};
use lazy_static::lazy_static;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;
use tracing::{debug, warn};

const STATUS_SUCCESS: &str = "success";
const STATUS_REJECTED: &str = "rejected";

lazy_static! {
    static ref KEY_LOCKS: KeyLocks = KeyLocks::default();
    static ref EVICTION_LOCK: Mutex<()> = Mutex::new(());
}

pub fn get_or_compile(
    cache: &DiskCache,
    code: &str,
    language: &EvaluationLanguage,
    compile: impl FnOnce(&Path) -> Result<CompilerOutput, CompilationError>,
) -> Result<CompilerOutput, CompilationError> {
    let Some(key) = cache_key(code, language) else {
        return compile(Path::new("/tmp"));
    };

    let key_lock = KEY_LOCKS.lock_for(key);
    let guard = key_lock.lock().unwrap_or_else(PoisonError::into_inner);

    let entry = cache.cache_dir.join(hex::encode(key));

    match read_entry(&entry, &cache.cache_dir) {
        Ok(Some(output)) => {
            debug!("compile cache hit");
            return Ok(output);
        }
        Ok(None) => {}
        Err(err) => {
            warn!("discarding compile cache entry {}: {err}", entry.display());
            cache.remove_entry(&entry);
        }
    }

    let output = compile(&cache.cache_dir)?;

    if let Err(err) = store_entry(&cache.cache_dir, &entry, &output) {
        warn!("failed to store compile cache entry: {err}");
    }

    drop(guard);

    if let Err(err) = cache.evict(&EVICTION_LOCK) {
        warn!("compile cache eviction failed: {err}");
    }

    Ok(output)
}

// None for languages without a compilation step
fn cache_key(code: &str, language: &EvaluationLanguage) -> Option<[u8; 32]> {
    let (compiler, args, _) = language.get_compiler_command(BINARY_NAME)?;

    Some(util::hash::sha256_parts(&[
        format!("{language:?}").as_bytes(),
        compiler.as_bytes(),
        args.join("\0").as_bytes(),
        code.as_bytes(),
    ]))
}

// the binary is hard-linked into a temporary file, so the entry can be evicted while in use
fn read_entry(entry: &Path, temp_dir: &Path) -> io::Result<Option<CompilerOutput>> {
    if !fs::exists(entry)? {
        return Ok(None);
    }

    let status = fs::read_to_string(entry.join("status"))?;
    let stderr = String::from_utf8_lossy(&fs::read(entry.join("stderr"))?).into_owned();

    let output = match status.as_str() {
        STATUS_SUCCESS => {
            let binary = TempFile::new_in(temp_dir);
            fs::hard_link(entry.join("bin"), binary.path())?;
            CompilerOutput::Success { binary, stderr }
        }
        STATUS_REJECTED => CompilerOutput::Rejected { stderr },
        other => return Err(io::Error::other(format!("unknown status: {other}"))),
    };

    // mark as recently used for eviction
    File::open(entry)?.set_modified(SystemTime::now())?;

    Ok(Some(output))
}

fn store_entry(cache_dir: &Path, entry: &Path, output: &CompilerOutput) -> io::Result<()> {
    let (status, stderr, binary) = match output {
        CompilerOutput::Success { binary, stderr } => (STATUS_SUCCESS, stderr, Some(binary)),
        CompilerOutput::Rejected { stderr } => (STATUS_REJECTED, stderr, None),
        CompilerOutput::Aborted { .. } => return Ok(()),
    };

    let staging = temp_path_in(cache_dir);

    let result =
        write_entry(&staging, status, stderr, binary).and_then(|()| fs::rename(&staging, entry));

    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }

    match result {
        // another evaluator stored the same entry first
        Err(err) if err.kind() == ErrorKind::DirectoryNotEmpty => Ok(()),
        result => result,
    }
}

fn write_entry(
    dir: &Path,
    status: &str,
    stderr: &str,
    binary: Option<&TempFile>,
) -> io::Result<()> {
    fs::create_dir(dir)?;

    if let Some(binary) = binary {
        fs::hard_link(binary.path(), dir.join("bin"))?;
        File::open(dir.join("bin"))?.sync_all()?;
    }

    write_synced(&dir.join("stderr"), stderr.as_bytes())?;
    write_synced(&dir.join("status"), status.as_bytes())
}

fn write_synced(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(data)?;
    file.sync_all()
}
