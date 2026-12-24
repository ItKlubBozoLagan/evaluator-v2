use crate::environment::Environment;
use crate::util::input::InputPart;
use std::cmp::min;
use std::os::fd::{AsRawFd, BorrowedFd};
use thiserror::Error;
use tracing::debug;

#[derive(Error, Debug)]
pub enum SafeFdWriteError {
    #[error("syscall error: {0}")]
    NixError(#[from] nix::Error),

    #[error("failed to read input: {0}")]
    IOError(#[from] std::io::Error),
}

// writes every part in order, retrying on partial writes and EINTR
pub fn write_all(fd: BorrowedFd, parts: &[InputPart]) -> Result<(), SafeFdWriteError> {
    for part in parts {
        part.for_each_chunk(|mut chunk| {
            while !chunk.is_empty() {
                match nix::unistd::write(fd, chunk) {
                    Ok(written) => chunk = &chunk[written..],
                    Err(nix::errno::Errno::EINTR) => {}
                    Err(err) => return Err(SafeFdWriteError::from(err)),
                }
            }

            Ok(())
        })?;
    }

    Ok(())
}

// writes all parts into the (empty) pipe if it can be made big enough to hold them,
//  so the write never has to wait for a reader
// returns false without writing anything if the input is too large,
//  in which case the caller has to feed it some other way
//  (the pipe is still enlarged to pipe_max_size, so a background writer has fewer wakeups)
pub fn try_write_to_pipe(fd: BorrowedFd, parts: &[InputPart]) -> Result<bool, SafeFdWriteError> {
    let current_pipe_buf_size =
        nix::fcntl::fcntl(fd.as_raw_fd(), nix::fcntl::FcntlArg::F_GETPIPE_SZ)?;

    let mut input_size = 0;
    for part in parts {
        input_size += part.len()? as usize;
    }

    if input_size < (current_pipe_buf_size as usize) {
        write_all(fd, parts)?;

        return Ok(true);
    }

    let needed_pipe_buf = min(
        input_size + 1,
        Environment::get().system_environment.pipe_max_size,
    );

    nix::fcntl::fcntl(
        fd.as_raw_fd(),
        nix::fcntl::FcntlArg::F_SETPIPE_SZ(needed_pipe_buf as i32),
    )?;
    debug!("increasing pipe buffer size to {}", needed_pipe_buf);

    if input_size < needed_pipe_buf {
        write_all(fd, parts)?;

        return Ok(true);
    }

    Ok(false)
}
