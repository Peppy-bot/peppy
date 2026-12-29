mod common;

use common::{
    FeedbackDrainOutcome, GOAL_TIMEOUT, RESULT_TIMEOUT, StartedCoreNode, WAIT, create_node_dir,
    drain_feedback, fetch_end, fs_repositories_json, goal_answer, minimal_peppy_json5,
    read_json5_array, send_daemon_goal, start_core_node_with_mock_messenger,
    start_core_node_with_real_messenger, write_excluded_repositories_json5,
    write_repositories_json5, write_repositories_json5_in,
};
use config::consts::NODE_CONFIG_FILE;
use core_node::nodes_repo_cache_path;
use core_node_api::encoding::{
    RepoRefreshFeedback, RepoRefreshGoal, RepoRefreshGoalResponse, RepoRefreshResult,
    RepoSourceKind,
};
use daemon_config::consts::PeppyDirs;
use git2::Repository;
use peppylib::messaging::ActionGoalHandle;
use std::ops::ControlFlow;
use std::path::PathBuf;

struct RefreshTestResult {
    feedbacks: Vec<RepoRefreshFeedback>,
    result: RepoRefreshResult,
}

impl RefreshTestResult {
    /// The `Discovered` feedback lines, in arrival order.
    fn discovered(&self) -> Vec<&RepoRefreshFeedback> {
        self.feedbacks
            .iter()
            .filter(|feedback| matches!(feedback, RepoRefreshFeedback::Discovered { .. }))
            .collect()
    }

    /// The `Excluded` feedback lines, in arrival order.
    fn excluded(&self) -> Vec<&RepoRefreshFeedback> {
        self.feedbacks
            .iter()
            .filter(|feedback| matches!(feedback, RepoRefreshFeedback::Excluded { .. }))
            .collect()
    }

    /// The item names of the `Discovered` feedback lines, in arrival order.
    fn discovered_names(&self) -> Vec<&str> {
        self.feedbacks
            .iter()
            .filter_map(|feedback| match feedback {
                RepoRefreshFeedback::Discovered { item_name, .. } => Some(item_name.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// Sends a refresh goal that the daemon accepts, and does not wait for its
/// end.
async fn start_refresh(started: &StartedCoreNode) -> ActionGoalHandle {
    let action_handle = send_daemon_goal(
        &started.caller_handle,
        &started.core_node_name,
        &RepoRefreshGoal,
        GOAL_TIMEOUT,
    )
    .await
    .expect("send goal should succeed");
    goal_answer(
        &action_handle,
        RepoRefreshGoalResponse::decode,
        "repo_refresh goal response",
    )
    .unwrap_or_else(|err| panic!("{err}"))
    .unwrap_or_else(|refusal| panic!("the daemon refused the refresh: {refusal}"));
    action_handle
}

/// A file as a named pipe: a refresh that reads it waits for the test, which
/// knows that the read started when the pipe has its reader.
struct PipedFile {
    opened: std::sync::mpsc::Receiver<()>,
    write: std::sync::mpsc::Sender<()>,
    writer: std::thread::JoinHandle<()>,
}

impl PipedFile {
    /// Puts a pipe in the place of the file at `path`. The file is back at
    /// its path once the pipe has its reader, so the pipe holds one read.
    fn replace(path: PathBuf) -> Self {
        let content = std::fs::read(&path).expect("read the file");
        std::fs::remove_file(&path).expect("remove the file");
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo runs");
        assert!(made.success(), "mkfifo makes the pipe");

        let (opened_tx, opened) = std::sync::mpsc::channel();
        let (write, write_rx) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            // This open waits for the reader of the pipe.
            let mut pipe = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open the pipe");
            std::fs::remove_file(&path).expect("remove the pipe");
            std::fs::write(&path, &content).expect("put the file back");
            opened_tx.send(()).expect("the test waits for the reader");
            write_rx.recv().expect("the test ends the read");
            pipe.write_all(&content).expect("write the content");
        });
        Self {
            opened,
            write,
            writer,
        }
    }

    /// Waits until a refresh reads the file.
    async fn wait_until_read(self) -> PipedRead {
        let Self {
            opened,
            write,
            writer,
        } = self;
        tokio::task::spawn_blocking(move || opened.recv_timeout(WAIT))
            .await
            .expect("the wait does not panic")
            .expect("the refresh reads the file");
        PipedRead { write, writer }
    }
}

/// The read of a [`PipedFile`], which lasts until the test ends it.
struct PipedRead {
    write: std::sync::mpsc::Sender<()>,
    writer: std::thread::JoinHandle<()>,
}

impl PipedRead {
    /// Gives the reader the content of the file.
    fn end(self) {
        self.write.send(()).expect("the writer waits");
        self.writer.join().expect("the writer does not panic");
    }
}

/// Send a refresh goal and wait for the result of the completed refresh.
/// Panics when the daemon refuses the goal or the refresh does not complete.
/// The server publishes feedback
/// with wildcards at caller positions, so a concrete caller identity still
/// receives feedback over a real messenger; the mock adapter just doesn't
/// deliver feedback.
async fn send_refresh_and_wait(started: &StartedCoreNode) -> RefreshTestResult {
    let mut action_handle = start_refresh(started).await;
    let mut feedbacks = Vec::new();
    let deadline = tokio::time::Instant::now() + RESULT_TIMEOUT;

    // Drain feedback until the server closes the stream on completion, then
    // fetch the buffered result once.
    let drained = drain_feedback(
        &mut action_handle,
        |payload| RepoRefreshFeedback::decode(payload).expect("decode repo_refresh feedback"),
        |feedback| {
            feedbacks.push(feedback);
            ControlFlow::Continue(())
        },
        deadline,
    )
    .await;
    if matches!(drained, FeedbackDrainOutcome::TimedOut) {
        panic!("Timeout waiting for repo_refresh result");
    }

    let result = fetch_end(
        &started.caller_handle,
        &action_handle,
        GOAL_TIMEOUT,
        RepoRefreshResult::decode,
        "repo_refresh result",
    )
    .await
    .unwrap_or_else(|err| panic!("{err}"))
    .completed();
    RefreshTestResult { feedbacks, result }
}

// ── Tests with real messenger (feedback assertions) ─────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_multiple_nodes() {
    let started = start_core_node_with_real_messenger().await;

    let repo_dir = started.peppy_dirs.root().join("multi_repo");
    create_node_dir(&repo_dir, "node_a", "v1");
    create_node_dir(&repo_dir, "node_b", "v2");
    common::publish_repo_index(&repo_dir);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo_dir]));

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(
        result.result.total_nodes_found, 2,
        "should find exactly 2 nodes"
    );

    let names = result.discovered_names();
    assert_eq!(names.len(), 2, "should receive 2 discovered feedbacks");
    assert!(names.contains(&"node_a"), "should contain node_a");
    assert!(names.contains(&"node_b"), "should contain node_b");
}

