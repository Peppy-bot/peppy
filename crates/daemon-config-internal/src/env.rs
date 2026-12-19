//! The environment a spawned node receives: the runtime environment of its
//! machine, and the shape rules of the variables it is given beside it.
//!
//! Every program the daemon runs for a node (a `run_cmd`, a `build_cmd`, the
//! container runtime) starts from the runtime environment of the daemon's
//! machine ([`runtime_environment`]) and from no other variable of the
//! daemon's environment. A node gets beside it only the variables the daemon
//! sets and the ones it is given by name: the launch variables and the
//! `env_vars` of its instance in a stack, the environment of the calling
//! shell for `peppy node run`.
//!
//! Two callers share the shape rules. The CLI filters the caller environment
//! it sends with a launch or run goal, and the launcher parser rejects a
//! per-instance `env_vars` entry a node could not receive intact, and an
//! `env_from_launch` name that the environment of a launch can never hold.
//! One definition keeps the two in step: what the CLI silently drops from the
//! ambient environment is not something a launcher file can smuggle through,
//! or wait for.
//!
//! The rules follow the strictest consumer, a container node. A variable
//! reaches one through the `APPTAINERENV_` prefix, and apptainer writes it into
//! a script the container sources at startup, where the shell expands the
//! value: `$HOME` becomes a path and `$(cmd)` runs `cmd` inside the container.
//! A name is a shell identifier so the assignment parses; a value is built from
//! characters the shell leaves alone so it arrives as written and executes
//! nothing. A process node is more forgiving, but a node gains or loses a
//! `container` block over its life while the launcher file that deploys it
//! stays the same, so one rule covers both.

use core_node_api::FORBIDDEN_ENV_KEYS;
use std::ffi::OsString;
use thiserror::Error;

/// The variables of the runtime environment that describe the machine a
/// program runs on: where its tools and the files of its user are, its
/// locale, its certificates, and where the toolchains that build its nodes
/// keep their files. With [`NETWORK_ENV_KEYS`] they are the whole runtime
/// environment. No name here is an input of an application: a node takes
/// those by name, from its launcher.
pub const MACHINE_ENV_KEYS: [&str; 21] = [
    // Where the programs, the files of the user and the scratch space are.
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    // The locale and the time zone.
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    // The XDG base directories.
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    // The certificates that network access goes through.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    // Where the Rust toolchain that `PATH` names is installed.
    "CARGO_HOME",
    "RUSTUP_HOME",
    // Where uv, which builds a Python node, keeps its cache and the Python
    // interpreters it installs.
    "UV_CACHE_DIR",
    "UV_PYTHON_INSTALL_DIR",
];

/// The variables of the runtime environment that describe the network of
/// the machine: the proxy that its programs go through. They name no path
/// of the machine, so a container node, which runs on the filesystem of its
/// image, takes them too.
pub const NETWORK_ENV_KEYS: [&str; 8] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// Whether `name` is a variable of the runtime environment, as
/// [`MACHINE_ENV_KEYS`] and [`NETWORK_ENV_KEYS`] write it.
pub fn is_runtime_env_name(name: &str) -> bool {
    MACHINE_ENV_KEYS.contains(&name) || NETWORK_ENV_KEYS.contains(&name)
}

/// The entries of `environment` that are part of the runtime environment
/// ([`is_runtime_env_name`]).
pub fn runtime_environment_of(
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    environment
        .into_iter()
        .filter(|(name, _)| name.to_str().is_some_and(is_runtime_env_name))
        .collect()
}

/// The runtime environment of this machine: what the environment of this
/// process, the daemon, holds of it. A program the daemon runs for a node
/// on this machine starts from these entries and from no other variable of
/// the daemon's environment, so a variable that it happens to hold (an API
/// key that a shell profile exports) reaches no node, add or build.
pub fn runtime_environment() -> Vec<(OsString, OsString)> {
    runtime_environment_of(std::env::vars_os())
}

/// The entries of `environment` that a container node takes of the runtime
/// environment: those named in [`NETWORK_ENV_KEYS`] whose value a container
/// can receive intact ([`check_env_var`]). The image of the node gives it
/// every other part of its runtime environment.
pub fn network_environment_of(
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(String, String)> {
    environment
        .into_iter()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, value)| {
            NETWORK_ENV_KEYS.contains(&name.as_str()) && check_env_var(name, value).is_ok()
        })
        .collect()
}

