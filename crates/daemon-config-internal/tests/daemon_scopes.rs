//! `daemon_scopes` and `set_daemon_scopes`: how a launcher scopes the daemon
//! targets of its exposure deployments, the refusal of a scope written
//! through a copy, and the launch checks every scope meets once the
//! exposure deployments are resolved.

use config::node::NodeConfigParser;
use core_node_api::encoding::CopyReference;
use daemon_config::daemon_interface::DaemonInterface;
use daemon_config::launcher::DeploymentTargets;
use daemon_config::launcher::{
    AppliedChange, ComposedLaunch, CompositionError, CopyMembership, DaemonScopeError,
    DaemonScopeRefusals, Deployment, DeploymentInstance, DeploymentSource, JoinRequest, Joinable,
    PeppyLauncher, PeppyLauncherParser, PreparedLauncher, RunningStack, ScopeCheck, SkipReason,
    UnitSelection, check_daemon_scopes,
};
use serde_json::json;
use std::assert_matches;
use std::collections::BTreeSet;
use std::path::Path;

mod common;
use common::{copy_name, exposure_targets, name, words};

/// A scope of the framework's endpoint: two robot options of simulated robots, up to four robots.
const SCOPE: &str = r#"{
    max_copies: 4,
    options: [
        { option: "openarm_sim", model: "openarm_v2", description: "A simulated OpenArm v2 standing on the floor" },
        { option: "so101_sim", model: "so101", description: "A simulated SO-101 clamped on the edge of a table" },
    ],
}"#;

/// The shape of `simulation_mcp`: the `robot_control` option deploys the
/// framework's endpoint, a fixed surface whose one target is a daemon
/// target; a top-level adjustment scopes it; the `robot` axis runs as
/// copies. `extra_deployments`, `extra_adjustments` and
/// `extra_robot_options` add to the launcher's lists.
fn simulation_mcp_with(
    extra_deployments: &str,
    extra_adjustments: &str,
    extra_robot_options: &str,
) -> String {
    format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "robot_control", cardinality: "one", options: {{
                robot_control: {{ deployments: [
                    {{ source: {{ exposures: ["framework_controls:v1"] }}, instances: [
                        {{ instance_id: "framework_controls_inst", arguments: {{ port: 8903 }} }}
                    ] }}
                ] }},
                none: {{}},
            }} }},
            {{ name: "robot", cardinality: "zero_or_more", options: {{
                openarm_sim: {{ deployments: [
                    {{ source: {{ name: "openarm", tag: "v1" }}, instances: [
                        {{ instance_id: "arm_inst" }}
                    ] }}
                ] }},
                so101_sim: {{ deployments: [
                    {{ source: {{ name: "so101", tag: "v1" }}, instances: [
                        {{ instance_id: "arm_inst" }}
                    ] }}
                ] }},
                {extra_robot_options}
            }} }},
        ],
        deployments: [
            {{ robot_control: "robot_control" }},
            {extra_deployments}
        ],
        adjustments: [
            {{ target: "framework_controls_inst", set_daemon_scopes: {{ stack: {SCOPE} }} }},
            {extra_adjustments}
        ],
    }}"#
    )
}

fn simulation_mcp(extra_adjustments: &str, extra_robot_options: &str) -> String {
    simulation_mcp_with("", extra_adjustments, extra_robot_options)
}

fn load(document: &str) -> PreparedLauncher {
    let parsed = PeppyLauncherParser::from_content(document).expect("the launcher parses");
    PreparedLauncher::load(&parsed, Path::new("simulation_mcp.json5")).expect("it loads")
}

fn launch_join(option: &str, copy: &str) -> CopyReference {
    format!("{option}:{copy}")
        .parse()
        .expect("a copy reference")
}

fn instance<'a>(flat: &'a PeppyLauncher, id: &str) -> &'a DeploymentInstance {
    flat.deployments
        .iter()
        .flat_map(|deployment| &deployment.instances)
        .find(|instance| instance.instance_id.as_str() == id)
        .unwrap_or_else(|| panic!("{id} is in the plan"))
}

/// The manifest of `director:v1`: a node with the daemon target `fleet` of
/// `robot_leases:v1` beside the contract slot `arm`.
const DIRECTOR: &str = r#"{
    peppy_schema: "node/v1",
    manifest: { name: "director", tag: "v1", description: ["A test node."], depends_on: {
        contracts: [{ name: "limb_motion", tag: "v1", link_id: "arm" }],
        daemon: [{ name: "robot_leases", tag: "v1", link_id: "fleet" }],
    } },
    interfaces: {
        services: { consumes: [{ link_id: "fleet", name: "list" }] },
        actions: { consumes: [{ link_id: "fleet", name: "lease" }] },
    },
    execution: { language: "rust", run_cmd: ["./director"] },
}"#;

/// The manifest of `follower:v1`: a node of a robot that follows the fleet
/// through its daemon target `fleet` of `robot_leases:v1`, and lists it.
const FOLLOWER: &str = r#"{
    peppy_schema: "node/v1",
    manifest: { name: "follower", tag: "v1", description: ["A test node."], depends_on: {
        daemon: [{ name: "robot_leases", tag: "v1", link_id: "fleet" }],
    } },
    interfaces: {
        services: { consumes: [{ link_id: "fleet", name: "list" }] },
        actions: { consumes: [{ link_id: "fleet", name: "changes" }] },
    },
    execution: { language: "rust", run_cmd: ["./follower"] },
}"#;

/// The targets of the node that `manifest` declares, read as a launch reads
/// them.
fn node_targets(manifest: &str) -> DeploymentTargets {
    let config = NodeConfigParser::from_content(manifest).expect("the manifest parses");
    DeploymentTargets::of_node(&config).expect("this peppy serves robot_leases:v1")
}

/// The targets the resolution of each deployment would report: the
/// framework's endpoint serves the daemon target `stack`, the copies
/// endpoint the daemon target `copies` of the same interface, the camera
/// endpoint the contract target `front_camera`, the director and the
/// follower their manifests' targets, and every other node none.
fn targets_of(deployment: &Deployment) -> DeploymentTargets {
    match &deployment.source {
        DeploymentSource::Exposures { exposures } => exposure_targets(exposures),
        DeploymentSource::Node { name, .. } if name == "director" => node_targets(DIRECTOR),
        DeploymentSource::Node { name, .. } if name == "follower" => node_targets(FOLLOWER),
        DeploymentSource::Node { .. } => DeploymentTargets::default(),
    }
}

fn check(
    prepared: &PreparedLauncher,
    flat: &PeppyLauncher,
    copies: &CopyMembership,
    scope_check: ScopeCheck<'_>,
) -> Result<Joinable, DaemonScopeRefusals> {
    let targets: Vec<DeploymentTargets> = flat.deployments.iter().map(targets_of).collect();
    check_daemon_scopes(
        prepared,
        flat.deployments.iter().zip(&targets),
        copies,
        scope_check,
    )
}

/// The refusals of the launch checks of `flat`, the plan of a launch of
/// `prepared` with no word.
fn refusals(prepared: &PreparedLauncher, flat: &PeppyLauncher) -> Vec<DaemonScopeError> {
    let selection = prepared.launch(&[], &[]).expect("composes").selection;
    check(
        prepared,
        flat,
        &CopyMembership::default(),
        ScopeCheck::Launch(&selection),
    )
    .expect_err("the scopes are refused")
    .0
}

