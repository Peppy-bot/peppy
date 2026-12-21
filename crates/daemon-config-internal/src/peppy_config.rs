//! Global daemon configuration read from `~/.peppy/conf/peppy_config.json5`.
//!
//! This is the single user-facing switch for the messaging topology. The daemon
//! reads it ONCE at startup (see `peppy service serve`), creating the file from the
//! bundled default template if it is missing, and applies the result to its own
//! core-node session and to every node it spawns. Editing the file takes effect
//! after a daemon restart.
//!
//! A well-formed file that omits settings (typically one written by an older
//! peppy before a new knob existed) is completed in place where the text
//! scanner can safely locate the insertion point. Missing entries are appended
//! with their default values and explanatory comments. Any omission the scanner
//! cannot safely splice is named in a warning and remains defaulted in memory.
//! The user's own values, comments, and unknown root-level keys are otherwise
//! preserved byte-for-byte (see [`completion`]); when appending defaults,
//! completion may add a structural separator comma after the prior final entry.
//! Each setting added this way is logged at info level, so the first start after
//! a peppy upgrade shows exactly which new settings appeared in the file.
//!
//! A non-empty `PEPPY_CONFIG` environment variable bypasses that on-disk flow.
//! Its value is tried first as a config file path and then, if the file cannot
//! be read, as an inline JSON5 document. An override is read-only: peppy never
//! creates, completes, or rewrites either source, and any invalid or incomplete
//! source fails loud.
//!
//! Unlike `repositories.json5`, a malformed `peppy_config.json5` fails loud at
//! startup ([`load_or_create`] returns `Err`) instead of falling back to
//! defaults: the topology and buffer sizes determine the whole mesh's routing
//! model and backpressure, so a hand-edited typo must surface immediately rather
//! than silently reverting to the peer topology. A malformed file is never
//! rewritten.

mod completion;
mod otlp_endpoint;
mod packages_base_url;
mod publish_repository;
mod setting;
mod severity;

pub use otlp_endpoint::OtlpEndpoint;
pub use packages_base_url::PackagesBaseUrl;
pub use severity::{OtlpMinSeverity, Severity};

use crate::consts::PeppyDirs;
use crate::error::{Error, ParsingError, Result};
use crate::launcher::LaunchVariable;
use config::atomic_write::publish_atomic;
use config::consts::{ALLOWED_CONFIG_CHARS, PEPPY_CONFIG_ENV};
use config::peppy_config::{
    DEFAULT_DAEMON_GRACE_SECS, DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE, DEFAULT_SHUTDOWN_GRACE_SECS,
    DEFAULT_STANDARD_BUFFER_SIZE, SubscriberBufferConfig,
};
use config::runtime::MAX_CORE_NODE_NAME_LEN;
use core_node_api::encoding::OciRepository;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

/// File name of the global daemon config under `~/.peppy/conf`.
pub(crate) const PEPPY_CONFIG_FILE: &str = "peppy_config.json5";

/// The backend resource-server URL for this build: the dev backend in debug
/// builds, the prod backend in release builds. The single source of truth
/// for both the seeded `resource_servers` block and the built-in fallback the
/// `peppy platform` commands resolve when no `--api-url` /
/// `PEPPY_API_URL` override is given.
#[cfg(debug_assertions)]
pub const DEFAULT_API_URL: &str = "https://api.dev.peppy.bot";
#[cfg(not(debug_assertions))]
pub const DEFAULT_API_URL: &str = "https://api.peppy.bot";

/// Minimum accepted grace period, in seconds. Must comfortably exceed the
/// heartbeat interval and the router-watchdog restart window so a brief daemon
/// blip never trips a node's watchdog.
pub(crate) const MIN_DAEMON_GRACE_SECS: u64 = 30;
/// Cadence, in seconds, of the daemon-liveness heartbeat each spawned node's
/// watchdog listens for (published by the daemon; see
/// `core_node::services::clock::publish_daemon_heartbeat`). Defined next to
/// `MIN_DAEMON_GRACE_SECS` so the invariant between them is enforced where
/// both values live.
pub const DAEMON_HEARTBEAT_INTERVAL_SECS: u64 = 5;
// Compile-time guard on the watchdog's false-trip margin: even several missed
// beats must fit inside the smallest accepted grace period.
const _: () = assert!(MIN_DAEMON_GRACE_SECS >= 3 * DAEMON_HEARTBEAT_INTERVAL_SECS);

/// Minimum accepted cooperative-shutdown grace period, in seconds. At least 1 so
/// the cooperative shutdown signal is actually given a chance to land before the
/// force-kill (a 0 would cancel the in-flight send and amount to an immediate
/// SIGKILL).
pub(crate) const MIN_SHUTDOWN_GRACE_SECS: u64 = 1;

// The bundled default config, written verbatim on first create so its comments
// survive. Kept inline (not `include_str!` from an asset file) so the template
// lives next to the completion logic that splices it and the crate needs no
// sibling asset directory.
//
// The template is split into one snippet per entry so `completion` can splice a
// missing section or field (comments included) into a user's existing file. The
// numeric values are spliced in from the `DEFAULT_*` constants at compile time
// via `concatcp!`, so neither the template nor a spliced snippet can drift from
// the serde `Default` impls the parser falls back to when an entry is absent.

/// Comment block at the top of the bundled config file.
const TEMPLATE_HEADER: &str = r"// Daemon settings are read once at startup, so edits to them take effect only
// after restart. resource_servers is refreshed by each CLI authentication command.
";

/// The `core_node_name` entry with its explanatory comment. Spelled out as an
/// explicit `null` (parsed as `None` → derive the default) rather than
/// omitting the key: completion treats a `null` entry as present, so splicing
/// this snippet into an older file is idempotent.
const CORE_NODE_NAME_SECTION_SNIPPET: &str = const_format::concatcp!(
    r"  // Fixed name for this daemon's core node, or null to derive a
  // machine-specific default (cn-...). Names must be unique across all
  // daemons reachable over the same router/federation: a daemon whose name is
  // already in use refuses to boot. At most ",
    MAX_CORE_NODE_NAME_LEN,
    r#" characters from
  // ""#,
    ALLOWED_CONFIG_CHARS,
    r#"".
  // `peppy service serve --core-node-name` overrides this for one run.
  core_node_name: null,
"#
);

/// The `honez.managed.local_nodes_topology` entry with its explanatory comment,
/// indented for the `managed` block.
const LOCAL_NODES_TOPOLOGY_FIELD_SNIPPET: &str = r#"      // How the nodes on this machine exchange data with each other.
      //   "peer"   - Honez peer sessions with gossip: local nodes form direct
      //              peer-to-peer links and data stops relaying through the
      //              router. Peer sessions listen on all interfaces (honez 1.10
      //              gossips only non-loopback locators, so a loopback listener
      //              would never be advertised and no direct link could form),
      //              which makes the listener reachable from the network.
      //   "router" - gossip off: all traffic relays through the central honezd
      //              router, and node sessions open no listener at all.
      // Traffic to and from other machines relays through the local honezd router
      // and its federation regardless of this setting.
      // Container nodes in a separate network namespace (Lima on macOS) always use
      // the router path regardless of this setting.
      local_nodes_topology: "peer",
"#;

/// The `honez.managed.subscriber_buffers.standard_buffer_size` entry, indented
/// for the `subscriber_buffers` block.
const STANDARD_BUFFER_FIELD_SNIPPET: &str = const_format::concatcp!(
    "        standard_buffer_size: ",
    DEFAULT_STANDARD_BUFFER_SIZE,
    ",\n"
);

/// The `honez.managed.subscriber_buffers.high_throughput_buffer_size` entry,
/// indented for the `subscriber_buffers` block.
const HIGH_THROUGHPUT_BUFFER_FIELD_SNIPPET: &str = const_format::concatcp!(
    "        high_throughput_buffer_size: ",
    DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE,
    ",\n"
);

