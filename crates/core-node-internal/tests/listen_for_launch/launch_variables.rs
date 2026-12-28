//! Launch variables end to end: a launch keeps the value of each variable
//! its launcher names, refuses to start when an instance that it or a join
//! through its scope can start requires one that it does not hold, and
//! gives each instance the values of the variables that the instance names,
//! and nothing else of the launch environment or of the environment of the
//! daemon. A later join, through a scope or from the CLI, carries no
//! environment: it reads the values that the launch of its stack kept. No
//! build gets a launch variable.
//! The probe nodes write what their processes received to files outside
//! the data root, so each assertion reads the environment of a real process.

use super::copies::{execute, execute_reporting, participant_request};
use super::robot_leases::InterfaceClient;
use super::*;
use core_node_api::encoding::{
    LaunchWord, PlacementSpec, StackBuildGoal, StackJoinGoal, StackListRequest, StackResetRequest,
};
use daemon_config::daemon_interface::DaemonInterface;
use peppy_codec::consumer::GoalOutcome;
use serde_json::json;

/// The manager, a client of `robot_membership:v1` whose scope offers `arm`.
const MANAGER: &str = "manager_inst";
/// The variable the brain of each arm requires from the launch. The brain of
/// the tests of optional variables takes it as the key of a provider that it
/// calls directly.
const KEY: &str = "PROBE_KEY";
/// A variable of the launch environment that no instance of [`Fleet::write`]
/// names. The brain of the tests of optional variables takes it as the
/// address of an API.
const OTHER: &str = "OTHER_KEY";
/// The variable the tool of an arm requires, a part only a CLI word selects.
const TOOL_KEY: &str = "TOOL_KEY";
/// The variable that the brain of the tests of optional variables takes as
/// the key of the API at `OTHER_KEY`.
const PAIRED: &str = "PAIRED_KEY";
/// A variable of the environment of the daemon, which is the test process:
/// Cargo gives it to every test, and it is no name of the runtime
/// environment, so no node and no build holds it.
const DAEMON_ONLY: &str = "CARGO_MANIFEST_DIR";
/// The declaration of the brain of [`Fleet::write`].
const BRAIN_REQUIRES_THE_KEY: &str = r#"{ required: ["PROBE_KEY"] }"#;
/// The declaration of a brain that takes every input of its providers as
/// optional: a key that it uses directly, or the address of an API and the
/// key of that API.
const BRAIN_TAKES_ITS_PROVIDERS: &str = r#"{ optional: ["PROBE_KEY", "OTHER_KEY", "PAIRED_KEY"] }"#;

/// The fleet of these tests: its directory, its launcher, and the files the
/// probes append to, one line per process.
struct Fleet {
    _directory: tempfile::TempDir,
    launcher: PathBuf,
    /// `<PROBE_KEY>|<OTHER_KEY>|<TOOL_KEY>|<PAIRED_KEY>|<DAEMON_ONLY>` of each
    /// run of a brain, `unset` for a variable its environment does not hold
    /// ([`brain_line`]).
    brain_runs: PathBuf,
    /// `<PROBE_KEY>|<DAEMON_ONLY>` of each build of the brain node.
    brain_builds: PathBuf,
    /// `<TOOL_KEY>|<PROBE_KEY>|<DAEMON_ONLY>` of each run of a tool.
    tool_runs: PathBuf,
}

impl Fleet {
    /// Writes the nodes and the launcher of these tests under a new
    /// directory and records the nodes in the nodes cache of `started`: the
    /// axis `control`, whose option `manager` deploys the manager and
    /// `none` nothing, and the axis `robot`, whose option `arm` deploys the
    /// brain `brain_inst`, which requires `PROBE_KEY` from the launch, and
    /// whose own axis `tool` deploys, under `gripper`, the tool `tool_inst`,
    /// which requires `TOOL_KEY`. The scope offers `arm` with no feature.
    fn write(started: &StartedCoreNode) -> Self {
        Self::write_with_brain(started, BRAIN_REQUIRES_THE_KEY)
    }