/// The shape of `simulation_mcp`: the top-level scope runs in the stack and
/// in no copy, so a launch with `--join` and a later join both compose, and
/// the scopes hold.
#[test]
fn a_top_level_scope_runs_in_the_stack_and_copies_join_beside_it() {
    let prepared = load(&simulation_mcp("", ""));
    let ComposedLaunch {
        launcher: flat,
        selection,
        report,
    } = prepared
        .launch(&[], &[launch_join("openarm_sim", "alpha")])
        .expect("a launch with a joined robot composes");
    let scoped = instance(&flat, "framework_controls_inst");
    let expected: serde_json::Value = serde_json5::from_str(SCOPE).expect("the scope parses");
    assert_eq!(scoped.daemon_scopes["stack"], expected);
    let scope_writes: Vec<(&str, &str)> = report
        .applied
        .iter()
        .filter(|entry| matches!(entry.change, AppliedChange::DaemonScope { .. }))
        .map(|entry| (entry.target.as_str(), entry.origin.as_str()))
        .collect();
    assert_eq!(
        scope_writes,
        [(
            "framework_controls_inst",
            "simulation_mcp.json5, top-level `adjustments`"
        )],
        "the stack applies the scope once, and the copy does not"
    );
    let rendered = report.render_lines().join("\n");
    assert!(
        rendered.contains("framework_controls_inst.daemon_scopes.stack: (absent) -> {"),
        "{rendered}"
    );

    let copies = CopyMembership::of(report.copies.iter());
    check(&prepared, &flat, &copies, ScopeCheck::Launch(&selection))
        .expect("the scopes hold at launch");

    let joined = prepared
        .join(
            JoinRequest {
                option: &name("so101_sim"),
                name: &copy_name("bravo"),
                words: &[],
                arguments: &[],
            },
            RunningStack {
                selection: &selection,
                launcher: &flat,
            },
        )
        .expect("a later join composes beside the scoped instance");
    assert!(
        joined
            .report
            .applied
            .iter()
            .all(|entry| !matches!(entry.change, AppliedChange::DaemonScope { .. })),
        "a join applies no scope"
    );
    assert_eq!(
        instance(&joined.launcher, "framework_controls_inst").daemon_scopes,
        scoped.daemon_scopes
    );
    let copies = CopyMembership::of(report.copies.iter().chain([&joined.copy]));
    check(&prepared, &joined.launcher, &copies, ScopeCheck::Join)
        .expect("the scopes hold after the join");

    // The same launcher, checked as `repo index --check` checks it.
    let parsed = PeppyLauncherParser::from_content(&simulation_mcp("", "")).expect("parses");
    assert_eq!(
        daemon_config::launcher::check_composition(&parsed, Path::new("simulation_mcp.json5")),
        Vec::<String>::new()
    );
}

/// Under `robot_control=none` the instance is not deployed, so the
/// adjustment that scopes it is skipped, as every adjustment whose target
/// the selection does not define is.
#[test]
fn a_scope_of_an_instance_the_selection_does_not_define_is_skipped() {
    let prepared = load(&simulation_mcp("", ""));
    let composed = prepared
        .launch(&words(&["robot_control=none"]), &[])
        .expect("composes");
    assert!(composed.report.skipped.iter().any(|entry| {
        entry.target == "framework_controls_inst"
            && matches!(entry.reason, SkipReason::TargetAbsent)
    }));
    check(
        &prepared,
        &composed.launcher,
        &CopyMembership::default(),
        ScopeCheck::Launch(&composed.selection),
    )
    .expect("no instance serves a daemon target");
}

#[test]
fn set_daemon_scopes_replaces_the_scope_of_each_named_target() {
    let prepared = load(&simulation_mcp(
        r#"{ target: "framework_controls_inst",
             set_daemon_scopes: { stack: { max_copies: 1, options: [
                 { option: "so101_sim", model: "so101", description: "One SO-101" } ] } } },"#,
        "",
    ));
    let composed = prepared.launch(&[], &[]).expect("composes");
    assert_eq!(
        instance(&composed.launcher, "framework_controls_inst").daemon_scopes["stack"],
        json!({ "max_copies": 1, "options": [{ "option": "so101_sim", "model": "so101", "description": "One SO-101" }] }),
        "the later adjustment wins"
    );
    let changes: Vec<(Option<serde_json::Value>, serde_json::Value)> = composed
        .report
        .applied
        .iter()
        .filter_map(|entry| match &entry.change {
            AppliedChange::DaemonScope { old, new, .. } => Some((old.clone(), new.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].0, None, "the first adjustment creates the scope");
    assert_eq!(
        changes[1].0.as_ref(),
        Some(&changes[0].1),
        "the second replaces it"
    );
}

#[test]
fn an_adjustment_with_an_empty_set_daemon_scopes_names_no_operation() {
    let error = PeppyLauncherParser::from_content(&simulation_mcp(
        r#"{ target: "framework_controls_inst", set_daemon_scopes: {} },"#,
        "",
    ))
    .expect_err("an empty map writes nothing");
    let message = error.to_string();
    assert!(
        message.contains("names no operation")
            && message.contains("`unset_links`, `set_daemon_scopes`"),
        "{message}"
    );
}

/// The refusal of a scope written through a copy of `option`, which a
/// launch-time `--join`, a later join and the repository check all compose
/// through.
fn assert_copy_scope_refusal(error: &CompositionError, copy: &str, option: &str, instance: &str) {
    let CompositionError::CopySetsDaemonScope {
        copy: refused_copy,
        option: refused_option,
        instance: refused_instance,
        daemon_target,
        ..
    } = error
    else {
        panic!("expected the copy scope refusal, got {error}");
    };
    assert_eq!(refused_copy, copy);
    assert_eq!(refused_option, option);
    assert_eq!(refused_instance, instance);
    assert_eq!(daemon_target, "stack");
    let message = error.to_string();
    assert!(
        message.contains("the adjustments of a copy set no scope"),
        "{message}"
    );
    // The launchers hub's CI reads a join refusal that says "would change"
    // as an expected refusal of a running instance; this one is not that.
    assert!(!message.contains("would change"), "{message}");
}

#[test]
fn a_scope_written_through_a_copy_is_refused() {
    // A top-level adjustment guarded by an option of the copy axis runs in
    // each copy of that option.
    let guarded = simulation_mcp(
        r#"{ target: "framework_controls_inst", when: { robot: "openarm_sim" },
             set_daemon_scopes: { stack: { max_copies: 1, options: [
                 { option: "openarm_sim", model: "openarm_v2", description: "One OpenArm" } ] } } },"#,
        "",
    );
    let prepared = load(&guarded);
    let error = prepared
        .launch(&[], &[launch_join("openarm_sim", "alpha")])
        .expect_err("the copy writes a scope");
    assert_copy_scope_refusal(&error, "alpha", "openarm_sim", "framework_controls_inst");

    let bare = prepared.launch(&[], &[]).expect("the stack alone composes");
    let error = prepared
        .join(
            JoinRequest {
                option: &name("openarm_sim"),
                name: &copy_name("bravo"),
                words: &[],
                arguments: &[],
            },
            RunningStack {
                selection: &bare.selection,
                launcher: &bare.launcher,
            },
        )
        .expect_err("a join that writes a scope is refused");
    assert_copy_scope_refusal(&error, "bravo", "openarm_sim", "framework_controls_inst");

    let parsed = PeppyLauncherParser::from_content(&guarded).expect("parses");
    let problems =
        daemon_config::launcher::check_composition(&parsed, Path::new("simulation_mcp.json5"));
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("the adjustments of a copy set no scope")),
        "{problems:?}"
    );
}