/// The whole `honez.managed.subscriber_buffers` block with its explanatory
/// comment.
const SUBSCRIBER_BUFFERS_SECTION_SNIPPET: &str = const_format::concatcp!(
    r"      // Subscriber channel buffer sizes (number of in-flight messages) per QoS
      // tier, used by local node sessions in both managed topologies. They matter
      // most in peer mode, where no router relay buffers between a publisher and
      // a subscriber. Defaults match peppy's built-in behavior; only edit to tune
      // backpressure.
      subscriber_buffers: {
",
    STANDARD_BUFFER_FIELD_SNIPPET,
    HIGH_THROUGHPUT_BUFFER_FIELD_SNIPPET,
    "      },\n"
);

/// The `lifecycle.daemon_grace_secs` entry with its comment, indented for the
/// `lifecycle` block.
const DAEMON_GRACE_FIELD_SNIPPET: &str = const_format::concatcp!(
    r"    // Node lifecycle knobs. `daemon_grace_secs` is the grace period a spawned node
    // waits, after the daemon's heartbeat goes silent, before shutting itself down
    // to avoid orphaning.
    daemon_grace_secs: ",
    DEFAULT_DAEMON_GRACE_SECS,
    ",\n"
);

/// The `lifecycle.shutdown_grace_secs` entry with its comment, indented for the
/// `lifecycle` block.
const SHUTDOWN_GRACE_FIELD_SNIPPET: &str = const_format::concatcp!(
    r"    // How long a clean shutdown (ctrl+C / `systemctl stop`) and `peppy node
    // stop` wait for a node to exit cooperatively before force-killing its
    // process group. Seconds; minimum 1. A robot node uses this window to park
    // actuators and release hardware before it is killed.
    shutdown_grace_secs: ",
    DEFAULT_SHUTDOWN_GRACE_SECS,
    ",\n"
);

/// The whole `lifecycle` block.
const LIFECYCLE_SECTION_SNIPPET: &str = const_format::concatcp!(
    "  lifecycle: {\n",
    DAEMON_GRACE_FIELD_SNIPPET,
    "\n",
    SHUTDOWN_GRACE_FIELD_SNIPPET,
    "  },\n"
);

/// The `pypi_mirror` entry with its explanatory comment. Spelled out as an
/// explicit `null` (parsed as `None`, no mirror) for the same reason as
/// [`CORE_NODE_NAME_SECTION_SNIPPET`].
const PYPI_MIRROR_SECTION_SNIPPET: &str = r#"  // Packages base URL of a PyPI mirror, or null. When set, Python node builds
  // download the PyPI files that their uv.lock pins from this mirror, and a file
  // the mirror does not have still comes from files.pythonhosted.org. uv checks
  // every file against the sha256 in the lock. Example:
  // "https://pypi.tuna.tsinghua.edu.cn/packages/".
  pypi_mirror: null,
"#;

/// The `publish_repository` entry with its explanatory comment. Spelled out
/// as an explicit `null` (parsed as `None`, nothing to publish to) for the
/// same reason as [`CORE_NODE_NAME_SECTION_SNIPPET`].
const PUBLISH_REPOSITORY_SECTION_SNIPPET: &str = r#"  // The OCI repository that `peppy node publish` and `peppy stack build
  // --publish` push the .sif of container nodes to, for example
  // "oci://ghcr.io/acme/peppy-nodes", or null to publish nothing.
  publish_repository: null,
"#;

/// The `otlp_endpoint` entry with its explanatory comment. Spelled out as an
/// explicit `null` (parsed as `None`, no export) for the same reason as
/// [`CORE_NODE_NAME_SECTION_SNIPPET`].
const OTLP_ENDPOINT_SECTION_SNIPPET: &str = r#"  // OTLP/HTTP URL of an OpenTelemetry collector or an intake, or null. When set,
  // the daemon exports the launch, add, build, run and stack logs to
  // <otlp_endpoint>/v1/logs, or to the URL as written when its path already
  // ends in /v1/logs. Request headers, such as an API key, go in
  // ~/.peppy/conf/otlp_headers.json5. Example: "http://localhost:4318".
  otlp_endpoint: null,
"#;

/// The `machine_certificate` entry with its explanatory comment. Spelled out
/// as an explicit `null` (parsed as `None`, the platform certificate of an
/// enrolled machine) for the same reason as [`CORE_NODE_NAME_SECTION_SNIPPET`].
const MACHINE_CERTIFICATE_SECTION_SNIPPET: &str = r#"  // The certificate of this machine from a CA of the operator of its federation,
  // or null. The daemons of a federation prove their calls to each other with
  // it; null uses the platform certificate of an enrolled machine. Absolute
  // paths, example: { trust_anchor: "/etc/peppy/ca.crt", certificate:
  // "/etc/peppy/machine.crt", private_key: "/etc/peppy/machine.key" }.
  machine_certificate: null,
"#;

/// The `launch_variables_from_environment` entry with its explanatory comment.
/// Spelled out as an explicit empty list, the default, for the same reason as
/// [`CORE_NODE_NAME_SECTION_SNIPPET`].
const LAUNCH_VARIABLES_FROM_ENVIRONMENT_SECTION_SNIPPET: &str = r#"  // Launch variables this daemon gives the instances it runs, by name, from its
  // own environment at start, or [] for none. An instance gets the value of
  // each one that it takes and that its launch does not give it, so a node
  // on a machine other than the coordinator can still get its key. Nothing
  // else of the daemon's environment reaches a node. Example:
  // ["GEMINI_API_KEY"].
  launch_variables_from_environment: [],
"#;

/// The `otlp_min_severity` entry with its explanatory comment. Spelled out as
/// an explicit `null` (parsed as `None`, every line) for the same reason as
/// [`CORE_NODE_NAME_SECTION_SNIPPET`].
const OTLP_MIN_SEVERITY_SECTION_SNIPPET: &str = r#"  // Lowest severity the daemon exports, or null to export every line. One of
  // "trace", "debug", "info", "warn". A line below it stays in its log file
  // only. A line that prints no level is always exported.
  otlp_min_severity: null,
"#;

/// The `resource_servers.api` entry, indented for the `resource_servers` block.
const API_FIELD_SNIPPET: &str = const_format::concatcp!("    api: \"", DEFAULT_API_URL, "\",\n");

/// The whole `resource_servers` block with its explanatory comment. Only the
/// CLI auth commands read this URL; the daemon ignores it but seeds and
/// completes the block like every other knob.
const RESOURCE_SERVERS_SECTION_SNIPPET: &str = const_format::concatcp!(
    r"  // Backend resource-server URL the `peppy platform` commands talk to. Baked in
  // at compile time (the dev backend in debug builds, prod in release);
  // --api-url / PEPPY_API_URL override it at runtime.
  resource_servers: {
",
    API_FIELD_SNIPPET,
    "  },\n"
);

/// The whole `honez.managed` block. Every child setting is meaningful only
/// while peppy owns the router process.
const MANAGED_SECTION_SNIPPET: &str = const_format::concatcp!(
    r"    // Settings peppy can only honor because it owns the router process. Replace
    // this whole block with `external` to use your own router.
    managed: {
",
    LOCAL_NODES_TOPOLOGY_FIELD_SNIPPET,
    "\n",
    SUBSCRIBER_BUFFERS_SECTION_SNIPPET,
    "    },\n"
);

/// The whole `honez` block, composed from its child snippets exactly like the
/// template composes the top-level sections, so a splice into a partial `honez`
/// block matches what a fresh template spells out.
const HONEZ_SECTION_SNIPPET: &str = const_format::concatcp!(
    r#"  // The honez messaging transport. Configure exactly one of two blocks:
  //   managed:  peppy starts, monitors, restarts, and stops its bundled
  //             honezd router, and every knob inside `managed` applies.
  //   external: you run the router and peppy only dials it; peppy never
  //             starts, reconfigures, restarts, stops, or federates it,
  //             local nodes always relay through it, and the managed knobs
  //             do not exist. Spelled, in place of `managed`, as:
  //               external: { endpoint: "tcp/<host>:<port>" },
  honez: {
"#,
    MANAGED_SECTION_SNIPPET,
    "  },\n"
);

/// The full bundled default config, composed from the snippets above.
const DEFAULT_PEPPY_CONFIG_TEMPLATE: &str = const_format::concatcp!(
    TEMPLATE_HEADER,
    "{\n",
    CORE_NODE_NAME_SECTION_SNIPPET,
    "\n",
    HONEZ_SECTION_SNIPPET,
    "\n",
    LIFECYCLE_SECTION_SNIPPET,
    "\n",
    PYPI_MIRROR_SECTION_SNIPPET,
    "\n",
    PUBLISH_REPOSITORY_SECTION_SNIPPET,
    "\n",
    OTLP_ENDPOINT_SECTION_SNIPPET,
    "\n",
    OTLP_MIN_SEVERITY_SECTION_SNIPPET,
    "\n",
    MACHINE_CERTIFICATE_SECTION_SNIPPET,
    "\n",
    LAUNCH_VARIABLES_FROM_ENVIRONMENT_SECTION_SNIPPET,
    "\n",
    RESOURCE_SERVERS_SECTION_SNIPPET,
    "}\n"
);

/// The messaging topology of the nodes local to this machine.
///
/// `Peer` keeps gossip on so co-located nodes form direct peer-to-peer links;
/// `Router` turns gossip off so every node routes through the central
/// `honezd` and opens no listener. Peer sessions bind the wildcard address:
/// honez 1.10 gossips only non-loopback locators, so a loopback listener
/// would never be advertised and no direct link could form. The wildcard
/// bind makes the peer listener reachable from the network (the honez
/// transport is unauthenticated, like the router's own listener).
/// Cross-machine traffic still relays through the routers and their
/// federation; the workspace namespace isolates what any link may carry. The
/// `gossip()` mapping is the single source of truth tying this user-facing
/// choice to the `DiscoveryConfig.gossip` flag the sessions actually read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalNodesTopology {
    #[default]
    Peer,
    Router,
}

impl LocalNodesTopology {
    /// `LocalNodesTopology` to gossip mapping: peer enables gossip, router disables it.
    pub fn gossip(self) -> bool {
        matches!(self, Self::Peer)
    }
}

/// Node lifecycle knobs. `daemon_grace_secs` is the grace period a spawned node
/// waits, after the daemon's heartbeat goes silent, before shutting itself down
/// to avoid orphaning. A clean ctrl+C / `systemctl stop` is immediate and does
/// not consult this value; it only governs an uncatchable daemon death.
///
/// `#[serde(default)]` fills any field a partial `lifecycle` block omits from
/// [`LifecycleConfig::default`], matching the `SubscriberBufferConfig` pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifecycleConfig {
    pub daemon_grace_secs: u64,
    /// Cooperative-shutdown grace period, in seconds: how long a clean daemon
    /// shutdown and `peppy node stop` wait for a node to exit on its own before
    /// force-killing its process group. Unlike `daemon_grace_secs` (the
    /// uncatchable-death watchdog), this governs the catchable/explicit stop
    /// paths.
    pub shutdown_grace_secs: u64,
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        Self {
            daemon_grace_secs: DEFAULT_DAEMON_GRACE_SECS,
            shutdown_grace_secs: DEFAULT_SHUTDOWN_GRACE_SECS,
        }
    }
}

/// The backend resource server the CLI auth commands talk to. The endpoint
/// paths (`/cli/auth-config`, `/me`, `/logout`) are appended by the caller; `api`
/// holds only the base URL. A single URL, baked in per build: there is no
/// dev/prod selection at runtime, so the file stores exactly the build's
/// backend ([`DEFAULT_API_URL`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceServers {
    pub api: String,
}

impl Default for ResourceServers {
    fn default() -> Self {
        Self {
            api: DEFAULT_API_URL.to_string(),
        }
    }
}

/// Characters reserved by the Honez locator grammar (config, metadata, and
/// fragment delimiters), rejected wherever Peppy embeds text into a locator.
const RESERVED_LOCATOR_DELIMITERS: [char; 3] = ['#', ';', '='];

/// Parsed, syntax-checked `<scheme>/<host>:<port>` endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParsedEndpoint<'a> {
    /// Host without IPv6 brackets.
    pub host: &'a str,
    pub port: u16,
}

/// Parses the deliberately narrow locator surface supported for a dial
/// endpoint, in the caller-supplied transport scheme. Wildcard hosts are
/// rejected because they are only valid for listening, which Peppy never
/// configures here. This is syntax-only: hostnames are never resolved.
pub(crate) fn parse_endpoint<'a>(
    endpoint: &'a str,
    expected_scheme: &str,
) -> std::result::Result<ParsedEndpoint<'a>, String> {
    if endpoint.is_empty() {
        return Err("must not be empty".to_string());
    }
    if endpoint.trim() != endpoint {
        return Err("must not contain leading or trailing whitespace".to_string());
    }

    let expected_prefix = format!("{expected_scheme}/");
    let Some(address) = endpoint.strip_prefix(&expected_prefix) else {
        return Err(format!(
            "must use the {expected_scheme}/<host>:<port> locator form"
        ));
    };
    if address.contains('?') || address.contains(RESERVED_LOCATOR_DELIMITERS) {
        return Err("metadata and endpoint configuration are not supported".to_string());
    }

    let (host, port) = split_endpoint_host_port(address)?;
    let host = check_dial_host(host)?;
    let Some(port) = parse_dial_port(port) else {
        return Err("port must be an integer from 1 through 65535".to_string());
    };
    Ok(ParsedEndpoint { host, port })
}

/// The host of a dial endpoint, by the form it is written in.
#[derive(Debug, Clone, Copy)]
enum EndpointHost<'a> {
    /// Written in brackets, which only an IPv6 address may use. Holds the
    /// text between the brackets.
    Bracketed(&'a str),
    /// Written bare: a hostname or an IPv4 address.
    Plain(&'a str),
}

fn split_endpoint_host_port(
    address: &str,
) -> std::result::Result<(EndpointHost<'_>, &str), String> {
    if let Some(bracketed) = address.strip_prefix('[') {
        let Some(close) = bracketed.find(']') else {
            return Err("IPv6 addresses must be enclosed in matching brackets".to_string());
        };
        let host = &bracketed[..close];
        let suffix = &bracketed[close + 1..];
        let Some(port) = suffix.strip_prefix(':') else {
            return Err("must include a port after the host".to_string());
        };
        if port.contains(':') {
            return Err("must contain exactly one port".to_string());
        }
        return Ok((EndpointHost::Bracketed(host), port));
    }

    let Some((host, port)) = address.rsplit_once(':') else {
        return Err("must include a host and port".to_string());
    };
    if host.contains(':') {
        return Err("IPv6 addresses must be enclosed in brackets".to_string());
    }
    Ok((EndpointHost::Plain(host), port))
}

/// Checks that `host` names a machine peppy can dial, and returns it
/// without brackets.
fn check_dial_host(host: EndpointHost<'_>) -> std::result::Result<&str, String> {
    match host {
        EndpointHost::Bracketed("") | EndpointHost::Plain("") => {
            Err("host must not be empty".to_string())
        }
        EndpointHost::Bracketed(address) => check_bracketed_dial_host(address),
        EndpointHost::Plain(host) => check_plain_dial_host(host),
    }
}

fn check_bracketed_dial_host(host: &str) -> std::result::Result<&str, String> {
    let address = host
        .parse::<Ipv6Addr>()
        .map_err(|_| "bracketed host must be a valid IPv6 address".to_string())?;
    if address.is_unspecified() {
        return Err(
            "host must be dialable; the wildcard address [::] is only valid for listening"
                .to_string(),
        );
    }
    Ok(host)
}

fn check_plain_dial_host(host: &str) -> std::result::Result<&str, String> {
    if let Ok(address) = host.parse::<Ipv4Addr>() {
        if address.is_unspecified() {
            return Err("host must be dialable; 0.0.0.0 is only valid for listening".to_string());
        }
        return Ok(host);
    }
    if host
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return Err("host is not a valid IPv4 address".to_string());
    }
    if host == "*" {
        return Err("host must be dialable; * is only valid for listening".to_string());
    }
    let hostname = host.trim_suffix('.');
    if host.len() > 253
        || hostname.ends_with('.')
        || hostname.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err("host must be a valid hostname or IP address".to_string());
    }
    Ok(host)
}

/// The port of a dial endpoint: decimal digits only, without a sign, from 1
/// through 65535.
fn parse_dial_port(port: &str) -> Option<u16> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = port.parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    Some(port)
}