/// What a container node takes of the runtime environment of this machine
/// ([`network_environment_of`]).
pub fn network_environment() -> Vec<(String, String)> {
    network_environment_of(std::env::vars_os())
}

/// Whether `name` is a valid POSIX shell identifier (`[A-Za-z_][A-Za-z0-9_]*`).
///
/// The caller environment routinely holds names that are not: bash exports
/// shell functions under keys like `BASH_FUNC_foo%%`, and other tooling uses
/// keys with `%`, `(`, or `.`. None are meaningful to a node.
pub fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first == '_' || first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// The characters [`is_safe_env_value`] accepts, as a message names them.
pub const SAFE_ENV_VALUE_CHARACTERS: &str = "letters, digits and `_ - . / : , = @ + %`";

/// Whether `value` reaches a node as written: letters, digits, and the
/// punctuation that appears in the values nodes actually take (device paths,
/// hosts, ports, search paths, log filters, tokens). The shell inside the
/// container expands what it is given, so a value carrying `$`, a backtick or
/// a quote would run there rather than arrive.
pub fn is_safe_env_value(value: &str) -> bool {
    value.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '.' | '/' | ':' | ',' | '=' | '@' | '+' | '%')
    })
}

/// Whether `name` is one of the [`FORBIDDEN_ENV_KEYS`]: dynamic-linker and
/// shell hooks that turn an environment entry into code execution inside the
/// node. Case-insensitive, so a lowercase spelling cannot slip past.
pub fn is_forbidden_env_name(name: &str) -> bool {
    FORBIDDEN_ENV_KEYS.contains(&name.trim().to_ascii_uppercase().as_str())
}

/// The variables of the caller's environment that the CLI never forwards to a
/// node, because the node runs somewhere the caller's paths do not describe: a
/// different working directory (the instance dir) and, for a container node, a
/// different filesystem and often a different OS.
///
/// The temp-dir trio is the second kind. A node that asks for scratch space
/// resolves it from these, and the caller's value names a host path the
/// container cannot write: on macOS `TMPDIR` is always `/var/folders/…`,
/// which inside the guest exists at most as the read-only parent of a
/// bind-mounted peppy root, so the node dies with `EROFS` the first time it
/// wants a temp file. Dropping them lets resolution fall back to the
/// container's own writable `/tmp`. Apptainer's `--cleanenv` does not cover
/// this: these arrive as `APPTAINERENV_` variables the daemon sets on purpose,
/// which it has no reason to strip. All three are listed because the Rust and
/// Python lookups differ (`TMPDIR` alone, versus `TMPDIR`, `TEMP`, `TMP` in
/// order) and this stack runs both kinds of node.
///
/// The Python pair is a third kind: worse than naming host paths the node
/// cannot see, a forwarded value *displaces* the image's own. Apptainer
/// gives `--env` precedence over the image's `%environment`, so a caller
/// shell that exports `PYTHONPATH` (a ROS `setup.bash`, say) erases the
/// vendored `peppylib`/`peppygen` entries a Python container node boots
/// from: the node dies at import time with `No module named 'peppylib'`,
/// and only on machines whose shell exports one, which is why it escapes
/// local reproduction. `PYTHONHOME` fails harder still: it points the
/// container's interpreter at a host prefix, and Python cannot even find
/// its stdlib. A node that genuinely wants either var gets it deliberately,
/// via the launcher's `env_vars`.
///
/// The launch environment never holds these names, so a launcher cannot take
/// one of them from it either.
pub const NEVER_FORWARDED_ENV_KEYS: [&str; 7] = [
    "PWD",
    "OLDPWD",
    "TMPDIR",
    "TEMP",
    "TMP",
    "PYTHONPATH",
    "PYTHONHOME",
];

/// Whether `name` is one of the [`NEVER_FORWARDED_ENV_KEYS`].
/// Case-insensitive, as [`is_forbidden_env_name`] is.
pub fn is_never_forwarded_env_name(name: &str) -> bool {
    NEVER_FORWARDED_ENV_KEYS.contains(&name.trim().to_ascii_uppercase().as_str())
}