/// When two repositories contain a node with the same `name:tag`, only the
/// entry from the repository listed first in `repositories.json5` should be
/// reported. This verifies that the ordering-based precedence rule is enforced
/// and that no duplicate feedback is emitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_deduplication() {
    let started = start_core_node_with_real_messenger().await;

    let repo_dir_a = started.peppy_dirs.root().join("repo_a");
    let repo_dir_b = started.peppy_dirs.root().join("repo_b");
    create_node_dir(&repo_dir_a, "dup_node", "v1");
    create_node_dir(&repo_dir_b, "dup_node", "v1");
    common::publish_repo_index(&repo_dir_a);
    common::publish_repo_index(&repo_dir_b);

    // repo_a listed first (lower id), should take precedence
    write_repositories_json5(&started, &fs_repositories_json(&[&repo_dir_a, &repo_dir_b]));

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(
        result.result.total_nodes_found, 1,
        "dup_node:v1 should appear exactly once"
    );

    let discovered = result.discovered();
    assert_eq!(
        discovered.len(),
        1,
        "should receive exactly 1 feedback for deduplicated node"
    );
    let RepoRefreshFeedback::Discovered {
        item_name,
        item_tag,
        path,
        ..
    } = discovered[0]
    else {
        unreachable!()
    };
    assert_eq!(item_name, "dup_node");
    assert_eq!(item_tag, "v1");
    assert!(
        path.contains("repo_a"),
        "first listed repo should take precedence, path was: {path}"
    );
}

// ── Start of the daemon ─────────────

