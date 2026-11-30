//! Output plumbing for the gateway: a shared frame sink, pumps that turn byte streams
//! into `Stdout`/`Stderr` frames, and redirection of the process's own stdout/stderr
//! file descriptors so handler `println!`s (and the children they spawn) become frames
//! instead of corrupting the protocol stream.
use crate::skatelet::protocol::{self, Response};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Largest chunk of output carried by one frame. Well below `protocol::MAX_FRAME`
/// even after JSON escaping.
const CHUNK: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

/// Where response frames go. Cloneable so pump threads can write concurrently;
/// each frame is written whole under the lock.
#[derive(Clone)]
pub(crate) struct FrameSink {
    out: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl FrameSink {
    pub(crate) fn new<W: Write + Send + 'static>(out: W) -> Self {
        FrameSink {
            out: Arc::new(Mutex::new(Box::new(out))),
        }
    }

    pub(crate) fn send(&self, response: &Response) -> io::Result<()> {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        protocol::write_frame(&mut *out, response)?;
        out.flush()
    }

    pub(crate) fn output(&self, stream: Stream, data: String) -> io::Result<()> {
        self.send(&match stream {
            Stream::Stdout => Response::Stdout { data },
            Stream::Stderr => Response::Stderr { data },
        })
    }
}

/// Copies `reader` into `stream` frames, a line (or at most `CHUNK` bytes) per frame,
/// until EOF or until the sink fails (the client went away). Returns the sink error,
/// if any.
pub(crate) fn pump<R: Read>(reader: R, stream: Stream, sink: &FrameSink) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut reader).take(CHUNK).read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Ok(());
        }
        sink.output(stream, String::from_utf8_lossy(&buf).into_owned())?;
    }
}

/// Spawns a thread running [`pump`]. A failed sink only ends the pump: dropping the
/// reader closes the pipe, so the writer sees EPIPE and stops.
pub(crate) fn spawn_pump<R: Read + Send + 'static>(
    reader: R,
    stream: Stream,
    sink: FrameSink,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let _ = pump(reader, stream, &sink);
    })
}

fn cvt(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    cvt(unsafe { libc::pipe(fds.as_mut_ptr()) })?;
    // SAFETY: pipe() just returned these as new open descriptors we own.
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // children must not inherit the read end
    cvt(unsafe { libc::fcntl(r.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    Ok((r, w))
}

/// Duplicates `fd` (close-on-exec) into a new owned descriptor.
pub(crate) fn dup(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: only borrowed for the duration of the dup.
    unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()
}

/// Points `target` at `src`'s open file.
pub(crate) fn dup2(src: &impl AsRawFd, target: RawFd) -> io::Result<()> {
    cvt(unsafe { libc::dup2(src.as_raw_fd(), target) }).map(|_| ())
}

/// While alive, `target` (eg fd 1) writes into a pipe whose contents are forwarded to
/// the sink as `stream` frames. Children spawned meanwhile inherit the pipe, so their
/// inherited output is captured too. [`FdCapture::finish`] restores the original
/// descriptor and waits for the pipe to drain.
pub(crate) struct FdCapture {
    target: RawFd,
    saved: Option<OwnedFd>,
    pump: Option<JoinHandle<()>>,
}

impl FdCapture {
    pub(crate) fn start(target: RawFd, stream: Stream, sink: FrameSink) -> io::Result<Self> {
        let saved = dup(target)?;
        let (r, w) = pipe()?;
        dup2(&w, target)?;
        drop(w);
        let pump = spawn_pump(File::from(r), stream, sink);
        Ok(FdCapture {
            target,
            saved: Some(saved),
            pump: Some(pump),
        })
    }

    pub(crate) fn finish(mut self) {
        self.restore();
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }

    fn restore(&mut self) {
        if let Some(saved) = self.saved.take() {
            // flush buffered Rust output while it still points at the pipe
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            let _ = dup2(&saved, self.target);
        }
    }
}

impl Drop for FdCapture {
    fn drop(&mut self) {
        // restore without waiting on the pump; finish() is the normal path
        self.restore();
    }
}

/// How handler output reaches the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capture {
    /// Redirect this process's fds 1 and 2 into frames (the real gateway).
    ProcessFds,
    /// Leave fds alone (unit tests, where the harness captures `println!`).
    #[cfg_attr(not(test), allow(dead_code))]
    None,
}

pub(crate) struct CaptureGuard {
    captures: Vec<FdCapture>,
}

impl CaptureGuard {
    pub(crate) fn finish(self) {
        for c in self.captures {
            c.finish();
        }
    }
}

impl Capture {
    pub(crate) fn start(self, sink: &FrameSink) -> io::Result<CaptureGuard> {
        let captures = match self {
            Capture::None => vec![],
            Capture::ProcessFds => {
                let _ = io::stdout().flush();
                let _ = io::stderr().flush();
                let out = FdCapture::start(libc::STDOUT_FILENO, Stream::Stdout, sink.clone())?;
                let err = FdCapture::start(libc::STDERR_FILENO, Stream::Stderr, sink.clone())?;
                vec![out, err]
            }
        };
        Ok(CaptureGuard { captures })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A `Write` whose bytes can be read back after the sink is done with it.
    #[derive(Clone, Default)]
    pub(crate) struct SharedBuf(pub Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SharedBuf {
        pub(crate) fn frames(&self) -> Vec<Response> {
            let bytes = self.0.lock().unwrap().clone();
            let mut r = &bytes[..];
            let mut frames = vec![];
            while !r.is_empty() {
                frames.push(protocol::read_frame(&mut r).unwrap());
            }
            frames
        }
    }

    #[test]
    fn pump_splits_lines_into_frames() {
        let buf = SharedBuf::default();
        let sink = FrameSink::new(buf.clone());
        pump(&b"one\ntwo\nthree"[..], Stream::Stderr, &sink).unwrap();
        assert_eq!(
            buf.frames(),
            vec![
                Response::Stderr {
                    data: "one\n".into()
                },
                Response::Stderr {
                    data: "two\n".into()
                },
                Response::Stderr {
                    data: "three".into()
                },
            ]
        );
    }

    #[test]
    fn fd_capture_turns_fd_writes_into_frames_and_restores() {
        // capture a private descriptor, not the test process's real stdout
        let devnull = File::options().write(true).open("/dev/null").unwrap();
        let fd = devnull.as_raw_fd();
        let buf = SharedBuf::default();
        let sink = FrameSink::new(buf.clone());

        let capture = FdCapture::start(fd, Stream::Stdout, sink).unwrap();
        // write through a second handle on the same fd number, like println! on fd 1
        let mut alias = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        alias.write_all(b"captured line\n").unwrap();
        capture.finish();
        alias.write_all(b"after restore\n").unwrap();

        assert_eq!(
            buf.frames(),
            vec![Response::Stdout {
                data: "captured line\n".into()
            }]
        );
    }
}