/// Why an explicitly declared environment variable cannot be given to a node.
/// Only declarations a human wrote (a launcher instance's `env_vars` and the
/// names its `env_from_launch` takes) produce this: the ambient caller
/// environment is filtered, not rejected, because it carries entries the user
/// never asked a node to see.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InvalidEnvVar {
    #[error(
        "env var name `{name}` is not a valid shell identifier: a name must start with a letter \
         or `_` and contain only letters, digits, and `_`"
    )]
    Name { name: String },
    #[error(
        "env var `{name}` is reserved: it is a dynamic-linker or shell hook that would let an \
         environment entry run code inside the node"
    )]
    Forbidden { name: String },
    #[error(
        "value of env var `{name}` contains characters a node cannot receive intact: a value may \
         hold {SAFE_ENV_VALUE_CHARACTERS} (no whitespace, quotes, or shell metacharacters)"
    )]
    Value { name: String },
    #[error(
        "env var `{name}` is never forwarded by the CLI: it names a working directory, a temp \
         dir or a Python installation of the caller's machine, so the launch environment never \
         holds it"
    )]
    NeverForwarded { name: String },
}

/// Checks one explicitly declared environment variable against the rules above.
/// Callers run this at their parse boundary so an entry that could not reach a
/// node is rejected where the user wrote it, not at spawn time with the node
/// half-deployed.
pub fn check_env_var(name: &str, value: &str) -> Result<(), InvalidEnvVar> {
    check_env_name(name)?;
    if !is_safe_env_value(value) {
        return Err(InvalidEnvVar::Value {
            name: name.to_string(),
        });
    }
    Ok(())
}

/// Checks the name of one explicitly declared environment variable: a shell
/// identifier, and not a forbidden key.
pub(crate) fn check_env_name(name: &str) -> Result<(), InvalidEnvVar> {
    if !is_valid_env_name(name) {
        return Err(InvalidEnvVar::Name {
            name: name.to_string(),
        });
    }
    if is_forbidden_env_name(name) {
        return Err(InvalidEnvVar::Forbidden {
            name: name.to_string(),
        });
    }
    Ok(())
}