/// A repository on `@{peppy-release}` that this machine read for another
/// peppy version is read again while the daemon starts, before it reports
/// ready, at the ref this build reads (`main`, in a test build without a
/// release version). A refresh sent once the daemon is ready is accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_reads_again_a_release_repository_read_for_another_version() {
    let data_dir = common::new_test_data_dir();
    let peppy_dirs = PeppyDirs::new(data_dir.path());

    let hub = data_dir.path().join("hub.git");
    Repository::init_opts(
        &hub,
        git2::RepositoryInitOptions::new().initial_head("main"),
    )
    .expect("init the hub on main");
    create_node_dir(&hub, "released_node", "v1");
    common::publish_and_commit_repo_index(&hub);
    let hub_url = format!("file://{}", hub.display());

    let hub_on_the_release = format!(
        r#"[{{ "id": 1, "type": "git", "url": "{hub_url}", "ref": "@{{peppy-release}}" }}]"#
    );
    write_repositories_json5_in(&peppy_dirs, &hub_on_the_release);
    std::fs::create_dir_all(peppy_dirs.cache_dir()).expect("create cache dir");
    std::fs::write(
        peppy_dirs.cache_dir().join("repo_status.json5"),
        format!(
            r#"[{{ "id": 1, "identity": "{hub_url}@@{{peppy-release}}", "source_type": "git",
                 "last_read_unix_secs": 1, "read_ref": "refs/tags/peppy-release/v0.31.1" }}]"#
        ),
    )
    .expect("write the status of a read for another version");

    let started = common::start_core_node_with_mock_messenger_on(data_dir).await;

    let cache = std::fs::read_to_string(nodes_repo_cache_path(&started.peppy_dirs))
        .expect("the node cache is written before the daemon is ready");
    let entries: Vec<serde_json::Value> = json5::from_str(&cache).expect("parse cache");
    let released = entries
        .iter()
        .find(|e| e["node_name"] == "released_node")
        .unwrap_or_else(|| panic!("the hub was read at start: {cache}"));
    assert_eq!(released["origin"]["repo_ref"], "@{peppy-release}");
    assert_eq!(released["origin"]["read_ref"], "main");

    // The defaults the daemon appended at start would send a refresh to
    // the network; this test reads its own hub only.
    write_repositories_json5(&started, &hub_on_the_release);
    send_refresh_and_wait(&started).await;
}

// ── Tests with mock messenger (no feedback needed) ─────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_cache_written() {
    let started = start_core_node_with_mock_messenger().await;

    // FS repo with a single node
    let repo_dir = started.peppy_dirs.root().join("cached_repo");
    create_node_dir(&repo_dir, "cached_node", "v2");
    common::publish_repo_index(&repo_dir);

    // Local git repo with a node in a subfolder
    let git_repo_path = started.peppy_dirs.root().join("git_test_repo.git");
    std::fs::create_dir_all(&git_repo_path).expect("create git repo dir");
    Repository::init(&git_repo_path).expect("init git repo");

    let node_subdir = git_repo_path.join("nodes/git_node");
    std::fs::create_dir_all(&node_subdir).expect("create git node dir");
    std::fs::write(
        node_subdir.join(NODE_CONFIG_FILE),
        minimal_peppy_json5("git_node", "v1"),
    )
    .expect("write git node peppy.json5");

    common::publish_and_commit_repo_index(&git_repo_path);
    let git_repo_url = format!("file://{}", git_repo_path.display());
    write_repositories_json5(
        &started,
        &format!(
            r#"[{{ "id": 1, "type": "fs", "path": "{}" }}, {{ "id": 2, "type": "git", "url": "{}" }}]"#,
            repo_dir.display(),
            git_repo_url,
        ),
    );

    send_refresh_and_wait(&started).await;

    let cache_path = nodes_repo_cache_path(&started.peppy_dirs);
    assert!(cache_path.exists(), "cache file should exist");

    let entries = read_json5_array(&cache_path);
    assert_eq!(entries.len(), 2, "cache should contain 2 nodes (FS + git)");

    let fs_entry = entries
        .iter()
        .find(|e| e["origin"]["source_type"] == "fs")
        .expect("should have an fs entry");
    let git_entry = entries
        .iter()
        .find(|e| e["origin"]["source_type"] == "git")
        .expect("should have a git entry");

    assert_eq!(fs_entry["node_name"], "cached_node");
    assert_eq!(fs_entry["node_tag"], "v2");
    assert_eq!(
        fs_entry["origin"]["path"],
        std::fs::canonicalize(repo_dir.join("cached_node_v2"))
            .expect("canonicalize the node directory")
            .join(NODE_CONFIG_FILE)
            .to_string_lossy()
            .as_ref()
    );

    assert_eq!(git_entry["node_name"], "git_node");
    assert_eq!(git_entry["node_tag"], "v1");
    assert_eq!(git_entry["origin"]["path"], "nodes/git_node/peppy.json5");
    assert_eq!(git_entry["origin"]["repo_url"], git_repo_url);
    assert!(
        git_entry["origin"].get("repo_ref").is_none(),
        "this repository pins no ref, so the entry records none and the commit is what pins"
    );
    let head = Repository::open(&git_repo_path)
        .expect("open git repo")
        .head()
        .expect("HEAD")
        .target()
        .expect("HEAD points at a commit")
        .to_string();
    assert_eq!(
        git_entry["origin"]["commit"], head,
        "the entry pins the commit the repository was read at"
    );
}

