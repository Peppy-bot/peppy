#![deny(unsafe_code)]

use std::sync::Arc;

use clap::{Parser, Subcommand};
use config::runtime::CoreNodeName;
use tracing::{error, warn};

use daemon_config::consts::{AppEnv, PEPPY_VERSION, PeppyDirs, RootLifetime};
use peppy::{
    commands::{
        Command, clock, container, hardware, info, mcp, node, platform, repo, service, stack,
        update,
    },
    context::AppContext,
};

mod logging;

use logging::{LogSink, LogStyle, init_tracing};

#[derive(Debug, Parser)]
#[command(name = "peppy")]
#[command(about = "The Peppy cli tool")]
#[command(version = PEPPY_VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
    /// Core-node name of the daemon to target (see `peppy info`). Defaults
    /// to the local daemon. The local daemon must be running either way (its
    /// router and federation carry the traffic), and a remote daemon must
    /// use the same project namespace.
    #[arg(long = "core-node", global = true, value_name = "NAME", value_parser = parse_core_node_target)]
    core_node: Option<CoreNodeName>,
}

/// Parses a `--core-node` value at the CLI boundary into the [`CoreNodeName`]
/// that `service serve` and `peppy_config.json5` also use, so a malformed
/// target fails here with a clap error instead of becoming an unreachable
/// `target_core_node` deep in a request. `self` is refused here too: it means
/// "the daemon this command targets", which is what omitting the flag already
/// says.
fn parse_core_node_target(value: &str) -> Result<CoreNodeName, String> {
    CoreNodeName::parse(value).map_err(|reason| reason.to_string())
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Related to the peppy service (running in systemd/launchctl)
    Service {
        #[command(subcommand)]
        command: service::ServiceCommands,
    },
    /// Node-related commands
    Node {
        #[command(subcommand)]
        command: node::NodeCommands,
    },
    /// Manage the stack, inspect copies and leases, and control the stack-wide halt
    Stack {
        #[command(subcommand)]
        command: stack::StackCommands,
    },
    /// Clock domains: what simulated time this federation is running
    Clock {
        #[command(subcommand)]
        command: clock::ClockCommands,
    },
    /// Container runtime setup and status
    Container {
        #[command(subcommand)]
        command: container::ContainerCommands,
    },
    /// Set up the arms and cameras of a robot on the Linux computer it is wired to
    Hardware {
        #[command(subcommand)]
        command: hardware::HardwareCommands,
    },
    /// Manage node repositories
    #[command(visible_alias = "repositories")]
    Repo {
        #[command(subcommand)]
        command: repo::RepoCommands,
    },
    /// Platform account and project router: sign in, select a project, enroll this machine, show its status
    Platform {
        /// Override the backend base URL (else the build default / `PEPPY_API_URL`).
        #[arg(long = "api-url", global = true)]
        api_url: Option<String>,
        #[command(subcommand)]
        command: platform::PlatformCommands,
    },
    /// The built-in MCP server: serve a deployment's exposures, print an exposure's catalog
    Mcp {
        #[command(subcommand)]
        command: mcp::McpCommands,
    },
    /// Display peppy version information
    Info {},
    /// Update peppy to the latest release
    Update {
        /// Check for updates without installing
        #[arg(long, conflicts_with_all = ["version", "force", "yes"])]
        check: bool,
        /// Install a specific release version (for example, v0.39.0)
        #[arg(long, value_name = "VERSION", value_parser = update::parse_release_version)]
        version: Option<update::ReleaseVersion>,
        /// Reinstall even when already at the target version
        #[arg(long)]
        force: bool,
        /// Skip confirmation prompts
        #[arg(long = "yes", short = 'y')]
        yes: bool,
    },
}

