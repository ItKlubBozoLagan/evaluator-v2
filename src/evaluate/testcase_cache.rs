//! On-disk cache of testcase files that were sent as links instead of inline.
//!
//! Files are identified by `cache_key`, never by `url`: a signed url is different every time.
//! See [`crate::util::disk_cache`] for how entries are written and evicted.
//!
//! The cache holds expected outputs, so its directory must never be visible inside a sandbox.

use crate::environment::Environment;
use crate::messages::RemoteFile;
use crate::util;
use crate::util::disk_cache::{DiskCache, KeyLocks};
use crate::util::temp_file::TempFile;
use lazy_static::lazy_static;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use thiserror::Error;
use tracing::{debug, warn};
use ureq::Agent;

// most files are small, so nearly all of the time is spent waiting for the storage to respond
const PREFETCH_THREADS: usize = 8;

// an evaluation occupies its sandboxes while it waits for a file, so every wait has a limit
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(not(test))]
const BODY_TIMEOUT: Duration = Duration::from_secs(300);
#[cfg(test)]
const BODY_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(not(test))]
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(3)];
#[cfg(test)]
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(10); 2];

// a download that has been failing for longer isn't tried again
#[cfg(not(test))]
const RETRY_WINDOW: Duration = Duration::from_secs(60);
#[cfg(test)]
const RETRY_WINDOW: Duration = Duration::from_secs(1);

type LastFailure = Option<(Instant, FetchError)>;

lazy_static! {
    static ref KEY_LOCKS: KeyLocks<LastFailure> = KeyLocks::default();
    static ref HTTP: Agent = Agent::config_builder()
        .max_idle_connections(PREFETCH_THREADS * 2)
        .max_idle_connections_per_host(PREFETCH_THREADS * 2)
        // no timeout_resolve: ureq would start a thread for every request, and panic if it can't.
        //  The system resolver has its own limits
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_recv_response(Some(RESPONSE_TIMEOUT))
        .timeout_per_read(Some(RESPONSE_TIMEOUT))
        .timeout_recv_body(Some(BODY_TIMEOUT))
        .build()
        .into();
}

// messages end up in logs and results, so none of them may contain the (signed) url
#[derive(Error, Debug, Clone)]
pub enum FetchError {
    #[error("IO error: {0}")]
    Io(Arc<io::Error>),

    #[error("the storage answered with status {0}")]
    Status(u16),

    #[error("invalid url")]
    InvalidUrl,

    #[error("request failed: {0}")]
    Request(String),

    #[error("got {got} bytes out of {expected}")]
    Incomplete { got: u64, expected: u64 },

    #[error("the storage didn't say how long the file is")]
    UnknownLength,

    #[error("the content doesn't match its hash")]
    HashMismatch,
}

impl FetchError {
    // whether it could work at another time, or for another file
    fn is_temporary(&self) -> bool {
        match self {
            FetchError::Status(status) => matches!(status, 408 | 429 | 500..),
            FetchError::InvalidUrl | FetchError::UnknownLength => false,
            _ => true,
        }
    }

    // whether downloading other files is likely to fail as well
    fn affects_other_files(&self) -> bool {
        self.is_temporary() && !matches!(self, FetchError::HashMismatch)
    }

    fn is_disk_full(&self) -> bool {
        matches!(self, FetchError::Io(err) if err.kind() == ErrorKind::StorageFull)
    }
}

impl From<io::Error> for FetchError {
    fn from(err: io::Error) -> Self {
        FetchError::Io(Arc::new(err))
    }
}

impl From<ureq::Error> for FetchError {
    fn from(err: ureq::Error) -> Self {
        match err {
            ureq::Error::StatusCode(status) => FetchError::Status(status),
            ureq::Error::BadUri(_) | ureq::Error::Http(_) => FetchError::InvalidUrl,
            ureq::Error::Io(_)
            | ureq::Error::Timeout(_)
            | ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Rustls(_)
            | ureq::Error::TooManyRedirects
            | ureq::Error::LargeResponseHeader(..) => FetchError::Request(err.to_string()),
            // others can quote parts of the response, such as the address of a redirect
            _ => FetchError::Request("invalid response".to_string()),
        }
    }
}

/// The testcase files of one evaluation.
///
/// Missing files are downloaded in the background, in the given order, until this is dropped.
/// Failures are ignored there, [`Downloads::open`] tries again and reports them.
pub struct Downloads {
    cache: &'static DiskCache,
    stopped: Arc<AtomicBool>,
    storage_failure: OnceLock<FetchError>,
}

