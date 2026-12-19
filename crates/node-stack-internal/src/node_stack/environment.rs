//! The environment of a program the daemon runs for a node. A `run_cmd` and
//! a `build_cmd` run on this machine: their environment starts from its
//! runtime environment ([`daemon_config::env::runtime_environment`]). A
//! container node runs on the filesystem of its image: of the runtime
//! environment it takes the network entries alone
//! ([`daemon_config::env::network_environment`]). Each holds beside these
//! only the entries it is given, so no other variable of the daemon's
//! environment reaches the program.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::process::Command;

/// The whole environment of a program: `runtime`, the runtime environment
/// of its machine, then each entry of `given`, in order. A later entry
/// replaces an earlier one of the same name, so a `PATH` that the program is
/// given is the one it resolves against.
fn environment_over<'a>(
    runtime: Vec<(OsString, OsString)>,
    given: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> BTreeMap<OsString, OsString> {
    let mut environment: BTreeMap<OsString, OsString> = runtime.into_iter().collect();
    for (name, value) in given {
        environment.insert(name.into(), value.into());
    }
    environment
}

/// The whole environment of a program the daemon runs on this machine with
/// the entries `given`.
pub(super) fn isolated_environment<'a>(
    given: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> BTreeMap<OsString, OsString> {
    environment_over(daemon_config::env::runtime_environment(), given)
}

/// What a container node is given beside the environment of its image:
/// `network`, the network entries of the runtime environment of this
/// machine, then each entry of `given`, in name order. A given entry
/// replaces a network entry of the same name.
fn container_environment_over(
    network: Vec<(String, String)>,
    given: &[(String, String)],
) -> BTreeMap<String, String> {
    network.into_iter().chain(given.iter().cloned()).collect()
}

/// What a container node the daemon runs with the entries `given` is given
/// beside the environment of its image.
pub(super) fn container_environment(given: &[(String, String)]) -> BTreeMap<String, String> {
    container_environment_over(daemon_config::env::network_environment(), given)
}

/// Makes `environment` the whole environment of `command`: it inherits no
/// variable of this process.
pub(super) fn run_isolated(command: &mut Command, environment: &BTreeMap<OsString, OsString>) {
    command.env_clear().envs(environment);
}

#[cfg(test)]
mod tests {
    use super::*;
    use daemon_config::env::is_runtime_env_name;

    fn entry(name: &str, value: &str) -> (OsString, OsString) {
        (name.into(), value.into())
    }

    /// The names of the variables that `env` prints when it runs with
    /// `environment` as its whole environment.
    fn names_seen_by_a_child(environment: &BTreeMap<OsString, OsString>) -> Vec<String> {
        let mut command = Command::new("env");
        run_isolated(&mut command, environment);
        let output = command.output().expect("`env` runs");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .expect("`env` prints text")
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(name, _)| name.to_owned())
            .collect()
    }

    /// A given entry is added to the runtime environment and replaces an
    /// entry of the same name.
    #[test]
    fn a_given_entry_replaces_the_runtime_entry_of_its_name() {
        let environment = environment_over(
            vec![entry("PATH", "/usr/bin"), entry("HOME", "/home/robot")],
            [
                ("PATH", "/opt/tool/bin"),
                ("PEPPY_NODE_NAME", "camera"),
                ("PATH", "/opt/later/bin"),
            ],
        );
        assert_eq!(
            environment.into_iter().collect::<Vec<_>>(),
            vec![
                entry("HOME", "/home/robot"),
                entry("PATH", "/opt/later/bin"),
                entry("PEPPY_NODE_NAME", "camera"),
            ]
        );
    }

    /// A container node is given the proxies of its machine and the entries
    /// of its instance, and an entry of the instance replaces a proxy of the
    /// same name.
    #[test]
    fn a_given_entry_replaces_the_network_entry_of_its_name() {
        let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let environment = container_environment_over(
            vec![
                pair("HTTPS_PROXY", "http://proxy.lan:3128"),
                pair("NO_PROXY", "localhost"),
            ],
            &[
                pair("PEPPY_NODE_NAME", "camera"),
                pair("HTTPS_PROXY", "http://node.proxy:8080"),
            ],
        );
        assert_eq!(
            environment.into_iter().collect::<Vec<_>>(),
            vec![
                pair("HTTPS_PROXY", "http://node.proxy:8080"),
                pair("NO_PROXY", "localhost"),
                pair("PEPPY_NODE_NAME", "camera"),
            ]
        );
    }

    /// A program run with the isolated environment sees the runtime
    /// environment and what it is given, and no other variable of this
    /// process, whatever this process holds.
    #[cfg(unix)]
    #[test]
    fn a_program_inherits_no_variable_outside_the_runtime_environment() {
        let environment = isolated_environment([("GIVEN_SENTINEL", "given")]);
        let seen = names_seen_by_a_child(&environment);

        assert!(seen.contains(&"GIVEN_SENTINEL".to_owned()), "{seen:?}");
        for name in &seen {
            assert!(
                name == "GIVEN_SENTINEL" || is_runtime_env_name(name),
                "`{name}` reached the program from the environment of this process"
            );
        }
    }
}
