//! Real-binary end-to-end coverage of how the daemon process ends.
//!
//! Spawns the actual `peppy service serve` binary as a separate OS process. The
//! signal cases verify it shuts down cleanly on SIGINT (ctrl+C), SIGTERM
//! (systemd stop) and SIGHUP (a terminal that closes), also once the reader of
//! its output is gone, and that a daemon that `nohup` starts keeps SIGHUP
//! ignored; they run on the mock engine, which needs no router, and take a
//! fraction of a second. The honezd cases (Linux) boot the daemon on
//! honez: one verifies that its router listens on the loopback interface
//! alone; the other SIGKILLs it, and verifies the kernel ends its honezd and
//! the next daemon on the same port boots.
//!
//! These run in the default suite.
//!
//! The daemon-side teardown of node *processes* is covered without a separate
//! binary by `core-node`'s `teardown_all_instances` test, and the watchdog
//! timing by `peppylib`'s `daemon_watchdog` tests.

use crate::common::{
    DAEMON_BOOT, DaemonGuard, MessagingEngine, SERVE_INITIALIZED, daemon_command, poll_for,
    spawn_daemon, spawn_draining_output, wait_for_daemon, wait_for_exit,
};
use std::io::BufRead as _;
use std::path::Path;
use std::time::Duration;

fn run_shutdown_signal_case(signal: rustix::process::Signal) {
    let home = tempfile::tempdir().expect("temp home");
    let (mut guard, logs) = spawn_daemon(home.path(), MessagingEngine::Mock);

    // Wait until the serve loop is fully up before signaling.
    wait_for_daemon(
        &mut guard,
        &logs,
        DAEMON_BOOT,
        SERVE_INITIALIZED,
        |snapshot| snapshot.contains(SERVE_INITIALIZED).then_some(()),
    );

    let pid = rustix::process::Pid::from_child(&guard.0);
    rustix::process::kill_process(pid, signal)
        .unwrap_or_else(|e| panic!("kill({pid:?}, {signal:?}) failed: {e}"));

    let status = wait_for_exit(&mut guard.0, Duration::from_secs(30));
    assert!(
        status.success(),
        "daemon should exit cleanly after signal {signal:?}; got {status:?}. Logs:\n{}",
        logs.lock().unwrap()
    );
}

#[test]
fn serve_shuts_down_on_sigint() {
    run_shutdown_signal_case(rustix::process::Signal::INT);
}

#[test]
fn serve_shuts_down_on_sigterm() {
    run_shutdown_signal_case(rustix::process::Signal::TERM);
}

#[test]
fn serve_shuts_down_on_sighup() {
    run_shutdown_signal_case(rustix::process::Signal::HUP);
}

/// A daemon that `nohup` starts keeps SIGHUP ignored, so that it outlives its
/// terminal: once its serve loop is up, its mask of ignored signals in `/proc`
/// still holds SIGHUP. SIGTERM still stops it cleanly.
#[cfg(target_os = "linux")]
#[test]
fn serve_keeps_sighup_ignored_under_nohup() {
    let home = tempfile::tempdir().expect("temp home");
    let daemon = daemon_command(home.path(), MessagingEngine::Mock, &[]);
    let mut nohup = std::process::Command::new("nohup");
    nohup.arg(daemon.get_program()).args(daemon.get_args());
    for (name, value) in daemon.get_envs() {
        match value {
            Some(value) => nohup.env(name, value),
            None => nohup.env_remove(name),
        };
    }
    let (mut guard, logs) = spawn_draining_output(nohup);
    wait_for_daemon(
        &mut guard,
        &logs,
        DAEMON_BOOT,
        SERVE_INITIALIZED,
        |snapshot| snapshot.contains(SERVE_INITIALIZED).then_some(()),
    );

    let status = std::fs::read_to_string(format!("/proc/{}/status", guard.0.id()))
        .expect("the status of the daemon reads");
    let ignored = status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .map(|mask| u64::from_str_radix(mask.trim(), 16).expect("SigIgn is a hex mask"))
        .expect("the status names the ignored signals");
    let sighup = rustix::process::Signal::HUP.as_raw();
    assert_ne!(
        ignored & (1 << (sighup - 1)),
        0,
        "the daemon that nohup started keeps SIGHUP ignored. Logs:\n{}",
        logs.lock().unwrap()
    );

    let pid = rustix::process::Pid::from_child(&guard.0);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)
        .unwrap_or_else(|e| panic!("kill({pid:?}, SIGTERM) failed: {e}"));
    let exit = wait_for_exit(&mut guard.0, Duration::from_secs(30));
    assert!(
        exit.success(),
        "the daemon should exit cleanly after SIGTERM; got {exit:?}"
    );
}