#[test]
fn a_scope_written_under_an_option_that_runs_as_copies_is_refused() {
    // The adjustments of an option of the copy axis run in each copy of that
    // option, here on the stack's endpoint.
    let document = simulation_mcp(
        "",
        r#"scoping_sim: {
            deployments: [
                { source: { name: "so101", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }
            ],
            adjustments: [
                { target: "framework_controls_inst",
                  set_daemon_scopes: { stack: { max_copies: 1, options: [
                      { option: "scoping_sim", model: "so101", description: "One SO-101" } ] } } }
            ],
        },"#,
    );
    let prepared = load(&document);
    let error = prepared
        .launch(&[], &[launch_join("scoping_sim", "alpha")])
        .expect_err("the copy writes a scope");
    assert_copy_scope_refusal(&error, "alpha", "scoping_sim", "framework_controls_inst");

    let bare = prepared.launch(&[], &[]).expect("the stack alone composes");
    let error = prepared
        .join(
            JoinRequest {
                option: &name("scoping_sim"),
                name: &copy_name("bravo"),
                words: &[],
                arguments: &[],
            },
            RunningStack {
                selection: &bare.selection,
                launcher: &bare.launcher,
            },
        )
        .expect_err("a join that writes a scope is refused");
    assert_copy_scope_refusal(&error, "bravo", "scoping_sim", "framework_controls_inst");

    let parsed = PeppyLauncherParser::from_content(&document).expect("parses");
    let problems =
        daemon_config::launcher::check_composition(&parsed, Path::new("simulation_mcp.json5"));
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("the adjustments of a copy set no scope")),
        "{problems:?}"
    );
}

#[test]
fn a_copy_option_that_scopes_its_own_instance_is_refused() {
    // A launcher entry of a copy, with the copy's own adjustment on the
    // instance its option deploys.
    let document = simulation_mcp_with(
        r#"{ robot: "openarm_sim", instances: [
                { instance_id: "alpha", adjustments: [
                    { target: "arm_inst", set_daemon_scopes: { stack: { max_copies: 1 } } }
                ] }
            ] },"#,
        "",
        "",
    );
    let prepared = load(&document);
    let error = prepared
        .launch(&[], &[])
        .expect_err("the copy writes a scope");
    assert_copy_scope_refusal(&error, "alpha", "openarm_sim", "alpha_arm_inst");
}

#[test]
fn a_copy_entry_declares_no_daemon_scopes() {
    let document = simulation_mcp_with(
        r#"{ robot: "openarm_sim", instances: [
                { instance_id: "alpha", daemon_scopes: { stack: {} } }
            ] },"#,
        "",
        "",
    );
    let error = PeppyLauncherParser::from_content(&document).expect_err("refused");
    assert!(
        error
            .to_string()
            .contains("copy `alpha` declares `daemon_scopes`; a copy entry sets no scope"),
        "{error}"
    );
}

/// A flat launcher (no axes) whose deployments are written in `deployments`.
fn flat(deployments: &str) -> (PreparedLauncher, PeppyLauncher) {
    let document = format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        core_nodes: ["robot_pc"],
        deployments: [{deployments}],
    }}"#
    );
    let prepared = load(&document);
    let composed = prepared.launch(&[], &[]).expect("composes");
    (prepared, composed.launcher)
}

const FRAMEWORK: &str = r#"{ source: { exposures: ["framework_controls:v1"] }, instances: ["#;

#[test]
fn an_instance_that_serves_no_daemon_target_takes_no_scope() {
    let (prepared, launcher) = flat(&format!(
        r#"{{ source: {{ name: "arm", tag: "v1" }}, instances: [
               {{ instance_id: "arm_inst", daemon_scopes: {{ stack: {SCOPE} }} }} ] }},
           {{ source: {{ exposures: ["camera:v1"] }}, instances: [
               {{ instance_id: "camera_inst", daemon_scopes: {{ stack: {SCOPE} }} }} ] }}"#
    ));
    let refused = refusals(&prepared, &launcher);
    assert_eq!(
        refused,
        [
            DaemonScopeError::ScopesWithoutDaemonTarget {
                instance: "arm_inst".to_owned()
            },
            DaemonScopeError::ScopesWithoutDaemonTarget {
                instance: "camera_inst".to_owned()
            },
        ]
    );
    assert!(
        refused[0].to_string().starts_with(
            "instance `arm_inst` declares `daemon_scopes`, but it has no daemon target"
        ),
        "{}",
        refused[0]
    );
}

#[test]
fn a_scope_key_names_a_daemon_target_of_the_instance() {
    let (prepared, launcher) = flat(&format!(
        r#"{{ source: {{ exposures: ["framework_controls:v1", "camera:v1"] }}, instances: [
               {{ instance_id: "mcp_inst", links: {{ front_camera: "camera_inst" }},
                  daemon_scopes: {{ stack: {SCOPE}, front_camera: {{}}, stacks: {{}} }} }} ] }},
           {{ source: {{ name: "camera", tag: "v1" }}, instances: [
               {{ instance_id: "camera_inst" }} ] }}"#
    ));
    let messages: Vec<String> = refusals(&prepared, &launcher)
        .iter()
        .filter(|refusal| matches!(refusal, DaemonScopeError::UnknownScopeKey { .. }))
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        messages,
        [
            "`daemon_scopes.front_camera` of instance `mcp_inst` names none of its daemon \
             targets (`front_camera` takes `links`, not a scope); its daemon targets: `stack`",
            "`daemon_scopes.stacks` of instance `mcp_inst` names none of its daemon targets; its \
             daemon targets: `stack`",
        ]
    );
}

#[test]
fn every_daemon_target_takes_a_scope() {
    let (prepared, launcher) = flat(&format!(
        r#"{FRAMEWORK} {{ instance_id: "mcp_inst" }} ] }}"#
    ));
    let refused = refusals(&prepared, &launcher);
    assert_eq!(
        refused,
        [DaemonScopeError::MissingScope {
            instance: "mcp_inst".to_owned(),
            daemon_target: "stack".to_owned(),
            interface: "robot_membership:v1".to_owned(),
            copy: None,
        }]
    );
    let message = refused[0].to_string();
    assert!(
        message.contains("has no scope")
            && message.contains("`daemon_scopes`")
            && message.contains("`set_daemon_scopes` adjustment on `mcp_inst`"),
        "{message}"
    );
}

#[test]
fn a_vacant_target_holds_with_a_reason_and_names_no_option() {
    let (prepared, launcher) = flat(&format!(
        r#"{FRAMEWORK} {{ instance_id: "mcp_inst", daemon_scopes: {{
               stack: {{ vacant: "this launcher gives MCP clients no robot option" }} }} }} ] }}"#
    ));
    let selection = prepared.launch(&[], &[]).expect("composes").selection;
    let joinable = check(
        &prepared,
        &launcher,
        &CopyMembership::default(),
        ScopeCheck::Launch(&selection),
    )
    .expect("a vacant target holds");
    assert_eq!(joinable, Joinable::default(), "a vacancy starts nothing");

    let (prepared, launcher) = flat(&format!(
        r#"{FRAMEWORK} {{ instance_id: "mcp_inst", daemon_scopes: {{ stack: {{ vacant: " " }} }} }} ] }}"#
    ));
    let refused = refusals(&prepared, &launcher);
    assert_eq!(refused.len(), 1, "{refused:?}");
    let message = refused[0].to_string();
    assert!(
        message.contains("does not parse: `vacant` needs a reason"),
        "{message}"
    );
}

#[test]
fn a_scope_parses_into_its_interfaces_type() {
    let (prepared, launcher) = flat(&format!(
        r#"{FRAMEWORK} {{ instance_id: "mcp_inst", daemon_scopes: {{ stack: {{
               max_copies: 0, options: [{{ option: "a", model: "m", description: "One." }}] }} }} }} ] }}"#
    ));
    let refused = refusals(&prepared, &launcher);
    assert_eq!(refused.len(), 1, "{refused:?}");
    let message = refused[0].to_string();
    assert!(
        message.starts_with(
            "the scope of daemon target `stack` (robot_membership:v1) on instance `mcp_inst` does \
             not parse:"
        ) && message.contains("`max_copies` is a whole number from 1 to 65535, got 0"),
        "{message}"
    );
}