/// Settings peppy can honor only while it owns the bundled router process.
/// `#[serde(default)]` fills fields omitted from a partial `managed` block.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ManagedHonezConfig {
    pub local_nodes_topology: LocalNodesTopology,
    #[serde(deserialize_with = "deserialize_subscriber_buffers")]
    pub subscriber_buffers: SubscriberBufferConfig,
}

/// The operator-run router peppy dials without managing its process,
/// configuration, topology, or federation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalHonezConfig {
    pub endpoint: String,
}

/// The files of a machine certificate that the operator of a federation
/// gives, each an absolute path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachineCertificatePaths {
    /// The CA of the operator, PEM: the daemon checks the certificates of the
    /// other machines against it.
    pub trust_anchor: PathBuf,
    /// The certificate of this machine, PEM, then the certificates above it.
    /// Its common name is the core node of this machine.
    pub certificate: PathBuf,
    /// The PKCS#8 private key of the certificate, PEM.
    pub private_key: PathBuf,
}

/// The `honez` section holds exactly one transport mode. Managed-only knobs
/// exist only because peppy owns the bundled router. External mode always
/// relays local nodes through the operator's router and leaves its federation
/// to the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HonezConfig {
    Managed(ManagedHonezConfig),
    External(ExternalHonezConfig),
}

impl Default for HonezConfig {
    fn default() -> Self {
        Self::Managed(ManagedHonezConfig::default())
    }
}

impl<'de> Deserialize<'de> for HonezConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Preserve a present `null` as a value so block presence, not payload
        // validity, selects the variant and the payload receives the proper
        // variant-specific error.
        fn present_value<'de, D>(
            deserializer: D,
        ) -> std::result::Result<Option<serde_json::Value>, D::Error>
        where
            D: Deserializer<'de>,
        {
            serde_json::Value::deserialize(deserializer).map(Some)
        }

        #[derive(Deserialize)]
        struct Wire {
            #[serde(default, deserialize_with = "present_value")]
            managed: Option<serde_json::Value>,
            #[serde(default, deserialize_with = "present_value")]
            external: Option<serde_json::Value>,
            #[serde(flatten)]
            fields: BTreeMap<String, serde_json::Value>,
        }

        let wire = Wire::deserialize(deserializer)?;
        if let Some(field) = wire.fields.keys().next() {
            return Err(serde::de::Error::custom(format!(
                "unknown field `honez.{field}`; honez holds exactly one of `managed` or `external`"
            )));
        }

        match (wire.managed, wire.external) {
            (Some(_), Some(_)) => Err(serde::de::Error::custom(
                "honez.managed and honez.external are mutually exclusive; configure exactly one",
            )),
            (Some(managed), None) => serde_json::from_value(managed)
                .map(Self::Managed)
                .map_err(|error| serde::de::Error::custom(format!("honez.managed: {error}"))),
            (None, Some(external)) => parse_external_honez(external)
                .map(Self::External)
                .map_err(serde::de::Error::custom),
            (None, None) => Ok(Self::default()),
        }
    }
}

fn parse_external_honez(
    value: serde_json::Value,
) -> std::result::Result<ExternalHonezConfig, String> {
    let serde_json::Value::Object(mut fields) = value else {
        return Err(
            "honez.external must be a block like { endpoint: \"tcp/<host>:<port>\" }".to_string(),
        );
    };
    let endpoint = fields.remove("endpoint");
    if let Some(field) = fields.keys().next() {
        return Err(format!("unknown field `honez.external.{field}`"));
    }
    match endpoint {
        Some(serde_json::Value::String(endpoint)) => Ok(ExternalHonezConfig { endpoint }),
        Some(_) => Err("honez.external.endpoint must be a string".to_string()),
        None => Err("honez.external.endpoint is required".to_string()),
    }
}

/// Deserializes `machine_certificate`: `null`, or the block of its three
/// absolute paths. A relative, missing or unknown field fails the load with
/// its name.
fn deserialize_machine_certificate<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<MachineCertificatePaths>, D::Error>
where
    D: Deserializer<'de>,
{
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Null => Ok(None),
        value => parse_machine_certificate(value)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn parse_machine_certificate(
    value: serde_json::Value,
) -> std::result::Result<MachineCertificatePaths, String> {
    const BLOCK: &str = "machine_certificate";
    let serde_json::Value::Object(mut fields) = value else {
        return Err(format!(
            "{BLOCK} must be a block like {{ trust_anchor: \"/etc/peppy/ca.crt\", certificate: \
             \"/etc/peppy/machine.crt\", private_key: \"/etc/peppy/machine.key\" }}"
        ));
    };
    let mut path = |field: &str| -> std::result::Result<PathBuf, String> {
        match fields.remove(field) {
            Some(serde_json::Value::String(path)) if Path::new(&path).is_absolute() => {
                Ok(PathBuf::from(path))
            }
            Some(serde_json::Value::String(path)) => Err(format!(
                "{BLOCK}.{field} must be an absolute path, not `{path}`"
            )),
            Some(_) => Err(format!("{BLOCK}.{field} must be a string")),
            None => Err(format!("{BLOCK}.{field} is required")),
        }
    };
    let paths = MachineCertificatePaths {
        trust_anchor: path("trust_anchor")?,
        certificate: path("certificate")?,
        private_key: path("private_key")?,
    };
    if let Some(field) = fields.keys().next() {
        return Err(format!("unknown field `{BLOCK}.{field}`"));
    }
    Ok(paths)
}

impl HonezConfig {
    /// Whether local node sessions may discover each other directly.
    pub fn gossip(&self) -> bool {
        match self {
            Self::Managed(config) => config.local_nodes_topology.gossip(),
            Self::External(_) => false,
        }
    }

    /// Subscriber buffers for local sessions under either managed topology.
    /// External mode always uses the built-in defaults because this tuning is
    /// managed-only.
    pub fn subscriber_buffers(&self) -> SubscriberBufferConfig {
        match self {
            Self::Managed(config) => config.subscriber_buffers,
            Self::External(_) => SubscriberBufferConfig::default(),
        }
    }

    /// The full Honez locator peppy should dial in external mode.
    pub fn external_endpoint(&self) -> Option<&str> {
        match self {
            Self::Managed(_) => None,
            Self::External(config) => Some(&config.endpoint),
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::Managed(config) => {
                let buffer_sizes = [
                    (
                        "standard_buffer_size",
                        config.subscriber_buffers.standard_buffer_size,
                    ),
                    (
                        "high_throughput_buffer_size",
                        config.subscriber_buffers.high_throughput_buffer_size,
                    ),
                ];
                for (field, value) in buffer_sizes {
                    if value == 0 {
                        return Err(cannot_parse_config(format!(
                            "invalid honez.managed.subscriber_buffers.{field}: must be > 0"
                        )));
                    }
                }
                Ok(())
            }
            Self::External(config) => {
                parse_endpoint(&config.endpoint, "tcp").map_err(|error| {
                    cannot_parse_config(format!("invalid honez.external.endpoint: {error}"))
                })?;
                Ok(())
            }
        }
    }
}

/// Deserializes the shared [`SubscriberBufferConfig`] through a strict local wire
/// type so typos in this user-edited file cannot silently fall back to defaults.
fn deserialize_subscriber_buffers<'de, D>(
    deserializer: D,
) -> std::result::Result<SubscriberBufferConfig, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Wire {
        standard_buffer_size: usize,
        high_throughput_buffer_size: usize,
    }

    impl Default for Wire {
        fn default() -> Self {
            let defaults = SubscriberBufferConfig::default();
            Self {
                standard_buffer_size: defaults.standard_buffer_size,
                high_throughput_buffer_size: defaults.high_throughput_buffer_size,
            }
        }
    }

    let wire = Wire::deserialize(deserializer)?;
    Ok(SubscriberBufferConfig {
        standard_buffer_size: wire.standard_buffer_size,
        high_throughput_buffer_size: wire.high_throughput_buffer_size,
    })
}

/// The whole `peppy_config.json5` document. Every field is serde-defaulted so a
/// partial file still parses. A key that this document does not have fails the
/// load and the message names it, as in the section `honez`: a section under a
/// name that peppy does not read would otherwise be dropped with no word, and
/// the daemon would run on the defaults of that section.
///
/// Every DEFAULTED field must also serialize under `Default` (no
/// `skip_serializing_if`): the schema-coverage pin in `completion` enumerates
/// those settings by serializing this struct's default value, and a field it
/// cannot see would escape the guarantee that older files gain every new
/// default on upgrade. Required fields that exist only in a non-default tagged
/// variant (currently `honez.external.endpoint`) are pinned separately and
/// deliberately are not invented by completion.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeppyConfig {
    /// Fixed core-node name for this daemon; `None` (the template's explicit
    /// `null`) derives the machine-specific default. Checked by `validate`
    /// (`Name` charset + [`MAX_CORE_NODE_NAME_LEN`]) so an invalid name fails
    /// at load time instead of panicking when the core node boots.
    #[serde(default)]
    pub core_node_name: Option<String>,
    #[serde(default)]
    pub honez: HonezConfig,
    #[serde(default)]
    pub lifecycle: LifecycleConfig,
    /// The PyPI mirror Python node builds download the PyPI files of their
    /// `uv.lock` from; `None` (the template's explicit `null`) downloads them
    /// from PyPI. Parsed when the file is read, so a value that is not the
    /// packages base URL of a mirror fails the load.
    #[serde(
        default,
        deserialize_with = "packages_base_url::deserialize_pypi_mirror"
    )]
    pub pypi_mirror: Option<PackagesBaseUrl>,
    /// The OCI repository `peppy node publish` and `peppy stack build
    /// --publish` push the `.sif` of container nodes to; `None` (the
    /// template's explicit `null`) publishes nothing. Parsed when the file is
    /// read, so a value that is not the URL of an OCI repository fails the
    /// load.
    #[serde(
        default,
        deserialize_with = "publish_repository::deserialize_publish_repository"
    )]
    pub publish_repository: Option<OciRepository>,
    /// The OTLP/HTTP endpoint the daemon exports its log files to; `None`
    /// (the template's explicit `null`) exports nothing. Parsed when the file
    /// is read, so a value that is not an OTLP/HTTP URL fails the load.
    #[serde(default, deserialize_with = "otlp_endpoint::deserialize_otlp_endpoint")]
    pub otlp_endpoint: Option<OtlpEndpoint>,
    /// The lowest severity the daemon exports; `None` (the template's
    /// explicit `null`) exports every line.
    #[serde(default, deserialize_with = "severity::deserialize_otlp_min_severity")]
    pub otlp_min_severity: Option<OtlpMinSeverity>,
    /// The certificate of this machine from a CA of the operator of its
    /// federation, which proves the calls of this machine to the daemons of
    /// the other machines and gives the CA that the daemon checks their calls
    /// against; `None` (the template's explicit `null`) uses the platform
    /// certificate of an enrolled machine, and gives a machine that is not
    /// enrolled no certificate.
    #[serde(default, deserialize_with = "deserialize_machine_certificate")]
    pub machine_certificate: Option<MachineCertificatePaths>,
    /// The launch variables this daemon gives the instances it runs from its
    /// own environment, by name: an instance gets the value of each one that
    /// it takes and that its launch leaves out. Empty (the default) gives
    /// none. Each name is checked as a launch variable is, so a name that no
    /// launch can give fails the load.
    #[serde(default)]
    pub launch_variables_from_environment: BTreeSet<LaunchVariable>,
    #[serde(default)]
    pub resource_servers: ResourceServers,
}

