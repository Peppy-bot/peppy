mod benchmark;
mod goal;
mod join;
mod launch;
mod list;
mod remove;
mod reset;
mod resolve;
mod topics;

pub use list::{FederationReport, list_nodes_collecting, list_nodes_json_collecting};
pub use resolve::{
    LaunchSelection, LauncherResolver, ResolvedLaunch, parse_selections, resolve_rendered,
    write_selection_records,
};
pub use topics::{TopicsOutput, topics_collecting};

use std::path::PathBuf;
use std::sync::Arc;

use clap::Subcommand;
use tracing::info;

use config::runtime::CopyName;
use core_node_api::encoding::{
    CopyReference, LaunchEnvironment, LaunchGoal, LaunchWord, SelectionWord, StackBuildGoal,
};
use stack_goal::DEFAULT_BUDGETS;

use super::{Command, robot_leases};
use crate::{context::AppContext, error::Error as CommandError};
use daemon_config::daemon_interface::robot_leases::RobotLeasesMember;

#[derive(Debug, Subcommand)]
pub enum StackCommands {
    /// Launch a stack from a launcher, replacing the current node stack.
    Launch(LauncherArgs),
    /// Build every node a launch would run, replacing the node stack, and start none.
    ///
    /// Each node is built on the machine the launch places it on. Takes every
    /// argument `stack launch` takes, so a later `stack launch` with the same
    /// launcher, placement and `--with` words starts from these builds. Run it
    /// on the machine whose disk you image; every machine booted from that
    /// image launches without building, once each has its own
    /// `core_node_name` in `~/.peppy/conf/peppy_config.json5`.
    ///
    /// With `--publish`, each machine pushes the .sif of each container node
    /// it builds to the `publish_repository` of this daemon, with its own
    /// registry credentials, and the command ends with one line for each node
    /// and platform it did not publish.
    Build(StackBuildArgs),
    /// Add a copy of one of the launcher's options to the running stack.
    ///
    /// The copy's instances are minted as `NAME_<instance-id>`, the way
    /// `node run` adds an instance of a node. Where the option's fragments use
    /// `add_links`, the copy also joins its instances to a running instance's
    /// `one_or_more` or `zero_or_more` slot, which `stack list` then shows
    /// under the copy.
    Join {
        /// The copy to add: an option of an axis the running launcher runs as
        /// copies, the name the copy runs under, which prefixes every
        /// instance id it creates, and after `@` the machine that runs its
        /// base, the coordinator when no machine is given (`self` also names
        /// it).
        #[arg(value_name = "OPTION:NAME[@CORE_NODE]", value_parser = parse_copy_reference)]
        copy: CopyReference,
        #[command(flatten)]
        with: JoinWords,
        /// Override an argument of one of the copy's instances with a JSON5
        /// value; the instance id is the one written in the option's fragment.
        #[arg(long = "set-arguments", value_name = "INSTANCE.ARGUMENT=JSON5")]
        arguments: Vec<core_node_api::encoding::ArgumentOverride>,
        #[command(flatten)]
        timeouts: StackTimeouts,
    },
    /// Stop and remove every instance of one copy, and take the members it
    /// added out of the running sets.
    ///
    /// A removal that would leave a `one_or_more` slot with no member is
    /// refused, naming the slot, and so is the removal of the last copy of a
    /// `one_or_more` axis, naming the copy and the axis.
    Remove {
        /// The copy's name, as listed by `stack list`.
        #[arg(value_parser = parse_copy_name)]
        name: CopyName,
    },
    /// Halt the whole stack until `peppy stack clear-halt`, even across daemon restarts.
    ///
    /// The coordinator ends every lease and refuses new moves. Clients cancel
    /// their moves and backbones that follow the fleet hold their robots.
    Halt,
    /// Clear the stack-wide halt. Nothing restarts automatically.
    ClearHalt,
    /// List nodes, copies, active leases and the halt state.
    ///
    /// Each coordinator or standalone daemon reports its leases and halt.
    /// Targeting a participant lists only its slice.
    List {
        /// Emit machine-readable JSON on stdout, with the log lines on
        /// stderr.
        #[arg(long)]
        json: bool,
    },
    /// Print the flat launcher a composed launch would run, and the report
    /// of what the selection did.
    ///
    /// Needs no running stack and touches nothing: the flattened
    /// `launcher/v1` document goes to stdout, so it doubles as the escape
    /// hatch (flatten, hand-edit, launch the flat file), while the
    /// resolution report and the log lines go to stderr. A flat document
    /// declares no axis, so the launch of one that keeps a
    /// `robot_membership` scope refuses it.
    ///
    /// With `--selections`, resolves each selection that a file lists and
    /// prints one JSON record for each, for a program that checks many
    /// selections of one launcher.
    Resolve {
        /// The launcher to resolve: a repository launcher's name, or a path
        /// to a `launcher/v1` file.
        #[arg(value_name = "LAUNCHER")]
        launcher_config_path: PathBuf,
        #[command(flatten)]
        with: LaunchWords,
        #[command(flatten)]
        joins: LaunchJoins,
        /// Resolve each selection that FILE lists, `-` for stdin, in place of
        /// the one selection that `--with` and `--join` write. Each line of
        /// FILE is one selection, a JSON object: `with` lists its `--with`
        /// words and `join` its `--join` copies, one word or one copy in each
        /// string, and `{}` is the launch with no word. The launcher is read
        /// one time for all the selections. What the checks read from this
        /// machine's caches for a deployment is read at the first selection
        /// that deploys it, and is kept for the selections after it.
        ///
        /// Stdout gets one JSON object on a line for each selection, in the
        /// order of FILE: `{"launcher": ..., "report": [...]}` with the flat
        /// launcher as JSON and the lines of the resolution report, or
        /// `{"error": "..."}` with the message that the command fails with
        /// for that selection alone. JSON has no NaN and no infinity, so such
        /// a number of the flat launcher is `null` in a record. A selection
        /// that fails gives an `error` record and does not change the exit
        /// status. The command fails, and prints no record, when the launcher
        /// does not load, when FILE cannot be read or when a line of FILE is
        /// not a selection.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["words", "joins"])]
        selections: Option<PathBuf>,
    },
    /// Tear the node stack down to an empty state.
    ///
    /// Clears the targeted daemon alone: its stack slice, and any federated
    /// reservation holding the machine (`--core-node` picks a remote daemon;
    /// the default is the local one). When the target holds one slice of a
    /// launch the rest of the system is still running, says so.
    ///
    /// With `--federated`, also tears down every other machine that launch
    /// holds. Participants are REDISCOVERED by query rather than remembered:
    /// keyed on the launch the target's slice names, or on the target's own
    /// coordinator name when its slice is gone, so it works after a daemon
    /// restart and finds machines held by a reservation alone.
    Reset {
        /// Tear down every slice of the launch, from whichever machine this is
        /// run on, rather than just this daemon's.
        #[arg(long)]
        federated: bool,
    },
    /// Benchmark the latency of every interface wiring each node to its direct
    /// dependencies, measured against the already-running stack.
    ///
    /// Every number is a real-payload-sized messaging round-trip: to the
    /// service, to the goal service of the action, or, for a topic, to the
    /// framework of its producer node. The user handler is never invoked, and
    /// benchmarking never publishes onto a real topic or creates a goal. For
    /// the rate, the losses and the delivery latency of the live messages of
    /// each topic, use `peppy stack topics`.
    Benchmark {
        /// Timed samples per interface (after warmup).
        #[arg(long, default_value_t = 200)]
        samples: u32,
        /// Warmup samples per interface, discarded before measuring.
        #[arg(long, default_value_t = 20)]
        warmup: u32,
        /// Per-sample probe timeout in milliseconds.
        #[arg(long, default_value_t = 2000)]
        per_sample_timeout_ms: u64,
    },
    /// Show the rate, the losses and the delivery latency of each topic of
    /// the running stack.
    ///
    /// Each node measures the topics it publishes and subscribes to at all
    /// times. One row for each subscriber of each topic gives the rate
    /// declared for the topic, the rate its producer publishes at, the rate
    /// the subscriber receives at, the messages the transport lost, the
    /// messages the queue of a subscriber that keeps only the latest ones
    /// dropped, and the delivery latency. A topic whose published rate is
    /// below its declared rate is marked `below rate`. Asks every live core
    /// node of the federation.
    Topics {
        /// Print the topics as one line of JSON.
        #[arg(long)]
        json: bool,
    },
}