#[test]
fn a_robot_membership_scope_names_options_of_an_axis_that_runs_as_copies() {
    let prepared = load(&simulation_mcp(
        r#"{ target: "framework_controls_inst",
             set_daemon_scopes: { stack: { max_copies: 4, options: [
                 { option: "openarm_sim", model: "openarm_v2", description: "An OpenArm" },
                 { option: "robot_control", model: "m", description: "Not a robot" } ] } } },"#,
        "",
    ));
    let composed = prepared.launch(&[], &[]).expect("composes");
    let refused = refusals(&prepared, &composed.launcher);
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(
        refused[0].to_string(),
        "the scope of daemon target `stack` (robot_membership:v1) on instance \
         `framework_controls_inst` does not hold against the launcher: `robot_control` is not an \
         option of an axis this launcher runs as copies; the copies it can add:\n  - robot: \
         `openarm_sim`, `so101_sim`"
    );

    // A launcher with no axis that runs as copies takes no copy at all: one
    // refusal says why, whatever the scope names, and how a flat launcher
    // with a scope launches.
    let (prepared, launcher) = flat(&format!(
        r#"{FRAMEWORK} {{ instance_id: "mcp_inst", daemon_scopes: {{ stack: {SCOPE} }} }} ] }}"#
    ));
    let messages: Vec<String> = refusals(&prepared, &launcher)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        messages,
        [
            "the scope of daemon target `stack` (robot_membership:v1) on instance `mcp_inst` does \
          not hold against the launcher: this launcher declares no axis that runs as copies \
          (`zero_or_more` or `one_or_more`), so no option of a `robot_membership` scope can be \
          added; a flat launcher, such as the one `peppy stack resolve` prints, declares no axis \
          at all: launch the launcher it was resolved from, or take the instance that serves this \
          target out of the flat file"
        ]
    );
}

#[test]
fn an_instance_that_serves_a_daemon_target_runs_on_the_coordinator() {
    let (prepared, launcher) = flat(&format!(
        r#"{FRAMEWORK} {{ instance_id: "mcp_inst", core_node: "robot_pc",
               daemon_scopes: {{ stack: {SCOPE} }} }} ] }}"#
    ));
    // The scope's own options are checked too; this flat launcher has no
    // copy axis, so keep to the placement refusal.
    let refused = refusals(&prepared, &launcher);
    assert_eq!(
        refused[0],
        DaemonScopeError::PlacedOffCoordinator {
            instance: "mcp_inst".to_owned(),
            daemon_target: "stack".to_owned(),
            interface: "robot_membership:v1".to_owned(),
            core_node: "robot_pc".to_owned(),
        }
    );
    assert_eq!(
        refused[0].to_string(),
        "instance `mcp_inst` has daemon target `stack` (robot_membership:v1) and declares \
         `core_node: \"robot_pc\"`; a daemon target that changes the stack runs on the \
         coordinator, the daemon whose stack it changes, so remove `core_node`"
    );

    // An option of the copy axis that deploys the endpoint: each copy's
    // instance would run on the copy's placement.
    let prepared = load(&simulation_mcp(
        "",
        r#"endpoint: { deployments: [
            { source: { exposures: ["framework_controls:v1"] }, instances: [
                { instance_id: "endpoint_inst" } ] } ] },"#,
    ));
    let composed = prepared
        .launch(&[], &[launch_join("endpoint", "delta")])
        .expect("composes");
    let copies = CopyMembership::of(composed.copies());
    let refused = check(
        &prepared,
        &composed.launcher,
        &copies,
        ScopeCheck::Launch(&composed.selection),
    )
    .expect_err("the copy's instance serves a daemon target")
    .0;
    let in_copy = DaemonScopeError::InCopy {
        instance: "delta_endpoint_inst".to_owned(),
        copy: "delta".to_owned(),
        daemon_target: "stack".to_owned(),
        interface: "robot_membership:v1".to_owned(),
    };
    assert!(refused.contains(&in_copy), "{refused:?}");
    assert_eq!(
        in_copy.to_string(),
        "instance `delta_endpoint_inst` of copy `delta` has daemon target `stack` \
         (robot_membership:v1), which changes the stack and runs on the coordinator, so deploy \
         the instance outside the options of an axis that runs as copies"
    );
    let missing = DaemonScopeError::MissingScope {
        instance: "delta_endpoint_inst".to_owned(),
        daemon_target: "stack".to_owned(),
        interface: "robot_membership:v1".to_owned(),
        copy: Some("delta".to_owned()),
    };
    assert!(refused.contains(&missing), "{refused:?}");
    assert!(
        missing.to_string().ends_with(
            "has no scope; give it one in the instance's own `daemon_scopes`, where the option \
             of copy `delta` deploys it, or give it `{ vacant: \"<why>\" }`, which grants its \
             client no member that needs a scope. A scope of robot_leases:v1 in a copy names only \
             `list`, `contract`, `check_move`, `changes`: deploy an instance that leases a robot \
             or halts the stack outside the options of an axis that runs as copies"
        ),
        "{missing}"
    );
}

#[test]
fn a_daemon_target_takes_no_link() {
    let prepared = load(&simulation_mcp("", ""));
    let document = simulation_mcp(
        r#"{ target: "framework_controls_inst", set_links: { stack: "framework_controls_inst" } },"#,
        "",
    );
    let linked = load(&document);
    let composed = linked.launch(&[], &[]).expect("composes");
    let refused = refusals(&prepared, &composed.launcher);
    assert_eq!(
        refused,
        [DaemonScopeError::LinkToDaemonTarget {
            instance: "framework_controls_inst".to_owned(),
            daemon_target: "stack".to_owned(),
        }]
    );
    assert!(
        refused[0]
            .to_string()
            .contains("which takes no link: the daemon that runs the instance serves it, and the target takes a scope instead"),
        "{}",
        refused[0]
    );
}

#[test]
fn every_refusal_is_reported_at_once() {
    let (prepared, launcher) = flat(&format!(
        r#"{FRAMEWORK} {{ instance_id: "mcp_inst", core_node: "robot_pc" }} ] }},
           {{ source: {{ name: "arm", tag: "v1" }}, instances: [
               {{ instance_id: "arm_inst", daemon_scopes: {{ stack: {{}} }} }} ] }}"#
    ));
    let error = check(
        &prepared,
        &launcher,
        &CopyMembership::default(),
        ScopeCheck::Launch(&UnitSelection::default()),
    )
    .expect_err("refused");
    assert_eq!(error.0.len(), 3, "{error}");
    let rendered = error.to_string();
    assert!(
        rendered.starts_with("the launcher's daemon scopes do not hold:\n  - "),
        "{rendered}"
    );
    let instances: BTreeSet<&str> = ["mcp_inst", "arm_inst"].into_iter().collect();
    assert!(
        instances.iter().all(|id| rendered.contains(id)),
        "{rendered}"
    );
}

// -- daemon targets of nodes ----------------------------------------------

