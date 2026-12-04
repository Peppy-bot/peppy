//! Output that no process reads.
//!
//! The daemon reads the stdout and stderr of each node that it starts through
//! pipes, and a terminal reads the output of a daemon that runs in it. When
//! that reader goes (a daemon that stops with no teardown, a terminal that
//! closes), each later write to the stream fails. The fmt layer of
//! `tracing-subscriber` reports a failed write with `eprintln!`, and
//! `eprintln!` panics when stderr has no reader either. Each log line then
//! panics the thread or the task that writes it, and a stop path that logs
//! before it acts never acts.
//!
//! This module points such a stream at `/dev/null`, so that each later write
//! succeeds and goes nowhere. [`discard_lost_output`] does it for the streams
//! that lost their reader at the time of the call: a stop path calls it before
//! it logs. On Linux, [`watch_for_lost_output`] does it at the time the reader
//! goes, so that no log line between the two panics.

/// Points each standard output stream (stdout, stderr) whose reader is gone at
/// `/dev/null`, so that each later write to it succeeds and goes nowhere. A
/// stream whose reader lives, and a stream that goes to a file, stay as they
/// are. Asks the kernel without waiting.
///
/// A stream that cannot be pointed at `/dev/null` stays as it is: no stream
/// is left to report the failure on.
pub fn discard_lost_output() {
    #[cfg(unix)]
    unix::discard_lost_output();
}