/// When two repositories provide the same node, the cache should contain
/// both entries. Both carry a `sha256` content fingerprint, and lookup
/// picks the entry from the highest-priority (lowest-id) repository.
/// `total_nodes_found` reflects the unique `(name, tag)` count; feedback
/// is emitted once per unique node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_cache_includes_duplicates() {
    let started = start_core_node_with_real_messenger().await;

    let repo_dir_a = started.peppy_dirs.root().join("dup_cache_a");
    let repo_dir_b = started.peppy_dirs.root().join("dup_cache_b");
    create_node_dir(&repo_dir_a, "shared_node", "v1");
    create_node_dir(&repo_dir_b, "shared_node", "v1");
    // unique node only in repo_b
    create_node_dir(&repo_dir_b, "unique_node", "v1");
    common::publish_repo_index(&repo_dir_a);
    common::publish_repo_index(&repo_dir_b);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo_dir_a, &repo_dir_b]));

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(
        result.result.total_nodes_found, 2,
        "unique node count should be 2 (shared_node + unique_node)"
    );

    // Feedback is emitted once per unique (name, tag); the second
    // repo's shared_node is silently cached but not re-announced.
    let feedback_names = result.discovered_names();
    assert_eq!(
        feedback_names.len(),
        2,
        "should receive 2 discovered feedbacks (one per unique node)"
    );
    assert!(feedback_names.contains(&"shared_node"));
    assert!(feedback_names.contains(&"unique_node"));

    // Cache keeps both `shared_node` entries (no `duplicate` flag; the
    // `sha256` field tells them apart for users who need to pick one).
    let cache_path = nodes_repo_cache_path(&started.peppy_dirs);
    let entries = read_json5_array(&cache_path);
    assert_eq!(
        entries.len(),
        3,
        "cache should contain 3 entries (both shared_node copies + unique_node)"
    );

    let shared_entries: Vec<&serde_json::Value> = entries
        .iter()
        .filter(|e| e["node_name"] == "shared_node")
        .collect();
    assert_eq!(
        shared_entries.len(),
        2,
        "shared_node should appear twice in cache"
    );
    assert!(
        shared_entries.iter().any(|e| e["origin"]["path"]
            .as_str()
            .unwrap()
            .contains("dup_cache_a")),
        "one entry should be from repo_a"
    );
    assert!(
        shared_entries.iter().any(|e| e["origin"]["path"]
            .as_str()
            .unwrap()
            .contains("dup_cache_b")),
        "other entry should be from repo_b"
    );
    for entry in &shared_entries {
        assert!(
            entry
                .get("sha256")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty()),
            "each entry should carry a non-empty sha256 fingerprint"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_empty_repos() {
    let started = start_core_node_with_mock_messenger().await;

    write_repositories_json5(&started, "[]");

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(
        result.result.total_nodes_found, 0,
        "no nodes should be found with empty repos"
    );
}

/// A repository that cannot be read is reported, not fatal. The run
/// publishes the caches, the repositories that read cleanly are current,
/// and the result names the ones that were not so the caller can offer a
/// retry instead of stopping. Both ways a repository goes unreadable are
/// covered: a root with no committed `peppy_repository.json5`, and a
/// path that is not there at all (an offline git remote fails the same
/// way, without needing a network in a test).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_reports_unreadable_repos_without_failing() {
    let started = start_core_node_with_mock_messenger().await;

    let healthy = started.peppy_dirs.root().join("healthy_repo");
    create_node_dir(&healthy, "reachable_node", "v1");
    common::publish_repo_index(&healthy);

    // Holds a node but never published an index, so it states nothing
    // about what it holds.
    let unpublished = started.peppy_dirs.root().join("unpublished_repo");
    create_node_dir(&unpublished, "unpublished_node", "v1");

    let never_mounted = started.peppy_dirs.root().join("never_mounted");

    write_repositories_json5(
        &started,
        &fs_repositories_json(&[&healthy, &unpublished, &never_mounted]),
    );

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(
        result.result.total_nodes_found, 1,
        "the readable repository still updated"
    );

    let report = &result.result.read_failure_report;
    assert!(
        report.contains("2 of the configured repositories could not be updated"),
        "one message names every repository that failed: {report}"
    );
    assert!(
        report.contains("peppy_repository.json5 is missing"),
        "a root with no published index says so: {report}"
    );
    assert!(
        report.contains("path does not exist"),
        "a repository that is not on this machine says so: {report}"
    );

    let cache_path = nodes_repo_cache_path(&started.peppy_dirs);
    let entries = read_json5_array(&cache_path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["node_name"], "reachable_node");
}