/// The deployment of the director, whose one instance `director_inst` is
/// written `instance`.
fn director_deployment(instance: &str) -> String {
    format!(r#"{{ source: {{ name: "director", tag: "v1" }}, instances: [{instance}] }}"#)
}

/// A node's targets are its slots: each daemon target with its interface,
/// and every other slot as a target that takes `links`. A daemon target
/// that names an interface this peppy does not serve is refused with the
/// registry's message.
#[test]
fn the_targets_of_a_node_are_read_from_its_manifest() {
    let targets = node_targets(DIRECTOR);
    assert_eq!(
        targets.unscoped,
        BTreeSet::new(),
        "the director leases, so its target takes a scope"
    );
    assert_eq!(
        node_targets(FOLLOWER).unscoped,
        BTreeSet::from(["fleet".to_owned()]),
        "the follower reads the fleet alone, so its target needs no scope"
    );
    assert_eq!(
        targets.daemon.into_iter().collect::<Vec<_>>(),
        [("fleet".to_owned(), DaemonInterface::RobotLeases)]
    );
    assert_eq!(targets.linked.into_iter().collect::<Vec<_>>(), ["arm"]);

    for (tag_and_name, expected) in [
        (
            r#"name: "robot_leases", tag: "v2""#,
            "daemon target `fleet`: daemon interface `robot_leases:v2` is not one this peppy \
             serves; it serves `robot_leases` at tag `v1` only",
        ),
        (
            r#"name: "robots", tag: "v1""#,
            "daemon target `fleet`: daemon interface `robots:v1` is not one this peppy serves; \
             it serves `robot_membership:v1`, `robot_leases:v1`",
        ),
    ] {
        let config = NodeConfigParser::from_content(
            &DIRECTOR.replace(r#"name: "robot_leases", tag: "v1""#, tag_and_name),
        )
        .expect("the manifest parses");
        let refusals = DeploymentTargets::of_node(&config).expect_err("the interface is refused");
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert!(
            refusals[0].starts_with(expected),
            "`{expected}` does not start: {}",
            refusals[0]
        );
    }
}

/// A node's daemon target takes a scope of its interface, or a vacancy, on
/// an instance outside every copy on the coordinator.
#[test]
fn the_daemon_target_of_a_node_takes_a_scope_or_a_vacancy() {
    for scope in [
        r#"{ members: ["list", "lease", "check_move"] }"#,
        r#"{ vacant: "this stack has no lease holder" }"#,
    ] {
        let (prepared, launcher) = flat(&director_deployment(&format!(
            r#"{{ instance_id: "director_inst", links: {{ arm: {{ vacant: "no arm here" }} }},
                  daemon_scopes: {{ fleet: {scope} }} }}"#
        )));
        let selection = prepared.launch(&[], &[]).expect("composes").selection;
        let joinable = check(
            &prepared,
            &launcher,
            &CopyMembership::default(),
            ScopeCheck::Launch(&selection),
        )
        .unwrap_or_else(|refusals| panic!("{scope} holds: {refusals}"));
        assert_eq!(
            joinable,
            Joinable::default(),
            "a robot_leases scope starts nothing"
        );
    }
}

/// The daemon target of a node is held to the rules of every daemon target:
/// a scope that parses, no link, no placement off the coordinator, no scope
/// key of another slot.
#[test]
fn the_daemon_target_of_a_node_is_held_to_every_rule() {
    let (prepared, launcher) = flat(&director_deployment(r#"{ instance_id: "director_inst" }"#));
    assert_eq!(
        refusals(&prepared, &launcher),
        [DaemonScopeError::MissingScope {
            instance: "director_inst".to_owned(),
            daemon_target: "fleet".to_owned(),
            interface: "robot_leases:v1".to_owned(),
            copy: None,
        }]
    );

    let (prepared, launcher) = flat(&director_deployment(
        r#"{ instance_id: "director_inst", core_node: "robot_pc",
             links: { fleet: "director_inst" },
             daemon_scopes: { fleet: { members: ["changes", "lease"] }, arm: {} } }"#,
    ));
    let refused = refusals(&prepared, &launcher);
    assert_eq!(
        refused,
        [
            DaemonScopeError::LinkToDaemonTarget {
                instance: "director_inst".to_owned(),
                daemon_target: "fleet".to_owned(),
            },
            DaemonScopeError::UnknownScopeKey {
                instance: "director_inst".to_owned(),
                key: "arm".to_owned(),
                linked_target: true,
                daemon_targets: "`fleet`".to_owned(),
            },
            DaemonScopeError::PlacedOffCoordinator {
                instance: "director_inst".to_owned(),
                daemon_target: "fleet".to_owned(),
                interface: "robot_leases:v1".to_owned(),
                core_node: "robot_pc".to_owned(),
            },
        ],
    );
    assert_eq!(
        refused[1].to_string(),
        "`daemon_scopes.arm` of instance `director_inst` names none of its daemon targets \
         (`arm` takes `links`, not a scope); its daemon targets: `fleet`"
    );

    // A scope that does not parse names no member, so where the instance
    // runs waits for a scope that parses.
    let (prepared, launcher) = flat(&director_deployment(
        r#"{ instance_id: "director_inst", core_node: "robot_pc",
             daemon_scopes: { fleet: { members: [] } } }"#,
    ));
    let refused = refusals(&prepared, &launcher);
    assert_eq!(refused.len(), 1, "{refused:?}");
    let message = refused[0].to_string();
    assert!(
        message.starts_with(
            "the scope of daemon target `fleet` (robot_leases:v1) on instance `director_inst` does \
             not parse:"
        ) && message.contains("`members` names no member"),
        "{message}"
    );
}

/// The launch of `simulation_mcp` with the copy `delta` of the option
/// `directed`, whose deployments `deployments` writes.
fn directed_launch(deployments: &str) -> (PreparedLauncher, ComposedLaunch) {
    let prepared = load(&simulation_mcp(
        "",
        &format!("directed: {{ deployments: [{deployments}] }},"),
    ));
    let composed = prepared
        .launch(&[], &[launch_join("directed", "delta")])
        .expect("composes");
    (prepared, composed)
}

/// The refusals of the scopes of [`directed_launch`] of `deployments`,
/// under the checks of a launch and of a join.
fn copy_refusals(deployments: &str) -> [Vec<DaemonScopeError>; 2] {
    let (prepared, composed) = directed_launch(deployments);
    let copies = CopyMembership::of(composed.copies());
    [ScopeCheck::Launch(&composed.selection), ScopeCheck::Join].map(|scope_check| {
        check(&prepared, &composed.launcher, &copies, scope_check)
            .err()
            .map_or_else(Vec::new, |refusals| refusals.0)
    })
}