/// Checks the name of a variable that an instance takes from the launch
/// environment: a name `check_env_name` accepts, which the environment of a
/// launch can hold, so not one of the [`NEVER_FORWARDED_ENV_KEYS`]. The
/// value is checked where it arrives: the CLI sends only a value
/// [`is_safe_env_value`] accepts, and the daemon counts an empty value as no
/// value.
pub fn check_launch_variable_name(name: &str) -> Result<(), InvalidEnvVar> {
    check_env_name(name)?;
    if is_never_forwarded_env_name(name) {
        return Err(InvalidEnvVar::NeverForwarded {
            name: name.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The runtime environment keeps the entries it names, with their
    /// values, and drops every other one: an application input, a variable
    /// of another case, and a name that is not text.
    #[test]
    fn the_runtime_environment_holds_its_names_and_no_other_entry() {
        let entry = |name: &str, value: &str| (OsString::from(name), OsString::from(value));
        let environment = vec![
            entry("PATH", "/usr/local/bin:/usr/bin"),
            entry("GEMINI_API_KEY", "sentinel-daemon-key"),
            entry("HOME", "/home/robot"),
            entry("path", "/lowercase/is/another/variable"),
            entry("AWS_SECRET_ACCESS_KEY", "sentinel-daemon-secret"),
            entry("https_proxy", "http://proxy.lan:3128"),
            entry("APPTAINERENV_GEMINI_API_KEY", "sentinel-daemon-key"),
            entry("LD_LIBRARY_PATH", "/opt/lib"),
        ];

        assert_eq!(
            runtime_environment_of(environment),
            vec![
                entry("PATH", "/usr/local/bin:/usr/bin"),
                entry("HOME", "/home/robot"),
                entry("https_proxy", "http://proxy.lan:3128"),
            ]
        );
    }

    /// No name of the runtime environment is one a launcher refuses or one
    /// that turns an entry into code inside the node, and each is listed
    /// once.
    #[test]
    fn the_runtime_environment_names_no_injection_hook() {
        let names: Vec<&str> = MACHINE_ENV_KEYS
            .into_iter()
            .chain(NETWORK_ENV_KEYS)
            .collect();
        for name in &names {
            assert!(is_runtime_env_name(name), "`{name}`");
            assert!(is_valid_env_name(name), "`{name}`");
            assert!(!is_forbidden_env_name(name), "`{name}`");
        }
        let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len());
    }

    /// A container node takes the proxies of the machine and no other entry:
    /// no path of the machine, no application input, and no proxy whose
    /// value a container cannot receive intact.
    #[test]
    fn a_container_takes_the_network_entries_of_the_runtime_environment() {
        let entry = |name: &str, value: &str| (OsString::from(name), OsString::from(value));
        let environment = vec![
            entry("PATH", "/usr/local/bin:/usr/bin"),
            entry("HTTPS_PROXY", "http://proxy.lan:3128"),
            entry("GEMINI_API_KEY", "sentinel-daemon-key"),
            entry("no_proxy", "localhost,127.0.0.1,.lan"),
            entry("HTTP_PROXY", "http://proxy.lan:3128/$(id)"),
            entry("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt"),
        ];

        assert_eq!(
            network_environment_of(environment),
            vec![
                ("HTTPS_PROXY".to_owned(), "http://proxy.lan:3128".to_owned()),
                ("no_proxy".to_owned(), "localhost,127.0.0.1,.lan".to_owned()),
            ]
        );
    }

    #[test]
    fn env_names_must_be_shell_identifiers() {
        for name in [
            "PATH",
            "_underscore",
            "ESP32_DEVICE",
            "PEPPY_RUNTIME_CONFIG",
            "X1",
        ] {
            assert!(is_valid_env_name(name), "`{name}` should be valid");
        }
        // `BASH_FUNC_foo%%` is how bash exports a shell function; the rest are
        // the punctuation other tooling puts in keys.
        for name in [
            "",
            "1foo",
            "BASH_FUNC_foo%%",
            "foo bar",
            "foo.bar",
            "foo(",
            " PADDED",
        ] {
            assert!(!is_valid_env_name(name), "`{name}` should be rejected");
        }
    }

    #[test]
    fn env_values_must_reach_a_node_as_written() {
        // Real-world values: paths, endpoints, log filters, tokens, urls.
        for value in [
            "",
            "/dev/ttyUSB0",
            "/opt/node/.venv/bin:/usr/bin",
            "127.0.0.1:7448",
            "info,my_node=debug",
            "sentry-release=app%401.2,public_key=abc",
            "https://example.com/path",
            "42",
        ] {
            assert!(is_safe_env_value(value), "`{value}` should be accepted");
        }
        // The shell that sources them expands `$` and backticks, and reads
        // whitespace as the end of the value.
        for value in [
            "user:inference user:file_upload",
            "a\tb",
            "line1\nline2",
            "a;rm -rf /",
            "$(whoami)",
            "`id`",
            "a|b",
        ] {
            assert!(!is_safe_env_value(value), "`{value}` should be rejected");
        }
    }

    #[test]
    fn forbidden_names_are_matched_case_insensitively() {
        assert!(is_forbidden_env_name("LD_PRELOAD"));
        assert!(is_forbidden_env_name("ld_preload"));
        assert!(!is_forbidden_env_name("LD_PRELOADED"));
    }

    /// Each rejection names the offending variable and states its own rule, so
    /// the message a user sees points at what to change.
    #[test]
    fn check_reports_the_rule_that_failed() {
        assert_eq!(
            check_env_var("has-dash", "ok"),
            Err(InvalidEnvVar::Name {
                name: "has-dash".to_string()
            })
        );
        assert_eq!(
            check_env_var("LD_PRELOAD", "/tmp/evil.so"),
            Err(InvalidEnvVar::Forbidden {
                name: "LD_PRELOAD".to_string()
            })
        );
        assert_eq!(
            check_env_var("GREETING", "hello world"),
            Err(InvalidEnvVar::Value {
                name: "GREETING".to_string()
            })
        );
        assert_eq!(check_env_var("ESP32_DEVICE", "/dev/ttyUSB0"), Ok(()));
    }

    /// A launch variable follows the name rules of `env_vars`, and is no
    /// name that the forwarded environment of a launch can never hold.
    #[test]
    fn a_launch_variable_name_is_one_the_launch_environment_can_hold() {
        assert_eq!(check_launch_variable_name("GEMINI_API_KEY"), Ok(()));
        assert_eq!(
            check_launch_variable_name("has-dash"),
            Err(InvalidEnvVar::Name {
                name: "has-dash".to_string()
            })
        );
        assert_eq!(
            check_launch_variable_name("LD_PRELOAD"),
            Err(InvalidEnvVar::Forbidden {
                name: "LD_PRELOAD".to_string()
            })
        );
        for name in NEVER_FORWARDED_ENV_KEYS
            .iter()
            .map(ToString::to_string)
            .chain(["pythonpath".to_string()])
        {
            assert_eq!(
                check_launch_variable_name(&name),
                Err(InvalidEnvVar::NeverForwarded { name: name.clone() }),
                "`{name}` is never forwarded"
            );
        }
    }
}
