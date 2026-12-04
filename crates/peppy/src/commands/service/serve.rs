//! Thin CLI wrapper over [`daemon::serve`]: the daemon process body (the
//! supervised generation loop, router host, core-node runner, and federation)
//! lives in the `daemon` workspace crate; this command only assembles its
//! options from clap, the CLI context, and the process environment (the data
//! root, the compile-time git hash).

use std::sync::Arc;

use super::Command;
use crate::context::AppContext;
use crate::error::Result;
use daemon_config::consts::PeppyDirs;

pub use tokio_util::sync::CancellationToken;

/// The git hash embedded at compile time by build.rs. The daemon library takes
/// it as data ([`daemon::ServeOptions::git_hash`]), so only this binary reads
/// the build-time env.
const GIT_HASH: &str = env!("PEPPY_GIT_HASH");

#[derive(Debug)]
pub struct ServeCommand {
    pub messaging_engine: daemon::MessagingEngine,
    pub core_node_name: Option<String>,
    pub shutdown_token: Option<CancellationToken>,
    /// The peppy data root the daemon runs under (config, state, singleton
    /// lock). The CLI passes [`PeppyDirs::default`]; the serve integration
    /// test passes a per-test temp root so it never reads the machine's real
    /// peppy home.
    pub peppy_dirs: PeppyDirs,
}

impl Command for ServeCommand {
    fn execute(self, ctx: &Arc<AppContext>) -> Result<()> {
        // A daemon in a terminal outlives the terminal until its SIGHUP
        // arrives, and a log line in between fails to write. On Linux, the
        // output that loses its reader goes to /dev/null at once.
        peppylib::lost_output::watch_for_lost_output();
        daemon::serve(&daemon::ServeOptions {
            root_dir: ctx.root_dir.clone(),
            messaging_engine: self.messaging_engine,
            core_node_name: self.core_node_name,
            git_hash: GIT_HASH.to_string(),
            peppy_dirs: self.peppy_dirs,
            shutdown_token: self.shutdown_token,
            hangup: inherited_hangup(),
        })?;
        Ok(())
    }
}

/// What SIGHUP does to the daemon: it stays ignored when this process started
/// with SIGHUP ignored (`nohup`), so that the daemon outlives its terminal;
/// else it stops the daemon. A failed query gives a stop, the action of a
/// SIGHUP that nobody ignored.
#[expect(
    unsafe_code,
    reason = "sigaction is the one way to read the disposition of a signal, and no safe API wraps the query"
)]
fn inherited_hangup() -> daemon::Hangup {
    // SAFETY: an all-zero `sigaction` is a valid value of the C struct. A null
    // new action makes `sigaction` a query: it changes no disposition, and on
    // success it writes the current one into `current`.
    let ignored = unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &raw mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    };
    if ignored {
        daemon::Hangup::Ignored
    } else {
        daemon::Hangup::Stops
    }
}