/// The deployment of the follower, whose one instance `follower_inst` is
/// written `instance`.
fn follower_deployment(instance: &str) -> String {
    format!(r#"{{ source: {{ name: "follower", tag: "v1" }}, instances: [{instance}] }}"#)
}

/// A node of a copy, a node of a robot, reads the fleet on the machine of
/// its copy: its daemon target of `robot_leases:v1`, through which it calls
/// only members that read the fleet, needs no scope, and takes a vacancy or
/// a scope that names members that read the fleet alone.
#[test]
fn a_node_of_a_copy_reads_the_fleet_with_no_scope() {
    let (_, composed) =
        directed_launch(&follower_deployment(r#"{ instance_id: "follower_inst" }"#));
    assert_eq!(
        instance(&composed.launcher, "delta_follower_inst")
            .core_node
            .as_deref(),
        Some("delta"),
        "the node runs on the machine of its copy"
    );
    for scope in [
        "",
        r#"daemon_scopes: { fleet: { members: ["changes"] } },"#,
        r#"daemon_scopes: { fleet: { members: ["list", "contract", "check_move", "changes"] } },"#,
        r#"daemon_scopes: { fleet: { vacant: "this robot reads no fleet" } },"#,
    ] {
        let follower =
            follower_deployment(&format!(r#"{{ {scope} instance_id: "follower_inst" }}"#));
        assert_eq!(
            copy_refusals(&follower),
            [Vec::new(), Vec::new()],
            "the launch and the join hold `{scope}`"
        );
    }
}

/// A node of a copy that calls a member that changes the fleet takes a
/// scope, and a scope of a copy names members that read the fleet alone:
/// with none, the refusal says to deploy the node outside the copies, or to
/// leave its target vacant.
#[test]
fn a_node_of_a_copy_that_leases_takes_a_scope() {
    let missing = DaemonScopeError::MissingScope {
        instance: "delta_director_inst".to_owned(),
        daemon_target: "fleet".to_owned(),
        interface: "robot_leases:v1".to_owned(),
        copy: Some("delta".to_owned()),
    };
    assert_eq!(
        copy_refusals(&director_deployment(r#"{ instance_id: "director_inst" }"#)),
        [vec![missing.clone()], vec![missing.clone()]]
    );
    assert_eq!(
        missing.to_string(),
        "daemon target `fleet` (robot_leases:v1) of instance `delta_director_inst` has no scope; \
         give it one in the instance's own `daemon_scopes`, where the option of copy `delta` \
         deploys it, or give it `{ vacant: \"<why>\" }`, which grants its client no member that \
         needs a scope. A scope of robot_leases:v1 in a copy names only `list`, `contract`, \
         `check_move`, `changes`: deploy an instance that leases a robot or halts the stack \
         outside the options of an axis that runs as copies"
    );
}

/// A scope of a copy that names a member that changes the fleet is refused,
/// and the refusal names the members that read it: a node calls them with
/// no scope.
#[test]
fn a_scope_of_a_copy_that_changes_the_fleet_is_refused() {
    for (members, named) in [
        (r#"["lease"]"#, "`lease`"),
        (r#"["changes", "halt"]"#, "`halt`"),
        (r#"["clear_halt"]"#, "`clear_halt`"),
        (r#"["lease", "list", "halt"]"#, "`halt`, `lease`"),
    ] {
        let director = director_deployment(&format!(
            r#"{{ instance_id: "director_inst", daemon_scopes: {{ fleet: {{ members: {members} }} }} }}"#
        ));
        let refusal = DaemonScopeError::CopyChangesFleet {
            instance: "delta_director_inst".to_owned(),
            copy: "delta".to_owned(),
            daemon_target: "fleet".to_owned(),
            members: named.to_owned(),
            mcp_server: false,
        };
        assert_eq!(
            copy_refusals(&director),
            [vec![refusal.clone()], vec![refusal]],
            "{members}"
        );
    }
    let refusal = DaemonScopeError::CopyChangesFleet {
        instance: "delta_director_inst".to_owned(),
        copy: "delta".to_owned(),
        daemon_target: "fleet".to_owned(),
        members: "`lease`".to_owned(),
        mcp_server: false,
    };
    assert_eq!(
        refusal.to_string(),
        "the scope of daemon target `fleet` (robot_leases:v1) on instance `delta_director_inst` \
         of copy `delta` names `lease`; an instance of a copy reads the fleet alone, with `list`, \
         `contract`, `check_move`, `changes`, which need no scope, so a node of a copy takes no \
         `daemon_scopes` entry for `fleet`. A node that leases a robot or halts the stack runs \
         outside the options of an axis that runs as copies"
    );
}

/// A built-in MCP server of a copy serves its daemon target of
/// `robot_leases:v1` within the scope it is given, so the target takes one,
/// which names members that read the fleet alone.
#[test]
fn an_mcp_server_of_a_copy_takes_a_scope_that_reads_the_fleet() {
    let endpoint = |instance: &str| {
        format!(r#"{{ source: {{ exposures: ["fleet_controls:v1"] }}, instances: [{instance}] }}"#)
    };
    let missing = DaemonScopeError::MissingScope {
        instance: "delta_fleet_inst".to_owned(),
        daemon_target: "fleet".to_owned(),
        interface: "robot_leases:v1".to_owned(),
        copy: Some("delta".to_owned()),
    };
    assert_eq!(
        copy_refusals(&endpoint(r#"{ instance_id: "fleet_inst" }"#)),
        [vec![missing.clone()], vec![missing]]
    );
    assert_eq!(
        copy_refusals(&endpoint(
            r#"{ instance_id: "fleet_inst", daemon_scopes: { fleet: { members: ["list"] } } }"#
        )),
        [Vec::new(), Vec::new()]
    );
    let halts = DaemonScopeError::CopyChangesFleet {
        instance: "delta_fleet_inst".to_owned(),
        copy: "delta".to_owned(),
        daemon_target: "fleet".to_owned(),
        members: "`halt`".to_owned(),
        mcp_server: true,
    };
    assert_eq!(
        copy_refusals(&endpoint(
            r#"{ instance_id: "fleet_inst", daemon_scopes: { fleet: { members: ["list", "halt"] } } }"#
        )),
        [vec![halts.clone()], vec![halts.clone()]]
    );
    assert_eq!(
        halts.to_string(),
        "the scope of daemon target `fleet` (robot_leases:v1) on instance `delta_fleet_inst` of \
         copy `delta` names `halt`; an instance of a copy reads the fleet alone, so the scope of a \
         built-in MCP server of a copy names only `list`, `contract`, `check_move`, `changes`. A \
         node that leases a robot or halts the stack runs outside the options of an axis that \
         runs as copies"
    );
}

/// A stack instance whose daemon target of `robot_leases:v1` reads the fleet
/// alone runs on any machine, and needs no scope when the node calls only
/// members that read the fleet; one whose scope changes the fleet runs on
/// the coordinator.
#[test]
fn a_stack_instance_that_reads_the_fleet_runs_on_any_machine() {
    for deployment in [
        director_deployment(
            r#"{ instance_id: "director_inst", core_node: "robot_pc",
                 daemon_scopes: { fleet: { members: ["changes"] } } }"#,
        ),
        director_deployment(
            r#"{ instance_id: "director_inst", core_node: "robot_pc",
                 daemon_scopes: { fleet: { members: ["list", "check_move"] } } }"#,
        ),
        director_deployment(
            r#"{ instance_id: "director_inst", core_node: "robot_pc",
                 daemon_scopes: { fleet: { vacant: "this stack reads no fleet here" } } }"#,
        ),
        follower_deployment(r#"{ instance_id: "follower_inst", core_node: "robot_pc" }"#),
        follower_deployment(r#"{ instance_id: "follower_inst" }"#),
    ] {
        let (prepared, launcher) = flat(&deployment);
        let selection = prepared.launch(&[], &[]).expect("composes").selection;
        check(
            &prepared,
            &launcher,
            &CopyMembership::default(),
            ScopeCheck::Launch(&selection),
        )
        .unwrap_or_else(|refusals| panic!("{deployment} holds: {refusals}"));
    }
    let (prepared, launcher) = flat(&director_deployment(
        r#"{ instance_id: "director_inst", core_node: "robot_pc",
             daemon_scopes: { fleet: { members: ["halt"] } } }"#,
    ));
    let refused = refusals(&prepared, &launcher);
    assert_eq!(
        refused,
        [DaemonScopeError::PlacedOffCoordinator {
            instance: "director_inst".to_owned(),
            daemon_target: "fleet".to_owned(),
            interface: "robot_leases:v1".to_owned(),
            core_node: "robot_pc".to_owned(),
        }]
    );
    assert_eq!(
        refused[0].to_string(),
        "instance `director_inst` has daemon target `fleet` (robot_leases:v1) and declares \
         `core_node: \"robot_pc\"`; a daemon target that changes the stack runs on the \
         coordinator, the daemon whose stack it changes, so remove `core_node`. A daemon target \
         of robot_leases:v1 whose scope names only `list`, `contract`, `check_move`, `changes`, \
         or that a node uses to call them alone with no scope, runs on any machine"
    );
}

/// An instance has at most one daemon target of each interface, whichever
/// exposures give them: a call names no target, so the daemon reads each
/// call against the one scope of its interface.
#[test]
fn an_instance_has_one_daemon_target_of_each_interface() {
    let (prepared, launcher) = flat(
        r#"{ source: { exposures: ["framework_controls:v1", "copies_controls:v1"] }, instances: [
               { instance_id: "mcp_inst", daemon_scopes: {
                   stack: { vacant: "no copy here" }, copies: { vacant: "no copy here" } } } ] }"#,
    );
    let refused = refusals(&prepared, &launcher);
    assert_eq!(
        refused,
        [DaemonScopeError::TargetsOfOneInterface {
            instance: "mcp_inst".to_owned(),
            interface: "robot_membership:v1".to_owned(),
            daemon_targets: "`copies`, `stack`".to_owned(),
        }]
    );
    assert_eq!(
        refused[0].to_string(),
        "instance `mcp_inst` has daemon targets `copies`, `stack` of one interface, \
         `robot_membership:v1`; a call names no daemon target, so the daemon reads each call of an \
         interface against the one scope of that interface that its sender has: give the \
         instance one daemon target of each interface"
    );
}

// -- features ------------------------------------------------------------

/// A robot option with own axes: a commander whose `mcp` option brings no
/// instance, a brain and a recorder that each bring one, and the
/// constraints `constraints` adds to it.
fn featured_option(constraints: &str) -> String {
    format!(
        r#"featured_sim: {{
            deployments: [
                {{ source: {{ name: "arm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }},
            ],
            components: [
                {{ name: "commander", options: {{
                    web: {{ deployments: [
                        {{ source: {{ name: "panel", tag: "v1" }}, instances: [{{ instance_id: "commander_inst" }}] }}
                    ] }},
                    mcp: {{}},
                }} }},
                {{ name: "brain", cardinality: "zero_or_one", options: {{
                    ai_brain_vla: {{ deployments: [
                        {{ source: {{ name: "brain", tag: "v1" }}, instances: [{{ instance_id: "brain_inst" }}] }}
                    ] }},
                }} }},
                {{ name: "recorder", cardinality: "zero_or_one", options: {{
                    lerobot_recorder: {{ deployments: [
                        {{ source: {{ name: "recorder", tag: "v1" }}, instances: [{{ instance_id: "recorder_inst" }}] }}
                    ] }},
                }} }},
            ],
            constraints: [{constraints}],
        }},"#
    )
}

/// The feature `name` on `axis=option`, as a scope writes it.
fn feature(name: &str, axis: &str, option: &str) -> String {
    format!(
        r#"{{ feature: "{name}", axis: "{axis}", option: "{option}", description: "Adds {name}." }}"#
    )
}

/// `simulation_mcp` with the featured option, its launcher entry `entry`
/// (the option's `with`), a scope whose `featured_sim` offers `features`,
/// and the option's `constraints`.
fn featured_launcher(entry: &str, features: &[String], constraints: &str) -> PreparedLauncher {
    load(&simulation_mcp_with(
        &format!(r#"{{ robot: "featured_sim", with: {{ {entry} }} }},"#),
        &format!(
            r#"{{ target: "framework_controls_inst", set_daemon_scopes: {{ stack: {{
                max_copies: 4,
                options: [
                    {{ option: "openarm_sim", model: "openarm_v2", description: "An OpenArm" }},
                    {{ option: "featured_sim", model: "featured", description: "A featured robot",
                       features: [{}] }},
                ] }} }} }},"#,
            features.join(", ")
        ),
        &featured_option(constraints),
    ))
}

/// The reasons a launch with no word gives against the scope of `prepared`.
fn scope_reasons(prepared: &PreparedLauncher) -> Vec<String> {
    let composed = prepared.launch(&[], &[]).expect("composes");
    match check(
        prepared,
        &composed.launcher,
        &CopyMembership::default(),
        ScopeCheck::Launch(&composed.selection),
    ) {
        Ok(_) => Vec::new(),
        Err(refusals) => refusals
            .0
            .into_iter()
            .map(|refusal| match refusal {
                DaemonScopeError::ScopeRefusedByLauncher { reason, .. } => reason,
                other => panic!("expected a refusal by the launcher, got {other}"),
            })
            .collect(),
    }
}

#[test]
fn a_scope_with_features_that_compose_holds() {
    let prepared = featured_launcher(
        r#"commander: "mcp""#,
        &[
            feature("ai_brain", "brain", "ai_brain_vla"),
            feature("recorder", "recorder", "lerobot_recorder"),
        ],
        "",
    );
    assert_eq!(scope_reasons(&prepared), Vec::<String>::new());
}

/// Step 2: a feature on an axis its option does not declare, with an
/// option its axis does not have, or whose option brings no instance, is
/// refused without a composition, each with a text for the scope's author.
#[test]
fn a_feature_is_refused_for_what_its_option_declares() {
    for (feature_text, expected) in [
        (
            feature("ai_brain", "mind", "ai_brain_vla"),
            "feature `ai_brain` of option `featured_sim` selects `mind=ai_brain_vla`, but \
             `featured_sim` has no own axis `mind`; its own axes: `commander`, `brain`, `recorder`",
        ),
        (
            feature("ai_brain", "brain", "big_brain"),
            "feature `ai_brain` of option `featured_sim` selects `brain=big_brain`, but axis \
             `brain` of `featured_sim` has no option `big_brain`; its options: `ai_brain_vla`",
        ),
        (
            feature("commander", "commander", "mcp"),
            "feature `commander` of option `featured_sim` selects `commander=mcp`, which brings \
             no instance, so it cannot run on another machine and cannot be a feature",
        ),
    ] {
        let prepared = featured_launcher(r#"commander: "mcp""#, &[feature_text], "");
        assert_eq!(scope_reasons(&prepared), [expected.to_owned()]);
    }
    // An option with no own axis at all says so.
    let prepared = load(&simulation_mcp(
        &format!(
            r#"{{ target: "framework_controls_inst", set_daemon_scopes: {{ stack: {{
                max_copies: 4,
                options: [{{ option: "so101_sim", model: "so101", description: "An SO-101",
                             features: [{}] }}] }} }} }},"#,
            feature("ai_brain", "brain", "ai_brain_vla")
        ),
        "",
    ));
    assert_eq!(
        scope_reasons(&prepared),
        [
            "feature `ai_brain` of option `so101_sim` selects `brain=ai_brain_vla`, but \
          `so101_sim` has no own axis `brain`; its own axes: none"
                .to_owned()
        ]
    );
}

/// Step 3: every feature set composes as a join over the bare stack. A set
/// refused by a constraint alone, a set refused only with another feature,
/// and a feature the robot with no feature already holds are refused, each
/// naming the option and the features.
#[test]
fn every_feature_set_composes_over_the_bare_stack() {
    let brain = feature("ai_brain", "brain", "ai_brain_vla");
    let recorder = feature("recorder", "recorder", "lerobot_recorder");

    let prepared = featured_launcher(
        r#"commander: "mcp""#,
        std::slice::from_ref(&brain),
        r#"{ when: { brain: "ai_brain_vla" }, requires: [{ commander: "web" }],
             reason: "the brain needs the web panel" }"#,
    );
    let reasons = scope_reasons(&prepared);
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(
        reasons[0].starts_with("option `featured_sim` with the features `ai_brain`: ")
            && reasons[0].contains("the brain needs the web panel"),
        "{reasons:?}"
    );

    let prepared = featured_launcher(
        r#"commander: "mcp""#,
        &[brain.clone(), recorder.clone()],
        r#"{ when: { brain: "ai_brain_vla" }, forbids: [{ recorder: "lerobot_recorder" }],
             reason: "the brain and the recorder share the GPU" }"#,
    );
    let reasons = scope_reasons(&prepared);
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(
        reasons[0].starts_with("option `featured_sim` with the features `ai_brain`, `recorder`: ")
            && reasons[0].contains("the brain and the recorder share the GPU"),
        "{reasons:?}"
    );

    let prepared = featured_launcher(
        r#"commander: "mcp", brain: "ai_brain_vla""#,
        &[brain, recorder],
        "",
    );
    assert_eq!(
        scope_reasons(&prepared),
        [
            "option `featured_sim` with no feature already holds the feature `ai_brain`: its \
          launcher entry selects them, so a feature adds nothing to its robot; take them out of \
          the scope, or out of the entry"
                .to_owned()
        ]
    );
}