// ── Exclusion tests ──────────────────────────────────────────────

/// When one of two FS repos is excluded, only nodes from the non-excluded
/// repo should appear in feedback and the excluded repo should be reported
/// as excluded feedback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_excludes_fs_repo_with_feedback() {
    let started = start_core_node_with_real_messenger().await;

    let repo_a = started.peppy_dirs.root().join("repo_a");
    let repo_b = started.peppy_dirs.root().join("repo_b");
    create_node_dir(&repo_a, "node_a", "v1");
    create_node_dir(&repo_b, "node_b", "v1");
    common::publish_repo_index(&repo_a);
    common::publish_repo_index(&repo_b);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo_a, &repo_b]));
    write_excluded_repositories_json5(&started, &fs_repositories_json(&[&repo_b]));

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(
        result.result.total_nodes_found, 1,
        "only node_a should be counted"
    );

    let excluded_feedbacks = result.excluded();
    let discovered_feedbacks = result.discovered();

    assert_eq!(
        excluded_feedbacks.len(),
        1,
        "should receive 1 excluded feedback"
    );
    let RepoRefreshFeedback::Excluded {
        source_type,
        identity,
    } = excluded_feedbacks[0]
    else {
        unreachable!()
    };
    assert_eq!(*source_type, RepoSourceKind::Fs);
    assert!(
        identity.contains("repo_b"),
        "excluded feedback identity should reference repo_b, got: {identity}"
    );

    assert_eq!(
        discovered_feedbacks.len(),
        1,
        "should receive 1 discovered feedback"
    );
    let RepoRefreshFeedback::Discovered { item_name, .. } = discovered_feedbacks[0] else {
        unreachable!()
    };
    assert_eq!(item_name, "node_a");
}

/// Excluding a subdirectory within an FS repo should prune that subtree
/// without excluding the entire repo.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_excludes_fs_subdirectory_with_feedback() {
    let started = start_core_node_with_real_messenger().await;

    let repo = started.peppy_dirs.root().join("mixed_repo");
    create_node_dir(&repo, "keep_node", "v1");
    create_node_dir(&repo, "secret_node", "v1");
    common::publish_repo_index(&repo);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo]));
    write_excluded_repositories_json5(
        &started,
        &fs_repositories_json(&[&repo.join("secret_node_v1")]),
    );

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(
        result.result.total_nodes_found, 1,
        "only keep_node should be found"
    );

    let discovered_feedbacks = result.discovered();
    assert_eq!(discovered_feedbacks.len(), 1);
    let RepoRefreshFeedback::Discovered { item_name, .. } = discovered_feedbacks[0] else {
        unreachable!()
    };
    assert_eq!(item_name, "keep_node");

    let excluded_feedbacks = result.excluded();
    assert_eq!(
        excluded_feedbacks.len(),
        1,
        "should receive 1 excluded feedback for subdirectory exclusion"
    );
    let RepoRefreshFeedback::Excluded {
        source_type,
        identity,
    } = excluded_feedbacks[0]
    else {
        unreachable!()
    };
    assert_eq!(*source_type, RepoSourceKind::Fs);
    assert!(
        identity.contains("secret_node"),
        "excluded feedback identity should reference secret_node, got: {identity}"
    );
}

