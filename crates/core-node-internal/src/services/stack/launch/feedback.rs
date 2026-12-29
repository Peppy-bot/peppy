use crate::services::node::{FeedbackLine, FeedbackStream};
use crate::services::stack::action::StackChangeContext;
use core_node_api::encoding::{LaunchFeedback, LaunchFeedbackStep, LaunchOutput, NodeLogs};
use daemon_config::peppy_config::Severity;
use node_stack::{ActionLog, FeedbackOwner};
use peppylib::messaging::ActionFeedbackPublisher;
use std::sync::Arc;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Writes `output` to the launch log and publishes it. A line with a
/// `severity` is the launch log's own and is exported; a line with none is in
/// the file only.
async fn publish_feedback(
    ctx: &StackChangeContext,
    output: LaunchOutput,
    severity: Option<Severity>,
) {
    let stream = if output.is_stdout() {
        FeedbackStream::Stdout
    } else {
        FeedbackStream::Stderr
    };
    match severity {
        Some(severity) => ctx.log.narrate(stream, severity, &output.line),
        None => ctx.log.relay(stream, &output.line),
    }

    if let Ok(payload) = LaunchFeedback::Output(output).encode() {
        let _ = ctx.feedback_publisher.publish(payload).await;
    }
}

/// Publishes the log file of each node phase a stack change ran, as the last
/// feedback of its goal.
pub(in crate::services::stack) async fn publish_node_logs(
    publisher: &ActionFeedbackPublisher,
    logs: NodeLogs,
) {
    if let Ok(payload) = LaunchFeedback::NodeLogs(logs).encode() {
        let _ = publisher.publish(payload).await;
    }
}

/// Narrates a step of the stack change.
pub(in crate::services::stack) async fn publish_stdout(
    ctx: &StackChangeContext,
    line: impl Into<String>,
    step: LaunchFeedbackStep,
) {
    publish_feedback(ctx, LaunchOutput::stdout(line, step), Some(Severity::Info)).await;
}

/// Narrates a problem the stack change goes on after.
pub(in crate::services::stack) async fn publish_warning(
    ctx: &StackChangeContext,
    line: impl Into<String>,
    step: LaunchFeedbackStep,
) {
    publish_feedback(ctx, LaunchOutput::stderr(line, step), Some(Severity::Warn)).await;
}

/// Narrates the problem that ends the stack change.
pub(in crate::services::stack) async fn publish_error(
    ctx: &StackChangeContext,
    line: impl Into<String>,
    step: LaunchFeedbackStep,
) {
    publish_feedback(ctx, LaunchOutput::stderr(line, step), Some(Severity::Error)).await;
}

/// Relays a line another daemon reported for its part of the stack change.
/// That daemon exports the line from its own log; here it reaches the launch
/// log file and the terminal.
pub(in crate::services::stack) async fn publish_relayed(
    ctx: &StackChangeContext,
    line: impl Into<String>,
    step: LaunchFeedbackStep,
) {
    publish_feedback(ctx, LaunchOutput::stdout(line, step), None).await;
}

/// Prefixes `line` with the label of the node action that reported it.
fn label_line(line: &mut FeedbackLine, label: &str) {
    line.line = format!("[{label}] {}", line.line);
}

/// Writes `line`, which a node action of the launch reported, to the launch
/// log when the log holds such a line.
fn record_in_launch_log(log: &ActionLog, line: &FeedbackLine) {
    match line.owner() {
        FeedbackOwner::ActionLog => log.relay(line.stream, &line.line),
        FeedbackOwner::NoLog => log.note(&line.line),
        FeedbackOwner::Progress => {}
    }
}

/// The task that forwards the feedback lines of one node action; see
/// [`spawn_feedback_forwarder`].
pub(in crate::services::stack) struct FeedbackForwarder {
    task: JoinHandle<()>,
    action_ended: CancellationToken,
}

impl FeedbackForwarder {
    /// Waits until every sender is gone and each line they sent is forwarded.
    pub(in crate::services::stack) async fn senders_gone(self) {
        let _ = self.task.await;
    }

    /// Forwards each line sent before this call, and none that is sent after
    /// it. For an action whose senders outlive it: the output readers of a
    /// started node hold theirs for as long as the node runs.
    pub(in crate::services::stack) async fn finish(self) {
        self.action_ended.cancel();
        let _ = self.task.await;
    }
}

/// The next line to forward, or `None` once no line is left and either every
/// sender is gone or the action has `ended`.
async fn next_line(
    feedback_rx: &mut mpsc::UnboundedReceiver<FeedbackLine>,
    ended: &CancellationToken,
) -> Option<FeedbackLine> {
    tokio::select! {
        biased;
        () = ended.cancelled() => {
            feedback_rx.close();
            feedback_rx.recv().await
        }
        line = feedback_rx.recv() => line,
    }
}