    /// The fleet of [`Self::write`], whose brain takes `brain_variables`
    /// from the launch, as `env_from_launch` writes them.
    fn write_with_brain(started: &StartedCoreNode, brain_variables: &str) -> Self {
        assert!(
            std::env::var_os(DAEMON_ONLY).is_some(),
            "the test process, which is the daemon, holds {DAEMON_ONLY}"
        );
        assert!(!daemon_config::env::is_runtime_env_name(DAEMON_ONLY));
        let directory = tempdir().unwrap();
        let probes = directory.path().join("probes");
        fs::create_dir_all(&probes).unwrap();
        let brain_runs = probes.join("brain_runs");
        let brain_builds = probes.join("brain_builds");
        let tool_runs = probes.join("tool_runs");
        let nodes = directory.path().join("nodes");
        let manager = write_node_config_with_options(
            &nodes,
            "manager",
            "v1",
            NodeConfigOptions {
                run_cmd: &["sleep", "300"],
                depends_on: r#"{ daemon: [{ name: "robot_membership", tag: "v1", link_id: "stack" }] }"#,
                interfaces: r#"{
                    services: { consumes: [{ link_id: "stack", name: "list" }] },
                    actions: { consumes: [
                        { link_id: "stack", name: "join" },
                        { link_id: "stack", name: "remove" },
                    ] },
                }"#,
                ..Default::default()
            },
        );
        let brain_run = format!(
            "printf '%s|%s|%s|%s|%s\\n' \"${{{KEY}-unset}}\" \"${{{OTHER}-unset}}\" \
             \"${{{TOOL_KEY}-unset}}\" \"${{{PAIRED}-unset}}\" \"${{{DAEMON_ONLY}-unset}}\" >> {}; \
             exec sleep 300",
            brain_runs.display()
        );
        let brain_build = format!(
            "printf '%s|%s\\n' \"${{{KEY}-unset}}\" \"${{{DAEMON_ONLY}-unset}}\" >> {}",
            brain_builds.display()
        );
        let brain = write_node_config_with_options(
            &nodes,
            "brain_probe",
            "v1",
            NodeConfigOptions {
                build_cmd: &["sh", "-c", &brain_build],
                run_cmd: &["sh", "-c", &brain_run],
                ..Default::default()
            },
        );
        let tool_run = format!(
            "printf '%s|%s|%s\\n' \"${{{TOOL_KEY}-unset}}\" \"${{{KEY}-unset}}\" \
             \"${{{DAEMON_ONLY}-unset}}\" >> {}; exec sleep 300",
            tool_runs.display()
        );
        let tool = write_node_config(&nodes, "tool_probe", "v1", &["sh", "-c", &tool_run]);
        TestPackagesCache::new()
            .fs_entry("manager", "v1", &manager)
            .fs_entry("brain_probe", "v1", &brain)
            .fs_entry("tool_probe", "v1", &tool)
            .write(&started.peppy_dirs);
        let launcher = directory.path().join("fleet.json5");
        fs::write(
            &launcher,
            format!(
                r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                {{ name: "control", cardinality: "one", options: {{
                    manager: {{ deployments: [{{ source: {{ name: "manager", tag: "v1" }}, instances: [
                        {{ instance_id: "{MANAGER}", daemon_scopes: {{ stack: {{
                            max_copies: 4,
                            options: [{{ option: "arm", model: "probe", description: "A probed arm" }}],
                        }} }} }}
                    ] }}] }},
                    none: {{}},
                }} }},
                {{ name: "robot", cardinality: "zero_or_more", options: {{
                    arm: {{
                        deployments: [{{ source: {{ name: "brain_probe", tag: "v1" }}, instances: [
                            {{ instance_id: "brain_inst", env_from_launch: {brain_variables} }}
                        ] }}],
                        components: [{{ name: "tool", cardinality: "zero_or_one", options: {{
                            gripper: {{ deployments: [{{ source: {{ name: "tool_probe", tag: "v1" }}, instances: [
                                {{ instance_id: "tool_inst", env_from_launch: {{ required: ["{TOOL_KEY}"] }} }}
                            ] }}] }},
                        }} }}],
                    }},
                }} }},
            ],
            deployments: [{{ control: "manager" }}],
        }}"#
            ),
        )
        .unwrap();
        Self {
            _directory: directory,
            launcher,
            brain_runs,
            brain_builds,
            tool_runs,
        }
    }

    /// A launch of the fleet under `launch_id` whose launch environment is
    /// `env`.
    fn launch(&self, launch_id: &str, env: &[(&str, &str)]) -> LaunchGoal {
        LaunchGoal::new(
            LauncherOrigin::Fs(self.launcher.clone()),
            launch_id,
            unreached_budgets(),
        )
        .with_launch_environment(LaunchEnvironment::new(
            env.iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        ))
    }
}

