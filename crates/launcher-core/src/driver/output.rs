//! Keep provider output in order through process exit. A tool or shell started
//! by the provider may inherit either pipe and outlive its parent indefinitely.
//! Wait for buffered data, not for unrelated processes to close descriptors.

#[cfg(unix)]
mod unix {
    use std::io::{self, PipeReader, PipeWriter, Read};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;

    pub(crate) struct Exit(Arc<PipeReader>);

    impl Exit {
        pub(crate) fn channel() -> io::Result<(Self, PipeWriter)> {
            let (reader, writer) = io::pipe()?;
            Ok((Self(Arc::new(reader)), writer))
        }

        pub(crate) fn watch<T: Read + AsRawFd>(&self, pipe: T) -> impl Read + use<T> {
            Output {
                pipe,
                exit: self.0.clone(),
                remaining: None,
            }
        }
    }

    struct Output<T> {
        pipe: T,
        exit: Arc<PipeReader>,
        remaining: Option<usize>,
    }

    impl<T: Read + AsRawFd> Read for Output<T> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            if self.remaining.is_none() {
                let fd = self.pipe.as_raw_fd();
                let mut fds = [
                    libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: self.exit.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: both descriptors stay alive for this call. Each
                // output pipe has just one reader. The wake pipe is never read.
                if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                if fds[1].revents == 0 {
                    return self.pipe.read(buf);
                }
                // Child::wait completed. Snapshot the tail once, even if a
                // grandchild keeps writing, and allow normal backpressure
                // while the consumer processes those bytes.
                let mut pending: libc::c_int = 0;
                // SAFETY: FIONREAD on the live pipe writes one int.
                if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut pending) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                self.remaining = Some(pending.max(0) as usize);
            }
            let remaining = self.remaining.as_mut().unwrap();
            let n = buf.len().min(*remaining);
            if n == 0 {
                return Ok(0);
            }
            let read = self.pipe.read(&mut buf[..n])?;
            *remaining -= read;
            Ok(read)
        }
    }
}

#[cfg(unix)]
pub(crate) use unix::Exit;

#[cfg(not(unix))]
pub(crate) struct Exit;

#[cfg(not(unix))]
impl Exit {
    pub(crate) fn channel() -> std::io::Result<(Self, Self)> {
        Ok((Self, Self))
    }

    pub(crate) fn watch<T>(&self, pipe: T) -> T {
        pipe
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{self, Read, Write};

    #[test]
    fn drain_keeps_buffered_bytes_but_does_not_follow_new_output() -> io::Result<()> {
        let (output, exit) = super::Exit::channel()?;
        let (pipe, mut writer) = io::pipe()?;
        let mut reader = output.watch(pipe);
        writer.write_all(b"tail")?;
        drop(exit);
        let mut first = [0; 1];
        reader.read_exact(&mut first)?;
        assert_eq!(&first, b"t");
        writer.write_all(b"late")?;
        drop(writer);
        let mut rest = String::new();
        reader.read_to_string(&mut rest)?;
        assert_eq!(rest, "ail");
        Ok(())
    }
}