/// What `stack build` takes.
#[derive(Debug, clap::Args)]
pub struct StackBuildArgs {
    #[command(flatten)]
    pub launcher: LauncherArgs,
    /// Push the .sif of each container node the build builds to the
    /// `publish_repository` of this daemon. The command exits non-zero when
    /// a container node is not published, after its report.
    #[arg(long)]
    pub publish: bool,
    /// Platforms each machine builds and pushes beside its own,
    /// comma-separated: linux/amd64, linux/arm64. Needs `--publish`.
    #[arg(
        long,
        value_delimiter = ',',
        requires = "publish",
        value_parser = core_node_api::encoding::ArtifactPlatform::parse
    )]
    pub platforms: Vec<core_node_api::encoding::ArtifactPlatform>,
}

impl From<LauncherArgs> for StackBuildArgs {
    /// A build of `launcher` that publishes nothing.
    fn from(launcher: LauncherArgs) -> Self {
        Self {
            launcher,
            publish: false,
            platforms: Vec::new(),
        }
    }
}

/// What `stack launch` and `stack build` take.
#[derive(Debug, clap::Args)]
pub struct LauncherArgs {
    /// The launcher: a repository launcher's name, or a path to a
    /// `launcher/v1` file.
    #[arg(value_name = "LAUNCHER")]
    pub launcher_config_path: PathBuf,
    #[command(flatten)]
    pub placement: launch::PlacementArgs,
    #[command(flatten)]
    pub with: LaunchWords,
    #[command(flatten)]
    pub joins: LaunchJoins,
    #[command(flatten)]
    pub timeouts: StackTimeouts,
    /// Build every node from its staged sources even when a cached
    /// artifact built from byte-identical sources exists. Applies to
    /// each node build of the launch, on this daemon and on every peer.
    #[arg(long)]
    pub rebuild: bool,
    /// Resolve and build only the nodes the launch runs. Without it, the
    /// launch also builds on this daemon each node that a join of an
    /// option of a `robot_membership` scope can bring, so that such a join
    /// here builds nothing.
    #[arg(long)]
    pub no_prebuild: bool,
}