/// The line that a run of a brain writes when its environment holds `key`,
/// `other`, `tool` and `paired` for `PROBE_KEY`, `OTHER_KEY`, `TOOL_KEY` and
/// `PAIRED_KEY`, and no variable of the daemon.
fn brain_line(key: &str, other: &str, tool: &str, paired: &str) -> String {
    format!("{key}|{other}|{tool}|{paired}|unset")
}

/// The line that a run of a brain writes when its environment holds `key`
/// for `PROBE_KEY` and no other variable of the probe.
fn brain_line_with_the_key(key: &str) -> String {
    brain_line(key, "unset", "unset", "unset")
}

/// The line that a build of the brain node writes: no launch variable and
/// no variable of the daemon.
const BUILD_LINE: &str = "unset|unset";

/// The line that a run of a tool writes when its environment holds `tool`
/// for `TOOL_KEY`: neither the key of the brain nor a variable of the
/// daemon.
fn tool_line(tool: &str) -> String {
    format!("{tool}|unset|unset")
}

/// The lines of the probe file `path`, once it holds `count` of them.
async fn probe_lines(path: &Path, count: usize) -> Vec<String> {
    poll_until(
        RESULT_TIMEOUT,
        &format!("{} should hold {count} lines", path.display()),
        || {
            let lines: Vec<String> = fs::read_to_string(path)
                .ok()?
                .lines()
                .map(str::to_owned)
                .collect();
            (lines.len() >= count).then_some(lines)
        },
    )
    .await
}

/// A join of a copy `name` of `arm` by the manager, through
/// `robot_membership:v1`, run to its end.
async fn join_through_the_scope(started: &StartedCoreNode, name: &str) -> GoalOutcome {
    let manager = InterfaceClient::of(started, DaemonInterface::RobotMembership, MANAGER).await;
    let goal = manager
        .send_goal(
            "join",
            json!({
                "name": name,
                "option": "arm",
                "core_node": started.core_node_name,
                "features": [],
            }),
        )
        .await;
    assert!(goal.refusal().is_none(), "{:?}", goal.refusal());
    manager.end_of(&goal).await
}

/// A CLI join of a copy `name` of `arm`.
fn cli_join(name: &str) -> StackJoinGoal {
    StackJoinGoal::new(format!("arm:{name}").parse().unwrap(), unreached_budgets())
}

/// A CLI join of a copy `name` of `arm` with the tool.
fn cli_join_with_the_tool(name: &str) -> StackJoinGoal {
    StackJoinGoal {
        selections: vec!["tool=gripper".parse().unwrap()],
        ..cli_join(name)
    }
}

/// A launch of `fleet` with `control=none`, which no scope serves, under
/// `launch_id`, whose launch environment is `env`.
fn launch_without_scope(fleet: &Fleet, launch_id: &str, env: &[(&str, &str)]) -> LaunchGoal {
    fleet
        .launch(launch_id, env)
        .with_layout(
            PlacementSpec::default(),
            vec!["control=none".parse::<LaunchWord>().unwrap()],
            Vec::new(),
        )
        .unwrap()
}