impl PeppyConfig {
    /// Rejects user-tunable fields that serde cannot constrain.
    ///
    /// Buffer sizes feed bounded channel constructors downstream: a 0 capacity
    /// panics `tokio::sync::mpsc::channel` and degrades `flume::bounded` into a
    /// rendezvous channel that stalls every send. A hand-edited 0 must fail loud
    /// at load time rather than crash or wedge a running mesh.
    fn validate(&self) -> Result<()> {
        // An explicit core-node name ends up in `Name::new(...)` when the core
        // node boots, so a value serde accepted as a plain string must be
        // checked here to fail at load time instead of at boot. One shared
        // validator, so this refusal and the CLI's and the serve flag's all
        // state the same rules in the same words.
        if let Some(name) = &self.core_node_name
            && let Err(reason) = config::runtime::CoreNodeName::new(name.as_str())
        {
            return Err(cannot_parse_config(format!(
                "{PEPPY_CONFIG_FILE}: invalid core_node_name {name:?}: {reason}"
            )));
        }

        self.honez.validate()?;

        // The grace period must comfortably exceed the heartbeat interval and a
        // router restart, or a brief daemon blip would trip every node's
        // watchdog. Reject a hand-edited too-small value loud at load time.
        if self.lifecycle.daemon_grace_secs < MIN_DAEMON_GRACE_SECS {
            return Err(cannot_parse_config(format!(
                "invalid lifecycle.daemon_grace_secs: must be >= {MIN_DAEMON_GRACE_SECS}"
            )));
        }
        if self.lifecycle.shutdown_grace_secs < MIN_SHUTDOWN_GRACE_SECS {
            return Err(cannot_parse_config(format!(
                "invalid lifecycle.shutdown_grace_secs: must be >= {MIN_SHUTDOWN_GRACE_SECS}"
            )));
        }
        Ok(())
    }
}

/// Reads the global config from `~/.peppy/conf/peppy_config.json5`, creating it
/// from the bundled default template (verbatim, so comments survive) when it
/// does not exist, and appending defaults for settings an existing file omits.
///
/// A non-empty [`PEPPY_CONFIG_ENV`] value bypasses the normal file completely.
/// The override is loaded read-only and is never created, completed, rewritten,
/// or used as a reason to touch the normal on-disk config. Invalid, incomplete,
/// or unreadable overrides return `Err`.
///
/// Read ONCE by the daemon at startup. A malformed existing file returns `Err`
/// (fail loud) rather than defaulting, since mode and buffer sizes are
/// load-bearing for the whole mesh. This intentionally differs from
/// `ensure_default_repos`, which only warns on a bad repos file.
pub fn load_or_create(peppy_dirs: &PeppyDirs) -> Result<PeppyConfig> {
    load_or_create_with_override(peppy_dirs, std::env::var_os(PEPPY_CONFIG_ENV))
}

/// Loads the `peppy_config.json5` of `peppy_dirs` as [`load_or_create`] does
/// when [`PEPPY_CONFIG_ENV`] is not set. The daemon that a service manager
/// starts reads this file, because the service gives it no such override.
pub fn load_or_create_file(peppy_dirs: &PeppyDirs) -> Result<PeppyConfig> {
    load_or_create_with_override(peppy_dirs, None)
}

/// Where the daemon reads its settings: the [`PEPPY_CONFIG_ENV`] override
/// when it is set, else the `peppy_config.json5` of `peppy_dirs`. What a
/// message about a missing setting names, so the user edits the right file.
pub fn config_source(peppy_dirs: &PeppyDirs) -> String {
    config_source_with_override(peppy_dirs, std::env::var_os(PEPPY_CONFIG_ENV))
}

fn config_source_with_override(peppy_dirs: &PeppyDirs, env_value: Option<OsString>) -> String {
    match env_value.filter(|value| !value.is_empty()) {
        Some(value) => format!("{PEPPY_CONFIG_ENV} ({})", value.to_string_lossy()),
        None => peppy_dirs
            .conf_dir()
            .join(PEPPY_CONFIG_FILE)
            .display()
            .to_string(),
    }
}

fn load_or_create_with_override(
    peppy_dirs: &PeppyDirs,
    env_value: Option<OsString>,
) -> Result<PeppyConfig> {
    if let Some(value) = env_override_source(env_value)? {
        return load_override_config(&value);
    }

    let conf_dir = peppy_dirs.conf_dir();
    fs::create_dir_all(&conf_dir)?;
    let path = conf_dir.join(PEPPY_CONFIG_FILE);

    if !path.exists() {
        // Plain write: there is no user-authored content to protect yet, and
        // it leaves the new file with normal umask-derived permissions.
        fs::write(&path, DEFAULT_PEPPY_CONFIG_TEMPLATE)?;
        tracing::info!("created {PEPPY_CONFIG_FILE} with the bundled defaults");
        // The bundled template is a compile-time invariant; a parse failure here
        // means the shipped asset is broken, not the user's file.
        let config: PeppyConfig = json5::from_str(DEFAULT_PEPPY_CONFIG_TEMPLATE).map_err(|e| {
            Error::Serialize(format!("bundled default peppy_config is invalid: {e}"))
        })?;
        config.validate()?;
        return Ok(config);
    }

    let content = fs::read_to_string(&path)?;
    let config: PeppyConfig = json5::from_str(&content)
        .map_err(|e| cannot_parse_config(format!("{}: {e}", path.display())))?;
    // serde parses any numeric field, so a hand-edited 0 buffer size survives
    // the parse above; reject it before it reaches a bounded channel downstream.
    config.validate()?;
    // Only a fully successful load may touch the user's file: a malformed or
    // invalid config errors out above with the file left byte-for-byte intact.
    complete_file_with_defaults(&path, &content, &config);
    Ok(config)
}

fn env_override_source(value: Option<OsString>) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    value.into_string().map(Some).map_err(|_| {
        cannot_parse_config(format!(
            "{PEPPY_CONFIG_ENV} is set but its value is not valid UTF-8; use a UTF-8 file path or inline JSON5 document"
        ))
    })
}

fn load_override_config(value: &str) -> Result<PeppyConfig> {
    let file_attempt = match expand_tilde(value) {
        Ok(path) => fs::read_to_string(&path)
            .map(|content| (path.clone(), content))
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) => Err(format!("{value}: {error}")),
    };

    let (content, origin, config) = match file_attempt {
        Ok((path, content)) => {
            let origin = format!("file {}", path.display());
            tracing::info!(
                "using {PEPPY_CONFIG_ENV} ({origin}); bypassing on-disk {PEPPY_CONFIG_FILE}"
            );
            let config = json5::from_str::<PeppyConfig>(&content).map_err(|error| {
                cannot_parse_config(format!("{PEPPY_CONFIG_ENV} ({origin}): {error}"))
            })?;
            (content, origin, config)
        }
        Err(file_error) => match json5::from_str::<PeppyConfig>(value) {
            Ok(config) => {
                let origin = "inline document".to_string();
                tracing::info!(
                    "using {PEPPY_CONFIG_ENV} ({origin}); bypassing on-disk {PEPPY_CONFIG_FILE}"
                );
                (value.to_string(), origin, config)
            }
            Err(inline_error) => {
                return Err(cannot_parse_config(format!(
                    "{PEPPY_CONFIG_ENV} is neither a readable config file ({file_error}) nor an inline JSON5 config ({inline_error})"
                )));
            }
        },
    };

    config
        .validate()
        .map_err(|error| prefix_override_error(error, &origin))?;
    ensure_override_spells_out_every_setting(&content, &origin)?;
    Ok(config)
}

fn cannot_parse_config(message: String) -> Error {
    Error::Parsing(ParsingError::CannotParseConfig(message))
}

fn prefix_override_error(error: Error, origin: &str) -> Error {
    match error {
        Error::Parsing(ParsingError::CannotParseConfig(message)) => {
            cannot_parse_config(format!("{PEPPY_CONFIG_ENV} ({origin}): {message}"))
        }
        other => other,
    }
}

/// Enforces the read-only override contract using the same variant-aware
/// completion table as on-disk completion. Managed overrides must spell every
/// `honez.managed` leaf; external overrides need only their required external
/// block and the settings outside `honez`.
fn ensure_override_spells_out_every_setting(content: &str, origin: &str) -> Result<()> {
    let Some(completion) = completion::complete_config_content(content) else {
        return Ok(());
    };
    let missing_paths = completion::missing_paths_in_template_order(&completion);
    Err(cannot_parse_config(format!(
        "{PEPPY_CONFIG_ENV} ({origin}): missing settings this peppy release defines: {}; {PEPPY_CONFIG_ENV} sources are never completed with defaults, so every setting must be spelled out",
        missing_paths.join(", ")
    )))
}

fn expand_tilde(path: &str) -> std::result::Result<PathBuf, String> {
    if path == "~" {
        return dirs::home_dir()
            .ok_or_else(|| "cannot resolve ~ because the home directory is unavailable".into());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return dirs::home_dir()
            .map(|home| home.join(rest))
            .ok_or_else(|| "cannot resolve ~/ because the home directory is unavailable".into());
    }
    if path.starts_with('~') {
        return Err("~user paths are not supported; use an absolute path or ~/...".into());
    }
    Ok(PathBuf::from(path))
}

/// Appends template defaults for every omitted setting whose insertion point
/// can be safely located, warns about any omission it cannot splice, and logs
/// which settings were added so a release upgrade leaves a visible trace.
///
/// Best effort by design: `config` (parsed from `content`) is already complete
/// in memory via the serde defaults, so this only improves the FILE. The result
/// must pass [`completion::verify_completion`] before anything is written; a
/// failure means a splicing bug, in which case the user's file is left
/// untouched and a warning is logged instead of taking the daemon down over a
/// cosmetic rewrite.
fn complete_file_with_defaults(path: &Path, content: &str, config: &PeppyConfig) {
    let Some(completion) = completion::complete_config_content(content) else {
        return;
    };
    if !completion.unspliceable_paths.is_empty() {
        tracing::warn!(
            "{PEPPY_CONFIG_FILE}: could not add missing settings to the file: {}; \
             continuing with the in-memory defaults",
            completion.unspliceable_paths.join(", ")
        );
    }
    if completion.added_paths.is_empty() {
        return;
    }
    if !completion::verify_completion(content, &completion.content, config) {
        tracing::warn!(
            "adding missing defaults to {PEPPY_CONFIG_FILE} produced inconsistent \
             content, leaving the file untouched"
        );
        return;
    }
    // Write through a symlink, not over it: a dotfiles-managed config stays a
    // symlink and its real target receives the completed content. (The atomic
    // rename below replaces the path entry itself, so it must point at the
    // resolved file.)
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(e) => {
            tracing::warn!("could not resolve {PEPPY_CONFIG_FILE} for completion: {e}");
            return;
        }
    };
    if let Err(e) = write_config_file(&target, &completion.content) {
        tracing::warn!(
            "could not add missing defaults to {PEPPY_CONFIG_FILE}, \
             continuing with the in-memory defaults: {e}"
        );
        return;
    }
    tracing::info!(
        "{PEPPY_CONFIG_FILE}: added settings new to this peppy release: {}",
        completion.added_paths.join(", ")
    );
}