impl Downloads {
    pub fn start(files: Vec<RemoteFile>) -> Self {
        Self::start_in(&Environment::get().testcase_cache, files)
    }

    fn start_in(cache: &'static DiskCache, files: Vec<RemoteFile>) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));

        let missing: Vec<RemoteFile> = files
            .into_iter()
            .filter(|file| !entry_path(cache, cache_key(file)).exists())
            .collect();

        let threads = missing.len().min(PREFETCH_THREADS);
        let missing = Arc::new(missing);
        let next = Arc::new(AtomicUsize::new(0));

        for _ in 0..threads {
            let (stopped, missing, next) = (stopped.clone(), missing.clone(), next.clone());

            let spawned = thread::Builder::new().spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    let Some(file) = missing.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };

                    prefetch(cache, file, &stopped);
                }
            });

            // not required, files are also downloaded when they are needed
            if let Err(err) = spawned {
                warn!("failed to start a download thread: {err}");
                break;
            }
        }

        Self {
            cache,
            stopped,
            storage_failure: OnceLock::new(),
        }
    }

    /// Returns the file, downloading it first if it isn't cached.
    /// The returned file stays readable even if it is evicted while in use.
    ///
    /// If the storage doesn't work, only the first missing file is waited for. An evaluation can
    ///  have hundreds of files, and would occupy its sandboxes while each of them times out.
    pub fn open(&self, remote: &RemoteFile) -> Result<File, FetchError> {
        if let Some(failure) = self.storage_failure.get() {
            let entry = entry_path(self.cache, cache_key(remote));

            return open_entry(&entry)?.ok_or_else(|| failure.clone());
        }

        open_or_download(self.cache, remote, &self.stopped).inspect_err(|err| {
            if err.affects_other_files() {
                let _ = self.storage_failure.set(err.clone());
                self.stopped.store(true, Ordering::Relaxed);
            }
        })
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

fn open_or_download(
    cache: &DiskCache,
    remote: &RemoteFile,
    stopped: &AtomicBool,
) -> Result<File, FetchError> {
    let started = Instant::now();
    let key = cache_key(remote);

    let key_lock = KEY_LOCKS.lock_for(key);
    let last_failure = key_lock.lock().unwrap_or_else(PoisonError::into_inner);

    // failed while this thread was waiting for it,
    //  if everyone who waited tried again one by one, the last one would wait for all of them
    if let Some((failed_at, err)) = &*last_failure {
        if *failed_at > started {
            return Err(err.clone());
        }
    }

    open_or_download_locked(
        cache,
        remote,
        &entry_path(cache, key),
        last_failure,
        stopped,
    )
}

fn prefetch(cache: &DiskCache, remote: &RemoteFile, stopped: &AtomicBool) {
    let key = cache_key(remote);
    let key_lock = KEY_LOCKS.lock_for(key);

    // otherwise it is already being downloaded
    if let Ok(last_failure) = key_lock.try_lock() {
        let entry = entry_path(cache, key);
        let _ = open_or_download_locked(cache, remote, &entry, last_failure, stopped);
    }
}

fn open_or_download_locked(
    cache: &DiskCache,
    remote: &RemoteFile,
    entry: &Path,
    mut last_failure: MutexGuard<LastFailure>,
    stopped: &AtomicBool,
) -> Result<File, FetchError> {
    if let Some(file) = open_entry(entry)? {
        debug!("testcase cache hit");
        return Ok(file);
    }

    let file = download_with_retries(cache, remote, entry, stopped).inspect_err(|err| {
        warn!("failed to download {}: {err}", remote.cache_key);

        // others may have a link that works if this one was rejected,
        //  and expect more attempts than were made if this evaluation has ended in the meantime
        if err.is_temporary() && !stopped.load(Ordering::Relaxed) {
            *last_failure = Some((Instant::now(), err.clone()));
        }
    })?;

    drop(last_failure);

    if let Err(err) = cache.evict() {
        warn!("testcase cache eviction failed: {err}");
    }

    Ok(file)
}

// the hash is a part of the key, so an entry found under it has been checked against that hash
fn cache_key(remote: &RemoteFile) -> [u8; 32] {
    util::hash::sha256_parts(&[
        remote.cache_key.as_bytes(),
        remote.sha256.as_deref().unwrap_or_default().as_bytes(),
    ])
}

fn entry_path(cache: &DiskCache, key: [u8; 32]) -> PathBuf {
    cache.cache_dir.join(hex::encode(key))
}

fn open_entry(entry: &Path) -> io::Result<Option<File>> {
    let file = match File::open(entry) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };

    // mark as recently used for eviction
    file.set_modified(SystemTime::now())?;

    Ok(Some(file))
}