/// When both a repo-level exclusion and a subdirectory exclusion are present,
/// feedback should be reported for both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_reports_both_repo_and_subdirectory_exclusions() {
    let started = start_core_node_with_real_messenger().await;

    let repo_a = started.peppy_dirs.root().join("repo_a");
    let repo_b = started.peppy_dirs.root().join("repo_b");
    create_node_dir(&repo_a, "keep_node", "v1");
    create_node_dir(&repo_a, "secret_node", "v1");
    create_node_dir(&repo_b, "other_node", "v1");
    common::publish_repo_index(&repo_a);
    common::publish_repo_index(&repo_b);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo_a, &repo_b]));
    write_excluded_repositories_json5(
        &started,
        &fs_repositories_json(&[&repo_b, &repo_a.join("secret_node_v1")]),
    );

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(
        result.result.total_nodes_found, 1,
        "only keep_node should be counted"
    );

    let excluded_feedbacks = result.excluded();
    assert_eq!(
        excluded_feedbacks.len(),
        2,
        "should receive 2 excluded feedbacks (repo-level + subdirectory)"
    );

    let discovered_feedbacks = result.discovered();
    assert_eq!(discovered_feedbacks.len(), 1);
    let RepoRefreshFeedback::Discovered { item_name, .. } = discovered_feedbacks[0] else {
        unreachable!()
    };
    assert_eq!(item_name, "keep_node");
}

/// Excluded repos should not appear in the nodes.json5 cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_excluded_repos_not_in_cache() {
    let started = start_core_node_with_mock_messenger().await;

    let repo_a = started.peppy_dirs.root().join("cache_repo_a");
    let repo_b = started.peppy_dirs.root().join("cache_repo_b");
    create_node_dir(&repo_a, "cached_node", "v1");
    create_node_dir(&repo_b, "excluded_node", "v1");
    common::publish_repo_index(&repo_a);
    common::publish_repo_index(&repo_b);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo_a, &repo_b]));
    write_excluded_repositories_json5(&started, &fs_repositories_json(&[&repo_b]));

    let result = send_refresh_and_wait(&started).await;
    assert_eq!(result.result.total_nodes_found, 1);

    let cache_path = nodes_repo_cache_path(&started.peppy_dirs);
    let entries = read_json5_array(&cache_path);
    assert_eq!(
        entries.len(),
        1,
        "cache should only contain non-excluded nodes"
    );
    assert_eq!(entries[0]["node_name"], "cached_node");
}

/// When an excluded git repo is listed, it should be skipped entirely
/// (no clone attempt) and reported as excluded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_excludes_git_repo() {
    let started = start_core_node_with_real_messenger().await;

    let repo = started.peppy_dirs.root().join("fs_repo");
    create_node_dir(&repo, "fs_node", "v1");
    common::publish_repo_index(&repo);

    write_repositories_json5(
        &started,
        &format!(
            r#"[{{ "id": 1, "type": "fs", "path": "{}" }}, {{ "id": 2, "type": "git", "url": "https://example.com/nonexistent.git" }}]"#,
            repo.display()
        ),
    );
    write_excluded_repositories_json5(
        &started,
        r#"[{ "id": 1, "type": "git", "url": "https://example.com/nonexistent.git" }]"#,
    );

    let result = send_refresh_and_wait(&started).await;

    assert_eq!(result.result.total_nodes_found, 1);

    let excluded_feedbacks = result.excluded();
    assert_eq!(excluded_feedbacks.len(), 1);
    let RepoRefreshFeedback::Excluded { source_type, .. } = excluded_feedbacks[0] else {
        unreachable!()
    };
    assert_eq!(*source_type, RepoSourceKind::Git);

    let discovered_feedbacks = result.discovered();
    assert_eq!(discovered_feedbacks.len(), 1);
    let RepoRefreshFeedback::Discovered { item_name, .. } = discovered_feedbacks[0] else {
        unreachable!()
    };
    assert_eq!(item_name, "fs_node");
}

/// End-to-end coverage of contract discovery: refresh writes
/// `contracts.json5` with the expected shape (`contract_name` + tag +
/// sha256), the result reports the contract count, and feedback
/// includes the discovered contract tagged with kind = Contract.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_discovers_contracts() {
    use core_node::contracts_repo_cache_path;
    use core_node_api::encoding::RepoItemKind;

    let started = start_core_node_with_real_messenger().await;

    let repo_dir = started.peppy_dirs.root().join("iface_repo");
    let iface_dir = repo_dir.join("uvc_camera");
    std::fs::create_dir_all(&iface_dir).expect("create iface dir");
    let manifest_body = r#"{
  peppy_schema: "contract/v1",
  manifest: { name: "uvc_camera", tag: "v1", description: ["A test contract."], labels: ["uvc", "camera"] },
  interfaces: {}
}"#;
    std::fs::write(iface_dir.join("peppy.json5"), manifest_body).expect("write contract manifest");
    common::publish_repo_index(&repo_dir);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo_dir]));

    let result = send_refresh_and_wait(&started).await;
    assert_eq!(result.result.total_contracts_found, 1);

    let Some(RepoRefreshFeedback::Discovered {
        item_name,
        item_tag,
        sha256,
        ..
    }) = result.feedbacks.iter().find(|f| {
        matches!(
            f,
            RepoRefreshFeedback::Discovered {
                kind: RepoItemKind::Contract,
                ..
            }
        )
    })
    else {
        panic!("contract discovery feedback")
    };
    assert_eq!(item_name, "uvc_camera");
    assert_eq!(item_tag, "v1");
    assert!(
        !sha256.is_empty(),
        "feedback should carry the sha256 fingerprint"
    );

    let cache_path = contracts_repo_cache_path(&started.peppy_dirs);
    assert!(cache_path.exists(), "contracts cache should be written");
    let entries = read_json5_array(&cache_path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["contract_name"], "uvc_camera");
    assert_eq!(entries[0]["tag"], "v1");
    assert_eq!(entries[0]["origin"]["source_type"], "fs");
    assert!(
        entries[0]["origin"]["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("uvc_camera/peppy.json5")),
        "path should point at the manifest file: {:?}",
        entries[0]["origin"]["path"]
    );
    assert!(
        entries[0]["sha256"].as_str().is_some_and(|s| !s.is_empty()),
        "sha256 should be non-empty"
    );
}