fn main() {
    let env = if cfg!(debug_assertions) {
        AppEnv::Dev
    } else {
        AppEnv::Prod
    };
    daemon_config::consts::set_app_env(env);
    // The codec writes the Cap'n Proto compiler that peppy carries into the
    // `bin` directory of the data root of this build.
    peppy_codec::compiler::extract_into(PeppyDirs::default().bin_dir());

    let cli = Cli::parse();
    let log_style = if cfg!(debug_assertions)
        || matches!(
            &cli.command,
            Commands::Service {
                command: service::ServiceCommands::Serve { .. }
            } | Commands::Mcp {
                command: mcp::McpCommands::Serve
            }
        ) {
        LogStyle::Verbose
    } else {
        LogStyle::Compact
    };
    let log_sink = match &cli.command {
        Commands::Node { command } if command.prints_data() => LogSink::Stderr,
        Commands::Stack { command } if command.prints_data() => LogSink::Stderr,
        _ => LogSink::Stdout,
    };
    init_tracing(log_style, log_sink);
    clear_dev_root_of_earlier_boot();

    let app_ctx = match AppContext::from_current_dir() {
        Ok(ctx) => Arc::new(ctx.with_core_node_override(cli.core_node)),
        Err(e) => {
            error!("Error: {}", e);
            std::process::exit(1);
        }
    };

    let result = match cli.command {
        Commands::Service { command } => service::ServiceCommand { command }.execute(&app_ctx),
        Commands::Node { command } => node::NodeCommand { command }.execute(&app_ctx),
        Commands::Stack { command } => stack::StackCommand { command }.execute(&app_ctx),
        Commands::Clock { command } => clock::ClockCommand { command }.execute(&app_ctx),
        Commands::Container { command } => {
            container::ContainerCommand { command }.execute(&app_ctx)
        }
        Commands::Hardware { command } => hardware::HardwareCommand { command }.execute(&app_ctx),
        Commands::Repo { command } => repo::RepoCommand { command }.execute(&app_ctx),
        Commands::Platform { api_url, command } => {
            platform::PlatformCommand { api_url, command }.execute(&app_ctx)
        }
        Commands::Mcp { command } => mcp::McpCommand { command }.execute(&app_ctx),
        Commands::Info {} => info::InfoCommand.execute(&app_ctx),
        Commands::Update {
            check,
            version,
            force,
            yes,
        } => update::UpdateCommand {
            check,
            version,
            force,
            yes,
        }
        .execute(&app_ctx),
    };

    if let Err(e) = result {
        error!("Error: {}", e);
        std::process::exit(e.exit_code());
    }
}