/// Starts a thread that waits until the reader of a standard output stream is
/// gone, and then points that stream at `/dev/null` (see
/// [`discard_lost_output`]). The thread ends when no stream is left to watch.
/// A second call starts no second thread.
///
/// Only Linux has this thread: there, `poll` with no requested events wakes
/// only when the reader of a pipe goes (`POLLERR`) or a terminal hangs up
/// (`POLLHUP`). On another system the stop paths still call
/// [`discard_lost_output`].
pub fn watch_for_lost_output() {
    #[cfg(target_os = "linux")]
    unix::watch_for_lost_output();
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::BorrowedFd;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    /// A standard stream that a process writes its output to.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum OutputStream {
        Stdout,
        Stderr,
    }

    impl OutputStream {
        const BOTH: [Self; 2] = [Self::Stdout, Self::Stderr];

        /// The descriptor of the stream.
        fn fd(self) -> BorrowedFd<'static> {
            match self {
                Self::Stdout => rustix::stdio::stdout(),
                Self::Stderr => rustix::stdio::stderr(),
            }
        }

        /// Points the stream at `/dev/null`.
        fn discard(self) -> io::Result<()> {
            let null = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
            match self {
                Self::Stdout => rustix::stdio::dup2_stdout(&null)?,
                Self::Stderr => rustix::stdio::dup2_stderr(&null)?,
            }
            Ok(())
        }
    }

    /// Whether `revents` says that the reader of the stream is gone: `POLLERR`
    /// for a pipe that has no reader, `POLLHUP` for a terminal that hung up.
    fn reader_is_gone(revents: PollFlags) -> bool {
        revents.intersects(PollFlags::ERR | PollFlags::HUP)
    }

    /// Whether the reader of `stream` is gone, asked without waiting. A failed
    /// `poll` says no: the stream stays as it is.
    fn has_lost_its_reader(stream: BorrowedFd<'_>) -> bool {
        let mut fds = [PollFd::from_borrowed_fd(stream, PollFlags::OUT)];
        loop {
            match poll(&mut fds, Some(&Timespec::default())) {
                Ok(_) => return reader_is_gone(fds[0].revents()),
                Err(rustix::io::Errno::INTR) => {}
                Err(_) => return false,
            }
        }
    }

    pub(super) fn discard_lost_output() {
        for stream in OutputStream::BOTH {
            if has_lost_its_reader(stream.fd()) {
                let _ = stream.discard();
            }
        }
    }

    /// What became of a watched stream when `poll` woke.
    #[cfg(target_os = "linux")]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WatchedStream {
        /// The stream has its reader: watch it on.
        Read,
        /// The reader of the stream is gone.
        Lost,
        /// The descriptor of the stream is not open: nothing is left to watch.
        Closed,
    }

    /// Waits until the reader of one of `streams` is gone or one of them is
    /// not open, and says what became of each. `poll` asks for no events, so
    /// it wakes only for `POLLERR`, `POLLHUP` and `POLLNVAL`.
    #[cfg(target_os = "linux")]
    fn wait_for_a_lost_reader(streams: &[BorrowedFd<'_>]) -> io::Result<Vec<WatchedStream>> {
        let mut fds: Vec<PollFd<'_>> = streams
            .iter()
            .map(|fd| PollFd::from_borrowed_fd(*fd, PollFlags::empty()))
            .collect();
        loop {
            match poll(&mut fds, None) {
                Ok(_) => break,
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(fds
            .iter()
            .map(|fd| {
                let revents = fd.revents();
                if revents.contains(PollFlags::NVAL) {
                    WatchedStream::Closed
                } else if reader_is_gone(revents) {
                    WatchedStream::Lost
                } else {
                    WatchedStream::Read
                }
            })
            .collect())
    }

    /// Watches stdout and stderr until neither is left to watch, and points
    /// each one whose reader goes at `/dev/null`. Ends at once if `poll`
    /// fails: the stop paths still call `discard_lost_output`.
    #[cfg(target_os = "linux")]
    fn discard_each_lost_output() {
        let mut watched = OutputStream::BOTH.to_vec();
        while !watched.is_empty() {
            let fds: Vec<BorrowedFd<'_>> = watched.iter().map(|stream| stream.fd()).collect();
            let Ok(states) = wait_for_a_lost_reader(&fds) else {
                return;
            };
            let mut states = states.into_iter();
            watched.retain(|stream| match states.next() {
                Some(WatchedStream::Read) => true,
                Some(WatchedStream::Lost) => {
                    let _ = stream.discard();
                    false
                }
                Some(WatchedStream::Closed) | None => false,
            });
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn watch_for_lost_output() {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let spawned = std::thread::Builder::new()
                .name("lost-output".to_owned())
                .spawn(discard_each_lost_output);
            if let Err(error) = spawned {
                tracing::warn!(
                    "The thread that discards the output that no process reads did not start: \
                     {error}"
                );
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use std::os::fd::AsFd;

        use super::*;

        #[test]
        fn a_pipe_whose_reader_lives_keeps_it() {
            let (_reader, writer) = io::pipe().expect("a pipe");
            assert!(!has_lost_its_reader(writer.as_fd()));
        }

        #[test]
        fn a_pipe_whose_reader_is_dropped_has_lost_it() {
            let (reader, writer) = io::pipe().expect("a pipe");
            drop(reader);
            wait_until_it_has_lost_its_reader(writer.as_fd());
        }

        /// Asks [`has_lost_its_reader`] until it says yes. A process that
        /// another test of this binary starts holds a copy of each descriptor
        /// of the test process from its fork to its `exec`, so the reader that
        /// a test drops can live a moment longer. The bound only fails a
        /// reader that never goes.
        fn wait_until_it_has_lost_its_reader(stream: BorrowedFd<'_>) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_mins(1);
            while !has_lost_its_reader(stream) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the reader of the stream never went"
                );
                std::thread::yield_now();
            }
        }

        #[test]
        fn a_file_keeps_its_reader() {
            let file = tempfile::tempfile().expect("a temporary file");
            assert!(!has_lost_its_reader(file.as_fd()));
        }

        /// The watch wakes for the pipe whose reader goes, and says that the
        /// other pipe still has its reader. Waits on a channel: the bound only
        /// fails a watch that never wakes.
        #[cfg(target_os = "linux")]
        #[test]
        fn the_watch_wakes_when_a_reader_goes() {
            let (_kept_reader, kept_writer) = io::pipe().expect("a pipe");
            let (lost_reader, lost_writer) = io::pipe().expect("a pipe");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let states = wait_for_a_lost_reader(&[kept_writer.as_fd(), lost_writer.as_fd()]);
                let _ = tx.send(states.expect("poll waits"));
            });
            drop(lost_reader);
            let states = rx
                .recv_timeout(std::time::Duration::from_mins(1))
                .expect("the watch wakes when the reader goes");
            assert_eq!(states, [WatchedStream::Read, WatchedStream::Lost]);
        }

        /// A terminal whose other end closes has hung up, and a process that
        /// writes to it has lost its reader. Neither end becomes the
        /// controlling terminal of the test process (`NOCTTY`), so the hangup
        /// sends it no SIGHUP. Both ends open with `CLOEXEC`, so a program
        /// that another test starts does not keep the other end open: only
        /// Linux opens the other end with `CLOEXEC` in one step.
        #[cfg(target_os = "linux")]
        #[test]
        fn a_terminal_that_hangs_up_has_lost_its_reader() {
            use rustix::fs::{Mode, OFlags};
            use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

            let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
                .expect("a terminal");
            grantpt(&controller).expect("the terminal is granted");
            unlockpt(&controller).expect("the terminal is unlocked");
            let path = ptsname(&controller, Vec::new()).expect("the terminal has a name");
            let terminal = rustix::fs::open(
                path.as_c_str(),
                OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .expect("the terminal opens");
            assert!(!has_lost_its_reader(terminal.as_fd()));

            drop(controller);
            wait_until_it_has_lost_its_reader(terminal.as_fd());
        }

        /// Set in the environment of the process that
        /// [`the_watch_points_each_stream_at_dev_null_when_its_reader_goes`]
        /// starts.
        #[cfg(target_os = "linux")]
        const WATCHED_PROCESS: &str = "PEPPYLIB_TEST_WATCHED_OUTPUT_PROCESS";
        /// The line that the watched process writes before its watch starts.
        #[cfg(target_os = "linux")]
        const WATCH_STARTS: &str = "the watch of the lost output starts";

        /// The watch points stdout and stderr at `/dev/null` when their reader
        /// goes, and then each write succeeds. The test runs the watch in a
        /// process of its own (this test binary again, with
        /// [`WATCHED_PROCESS`] set), whose stdout and stderr are one pipe. The
        /// test drops the reader of the pipe once the process writes
        /// [`WATCH_STARTS`]. The watch returns only when it has handled both
        /// streams, and `println!` and `eprintln!` after it panic on a stream
        /// that still has no reader. Waits on a channel: the bound only fails
        /// a process that never ends.
        #[cfg(target_os = "linux")]
        #[test]
        fn the_watch_points_each_stream_at_dev_null_when_its_reader_goes() {
            use std::io::BufRead as _;

            if std::env::var_os(WATCHED_PROCESS).is_some() {
                println!("{WATCH_STARTS}");
                discard_each_lost_output();
                println!("stdout goes to /dev/null");
                eprintln!("stderr goes to /dev/null");
                return;
            }

            let (reader, writer) = io::pipe().expect("a pipe for the output of the process");
            let mut process = std::process::Command::new(
                std::env::current_exe().expect("the path of this test binary"),
            )
            .args([
                "--exact",
                "lost_output::unix::tests::the_watch_points_each_stream_at_dev_null_when_its_reader_goes",
                "--nocapture",
            ])
            .env(WATCHED_PROCESS, "1")
            .stdin(std::process::Stdio::null())
            .stdout(writer.try_clone().expect("a second end to write the pipe"))
            .stderr(writer)
            .spawn()
            .expect("the watched process starts");

            let mut output = io::BufReader::new(reader);
            let mut read = String::new();
            while !read.contains(WATCH_STARTS) {
                let length = output.read_line(&mut read).expect("the output reads");
                assert!(
                    length > 0,
                    "the process ended before its watch started:\n{read}"
                );
            }
            drop(output);

            let (tx, rx) = std::sync::mpsc::channel();
            let pid = process.id();
            std::thread::spawn(move || {
                let _ = tx.send(process.wait().expect("the process can be waited on"));
            });
            let status = rx
                .recv_timeout(std::time::Duration::from_mins(1))
                .unwrap_or_else(|_| {
                    let _ = rustix::process::kill_process(
                        rustix::process::Pid::from_raw(pid.cast_signed()).expect("a pid"),
                        rustix::process::Signal::KILL,
                    );
                    panic!("the watched process still runs after the reader of its output went")
                });
            assert!(
                status.success(),
                "the watched process exits cleanly, got {status:?}"
            );
        }
    }
}