/// Replaces an existing config through a staged sibling tmp file and an atomic
/// rename, so a crash mid-write can never truncate a user's hand-edited
/// `peppy_config.json5`. The destination's permissions are carried onto the
/// staged file first: `NamedTempFile` creates it as 0600 on unix, and the
/// rename would otherwise silently tighten the user's file.
fn write_config_file(path: &Path, content: &str) -> Result<()> {
    let permissions = fs::metadata(path)?.permissions();
    publish_atomic(path, |tmp| {
        fs::write(tmp, content)?;
        fs::set_permissions(tmp, permissions)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use tempfile::tempdir;

    /// Writes `content` as the config file in a fresh `~/.peppy`-style tempdir.
    /// The tempdir guard is returned so callers keep it alive for the test.
    fn dirs_with_config(content: &str) -> (tempfile::TempDir, PeppyDirs, PathBuf) {
        let tmp = tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        let conf_dir = peppy_dirs.conf_dir();
        fs::create_dir_all(&conf_dir).unwrap();
        let path = conf_dir.join(PEPPY_CONFIG_FILE);
        fs::write(&path, content).unwrap();
        (tmp, peppy_dirs, path)
    }

    fn error_message(error: Error) -> String {
        match error {
            Error::Parsing(ParsingError::CannotParseConfig(message)) => message,
            other => panic!("expected CannotParseConfig, got {other:?}"),
        }
    }

    fn managed(config: &PeppyConfig) -> &ManagedHonezConfig {
        match &config.honez {
            HonezConfig::Managed(managed) => managed,
            HonezConfig::External(_) => panic!("expected managed honez config"),
        }
    }

    /// A setting the document does not have fails the load and names the
    /// field, and the file stays as it is.
    #[test]
    fn an_unknown_managed_setting_fails_loud_and_leaves_the_file() {
        let content = r#"{ honez: { managed: {
            federation: { connect_timeout_secs: 5 },
            local_nodes_topology: "router",
        } } }"#;
        let (_tmp, peppy_dirs, path) = dirs_with_config(content);

        let error = error_message(load_or_create(&peppy_dirs).unwrap_err());
        assert!(
            error.contains("honez.managed: unknown field `federation`"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }

    /// A top-level key that the document does not have fails the load and
    /// names the key and the file, and the file stays as it is: a section
    /// under another name is never dropped while the daemon runs on its
    /// defaults.
    #[test]
    fn an_unknown_top_level_key_fails_loud_and_leaves_the_file() {
        let content = r#"{ messaging: { external: { endpoint: "tcp/192.0.2.1:7447" } } }"#;
        let (_tmp, peppy_dirs, path) = dirs_with_config(content);

        let error = error_message(load_or_create_file(&peppy_dirs).unwrap_err());
        assert!(error.contains("unknown field `messaging`"), "{error}");
        assert!(
            error.contains(&path.display().to_string()),
            "the message names the file to edit: {error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn env_override_source_unset_and_empty_are_none() {
        assert_eq!(env_override_source(None).unwrap(), None);
        assert_eq!(env_override_source(Some(OsString::new())).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn env_override_source_non_utf8_fails_loud() {
        use std::os::unix::ffi::OsStringExt;

        let error = env_override_source(Some(OsString::from_vec(vec![0xff]))).unwrap_err();
        let message = error_message(error);
        assert!(message.contains(PEPPY_CONFIG_ENV));
        assert!(message.contains("not valid UTF-8"));
    }

    #[test]
    fn inline_override_accepts_the_full_template_with_comments() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("never-created");
        let peppy_dirs = PeppyDirs::new(&root);

        let config =
            load_or_create_with_override(&peppy_dirs, Some(DEFAULT_PEPPY_CONFIG_TEMPLATE.into()))
                .unwrap();

        assert_eq!(config, PeppyConfig::default());
        assert!(!root.exists());
    }

    #[test]
    fn override_managed_document_must_spell_every_managed_leaf() {
        let content = DEFAULT_PEPPY_CONFIG_TEMPLATE.replacen(STANDARD_BUFFER_FIELD_SNIPPET, "", 1);

        let message = error_message(load_override_config(&content).unwrap_err());

        assert!(message.contains("honez.managed.subscriber_buffers.standard_buffer_size"));
        assert!(message.contains("never completed with defaults"));
    }

    #[test]
    fn override_external_document_is_complete_without_managed_knobs() {
        let expected = PeppyConfig {
            honez: HonezConfig::External(ExternalHonezConfig {
                endpoint: "tcp/router.internal:7448".to_string(),
            }),
            ..PeppyConfig::default()
        };
        let content = json5::to_string(&expected).unwrap();

        assert_eq!(load_override_config(&content).unwrap(), expected);
    }

    #[test]
    fn override_with_empty_honez_lists_the_managed_block() {
        let mut document = serde_json::to_value(PeppyConfig::default()).unwrap();
        document["honez"] = serde_json::json!({});
        let content = json5::to_string(&document).unwrap();

        let message = error_message(load_override_config(&content).unwrap_err());

        assert!(message.contains("honez.managed"));
        assert!(message.contains("never completed with defaults"));
    }

    #[test]
    fn file_override_loads_a_complete_config_file() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("override.json5");
        let content = DEFAULT_PEPPY_CONFIG_TEMPLATE.replacen(
            "local_nodes_topology: \"peer\"",
            "local_nodes_topology: \"router\"",
            1,
        );
        fs::write(&path, &content).unwrap();
        let before = fs::read(&path).unwrap();

        let config = load_override_config(path.to_str().unwrap()).unwrap();

        assert_eq!(
            managed(&config).local_nodes_topology,
            LocalNodesTopology::Router
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn file_form_errors_do_not_fall_back_to_inline() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("malformed.json5");
        fs::write(&path, "{ not json5").unwrap();

        let message = error_message(load_override_config(path.to_str().unwrap()).unwrap_err());

        assert!(message.contains(PEPPY_CONFIG_ENV));
        assert!(message.contains(&format!("file {}", path.display())));
        assert!(!message.contains("neither a readable config file"));
    }

    #[test]
    fn neither_file_nor_inline_lists_both_reasons() {
        let value = "definitely/missing.json5";

        let message = error_message(load_override_config(value).unwrap_err());

        assert!(message.contains(PEPPY_CONFIG_ENV));
        assert!(message.contains(value));
        assert!(message.contains("readable config file"));
        assert!(message.contains("inline JSON5 config"));
    }

    #[test]
    fn whitespace_only_value_fails_with_both_reasons() {
        let message = error_message(load_override_config("   ").unwrap_err());

        assert!(message.contains(PEPPY_CONFIG_ENV));
        assert!(message.contains("readable config file"));
        assert!(message.contains("inline JSON5 config"));
    }

    #[test]
    fn file_override_expands_tilde() {
        let relative = format!(
            "definitely-missing-peppy-config-env-{}-{}",
            std::process::id(),
            line!()
        );
        let value = format!("~/{relative}/x.json5");
        let expanded = dirs::home_dir().unwrap().join(relative).join("x.json5");

        let message = error_message(load_override_config(&value).unwrap_err());

        assert!(message.contains(&expanded.display().to_string()));
        assert!(message.contains("inline JSON5 config"));
    }

    #[test]
    fn inline_override_failing_validation_names_the_env_var() {
        let content = DEFAULT_PEPPY_CONFIG_TEMPLATE.replacen(
            &format!("standard_buffer_size: {DEFAULT_STANDARD_BUFFER_SIZE}"),
            "standard_buffer_size: 0",
            1,
        );

        let message = error_message(load_override_config(&content).unwrap_err());

        assert!(message.contains("PEPPY_CONFIG (inline document)"));
        assert!(message.contains("standard_buffer_size"));
    }

    #[test]
    fn override_outdated_lists_missing_paths() {
        let message = error_message(load_override_config(r"{}").unwrap_err());

        assert!(message.contains("PEPPY_CONFIG (inline document)"));
        assert!(message.contains("core_node_name"));
        assert!(message.contains("honez"));
        assert!(message.contains("lifecycle"));
        assert!(message.contains("pypi_mirror"));
        assert!(message.contains("otlp_endpoint"));
        assert!(message.contains("otlp_min_severity"));
        assert!(message.contains("resource_servers"));
        assert!(message.contains("never completed with defaults"));
        assert!(message.contains("every setting must be spelled out"));
    }

    #[test]
    fn outdated_check_runs_after_validation() {
        let content =
            r"{ honez: { managed: { subscriber_buffers: { standard_buffer_size: 0 } } } }";

        let message = error_message(load_override_config(content).unwrap_err());

        assert!(message.contains("PEPPY_CONFIG (inline document)"));
        assert!(message.contains("standard_buffer_size"));
        assert!(!message.contains("missing settings this peppy release defines"));
    }

    #[test]
    fn file_override_outdated_stays_untouched() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("outdated.json5");
        let content = b"{ future_setting: true }\n";
        fs::write(&path, content).unwrap();

        let message = error_message(load_override_config(path.to_str().unwrap()).unwrap_err());

        assert!(message.contains(&format!("file {}", path.display())));
        assert!(message.contains("core_node_name"));
        assert_eq!(fs::read(&path).unwrap(), content);
    }

    #[test]
    fn override_takes_precedence_over_dirs_without_touching_disk() {
        let (_tmp, peppy_dirs, path) = dirs_with_config("{ not json5");
        let before = fs::read(&path).unwrap();

        let config =
            load_or_create_with_override(&peppy_dirs, Some(DEFAULT_PEPPY_CONFIG_TEMPLATE.into()))
                .unwrap();

        assert_eq!(config, PeppyConfig::default());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn no_override_falls_through_to_disk_flow() {
        let tmp = tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        let config = load_or_create_with_override(&peppy_dirs, None).unwrap();
        let path = peppy_dirs.conf_dir().join(PEPPY_CONFIG_FILE);

        assert_eq!(config, PeppyConfig::default());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            DEFAULT_PEPPY_CONFIG_TEMPLATE
        );

        let (_tmp, peppy_dirs, path) = dirs_with_config("{}");
        load_or_create_with_override(&peppy_dirs, None).unwrap();
        let completed = fs::read_to_string(path).unwrap();
        assert_eq!(
            json5::from_str::<PeppyConfig>(&completed).unwrap(),
            PeppyConfig::default()
        );
        assert!(completion::complete_config_content(&completed).is_none());
    }

    #[test]
    fn partial_splice_survives_unspliceable_remainder() {
        let content = DEFAULT_PEPPY_CONFIG_TEMPLATE
            .replacen("  lifecycle: {", r#"  "life\u0063ycle": {"#, 1)
            .replacen(SHUTDOWN_GRACE_FIELD_SNIPPET, "", 1)
            .replacen(API_FIELD_SNIPPET, "", 1);
        let (_tmp, peppy_dirs, path) = dirs_with_config(&content);

        let config = load_or_create(&peppy_dirs).unwrap();
        let completed = fs::read_to_string(&path).unwrap();

        assert_eq!(config, PeppyConfig::default());
        assert_ne!(completed, content);
        assert!(completed.contains(API_FIELD_SNIPPET));
        assert!(!completed.contains(SHUTDOWN_GRACE_FIELD_SNIPPET));
        assert!(completed.contains(r#""life\u0063ycle""#));
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), config);
        assert_eq!(fs::read_to_string(&path).unwrap(), completed);
    }

    #[test]
    fn override_with_escaped_key_outdated_doc_names_the_missing_setting() {
        let content = DEFAULT_PEPPY_CONFIG_TEMPLATE
            .replacen("  lifecycle: {", r#"  "life\u0063ycle": {"#, 1)
            .replacen(SHUTDOWN_GRACE_FIELD_SNIPPET, "", 1);

        let message = error_message(load_override_config(&content).unwrap_err());

        assert!(message.contains("PEPPY_CONFIG (inline document)"));
        assert!(message.contains("lifecycle.shutdown_grace_secs"));
        assert!(message.contains("never completed with defaults"));
    }

    #[test]
    fn default_topology_is_peer_and_buffers_match_constants() {
        let cfg = PeppyConfig::default();
        let managed = managed(&cfg);
        assert_eq!(cfg.core_node_name, None);
        assert_eq!(managed.local_nodes_topology, LocalNodesTopology::Peer);
        assert!(cfg.honez.gossip());
        assert!(!LocalNodesTopology::Router.gossip());
        assert_eq!(
            cfg.honez.subscriber_buffers().standard_buffer_size,
            DEFAULT_STANDARD_BUFFER_SIZE
        );
        assert_eq!(
            cfg.honez.subscriber_buffers().high_throughput_buffer_size,
            DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE
        );
        assert_eq!(cfg.lifecycle.daemon_grace_secs, DEFAULT_DAEMON_GRACE_SECS);
        assert_eq!(
            cfg.lifecycle.shutdown_grace_secs,
            DEFAULT_SHUTDOWN_GRACE_SECS
        );
        assert_eq!(cfg.resource_servers.api, DEFAULT_API_URL);
        assert_eq!(
            cfg.honez,
            HonezConfig::Managed(ManagedHonezConfig::default())
        );
        assert_eq!(cfg.honez.external_endpoint(), None);
    }

    #[test]
    fn external_accessors_disable_managed_only_behavior() {
        let honez = HonezConfig::External(ExternalHonezConfig {
            endpoint: "tcp/router.internal:7448".to_string(),
        });

        assert!(!honez.gossip());
        assert_eq!(
            honez.subscriber_buffers(),
            SubscriberBufferConfig::default()
        );
        assert_eq!(honez.external_endpoint(), Some("tcp/router.internal:7448"));
    }

    #[test]
    fn honez_defaults_to_managed_when_absent_or_empty() {
        for content in ["{}", "{ honez: {} }"] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(content);
            let cfg = load_or_create(&peppy_dirs).unwrap();
            assert_eq!(
                cfg.honez,
                HonezConfig::Managed(ManagedHonezConfig::default())
            );
            let completed = fs::read_to_string(&path).unwrap();
            assert!(completed.contains("managed: {"));
            assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
            assert_eq!(fs::read_to_string(&path).unwrap(), completed);
        }

        // An external block carries the exact dial endpoint downstream.
        let endpoint = "tcp/router.internal:7448";
        let (_tmp, peppy_dirs, _) = dirs_with_config(&format!(
            r#"{{ honez: {{ external: {{ endpoint: "{endpoint}" }} }} }}"#
        ));
        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(
            cfg.honez,
            HonezConfig::External(ExternalHonezConfig {
                endpoint: endpoint.to_string(),
            })
        );
        assert_eq!(cfg.honez.external_endpoint(), Some(endpoint));
    }

    #[test]
    fn the_machine_certificate_of_the_operator_parses_in_every_router_mode() {
        for honez in [
            "",
            r#"honez: { external: { endpoint: "tcp/router.internal:7448" } },"#,
        ] {
            let (_tmp, peppy_dirs, _) = dirs_with_config(&format!(
                r#"{{ {honez}
                    machine_certificate: {{
                        trust_anchor: "/etc/peppy/ca.crt",
                        certificate: "/etc/peppy/machine.crt",
                        private_key: "/etc/peppy/machine.key",
                    }},
                }}"#
            ));
            let config = load_or_create(&peppy_dirs).unwrap();
            assert_eq!(
                config.machine_certificate,
                Some(MachineCertificatePaths {
                    trust_anchor: "/etc/peppy/ca.crt".into(),
                    certificate: "/etc/peppy/machine.crt".into(),
                    private_key: "/etc/peppy/machine.key".into(),
                }),
                "{honez}"
            );
        }
        let (_tmp, peppy_dirs, _) = dirs_with_config("{ machine_certificate: null }");
        assert_eq!(
            load_or_create(&peppy_dirs).unwrap().machine_certificate,
            None
        );
    }

    #[test]
    fn a_machine_certificate_with_a_relative_missing_or_unknown_field_is_refused() {
        for (block, expected_message) in [
            (
                r#"{ trust_anchor: "ca.crt", certificate: "/m.crt", private_key: "/m.key" }"#,
                "machine_certificate.trust_anchor must be an absolute path, not `ca.crt`",
            ),
            (
                r#"{ trust_anchor: "/ca.crt", private_key: "/m.key" }"#,
                "machine_certificate.certificate is required",
            ),
            (
                r#"{ trust_anchor: "/ca.crt", certificate: "/m.crt", private_key: "/m.key", key: "/k" }"#,
                "unknown field `machine_certificate.key`",
            ),
            ("\"/m.crt\"", "machine_certificate must be a block"),
        ] {
            let content = format!("{{ machine_certificate: {block} }}");
            let (_tmp, peppy_dirs, _) = dirs_with_config(&content);
            let error = load_or_create(&peppy_dirs).unwrap_err().to_string();
            assert!(error.contains(expected_message), "{block}: {error}");
        }
    }

    #[test]
    fn external_honez_accepts_tcp_dial_locators() {
        for endpoint in [
            "tcp/127.0.0.1:7448",
            "tcp/localhost:1",
            "tcp/router-1.internal.example:7448",
            "tcp/[::1]:65535",
            "tcp/[2001:db8::1]:7448",
        ] {
            let content = format!(r#"{{ honez: {{ external: {{ endpoint: "{endpoint}" }} }} }}"#);
            let (_tmp, peppy_dirs, _) = dirs_with_config(&content);
            let config = load_or_create(&peppy_dirs).unwrap();
            assert_eq!(config.honez.external_endpoint(), Some(endpoint));
        }
    }

    #[test]
    fn invalid_external_honez_endpoints_fail_loud_and_leave_files_untouched() {
        for (endpoint, expected_message) in [
            ("", "must not be empty"),
            (
                " tcp/127.0.0.1:7448",
                "must not contain leading or trailing whitespace",
            ),
            (
                "tcp/127.0.0.1:7448 ",
                "must not contain leading or trailing whitespace",
            ),
            ("udp/127.0.0.1:7448", "tcp/<host>:<port>"),
            ("127.0.0.1:7448", "tcp/<host>:<port>"),
            ("tcp/127.0.0.1", "must include a host and port"),
            ("tcp/:7448", "host must not be empty"),
            ("tcp/127.0.0.1:", "port must be an integer"),
            ("tcp/127.0.0.1:+1", "port must be an integer"),
            ("tcp/127.0.0.1:0", "port must be an integer"),
            ("tcp/127.0.0.1:65536", "port must be an integer"),
            ("tcp/0.0.0.0:7448", "0.0.0.0 is only valid for listening"),
            ("tcp/*:7448", "* is only valid for listening"),
            ("tcp/[::]:7448", "[::] is only valid for listening"),
            (
                "tcp/::1:7448",
                "IPv6 addresses must be enclosed in brackets",
            ),
            ("tcp/[::1]7448", "must include a port after the host"),
            ("tcp/[not-ip]:7448", "must be a valid IPv6 address"),
            ("tcp/999.0.0.1:7448", "not a valid IPv4 address"),
            (
                "tcp/bad_host:7448",
                "must be a valid hostname or IP address",
            ),
            (
                "tcp/router.example..:7448",
                "must be a valid hostname or IP address",
            ),
            (
                "tcp/127.0.0.1:7448?prio=1",
                "metadata and endpoint configuration are not supported",
            ),
            (
                "tcp/127.0.0.1:7448;prio=1",
                "metadata and endpoint configuration are not supported",
            ),
            (
                "tcp/127.0.0.1:7448#meta",
                "metadata and endpoint configuration are not supported",
            ),
            (
                "tcp/127.0.0.1:7448=x",
                "metadata and endpoint configuration are not supported",
            ),
        ] {
            let content = format!(r#"{{ honez: {{ external: {{ endpoint: "{endpoint}" }} }} }}"#);
            let (_tmp, peppy_dirs, path) = dirs_with_config(&content);

            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());
            assert!(
                message.contains("honez.external.endpoint") && message.contains(expected_message),
                "expected an external endpoint error for {endpoint:?}, got: {message}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn endpoint_parser_returns_normalized_host_and_port() {
        assert_eq!(
            parse_endpoint("tls/router.example:7449", "tls").unwrap(),
            ParsedEndpoint {
                host: "router.example",
                port: 7449
            }
        );
        assert_eq!(
            parse_endpoint("tls/[2001:db8::1]:7449", "tls").unwrap(),
            ParsedEndpoint {
                host: "2001:db8::1",
                port: 7449
            }
        );
    }

    /// Empty brackets are an empty host, refused as such before the IPv6
    /// rules of a bracketed host run.
    #[test]
    fn endpoint_parser_refuses_empty_brackets_as_an_empty_host() {
        assert_eq!(
            parse_endpoint("tls/[]:7449", "tls"),
            Err("host must not be empty".to_string())
        );
    }

    #[test]
    fn exactly_one_honez_variant_is_enforced() {
        for (content, expected) in [
            (
                r#"{ honez: { managed: {}, external: { endpoint: "tcp/127.0.0.1:7448" } } }"#,
                "honez.managed and honez.external are mutually exclusive; configure exactly one",
            ),
            (
                r"{ honez: { external: {} } }",
                "honez.external.endpoint is required",
            ),
            (
                r#"{ honez: { external: "tcp/127.0.0.1:7448" } }"#,
                "honez.external must be a block like { endpoint: \"tcp/<host>:<port>\" }",
            ),
            (
                r"{ honez: { external: { endpoint: 7448 } } }",
                "honez.external.endpoint must be a string",
            ),
        ] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(content);
            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());
            assert!(
                message.contains(expected),
                "expected {expected:?} for {content}, got: {message}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn external_unknown_fields_fail_loud() {
        for content in [
            r"{ honez: { external: { future_router_option: { enabled: true } } } }",
            r#"{
  honez: {
    external: {
      endpoint: "tcp/router.internal:7448",
      future_router_option: { enabled: true },
    },
  },
}"#,
        ] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(content);
            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());
            assert!(
                message.contains("unknown field `honez.external.future_router_option`"),
                "expected an unknown external field error for {content}, got: {message}"
            );
            assert_eq!(fs::read_to_string(path).unwrap(), content);
        }
    }

    #[test]
    fn honez_unknown_fields_fail_loud_and_leave_files_untouched() {
        for (content, expected_message) in [
            (
                r"{ honez: { future_transport_option: true } }",
                "unknown field `honez.future_transport_option`; honez holds exactly one of `managed` or `external`",
            ),
            (
                r"{ honez: { managed: { subscriber_buffers: { standard_buffer_sze: 64 } } } }",
                "honez.managed: unknown field `standard_buffer_sze`",
            ),
            (
                r"{ honez: { managed: { federation_timeout_secs: 5 } } }",
                "honez.managed: unknown field `federation_timeout_secs`",
            ),
        ] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(content);

            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());
            assert!(
                message.contains(expected_message),
                "expected an unknown-field error containing {expected_message:?}, got: {message}"
            );
            assert_eq!(fs::read_to_string(path).unwrap(), content);
        }
    }

    #[test]
    fn core_node_name_completes_to_explicit_null_idempotently() {
        // An older file without the knob gains the explicit `null` line
        // (null = derive the default), and a second load parses to the same
        // config without rewriting the file again.
        let (_tmp, peppy_dirs, path) =
            dirs_with_config(r#"{ honez: { managed: { local_nodes_topology: "router" } } }"#);
        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg.core_node_name, None);
        let completed = fs::read_to_string(&path).unwrap();
        assert!(completed.contains("core_node_name: null,"));
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
        assert_eq!(fs::read_to_string(&path).unwrap(), completed);

        // A file that already spells the knob as `null` parses to `None` and
        // does not gain a second line.
        let (_tmp, peppy_dirs, path) = dirs_with_config(r"{ core_node_name: null }");
        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg.core_node_name, None);
        let completed = fs::read_to_string(&path).unwrap();
        assert_eq!(completed.matches("core_node_name:").count(), 1);
    }

    #[test]
    fn explicit_core_node_name_round_trips_to_some() {
        let (_tmp, peppy_dirs, path) = dirs_with_config(r#"{ core_node_name: "robot-7" }"#);
        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg.core_node_name.as_deref(), Some("robot-7"));

        // Completion appends the other knobs but never touches the user's
        // value, and a second load is idempotent.
        let completed = fs::read_to_string(&path).unwrap();
        assert!(completed.contains(r#"core_node_name: "robot-7""#));
        assert!(!completed.contains("core_node_name: null"));
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
        assert_eq!(fs::read_to_string(&path).unwrap(), completed);
    }

    #[test]
    fn invalid_core_node_name_fails_loud_and_leaves_file_untouched() {
        for bad in [
            r#"{ core_node_name: "" }"#,
            r#"{ core_node_name: "has space" }"#,
            r#"{ core_node_name: "robot/7" }"#,
        ] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(bad);
            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());
            assert!(
                message.contains("core_node_name")
                    && message.contains(PEPPY_CONFIG_FILE)
                    && message.contains(ALLOWED_CONFIG_CHARS),
                "expected a core-node-name validation error for {bad}, got: {message}"
            );
            // Invalid names fail BEFORE completion: the file keeps omitting
            // knobs and is not rewritten, same as the malformed case.
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[test]
    fn core_node_name_length_cap_is_enforced() {
        // Exactly at the cap is accepted...
        let max = "x".repeat(MAX_CORE_NODE_NAME_LEN);
        let (_tmp, peppy_dirs, _) = dirs_with_config(&format!(r#"{{ core_node_name: "{max}" }}"#));
        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg.core_node_name.as_deref(), Some(max.as_str()));

        // ...one past it fails loud with the file untouched.
        let over = "x".repeat(MAX_CORE_NODE_NAME_LEN + 1);
        let content = format!(r#"{{ core_node_name: "{over}" }}"#);
        let (_tmp, peppy_dirs, path) = dirs_with_config(&content);
        let message = error_message(load_or_create(&peppy_dirs).unwrap_err());
        assert!(
            message.contains("core_node_name"),
            "expected a core-node-name validation error, got: {message}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn template_sets_no_pypi_mirror() {
        let cfg: PeppyConfig = json5::from_str(DEFAULT_PEPPY_CONFIG_TEMPLATE).unwrap();
        assert_eq!(cfg.pypi_mirror, None);
        assert_eq!(PeppyConfig::default().pypi_mirror, None);
    }

    #[test]
    fn pypi_mirror_is_read_as_a_packages_base_url() {
        let (_tmp, peppy_dirs, path) =
            dirs_with_config(r#"{ pypi_mirror: "https://pypi.tuna.tsinghua.edu.cn/packages/" }"#);

        let cfg = load_or_create(&peppy_dirs).unwrap();

        let mirror = cfg.pypi_mirror.as_ref().expect("a mirror is set");
        assert_eq!(
            mirror.as_str(),
            "https://pypi.tuna.tsinghua.edu.cn/packages/"
        );
        assert_eq!(mirror.host(), "pypi.tuna.tsinghua.edu.cn");
        // Completion adds the other settings and keeps the user's value.
        let completed = fs::read_to_string(&path).unwrap();
        assert_eq!(completed.matches("pypi_mirror:").count(), 1);
        assert!(
            completed.contains(r#"pypi_mirror: "https://pypi.tuna.tsinghua.edu.cn/packages/""#)
        );
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
    }

    #[test]
    fn invalid_pypi_mirror_fails_loud_and_leaves_the_file() {
        for (content, reason) in [
            (
                r#"{ pypi_mirror: "http://pypi.tuna.tsinghua.edu.cn/packages/" }"#,
                "not https",
            ),
            (
                r#"{ pypi_mirror: "https://pypi.tuna.tsinghua.edu.cn/simple/" }"#,
                "does not end with",
            ),
            (r#"{ pypi_mirror: "" }"#, "not a URL"),
            (
                r"{ pypi_mirror: 7 }",
                "it is not a string; expected the packages base URL",
            ),
            (
                r"{ pypi_mirror: true }",
                "it is not a string; expected the packages base URL",
            ),
            (
                r#"{ pypi_mirror: { url: "https://pypi.tuna.tsinghua.edu.cn/packages/" } }"#,
                "expected the packages base URL",
            ),
        ] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(content);

            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());

            assert!(message.contains(PEPPY_CONFIG_FILE), "{content}: {message}");
            assert!(
                message.contains("invalid pypi_mirror"),
                "{content}: {message}"
            );
            assert!(message.contains(reason), "{content}: {message}");
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn template_exports_no_logs() {
        let cfg: PeppyConfig = json5::from_str(DEFAULT_PEPPY_CONFIG_TEMPLATE).unwrap();
        assert_eq!(cfg.otlp_endpoint, None);
        assert_eq!(cfg.otlp_min_severity, None);
        assert_eq!(PeppyConfig::default().otlp_endpoint, None);
        assert_eq!(PeppyConfig::default().otlp_min_severity, None);
    }

    #[test]
    fn otlp_settings_are_read_and_kept_by_completion() {
        let (_tmp, peppy_dirs, path) = dirs_with_config(
            r#"{ otlp_endpoint: "http://localhost:4318", otlp_min_severity: "warn" }"#,
        );

        let cfg = load_or_create(&peppy_dirs).unwrap();

        let endpoint = cfg.otlp_endpoint.as_ref().expect("an endpoint is set");
        assert_eq!(endpoint.logs_url(), "http://localhost:4318/v1/logs");
        assert_eq!(cfg.otlp_min_severity, Some(OtlpMinSeverity::Warn));
        // Completion adds the other settings and keeps the user's values.
        let completed = fs::read_to_string(&path).unwrap();
        assert_eq!(completed.matches("otlp_endpoint:").count(), 1);
        assert_eq!(completed.matches("otlp_min_severity:").count(), 1);
        assert!(completed.contains(r#"otlp_endpoint: "http://localhost:4318""#));
        assert!(completed.contains(r#"otlp_min_severity: "warn""#));
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
    }

    #[test]
    fn each_value_of_the_minimum_severity_loads() {
        for minimum in OtlpMinSeverity::ALL {
            let (_tmp, peppy_dirs, _) =
                dirs_with_config(&format!(r#"{{ otlp_min_severity: "{}" }}"#, minimum.name()));
            let cfg = load_or_create(&peppy_dirs).unwrap();
            assert_eq!(cfg.otlp_min_severity, Some(minimum));
        }
    }

    #[test]
    fn invalid_otlp_settings_fail_loud_and_leave_the_file() {
        const ENDPOINT_EXPECTED: &str =
            r#"expected an OTLP/HTTP URL, such as "http://localhost:4318", or null"#;
        const SEVERITY_EXPECTED: &str =
            r#"expected one of "trace", "debug", "info", "warn", or null"#;
        for (content, reasons) in [
            (
                r#"{ otlp_endpoint: "grpc://localhost:4317" }"#,
                [
                    "invalid otlp_endpoint: it starts with grpc:",
                    ENDPOINT_EXPECTED,
                ],
            ),
            (
                r#"{ otlp_endpoint: "https://user:key@otlp.example.com" }"#,
                [
                    "it has credentials, which go in otlp_headers.json5",
                    ENDPOINT_EXPECTED,
                ],
            ),
            (
                r#"{ pypi_mirror: "https://user:key@pypi.example/packages/" }"#,
                [
                    "invalid pypi_mirror: it has credentials, which every rewritten uv.lock \
                     copies",
                    "expected the packages base URL",
                ],
            ),
            (
                r#"{ otlp_endpoint: "https://otlp.example.com/?key=1" }"#,
                [
                    "invalid otlp_endpoint: it has a query or a fragment",
                    ENDPOINT_EXPECTED,
                ],
            ),
            (
                r#"{ otlp_endpoint: "" }"#,
                ["it is not a URL", ENDPOINT_EXPECTED],
            ),
            (
                r"{ otlp_endpoint: 4318 }",
                [
                    "invalid otlp_endpoint: it is not a string",
                    ENDPOINT_EXPECTED,
                ],
            ),
            (
                r#"{ otlp_min_severity: "error" }"#,
                [
                    r#"invalid otlp_min_severity: it is above "warn""#,
                    SEVERITY_EXPECTED,
                ],
            ),
            (
                r#"{ otlp_min_severity: "warning" }"#,
                [
                    "invalid otlp_min_severity: it is not one of the lowercase names",
                    SEVERITY_EXPECTED,
                ],
            ),
            (
                r#"{ otlp_min_severity: "WARN" }"#,
                [
                    "invalid otlp_min_severity: it is not one of the lowercase names",
                    SEVERITY_EXPECTED,
                ],
            ),
            (
                r"{ otlp_min_severity: 13 }",
                [
                    "invalid otlp_min_severity: it is not a string",
                    SEVERITY_EXPECTED,
                ],
            ),
        ] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(content);

            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());

            assert!(message.contains(PEPPY_CONFIG_FILE), "{content}: {message}");
            for reason in reasons {
                assert!(message.contains(reason), "{content}: {message}");
            }
            assert!(!message.contains("user:key"), "{content}: {message}");
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn otlp_settings_complete_to_explicit_null_idempotently() {
        let (_tmp, peppy_dirs, path) = dirs_with_config(r"{ core_node_name: null }");

        let cfg = load_or_create(&peppy_dirs).unwrap();

        assert_eq!(cfg.otlp_endpoint, None);
        assert_eq!(cfg.otlp_min_severity, None);
        let completed = fs::read_to_string(&path).unwrap();
        assert!(completed.contains("  otlp_endpoint: null,\n"));
        assert!(completed.contains("  otlp_min_severity: null,\n"));
        assert!(completed.contains("// OTLP/HTTP URL of an OpenTelemetry collector"));
        assert!(completed.contains("// Lowest severity the daemon exports"));
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
        assert_eq!(fs::read_to_string(&path).unwrap(), completed);
    }

    #[test]
    fn the_config_source_is_the_file_or_the_override() {
        let peppy_dirs = PeppyDirs::new("/data/peppy");
        assert_eq!(
            config_source_with_override(&peppy_dirs, None),
            "/data/peppy/conf/peppy_config.json5"
        );
        assert_eq!(
            config_source_with_override(&peppy_dirs, Some(OsString::new())),
            "/data/peppy/conf/peppy_config.json5"
        );
        assert_eq!(
            config_source_with_override(&peppy_dirs, Some("/etc/peppy.json5".into())),
            format!("{PEPPY_CONFIG_ENV} (/etc/peppy.json5)")
        );
    }

    #[test]
    fn template_sets_no_publish_repository() {
        let cfg: PeppyConfig = json5::from_str(DEFAULT_PEPPY_CONFIG_TEMPLATE).unwrap();
        assert_eq!(cfg.publish_repository, None);
        assert_eq!(PeppyConfig::default().publish_repository, None);
    }

    #[test]
    fn publish_repository_is_read_as_an_oci_repository() {
        let (_tmp, peppy_dirs, path) =
            dirs_with_config(r#"{ publish_repository: "oci://ghcr.io/acme/peppy-nodes" }"#);

        let cfg = load_or_create(&peppy_dirs).unwrap();

        let repository = cfg
            .publish_repository
            .as_ref()
            .expect("a repository is set");
        assert_eq!(repository.to_string(), "oci://ghcr.io/acme/peppy-nodes");
        // Completion adds the other settings and keeps the user's value.
        let completed = fs::read_to_string(&path).unwrap();
        assert_eq!(completed.matches("publish_repository:").count(), 1);
        assert!(completed.contains(r#"publish_repository: "oci://ghcr.io/acme/peppy-nodes""#));
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
    }

    #[test]
    fn invalid_publish_repository_fails_loud_and_leaves_the_file() {
        for (content, reason) in [
            (
                r#"{ publish_repository: "https://ghcr.io/acme/peppy-nodes" }"#,
                "does not start with oci://",
            ),
            (
                r#"{ publish_repository: "oci://ghcr.io" }"#,
                "names no repository path",
            ),
        ] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(content);

            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());

            assert!(message.contains(PEPPY_CONFIG_FILE), "{content}: {message}");
            assert!(
                message.contains("invalid publish_repository"),
                "{content}: {message}"
            );
            assert!(message.contains(reason), "{content}: {message}");
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    /// Completion adds the entry, with its comment, to a file that has
    /// other settings and no `publish_repository`.
    #[test]
    fn publish_repository_completes_to_explicit_null_in_an_existing_file() {
        let (_tmp, peppy_dirs, path) = dirs_with_config(
            r#"{ core_node_name: "bench", pypi_mirror: "https://pypi.tuna.tsinghua.edu.cn/packages/" }"#,
        );

        let cfg = load_or_create(&peppy_dirs).unwrap();

        assert_eq!(cfg.publish_repository, None);
        assert_eq!(cfg.core_node_name.as_deref(), Some("bench"));
        let completed = fs::read_to_string(&path).unwrap();
        assert!(completed.contains("  publish_repository: null,\n"));
        assert!(completed.contains("// The OCI repository that `peppy node publish`"));
        assert_eq!(completed.matches("publish_repository:").count(), 1);
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
        assert_eq!(fs::read_to_string(&path).unwrap(), completed);
    }

    #[test]
    fn pypi_mirror_completes_to_explicit_null_idempotently() {
        let (_tmp, peppy_dirs, path) = dirs_with_config(r"{ core_node_name: null }");

        let cfg = load_or_create(&peppy_dirs).unwrap();

        assert_eq!(cfg.pypi_mirror, None);
        let completed = fs::read_to_string(&path).unwrap();
        assert!(completed.contains("  pypi_mirror: null,\n"));
        assert!(completed.contains("// Packages base URL of a PyPI mirror, or null."));
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
        assert_eq!(fs::read_to_string(&path).unwrap(), completed);
    }

    #[test]
    fn resource_servers_api_is_read_and_defaults() {
        // An explicit api is honored.
        let (_tmp, peppy_dirs, _) =
            dirs_with_config(r#"{ resource_servers: { api: "http://localhost:9000" } }"#);
        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg.resource_servers.api, "http://localhost:9000");
        assert_eq!(managed(&cfg).local_nodes_topology, LocalNodesTopology::Peer);

        // An empty block falls back to the build's default backend URL.
        let (_tmp, peppy_dirs, _) = dirs_with_config(r"{ resource_servers: {} }");
        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg.resource_servers.api, DEFAULT_API_URL);
    }

    #[test]
    fn parses_partial_lifecycle_block() {
        let (_tmp, peppy_dirs, _) = dirs_with_config(r"{ lifecycle: { daemon_grace_secs: 600 } }");

        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg.lifecycle.daemon_grace_secs, 600);
        // A field omitted from a partial lifecycle block falls back to its default.
        assert_eq!(
            cfg.lifecycle.shutdown_grace_secs,
            DEFAULT_SHUTDOWN_GRACE_SECS
        );
        // Omitted blocks still fall back to their defaults.
        assert_eq!(managed(&cfg).local_nodes_topology, LocalNodesTopology::Peer);
        assert_eq!(
            cfg.honez.subscriber_buffers(),
            SubscriberBufferConfig::default()
        );
    }

    /// A value out of its range fails the load and names the field. It fails
    /// BEFORE completion: the file keeps omitting knobs and is not rewritten,
    /// same as the malformed case.
    #[test]
    fn out_of_range_values_fail_loud_and_leave_the_file() {
        for (content, field) in [
            (
                r"{ honez: { managed: { subscriber_buffers: { standard_buffer_size: 0 } } } }",
                "standard_buffer_size",
            ),
            (
                r"{ honez: { managed: { subscriber_buffers: { high_throughput_buffer_size: 0 } } } }",
                "high_throughput_buffer_size",
            ),
            (
                r"{ lifecycle: { shutdown_grace_secs: 0 } }",
                "shutdown_grace_secs",
            ),
            (
                r"{ lifecycle: { daemon_grace_secs: 5 } }",
                "daemon_grace_secs",
            ),
        ] {
            let (_tmp, peppy_dirs, path) = dirs_with_config(content);

            let message = error_message(load_or_create(&peppy_dirs).unwrap_err());
            assert!(message.contains(field), "{content}: {message}");
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn creates_file_verbatim_on_first_run() {
        let tmp = tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        let path = peppy_dirs.conf_dir().join(PEPPY_CONFIG_FILE);
        assert!(!path.exists());

        let cfg = load_or_create(&peppy_dirs).unwrap();

        assert!(path.exists());
        // Verbatim write preserves the template's comments byte-for-byte.
        let written = fs::read_to_string(&path).unwrap();
        assert_eq!(written, DEFAULT_PEPPY_CONFIG_TEMPLATE);
        assert_eq!(cfg, PeppyConfig::default());
    }

    #[test]
    fn load_is_idempotent_and_reads_existing_file() {
        let tmp = tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        let first = load_or_create(&peppy_dirs).unwrap();
        let second = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(first, second);
        // A file that already spells out every knob is not rewritten.
        let path = peppy_dirs.conf_dir().join(PEPPY_CONFIG_FILE);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            DEFAULT_PEPPY_CONFIG_TEMPLATE
        );
    }

    #[test]
    fn completes_missing_fields_while_preserving_user_values() {
        let (_tmp, peppy_dirs, path) = dirs_with_config(
            r#"{ honez: { managed: { local_nodes_topology: "router" } }, lifecycle: { daemon_grace_secs: 45 } }"#,
        );

        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(
            managed(&cfg).local_nodes_topology,
            LocalNodesTopology::Router
        );
        assert_eq!(cfg.lifecycle.daemon_grace_secs, 45);
        assert_eq!(
            cfg.lifecycle.shutdown_grace_secs,
            DEFAULT_SHUTDOWN_GRACE_SECS
        );
        assert_eq!(
            cfg.honez.subscriber_buffers(),
            SubscriberBufferConfig::default()
        );

        // The user's values survive in the file and the omitted knobs now
        // appear in it with their defaults.
        let completed = fs::read_to_string(&path).unwrap();
        assert!(completed.contains(r#"local_nodes_topology: "router""#));
        assert!(completed.contains("daemon_grace_secs: 45"));
        assert!(completed.contains(&format!(
            "standard_buffer_size: {DEFAULT_STANDARD_BUFFER_SIZE},"
        )));
        assert!(completed.contains(&format!(
            "shutdown_grace_secs: {DEFAULT_SHUTDOWN_GRACE_SECS},"
        )));

        // A second load parses the completed file to the same config and no
        // longer rewrites it.
        assert_eq!(load_or_create(&peppy_dirs).unwrap(), cfg);
        assert_eq!(fs::read_to_string(&path).unwrap(), completed);
    }

    /// The cross-release guarantee end to end: one load brings a file written
    /// by an older release (settings missing) up to the full current schema on
    /// disk, with the user's values preserved. The expected settings are
    /// derived from the struct itself, so this test never needs editing when a
    /// field is added.
    #[test]
    fn old_release_file_gains_every_current_schema_leaf() {
        let (_tmp, peppy_dirs, path) = dirs_with_config(
            r#"{ honez: { managed: { local_nodes_topology: "router" } }, lifecycle: { daemon_grace_secs: 45 } }"#,
        );

        load_or_create(&peppy_dirs).unwrap();

        let on_disk = fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = json5::from_str(&on_disk).unwrap();
        let schema = serde_json::to_value(PeppyConfig::default()).unwrap();
        for leaf in completion::leaf_paths(&schema) {
            // Presence is what matters: `core_node_name` is spelled as an
            // explicit null, so its key must exist while its value stays null.
            let mut value = Some(&doc);
            for segment in leaf.split('.') {
                value = value.and_then(|nested| nested.get(segment));
            }
            assert!(
                value.is_some(),
                "setting {leaf} missing from completed file:\n{on_disk}"
            );
        }

        // The old release's values survived the completion.
        assert_eq!(
            doc["honez"]["managed"]["local_nodes_topology"],
            serde_json::json!("router")
        );
        assert_eq!(doc["lifecycle"]["daemon_grace_secs"], serde_json::json!(45));

        // A second load has nothing left to add and leaves the bytes alone.
        load_or_create(&peppy_dirs).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), on_disk);
    }

    #[test]
    fn parses_partial_file_filling_defaults() {
        let (_tmp, peppy_dirs, _) =
            dirs_with_config(r#"{ honez: { managed: { local_nodes_topology: "router" } } }"#);

        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(
            managed(&cfg).local_nodes_topology,
            LocalNodesTopology::Router
        );
        assert!(!cfg.honez.gossip());
        // A missing subscriber-buffers block falls back to the built-in defaults.
        assert_eq!(
            cfg.honez.subscriber_buffers().standard_buffer_size,
            DEFAULT_STANDARD_BUFFER_SIZE
        );
        assert_eq!(
            cfg.honez.subscriber_buffers().high_throughput_buffer_size,
            DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE
        );
    }

    #[test]
    fn parses_empty_object_as_all_defaults() {
        let (_tmp, peppy_dirs, _) = dirs_with_config("{}");

        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg, PeppyConfig::default());
    }

    #[test]
    fn round_trips_custom_config() {
        let custom = PeppyConfig {
            core_node_name: Some("lab-bench-1".to_string()),
            honez: HonezConfig::Managed(ManagedHonezConfig {
                local_nodes_topology: LocalNodesTopology::Router,
                subscriber_buffers: SubscriberBufferConfig {
                    standard_buffer_size: 64,
                    high_throughput_buffer_size: 4096,
                },
            }),
            lifecycle: LifecycleConfig {
                daemon_grace_secs: 240,
                shutdown_grace_secs: 5,
            },
            pypi_mirror: Some(
                PackagesBaseUrl::parse("https://pypi.tuna.tsinghua.edu.cn/packages/").unwrap(),
            ),
            publish_repository: Some(
                OciRepository::parse("oci://ghcr.io/acme/peppy-nodes").unwrap(),
            ),
            otlp_endpoint: Some(OtlpEndpoint::parse("https://otlp.example.com/otlp").unwrap()),
            otlp_min_severity: Some(OtlpMinSeverity::Info),
            machine_certificate: Some(MachineCertificatePaths {
                trust_anchor: "/etc/peppy/ca.crt".into(),
                certificate: "/etc/peppy/machine.crt".into(),
                private_key: "/etc/peppy/machine.key".into(),
            }),
            launch_variables_from_environment: BTreeSet::from([LaunchVariable::try_from(
                "GEMINI_API_KEY".to_owned(),
            )
            .unwrap()]),
            resource_servers: ResourceServers {
                api: "http://localhost:9000".to_string(),
            },
        };
        let serialized = json5::to_string(&custom).unwrap();
        let reparsed: PeppyConfig = json5::from_str(&serialized).unwrap();
        assert_eq!(reparsed, custom);
    }

    /// The setting names launch variables as a launcher does: a name that no
    /// launch can give fails the load with that name.
    #[test]
    fn launch_variables_from_environment_parse_as_launch_variables() {
        let (_tmp, peppy_dirs, _) =
            dirs_with_config(r#"{ launch_variables_from_environment: ["GEMINI_API_KEY"] }"#);
        assert_eq!(
            load_or_create(&peppy_dirs)
                .unwrap()
                .launch_variables_from_environment
                .iter()
                .map(LaunchVariable::as_str)
                .collect::<Vec<_>>(),
            ["GEMINI_API_KEY"]
        );

        for refused in ["LD_PRELOAD", "not a name"] {
            let (_tmp, peppy_dirs, _) = dirs_with_config(&format!(
                r#"{{ launch_variables_from_environment: ["{refused}"] }}"#
            ));
            let error = load_or_create(&peppy_dirs).unwrap_err().to_string();
            assert!(error.contains(refused), "{refused}: {error}");
        }
    }

    #[test]
    fn topology_serializes_snake_case() {
        assert_eq!(
            serde_json::to_value(LocalNodesTopology::Router).unwrap(),
            serde_json::json!("router")
        );
        assert_eq!(
            serde_json::to_value(LocalNodesTopology::Peer).unwrap(),
            serde_json::json!("peer")
        );
    }

    #[test]
    fn malformed_file_fails_loud_and_is_left_untouched() {
        let malformed = r#"{ honez: { managed: { local_nodes_topology: "router", subscriber_buffers: { standard_buffer_size: "not a number" } } } }"#;
        let (_tmp, peppy_dirs, path) = dirs_with_config(malformed);

        let err = load_or_create(&peppy_dirs).unwrap_err();
        assert_matches!(
            err,
            Error::Parsing(ParsingError::CannotParseConfig(_)),
            "expected a parse error, got: {err:?}"
        );
        // A failed load never modifies the file, even though it omits knobs.
        assert_eq!(fs::read_to_string(&path).unwrap(), malformed);
    }

    #[test]
    fn accepts_minimal_nonzero_buffer_sizes() {
        let (_tmp, peppy_dirs, _) = dirs_with_config(
            r"{ honez: { managed: { subscriber_buffers: { standard_buffer_size: 1, high_throughput_buffer_size: 1 } } } }",
        );

        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(cfg.honez.subscriber_buffers().standard_buffer_size, 1);
        assert_eq!(
            cfg.honez.subscriber_buffers().high_throughput_buffer_size,
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn completion_preserves_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, peppy_dirs, path) =
            dirs_with_config(r#"{ honez: { managed: { local_nodes_topology: "router" } } }"#);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        load_or_create(&peppy_dirs).unwrap();

        // The staged tmp file is born 0600; the completed file must come out
        // with the user's permissions, not the tmp file's.
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert!(
            fs::read_to_string(&path).unwrap().contains("lifecycle"),
            "completion did not run"
        );
        assert_eq!(mode, 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn completion_writes_through_a_symlinked_config() {
        let tmp = tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        let conf_dir = peppy_dirs.conf_dir();
        fs::create_dir_all(&conf_dir).unwrap();
        // A dotfiles-style setup: the file under conf/ is a symlink to a
        // config managed elsewhere.
        let real = tmp.path().join("dotfiles_peppy.json5");
        fs::write(
            &real,
            r#"{ honez: { managed: { local_nodes_topology: "router" } } }"#,
        )
        .unwrap();
        let link = conf_dir.join(PEPPY_CONFIG_FILE);
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let cfg = load_or_create(&peppy_dirs).unwrap();
        assert_eq!(
            managed(&cfg).local_nodes_topology,
            LocalNodesTopology::Router
        );

        // The symlink survives and the completed content landed in its target.
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(fs::read_to_string(&real).unwrap().contains("lifecycle"));
    }
}