/// Clears the per-boot dev data root when an earlier boot of the machine used
/// it, before the command reads or writes the root. A root that cannot be
/// cleared stays as it is: the command still runs.
fn clear_dev_root_of_earlier_boot() {
    let root = daemon_config::consts::peppy_root();
    if root.lifetime != RootLifetime::PerBoot {
        return;
    }
    let peppy_dirs = PeppyDirs::new(root.path);
    if let Err(e) = daemon_config::per_boot_root::clear_if_new_boot(&peppy_dirs) {
        warn!(
            "Cannot clear the dev data root {} of an earlier boot: {e}",
            peppy_dirs.root().display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;
    use std::path::Path;

    #[test]
    fn core_node_flag_parses_after_the_subcommand() {
        // `global = true` is what lets the root flag ride after the
        // subcommand, the way users type it.
        let cli = Cli::try_parse_from(["peppy", "stack", "list", "--core-node", "robot-7"])
            .expect("global --core-node should parse after the subcommand");
        assert_eq!(
            cli.core_node.as_ref().map(CoreNodeName::as_str),
            Some("robot-7")
        );
        assert_matches!(
            cli.command,
            Commands::Stack {
                command: stack::StackCommands::List { .. }
            }
        );
    }

    /// `peppy container status` examines each prerequisite, and with
    /// `--packages` the packages of the distribution alone.
    #[test]
    fn container_status_takes_the_packages_flag() {
        for (arguments, packages) in [
            (&["peppy", "container", "status"][..], false),
            (&["peppy", "container", "status", "--packages"][..], true),
        ] {
            let cli = Cli::try_parse_from(arguments).expect("the container status should parse");
            assert_matches!(
                cli.command,
                Commands::Container {
                    command: container::ContainerCommands::Status { packages: parsed }
                } if parsed == packages,
                "{arguments:?}"
            );
        }
    }

    /// Both hardware commands name one robot.
    #[test]
    fn hardware_commands_take_the_name_of_a_robot() {
        let command = |arguments: &[&str]| {
            Cli::try_parse_from([&["peppy", "hardware"], arguments].concat()).map(|cli| cli.command)
        };

        assert_matches!(
            command(&["setup", "so101"]),
            Ok(Commands::Hardware {
                command: hardware::HardwareCommands::Setup { robot }
            }) if robot == Path::new("so101")
        );
        assert_matches!(
            command(&["status", "./so101.json5"]),
            Ok(Commands::Hardware {
                command: hardware::HardwareCommands::Status { robot }
            }) if robot == Path::new("./so101.json5")
        );
        assert_matches!(command(&["setup"]), Err(_));
    }

    /// `peppy service serve` runs a honezd router when no engine is given, and
    /// refuses an unknown engine instead of starting without a router.
    #[test]
    fn service_serve_parses_its_messaging_engine() {
        for (arguments, expected) in [
            (
                &["peppy", "service", "serve"][..],
                daemon::MessagingEngine::Honez,
            ),
            (
                &["peppy", "service", "serve", "--messaging-engine", "mock"][..],
                daemon::MessagingEngine::Mock,
            ),
        ] {
            let cli = Cli::try_parse_from(arguments).expect("the service serve should parse");
            assert_matches!(
                cli.command,
                Commands::Service {
                    command: service::ServiceCommands::Serve { messaging_engine, .. }
                } if messaging_engine == expected,
                "{arguments:?}"
            );
        }

        let error =
            Cli::try_parse_from(["peppy", "service", "serve", "--messaging-engine", "zenoh"])
                .expect_err("`zenoh` names no messaging engine");
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(
            error
                .to_string()
                .contains("unknown messaging engine `zenoh`: use `honez` or `mock`"),
            "{error}"
        );
    }

    #[test]
    fn core_node_flag_parses_before_the_subcommand() {
        let cli = Cli::try_parse_from(["peppy", "--core-node", "robot-7", "info"])
            .expect("--core-node should parse at the root position too");
        assert_eq!(
            cli.core_node.as_ref().map(CoreNodeName::as_str),
            Some("robot-7")
        );
        assert_matches!(cli.command, Commands::Info {});
    }

    /// The daemon serves wall time and hosts whatever domains its launches
    /// declare, so a clock is chosen per instance: `node run` takes `--clock`
    /// and `service serve` leaves it to the instances it hosts.
    ///
    /// Clap refuses every unknown flag, so a refusal on its own is a fact
    /// about clap. Asserting the same flag parses on `node run` in the same
    /// test is what makes the refusal a fact about where `--clock` is wired.
    #[test]
    fn the_clock_flag_belongs_to_the_command_that_starts_an_instance() {
        // A let-else keeps the error value for the kind assertion below without
        // asking `Cli` for a `Debug` it does not derive.
        let Err(refusal) = Cli::try_parse_from(["peppy", "service", "serve", "--clock", "wall"])
        else {
            panic!("service serve should reject a clock argument");
        };
        assert_eq!(
            refusal.kind(),
            clap::error::ErrorKind::UnknownArgument,
            "the refusal must be about the flag itself: {refusal}"
        );
        Cli::try_parse_from(["peppy", "service", "serve"])
            .expect("service serve parses on its own");
        Cli::try_parse_from(["peppy", "node", "run", "probe:v1", "--clock", "wall"])
            .expect("`--clock` is live on the command that starts an instance");
    }

    /// `--restart` names one of the three policies and `--max-restarts`
    /// takes a positive count beside it; `peppy node add` takes both only
    /// with `--run`.
    #[test]
    fn the_restart_flags_take_a_policy_and_a_positive_cap() {
        let run =
            |flags: &[&'static str]| [&["peppy", "node", "run", "probe:v1"][..], flags].concat();
        let add = |flags: &[&'static str]| [&["peppy", "node", "add", "."][..], flags].concat();
        let count = |got: &str| {
            format!(
                "`--max-restarts` is a count of attempts in a row, from 1 to 4294967295; got \
                 `{got}`"
            )
        };
        let (zero, negative) = (count("0"), count("-1"));
        // Each argv with what parsing it must do: `Ok` names why it parses,
        // `Err` holds a substring of its refusal.
        for (args, expected) in [
            (
                run(&["--restart", "on_failure"]),
                Ok("`--restart` takes a policy"),
            ),
            (
                run(&["--restart", "always", "--max-restarts", "3"]),
                Ok("`--max-restarts` rides beside `--restart`"),
            ),
            (
                add(&["--run", "--restart", "never"]),
                Ok("`node add --run` takes the flags"),
            ),
            (
                run(&["--restart", "sometimes"]),
                Err("`--restart` is `never`, `on_failure` or `always`; got `sometimes`"),
            ),
            (run(&["--max-restarts", "2"]), Err("--restart <POLICY>")),
            (
                run(&["--restart", "on_failure", "--max-restarts", "0"]),
                Err(zero.as_str()),
            ),
            (
                run(&["--restart", "on_failure", "--max-restarts", "-1"]),
                Err(negative.as_str()),
            ),
            (
                run(&["--restart", "on_failure", "--max-restarts", "4294967295"]),
                Ok("the top of the range is a cap"),
            ),
            (
                run(&["--restart", "on_failure", "--max-restarts", "4294967296"]),
                Err("from 1 to 4294967295; got `4294967296`"),
            ),
            (add(&["--restart", "never"]), Err("--run")),
            (
                add(&["--run", "--restart", "on_failure", "--max-restarts", "-1"]),
                Err(negative.as_str()),
            ),
            (
                add(&["--run", "--max-restarts", "2"]),
                Err("--restart <POLICY>"),
            ),
        ] {
            let parsed = Cli::try_parse_from(&args);
            match expected {
                Ok(parses) => {
                    parsed.unwrap_or_else(|refusal| panic!("{args:?}: {parses}: {refusal}"));
                }
                Err(text) => {
                    let refusal = parsed
                        .err()
                        .unwrap_or_else(|| panic!("{args:?} is refused"))
                        .to_string();
                    assert!(refusal.contains(text), "{args:?}: {refusal}");
                }
            }
        }
    }

    /// An instance reads one clock, and a domain declaration assigns its
    /// publisher that domain, so naming both in one command is refused where
    /// the operator typed it.
    #[test]
    fn the_two_node_run_clock_flags_conflict() {
        assert!(
            Cli::try_parse_from([
                "peppy",
                "node",
                "run",
                "probe:v1",
                "-i",
                "probe_inst",
                "--clock",
                "wall",
                "--publish-clock",
                "robot_sim",
            ])
            .is_err(),
            "--clock and --publish-clock should conflict"
        );
    }

    /// A clock is a property of a running instance, so both flags need the
    /// run that `node add` chains.
    #[test]
    fn node_add_clock_flags_need_a_chained_run() {
        assert!(
            Cli::try_parse_from(["peppy", "node", "add", "probe:v1", "--clock", "wall"]).is_err(),
            "--clock should require --run"
        );
        assert!(
            Cli::try_parse_from([
                "peppy",
                "node",
                "add",
                "probe:v1",
                "--publish-clock",
                "robot_sim"
            ])
            .is_err(),
            "--publish-clock should require --run"
        );
    }

    #[test]
    fn mcp_subcommands_parse() {
        let cli = Cli::try_parse_from(["peppy", "mcp", "serve"]).expect("mcp serve parses");
        assert_matches!(
            cli.command,
            Commands::Mcp {
                command: mcp::McpCommands::Serve
            }
        );
        let cli = Cli::try_parse_from(["peppy", "mcp", "catalog", "camera_and_recording:v1"])
            .expect("mcp catalog parses");
        let Commands::Mcp {
            command: mcp::McpCommands::Catalog { exposure },
        } = cli.command
        else {
            panic!("expected mcp catalog");
        };
        assert_eq!(exposure, "camera_and_recording:v1");
    }

    /// `node init` takes the description of the node as an argument and
    /// refuses to parse without one, or with a blank one.
    #[test]
    fn node_init_requires_a_description() {
        let cli = Cli::try_parse_from(["peppy", "node", "init", "greeter", "A node that greets."])
            .expect("node init parses");
        let Commands::Node {
            command: node::NodeCommands::Init { description, .. },
        } = cli.command
        else {
            panic!("expected node init");
        };
        assert_eq!(description.as_str(), "A node that greets.");

        let missing = Cli::try_parse_from(["peppy", "node", "init", "greeter"])
            .expect_err("a node init without a description is refused");
        assert!(missing.to_string().contains("<DESCRIPTION>"), "{missing}");
        let blank = Cli::try_parse_from(["peppy", "node", "init", "greeter", "  "])
            .expect_err("a blank description is refused");
        assert!(blank.to_string().contains("blank"), "{blank}");
    }

    /// A description that starts with `-` is the description, not a flag,
    /// and the flags of `node init` still parse before and after it.
    #[test]
    fn a_node_init_description_can_start_with_a_hyphen() {
        for args in [
            &[
                "peppy",
                "node",
                "init",
                "lidar",
                "-90 to 90 degree scanner.",
                "--container",
            ][..],
            &[
                "peppy",
                "node",
                "init",
                "--container",
                "lidar",
                "-90 to 90 degree scanner.",
            ],
            &[
                "peppy",
                "node",
                "init",
                "lidar",
                "-90 to 90 degree scanner.",
                "--toolchain",
                "uv",
                "--container",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
            let Commands::Node {
                command:
                    node::NodeCommands::Init {
                        description,
                        with_container,
                        ..
                    },
            } = cli.command
            else {
                panic!("expected node init");
            };
            assert_eq!(
                description.as_str(),
                "-90 to 90 degree scanner.",
                "{args:?}"
            );
            assert!(with_container, "{args:?}");
        }
    }

    #[test]
    fn repo_search_text_parses() {
        let cli = Cli::try_parse_from(["peppy", "repo", "search", "gripper", "--text"])
            .expect("repo search --text parses");
        assert_matches!(
            cli.command,
            Commands::Repo {
                command: repo::RepoCommands::Search { text: true, .. }
            }
        );
    }

    #[test]
    fn repo_search_parses() {
        let cli = Cli::try_parse_from(["peppy", "repo", "search", "rgb_camera:v1", "--json"])
            .expect("repo search parses");
        let Commands::Repo {
            command: repo::RepoCommands::Search { query, text, json },
        } = cli.command
        else {
            panic!("expected repo search");
        };
        assert!(!text, "a search matches names unless `--text` is given");
        assert_eq!(query, "rgb_camera:v1");
        assert!(json);

        let cli = Cli::try_parse_from(["peppy", "repositories", "search", "rgb_camera:v1"])
            .expect("the repositories alias parses");
        assert_matches!(
            cli.command,
            Commands::Repo {
                command: repo::RepoCommands::Search { json: false, .. }
            }
        );

        let cli = Cli::try_parse_from(["peppy", "repo", "search", "-bot[0-9]+"])
            .expect("a pattern starting with `-` is a query, not a flag");
        let Commands::Repo {
            command: repo::RepoCommands::Search { query, .. },
        } = cli.command
        else {
            panic!("expected repo search");
        };
        assert_eq!(query, "-bot[0-9]+");
    }

    #[test]
    fn repo_show_parses() {
        let cli = Cli::try_parse_from(["peppy", "repo", "show", "rgb_camera:v1", "--json"])
            .expect("repo show parses");
        let Commands::Repo {
            command: repo::RepoCommands::Show { query, json },
        } = cli.command
        else {
            panic!("expected repo show");
        };
        assert_eq!(query, "rgb_camera:v1");
        assert!(json);

        let cli = Cli::try_parse_from(["peppy", "repo", "show", "-bot[0-9]+"])
            .expect("a pattern starting with `-` is a query, not a flag");
        let Commands::Repo {
            command: repo::RepoCommands::Show { query, json },
        } = cli.command
        else {
            panic!("expected repo show");
        };
        assert_eq!(query, "-bot[0-9]+");
        assert!(!json);
    }

    /// The exposure check rides `--check`; there is nothing to validate on
    /// a write, so asking for it there is a parse error rather than a
    /// silently ignored flag.
    #[test]
    fn repo_index_validate_mcp_exposures_requires_check() {
        let cli = Cli::try_parse_from([
            "peppy",
            "repo",
            "index",
            ".",
            "--check",
            "--validate-mcp-exposures",
        ])
        .expect("the flag pair parses");
        assert_matches!(
            cli.command,
            Commands::Repo {
                command: repo::RepoCommands::Index {
                    check: true,
                    validate_mcp_exposures: true,
                    ..
                }
            }
        );
        assert!(
            Cli::try_parse_from(["peppy", "repo", "index", ".", "--validate-mcp-exposures"])
                .is_err(),
            "--validate-mcp-exposures without --check is refused"
        );
    }

    /// `--id` pins the repository id (the reserved >= 2000 band); it answers
    /// the same question `--top` does, so the parser refuses the pair rather
    /// than silently honoring one half.
    #[test]
    fn repo_add_id_flag_parses_and_conflicts_with_top() {
        let cli = Cli::try_parse_from(["peppy", "repo", "add", "/hub", "--id", "2000"])
            .expect("repo add --id parses");
        assert_matches!(
            cli.command,
            Commands::Repo {
                command: repo::RepoCommands::Add {
                    id: Some(2000),
                    top: false,
                    ..
                }
            }
        );
        assert!(
            Cli::try_parse_from(["peppy", "repo", "add", "/hub", "--id", "2000", "--top"]).is_err(),
            "--id with --top is refused"
        );
    }

    /// Exposures are published by writing the document and listing it in a
    /// launcher; there is no publication command, and the parser knows no
    /// such word.
    #[test]
    fn repo_exposure_is_not_a_command() {
        let err = Cli::try_parse_from(["peppy", "repo", "exposure", "camera.json5"])
            .expect_err("an unknown subcommand is a parse error");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    /// `stack build` takes every argument `stack launch` takes, so a launch
    /// line runs as a build by swapping the subcommand alone. Both variants
    /// carry one `LauncherArgs`, so what this parses is that every flag
    /// reaches it.
    #[test]
    fn stack_build_takes_every_stack_launch_argument() {
        let command_line = [
            "peppy",
            "stack",
            "build",
            "openarm_simulation",
            "--place",
            "robot_onboard@self",
            "--with",
            "mujoco,extras=on",
            "--with",
            "alpha.xr_commander",
            "--node-add-idle-timeout-secs",
            "5",
            "--node-build-idle-timeout-secs",
            "6",
            "--node-run-idle-timeout-secs",
            "7",
            "--max-timeout-secs",
            "8",
            "--rebuild",
        ];
        let cli = match Cli::try_parse_from(command_line) {
            Ok(cli) => cli,
            Err(error) => panic!("`stack build` should take every launch argument: {error}"),
        };

        let Commands::Stack {
            command: stack::StackCommands::Build(build),
        } = cli.command
        else {
            panic!("`stack build` parses as a build");
        };
        assert_eq!(
            build.launcher.launcher_config_path,
            Path::new("openarm_simulation")
        );
        assert_eq!(
            build.launcher.placement.places,
            [(
                config::runtime::Name::new("robot_onboard").unwrap(),
                config::runtime::CoreNodeTarget::Coordinator
            )]
        );
        assert!(!build.launcher.placement.local);
        assert!(build.launcher.rebuild);
        let words: Vec<String> = build
            .launcher
            .with
            .words
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(words, ["mujoco", "extras=on", "alpha.xr_commander"]);
        assert_eq!(build.launcher.timeouts.node_add_idle_timeout_secs, 5);
        assert_eq!(build.launcher.timeouts.node_build_idle_timeout_secs, 6);
        assert_eq!(build.launcher.timeouts.node_run_idle_timeout_secs, 7);
        assert_eq!(build.launcher.timeouts.max_timeout_secs, Some(8));
    }

    /// `--publish` and its platforms belong to `stack build`, and
    /// `--platforms` needs `--publish`.
    #[test]
    fn stack_build_takes_publish_and_its_platforms() {
        let cli = Cli::try_parse_from([
            "peppy",
            "stack",
            "build",
            "openarm_simulation",
            "--publish",
            "--platforms",
            "linux/amd64,linux/arm64",
        ])
        .expect("`stack build --publish --platforms` parses");
        let Commands::Stack {
            command: stack::StackCommands::Build(build),
        } = cli.command
        else {
            panic!("`stack build` parses as a build");
        };
        assert!(build.publish);
        assert_eq!(
            build.platforms,
            [
                core_node_api::encoding::ArtifactPlatform::LinuxAmd64,
                core_node_api::encoding::ArtifactPlatform::LinuxArm64
            ]
        );
        assert!(
            Cli::try_parse_from([
                "peppy",
                "stack",
                "build",
                "openarm_simulation",
                "--platforms",
                "linux/arm64",
            ])
            .is_err(),
            "--platforms needs --publish"
        );
        assert!(
            Cli::try_parse_from([
                "peppy",
                "stack",
                "build",
                "openarm_simulation",
                "--publish",
                "--platforms",
                "linux/riscv64",
            ])
            .is_err(),
            "a platform peppy does not build for is refused"
        );
        assert!(
            Cli::try_parse_from([
                "peppy",
                "stack",
                "launch",
                "openarm_simulation",
                "--publish"
            ])
            .is_err(),
            "only a build publishes"
        );
    }

    /// `node publish --platforms` takes the OCI spelling of each platform,
    /// comma-separated, and refuses any other spelling.
    #[test]
    fn node_publish_takes_platforms_in_their_oci_spelling() {
        let cli = Cli::try_parse_from([
            "peppy",
            "node",
            "publish",
            "camera:v1",
            "--platforms",
            "linux/arm64,linux/amd64",
        ])
        .expect("`node publish --platforms` parses");
        let Commands::Node {
            command: node::NodeCommands::Publish { platforms, .. },
        } = cli.command
        else {
            panic!("`node publish` parses as a publish");
        };
        assert_eq!(
            platforms,
            [
                core_node_api::encoding::ArtifactPlatform::LinuxArm64,
                core_node_api::encoding::ArtifactPlatform::LinuxAmd64
            ]
        );
        assert!(
            Cli::try_parse_from([
                "peppy",
                "node",
                "publish",
                "camera:v1",
                "--platforms",
                "arm64"
            ])
            .is_err(),
            "a platform without its OS is refused"
        );
    }

    /// `--local` is the other half of the placement grammar, and a build
    /// takes it exactly as a launch does.
    #[test]
    fn stack_build_takes_local_placement() {
        let cli = Cli::try_parse_from(["peppy", "stack", "build", "openarm_simulation", "--local"])
            .expect("`stack build --local` parses");
        let Commands::Stack {
            command: stack::StackCommands::Build(build),
        } = cli.command
        else {
            panic!("`stack build` parses as a build");
        };
        assert!(build.launcher.placement.local);
        assert!(build.launcher.placement.places.is_empty());
    }

    #[test]
    fn halt_commands_belong_to_stack() {
        let halt = Cli::try_parse_from(["peppy", "stack", "halt", "--core-node", "peer"]).unwrap();
        assert_matches!(
            halt.command,
            Commands::Stack {
                command: stack::StackCommands::Halt
            }
        );
        let clear = Cli::try_parse_from(["peppy", "stack", "clear-halt"]).unwrap();
        assert_matches!(
            clear.command,
            Commands::Stack {
                command: stack::StackCommands::ClearHalt
            }
        );
        let error = Cli::try_parse_from(["peppy", "fleet"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    /// `stack list --json` parses, and the flag is off by default.
    #[test]
    fn stack_list_json_flag_parses() {
        let cli = Cli::try_parse_from(["peppy", "stack", "list", "--json"]).expect("parses");
        assert_matches!(
            cli.command,
            Commands::Stack {
                command: stack::StackCommands::List { json: true }
            }
        );
        let cli = Cli::try_parse_from(["peppy", "stack", "list"]).expect("parses");
        assert_matches!(
            cli.command,
            Commands::Stack {
                command: stack::StackCommands::List { json: false }
            }
        );
    }

    /// `stack topics --json` parses, and the flag is off by default.
    #[test]
    fn stack_topics_json_flag_parses() {
        let cli = Cli::try_parse_from(["peppy", "stack", "topics", "--json"]).expect("parses");
        assert_matches!(
            cli.command,
            Commands::Stack {
                command: stack::StackCommands::Topics { json: true }
            }
        );
        let cli = Cli::try_parse_from(["peppy", "stack", "topics"]).expect("parses");
        assert_matches!(
            cli.command,
            Commands::Stack {
                command: stack::StackCommands::Topics { json: false }
            }
        );
    }

    #[test]
    fn core_node_flag_defaults_to_none() {
        let cli = Cli::try_parse_from(["peppy", "stack", "list"]).expect("plain parse");
        assert_eq!(cli.core_node, None, "absent flag targets the local daemon");
    }

    /// `--version` is answered by the parser itself, before the app context
    /// or the daemon come into play, so a freshly extracted binary on a
    /// machine with no peppy state still states which release it is.
    #[test]
    fn version_flag_prints_the_release_tag() {
        for flag in ["--version", "-V"] {
            let err = Cli::try_parse_from(["peppy", flag])
                .expect_err("--version ends parsing with a DisplayVersion error");
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
            assert_eq!(err.to_string().trim_end(), format!("peppy {PEPPY_VERSION}"));
        }
    }

    /// A malformed `--core-node` is rejected at parse time by the
    /// [`CoreNodeName`] rules that `service serve --core-node-name` and
    /// `peppy_config.json5` share, rather than becoming an unreachable request
    /// target.
    #[test]
    fn core_node_flag_rejects_invalid_names() {
        let long = "x".repeat(config::runtime::MAX_CORE_NODE_NAME_LEN + 1);
        for bad in ["", "   ", "has space", "robot/7", long.as_str()] {
            assert!(
                Cli::try_parse_from(["peppy", "stack", "list", "--core-node", bad]).is_err(),
                "--core-node {bad:?} should be rejected"
            );
        }
    }

    /// `self` means "the daemon this command targets", which omitting the
    /// flag already says, so `--core-node self` is refused as reserved.
    #[test]
    fn core_node_flag_rejects_the_reserved_self_name() {
        let error = Cli::try_parse_from(["peppy", "stack", "list", "--core-node", "self"])
            .expect_err("--core-node self should be rejected");
        assert!(
            error.to_string().contains("is reserved"),
            "the refusal names the reserved word, got: {error}"
        );
    }

    /// Every spelling of the group parses, and a subcommand or a flag the
    /// group does not have is refused, with no alias to fall back on.
    #[test]
    fn platform_subcommands_parse() {
        for args in [
            vec!["peppy", "platform", "login", "--no-browser"],
            vec!["peppy", "platform", "login", "--no-enroll"],
            vec!["peppy", "platform", "login", "-y"],
            vec![
                "peppy",
                "platform",
                "login",
                "--workspace",
                "w",
                "--project",
                "p",
            ],
            vec!["peppy", "platform", "workspace", "show", "--json"],
            vec!["peppy", "platform", "workspace", "list", "--json"],
            vec!["peppy", "platform", "workspace", "use"],
            vec!["peppy", "platform", "workspace", "use", "Robotics lab"],
            vec!["peppy", "platform", "workspace", "clear"],
            vec!["peppy", "platform", "project", "show"],
            vec!["peppy", "platform", "project", "list", "--workspace", "Lab"],
            vec!["peppy", "platform", "project", "use"],
            vec!["peppy", "platform", "project", "use", "Field"],
            vec![
                "peppy",
                "platform",
                "project",
                "use",
                "Field",
                "--workspace",
                "w",
            ],
            vec!["peppy", "platform", "project", "clear"],
            vec!["peppy", "platform", "login", "--api-url", "http://x:3000"],
            vec!["peppy", "platform", "logout"],
            vec!["peppy", "platform", "logout", "--api-url", "http://x:3000"],
            vec!["peppy", "platform", "--api-url", "http://x:3000", "whoami"],
            vec![
                "peppy",
                "platform",
                "router",
                "start",
                "--api-url",
                "http://x:3000",
            ],
            vec!["peppy", "platform", "whoami", "--json"],
            vec![
                "peppy",
                "platform",
                "enroll",
                "--workspace",
                "w",
                "--project",
                "p1",
                "--replace",
                "-y",
            ],
            vec!["peppy", "platform", "unenroll", "--local-only", "--yes"],
            vec!["peppy", "platform", "status", "--json"],
            vec!["peppy", "platform", "router", "restart", "-y"],
            vec![
                "peppy",
                "platform",
                "router",
                "restart",
                "--workspace",
                "w",
                "--project",
                "p",
            ],
            vec!["peppy", "platform", "router", "start", "--project", "p"],
            vec![
                "peppy",
                "platform",
                "peers",
                "--workspace",
                "w",
                "--project",
                "p",
            ],
        ] {
            assert!(
                Cli::try_parse_from(args.clone()).is_ok(),
                "{args:?} should parse"
            );
        }

        for args in [
            vec!["peppy", "auth", "whoami"],
            vec!["peppy", "platform", "login", "--no-configure"],
            vec!["peppy", "platform", "login", "--no-enroll", "--yes"],
            vec![
                "peppy",
                "platform",
                "login",
                "--no-enroll",
                "--project",
                "p",
            ],
            vec![
                "peppy",
                "platform",
                "login",
                "--no-enroll",
                "--workspace",
                "w",
            ],
            vec!["peppy", "platform", "not-a-subcommand"],
            vec!["peppy", "platform", "router"],
            vec!["peppy", "platform", "workspace"],
            vec!["peppy", "platform", "project", "switch"],
            vec!["peppy", "platform", "workspace", "use", "a", "b"],
            vec!["peppy", "platform", "enroll", "--name", "robot-7"],
            vec!["peppy", "platform", "context", "show"],
            vec!["peppy", "platform", "configure"],
            vec!["peppy", "platform", "workspaces"],
            vec!["peppy", "platform", "projects"],
            vec!["peppy", "platform", "router", "stop"],
        ] {
            assert!(
                Cli::try_parse_from(args.clone()).is_err(),
                "{args:?} should be refused"
            );
        }
    }

    /// `--api-url` is one flag of the group, read from before and from after
    /// the subcommand, down to a nested one.
    #[test]
    fn the_api_url_of_the_group_is_read_from_either_side_of_the_subcommand() {
        for args in [
            vec!["peppy", "platform", "--api-url", "http://x:3000", "status"],
            vec!["peppy", "platform", "status", "--api-url", "http://x:3000"],
            vec![
                "peppy",
                "platform",
                "project",
                "list",
                "--api-url",
                "http://x:3000",
            ],
        ] {
            let cli = Cli::try_parse_from(args.clone()).expect("parses");
            let Commands::Platform { api_url, .. } = cli.command else {
                panic!("{args:?} is a platform command");
            };
            assert_eq!(api_url.as_deref(), Some("http://x:3000"), "{args:?}");
        }
    }

    /// `status` is its own command (the enrollment and the router link), not a
    /// spelling of `whoami` (the signed-in identity).
    #[test]
    fn platform_status_is_not_whoami() {
        let cli = Cli::try_parse_from(["peppy", "platform", "status"]).expect("status parses");
        assert_matches!(
            cli.command,
            Commands::Platform {
                command: platform::PlatformCommands::Status { .. },
                ..
            }
        );
    }

    #[test]
    fn update_command_flags_parse_and_enforce_conflicts() {
        let cli = Cli::try_parse_from(["peppy", "update"]).expect("plain update parses");
        assert_matches!(
            cli.command,
            Commands::Update {
                check: false,
                version: None,
                force: false,
                yes: false,
            }
        );

        let cli = Cli::try_parse_from(["peppy", "update", "--check"]).expect("--check parses");
        assert_matches!(
            cli.command,
            Commands::Update {
                check: true,
                version: None,
                force: false,
                yes: false,
            }
        );

        let cli = Cli::try_parse_from(["peppy", "update", "--version", "0.38.4", "--force", "-y"])
            .expect("version, force, and -y parse");
        let Commands::Update {
            check,
            version,
            force,
            yes,
        } = cli.command
        else {
            panic!("expected update command");
        };
        assert!(!check);
        assert_eq!(
            version.map(update::ReleaseVersion::tag).as_deref(),
            Some("v0.38.4")
        );
        assert!(force);
        assert!(yes);

        for (invalid, kind) in [
            (
                vec!["peppy", "update", "--check", "--force"],
                clap::error::ErrorKind::ArgumentConflict,
            ),
            (
                vec!["peppy", "update", "--check", "--yes"],
                clap::error::ErrorKind::ArgumentConflict,
            ),
            (
                vec!["peppy", "update", "--check", "--version", "v0.39.0"],
                clap::error::ErrorKind::ArgumentConflict,
            ),
            (
                vec!["peppy", "update", "--version", "not-a-version"],
                clap::error::ErrorKind::ValueValidation,
            ),
        ] {
            let err = Cli::try_parse_from(invalid.clone()).expect_err("should be refused");
            assert_eq!(err.kind(), kind, "{invalid:?}: {err}");
        }
    }
}