/// The phase budgets a launch or a join runs under, each idle budget a
/// positive number of seconds. Each flag defaults to its field of
/// [`DEFAULT_BUDGETS`].
#[derive(clap::Args, Debug)]
pub struct StackTimeouts {
    /// Idle timeout in seconds for the node add phase (resets on git/http
    /// progress or sub-process output).
    #[arg(long, default_value_t = DEFAULT_BUDGETS.node_add_idle_timeout_secs, value_parser = clap::value_parser!(u64).range(1..))]
    pub node_add_idle_timeout_secs: u64,
    /// Idle timeout in seconds for the node build phase (resets on build
    /// output, bytes written to disk, or CPU time the build burns).
    #[arg(long, default_value_t = DEFAULT_BUDGETS.node_build_idle_timeout_secs, value_parser = clap::value_parser!(u64).range(1..))]
    pub node_build_idle_timeout_secs: u64,
    /// Idle timeout in seconds for the node run-startup phase (resets on
    /// subprocess output until the node signals ready).
    #[arg(long, default_value_t = DEFAULT_BUDGETS.node_run_idle_timeout_secs, value_parser = clap::value_parser!(u64).range(1..))]
    pub node_run_idle_timeout_secs: u64,
    /// Absolute maximum in seconds for the whole operation. Unset, only the
    /// idle timeouts apply.
    #[arg(long)]
    pub max_timeout_secs: Option<u64>,
}

impl StackTimeouts {
    /// The budgets a goal carries, before the caller's environment is added.
    pub fn budgets(&self) -> core_node_api::encoding::StackBudgets {
        core_node_api::encoding::StackBudgets::new(
            self.node_add_idle_timeout_secs,
            self.node_build_idle_timeout_secs,
            self.node_run_idle_timeout_secs,
            self.max_timeout_secs,
        )
    }
}