/// A terminal that closes takes the reader of the daemon's output with it,
/// and sends SIGHUP. The daemon stops cleanly: no log line of its teardown
/// panics on the output that has no reader.
///
/// A process that another test forks holds a copy of the reader until its
/// `exec`, so the reader can live a moment after the drop. The test sends
/// SIGHUP once `/proc` shows that the daemon points its stdout and stderr at
/// `/dev/null`, which it does when the last copy of the reader is gone.
#[cfg(target_os = "linux")]
#[test]
fn serve_shuts_down_on_sighup_once_its_output_has_no_reader() {
    let home = tempfile::tempdir().expect("temp home");
    let (reader, writer) = std::io::pipe().expect("a pipe for the output of the daemon");
    let child = daemon_command(home.path(), MessagingEngine::Mock, &[])
        .stdout(writer.try_clone().expect("a second end to write the pipe"))
        .stderr(writer)
        .spawn()
        .expect("failed to spawn peppy service serve");
    let mut guard = DaemonGuard(child);

    // The reader reads on a thread of its own, so that the bound below fails
    // a daemon that never comes up instead of hanging the test. It comes back
    // once the serve loop is up.
    let (up_tx, up_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut output = std::io::BufReader::new(reader);
        let mut read = String::new();
        loop {
            let mut line = String::new();
            if output.read_line(&mut line).unwrap_or(0) == 0 {
                let _ = up_tx.send(Err(read));
                return;
            }
            read.push_str(&line);
            if line.contains(SERVE_INITIALIZED) {
                let _ = up_tx.send(Ok(output));
                return;
            }
        }
    });
    let output = up_rx
        .recv_timeout(DAEMON_BOOT)
        .expect("the serve loop comes up")
        .unwrap_or_else(|read| panic!("the daemon ended before its serve loop came up:\n{read}"));
    drop(output);
    let streams = [1, 2].map(|fd| format!("/proc/{}/fd/{fd}", guard.0.id()));
    poll_for(DAEMON_BOOT, "the output of the daemon at /dev/null", || {
        streams
            .iter()
            .all(|stream| {
                std::fs::read_link(stream).is_ok_and(|target| target == Path::new("/dev/null"))
            })
            .then_some(())
    });

    let pid = rustix::process::Pid::from_child(&guard.0);
    rustix::process::kill_process(pid, rustix::process::Signal::HUP)
        .unwrap_or_else(|e| panic!("kill({pid:?}, SIGHUP) failed: {e}"));

    let status = wait_for_exit(&mut guard.0, Duration::from_secs(30));
    assert!(
        status.success(),
        "the daemon should exit cleanly after SIGHUP with no reader of its output; got {status:?}"
    );
}

/// On Linux the kernel ends a daemon's honezd when the daemon dies, so a
/// daemon that boots next on the same port is not refused with "port already
/// in use".
#[cfg(target_os = "linux")]
mod honezd_dies_with_the_daemon {
    use crate::common::{
        Boot, MessagingEngine, PORT_ATTEMPTS, SERVE_INITIALIZED, free_port, poll_for, spawn_daemon,
        wait_for_boot,
    };
    use std::net::TcpListener;
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// How long a process change (a spawn, a death, a port release) gets to
    /// show in `/proc` and on the port.
    const PROCESS_CHANGE: Duration = Duration::from_secs(5);
    const ROUTER_STARTED: &str = "Honez router started";

    /// A process identified beyond pid reuse.
    #[derive(Clone, Copy)]
    struct Process {
        pid: u32,
        start_time: u64,
    }

    /// The fields of `/proc/<pid>/stat` this module reads.
    struct ProcStat {
        state: char,
        ppid: u32,
        start_time: u64,
    }

