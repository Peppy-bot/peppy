//! `peppy stack topics` against daemons that run no instance: which core
//! nodes the command asks, and what it reports for one that gives no answer.
//! The topics of running instances are tested where the daemon measures them
//! (`core-node`, `listen_for_stack_topics.rs`) and where the command joins
//! and renders them (`commands/stack/topics/tests.rs`).

use std::sync::Arc;

use peppy::commands::stack::{TopicsOutput, topics_collecting};
use peppy::context::AppContext;
use peppy::test_support::ServeCommandEmulation;
use peppylib::{CoreNodePresenceMessenger, MessengerHandle};

use super::common::{serve_app_context, test_core_node_name};

const PLAIN_TABLE: TopicsOutput = TopicsOutput::Table {
    colorize: false,
    max_width: None,
};

/// A stack with no instance has no topic: the command says so and succeeds,
/// and its JSON is one line with three empty lists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_topics_of_a_stack_with_no_instance_is_empty() {
    let daemon = ServeCommandEmulation::with_mock_named("alone-core")
        .await
        .expect("daemon should start");
    let ctx = serve_app_context(&daemon, daemon.temp_dir());

    let table = topics_collecting(&ctx, PLAIN_TABLE)
        .await
        .expect("the local daemon answers");
    assert_eq!(table.output, "No topic in the running stack.\n");
    assert_eq!(table.failed_names, Vec::<String>::new());

    let json = topics_collecting(&ctx, TopicsOutput::Json)
        .await
        .expect("the local daemon answers");
    assert_eq!(
        json.output,
        "{\"topics\":[],\"unmeasured\":[],\"unreachable\":[]}\n"
    );
    assert_eq!(json.failed_names, Vec::<String>::new());
}

/// `--core-node` names the one core node the command asks, whether a daemon
/// claims the name or not: a name with no daemon is reported as unreachable,
/// with the reason, and makes the command fail. The command never passes
/// over it and reports an empty stack.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_topics_reports_a_named_core_node_that_no_daemon_answers_for() {
    let daemon = ServeCommandEmulation::with_mock_named("local-core")
        .await
        .expect("daemon should start");
    let ctx = Arc::new(
        AppContext::with_messenger(daemon.temp_dir(), daemon.messenger())
            .with_daemon_state_file(daemon.daemon_state_path())
            .with_core_node_override(Some(test_core_node_name("ghost-core"))),
    );

    let report = topics_collecting(&ctx, TopicsOutput::Json)
        .await
        .expect("the command reports the core node that gave no answer");
    assert_eq!(report.failed_names, vec!["ghost-core".to_string()]);
    let doc: serde_json::Value = serde_json::from_str(&report.output).expect("one JSON document");
    assert_eq!(doc["topics"], serde_json::json!([]));
    assert_eq!(doc["unreachable"][0]["core_node"], "ghost-core");
    assert!(
        doc["unreachable"][0]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "the reason is given: {doc}"
    );
    assert_eq!(doc["unreachable"].as_array().map(Vec::len), Some(1));
}

/// A daemon that claims its name and gives no answer does not hide the
/// others: the command prints what they said, names the silent one under the
/// table, and fails for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_topics_keeps_the_answers_when_an_enumerated_daemon_cannot_answer() {
    let daemon = ServeCommandEmulation::with_mock_named("healthy-core")
        .await
        .expect("daemon should start");
    let handle = MessengerHandle::from_shared(Arc::clone(&daemon.messenger()));
    // A presence claim with no daemon behind it: a daemon that went away
    // between the listing of the live core nodes and the request to it.
    let _stale_claim = CoreNodePresenceMessenger::declare(&handle, "gone-core", "gone-instance")
        .await
        .expect("stale presence should be declared");
    let ctx = serve_app_context(&daemon, daemon.temp_dir());

    let report = topics_collecting(&ctx, PLAIN_TABLE)
        .await
        .expect("the command reports what the live daemon said");
    assert_eq!(report.failed_names, vec!["gone-core".to_string()]);
    let lines: Vec<&str> = report.output.lines().collect();
    assert_eq!(lines[0], "No topic in the running stack.");
    assert!(
        lines[1].starts_with("no answer from core node `gone-core`: "),
        "{}",
        report.output
    );
    assert_eq!(lines.len(), 2, "{}", report.output);
}