/// The copies `--join OPTION:NAME[@CORE_NODE]` composes with a launch,
/// shared by launch, build, and resolve.
#[derive(Debug, clap::Args, Default)]
pub struct LaunchJoins {
    /// A copy of OPTION, one of an axis that runs as copies, named NAME in
    /// the launch, its base on `CORE_NODE` (the coordinator when no machine is
    /// given, which `self` also names): joined onto the launch as `stack
    /// join OPTION:NAME@CORE_NODE` joins one onto the running stack, and
    /// started with it by `stack launch`, its nodes built with it by `stack
    /// build`. Repeatable and comma-separated, once per copy, each joined
    /// onto the plan the ones before it left; `NAME.option` words address it
    /// as they do a copy the file lists.
    #[arg(
        long = "join",
        value_name = "OPTION:NAME[@CORE_NODE]",
        value_delimiter = ',',
        value_parser = parse_copy_reference,
        action = clap::ArgAction::Append
    )]
    pub joins: Vec<CopyReference>,
}

/// The one spelling for "a copy NAME of OPTION on `CORE_NODE`": the option
/// before the colon, the copy's name after it, held to a copy name's
/// grammar, and after `@` the machine of its base. `stack join` takes it as
/// its positional, and `--join` joins the copy onto a launch.
fn parse_copy_reference(raw: &str) -> Result<CopyReference, String> {
    raw.parse()
        .map_err(|error: core_node_api::encoding::WordError| error.to_string())
}

/// A copy's name, as `stack remove` takes it.
fn parse_copy_name(raw: &str) -> Result<CopyName, String> {
    CopyName::new(raw.trim()).map_err(|error| error.to_string())
}

/// The `--with` words of `stack join`: each selects an option of the copied
/// option's own axes.
#[derive(Debug, clap::Args, Default)]
pub struct JoinWords {
    /// Select one option of the copied option's own axes: `option` or
    /// `axis=option`. After `@`, the machine that runs the part the option
    /// brings, `self` naming the coordinator; with no machine the part runs
    /// with the copy's base. Write an option the launcher entry or the
    /// fragment selects again with a machine to place its part. Repeatable
    /// and comma-separated.
    #[arg(
        long = "with",
        value_name = "option|axis=option[@CORE_NODE]",
        value_delimiter = ',',
        value_parser = parse_selection_word,
        action = clap::ArgAction::Append
    )]
    pub words: Vec<SelectionWord>,
}

/// The `--with` words of launch, build and resolve.
#[derive(Debug, clap::Args, Default)]
pub struct LaunchWords {
    /// Select one option of a `components` axis: `option` or `axis=option`.
    /// The words swap what the launcher deploys on its `one` axes and turn
    /// `zero_or_one` axes on, reaching the axes of the fragments those
    /// selections run. `NAME.option` or `NAME.axis=option` selects an own
    /// axis of the copy NAME, one the file lists or one `--join` adds, and
    /// after `@` the machine that runs the part that option brings, `self`
    /// naming the coordinator. A stack instance runs where its `core_node`
    /// link says, so a word of the stack names no machine. Repeatable and
    /// comma-separated.
    ///
    /// The words travel to the coordinator as written, like `--local`:
    /// only the daemon holds a repository launcher's document, so only
    /// it knows which axes exist.
    #[arg(
        long = "with",
        value_name = "[NAME.]option|axis=option[@CORE_NODE]",
        value_delimiter = ',',
        value_parser = parse_launch_word,
        action = clap::ArgAction::Append
    )]
    pub words: Vec<LaunchWord>,
}

fn parse_selection_word(raw: &str) -> Result<SelectionWord, String> {
    raw.parse()
        .map_err(|error: core_node_api::encoding::WordError| error.to_string())
}

fn parse_launch_word(raw: &str) -> Result<LaunchWord, String> {
    raw.parse()
        .map_err(|error: core_node_api::encoding::WordError| error.to_string())
}

impl StackCommands {
    /// Whether the command prints data that a program reads on standard
    /// output, so its log lines go to standard error: the flat launcher or
    /// the records of `resolve`, and the document of `list --json` and of
    /// `topics --json`.
    pub fn prints_data(&self) -> bool {
        matches!(
            self,
            Self::Resolve { .. } | Self::List { json: true } | Self::Topics { json: true }
        )
    }
}