/// The names of the copies on the stack.
async fn copies_on_the_stack(started: &StartedCoreNode) -> Vec<String> {
    participant_request(started, &StackListRequest::new())
        .await
        .copies
        .iter()
        .map(|copy| copy.name.to_string())
        .collect()
}

/// Every file under `root` whose bytes hold `value`.
fn files_holding(root: &Path, value: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && fs::read(&path).is_ok_and(|bytes| {
                    bytes
                        .windows(value.len())
                        .any(|window| window == value.as_bytes())
                })
            {
                found.push(path);
            }
        }
    }
    found
}

/// A launch with `--no-prebuild` and the key, then a join through the
/// scope: the brain's run reads the launch's value, no variable of the
/// launch environment that the brain does not name and no variable of the
/// daemon, its build reads none, and the value is in no feedback, no
/// listing, no answer of the scope and no file of the data root.
#[tokio::test]
async fn a_join_through_the_scope_gives_the_run_of_the_brain_the_kept_value() {
    const SENTINEL: &str = "sentinel-7f3e9a";
    let started = start_core_node_with_mock_messenger().await;
    let fleet = Fleet::write(&started);
    let mut responders = answer_readiness(&started, "manager", MANAGER).await;
    responders.extend(answer_readiness(&started, "brain_probe", "alpha_brain_inst").await);

    let (launched, feedback) = execute_reporting(
        &started,
        &fleet
            .launch("kept-value", &[(KEY, SENTINEL), (OTHER, "other")])
            .with_prebuild(false),
    )
    .await;
    launched.assert_completed();
    assert_eq!(
        join_through_the_scope(&started, "alpha").await,
        GoalOutcome::Completed(json!({}))
    );

    assert_eq!(
        probe_lines(&fleet.brain_runs, 1).await,
        [brain_line_with_the_key(SENTINEL)],
        "the run takes the kept value of the variable it names, and no other"
    );
    assert_eq!(
        probe_lines(&fleet.brain_builds, 1).await,
        [BUILD_LINE],
        "the build of a join through the scope gets no launch variable"
    );

    assert!(
        feedback
            .iter()
            .all(|output| !output.line.contains(SENTINEL)),
        "{feedback:?}"
    );
    let listed = participant_request(&started, &StackListRequest::new()).await;
    assert!(!format!("{listed:?}").contains(SENTINEL), "{listed:?}");
    let manager = InterfaceClient::of(&started, DaemonInterface::RobotMembership, MANAGER).await;
    let answer = manager.call("list", json!({})).await.expect("the list");
    assert!(!answer.to_string().contains(SENTINEL), "{answer}");
    assert_eq!(
        files_holding(started.peppy_dirs.root(), SENTINEL),
        Vec::<PathBuf>::new(),
        "no file of the data root holds the value"
    );
    assert_eq!(
        files_holding(fleet.brain_runs.parent().unwrap(), SENTINEL),
        std::slice::from_ref(&fleet.brain_runs),
        "the scan finds the value where the brain wrote it"
    );
}