/// The robot with no feature is the robot of the launcher entry: an entry
/// that leaves a `one` axis unfilled gives no robot, which a join of the
/// option would refuse every time.
#[test]
fn an_option_whose_robot_with_no_feature_does_not_compose_is_refused() {
    let prepared = featured_launcher("", &[feature("ai_brain", "brain", "ai_brain_vla")], "");
    let reasons = scope_reasons(&prepared);
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    for reason in &reasons {
        assert!(
            reason.contains("axis `commander` of `featured_sim` has cardinality `one`"),
            "{reason}"
        );
    }
    assert!(reasons[0].starts_with("option `featured_sim` with no feature: "));
    assert!(reasons[1].starts_with("option `featured_sim` with the features `ai_brain`: "));
}

/// The trials compose over the bare stack, so a copy of the launch named
/// as the trial copy is no collision.
#[test]
fn a_robot_named_like_the_trial_copy_passes_the_launch_checks() {
    let prepared = featured_launcher(
        r#"commander: "mcp""#,
        &[feature("ai_brain", "brain", "ai_brain_vla")],
        "",
    );
    let composed = prepared
        .launch(
            &words(&["composition_check.ai_brain_vla"]),
            &[launch_join("featured_sim", "composition_check")],
        )
        .expect("composes");
    let copies = CopyMembership::of(composed.copies());
    check(
        &prepared,
        &composed.launcher,
        &copies,
        ScopeCheck::Launch(&composed.selection),
    )
    .expect("the scope holds");
}