#[derive(Debug)]
pub struct StackCommand {
    pub command: StackCommands,
}

impl Command for StackCommand {
    fn execute(self, ctx: &Arc<AppContext>) -> Result<(), CommandError> {
        match self.command {
            StackCommands::Join {
                copy,
                with,
                arguments,
                timeouts,
            } => join::join(ctx, copy, with.words, arguments, &timeouts),
            StackCommands::Remove { name } => remove::remove(ctx, name),
            StackCommands::Halt => {
                robot_leases::set_halt(ctx, RobotLeasesMember::Halt)?;
                println!("The stack is halted. No robot moves until `peppy stack clear-halt`.");
                Ok(())
            }
            StackCommands::ClearHalt => {
                robot_leases::set_halt(ctx, RobotLeasesMember::ClearHalt)?;
                println!(
                    "The halt is cleared. Nothing restarts automatically. Each client must take its leases again."
                );
                Ok(())
            }
            StackCommands::List { json } => list::list_nodes(ctx, json),
            StackCommands::Reset { federated } => reset::reset_stack(ctx, federated),
            StackCommands::Resolve {
                launcher_config_path,
                with,
                joins,
                selections,
            } => {
                let input = resolve::ResolveInput::parse(with.words, joins.joins, selections)?;
                resolve::resolve(launcher_config_path, input)
            }
            StackCommands::Launch(args) => {
                info!("Launching stack...");
                launch::launch::<LaunchGoal>(ctx, args, None, launch::caller_launch_environment())
            }
            StackCommands::Build(StackBuildArgs {
                launcher,
                publish,
                platforms,
            }) => {
                info!("Building stack...");
                let publish = publish.then_some(core_node_api::encoding::StackPublish {
                    extra_platforms: platforms,
                });
                launch::launch::<StackBuildGoal>(
                    ctx,
                    launcher,
                    publish,
                    LaunchEnvironment::default(),
                )
            }
            StackCommands::Benchmark {
                samples,
                warmup,
                per_sample_timeout_ms,
            } => {
                info!("Benchmarking stack...");
                benchmark::benchmark(ctx, samples, warmup, per_sample_timeout_ms)
            }
            StackCommands::Topics { json } => topics::topics(ctx, json),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct StackCli {
        #[command(subcommand)]
        command: StackCommands,
    }

    fn parsed(arguments: &[&str]) -> StackCommands {
        StackCli::try_parse_from(std::iter::once("stack").chain(arguments.iter().copied()))
            .expect("the command parses")
            .command
    }

    /// A launch, a build and a join with no budget flag send the shared
    /// default budgets, the only defaults of these budgets.
    #[test]
    fn the_budget_flags_default_to_the_shared_default_budgets() {
        let StackCommands::Join { timeouts, .. } = parsed(&["join", "so101_sim:bravo"]) else {
            unreachable!("`stack join` parses into `Join`")
        };
        assert_eq!(timeouts.budgets(), DEFAULT_BUDGETS);
        for subcommand in ["launch", "build"] {
            let args = match parsed(&[subcommand, "waldo_fleet_simulation"]) {
                StackCommands::Launch(args) => args,
                StackCommands::Build(build) => build.launcher,
                _ => unreachable!("`stack {subcommand}` parses into its launcher arguments"),
            };
            assert_eq!(args.timeouts.budgets(), DEFAULT_BUDGETS, "{subcommand}");
        }
    }

    /// A flag replaces its own budget and leaves the others at their
    /// defaults.
    #[test]
    fn a_budget_flag_replaces_its_own_budget() {
        let StackCommands::Join { timeouts, .. } = parsed(&[
            "join",
            "so101_sim:bravo",
            "--node-build-idle-timeout-secs",
            "900",
            "--max-timeout-secs",
            "3600",
        ]) else {
            unreachable!("`stack join` parses into `Join`")
        };
        assert_eq!(
            timeouts.budgets(),
            core_node_api::encoding::StackBudgets {
                node_build_idle_timeout_secs: 900,
                max_timeout_secs: Some(3600),
                ..DEFAULT_BUDGETS
            }
        );
    }
}