/// A launch without the key, or with an empty one, is refused before it
/// builds anything, naming the variable, the brain, its option and the
/// manager whose scope offers it; the running stack stays, and a join after
/// the refusals reads the value that the running stack keeps.
#[tokio::test]
async fn a_launch_without_the_key_is_refused_and_the_running_stack_keeps_its_value() {
    let started = start_core_node_with_mock_messenger().await;
    let fleet = Fleet::write(&started);
    let mut responders = answer_readiness(&started, "manager", MANAGER).await;
    responders.extend(answer_readiness(&started, "brain_probe", "alpha_brain_inst").await);
    responders.extend(answer_readiness(&started, "brain_probe", "bravo_brain_inst").await);

    execute(&started, &fleet.launch("first", &[(KEY, "first-value")]))
        .await
        .assert_completed();
    assert_eq!(
        join_through_the_scope(&started, "alpha").await,
        GoalOutcome::Completed(json!({}))
    );
    let builds = probe_lines(&fleet.brain_builds, 1).await;
    assert_eq!(
        builds,
        [BUILD_LINE],
        "the build of the launch gets no launch variable"
    );

    // Without the key, and with an empty key, as a shell that sources a
    // `.env` template with an unset key exports it.
    for (launch_id, environment) in [("second", (OTHER, "other")), ("third", (KEY, ""))] {
        execute(&started, &fleet.launch(launch_id, &[environment]))
            .await
            .assert_failed(
                PeppyFailureKind::Rejected,
                "the launch needs `PROBE_KEY`, and the launch environment does not hold it, or \
                 holds it empty or with characters that a node cannot receive: `brain_inst` of \
                 option `arm` requires it, and stack.join through `manager_inst` can add a copy \
                 of `arm`. Export `PROBE_KEY` in the shell that launches",
            );
    }
    assert_eq!(
        fs::read_to_string(&fleet.brain_builds)
            .unwrap()
            .lines()
            .count(),
        builds.len(),
        "the refused launches build nothing"
    );
    assert_eq!(copies_on_the_stack(&started).await, ["alpha"]);

    assert_eq!(
        join_through_the_scope(&started, "bravo").await,
        GoalOutcome::Completed(json!({}))
    );
    assert_eq!(
        probe_lines(&fleet.brain_runs, 2).await,
        [
            brain_line_with_the_key("first-value"),
            brain_line_with_the_key("first-value")
        ]
    );
}

/// With `control=none` no scope offers a copy, so a launch without the key
/// starts, and so does a build, which starts nothing.
#[tokio::test]
async fn a_launch_that_no_join_can_add_a_brain_to_and_a_build_need_no_key() {
    let started = start_core_node_with_mock_messenger().await;
    let fleet = Fleet::write(&started);
    let _responders = answer_readiness(&started, "manager", MANAGER).await;

    execute(&started, &launch_without_scope(&fleet, "no-scope", &[]))
        .await
        .assert_completed();

    let build = StackBuildGoal::from(fleet.launch("build", &[]));
    execute(&started, &build).await.assert_completed();
}

/// A tool that only a CLI word selects makes no launch need its key, and a
/// CLI join carries no environment: it reads the values of the launch of
/// its stack. While that launch holds no key of the tool, a CLI join that
/// starts the tool is refused before it starts anything, and the refusal
/// says to launch again. After a launch that holds it, a CLI join starts
/// the tool with the kept value, and a CLI join and a join through the
/// scope give their brains the same kept value. The brain gets no key of
/// the tool, and the tool no key of the brain.
#[tokio::test]
async fn a_cli_join_and_a_join_through_the_scope_read_the_values_of_the_launch() {
    let started = start_core_node_with_mock_messenger().await;
    let fleet = Fleet::write(&started);
    let mut responders = answer_readiness(&started, "manager", MANAGER).await;
    for copy in ["bravo", "charlie"] {
        responders
            .extend(answer_readiness(&started, "brain_probe", &format!("{copy}_brain_inst")).await);
    }
    responders.extend(answer_readiness(&started, "tool_probe", "bravo_tool_inst").await);

    execute(
        &started,
        &fleet.launch("no-tool-key", &[(KEY, "brain-value")]),
    )
    .await
    .assert_completed();
    execute(&started, &cli_join_with_the_tool("alpha"))
        .await
        .assert_failed(
            PeppyFailureKind::Rejected,
            "the join needs `TOOL_KEY`, and the launch of the stack did not hold it, or held it \
             empty or with characters that a node cannot receive: `alpha_tool_inst` requires it, \
             and the join starts it. A join takes each launch variable from the launch of its \
             stack, and none from its own shell: launch the stack again from a shell that exports \
             `TOOL_KEY`",
        );
    assert_eq!(copies_on_the_stack(&started).await, Vec::<String>::new());
    assert!(
        !fleet.brain_runs.exists() && !fleet.tool_runs.exists(),
        "the refused join starts nothing"
    );

    execute(
        &started,
        &fleet.launch(
            "tool-key",
            &[(KEY, "brain-value"), (TOOL_KEY, "kept-value")],
        ),
    )
    .await
    .assert_completed();
    execute(&started, &cli_join_with_the_tool("bravo"))
        .await
        .assert_completed();
    assert_eq!(
        probe_lines(&fleet.tool_runs, 1).await,
        [tool_line("kept-value")]
    );
    // A join ends when its instances answer readiness, which can come
    // before a brain writes its line: the next join waits for that line, so
    // the order of the lines is the order of the joins.
    assert_eq!(
        probe_lines(&fleet.brain_runs, 1).await,
        [brain_line_with_the_key("brain-value")],
        "the brain of the CLI join takes the kept value of its key, and not the key of the tool"
    );
    assert_eq!(
        join_through_the_scope(&started, "charlie").await,
        GoalOutcome::Completed(json!({}))
    );
    assert_eq!(
        probe_lines(&fleet.brain_runs, 2).await,
        [
            brain_line_with_the_key("brain-value"),
            brain_line_with_the_key("brain-value")
        ],
        "a CLI join and a join through the scope give the same values"
    );
}