/// End-to-end coverage of node discovery: refresh writes `nodes.json5`
/// with the expected shape (`node_name` + `node_tag` + sha256), the result
/// reports the node count, and the feedback holds exactly one discovered
/// line: the fs node, tagged with kind = Node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_discovers_nodes() {
    use core_node_api::encoding::RepoItemKind;

    let started = start_core_node_with_real_messenger().await;

    let repo_dir = started.peppy_dirs.root().join("node_repo");
    create_node_dir(&repo_dir, "my_sensor", "v1");
    common::publish_repo_index(&repo_dir);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo_dir]));

    let result = send_refresh_and_wait(&started).await;
    assert_eq!(
        result.result.total_nodes_found, 1,
        "should find exactly 1 node"
    );

    let discovered = result.discovered();
    assert_eq!(discovered.len(), 1, "should receive 1 discovered feedback");
    let RepoRefreshFeedback::Discovered {
        item_name,
        item_tag,
        source_type,
        kind,
        sha256,
        ..
    } = discovered[0]
    else {
        unreachable!()
    };
    assert_eq!(item_name, "my_sensor");
    assert_eq!(item_tag, "v1");
    assert_eq!(*source_type, RepoSourceKind::Fs);
    assert_eq!(*kind, RepoItemKind::Node);
    assert!(
        !sha256.is_empty(),
        "feedback should carry the sha256 fingerprint"
    );

    let cache_path = nodes_repo_cache_path(&started.peppy_dirs);
    assert!(cache_path.exists(), "nodes cache should be written");
    let entries = read_json5_array(&cache_path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["node_name"], "my_sensor");
    assert_eq!(entries[0]["node_tag"], "v1");
    assert_eq!(entries[0]["origin"]["source_type"], "fs");
    assert!(
        entries[0]["origin"]["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("peppy.json5")),
        "path should point at the manifest file: {:?}",
        entries[0]["origin"]["path"]
    );
    assert!(
        entries[0]["sha256"].as_str().is_some_and(|s| !s.is_empty()),
        "sha256 should be non-empty"
    );
}

/// End-to-end coverage of launcher discovery: refresh writes
/// `launchers.json5` with the expected shape (`launcher_name` + sha256),
/// the result reports the launcher count, and feedback includes the
/// discovered launcher tagged with kind = Launcher.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_discovers_launchers() {
    use core_node::launchers_repo_cache_path;
    use core_node_api::encoding::RepoItemKind;

    let started = start_core_node_with_real_messenger().await;

    let repo_dir = started.peppy_dirs.root().join("launcher_repo");
    std::fs::create_dir_all(&repo_dir).expect("create launcher repo dir");
    let manifest_body = r#"{
  peppy_schema: "launcher/v1",
  description: ["A test launcher."],
  deployments: []
}"#;
    std::fs::write(repo_dir.join("openarm01_teleop.json5"), manifest_body)
        .expect("write launcher manifest");
    common::publish_repo_index(&repo_dir);

    write_repositories_json5(&started, &fs_repositories_json(&[&repo_dir]));

    let result = send_refresh_and_wait(&started).await;
    assert_eq!(result.result.total_launchers_found, 1);

    let Some(RepoRefreshFeedback::Discovered {
        item_name,
        item_tag,
        sha256,
        ..
    }) = result.feedbacks.iter().find(|f| {
        matches!(
            f,
            RepoRefreshFeedback::Discovered {
                kind: RepoItemKind::Launcher,
                ..
            }
        )
    })
    else {
        panic!("launcher discovery feedback")
    };
    assert_eq!(item_name, "openarm01_teleop");
    assert!(
        item_tag.is_empty(),
        "launcher feedback should not carry a tag"
    );
    assert!(
        !sha256.is_empty(),
        "feedback should carry the sha256 fingerprint"
    );

    let cache_path = launchers_repo_cache_path(&started.peppy_dirs);
    assert!(cache_path.exists(), "launchers cache should be written");
    let entries = read_json5_array(&cache_path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["launcher_name"], "openarm01_teleop");
    assert_eq!(entries[0]["origin"]["source_type"], "fs");
    assert!(
        entries[0]["origin"]["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("openarm01_teleop.json5")),
        "path should point at the .json5 file: {:?}",
        entries[0]["origin"]["path"]
    );
    assert!(
        entries[0]["sha256"].as_str().is_some_and(|s| !s.is_empty()),
        "sha256 should be non-empty"
    );
}

