//! The catchable shutdown signals of the serve daemon: SIGINT (ctrl+C),
//! SIGTERM, the signal systemd stops a unit with, and SIGHUP, the signal a
//! terminal sends when it closes. A daemon that started with SIGHUP ignored
//! (`nohup`) keeps it ignored, so that it outlives its terminal.
//!
//! An OS signal reaches only the listeners that exist when it arrives. The
//! serve coordinator is the one observer of these signals, and it listens
//! before it starts the serve tasks, so it gets every signal of the run. The
//! serve tasks observe the shared teardown token that the coordinator cancels
//! when the run stops.

use tokio::signal::unix::{Signal, SignalKind, signal};

/// What SIGHUP does to the daemon, as the process that started it decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hangup {
    /// SIGHUP stops the daemon, as SIGINT and SIGTERM do: the terminal that
    /// runs it closed.
    Stops,
    /// The daemon started with SIGHUP ignored (`nohup`), and keeps it ignored:
    /// a handler would replace the ignored disposition.
    Ignored,
}

/// The listeners of the catchable shutdown signals. Each listener exists from
/// [`ShutdownSignal::listen`] on and keeps a signal that arrives until
/// [`ShutdownSignal::recv`] takes it.
pub(crate) struct ShutdownSignal {
    interrupt: Signal,
    terminate: Signal,
    /// `None` when SIGHUP stays ignored ([`Hangup::Ignored`]).
    hangup: Option<Signal>,
}

impl ShutdownSignal {
    /// Starts to listen, to SIGHUP only when it [`Hangup::Stops`] the daemon.
    /// Call it inside a Tokio runtime. Returns `Err` only if installing the OS
    /// signal handler fails.
    pub(crate) fn listen(hangup: Hangup) -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: match hangup {
                Hangup::Stops => Some(signal(SignalKind::hangup())?),
                Hangup::Ignored => None,
            },
        })
    }

    /// Resolves on a shutdown signal that arrived after [`Self::listen`] and
    /// that no earlier call took. Cancel-safe: a signal that arrives while no
    /// `recv` future is polled stays for the next call.
    ///
    /// Before it resolves, it points the output of the daemon that lost its
    /// reader at /dev/null: after a SIGHUP the terminal is gone, and a log
    /// line of the teardown that follows would fail to write and panic.
    pub(crate) async fn recv(&mut self) {
        let hangup = async {
            match &mut self.hangup {
                Some(hangup) => hangup.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
            _ = hangup => {}
        }
        peppylib::lost_output::discard_lost_output();
    }
}
