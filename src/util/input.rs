//! Data given to a process, either held in memory or stored in a file.

use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};
use std::ffi::c_void;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::ptr::NonNull;

// enough to keep syscalls rare, small enough to be negligible per running evaluation
const CHUNK_SIZE: usize = 128 << 10;

#[derive(Clone, Copy)]
pub enum InputPart<'a> {
    Bytes(&'a [u8]),
    File(&'a File),
}

impl InputPart<'_> {
    pub fn len(&self) -> io::Result<u64> {
        match self {
            InputPart::Bytes(bytes) => Ok(bytes.len() as u64),
            InputPart::File(file) => Ok(file.metadata()?.len()),
        }
    }

    // passes the content on in pieces, files are never loaded into memory as a whole
    pub fn for_each_chunk<E: From<io::Error>>(
        &self,
        mut consume: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let file = match self {
            InputPart::Bytes(bytes) => return consume(bytes),
            InputPart::File(file) => file,
        };

        let mut buffer = vec![0u8; CHUNK_SIZE];
        let mut offset = 0;

        loop {
            // doesn't move the file's offset, so the same file can be read from multiple threads
            match file.read_at(&mut buffer, offset) {
                Ok(0) => return Ok(()),
                Ok(read) => {
                    consume(&buffer[..read])?;
                    offset += read as u64;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
}

/// Opens the file again, read-only and with its own offset.
/// Works even if the file has been removed from its directory in the meantime.
pub fn reopen(file: &File) -> io::Result<File> {
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Holds a file in the page cache until dropped.
///
/// A process that reads a file from disk itself spends more CPU time, and has the pages counted
///  towards its own memory usage. Neither happens if the evaluator is the one that loaded them.
///
/// Reading the file once isn't enough: any process that has it open can drop it from the page
///  cache (`posix_fadvise`), also for everyone else. Pages that are mapped somewhere are kept.
pub struct PageCachePin {
    address: NonNull<c_void>,
    size: NonZeroUsize,
}

// the mapping is never accessed, and can be removed from any thread
unsafe impl Send for PageCachePin {}

impl PageCachePin {
    pub fn new(file: &File) -> io::Result<Self> {
        let size = NonZeroUsize::new(file.metadata()?.len() as usize)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "file is empty"))?;

        // much faster than letting the mapping load the file page by page
        InputPart::File(file).for_each_chunk(|_| Ok::<_, io::Error>(()))?;

        // SAFETY: a new mapping at an address picked by the kernel, its content is never read
        let address = unsafe {
            mmap(
                None,
                size,
                ProtFlags::PROT_READ,
                MapFlags::MAP_SHARED | MapFlags::MAP_POPULATE,
                file,
                0,
            )
        }?;

        Ok(Self { address, size })
    }
}

impl Drop for PageCachePin {
    fn drop(&mut self) {
        // SAFETY: created by `new` with the same size, and there are no references into it
        let _ = unsafe { munmap(self.address, self.size.get()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::temp_file::TempFile;
    use std::fs;
    use std::io::Read;

    #[test]
    fn files_are_passed_on_completely_and_can_be_read_repeatedly() {
        let content: Vec<u8> = (0..CHUNK_SIZE * 3 + 17)
            .map(|it| (it % 251) as u8)
            .collect();
        let temp = TempFile::new_in(&std::env::temp_dir());
        fs::write(temp.path(), &content).unwrap();
        let file = File::open(temp.path()).unwrap();

        // the open file has to stay usable after it is evicted from the cache
        fs::remove_file(temp.path()).unwrap();

        let _pin = PageCachePin::new(&file).unwrap();

        for _ in 0..2 {
            let mut collected = Vec::new();
            InputPart::File(&file)
                .for_each_chunk(|chunk| {
                    collected.extend_from_slice(chunk);
                    Ok::<_, io::Error>(())
                })
                .unwrap();
            assert!(collected == content);

            let mut reopened = Vec::new();
            reopen(&file).unwrap().read_to_end(&mut reopened).unwrap();
            assert!(reopened == content);
        }

        assert_eq!(InputPart::File(&file).len().unwrap(), content.len() as u64);
    }
}