/// A stack reset drops the kept values, and a new launch keeps its own: a
/// join after them reads the new value.
#[tokio::test]
async fn a_new_launch_after_a_reset_gives_its_own_value() {
    let started = start_core_node_with_mock_messenger().await;
    let fleet = Fleet::write(&started);
    let mut responders = answer_readiness(&started, "manager", MANAGER).await;
    responders.extend(answer_readiness(&started, "brain_probe", "alpha_brain_inst").await);

    execute(&started, &fleet.launch("old", &[(KEY, "old-value")]))
        .await
        .assert_completed();
    participant_request(&started, &StackResetRequest::new()).await;
    execute(&started, &fleet.launch("new", &[(KEY, "new-value")]))
        .await
        .assert_completed();
    assert_eq!(
        join_through_the_scope(&started, "alpha").await,
        GoalOutcome::Completed(json!({}))
    );
    assert_eq!(
        probe_lines(&fleet.brain_runs, 1).await,
        [brain_line_with_the_key("new-value")]
    );
}

/// A launch that replaces a running stack keeps its own values and none of
/// the stack it replaces: a join after it reads the new value of the key,
/// and a CLI join that starts the tool is refused, since only the replaced
/// launch held the key of the tool.
#[tokio::test]
async fn a_launch_that_replaces_a_stack_keeps_no_value_of_the_stack_it_replaces() {
    let started = start_core_node_with_mock_messenger().await;
    let fleet = Fleet::write(&started);
    let mut responders = answer_readiness(&started, "manager", MANAGER).await;
    responders.extend(answer_readiness(&started, "brain_probe", "alpha_brain_inst").await);

    execute(
        &started,
        &fleet.launch("old", &[(KEY, "old-value"), (TOOL_KEY, "old-tool-value")]),
    )
    .await
    .assert_completed();
    execute(&started, &fleet.launch("new", &[(KEY, "new-value")]))
        .await
        .assert_completed();

    execute(&started, &cli_join_with_the_tool("bravo"))
        .await
        .assert_failed(
            PeppyFailureKind::Rejected,
            "the join needs `TOOL_KEY`, and the launch of the stack did not hold it",
        );
    assert_eq!(
        join_through_the_scope(&started, "alpha").await,
        GoalOutcome::Completed(json!({}))
    );
    assert_eq!(
        probe_lines(&fleet.brain_runs, 1).await,
        [brain_line_with_the_key("new-value")]
    );
}