/// A refresh accepts a cancel from its client. The read in progress ends
/// first, and the refresh then publishes nothing, as a refresh that fails:
/// the caches keep what the last refresh published. The goal ends cancelled
/// with the reason of the cancel. The index of the repository is written only
/// after the cancel, so the refresh is in its read when the cancel comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_refresh_publishes_nothing_and_ends_cancelled() {
    let started = start_core_node_with_mock_messenger().await;
    let repo_dir = started.peppy_dirs.root().join("piped_repo");
    create_node_dir(&repo_dir, "kept_node", "v1");
    common::publish_repo_index(&repo_dir);
    write_repositories_json5(&started, &fs_repositories_json(&[&repo_dir]));
    send_refresh_and_wait(&started).await;
    let cache_path = nodes_repo_cache_path(&started.peppy_dirs);
    let published = std::fs::read_to_string(&cache_path).expect("the first refresh publishes");

    create_node_dir(&repo_dir, "new_node", "v1");
    common::publish_repo_index(&repo_dir);
    let index = PipedFile::replace(repo_dir.join(daemon_config::consts::REPOSITORY_INDEX_FILE));

    let mut action_handle = start_refresh(&started).await;
    let read = index.wait_until_read().await;
    peppylib::ActionMessenger::cancel_goal(&started.caller_handle, &action_handle, GOAL_TIMEOUT)
        .await
        .expect("the daemon answers the cancel");
    read.end();
    common::wait_until_action_completes(&mut action_handle, RESULT_TIMEOUT).await;
    let end = fetch_end(
        &started.caller_handle,
        &action_handle,
        GOAL_TIMEOUT,
        RepoRefreshResult::decode,
        "repo_refresh result",
    )
    .await
    .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(end.cancel_reason(), "cancelled by its caller");
    assert_eq!(
        std::fs::read_to_string(&cache_path).expect("the cache stays"),
        published,
        "the cancelled refresh publishes nothing"
    );
}

/// The locks of a refresh guard the files of one data root: a refresh of
/// another data root completes while the first one holds both of them, the
/// one of the caches and the one of the repository list, which it reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_does_not_wait_for_a_refresh_of_another_data_root() {
    let blocked = start_core_node_with_mock_messenger().await;
    let other = start_core_node_with_mock_messenger().await;
    for (started, node_name) in [(&blocked, "blocked_node"), (&other, "other_node")] {
        let repo_dir = started.peppy_dirs.root().join("repo");
        create_node_dir(&repo_dir, node_name, "v1");
        common::publish_repo_index(&repo_dir);
        write_repositories_json5(started, &fs_repositories_json(&[&repo_dir]));
    }
    let list = PipedFile::replace(core_node::repositories_list_path(&blocked.peppy_dirs));
    let mut blocked_refresh = start_refresh(&blocked).await;
    let read = list.wait_until_read().await;

    let refreshed = send_refresh_and_wait(&other).await;

    assert_eq!(refreshed.result.total_nodes_found, 1);
    let blocked_cache = nodes_repo_cache_path(&blocked.peppy_dirs);
    assert!(!blocked_cache.exists(), "the first refresh still reads");
    read.end();
    common::wait_until_action_completes(&mut blocked_refresh, RESULT_TIMEOUT).await;
    assert_eq!(
        read_json5_array(&blocked_cache)[0]["node_name"],
        "blocked_node"
    );
}