fn download_with_retries(
    cache: &DiskCache,
    remote: &RemoteFile,
    entry: &Path,
    stopped: &AtomicBool,
) -> Result<File, FetchError> {
    let started = Instant::now();
    let mut delays = RETRY_DELAYS.iter();

    loop {
        let attempt_started = Instant::now();

        let err = match download(cache, remote, entry) {
            Ok(file) => return Ok(file),
            Err(err) => err,
        };

        let can_retry = err.is_temporary()
            && started.elapsed() < RETRY_WINDOW
            && !stopped.load(Ordering::Relaxed);

        let Some(delay) = delays.next().filter(|_| can_retry) else {
            return Err(err);
        };

        warn!("retrying download of {}: {err}", remote.cache_key);

        if err.is_disk_full() {
            cache.make_room(attempt_started)?;
        } else {
            thread::sleep(*delay);
        }
    }
}

fn download(cache: &DiskCache, remote: &RemoteFile, entry: &Path) -> Result<File, FetchError> {
    let mut response = HTTP.get(&remote.url).call()?;

    // the others don't come with the whole file
    if response.status() != 200 {
        return Err(FetchError::Status(response.status().as_u16()));
    }

    // from the header, because the length of an empty body isn't available otherwise
    let expected_size = response
        .headers()
        .get("content-length")
        .and_then(|it| it.to_str().ok()?.parse::<u64>().ok());
    let is_chunked = response
        .headers()
        .get_all("transfer-encoding")
        .iter()
        .any(|it| it.as_bytes().eq_ignore_ascii_case(b"chunked"));

    // there would be no way to notice that a part of the file is missing
    if expected_size.is_none() && !is_chunked && remote.sha256.is_none() {
        return Err(FetchError::UnknownLength);
    }

    let mut body = response.body_mut().as_reader();

    // removed on drop if anything fails before the rename
    let temp = TempFile::new_in(&cache.cache_dir);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp.path())?;

    let mut hasher = Sha256::new();
    let mut size = 0;
    let mut buffer = vec![0u8; 128 << 10];

    loop {
        let read = match body.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(ureq::Error::from(err).into()),
        };

        file.write_all(&buffer[..read])?;
        size += read as u64;

        if remote.sha256.is_some() {
            hasher.update(&buffer[..read]);
        }
    }

    if let Some(expected) = expected_size.filter(|expected| *expected != size) {
        return Err(FetchError::Incomplete {
            got: size,
            expected,
        });
    }

    if let Some(sha256) = &remote.sha256 {
        if !hex::encode(hasher.finalize()).eq_ignore_ascii_case(sha256) {
            return Err(FetchError::HashMismatch);
        }
    }

    // a program can open its own stdin again (/dev/stdin), which checks these permissions,
    //  the directory itself is only accessible to the evaluator
    file.set_permissions(Permissions::from_mode(0o644))?;
    file.sync_all()?;

    let file = File::open(temp.path())?;
    fs::rename(temp.path(), entry)?;

    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::general::random_bytes;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Mutex;

    type Responses = Vec<(&'static str, u16, Vec<u8>, usize)>;

    /// Serves `(path, status, body, announced body size)` one response per request, in order for each path.
    /// The last response of a path is repeated.
    struct Server {
        address: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        fn start(responses: Responses) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::<String>::new()));
            let responses = Arc::new(responses);

            let seen = requests.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let (seen, responses) = (seen.clone(), responses.clone());
                    thread::spawn(move || {
                        let mut stream = stream.unwrap();
                        let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                        let request = lines.next().unwrap().unwrap();
                        while !lines.next().unwrap().unwrap().is_empty() {}

                        let path = request.split([' ', '?']).nth(1).unwrap().to_string();
                        let nth = {
                            let mut seen = seen.lock().unwrap();
                            seen.push(path.clone());
                            seen.iter().filter(|it| **it == path).count()
                        };

                        // long enough for concurrent requests to overlap
                        thread::sleep(Duration::from_millis(20));

                        let matching: Vec<_> = responses.iter().filter(|it| it.0 == path).collect();
                        let (_, status, body, size) = matching[nth.min(matching.len()) - 1];
                        let mut response = format!(
                            "HTTP/1.1 {status} X\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                        )
                        .into_bytes();
                        response.extend_from_slice(body);
                        // in one piece, some HTTP clients mistake such a body for a part of the header
                        let _ = stream.write_all(&response);
                    });
                }
            });

            Self { address, requests }
        }

        fn file(&self, path: &str, signature: &str) -> RemoteFile {
            RemoteFile {
                url: format!("{}{path}?Signature={signature}", self.address),
                // failures are shared by key, and tests run at the same time
                cache_key: format!("{}{path}", self.address),
                sha256: None,
            }
        }

        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    fn ok(path: &'static str, body: &[u8]) -> (&'static str, u16, Vec<u8>, usize) {
        (path, 200, body.to_vec(), body.len())
    }

    // leaked because prefetching needs a cache that is never dropped
    fn new_cache(max_size_bytes: u64) -> &'static DiskCache {
        let cache = Box::leak(Box::new(DiskCache::new(
            std::env::temp_dir().join(format!("testcase-cache-{}", random_bytes(8))),
            max_size_bytes,
        )));
        cache.create_dir().unwrap();
        cache
    }

    fn open_in(cache: &DiskCache, remote: &RemoteFile) -> Result<File, FetchError> {
        open_or_download(cache, remote, &AtomicBool::new(false))
    }

    /// Answers every request with the same bytes, one piece after another.
    fn serve_raw(pieces: Vec<Vec<u8>>, delay: Duration) -> RemoteFile {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/a?Signature=secret",
            listener.local_addr().unwrap()
        );

        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                while !lines.next().unwrap().unwrap().is_empty() {}

                for piece in &pieces {
                    if stream.write_all(piece).is_err() {
                        break;
                    }
                    thread::sleep(delay);
                }
            }
        });

        RemoteFile {
            cache_key: url.clone(),
            url,
            sha256: None,
        }
    }

    fn read(mut file: File) -> Vec<u8> {
        let mut content = Vec::new();
        file.read_to_end(&mut content).unwrap();
        content
    }

    fn entry_names(cache: &DiskCache) -> Vec<String> {
        fs::read_dir(&cache.cache_dir)
            .unwrap()
            .map(|it| it.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn clean_up(cache: &DiskCache) {
        fs::remove_dir_all(&cache.cache_dir).unwrap();
    }

    #[test]
    fn a_file_is_downloaded_once_no_matter_how_its_url_is_signed() {
        let content = b"12\xff 3\r\n".repeat(100_000);
        let server = Server::start(vec![ok("/a", &content)]);
        let cache = new_cache(1 << 30);

        thread::scope(|scope| {
            for i in 0..12 {
                let file = server.file("/a", &format!("s{i}"));
                let content = &content;
                scope.spawn(move || assert!(read(open_in(cache, &file).unwrap()) == *content));
            }
        });

        assert_eq!(server.request_count(), 1);
        assert_eq!(entry_names(cache).len(), 1);
        clean_up(cache);
    }

    #[test]
    fn interrupted_downloads_and_server_errors_are_retried() {
        let server = Server::start(vec![
            ("/a", 200, b"12".to_vec(), 5),
            ("/a", 503, vec![], 0),
            ok("/a", b"12345"),
        ]);
        let cache = new_cache(1 << 30);

        assert_eq!(
            read(open_in(cache, &server.file("/a", "s")).unwrap()),
            b"12345"
        );
        assert_eq!(server.request_count(), 3);
        assert_eq!(entry_names(cache).len(), 1);
        clean_up(cache);
    }

    #[test]
    fn failed_downloads_leave_nothing_behind_and_dont_reveal_the_url() {
        let server = Server::start(vec![
            ("/denied", 403, b"expired".to_vec(), 7),
            ("/cut", 200, b"12".to_vec(), 5),
            ok("/changed", b"12345"),
        ]);
        let cache = new_cache(1 << 30);

        let denied = open_in(cache, &server.file("/denied", "secret")).unwrap_err();
        assert!(matches!(denied, FetchError::Status(403)));
        assert_eq!(server.request_count(), 1, "an expired link stays expired");

        let cut = open_in(cache, &server.file("/cut", "secret")).unwrap_err();

        let mut file = server.file("/changed", "secret");
        file.sha256 = Some("00".repeat(32));
        let changed = open_in(cache, &file).unwrap_err();
        assert!(matches!(changed, FetchError::HashMismatch));

        file.url = "http://exa mple/?Signature=secret".to_string();
        let invalid = open_in(cache, &file).unwrap_err();

        file.url = "http://127.0.0.1:1/?Signature=secret".to_string();
        let unreachable = open_in(cache, &file).unwrap_err();

        for err in [denied, cut, changed, invalid, unreachable] {
            assert!(!format!("{err} {err:?}").contains("secret"), "{err:?}");
        }

        assert!(entry_names(cache).is_empty());
        clean_up(cache);
    }

    #[test]
    fn a_matching_hash_is_accepted() {
        let server = Server::start(vec![ok("/a", b"12345")]);
        let cache = new_cache(1 << 30);

        let mut file = server.file("/a", "s");
        file.sha256 = Some(hex::encode_upper(Sha256::digest(b"12345")));

        assert_eq!(read(open_in(cache, &file).unwrap()), b"12345");
        clean_up(cache);
    }

    #[test]
    fn least_recently_used_files_are_evicted_and_stay_readable_while_open() {
        let server = Server::start(vec![
            ok("/a", &[b'a'; 400]),
            ok("/b", &[b'b'; 400]),
            ok("/c", &[b'c'; 400]),
        ]);
        let cache = new_cache(1000);
        let open = |path| {
            thread::sleep(Duration::from_millis(20));
            open_in(cache, &server.file(path, "s")).unwrap()
        };

        open("/a");
        let evicted = open("/b");
        open("/a");
        open("/c");

        assert_eq!(server.request_count(), 3);
        assert_eq!(entry_names(cache).len(), 2);
        assert_eq!(read(evicted), [b'b'; 400]);

        open("/a");
        assert_eq!(server.request_count(), 3, "the recently used file was kept");
        open("/b");
        assert_eq!(
            server.request_count(),
            4,
            "the evicted file was downloaded again"
        );
        clean_up(cache);
    }

    #[test]
    fn prefetching_downloads_missing_files_until_dropped() {
        let paths: Vec<&'static str> = (0..40)
            .map(|i| &*Box::leak(format!("/{i}").into_boxed_str()))
            .collect();
        let server = Server::start(paths.iter().map(|path| ok(path, b"1")).collect());
        let cache = new_cache(1 << 30);
        let files: Vec<_> = paths.iter().map(|path| server.file(path, "s")).collect();

        let downloads = Downloads::start_in(cache, files[..8].to_vec());
        while entry_names(cache)
            .iter()
            .filter(|it| !it.starts_with('.'))
            .count()
            < 8
        {
            thread::sleep(Duration::from_millis(5));
        }
        drop(downloads);

        drop(Downloads::start_in(cache, files.clone()));
        thread::sleep(Duration::from_millis(300));
        assert!(server.request_count() <= 8 + PREFETCH_THREADS);
        clean_up(cache);
    }

    #[test]
    fn failures_are_shared_with_everyone_who_waited_for_the_file() {
        let server = Server::start(vec![("/a", 503, vec![], 0)]);
        let cache = new_cache(1 << 30);
        let file = server.file("/a", "s");

        thread::scope(|scope| {
            for _ in 0..12 {
                scope.spawn(|| {
                    let downloads = Downloads::start_in(cache, vec![file.clone()]);
                    let err = downloads.open(&file).unwrap_err();
                    assert!(matches!(err, FetchError::Status(503)));
                });
            }
        });

        // 3 attempts, and possibly some more by threads that started too late
        assert!(server.request_count() <= 9, "{}", server.request_count());
        clean_up(cache);
    }

    #[test]
    fn an_evaluation_waits_for_broken_storage_only_once() {
        let server = Server::start(vec![
            ok("/cached", b"1"),
            ("/missing", 404, vec![], 0),
            ("/a", 503, vec![], 0),
            ok("/b", b"2"),
        ]);
        let cache = new_cache(1 << 30);
        let downloads = Downloads::start_in(cache, vec![]);

        downloads.open(&server.file("/cached", "s")).unwrap();
        downloads.open(&server.file("/missing", "s")).unwrap_err();
        assert_eq!(server.request_count(), 2);

        for path in ["/a", "/b", "/a"] {
            let err = downloads.open(&server.file(path, "s")).unwrap_err();
            assert!(matches!(err, FetchError::Status(503)));
        }
        assert_eq!(
            server.request_count(),
            5,
            "only the first one was tried, 3 times"
        );

        assert_eq!(
            read(downloads.open(&server.file("/cached", "s")).unwrap()),
            b"1"
        );

        // the next evaluation tries again
        let downloads = Downloads::start_in(cache, vec![]);
        assert_eq!(read(downloads.open(&server.file("/b", "s")).unwrap()), b"2");
        clean_up(cache);
    }

    #[test]
    fn a_rejected_link_doesnt_affect_evaluations_with_another_link() {
        let server = Server::start(vec![("/a", 403, vec![], 0), ok("/a", b"1")]);
        let cache = new_cache(1 << 30);

        thread::scope(|scope| {
            let expired = scope.spawn(|| open_in(cache, &server.file("/a", "expired")));
            while server.request_count() == 0 {
                thread::sleep(Duration::from_millis(1));
            }

            // has to wait for the other one, the server takes 20 ms to answer
            assert_eq!(
                read(open_in(cache, &server.file("/a", "valid")).unwrap()),
                b"1"
            );
            assert!(matches!(
                expired.join().unwrap(),
                Err(FetchError::Status(403))
            ));
        });
        clean_up(cache);
    }

    #[test]
    fn a_file_with_a_wrong_hash_doesnt_affect_other_files() {
        let server = Server::start(vec![ok("/a", b"1"), ok("/b", b"2")]);
        let cache = new_cache(1 << 30);
        let downloads = Downloads::start_in(cache, vec![]);

        let mut changed = server.file("/a", "s");
        changed.sha256 = Some("00".repeat(32));
        let err = downloads.open(&changed).unwrap_err();
        assert!(matches!(err, FetchError::HashMismatch));

        assert_eq!(read(downloads.open(&server.file("/b", "s")).unwrap()), b"2");
        clean_up(cache);
    }

    #[test]
    fn slow_downloads_are_cut_off() {
        let mut pieces = vec![b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n".to_vec()];
        pieces.extend(vec![b"1".to_vec(); 1000]);
        let file = serve_raw(pieces, Duration::from_millis(50));
        let cache = new_cache(1 << 30);

        let started = Instant::now();
        let err = open_in(cache, &file).unwrap_err();

        assert!(
            matches!(&err, FetchError::Request(err) if err.contains("timeout")),
            "{err:?}"
        );
        assert!(
            started.elapsed() < BODY_TIMEOUT * 2,
            "{:?}",
            started.elapsed()
        );
        assert!(entry_names(cache).is_empty());
        clean_up(cache);
    }

    #[test]
    fn only_complete_files_are_accepted() {
        let cache = new_cache(1 << 30);
        let open = |response: &str, sha256: Option<String>| {
            let mut file = serve_raw(vec![response.into()], Duration::ZERO);
            file.sha256 = sha256;
            open_in(cache, &file).map(read)
        };

        for response in [
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n12",
            "HTTP/1.1 204 No Content\r\n\r\n",
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\r\n12",
            "HTTP/1.1 304 Not Modified\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n12\r\n",
        ] {
            let result = open(response, None);
            assert!(result.is_err(), "{response:?} was accepted: {result:?}");
        }
        assert!(entry_names(cache).is_empty());

        let empty = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(open(empty, None).unwrap(), b"");

        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n12\r\n0\r\n\r\n";
        assert_eq!(open(chunked, None).unwrap(), b"12");

        let without_length = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n12";
        let sha256 = hex::encode(Sha256::digest(b"12"));
        assert_eq!(open(without_length, Some(sha256)).unwrap(), b"12");
        clean_up(cache);
    }

    #[test]
    fn addresses_of_redirects_are_not_revealed() {
        let cache = new_cache(1 << 30);

        for location in [
            "../../a?Signature=secret",
            "http://other host/a?Signature=secret",
            "http://127.0.0.1:1/a?Signature=secret",
            "ftp://127.0.0.1/a?Signature=secret",
        ] {
            let response =
                format!("HTTP/1.1 307 X\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
            let file = serve_raw(vec![response.into()], Duration::ZERO);
            let err = open_in(cache, &file).unwrap_err();
            assert!(!format!("{err} {err:?}").contains("secret"), "{err:?}");
        }
        clean_up(cache);
    }
}