/// A brain that takes every input of its providers as optional starts with
/// what the launch holds, and no launch is refused for an input: with no
/// provider the brain starts with none, with the key of a provider that it
/// calls directly it gets that key, with the address of an API and its key
/// it gets both, and with the address alone it gets the address, so that
/// the node, and not the launch, reports the pair that is not complete.
#[tokio::test]
async fn a_brain_with_optional_inputs_starts_with_what_the_launch_holds() {
    let started = start_core_node_with_mock_messenger().await;
    let fleet = Fleet::write_with_brain(&started, BRAIN_TAKES_ITS_PROVIDERS);
    let mut responders = answer_readiness(&started, "manager", MANAGER).await;
    responders.extend(answer_readiness(&started, "brain_probe", "alpha_brain_inst").await);

    let mut expected = Vec::new();
    for (launch_id, environment, line) in [
        (
            "no-provider",
            &[][..],
            brain_line("unset", "unset", "unset", "unset"),
        ),
        (
            "direct-key",
            &[(KEY, "provider-key")][..],
            brain_line("provider-key", "unset", "unset", "unset"),
        ),
        (
            "address-and-key",
            &[(OTHER, "api-base"), (PAIRED, "api-key")][..],
            brain_line("unset", "api-base", "unset", "api-key"),
        ),
        (
            "address-alone",
            &[(OTHER, "api-base")][..],
            brain_line("unset", "api-base", "unset", "unset"),
        ),
    ] {
        execute(&started, &fleet.launch(launch_id, environment))
            .await
            .assert_completed();
        assert_eq!(
            join_through_the_scope(&started, "alpha").await,
            GoalOutcome::Completed(json!({})),
            "{launch_id}"
        );
        expected.push(line);
        assert_eq!(
            probe_lines(&fleet.brain_runs, expected.len()).await,
            expected,
            "{launch_id}"
        );
    }
}

/// A launch names, in a warning, an optional variable that its shell holds
/// with no value that a node can use, and starts: the brain gets the
/// variables that the launch holds and not that one. The warning names the
/// variable and holds no value. A launch that holds a usable value for each
/// variable warns of none.
#[tokio::test]
async fn a_launch_names_an_optional_variable_that_its_shell_holds_unusable() {
    let started = start_core_node_with_mock_messenger().await;
    let fleet = Fleet::write_with_brain(&started, BRAIN_TAKES_ITS_PROVIDERS);
    let mut responders = answer_readiness(&started, "manager", MANAGER).await;
    responders.extend(answer_readiness(&started, "brain_probe", "alpha_brain_inst").await);
    let warnings = |feedback: &[LaunchOutput]| -> Vec<String> {
        feedback
            .iter()
            .filter(|output| output.line.starts_with("launch variables: "))
            .map(|output| output.line.clone())
            .collect()
    };

    let (end, feedback) = execute_reporting(
        &started,
        &fleet.launch("address-unusable", &[(OTHER, ""), (PAIRED, "api-key")]),
    )
    .await;
    end.assert_completed();
    assert_eq!(
        warnings(&feedback),
        [
            "launch variables: the shell that launches holds `OTHER_KEY` empty or with \
             characters that a node cannot receive, so the launch keeps no value of it and no \
             instance gets it from the launch. A value must not be empty, and must hold letters, \
             digits and `_ - . / : , = @ + %` only"
        ]
    );
    assert_eq!(
        join_through_the_scope(&started, "alpha").await,
        GoalOutcome::Completed(json!({}))
    );
    assert_eq!(
        probe_lines(&fleet.brain_runs, 1).await,
        [brain_line("unset", "unset", "unset", "api-key")]
    );

    let (end, feedback) = execute_reporting(
        &started,
        &fleet.launch(
            "address-usable",
            &[(OTHER, "api-base"), (PAIRED, "api-key")],
        ),
    )
    .await;
    end.assert_completed();
    assert_eq!(warnings(&feedback), Vec::<String>::new());
}
