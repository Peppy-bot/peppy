use crate::Result;
use crate::services::repo::{REPOS_FILE, repo_entry_id, repository_noun, write_repo_entries};
use daemon_config::consts::PeppyDirs;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use tracing::info;

/// The id of the retired default `pairings-hub`. No other default takes it.
const RETIRED_PAIRINGS_HUB_ID: u64 = 1004;

const DEFAULT_REPOS_TEMPLATE: &str = include_str!("../../../assets/default_repositories.json5");

/// Outcome of [`ensure_default_repos`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitOutcome {
    /// File did not exist; default template was written verbatim.
    Created,
    /// File already existed; the given numbers of missing default entries
    /// and of retired ones were appended and removed.
    Updated { added: usize, removed: usize },
}

/// Writes the bundled default template as `repositories.json5` in
/// `conf_dir`, verbatim so its comments and formatting are preserved.
///
/// The one way peppy creates the file, whether `repo init`, the daemon's
/// start or the first read of the repository list gets there first.
pub(crate) fn write_default_repos(conf_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(conf_dir)?;
    std::fs::write(conf_dir.join(REPOS_FILE), DEFAULT_REPOS_TEMPLATE)?;
    Ok(())
}

/// The default entries of the bundled template, parsed.
fn default_entries() -> Result<Vec<Value>> {
    json5::from_str(DEFAULT_REPOS_TEMPLATE).map_err(|e| {
        core_node_api::Error::Decoding(format!("failed to parse default repositories: {e}")).into()
    })
}

/// Ensures `repositories.json5` exists, contains every entry from the
/// bundled default template, and holds no default that peppy retired.
///
/// - If the file does not exist, the default template is written verbatim
///   so its comments and formatting are preserved (see
///   `write_default_repos`).
/// - If the file exists, default entries whose `id` is not already present
///   are appended verbatim, and the file is rewritten with `json5_pretty`,
///   which drops its comments. An existing entry with the same `id` claims
///   that slot regardless of its `type`, `url`, or `ref`, so users who
///   change a default's branch (or repoint it entirely) never get the
///   default re-added alongside their edit.
/// - If the file exists, the retired default `pairings-hub` is removed (see
///   [`is_retired_default`]).
///
/// Runs at daemon startup and is also exposed via `peppy repo init` so
/// users can resync after upgrading peppy without restarting the daemon.
pub fn ensure_default_repos(peppy_dirs: &PeppyDirs) -> Result<InitOutcome> {
    let conf_dir = peppy_dirs.conf_dir();
    std::fs::create_dir_all(&conf_dir)?;
    let repos_path = conf_dir.join(REPOS_FILE);

    let lock = crate::services::repo::repos_file_lock(peppy_dirs);
    let _guard = lock.lock();

    if !repos_path.exists() {
        write_default_repos(&conf_dir)?;
        return Ok(InitOutcome::Created);
    }

    let content = std::fs::read_to_string(&repos_path)?;
    let mut existing: Vec<Value> = json5::from_str(&content).map_err(|e| {
        core_node_api::Error::Decoding(format!("failed to parse repositories.json5: {e}"))
    })?;
    let listed = existing.len();
    existing.retain(|entry| !is_retired_default(entry));
    let removed = listed - existing.len();
    let added = append_missing_defaults(&mut existing, default_entries()?);
    if added == 0 && removed == 0 {
        return Ok(InitOutcome::Updated { added, removed });
    }

    existing.sort_by_key(|e| repo_entry_id(e).unwrap_or(0));
    write_repo_entries(&repos_path, &existing, "repositories")?;
    if added > 0 {
        info!(
            "Added {added} missing default {} to repositories.json5",
            repository_noun(added)
        );
    }
    if removed > 0 {
        info!(
            "Removed {removed} retired default {} from repositories.json5",
            repository_noun(removed)
        );
    }
    Ok(InitOutcome::Updated { added, removed })
}

/// Whether `entry` is the `pairings-hub` default, whatever its `ref`. An
/// entry with the same id and another repository belongs to the user, and so
/// does a `pairings-hub` entry with another id.
fn is_retired_default(entry: &Value) -> bool {
    repo_entry_id(entry) == Some(RETIRED_PAIRINGS_HUB_ID)
        && entry
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(names_pairings_hub)
}

/// Whether `url` reads `Peppy-bot/pairings-hub` from GitHub, over HTTPS or
/// SSH.
fn names_pairings_hub(url: &str) -> bool {
    let path = [
        "https://github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
    ]
    .into_iter()
    .find_map(|host| url.strip_prefix(host));
    path.map(|path| path.trim_end_matches('/'))
        .map(|path| path.strip_suffix(".git").unwrap_or(path))
        .is_some_and(|path| path.eq_ignore_ascii_case("Peppy-bot/pairings-hub"))
}

