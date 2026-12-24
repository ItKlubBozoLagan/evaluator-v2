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

// must be a single write, because the kernel starts a new page for data that doesn't fit in the
//  rest of the last one: with several writes the pipe can be full before it holds that many bytes,
//  and the next write waits for a reader that hasn't been started yet
fn write_at_once(fd: BorrowedFd, parts: &[InputPart], size: usize) -> Result<(), SafeFdWriteError> {
    if let [InputPart::Bytes(_)] = parts {
        return write_all(fd, parts);
    }

    let mut buffer = Vec::with_capacity(size);
    for part in parts {
        part.for_each_chunk(|chunk| {
            buffer.extend_from_slice(chunk);
            Ok::<_, SafeFdWriteError>(())
        })?;
    }

    write_all(fd, &[InputPart::Bytes(&buffer)])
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
        write_at_once(fd, parts, input_size)?;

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
        write_at_once(fd, parts, input_size)?;

        return Ok(true);
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::fcntl::OFlag;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::AsFd;

    #[test]
    fn input_in_many_parts_never_waits_for_a_reader() {
        let separator = [b'-'; 43];
        let input = vec![b'i'; 30_000];

        // around these sizes the pages left partially filled by separate writes don't fit anymore
        for output_size in 28_000..35_300 {
            let output = vec![b'o'; output_size];
            let parts = [
                &separator[..],
                &input,
                b"\n",
                &separator,
                b"0123456789",
                b"\n",
                &separator,
                &output,
                b"\n",
                &separator,
            ];

            // a write that would have to wait fails instead
            let (rx, tx) = nix::unistd::pipe2(OFlag::O_NONBLOCK).unwrap();
            assert!(try_write_to_pipe(tx.as_fd(), &parts.map(InputPart::Bytes)).unwrap());
            drop(tx);

            let mut received = Vec::new();
            File::from(rx).read_to_end(&mut received).unwrap();
            assert!(received == parts.concat(), "output of {output_size} bytes");
        }
    }
}