/// A join holds each instance to its rules alone: a scope the launch would
/// refuse against the launcher passes, and a scope that does not parse is
/// still refused.
#[test]
fn a_join_runs_no_trial() {
    let prepared = featured_launcher(
        r#"commander: "mcp""#,
        &[feature("commander", "commander", "mcp")],
        "",
    );
    let composed = prepared.launch(&[], &[]).expect("composes");
    assert_eq!(scope_reasons(&prepared).len(), 1);
    let joinable = check(
        &prepared,
        &composed.launcher,
        &CopyMembership::default(),
        ScopeCheck::Join,
    )
    .expect("a join runs no check against the launcher");
    assert_eq!(
        joinable,
        Joinable::default(),
        "a join composes no trial copy"
    );

    let (prepared, launcher) = flat(&format!(
        r#"{FRAMEWORK} {{ instance_id: "mcp_inst", daemon_scopes: {{ stack: {{
               max_copies: 0, options: [{{ option: "a", model: "m", description: "One." }}] }} }} }} ] }}"#
    ));
    let refused = check(
        &prepared,
        &launcher,
        &CopyMembership::default(),
        ScopeCheck::Join,
    )
    .expect_err("a scope that does not parse is refused at a join too")
    .0;
    assert_matches!(
        &refused[..],
        [DaemonScopeError::InvalidScope { .. }],
        "{refused:?}"
    );
}

// -- joinable nodes ------------------------------------------------------

/// Each joinable node of a launch of `prepared` with no word, as
/// `name:tag`, with the scoped options that bring it.
fn joinable_of(prepared: &PreparedLauncher) -> Vec<(String, Vec<String>)> {
    let composed = prepared.launch(&[], &[]).expect("composes");
    check(
        prepared,
        &composed.launcher,
        &CopyMembership::default(),
        ScopeCheck::Launch(&composed.selection),
    )
    .expect("the scopes hold")
    .nodes
    .iter()
    .map(|node| {
        (
            node.deployment.source.label(),
            node.options.iter().map(ToString::to_string).collect(),
        )
    })
    .collect()
}

fn joinable(entries: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
    entries
        .iter()
        .map(|(node, options)| {
            (
                (*node).to_owned(),
                options.iter().map(|option| (*option).to_owned()).collect(),
            )
        })
        .collect()
}

/// The launch checks give the nodes of every feature set of every scoped
/// option: the robot of the launcher entry, and the node each feature adds.
/// An option of an own axis that no feature and no entry selects brings no
/// node, and an option outside the scope brings none.
#[test]
fn the_joinable_nodes_are_those_of_every_feature_set_of_every_scoped_option() {
    let prepared = featured_launcher(
        r#"commander: "mcp""#,
        &[
            feature("ai_brain", "brain", "ai_brain_vla"),
            feature("recorder", "recorder", "lerobot_recorder"),
        ],
        "",
    );
    assert_eq!(
        joinable_of(&prepared),
        joinable(&[
            ("openarm:v1", &["openarm_sim"]),
            ("arm:v1", &["featured_sim"]),
            ("brain:v1", &["featured_sim"]),
            ("recorder:v1", &["featured_sim"]),
        ])
    );

    // The robot the entry selects is the robot of every feature set: under
    // the web commander, its panel is a joinable node too.
    let prepared = featured_launcher(
        r#"commander: "web""#,
        &[feature("ai_brain", "brain", "ai_brain_vla")],
        "",
    );
    assert_eq!(
        joinable_of(&prepared),
        joinable(&[
            ("openarm:v1", &["openarm_sim"]),
            ("arm:v1", &["featured_sim"]),
            ("panel:v1", &["featured_sim"]),
            ("brain:v1", &["featured_sim"]),
        ])
    );
}

/// Two scopes give the union of the nodes of their options, and a node that
/// two options bring is one joinable node that names both.
#[test]
fn two_scopes_give_one_joinable_node_per_source_with_every_option_that_brings_it() {
    let prepared = load(&format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "robot", cardinality: "zero_or_more", options: {{
                openarm_sim: {{ deployments: [
                    {{ source: {{ name: "openarm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }},
                    {{ source: {{ name: "initializer", tag: "v1" }}, instances: [{{ instance_id: "init_inst" }}] }},
                ] }},
                so101_sim: {{ deployments: [
                    {{ source: {{ name: "so101", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }},
                    {{ source: {{ name: "initializer", tag: "v1" }}, instances: [{{ instance_id: "init_inst" }}] }},
                ] }},
            }} }},
        ],
        deployments: [
            {FRAMEWORK}
                {{ instance_id: "openarm_controls_inst", arguments: {{ port: 8903 }},
                   daemon_scopes: {{ stack: {{ max_copies: 1, options: [
                       {{ option: "openarm_sim", model: "openarm_v2", description: "An OpenArm" }} ] }} }} }},
                {{ instance_id: "so101_controls_inst", arguments: {{ port: 8904 }},
                   daemon_scopes: {{ stack: {{ max_copies: 1, options: [
                       {{ option: "so101_sim", model: "so101", description: "An SO-101" }} ] }} }} }},
            ] }},
        ],
    }}"#
    ));
    assert_eq!(
        joinable_of(&prepared),
        joinable(&[
            ("openarm:v1", &["openarm_sim"]),
            ("initializer:v1", &["openarm_sim", "so101_sim"]),
            ("so101:v1", &["so101_sim"]),
        ])
    );
}

/// The trial copies compose over the bare stack, so a copy the launch
/// starts changes no joinable node: the nodes of a scoped option it already
/// runs are joinable nodes too.
#[test]
fn a_copy_the_launch_starts_leaves_the_joinable_nodes_as_they_are() {
    let prepared = featured_launcher(
        r#"commander: "mcp""#,
        &[feature("ai_brain", "brain", "ai_brain_vla")],
        "",
    );
    let composed = prepared
        .launch(&[], &[launch_join("featured_sim", "alpha")])
        .expect("composes");
    let launched = check(
        &prepared,
        &composed.launcher,
        &CopyMembership::of(composed.copies()),
        ScopeCheck::Launch(&composed.selection),
    )
    .expect("the scopes hold");
    let labels: Vec<String> = launched
        .nodes
        .iter()
        .map(|node| node.deployment.source.label())
        .collect();
    assert_eq!(labels, ["openarm:v1", "arm:v1", "brain:v1"]);
}