/// Appends each default entry whose `id` no existing entry holds, and
/// returns how many it appended.
fn append_missing_defaults(existing: &mut Vec<Value>, defaults: Vec<Value>) -> usize {
    let existing_ids: HashSet<u64> = existing.iter().filter_map(repo_entry_id).collect();
    let missing: Vec<Value> = defaults
        .into_iter()
        .filter(|default_entry| {
            repo_entry_id(default_entry).is_some_and(|id| !existing_ids.contains(&id))
        })
        .collect();
    let added = missing.len();
    existing.extend(missing);
    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::repo::cache::repositories_list_path;
    use crate::services::repo::cache::test_support::write_repos;

    /// Helper: read repositories.json5 as a Vec<Value>.
    fn read_repos(peppy_dirs: &PeppyDirs) -> Vec<Value> {
        let path = repositories_list_path(peppy_dirs);
        let content = std::fs::read_to_string(&path).unwrap();
        json5::from_str(&content).unwrap()
    }

    /// Helper: returns true if any entry has the given git url.
    fn has_git_url(repos: &[Value], url: &str) -> bool {
        repos.iter().any(|e| {
            e.get("type").and_then(|v| v.as_str()) == Some("git")
                && e.get("url").and_then(|v| v.as_str()) == Some(url)
        })
    }

    #[test]
    fn creating_new_file_preserves_template_comments_and_formatting_byte_for_byte() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        let repos_path = repositories_list_path(&peppy_dirs);
        assert!(!repos_path.exists());

        ensure_default_repos(&peppy_dirs).unwrap();

        assert!(repos_path.exists());
        // Verbatim write preserves comments from the json5 template.
        let written = std::fs::read_to_string(&repos_path).unwrap();
        assert_eq!(written, DEFAULT_REPOS_TEMPLATE);
        assert!(
            read_repos(&peppy_dirs)
                .iter()
                .all(|entry| entry.get("ref").and_then(|v| v.as_str()) == Some("@{peppy-release}")),
            "every default follows the peppy release"
        );
    }

    /// A user upgrades peppy and a new entry (`launchers-hub`) is added
    /// to the bundled defaults, but their pre-existing `repositories.json5`
    /// only contains the older entries.
    /// `ensure_default_repos` must add the missing default(s) without
    /// disturbing what is already there.
    #[test]
    fn adds_missing_default_when_file_already_has_some_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        write_repos(
            &peppy_dirs,
            r#"[
                { "id": 1000, "type": "git", "url": "https://github.com/Peppy-bot/nodes-hub.git", "ref": "main" }
            ]"#,
        );

        ensure_default_repos(&peppy_dirs).unwrap();

        let repos = read_repos(&peppy_dirs);
        assert!(
            has_git_url(&repos, "https://github.com/Peppy-bot/nodes-hub.git"),
            "pre-existing nodes-hub entry must be preserved, got: {repos:?}"
        );
        assert!(
            has_git_url(&repos, "https://github.com/Peppy-bot/launchers-hub.git"),
            "missing launchers-hub default must be appended, got: {repos:?}"
        );
    }

    #[test]
    fn preserves_user_repos_when_adding_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        write_repos(
            &peppy_dirs,
            r#"[
                { "id": 1, "type": "fs", "path": "/home/me/my_nodes" }
            ]"#,
        );

        ensure_default_repos(&peppy_dirs).unwrap();

        let repos = read_repos(&peppy_dirs);
        assert!(
            repos
                .iter()
                .any(|e| e.get("type").and_then(|v| v.as_str()) == Some("fs")
                    && e.get("path").and_then(|v| v.as_str()) == Some("/home/me/my_nodes")),
            "user fs repo must be preserved"
        );
        assert!(has_git_url(
            &repos,
            "https://github.com/Peppy-bot/nodes-hub.git"
        ));
        assert!(has_git_url(
            &repos,
            "https://github.com/Peppy-bot/launchers-hub.git"
        ));
    }

    #[test]
    fn no_changes_when_all_defaults_already_present() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        write_repos(&peppy_dirs, DEFAULT_REPOS_TEMPLATE);
        let repos_path = repositories_list_path(&peppy_dirs);
        let content_before = std::fs::read_to_string(&repos_path).unwrap();

        let outcome = ensure_default_repos(&peppy_dirs).unwrap();

        // Nothing needs adding when the file already holds every default, and
        // the file is left byte-for-byte unchanged.
        assert_eq!(
            outcome,
            InitOutcome::Updated {
                added: 0,
                removed: 0
            }
        );
        let content_after = std::fs::read_to_string(&repos_path).unwrap();
        assert_eq!(
            content_before, content_after,
            "file should not be rewritten when nothing changes"
        );
    }

    #[test]
    fn is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        write_repos(
            &peppy_dirs,
            r#"[
                { "id": 1000, "type": "git", "url": "https://github.com/Peppy-bot/nodes-hub.git", "ref": "main" }
            ]"#,
        );

        ensure_default_repos(&peppy_dirs).unwrap();
        let after_first = read_repos(&peppy_dirs);
        ensure_default_repos(&peppy_dirs).unwrap();
        let after_second = read_repos(&peppy_dirs);

        assert_eq!(
            after_first, after_second,
            "second invocation must not introduce duplicates"
        );
    }

    /// If an existing entry occupies a default's id, that id is considered
    /// taken and the default is NOT re-added, regardless of url/ref/type.
    /// This is what stops the daemon from duplicating defaults when a user
    /// edits a default entry's ref (e.g. main → feature/x).
    #[test]
    fn skips_default_when_id_is_already_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        write_repos(
            &peppy_dirs,
            r#"[
                { "id": 1000, "type": "git", "url": "https://github.com/Peppy-bot/nodes-hub.git", "ref": "feature/v0.10.0" },
                { "id": 1001, "type": "fs", "path": "/some/where" }
            ]"#,
        );

        ensure_default_repos(&peppy_dirs).unwrap();

        let repos = read_repos(&peppy_dirs);
        // Exactly one entry per id 1000 and 1001: the user's entries, not the defaults.
        let id_1000: Vec<_> = repos
            .iter()
            .filter(|e| e.get("id").and_then(Value::as_u64) == Some(1000))
            .collect();
        assert_eq!(
            id_1000.len(),
            1,
            "id 1000 must not be duplicated: {repos:?}"
        );
        assert_eq!(
            id_1000[0].get("ref").and_then(|v| v.as_str()),
            Some("feature/v0.10.0"),
            "user's edited ref must be preserved"
        );

        let id_1001: Vec<_> = repos
            .iter()
            .filter(|e| e.get("id").and_then(Value::as_u64) == Some(1001))
            .collect();
        assert_eq!(
            id_1001.len(),
            1,
            "id 1001 must not be duplicated: {repos:?}"
        );
        assert_eq!(
            id_1001[0].get("type").and_then(|v| v.as_str()),
            Some("fs"),
            "user's fs entry at id 1001 must be preserved"
        );

        // launchers-hub default is not present; id 1001 is taken, so it is skipped.
        assert!(
            !has_git_url(&repos, "https://github.com/Peppy-bot/launchers-hub.git"),
            "launchers-hub default must not be added when its id 1001 is taken"
        );
    }

    /// `repo remove` deletes an entry by id. Subsequent init runs would
    /// re-add it (this is a deliberate trade-off; the user can use
    /// `repo exclude` for permanent suppression). Cover the read-back to
    /// document the behaviour.
    #[test]
    fn re_adds_default_after_repo_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());

        ensure_default_repos(&peppy_dirs).unwrap();
        let initial = read_repos(&peppy_dirs);
        assert!(has_git_url(
            &initial,
            "https://github.com/Peppy-bot/launchers-hub.git"
        ));

        // Simulate `repo remove` deleting the launchers-hub entry.
        let without_launchers: Vec<Value> = initial
            .into_iter()
            .filter(|e| {
                e.get("url").and_then(|v| v.as_str())
                    != Some("https://github.com/Peppy-bot/launchers-hub.git")
            })
            .collect();
        let serialized = json5_pretty::to_string_pretty(&without_launchers).unwrap();
        std::fs::write(repositories_list_path(&peppy_dirs), &serialized).unwrap();

        ensure_default_repos(&peppy_dirs).unwrap();

        let after = read_repos(&peppy_dirs);
        assert!(
            has_git_url(&after, "https://github.com/Peppy-bot/launchers-hub.git"),
            "init should re-add a removed default"
        );
    }

    /// The `repositories.json5` that peppy v0.31.1 leaves on a machine whose
    /// user added the private hubs, with `pairings_url` and `pairings_ref`
    /// in the default entry of `pairings-hub`.
    fn upgraded_file(pairings_url: &str, pairings_ref: &str) -> String {
        format!(
            r#"[
  {{ "id": 1000, "type": "git", "url": "https://github.com/Peppy-bot/nodes-hub.git", "ref": "@{{peppy-release}}" }},
  {{ "id": 1001, "type": "git", "url": "https://github.com/Peppy-bot/launchers-hub.git", "ref": "@{{peppy-release}}" }},
  {{ "id": 1002, "type": "git", "url": "https://github.com/Peppy-bot/contracts-hub.git", "ref": "@{{peppy-release}}" }},
  {{ "id": 1003, "type": "git", "url": "https://github.com/Peppy-bot/mcp-hub.git", "ref": "@{{peppy-release}}" }},
  {{ "id": 1004, "type": "git", "url": "{pairings_url}", "ref": "{pairings_ref}" }},
  {{ "id": 2000, "type": "git", "url": "git@github.com:Peppy-bot/private-nodes-hub.git", "ref": "@{{peppy-release}}" }},
  {{ "id": 2004, "type": "git", "url": "git@github.com:Peppy-bot/private-pairings-hub.git", "ref": "@{{peppy-release}}" }}
]"#
        )
    }

    fn ids(repos: &[Value]) -> Vec<u64> {
        repos.iter().filter_map(repo_entry_id).collect()
    }

    #[test]
    fn an_upgrade_removes_the_default_pairings_hub_once() {
        for (url, git_ref) in [
            (
                "https://github.com/Peppy-bot/pairings-hub.git",
                "@{peppy-release}",
            ),
            ("https://github.com/Peppy-bot/pairings-hub", "main"),
            ("git@github.com:Peppy-bot/pairings-hub.git", "main"),
            (
                "ssh://git@github.com/Peppy-bot/pairings-hub.git",
                "feat/deliberation",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let peppy_dirs = PeppyDirs::new(tmp.path());
            write_repos(&peppy_dirs, &upgraded_file(url, git_ref));
            let kept: Vec<Value> = read_repos(&peppy_dirs)
                .into_iter()
                .filter(|entry| repo_entry_id(entry) != Some(1004))
                .collect();

            assert_eq!(
                ensure_default_repos(&peppy_dirs).unwrap(),
                InitOutcome::Updated {
                    added: 0,
                    removed: 1
                },
                "{url}"
            );
            assert_eq!(read_repos(&peppy_dirs), kept, "{url}");

            let written = std::fs::read(repositories_list_path(&peppy_dirs)).unwrap();
            assert_eq!(
                ensure_default_repos(&peppy_dirs).unwrap(),
                InitOutcome::Updated {
                    added: 0,
                    removed: 0
                },
                "{url}"
            );
            assert_eq!(
                std::fs::read(repositories_list_path(&peppy_dirs)).unwrap(),
                written,
                "a second start leaves the file as it is"
            );
        }
    }

    #[test]
    fn an_upgrade_adds_a_missing_default_and_removes_the_retired_one() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        write_repos(
            &peppy_dirs,
            r#"[
                { "id": 1000, "type": "git", "url": "https://github.com/Peppy-bot/nodes-hub.git", "ref": "main" },
                { "id": 1001, "type": "git", "url": "https://github.com/Peppy-bot/launchers-hub.git", "ref": "main" },
                { "id": 1002, "type": "git", "url": "https://github.com/Peppy-bot/contracts-hub.git", "ref": "main" },
                { "id": 1004, "type": "git", "url": "https://github.com/Peppy-bot/pairings-hub.git", "ref": "main" }
            ]"#,
        );

        assert_eq!(
            ensure_default_repos(&peppy_dirs).unwrap(),
            InitOutcome::Updated {
                added: 1,
                removed: 1
            }
        );
        assert_eq!(ids(&read_repos(&peppy_dirs)), [1000, 1001, 1002, 1003]);
    }

    #[test]
    fn an_entry_of_the_user_survives_the_retirement_of_pairings_hub() {
        for entry in [
            r#"{ "id": 1004, "type": "git", "url": "https://github.com/acme/pairings-hub.git", "ref": "main" }"#,
            r#"{ "id": 1004, "type": "git", "url": "https://gitlab.com/Peppy-bot/pairings-hub.git" }"#,
            r#"{ "id": 1004, "type": "git", "url": "git@github.com:Peppy-bot/private-pairings-hub.git" }"#,
            r#"{ "id": 1004, "type": "fs", "path": "/home/me/pairings-hub" }"#,
            r#"{ "id": 7, "type": "git", "url": "https://github.com/Peppy-bot/pairings-hub.git", "ref": "main" }"#,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let peppy_dirs = PeppyDirs::new(tmp.path());
            write_repos(&peppy_dirs, &format!("[{entry}]"));
            let entry: Value = json5::from_str(entry).unwrap();

            ensure_default_repos(&peppy_dirs).unwrap();

            assert!(read_repos(&peppy_dirs).contains(&entry), "{entry}");
        }
    }

    #[test]
    fn no_default_takes_the_retired_id() {
        assert_eq!(ids(&default_entries().unwrap()), [1000, 1001, 1002, 1003]);
    }
}