/// Spawns a feedback forwarding task that reads `FeedbackLine` values from the
/// channel and publishes them as `LaunchFeedback` to the launch feedback topic.
///
/// Each line received also pings `activity_notify` (if provided), which the
/// per-phase idle watcher uses to reset its idle clock. The notify is the
/// single seam where real subprocess / git2 / http-downloader output (which
/// all flow through this mpsc) gets observed. Launcher narration
/// (`publish_stdout`, `publish_warning`, `publish_error`) bypasses this
/// channel and does not reset the idle clock: the clock measures subprocess
/// liveness.
///
/// A line the log of its node action holds lands in the launch log file and
/// is exported from the node log. A step that no node log holds is the launch
/// log's own line, exported from it. A progress sample reaches the terminal
/// alone.
///
/// With a `line_label`, each line reaches the launch log and the terminal as
/// `[<line_label>] <line>`, for an action whose output interleaves with
/// another's.
///
/// Returns the sender end (to pass into the process context) and the
/// forwarder, which its caller ends before it reports the outcome of the
/// action, so every line of the action comes before that report.
pub(in crate::services::stack) fn spawn_feedback_forwarder(
    feedback_publisher: &ActionFeedbackPublisher,
    step: LaunchFeedbackStep,
    log: &ActionLog,
    activity_notify: Option<Arc<Notify>>,
    line_label: Option<String>,
) -> (mpsc::UnboundedSender<FeedbackLine>, FeedbackForwarder) {
    let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel::<FeedbackLine>();
    let publisher = feedback_publisher.clone();
    let log = log.clone();
    let action_ended = CancellationToken::new();
    let ended = action_ended.clone();
    let task = tokio::spawn(async move {
        while let Some(mut line) = next_line(&mut feedback_rx, &ended).await {
            if let Some(notify) = &activity_notify {
                notify.notify_one();
            }
            if let Some(label) = &line_label {
                label_line(&mut line, label);
            }

            record_in_launch_log(&log, &line);

            let launch_feedback = match line.stream {
                FeedbackStream::Stdout => LaunchFeedback::stdout(&line.line, step),
                FeedbackStream::Stderr => LaunchFeedback::stderr(&line.line, step),
                // Warnings bypass the per-node scrolling step and surface as
                // persistent LauncherStep stderr lines so the operator sees
                // them even after the step buffer scrolls past.
                FeedbackStream::Warning => {
                    LaunchFeedback::stderr(&line.line, LaunchFeedbackStep::LauncherStep)
                }
            };
            if let Ok(payload) = launch_feedback.encode() {
                let _ = publisher.publish(payload).await;
            }
        }
    });
    (feedback_tx, FeedbackForwarder { task, action_ended })
}

#[cfg(test)]
mod tests {
    use super::*;
    use log_export::test_support::drain_records;
    use log_export::{LogExporter, LogKind, StackAction};
    use node_stack::Announcer;
    use node_stack::action_log::test_support::lines_without_time;

    /// The sender stays alive, as that of a started node does.
    #[tokio::test]
    async fn an_action_that_ended_has_the_lines_sent_before_its_end_and_no_later_one() {
        let dir = tempfile::tempdir().unwrap();
        let (exporter, _exported) = LogExporter::channel(None);
        let log = ActionLog::create(dir.path(), "run.log", LogKind::Run, exporter).unwrap();
        let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel();
        let announcer = Announcer::new(log, feedback_tx);
        let ended = CancellationToken::new();

        announcer.line("first");
        announcer.line("last");
        ended.cancel();
        let first = next_line(&mut feedback_rx, &ended).await;
        announcer.line("after the end");
        let last = next_line(&mut feedback_rx, &ended).await;
        let after = next_line(&mut feedback_rx, &ended).await;

        assert_eq!(first.expect("a line").line, "first");
        assert_eq!(last.expect("a line").line, "last");
        assert!(after.is_none(), "{after:?}");
    }

    #[test]
    fn the_launch_log_holds_node_lines_without_exporting_them_and_no_progress_sample() {
        let dir = tempfile::tempdir().unwrap();
        let (exporter, mut exported) = LogExporter::channel(None);
        let launch = LogKind::Launch {
            action: StackAction::Launch,
        };
        let launch_log = ActionLog::create(dir.path(), "launch.log", launch, exporter).unwrap();
        let build_log = ActionLog::create(
            dir.path(),
            "build.log",
            LogKind::Build,
            LogExporter::disabled(),
        )
        .unwrap();
        let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel();
        let announcer = Announcer::new(build_log, feedback_tx.clone());
        announcer.line("Using sccache for Rust compilation");
        announcer.progress("Build progress: 12 MB written");
        feedback_tx
            .send(FeedbackLine::unlogged("Cloning the launcher repository"))
            .unwrap();

        while let Ok(line) = feedback_rx.try_recv() {
            record_in_launch_log(&launch_log, &line);
        }

        let file = std::fs::read_to_string(launch_log.path()).unwrap();
        assert_eq!(
            lines_without_time(&file),
            [
                "[stdout] Using sccache for Rust compilation",
                "[stdout] Cloning the launcher repository",
            ]
        );
        let bodies: Vec<String> = drain_records(&mut exported)
            .into_iter()
            .map(|record| record.body)
            .collect();
        assert_eq!(bodies, ["Cloning the launcher repository"]);
    }

    #[test]
    fn a_labelled_line_reaches_the_launch_log_with_its_label_and_the_node_log_without() {
        let dir = tempfile::tempdir().unwrap();
        let launch = LogKind::Launch {
            action: StackAction::Launch,
        };
        let launch_log =
            ActionLog::create(dir.path(), "launch.log", launch, LogExporter::disabled()).unwrap();
        let build_log = ActionLog::create(
            dir.path(),
            "build.log",
            LogKind::Build,
            LogExporter::disabled(),
        )
        .unwrap();
        let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel();
        let announcer = Announcer::new(build_log.clone(), feedback_tx);
        announcer.line("Compiling waldo v0.1.0");

        while let Ok(mut line) = feedback_rx.try_recv() {
            label_line(&mut line, "waldo:v1");
            record_in_launch_log(&launch_log, &line);
        }

        let launch_file = std::fs::read_to_string(launch_log.path()).unwrap();
        assert_eq!(
            lines_without_time(&launch_file),
            ["[stdout] [waldo:v1] Compiling waldo v0.1.0"]
        );
        let build_file = std::fs::read_to_string(build_log.path()).unwrap();
        assert_eq!(
            lines_without_time(&build_file),
            ["[stdout] Compiling waldo v0.1.0"]
        );
    }
}