    /// `None` once the process is gone.
    fn proc_stat(pid: u32) -> Option<ProcStat> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name sits in parentheses and may contain spaces.
        let after_comm = &stat[stat.rfind(')')? + 1..];
        let mut fields = after_comm.split_whitespace();
        let state = fields.next()?.chars().next()?;
        let ppid = fields.next()?.parse().ok()?;
        // Field 22 of the whole line.
        let start_time = fields.nth(17)?.parse().ok()?;
        Some(ProcStat {
            state,
            ppid,
            start_time,
        })
    }

    /// The honezd that daemon `daemon_pid` runs on `port`.
    fn honezd_of(daemon_pid: u32, port: u16) -> Option<Process> {
        let config_file = format!("honezd_config_{port}.json5");
        std::fs::read_dir("/proc")
            .ok()?
            .flatten()
            .find_map(|entry| {
                let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
                let stat = proc_stat(pid)?;
                if stat.ppid != daemon_pid {
                    return None;
                }
                let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
                String::from_utf8_lossy(&cmdline)
                    .contains(&config_file)
                    .then_some(Process {
                        pid,
                        start_time: stat.start_time,
                    })
            })
    }

    /// Gone, a zombie awaiting its reaper, or a pid reused by another process.
    fn is_gone(process: Process) -> bool {
        match proc_stat(process.pid) {
            None => true,
            Some(stat) => stat.state == 'Z' || stat.start_time != process.start_time,
        }
    }

    /// Whether `port` binds within `bound`; another test's session may take a
    /// freed port in that window.
    fn port_frees_within(port: u16, bound: Duration) -> bool {
        let deadline = Instant::now() + bound;
        loop {
            if TcpListener::bind(("0.0.0.0", port)).is_ok() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn attempt(home: &Path) -> Boot {
        let port = free_port();
        let (mut daemon, logs) = spawn_daemon(home, MessagingEngine::Honez { port });
        if matches!(
            wait_for_boot(&mut daemon, &logs, ROUTER_STARTED),
            Boot::PortCollision
        ) {
            return Boot::PortCollision;
        }
        let daemon_pid = daemon.0.id();
        let honezd = poll_for(PROCESS_CHANGE, "the daemon's honezd under /proc", || {
            honezd_of(daemon_pid, port)
        });

        // SIGKILL and reap the daemon: no Drop runs in it.
        drop(daemon);

        poll_for(PROCESS_CHANGE, "honezd's end", || {
            is_gone(honezd).then_some(())
        });
        if !port_frees_within(port, PROCESS_CHANGE) {
            return Boot::PortCollision;
        }

        let (mut second, second_logs) = spawn_daemon(home, MessagingEngine::Honez { port });
        wait_for_boot(&mut second, &second_logs, SERVE_INITIALIZED)
    }

    /// `127.0.0.1` as `/proc/net/tcp` writes it: the address in the byte
    /// order of the host, which is little-endian on the machines that run
    /// the suite.
    const LOOPBACK_IN_PROC_NET_TCP: &str = "0100007F";

    /// The local address of each socket that listens on `port`, as
    /// `/proc/net/tcp` and `/proc/net/tcp6` write it.
    fn listen_addresses(port: u16) -> Vec<String> {
        /// The state of a listening socket in the tables.
        const LISTEN: &str = "0A";
        let mut addresses = Vec::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let text = std::fs::read_to_string(table).unwrap_or_default();
            for line in text.lines().skip(1) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let (Some(local), Some(state)) = (fields.get(1), fields.get(3)) else {
                    continue;
                };
                let Some((address, local_port)) = local.split_once(':') else {
                    continue;
                };
                if *state == LISTEN && u16::from_str_radix(local_port, 16) == Ok(port) {
                    addresses.push(address.to_owned());
                }
            }
        }
        addresses
    }

    /// The transport of the managed router has no authentication, so no host
    /// of the network can connect to it: it listens on the loopback
    /// interface alone. "Honez router started" comes once the router accepts
    /// connections.
    #[test]
    fn the_managed_router_listens_on_the_loopback_interface_only() {
        for _ in 0..PORT_ATTEMPTS {
            let home = tempfile::tempdir().expect("temp home");
            let port = free_port();
            let (mut daemon, logs) = spawn_daemon(home.path(), MessagingEngine::Honez { port });
            if matches!(
                wait_for_boot(&mut daemon, &logs, ROUTER_STARTED),
                Boot::PortCollision
            ) {
                continue;
            }
            assert_eq!(
                listen_addresses(port),
                [LOOPBACK_IN_PROC_NET_TCP],
                "the router of port {port} must listen on 127.0.0.1 alone"
            );
            return;
        }
        panic!("{PORT_ATTEMPTS} attempts in a row hit a port collision");
    }

    #[test]
    fn a_sigkilled_daemon_takes_its_honezd_with_it() {
        for _ in 0..PORT_ATTEMPTS {
            let home = tempfile::tempdir().expect("temp home");
            if matches!(attempt(home.path()), Boot::Ready) {
                return;
            }
        }
        panic!("{PORT_ATTEMPTS} attempts in a row hit a port collision");
    }
}
