use super::common::{setup, write_fs_repositories};
use peppy::commands::Command;
use peppy::commands::repo::{RepoCommand, RepoCommands};
use peppy::test_support::ServeCommandEmulation;

#[test]
fn repo_refresh_succeeds_with_default_repos() {
    let (_rt, _serve, ctx, _work_dir) = setup();

    let result = RepoCommand {
        command: RepoCommands::Refresh { strict: false },
    }
    .execute(&ctx);

    assert!(
        result.is_ok(),
        "repo refresh should succeed: {:?}",
        result.err()
    );
}

#[test]
fn repo_refresh_succeeds_after_adding_fs_repo() {
    let (_rt, serve, ctx, _work_dir) = setup();

    // Write a repositories.json5 with an fs entry pointing at a temp dir
    // that contains a valid peppy.json5.
    let node_dir = tempfile::tempdir().expect("temp node dir");
    std::fs::write(
        node_dir.path().join("peppy.json5"),
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "test_node", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["sleep", "1"] }
        }"#,
    )
    .expect("write peppy.json5");
    super::common::publish_repo_index(node_dir.path());

    write_fs_repositories(&serve, &[node_dir.path()]);

    let result = RepoCommand {
        command: RepoCommands::Refresh { strict: false },
    }
    .execute(&ctx);

    assert!(
        result.is_ok(),
        "repo refresh with fs repo should succeed: {:?}",
        result.err()
    );
}

/// Configures three fs repositories: one that reads, one that never
/// published an index, and one whose path does not exist. Returns the
/// readable and the unpublished repositories' directories (kept alive by the
/// caller) and the missing repository's path.
fn seed_one_readable_and_two_unreadable_repositories(
    serve: &ServeCommandEmulation,
) -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
    let healthy = tempfile::tempdir().expect("temp node dir");
    std::fs::write(
        healthy.path().join("peppy.json5"),
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "reachable_node", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["sleep", "1"] }
        }"#,
    )
    .expect("write peppy.json5");
    super::common::publish_repo_index(healthy.path());

    // Never published an index, so the repository states nothing about
    // what it holds.
    let unpublished = tempfile::tempdir().expect("temp unpublished repo");
    std::fs::write(
        unpublished.path().join("peppy.json5"),
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "unpublished_node", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["sleep", "1"] }
        }"#,
    )
    .expect("write peppy.json5");

    let never_mounted = serve.temp_dir().join("never_mounted");
    write_fs_repositories(serve, &[healthy.path(), unpublished.path(), &never_mounted]);
    (healthy, unpublished, never_mounted)
}

/// A repository that cannot be read does not fail the command. The
/// installer runs `repo refresh` as its last step, so a hub that is
/// offline, or a repository root with no committed
/// `peppy_repository.json5`, would otherwise end an install that had
/// worked up to that point. The command reports what it could not read
/// and leaves the user with a retry.
#[test]
fn repo_refresh_succeeds_when_a_repository_cannot_be_read() {
    let (_rt, serve, ctx, _work_dir) = setup();
    let _repositories = seed_one_readable_and_two_unreadable_repositories(&serve);

    let result = RepoCommand {
        command: RepoCommands::Refresh { strict: false },
    }
    .execute(&ctx);

    assert!(
        result.is_ok(),
        "a repository that cannot be read must not fail the command: {:?}",
        result.err()
    );

    // The repositories that did read are current: containment is only
    // worth anything if the rest of the run still lands.
    let peppy_dirs = daemon_config::consts::PeppyDirs::new(serve.temp_dir());
    let cache = std::fs::read_to_string(core_node::nodes_repo_cache_path(&peppy_dirs))
        .expect("the node cache should be published");
    assert!(
        cache.contains("reachable_node"),
        "the readable repository still updated:\n{cache}"
    );
}

/// With `--strict`, the same failures fail the command, and its error is
/// the report that names each repository it could not read. The
/// repositories that did read still update.
#[test]
fn repo_refresh_strict_fails_naming_each_repository_it_could_not_read() {
    let (_rt, serve, ctx, _work_dir) = setup();
    let (_healthy, unpublished, never_mounted) =
        seed_one_readable_and_two_unreadable_repositories(&serve);

    let error = RepoCommand {
        command: RepoCommands::Refresh { strict: true },
    }
    .execute(&ctx)
    .expect_err("--strict fails when a repository cannot be read")
    .to_string();

    assert!(
        error.contains("2 of the configured repositories could not be updated"),
        "{error}"
    );
    for missing in [unpublished.path(), never_mounted.as_path()] {
        assert!(
            error.contains(&format!("({})", missing.display())),
            "the error names {}: {error}",
            missing.display()
        );
    }
    let peppy_dirs = daemon_config::consts::PeppyDirs::new(serve.temp_dir());
    let cache = std::fs::read_to_string(core_node::nodes_repo_cache_path(&peppy_dirs))
        .expect("the node cache should be published");
    assert!(cache.contains("reachable_node"), "{cache}");
}

/// A repository whose committed index lists pairings is not read, and the
/// report says what to write in the place of a pairing.
#[test]
fn repo_refresh_refuses_an_index_that_lists_pairings() {
    let (_rt, serve, ctx, _work_dir) = setup();
    let repo_dir = tempfile::tempdir().expect("temp repo dir");
    std::fs::write(
        repo_dir.path().join("peppy_repository.json5"),
        r#"{
            peppy_schema: "repository/v1",
            pairings: { arm_link: { v1: { path: "arm_link.json5" } } },
        }"#,
    )
    .expect("write the index");
    write_fs_repositories(&serve, &[repo_dir.path()]);

    let error = RepoCommand {
        command: RepoCommands::Refresh { strict: true },
    }
    .execute(&ctx)
    .expect_err("--strict fails when a repository cannot be read")
    .to_string();

    assert!(
        error.contains(config::consts::PAIRING_REPLACEMENT)
            && error.contains(&repo_dir.path().display().to_string()),
        "{error}"
    );
}
