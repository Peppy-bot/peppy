use config::{
    AnyType,
    runtime::{LinkTarget, Name},
};
use core_node_api::encoding::{ArgumentOverride, CopyReference, SetMember};
use daemon_config::launcher::{
    AppliedChange, ComposedJoin, ComposedLaunch, CompositionError, CopyRecord, JoinRequest,
    LinkValue, PeppyLauncher, PeppyLauncherParser, PreparedLauncher, RunningStack, Selection,
    SkipReason, SkippedAdjustment, UnitSelection,
};
use std::assert_matches;
use std::path::Path;

mod common;
use common::{copy_name, fragment_file, join_words, load, name, words, write};

/// A fleet: one stack axis holding the engine, one axis running as copies
/// holding the robot, whose fragments carry the commander axis of their own.
fn fleet(deployments: &str) -> PreparedLauncher {
    load(&fleet_document(deployments))
}

fn fleet_document(deployments: &str) -> String {
    format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "simulation", cardinality: "zero_or_one", options: {{
                engine: {{ deployments: [
                    {{ source: {{ name: "engine", tag: "v1" }}, instances: [
                        {{ instance_id: "engine_inst" }}
                    ] }}
                ] }}
            }} }},
            {{ name: "robot", cardinality: "zero_or_more", options: {{
                real: {{
                    deployments: [
                        {{ source: {{ name: "arm", tag: "v1" }}, instances: [
                            {{ instance_id: "arm_inst", arguments: {{ speed: 0.25 }} }}
                        ] }},
                        {{ commander: "web" }},
                    ],
                    components: [{COMMANDER}],
                }},
                sim: {{
                    deployments: [
                        {{ source: {{ name: "arm", tag: "v1" }}, instances: [
                            {{ instance_id: "arm_inst", arguments: {{ speed: 0.25 }},
                              links: {{ engine: "engine_inst" }} }}
                        ] }},
                        {{ commander: "web" }},
                    ],
                    components: [{COMMANDER}],
                }},
                empty: {{}},
            }} }}
        ],
        constraints: [
            {{ when: {{ robot: "sim" }}, requires: [{{ simulation: "engine" }}],
              reason: "a simulated arm needs the engine" }}
        ],
        adjustments: [
            {{ target: "arm_inst", when: {{ robot: "sim" }}, set_arguments: {{ speed: 0.5 }} }},
            {{ target: "commander_inst", when: {{ robot: "sim" }},
              set_links: {{ arm: "arm_inst/control" }}, add_links: {{ arms: ["engine_inst"] }} }}
        ],
        deployments: [{deployments}]
    }}"#,
        COMMANDER = r#"{ name: "commander", provides: ["commander_inst"], options: {
            web: { deployments: [
                { source: { name: "commander", tag: "v1" }, instances: [
                    { instance_id: "commander_inst",
                      links: { arm: "arm_inst/control", arms: ["arm_inst"] } }
                ] }
            ] },
            xr: { deployments: [
                { source: { name: "headset", tag: "v1" }, instances: [
                    { instance_id: "commander_inst", links: { arm: "arm_inst/control", arms: ["arm_inst"] } }
                ] }
            ] }
        } }"#
    )
}

/// The ids the stack runs a copy's instances under.
fn instance_ids(copy: &CopyRecord) -> Vec<Name> {
    copy.instance_ids().cloned().collect()
}

fn ids(flat: &PeppyLauncher) -> Vec<String> {
    flat.deployments
        .iter()
        .flat_map(|d| &d.instances)
        .map(|i| i.instance_id.to_string())
        .collect()
}

fn target(raw: &str) -> LinkTarget {
    raw.parse().expect("a valid link target")
}

/// The targets that `link` is bound to, as a launcher file writes them.
fn targets_of(link: &LinkValue) -> Vec<String> {
    let selection = link.selection().expect("the link is bound");
    selection
        .targets()
        .iter()
        .map(LinkTarget::to_string)
        .collect()
}

fn instance<'a>(
    flat: &'a PeppyLauncher,
    id: &str,
) -> &'a daemon_config::launcher::DeploymentInstance {
    flat.deployments
        .iter()
        .flat_map(|d| &d.instances)
        .find(|i| i.instance_id.as_str() == id)
        .unwrap_or_else(|| panic!("{id} is in the plan"))
}

/// `--join OPTION:NAME` on `stack launch`.
fn launch_join(option: &str, copy: &str) -> CopyReference {
    format!("{option}:{copy}").parse().unwrap()
}

/// `peppy stack join OPTION:NAME` onto the running stack (`selection`,
/// `existing`), with its `--with` words and `--set-arguments` overrides.
fn join_with(
    prepared: &PreparedLauncher,
    option: &str,
    copy: &str,
    words: &[&str],
    arguments: &[&str],
    selection: &UnitSelection,
    existing: &PeppyLauncher,
) -> Result<ComposedJoin, CompositionError> {
    let arguments: Vec<ArgumentOverride> = arguments
        .iter()
        .map(|argument| argument.parse().unwrap())
        .collect();
    prepared.join(
        JoinRequest {
            option: &name(option),
            name: &copy_name(copy),
            words: &join_words(words),
            arguments: &arguments,
        },
        RunningStack {
            selection,
            launcher: existing,
        },
    )
}

/// A join with no words and no overrides.
fn join(
    prepared: &PreparedLauncher,
    option: &str,
    copy: &str,
    stack: &UnitSelection,
    existing: &PeppyLauncher,
) -> Result<PeppyLauncher, CompositionError> {
    join_with(prepared, option, copy, &[], &[], stack, existing).map(|joined| joined.launcher)
}

#[test]
fn one_two_and_six_robots_share_the_engine_and_keep_their_own_wiring() {
    let prepared = fleet("");
    let ComposedLaunch {
        launcher: mut flat,
        selection,
        ..
    } = prepared.launch(&words(&["engine"]), &[]).unwrap();
    assert_eq!(ids(&flat), ["engine_inst"]);
    for (index, robot) in ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"]
        .iter()
        .enumerate()
    {
        flat = join(&prepared, "sim", robot, &selection, &flat).unwrap();
        assert_eq!(ids(&flat).len(), 1 + 2 * (index + 1));
        let arm = instance(&flat, &format!("{robot}_arm_inst"));
        assert_eq!(arm.arguments["speed"], AnyType::Float(0.5));
        assert_eq!(targets_of(&arm.links["engine"]), &["engine_inst"]);
        assert_eq!(arm.core_node.as_deref(), Some(*robot));
        let commander = instance(&flat, &format!("{robot}_commander_inst"));
        assert_eq!(
            targets_of(&commander.links["arm"]),
            &[format!("{robot}_arm_inst/control")]
        );
        assert_eq!(
            targets_of(&commander.links["arms"]),
            &[format!("{robot}_arm_inst"), "engine_inst".to_owned()]
        );
        assert!(flat.core_nodes.iter().any(|link| link.name() == *robot));
    }
}

#[test]
fn a_copy_selects_its_options_own_axes_at_join() {
    let prepared = fleet("");
    let launch = prepared.launch(&words(&["engine"]), &[]).unwrap();
    let joined = join_with(
        &prepared,
        "sim",
        "alpha",
        &["xr"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(joined.copy.selection.echo(), "robot=sim  commander=xr");
    assert_eq!(
        instance_ids(&joined.copy),
        [name("alpha_arm_inst"), name("alpha_commander_inst")]
    );
    let commander = joined
        .launcher
        .deployments
        .iter()
        .find(|d| d.source.label() == "headset:v1")
        .expect("the headset commander was selected");
    assert_eq!(
        commander.instances[0].instance_id.as_str(),
        "alpha_commander_inst"
    );
    let explicit = join_with(
        &prepared,
        "sim",
        "bravo",
        &["commander=xr"],
        &[],
        &launch.selection,
        &joined.launcher,
    )
    .unwrap();
    assert_eq!(explicit.copy.selection.echo(), "robot=sim  commander=xr");
    let error = join_with(
        &prepared,
        "sim",
        "charlie",
        &["engine"],
        &[],
        &launch.selection,
        &joined.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::UnknownCopySelection { word, option, menu }
            if word.to_string() == "engine" && option == "sim" && menu.contains("commander: `web`, `xr`"),
        "{error}"
    );
}

#[test]
fn join_overrides_apply_after_guarded_launcher_adjustments() {
    let prepared = fleet("");
    let launch = prepared.launch(&words(&["engine"]), &[]).unwrap();
    let joined = join_with(
        &prepared,
        "sim",
        "alpha",
        &[],
        &["arm_inst.speed=0.2"],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        instance(&joined.launcher, "alpha_arm_inst").arguments["speed"],
        AnyType::Float(0.2)
    );
    let lines = joined.report.render_lines().join("\n");
    assert!(
        lines.contains(
            "alpha_commander_inst.links.arm: \"alpha_arm_inst/control\" -> \"alpha_arm_inst/control\""
        ),
        "{lines}"
    );
    assert!(
        lines.contains("alpha_commander_inst.links.arms: + engine_inst"),
        "{lines}"
    );
    assert!(joined.report.applied.iter().any(|entry| {
        entry.target == "alpha_arm_inst"
            && entry.change.field() == "arguments.speed"
            && entry.origin == "arguments of copy `alpha`"
    }));
    let error = join_with(
        &prepared,
        "sim",
        "bravo",
        &[],
        &["arm_inst.speed=0.2", "arm_inst.speed=0.3"],
        &launch.selection,
        &joined.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::DuplicateArgumentOverride { target, argument }
            if target == "arm_inst" && argument == "speed",
        "{error}"
    );
    let error = join_with(
        &prepared,
        "sim",
        "bravo",
        &[],
        &["engine_inst.speed=1"],
        &launch.selection,
        &joined.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::ArgumentTargetAbsent { copy, target, .. }
            if copy == "bravo" && target == "engine_inst",
        "{error}"
    );
}

#[test]
fn copies_are_never_selected_by_a_launch_word() {
    let prepared = fleet("");
    let error = prepared.launch(&words(&["real"]), &[]).unwrap_err();
    assert_matches!(&error, CompositionError::RepeatableAxisAtLaunch { word, axis, option }
            if word.to_string() == "real" && axis == "robot" && option == "real",
        "{error}"
    );
    assert!(
        error.to_string().contains("peppy stack join real:NAME"),
        "{error}"
    );
    let error = prepared.launch(&words(&["xr"]), &[]).unwrap_err();
    assert_matches!(&error, CompositionError::CopyAxisAtLaunch { word, axis, parent, option }
            if word.to_string() == "xr" && axis == "commander" && option == "xr" && (parent == "real" || parent == "sim"),
        "{error}"
    );
}

#[test]
fn the_constraints_see_the_stack_beside_the_copy() {
    let prepared = fleet("");
    let launch = prepared.launch(&[], &[]).unwrap();
    assert!(ids(&launch.launcher).is_empty());
    assert_eq!(launch.selection.echo(), "simulation=(off)");
    let error = join(
        &prepared,
        "sim",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert!(error.to_string().contains("needs the engine"), "{error}");
    let joined = join(
        &prepared,
        "real",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(ids(&joined), ["alpha_arm_inst", "alpha_commander_inst"]);
    let error = join(&prepared, "real", "alpha", &launch.selection, &joined).unwrap_err();
    assert_matches!(&error, CompositionError::NameIsCoreNodeLink { name } if name == "alpha",
        "{error}"
    );
}

#[test]
fn the_copies_a_file_deploys_match_a_launch_followed_by_joins() {
    let prepared = fleet(
        r#"{ robot: "sim", instances: [
            { instance_id: "alpha", arguments: { arm_inst: { speed: 0.2 } } },
            { instance_id: "bravo", with: { commander: "xr" } },
        ] }"#,
    );
    let launch = prepared.launch(&words(&["engine"]), &[]).unwrap();
    let copies = launch.copies();
    assert_eq!(
        copies
            .iter()
            .map(|copy| copy.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "bravo"]
    );
    assert_eq!(
        instance_ids(&copies[0]),
        [name("alpha_arm_inst"), name("alpha_commander_inst")]
    );
    assert_eq!(
        copies[0]
            .instances
            .iter()
            .map(|owned| owned.in_copy.as_str())
            .collect::<Vec<_>>(),
        ["arm_inst", "commander_inst"],
        "each instance keeps the id its fragment wrote, beside the minted one"
    );
    assert_eq!(
        copies[0].selection.echo(),
        "robot=sim  commander=web (from file)"
    );
    assert_eq!(copies[1].selection.echo(), "robot=sim  commander=xr");
    assert_eq!(launch.selection.echo(), "simulation=engine");

    let bare = fleet("");
    let stack = bare.launch(&words(&["engine"]), &[]).unwrap();
    let one = join_with(
        &bare,
        "sim",
        "alpha",
        &[],
        &["arm_inst.speed=0.2"],
        &stack.selection,
        &stack.launcher,
    )
    .unwrap();
    let two = join_with(
        &bare,
        "sim",
        "bravo",
        &["xr"],
        &[],
        &stack.selection,
        &one.launcher,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&launch.launcher).unwrap(),
        serde_json::to_value(&two.launcher).unwrap()
    );
    let lines = launch.report.render_lines();
    assert!(
        lines.contains(&String::from(
            "copy alpha: robot=sim  commander=web (from file)"
        )),
        "{lines:?}"
    );

    // The same copies join a stack with no engine only as real arms.
    let error = prepared.launch(&[], &[]).unwrap_err();
    assert!(error.to_string().contains("needs the engine"), "{error}");
}

#[test]
fn a_launch_time_join_composes_as_a_copy_of_the_entry() {
    // The entry lists no copy and says how every copy of the option is set
    // up; a bare launch starts none.
    let entry = fleet(r#"{ robot: "sim", with: { commander: "xr" } }"#);
    let bare = entry.launch(&words(&["engine"]), &[]).unwrap();
    assert!(bare.copies().is_empty());

    // Two joins at launch: each a copy of the entry, a scoped word
    // selecting one copy's own axis, in the order they were given.
    let launch = entry
        .launch(
            &words(&["engine", "bravo.commander=web"]),
            &[launch_join("sim", "alpha"), launch_join("sim", "bravo")],
        )
        .unwrap();
    assert_eq!(
        launch
            .copies()
            .iter()
            .map(|copy| (copy.name.as_str(), copy.selection.echo()))
            .collect::<Vec<_>>(),
        [
            ("alpha", "robot=sim  commander=xr".to_string()),
            ("bravo", "robot=sim  commander=web".to_string()),
        ]
    );
    let listed = fleet(
        r#"{ robot: "sim", with: { commander: "xr" }, instances: [
            { instance_id: "alpha" },
            { instance_id: "bravo", with: { commander: "web" } },
        ] }"#,
    )
    .launch(&words(&["engine"]), &[])
    .unwrap();
    assert_eq!(
        serde_json::to_value(&launch.launcher).unwrap(),
        serde_json::to_value(&listed.launcher).unwrap(),
        "a launch-time join composes what the entry listing the copy composes"
    );

    // A join beside the copies the file lists, and the refusals: a name the
    // launch already starts, and an option no repeatable axis offers.
    let both = fleet(r#"{ robot: "sim", instances: [{ instance_id: "alpha" }] }"#);
    let launch = both
        .launch(&words(&["engine"]), &[launch_join("sim", "bravo")])
        .unwrap();
    assert_eq!(
        launch
            .copies()
            .iter()
            .map(|copy| copy.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "bravo"]
    );
    let error = both
        .launch(&words(&["engine"]), &[launch_join("sim", "alpha")])
        .unwrap_err();
    assert_matches!(&error, CompositionError::NameIsCoreNodeLink { name } if name == "alpha",
        "{error}"
    );
    // Two `--join` copies under one name meet the same check.
    let error = both
        .launch(
            &words(&["engine"]),
            &[launch_join("sim", "bravo"), launch_join("sim", "bravo")],
        )
        .unwrap_err();
    assert_matches!(&error, CompositionError::NameIsCoreNodeLink { name } if name == "bravo",
        "{error}"
    );
    let error = both
        .launch(&words(&["engine"]), &[launch_join("ghost", "charlie")])
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("`ghost` is not an option of an axis this launcher runs as copies"),
        "{error}"
    );
    // An option with no entry composes as its fragment deploys it.
    let launch = fleet("")
        .launch(&words(&["engine"]), &[launch_join("sim", "alpha")])
        .unwrap();
    assert_eq!(
        launch
            .copies()
            .iter()
            .map(|copy| (copy.name.as_str(), copy.selection.echo()))
            .collect::<Vec<_>>(),
        [("alpha", "robot=sim  commander=web (from file)".to_string())]
    );
    // A launcher with no repeatable axis takes no copy, and says so for
    // both ways of adding one.
    let error = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", cardinality: "zero_or_one", options: { engine: {} } },
        ],
    }"#,
    )
    .launch(&[], &[launch_join("sim", "alpha")])
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("takes no copy, from `stack join` or from `--join OPTION:NAME`"),
        "{error}"
    );
    // An entry leaving a `one` axis of its option open is where a launch
    // join's selection is written.
    let open_commander = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "robot", cardinality: "zero_or_more", options: { real: {
            deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
            components: [{ name: "commander", options: {
                web: { deployments: [{ source: { name: "commander", tag: "v1" }, instances: [{ instance_id: "commander_inst" }] }] },
                xr: { deployments: [{ source: { name: "headset", tag: "v1" }, instances: [{ instance_id: "headset_inst" }] }] },
            } }],
        } } }],
        deployments: [{ robot: "real" }],
    }"#,
    );
    let error = open_commander
        .launch(&[], &[launch_join("real", "alpha")])
        .unwrap_err();
    assert!(
        error.to_string().contains(
            "add `with: { commander: \"<option>\" }` to the launcher's entry for `real`, or \
             `--with alpha.commander=<option>` on `peppy stack launch`"
        ),
        "{error}"
    );
    // A scoped word for a name no copy runs under names the launch-time
    // join as the way to start one.
    let error = entry
        .launch(&words(&["engine", "charlie.commander=web"]), &[])
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("`--join OPTION:charlie` starts one with it"),
        "{error}"
    );
}

#[test]
fn a_copy_starts_something_and_selects_what_its_option_declares() {
    let prepared = fleet("");
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "empty",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::CopyStartsNothing { copy, option }
            if copy == "alpha" && option == "empty",
        "{error}"
    );
    let error = load_error(
        r#"{ peppy_schema: "launcher/v1", description: ["A test launcher."], components: [
            { name: "robot", cardinality: "zero_or_more", options: { real: {} } }
        ], deployments: [{ robot: "real", instances: [{ instance_id: "alpha", with: { commander: "web" } }] }] }"#,
    );
    assert_matches!(&error, CompositionError::CopySelectsUnknownAxis { copy, axis, .. }
            if copy == "alpha" && axis == "commander",
        "{error}"
    );
    let stack_only = load(
        r#"{ peppy_schema: "launcher/v1", description: ["A test launcher."], components: [
            { name: "robot", options: { real: { deployments: [
                { source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }
            ] } } }
        ], deployments: [{ robot: "real" }] }"#,
    );
    let launch = stack_only.launch(&[], &[]).unwrap();
    assert_matches!(
        join(
            &stack_only,
            "real",
            "alpha",
            &launch.selection,
            &launch.launcher
        ),
        Err(CompositionError::NoRepeatableAxis)
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "engine",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::JoinUnknownOption { option, menu }
            if option == "engine" && menu.contains("robot: `empty`, `real`, `sim`"),
        "{error}"
    );
}

#[test]
fn flat_launchers_keep_their_selection_errors() {
    let prepared = load(
        r#"{peppy_schema: "launcher/v1", description: ["A test launcher."], deployments: []}"#,
    );
    prepared.launch(&[], &[]).unwrap();
    assert_matches!(
        prepared.launch(&words(&["unknown"]), &[]),
        Err(CompositionError::WithOnFlatLauncher)
    );
}

#[test]
fn the_axis_grammar_refuses_every_key_it_does_not_declare() {
    let document = |axis: &str| {
        format!(
            r#"{{ peppy_schema: "launcher/v1", description: ["A test launcher."], components: [{axis}] }}"#
        )
    };
    let error = PeppyLauncherParser::from_content(&document(
        r#"{ name: "robot_system", cardinality: "zero_or_more", components: [
            { name: "robot", options: { on: {} } }
        ] }"#,
    ))
    .unwrap_err()
    .to_string();
    assert!(error.contains("fragment"), "{error}");
    for properties in [
        "cardinality: 'many'",
        "cardinality: 'zero_or_more', provides: null",
        "provides: null",
        "optional: true",
        "default: 'on'",
    ] {
        let axis = format!(r#"{{ name: "robot", {properties}, options: {{ on: {{}} }} }}"#);
        assert!(
            PeppyLauncherParser::from_content(&document(&axis)).is_err(),
            "{properties}"
        );
    }
}

/// A `one_or_more` axis runs as named copies and a launch starts at least
/// one of them, from the file or from `--join`; a launch that starts none
/// is refused, naming the axis and both ways to fill it.
#[test]
fn a_one_or_more_axis_starts_at_least_one_copy() {
    for deployments in ["", r#"{ robot: "sim", instances: [] }"#] {
        let deploys_none = load(&one_or_more_fleet(deployments));
        let error = deploys_none.launch(&[], &[]).unwrap_err();
        assert_matches!(&error, CompositionError::CopyAxisUnfilled { axis, option, menu }
                if axis == "robot" && option == "sim" && menu.contains("robot: `sim`"),
            "{error}"
        );
        assert!(error.to_string().contains("--join sim:alpha"), "{error}");

        let joined = deploys_none
            .launch(&[], &[launch_join("sim", "alpha")])
            .unwrap();
        assert_eq!(ids(&joined.launcher), ["alpha_arm_inst"]);
    }

    let launch = load(&one_or_more_fleet(TWO_ROBOTS))
        .launch(&[], &[])
        .unwrap();
    assert_eq!(ids(&launch.launcher), ["alpha_arm_inst", "beta_arm_inst"]);
}

/// The last copy of a `one_or_more` axis stays: a copy above the floor is
/// removed, and the removal that would empty the axis is refused.
#[test]
fn a_removal_cannot_empty_a_one_or_more_axis() {
    let prepared = load(&one_or_more_fleet(TWO_ROBOTS));
    let launch = prepared.launch(&[], &[]).unwrap();
    let record_of = |copy_name: &str| {
        launch
            .copies()
            .iter()
            .find(|record| record.name == copy_name)
            .unwrap()
    };
    let without_beta = prepared
        .remove(
            &launch.launcher,
            record_of("beta"),
            &launch.selection,
            &[record_of("alpha").clone()],
        )
        .unwrap();
    assert_eq!(ids(&without_beta), ["alpha_arm_inst"]);

    let error = prepared
        .remove(&launch.launcher, record_of("alpha"), &launch.selection, &[])
        .unwrap_err();
    assert_matches!(&error, CompositionError::CopyAxisEmptied { copy, axis, option }
            if copy == "alpha" && axis == "robot" && option == "sim",
        "{error}"
    );
}

/// A `one_or_more` copy takes the entry's `with` and `arguments` and its
/// own on top, as a `zero_or_more` copy does, and the floor is met after
/// those resolve: a file copy under overrides and a join under the entry's.
#[test]
fn a_one_or_more_copy_resolves_its_overrides_like_any_copy() {
    let prepared = load(&one_or_more_fleet(
        r#"{ robot: "sim", arguments: { arm_inst: { speed: 0.5 } }, instances: [
            { instance_id: "alpha", arguments: { arm_inst: { speed: 0.75 } } }
        ] }"#,
    ));
    let launch = prepared
        .launch(&[], &[launch_join("sim", "bravo")])
        .unwrap();
    assert_eq!(ids(&launch.launcher), ["alpha_arm_inst", "bravo_arm_inst"]);
    assert_eq!(
        instance(&launch.launcher, "alpha_arm_inst").arguments["speed"],
        AnyType::Float(0.75),
        "the copy's own argument wins over the entry's"
    );
    assert_eq!(
        instance(&launch.launcher, "bravo_arm_inst").arguments["speed"],
        AnyType::Float(0.5),
        "a joined copy starts from the entry's arguments"
    );
}

const TWO_ROBOTS: &str = r#"{ robot: "sim", instances: [
    { instance_id: "alpha" }, { instance_id: "beta" }
] }"#;

/// One axis holding the robot, declared `one_or_more`, deployed by
/// `deployments`.
fn one_or_more_fleet(deployments: &str) -> String {
    format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{{ name: "robot", cardinality: "one_or_more", options: {{
            sim: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [
                {{ instance_id: "arm_inst" }}
            ] }}] }}
        }} }}],
        deployments: [{deployments}]
    }}"#
    )
}

/// A launcher adjustment guarded on a copy axis belongs to each copy of
/// that axis. The stack's report says so, and a copy applies it.
#[test]
fn an_adjustment_guarded_on_a_copy_axis_is_skipped_for_the_stack() {
    let document = |copies: &str| {
        format!(
            r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        deployments: [
            {{ source: {{ name: "observer", tag: "v1" }},
              instances: [{{ instance_id: "observer_inst" }}] }},
            {copies}
        ],
        components: [{{ name: "robot", cardinality: "zero_or_more", options: {{
            sim: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }},
                instances: [{{ instance_id: "arm_inst" }}] }}] }}
        }} }}],
        adjustments: [{{ target: "observer_inst", when: {{ robot: "sim" }},
            set_arguments: {{ rate: 0.5 }} }}]
    }}"#
        )
    };
    let bare = load(&document("")).launch(&[], &[]).unwrap();
    assert!(bare.copies().is_empty());
    let lines = bare.report.render_lines();
    assert!(
        lines.iter().any(|line| line
            == "  observer_inst: axis robot runs as copies; the adjustment runs in each copy  \
                (fleet.json5, top-level `adjustments`)"),
        "{lines:?}"
    );
    assert!(
        !instance(&bare.launcher, "observer_inst")
            .arguments
            .contains_key("rate")
    );

    let with_copy = load(&document(
        r#"{ robot: "sim", instances: [{ instance_id: "alpha" }] }"#,
    ))
    .launch(&[], &[])
    .unwrap();
    assert_eq!(
        instance(&with_copy.launcher, "observer_inst").arguments["rate"],
        AnyType::Float(0.5)
    );
}

/// A launcher adjustment on an id only a copy option defines belongs to
/// each copy of that axis, whether or not one runs: from the top-level
/// list, and from an option of a stack axis when that option is selected.
#[test]
fn an_adjustment_on_an_id_only_copies_define_is_skipped_for_the_stack() {
    let document = |copies: &str| {
        format!(
            r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        deployments: [
            {{ source: {{ name: "observer", tag: "v1" }},
              instances: [{{ instance_id: "observer_inst" }}] }},
            {{ simulation: "engine" }},
            {copies}
        ],
        components: [
            {{ name: "simulation", options: {{ engine: {{
                adjustments: [{{ target: "arm_inst", set_arguments: {{ engine_rate: 100 }} }}]
            }} }} }},
            {{ name: "robot", cardinality: "zero_or_more", options: {{
                sim: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }},
                    instances: [{{ instance_id: "arm_inst" }}] }}] }}
            }} }}
        ],
        adjustments: [{{ target: "arm_inst", set_arguments: {{ speed: 0.5 }} }}]
    }}"#
        )
    };
    let skipped = [
        "  arm_inst: axis robot runs as copies; the adjustment runs in each copy  \
         (fleet.json5, option `simulation.engine`)",
        "  arm_inst: axis robot runs as copies; the adjustment runs in each copy  \
         (fleet.json5, top-level `adjustments`)",
    ];

    let bare = load(&document("")).launch(&[], &[]).unwrap();
    assert_eq!(ids(&bare.launcher), ["observer_inst"]);
    let lines = bare.report.render_lines();
    for line in skipped {
        assert!(lines.contains(&line.to_owned()), "{lines:?}");
    }

    let with_copy = load(&document(
        r#"{ robot: "sim", instances: [{ instance_id: "alpha" }] }"#,
    ))
    .launch(&[], &[])
    .unwrap();
    let arm = instance(&with_copy.launcher, "alpha_arm_inst");
    assert_eq!(arm.arguments["speed"], AnyType::Float(0.5));
    assert_eq!(arm.arguments["engine_rate"], AnyType::Int(100));
    let lines = with_copy.report.render_lines();
    for line in skipped {
        assert!(lines.contains(&line.to_owned()), "{lines:?}");
    }
}

/// An option's adjustments belong to the units that selected the option: a
/// copy of a sibling option never runs them, and a guard naming an axis no
/// unit holds is refused where the option is read.
#[test]
fn an_options_adjustments_reach_only_the_units_that_selected_it() {
    let document = |guard: &str| {
        format!(
            r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{{ name: "robot", cardinality: "zero_or_more", options: {{
            real: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }},
                instances: [{{ instance_id: "arm_inst", arguments: {{ speed: 1 }} }}] }}] }},
            sim: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }},
                instances: [{{ instance_id: "arm_inst", arguments: {{ speed: 1 }} }}] }}],
                   adjustments: [{{ target: "arm_inst"{guard}, set_arguments: {{ speed: 9 }} }}] }}
        }} }}],
        deployments: [
            {{ robot: "real", instances: [{{ instance_id: "alpha" }}] }},
            {{ robot: "sim", instances: [{{ instance_id: "bravo" }}] }}
        ]
    }}"#
        )
    };
    let launch = load(&document("")).launch(&[], &[]).unwrap();
    assert_eq!(
        instance(&launch.launcher, "alpha_arm_inst").arguments["speed"],
        AnyType::Int(1)
    );
    assert_eq!(
        instance(&launch.launcher, "bravo_arm_inst").arguments["speed"],
        AnyType::Int(9)
    );
    assert!(
        launch
            .report
            .applied
            .iter()
            .all(|entry| entry.target.starts_with("bravo_")),
        "{:?}",
        launch.report.applied
    );
    let error = load_error(&document(r#", when: { nope: "x" }"#));
    assert_matches!(&error, CompositionError::AdjustmentGuard { detail }
            if detail.contains("fleet.json5, option `robot.sim`") && detail.contains("names axis `nope`"),
        "{error}"
    );
}

/// An adjustment under a stack option that runs in copies reads the
/// launcher's axes: a guard on the option's own axis, which no copy's
/// selection holds, is refused where it is written. Under the copied option
/// itself, a guard on its own axis is what every copy resolves.
#[test]
fn an_adjustment_the_copies_run_cannot_read_a_stack_options_own_axis() {
    let launch = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: { wrist: {
                deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] },
                              { relay: "usb" }],
                components: [{ name: "relay", options: { usb: {}, net: {} } }],
                adjustments: [{ target: "cam_inst", when: { relay: "net" }, set_arguments: { relay: true } }],
            } } }
        ],
        deployments: [{ cameras: "wrist", instances: [{ instance_id: "left" }, { instance_id: "right", with: { relay: "net" } }] }]
    }"#,
    )
    .launch(&[], &[])
    .unwrap();
    assert!(
        !instance(&launch.launcher, "left_cam_inst")
            .arguments
            .contains_key("relay")
    );
    assert_eq!(
        instance(&launch.launcher, "right_cam_inst").arguments["relay"],
        AnyType::Bool(true)
    );
    // Under the copied option the guard stays legal when a second copy
    // axis's option defines the same id: those copies never select it. Each
    // copy of the option reads its own selection.
    let launch = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: { wrist: {
                deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] },
                              { relay: "usb" }],
                components: [{ name: "relay", options: { usb: {}, net: {} } }],
                adjustments: [{ target: "cam_inst", when: { relay: "net" }, set_arguments: { relay: true } }],
            } } },
            { name: "robot", cardinality: "zero_or_more", options: { sim: {
                deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }]
            } } }
        ],
        deployments: [
            { cameras: "wrist", instances: [{ instance_id: "left", with: { relay: "net" } },
                                            { instance_id: "right" }] },
            { robot: "sim", instances: [{ instance_id: "alpha" }] },
        ]
    }"#,
    )
    .launch(&[], &[])
    .unwrap();
    assert_eq!(
        instance(&launch.launcher, "left_cam_inst").arguments["relay"],
        AnyType::Bool(true)
    );
    for id in ["right_cam_inst", "alpha_cam_inst"] {
        assert!(
            !instance(&launch.launcher, id)
                .arguments
                .contains_key("relay"),
            "{id} selected no relay"
        );
    }

    let error = load_error(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", options: { openarm: {
                deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] },
                              { commander: "web" }],
                components: [{ name: "commander", options: { web: {}, xr: {} } }],
                adjustments: [{ target: "cam_inst", when: { commander: "xr" }, set_arguments: { relay: true } }],
            } } },
            { name: "cameras", cardinality: "zero_or_more", options: { wrist: {
                deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }]
            } } }
        ],
        deployments: [{ robot: "openarm" }]
    }"#,
    );
    assert_matches!(&error, CompositionError::CopyAdjustmentReadsOptionAxis { target, origin, copy_axis, axis }
            if target == "cam_inst" && origin == "fleet.json5, option `robot.openarm`"
                && copy_axis == "cameras" && axis == "commander",
        "{error}"
    );
}

/// An entry that speaks about a copy axis writes an instance its copies or
/// the stack define: a target only another axis's copies define is refused
/// where it is written.
#[test]
fn an_adjustment_naming_a_copy_axis_targets_what_its_copies_define() {
    let error = load_error(&two_copy_axes("", "").replace(
        "constraints: [],",
        r#"constraints: [], adjustments: [{ target: "cam_inst", when: { robot: "sim" }, set_arguments: { filmed: true } }],"#,
    ));
    assert_matches!(&error, CompositionError::CopyAdjustmentTargetUndefined(refused)
            if refused.target == "cam_inst" && refused.origin == "fleet.json5, top-level `adjustments`"
                && refused.copy_axis == "robot" && refused.in_reach.starts_with("target one of `"),
        "{error}"
    );
}

/// An entry runs in the copies of the option it sits under, or of the
/// options its guard names, so a target those options do not define is a
/// dead reference, even where another option of the axis defines it.
#[test]
fn a_copy_entry_targeting_a_sibling_options_instance_is_refused() {
    let launcher = |under_sim: &str, top_level: &str| {
        format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                {{ name: "robot", cardinality: "zero_or_more", options: {{
                    sim: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }}],
                           {under_sim} }},
                    real: {{ deployments: [
                        {{ source: {{ name: "arm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }},
                        {{ source: {{ name: "cam", tag: "v1" }}, instances: [{{ instance_id: "cam_inst" }}] }},
                    ] }} }} }},
            ],
            deployments: [{{ robot: "sim", instances: [{{ instance_id: "alpha" }}] }}],
            {top_level}
        }}"#
        )
    };
    // Under the option, a sibling's instance is out of reach outright; from
    // the top level, the guard names the copies that never define it.
    let error = load_error(&launcher(
        r#"adjustments: [{ target: "cam_inst", set_arguments: { rendered: true } }]"#,
        "",
    ));
    assert_matches!(&error, CompositionError::TargetDefinedNowhere { target, in_reach, .. }
            if target == "cam_inst" && in_reach == "target one of `arm_inst`",
        "{error}"
    );
    let error = load_error(&launcher(
        "",
        r#"adjustments: [{ target: "cam_inst", when: { robot: "sim" }, set_arguments: { rendered: true } }],"#,
    ));
    assert_matches!(&error, CompositionError::CopyAdjustmentTargetUndefined(refused)
            if refused.target == "cam_inst" && refused.copy_axis == "robot" && refused.named == "`sim`"
                && refused.in_reach == "target one of `arm_inst`"
                && refused.defining == ", or guard it `when: { robot: \"real\" }`",
        "{error}"
    );
    // Naming the option that defines it, the same entry runs there.
    load(&launcher(
        "",
        r#"adjustments: [{ target: "cam_inst", when: { robot: ["sim", "real"] }, set_arguments: { rendered: true } }],"#,
    ));
}

/// With nothing in the entry's reach, the guard advice stands alone.
#[test]
fn a_copy_entrys_guard_advice_stands_alone_when_nothing_is_in_reach() {
    let error = load_error(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_more", options: {
                sim: {},
                real: { deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }] } } },
        ],
        deployments: [{ robot: "sim", instances: [{ instance_id: "alpha" }] }],
        adjustments: [{ target: "cam_inst", when: { robot: "sim" }, set_arguments: { rendered: true } }],
    }"#,
    );
    assert_matches!(&error, CompositionError::CopyAdjustmentTargetUndefined(refused)
            if refused.in_reach == "no instance runs beside it to target"
                && refused.defining == "; guard it `when: { robot: \"real\" }`",
        "{error}"
    );
}

/// An entry under a copy option is offered the ids in its reach: the
/// stack's and its own option's, never a sibling option's or another copy
/// axis's.
#[test]
fn a_copy_entrys_dead_reference_names_only_the_ids_in_reach() {
    let error = load_error(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_more", options: { sim: {
                deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
                adjustments: [{ target: "ghost_inst", set_arguments: { x: 1 } }] } } },
            { name: "cameras", cardinality: "zero_or_more", options: { wrist: {
                deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }] } } },
        ],
        deployments: [{ source: { name: "engine", tag: "v1" }, instances: [{ instance_id: "engine_inst" }] }],
    }"#,
    );
    assert_matches!(&error, CompositionError::TargetDefinedNowhere { in_reach, .. }
            if in_reach == "target one of `arm_inst`, `engine_inst`",
        "{error}"
    );
}

/// An entry under a stack option writing an id a copy option also defines
/// is told to keep its own option's condition when it moves; one writing
/// an instance its own option defines is that option's write, whichever
/// other options define the id.
#[test]
fn an_ambiguous_entry_keeps_its_options_condition_and_an_own_write_is_not_ambiguous() {
    let launcher = |recorder_deploys_cam: bool| {
        let recorder = if recorder_deploys_cam {
            r#"[{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }]"#
        } else {
            r#"[{ source: { name: "rec", tag: "v1" }, instances: [{ instance_id: "rec_inst" }] }]"#
        };
        format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                {{ name: "simulation", cardinality: "zero_or_one", options: {{ isaac: {{
                    deployments: [{{ source: {{ name: "cam", tag: "v1" }}, instances: [{{ instance_id: "cam_inst" }}] }}] }} }} }},
                {{ name: "recorder", cardinality: "zero_or_one", options: {{ lerobot: {{
                    deployments: {recorder},
                    adjustments: [{{ target: "cam_inst", set_arguments: {{ rendered: true }} }}] }} }} }},
                {{ name: "cameras", cardinality: "zero_or_more", options: {{ wrist: {{
                    deployments: [{{ source: {{ name: "cam", tag: "v1" }}, instances: [{{ instance_id: "cam_inst" }}] }}] }} }} }},
            ],
            deployments: [],
        }}"#
        )
    };
    let message = load_error(&launcher(false)).to_string();
    assert!(
        message.contains("write it under option `simulation.isaac` for the stack's instance, guarded `when: { recorder: \"lerobot\" }` as option `recorder.lerobot` guards it now, or guard it `when: { cameras: \"wrist\" }` for each copy's"),
        "{message}"
    );
    let launch = load(&launcher(true))
        .launch(&words(&["lerobot"]), &[])
        .unwrap();
    let cam = instance(&launch.launcher, "cam_inst");
    assert_eq!(cam.arguments.get("rendered"), Some(&AnyType::Bool(true)));
}

/// A skipped write to an instance the copy's option can define reads under
/// the copy's name, running or not, and only a write to a stack instance
/// is attributed to the copy.
#[test]
fn a_copys_skipped_writes_read_under_its_name() {
    let launch = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "robot", cardinality: "zero_or_more", options: { sim: {
            deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
            components: [{ name: "recorder", cardinality: "zero_or_one", provides: ["recorder_inst"],
                options: { on: { deployments: [{ source: { name: "rec", tag: "v1" }, instances: [{ instance_id: "recorder_inst" }] }] } } }],
            adjustments: [{ target: "recorder_inst", set_arguments: { fps: 15 } }],
        } } }],
        deployments: [{ robot: "sim", instances: [{ instance_id: "alpha" }] }]
    }"#,
    )
    .launch(&[], &[])
    .unwrap();
    let lines = launch.report.render_lines();
    // The copy's own id names the instance, and the copy names itself: the
    // entry is the launcher's, and this copy is where it did not run.
    let skipped = "  alpha_recorder_inst: target is not in this selection  \
                   (fleet.json5, option `robot.sim`, copy `alpha`)";
    assert!(lines.iter().any(|line| line == skipped), "{lines:?}");
    // One copy names itself once, however many times the line is folded.
    assert!(
        !lines
            .iter()
            .any(|line| line.contains("copy `alpha`, copy `alpha`")),
        "{lines:?}"
    );
}

/// A copy's own entry already names the copy, so a skip it reports names it
/// once.
#[test]
fn a_copys_own_entry_names_the_copy_once() {
    let launch = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "robot", cardinality: "zero_or_more", options: { sim: {
            deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
            components: [{ name: "recorder", cardinality: "zero_or_one", provides: ["recorder_inst"],
                options: { on: { deployments: [{ source: { name: "rec", tag: "v1" },
                                                 instances: [{ instance_id: "recorder_inst" }] }] } } }],
        } } }],
        deployments: [{ robot: "sim", instances: [
            { instance_id: "alpha",
              adjustments: [{ target: "recorder_inst", when: { recorder: "on" }, set_arguments: { fps: 15 } }] },
        ] }]
    }"#,
    )
    .launch(&[], &[])
    .unwrap();
    let lines = launch.report.render_lines();
    let skipped = "  alpha_recorder_inst: guard recorder=on is not met  \
                   (adjustments of copy `alpha`)";
    assert!(lines.iter().any(|line| line == skipped), "{lines:?}");
}

/// Inside a copy the option's entries run before the launcher's top-level
/// list, so the top-level entry wins the key both write.
#[test]
fn in_a_copy_the_options_entries_run_before_the_launchers_own() {
    let launch = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "robot", cardinality: "zero_or_more", options: { sim: {
            deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
            adjustments: [{ target: "arm_inst", set_arguments: { speed: 1 } }],
        } } }],
        adjustments: [{ target: "arm_inst", set_arguments: { speed: 2 } }],
        deployments: [{ robot: "sim", instances: [{ instance_id: "alpha" }] }]
    }"#,
    )
    .launch(&[], &[])
    .unwrap();
    assert_eq!(
        instance(&launch.launcher, "alpha_arm_inst").arguments["speed"],
        AnyType::Int(2)
    );
    let lines = launch.report.render_lines();
    let order: Vec<&str> = lines
        .iter()
        .filter(|line| line.contains("alpha_arm_inst.arguments.speed"))
        .map(|line| {
            if line.contains("option `robot.sim`") {
                "option"
            } else {
                "top-level"
            }
        })
        .collect();
    assert_eq!(order, ["option", "top-level"], "{lines:?}");
}

/// A launcher's option adjustment reaches the copy a launch-time join
/// starts, and the line it reports names that copy once.
#[test]
fn an_options_adjustment_reaches_a_launch_time_join() {
    let launch = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "robot", cardinality: "zero_or_more", options: { sim: {
            deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
            adjustments: [
                { target: "arm_inst", set_arguments: { speed: 2 } },
                { target: "engine_inst", add_links: { robots: ["arm_inst"] } },
            ],
        } } }],
        deployments: [
            { source: { name: "engine", tag: "v1" },
              instances: [{ instance_id: "engine_inst", links: { robots: [] } }] },
        ]
    }"#,
    )
    .launch(&[], &[launch_join("sim", "bravo")])
    .unwrap();
    assert_eq!(
        instance(&launch.launcher, "bravo_arm_inst").arguments["speed"],
        AnyType::Int(2)
    );
    let lines = launch.report.render_lines();
    // The write onto the stack's engine names the copy behind it, once.
    let written = "  engine_inst.links.robots: + bravo_arm_inst  \
                   (fleet.json5, option `robot.sim`, copy `bravo`)";
    assert!(lines.iter().any(|line| line == written), "{lines:?}");
}

/// An option's adjustment targets what runs beside it: its own option's
/// instances and the other axes'; an id only a sibling option of the same
/// axis defines is a dead reference.
#[test]
fn an_options_adjustment_cannot_target_a_sibling_options_instance() {
    let error = load_error(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "simulation", options: {
            mujoco: { deployments: [{ source: { name: "mujoco", tag: "v1" }, instances: [{ instance_id: "mujoco_inst" }] }] },
            waldo: { deployments: [{ source: { name: "waldo", tag: "v1" }, instances: [{ instance_id: "waldo_inst" }] }],
                     adjustments: [{ target: "mujoco_inst", set_arguments: { world: "openarm" } }] }
        } }],
        deployments: [{ simulation: "waldo" }]
    }"#,
    );
    assert_matches!(&error, CompositionError::TargetDefinedNowhere { target, origin, in_reach }
            if target == "mujoco_inst" && origin == "fleet.json5, option `simulation.waldo`"
                && in_reach == "target one of `waldo_inst`",
        "{error}"
    );
}

/// The stack judges an entry by what runs beside it: a target a sibling
/// option and a copy option both define belongs to the copies, and the
/// stack says so.
#[test]
fn a_target_a_sibling_option_shares_with_a_copy_option_runs_in_the_copies() {
    let launch = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", options: {
                mujoco: { deployments: [{ source: { name: "mujoco", tag: "v1" }, instances: [{ instance_id: "sim_inst" }] }],
                          adjustments: [{ target: "cam_inst", set_arguments: { rendered: true } }] },
                isaac: { deployments: [{ source: { name: "isaac", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }] }
            } },
            { name: "cameras", cardinality: "zero_or_more", options: { wrist: {
                deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }]
            } } }
        ],
        deployments: [{ simulation: "mujoco" }, { cameras: "wrist", instances: [{ instance_id: "left" }] }]
    }"#,
    )
    .launch(&[], &[])
    .unwrap();
    assert_eq!(
        instance(&launch.launcher, "left_cam_inst").arguments["rendered"],
        AnyType::Bool(true)
    );
    let skipped = "  cam_inst: axis cameras runs as copies; the adjustment runs in each copy  \
                   (fleet.json5, option `simulation.mujoco`)";
    let lines = launch.report.render_lines();
    assert!(lines.iter().any(|line| line == skipped), "{lines:?}");
}

/// A target two copy axes' options define runs in the copies of both, and
/// the stack says so once per axis.
#[test]
fn a_target_two_copy_axes_define_runs_in_the_copies_of_both() {
    let launch = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: { wrist: {
                deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }]
            } } },
            { name: "robot", cardinality: "zero_or_more", options: { sim: {
                deployments: [{ source: { name: "cam", tag: "v1" }, instances: [{ instance_id: "cam_inst" }] }]
            } } }
        ],
        adjustments: [{ target: "cam_inst", set_arguments: { rendered: true } }],
        deployments: [
            { cameras: "wrist", instances: [{ instance_id: "left" }] },
            { robot: "sim", instances: [{ instance_id: "alpha" }] }
        ]
    }"#,
    )
    .launch(&[], &[])
    .unwrap();
    for id in ["left_cam_inst", "alpha_cam_inst"] {
        assert_eq!(
            instance(&launch.launcher, id).arguments["rendered"],
            AnyType::Bool(true)
        );
    }
    let lines = launch.report.render_lines();
    for axis in ["cameras", "robot"] {
        let skipped = format!(
            "  cam_inst: axis {axis} runs as copies; the adjustment runs in each copy  \
             (fleet.json5, top-level `adjustments`)"
        );
        assert!(lines.contains(&skipped), "{lines:?}");
    }
}

/// An unguarded write to an id a stack option and a copy option both
/// define is refused naming both, and a stack option's own guarded write to
/// its instance loads.
#[test]
fn a_target_a_stack_option_and_a_copy_option_both_define_is_refused() {
    let document = |top_level: &str, isaac_adjustments: &str| {
        format!(
            r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "simulation", options: {{
                mujoco: {{ deployments: [{{ source: {{ name: "mujoco", tag: "v1" }}, instances: [{{ instance_id: "sim_inst" }}] }}] }},
                isaac: {{ deployments: [{{ source: {{ name: "isaac", tag: "v1" }}, instances: [{{ instance_id: "cam_inst" }}] }},
                                       {{ viewer: "web" }}],
                         components: [{{ name: "viewer", options: {{ web: {{}}, none: {{}} }} }}],
                         {isaac_adjustments} }}
            }} }},
            {{ name: "cameras", cardinality: "zero_or_more", options: {{ wrist: {{
                deployments: [{{ source: {{ name: "cam", tag: "v1" }}, instances: [{{ instance_id: "cam_inst" }}] }}]
            }} }} }}
        ],
        {top_level}
        deployments: [{{ simulation: "mujoco" }}, {{ cameras: "wrist", instances: [] }}]
    }}"#
        )
    };
    let error = load_error(&document(
        r#"adjustments: [{ target: "cam_inst", set_arguments: { rendered: true } }],"#,
        "",
    ));
    assert_matches!(&error, CompositionError::AdjustmentTargetAmbiguous(ambiguous)
            if ambiguous.target == "cam_inst" && ambiguous.stack == "simulation.isaac"
                && ambiguous.copy_axis == "cameras" && ambiguous.copy_option == "wrist",
        "{error}"
    );
    let message = error.to_string();
    assert!(
        message.contains("write it under option `simulation.isaac`")
            && message.contains("when: { cameras: \"wrist\" }"),
        "{message}"
    );
    let launch = load(&document(
        "",
        r#"adjustments: [{ target: "cam_inst", when: { viewer: "web" }, set_arguments: { streamed: true } }],"#,
    ))
    .launch(&words(&["isaac"]), &[])
    .unwrap();
    // The entry is the isaac option's own, guarded on that option's own axis,
    // so it writes the instance isaac deploys and no copy's.
    assert_eq!(
        instance(&launch.launcher, "cam_inst").arguments["streamed"],
        AnyType::Bool(true)
    );
}

#[test]
fn minted_ids_never_collide_with_the_stack_or_with_each_other() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "alpha_arm_inst" }] }],
        components: [{ name: "robot", cardinality: "zero_or_more", options: {
            real: { deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }] },
            wide: { deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "b_arm_inst" }] }] }
        } }]
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "real",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::PrefixedIdCollision { id, .. } if id == "alpha_arm_inst",
        "{error}"
    );
    // `a` + `b_arm_inst` and `a_b` + `arm_inst` both mint `a_b_arm_inst`.
    let one = join(&prepared, "wide", "a", &launch.selection, &launch.launcher).unwrap();
    let error = join(&prepared, "real", "a_b", &launch.selection, &one).unwrap_err();
    assert_matches!(&error, CompositionError::PrefixedIdCollision { copy, id }
            if copy == "a_b" && id == "a_b_arm_inst",
        "{error}"
    );
    assert_eq!(ids(&launch.launcher), ["alpha_arm_inst"]);
}

#[test]
fn a_copy_cannot_place_itself() {
    let document = |copies: &str| {
        format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            core_nodes: ["cloud"],
            components: [{{ name: "robot", cardinality: "zero_or_more", options: {{
                real: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [
                    {{ instance_id: "arm_inst", core_node: "cloud" }}
                ] }}] }}
            }} }}],
            deployments: [{copies}]
        }}"#
        )
    };
    let prepared = load(&document(""));
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "real",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::CopyInstancePlaced { copy, instance, core_node }
            if copy == "alpha" && instance == "arm_inst" && core_node == "cloud",
        "{error}"
    );
    let error = join(
        &prepared,
        "real",
        "cloud",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::NameIsCoreNodeLink { name } if name == "cloud",
        "{error}"
    );
    let error = PeppyLauncherParser::from_content(&document(
        r#"{ robot: "real", instances: [{ instance_id: "cloud" }] }"#,
    ))
    .unwrap_err()
    .to_string();
    assert!(error.contains("--place cloud@CORE_NODE"), "{error}");
}

#[test]
fn fragment_files_are_snapshotted_at_launch() {
    let directory = tempfile::tempdir().unwrap();
    let file = write(
        &directory.path().join("arm.json5"),
        &fragment_file(
            r#"deployments: [{ source: { name: "arm", tag: "v1" },
                instances: [{ instance_id: "arm_inst" }] }]"#,
        ),
    );
    let parsed = PeppyLauncherParser::from_content(
        r#"{ peppy_schema: "launcher/v1", description: ["A test launcher."], components: [
            { name: "robot", cardinality: "zero_or_more", options: { real: "arm.json5" } }
        ] }"#,
    )
    .unwrap();
    let prepared = PreparedLauncher::load(&parsed, &directory.path().join("fleet.json5")).unwrap();
    let launch = prepared.launch(&[], &[]).unwrap();
    std::fs::remove_file(file).unwrap();
    let joined = join(
        &prepared,
        "real",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(ids(&joined), ["alpha_arm_inst"]);
}

#[test]
fn every_link_follows_the_prefix_and_a_join_grows_a_stack_set() {
    let document = |copies: &str| {
        format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{ source: {{ name: "observer", tag: "v1" }}, instances: [
                    {{ instance_id: "observer_inst", links: {{ robots: ["first"] }} }}
                ] }},
                {{ source: {{ name: "sensor", tag: "v1" }}, instances: [{{ instance_id: "first" }}] }},
                {copies}
            ],
            components: [
                {{ name: "robot", cardinality: "zero_or_more", options: {{
                    real: {{ deployments: [
                        {{ source: {{ name: "arm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }}
                    ] }}
                }} }},
                {{ name: "cameras", cardinality: "zero_or_more", options: {{
                    wrist: {{ deployments: [
                        {{ source: {{ name: "uvc", tag: "v1" }}, instances: [{{ instance_id: "wrist" }}] }}
                    ], adjustments: [
                        {{ target: "observer_inst", add_links: {{ robots: ["wrist"] }} }}
                    ] }}
                }} }}
            ]
        }}"#
        )
    };
    let prepared = load(&document(
        r#"{ robot: "real", instances: [{ instance_id: "alpha" }] },
           { cameras: "wrist", instances: [{ instance_id: "eye" }] }"#,
    ));
    let launch = prepared.launch(&[], &[]).unwrap();
    assert_eq!(
        ids(&launch.launcher),
        ["observer_inst", "first", "alpha_arm_inst", "eye_wrist"]
    );
    // The stack-owned observer's link to the camera follows it under the prefix.
    assert_eq!(
        targets_of(&instance(&launch.launcher, "observer_inst").links["robots"]),
        &["first", "eye_wrist"]
    );
    assert_eq!(launch.copies()[1].selection.echo(), "cameras=wrist");
    // A later join adds its own camera to the running observer.
    let with_iris = join(
        &prepared,
        "wrist",
        "iris",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        targets_of(&instance(&with_iris, "observer_inst").links["robots"]),
        &["first", "eye_wrist", "iris_wrist"]
    );
    let joined = join(
        &prepared,
        "real",
        "bravo",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        ids(&joined),
        [
            "observer_inst",
            "first",
            "alpha_arm_inst",
            "bravo_arm_inst",
            "eye_wrist"
        ]
    );
}

/// Copies deployed together configure a stack node as one, and a copy that
/// arrives afterwards keeps to what already runs, whether `stack join` adds
/// it or `--join` names it at launch.
#[test]
fn copies_configure_stack_nodes_together_and_joined_copies_cannot_change_them() {
    let document = |copies: &str| {
        format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                {{ name: "simulation", provides: ["engine_inst"], options: {{
                    engine: {{ deployments: [{{ source: {{ name: "engine", tag: "v1" }}, instances: [
                        {{ instance_id: "engine_inst", arguments: {{ hardware: "v2" }} }}
                    ] }}] }}
                }} }},
                {{ name: "robot", cardinality: "zero_or_more", options: {{
                    v1: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [
                            {{ instance_id: "arm_inst", links: {{ engine: "engine_inst" }} }}
                        ] }}],
                        adjustments: [{{ target: "engine_inst", set_arguments: {{ hardware: "v1" }} }}] }},
                    v2: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [
                            {{ instance_id: "arm_inst", links: {{ engine: "engine_inst" }} }}
                        ] }}],
                        adjustments: [{{ target: "engine_inst", set_arguments: {{ hardware: "v2" }} }}] }}
                }} }}
            ],
            deployments: [{{ simulation: "engine" }}, {copies}]
        }}"#
        )
    };
    let prepared = load(&document(
        r#"{ robot: "v1", instances: [{ instance_id: "alpha" }] }"#,
    ));
    let launch = prepared.launch(&[], &[]).unwrap();
    let engine = instance(&launch.launcher, "engine_inst");
    assert_eq!(engine.arguments["hardware"], AnyType::String("v1".into()));
    assert_eq!(instance_ids(&launch.copies()[0]), [name("alpha_arm_inst")]);
    let snapshot = serde_json::to_value(&launch.launcher).unwrap();
    let error = join(
        &prepared,
        "v2",
        "bravo",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::JoinChangesExisting { instance, changes, .. }
            if instance == "engine_inst" && changes == "arguments.hardware: \"v1\" -> \"v2\"",
        "{error}"
    );
    assert_eq!(serde_json::to_value(&launch.launcher).unwrap(), snapshot);
    // `--join` at launch composes the copy onto the same plan, so the
    // operator reads the same refusal.
    let refusal = prepared
        .launch(&[], &[launch_join("v2", "bravo")])
        .unwrap_err();
    assert_eq!(refusal.to_string(), error.to_string());
    // The report of a join reads the value it replaced off the running
    // stack, where alpha already set the engine to v1.
    let joined = join_with(
        &prepared,
        "v1",
        "bravo",
        &[],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    let hardware = joined
        .report
        .applied
        .iter()
        .find(|entry| entry.target == "engine_inst")
        .unwrap();
    assert_matches!(&hardware.change, AppliedChange::Argument { old: Some(AnyType::String(old)), .. }
            if old == "v1",
        "{:?}",
        hardware.change
    );

    // Two copies deployed together must agree on the engine.
    let mixed = load(&document(
        r#"{ robot: "v1", instances: [{ instance_id: "alpha" }] },
           { robot: "v2", instances: [{ instance_id: "bravo" }] }"#,
    ));
    let error = mixed.launch(&[], &[]).unwrap_err();
    assert_matches!(&error, CompositionError::CopiesConflict { first, second, target, .. }
            if first == "alpha" && second == "bravo" && target == "engine_inst.arguments.hardware",
        "{error}"
    );
    let agreed = load(&document(
        r#"{ robot: "v1", instances: [{ instance_id: "alpha" }, { instance_id: "bravo" }] }"#,
    ));
    assert_eq!(ids(&agreed.launch(&[], &[]).unwrap().launcher).len(), 3);
}

#[test]
fn joins_preserve_stack_fragments_additive_adjustments() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        deployments: [
            { source: { name: "observer", tag: "v1" }, instances: [
                { instance_id: "observer_inst", links: { sources: ["first"] } }
            ] },
            { source: { name: "sensor", tag: "v1" }, instances: [
                { instance_id: "first" }, { instance_id: "second" }
            ] },
            { robot: "real", instances: [{ instance_id: "alpha" }] }
        ],
        components: [
            { name: "simulation", cardinality: "zero_or_one", options: {
                engine: { adjustments: [
                    { target: "observer_inst", add_links: { sources: ["second"] } }
                ] }
            } },
            { name: "robot", cardinality: "zero_or_more", options: {
                real: { deployments: [
                    { source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }
                ] }
            } }
        ]
    }"#,
    );
    let initial = prepared.launch(&words(&["engine"]), &[]).unwrap();
    let joined = join(
        &prepared,
        "real",
        "bravo",
        &initial.selection,
        &initial.launcher,
    )
    .unwrap();
    assert_eq!(
        targets_of(&instance(&joined, "observer_inst").links["sources"]),
        &["first", "second"]
    );
}

#[test]
fn the_repository_check_composes_every_launch_and_every_join() {
    let document = |engine_links: &str| {
        format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                {{ name: "simulation", cardinality: "zero_or_one", options: {{
                    engine: {{ deployments: [
                        {{ source: {{ name: "engine", tag: "v1" }}, instances: [
                            {{ instance_id: "engine_inst"{engine_links} }}
                        ] }}
                    ] }}
                }} }},
                {{ name: "robot", cardinality: "zero_or_more", options: {{
                    real: {{
                        deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [
                            {{ instance_id: "arm_inst" }}
                        ] }}],
                        adjustments: [{{ target: "engine_inst", unset_links: ["obsolete"] }}]
                    }}
                }} }}
            ]
        }}"#
        )
    };
    // A copy repairs the engine's dangling link at launch; the stack alone
    // cannot, and the check reports it.
    let problems = composition_problems(&document(r#", links: { obsolete: "missing_inst" }"#));
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("missing_inst")),
        "{problems:?}"
    );
    let problems = composition_problems(&document(""));
    assert!(problems.is_empty(), "{problems:?}");

    // An entry listing no copy is proved as the launch that names one, the
    // copy running under the option's name: the entry's `with` selects an
    // option whose fragment dangles a link.
    let problems = composition_problems(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "robot", cardinality: "zero_or_more", options: { real: {
            deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
            components: [{ name: "commander", cardinality: "zero_or_one", options: {
                web: { deployments: [{ source: { name: "commander", tag: "v1" }, instances: [
                    { instance_id: "commander_inst", links: { arm: "missing_inst" } }
                ] }] },
            } }],
        } } }],
        deployments: [{ robot: "real", with: { commander: "web" } }],
    }"#,
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("`real_commander_inst`")
                && problem.contains("missing_inst")),
        "{problems:?}"
    );
}

/// A simulation whose `arm` slot holds `slot` (a vacancy for the launch
/// without a robot, or a bound target), and a `sim` robot option whose
/// adjustment unsets that slot; the robot's `arm_inst` takes `arm_links`,
/// which pair it into the slot or leave it unpaired.
fn simulation_with_arm_slot_document(slot: &str, arm_links: &str) -> String {
    format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "simulation", provides: ["simulation_inst"], options: {{
                mujoco: {{ deployments: [
                    {{ source: {{ name: "mujoco", tag: "v1" }}, instances: [
                        {{ instance_id: "simulation_inst", links: {{ arm: {slot} }} }}
                    ] }}
                ] }}
            }} }},
            {{ name: "robot", cardinality: "zero_or_more", options: {{
                sim: {{
                    deployments: [
                        {{ source: {{ name: "sim_arm", tag: "v1" }}, instances: [
                            {{ instance_id: "arm_inst"{arm_links} }}
                        ] }}
                    ],
                    adjustments: [{{ target: "simulation_inst", unset_links: ["arm"] }}],
                }}
            }} }}
        ],
        deployments: [{{ simulation: "mujoco" }}]
    }}"#
    )
}

const PAIRS_INTO_ARM: &str = r#", links: { engine: "simulation_inst/arm" }"#;

/// The simulation's `arm` slot left vacant for the launch without a robot.
const VACANT_ARM_SLOT: &str = r#"{ vacant: "a simulated robot pairs here" }"#;

fn simulation_with_arm_slot(slot: &str) -> PreparedLauncher {
    load(&simulation_with_arm_slot_document(slot, PAIRS_INTO_ARM))
}

/// A copy releases a vacancy from the instance that pairs into it: one that
/// pairs nothing into the slot is refused at join, and the repository check
/// reports the option.
#[test]
fn a_join_cannot_release_a_vacancy_it_pairs_nothing_into() {
    let document = simulation_with_arm_slot_document(VACANT_ARM_SLOT, "");
    let prepared = load(&document);
    let launch = prepared.launch(&[], &[]).unwrap();
    let err = join(
        &prepared,
        "sim",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .expect_err("nothing pairs into the slot");
    assert_matches!(&err, CompositionError::CopyReleasesUnpairedVacancy { instance, slot, .. }
            if instance == "simulation_inst" && slot == "arm",
        "got: {err}"
    );
    let problems = composition_problems(&document);
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("copy of sim")
                && problem.contains("pairs nothing into it")),
        "{problems:?}"
    );
}

/// A copy the file lists releases a vacancy as a joined copy does: one
/// that pairs nothing into the slot is refused at launch.
#[test]
fn a_listed_copy_cannot_release_a_vacancy_it_pairs_nothing_into() {
    let document = simulation_with_arm_slot_document(VACANT_ARM_SLOT, "").replace(
        r#"deployments: [{ simulation: "mujoco" }]"#,
        r#"deployments: [
            { simulation: "mujoco" },
            { robot: "sim", instances: [{ instance_id: "alpha" }] },
        ]"#,
    );
    let err = load(&document)
        .launch(&[], &[])
        .expect_err("nothing pairs into the slot");
    assert_matches!(&err, CompositionError::CopyReleasesUnpairedVacancy { name, instance, slot }
            if name == "alpha" && instance == "simulation_inst" && slot == "arm",
        "got: {err}"
    );
}

/// The simulation's vacant `arm` slot beside two robot options that
/// release it, `sim`, whose arm pairs into the slot, and `unwired_sim`,
/// whose arm pairs into nothing, with the option entries `entries` after
/// the simulation's.
fn simulation_with_wired_and_unwired_robots(entries: &str) -> String {
    simulation_with_arm_slot_document(VACANT_ARM_SLOT, PAIRS_INTO_ARM)
        .replace(
            "sim: {",
            r#"unwired_sim: {
                deployments: [{ source: { name: "sim_arm", tag: "v1" },
                                instances: [{ instance_id: "arm_inst" }] }],
                adjustments: [{ target: "simulation_inst", unset_links: ["arm"] }],
            },
            sim: {"#,
        )
        .replace(
            r#"deployments: [{ simulation: "mujoco" }]"#,
            &format!(r#"deployments: [{{ simulation: "mujoco" }}{entries}]"#),
        )
}

/// A wired copy `alpha` and an unwired copy `bravo`, in both orders.
const BOTH_ORDERS: [[(&str, &str); 2]; 2] = [
    [("sim", "alpha"), ("unwired_sim", "bravo")],
    [("unwired_sim", "bravo"), ("sim", "alpha")],
];

/// Each copy the file lists that releases a vacancy pairs into it, whatever
/// the copies before it released: the unwired copy is refused after the
/// wired one as it is before it.
#[test]
fn each_listed_copy_that_releases_a_vacancy_pairs_into_it() {
    for order in BOTH_ORDERS {
        let entries: String = order
            .iter()
            .map(|(option, copy)| {
                format!(r#", {{ robot: "{option}", instances: [{{ instance_id: "{copy}" }}] }}"#)
            })
            .collect();
        let err = load(&simulation_with_wired_and_unwired_robots(&entries))
            .launch(&[], &[])
            .expect_err("the unwired copy pairs nothing into the slot");
        assert_matches!(&err, CompositionError::CopyReleasesUnpairedVacancy { name, .. }
                if name == "bravo",
            "{order:?}: {err}"
        );
    }
}

/// Each joined copy that releases a vacancy pairs into it, whatever the
/// joins before it released: the unwired copy is refused after the wired
/// one as it is before it.
#[test]
fn each_joined_copy_that_releases_a_vacancy_pairs_into_it() {
    for order in BOTH_ORDERS {
        let prepared = load(&simulation_with_wired_and_unwired_robots(""));
        let launch = prepared.launch(&[], &[]).unwrap();
        let err = order
            .iter()
            .try_fold(launch.launcher, |running, (option, copy)| {
                join(&prepared, option, copy, &launch.selection, &running)
            })
            .expect_err("the unwired copy pairs nothing into the slot");
        assert_matches!(&err, CompositionError::CopyReleasesUnpairedVacancy { name, .. }
                if name == "bravo",
            "{order:?}: {err}"
        );
    }
}

#[test]
fn a_join_may_pair_into_a_slot_the_stack_declares_vacant() {
    let prepared = simulation_with_arm_slot(VACANT_ARM_SLOT);
    let launch = prepared.launch(&[], &[]).unwrap();
    assert!(
        instance(&launch.launcher, "simulation_inst")
            .links
            .contains_key("arm")
    );

    let joined = join(
        &prepared,
        "sim",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert!(
        !instance(&joined, "simulation_inst")
            .links
            .contains_key("arm"),
        "the vacancy is released once a copy pairs into the slot"
    );
    assert_eq!(
        instance(&joined, "alpha_arm_inst").links["engine"],
        LinkValue::Bound(Selection::Scalar(target("simulation_inst/arm")))
    );
    // With the vacancy gone, the next copy over the same stack writes
    // nothing to the simulation, and its report says nothing of it.
    let next = join_with(
        &prepared,
        "sim",
        "bravo",
        &[],
        &[],
        &launch.selection,
        &joined,
    )
    .unwrap();
    assert!(
        next.report
            .applied
            .iter()
            .all(|entry| entry.target != "simulation_inst"),
        "{:?}",
        next.report.applied
    );
}

/// The copy that released a vacancy hands it back when it goes: the stack
/// the removal leaves is the stack the launch brought up, so the slot
/// carries the reason it stands empty and pairing validation covers it.
#[test]
fn removing_a_copy_puts_back_the_vacancy_it_released() {
    let prepared = simulation_with_arm_slot(VACANT_ARM_SLOT);
    let launch = prepared.launch(&[], &[]).unwrap();
    let bare = instance(&launch.launcher, "simulation_inst").links["arm"].clone();
    let joined = join_with(
        &prepared,
        "sim",
        "alpha",
        &[],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert!(
        !instance(&joined.launcher, "simulation_inst")
            .links
            .contains_key("arm")
    );

    let remaining = prepared
        .remove(&joined.launcher, &joined.copy, &launch.selection, &[])
        .unwrap();
    assert_eq!(instance(&remaining, "simulation_inst").links["arm"], bare);
    assert_eq!(ids(&remaining), ids(&launch.launcher));
}

/// A stack instance that watches the simulation by name, the way a scene
/// commander does, is not a robot pairing into its limbs: removing the copy
/// that released the vacancy still hands it back.
#[test]
fn a_watcher_naming_the_instance_does_not_hold_the_vacancy_open() {
    let document = simulation_with_arm_slot_document(VACANT_ARM_SLOT, PAIRS_INTO_ARM).replace(
        r#"deployments: [{ simulation: "mujoco" }]"#,
        r#"deployments: [
            { simulation: "mujoco" },
            { source: { name: "scene", tag: "v1" }, instances: [
                { instance_id: "scene_inst", links: { simulation: "simulation_inst" } }
            ] }
        ]"#,
    );
    let prepared = load(&document);
    let launch = prepared.launch(&[], &[]).unwrap();
    let bare = instance(&launch.launcher, "simulation_inst").links["arm"].clone();
    let joined = join_with(
        &prepared,
        "sim",
        "alpha",
        &[],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    let remaining = prepared
        .remove(&joined.launcher, &joined.copy, &launch.selection, &[])
        .unwrap();
    assert_eq!(
        instance(&remaining, "simulation_inst").links["arm"],
        bare,
        "the scene commander names the instance, not the slot a robot pairs into"
    );
}

/// A slot another copy still pairs into keeps its pair: the vacancy goes
/// back only where nothing is left to cover the slot.
#[test]
fn removing_a_copy_leaves_a_slot_another_copy_pairs_into() {
    let prepared = simulation_with_arm_slot(VACANT_ARM_SLOT);
    let launch = prepared.launch(&[], &[]).unwrap();
    let alpha = join_with(
        &prepared,
        "sim",
        "alpha",
        &[],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    let bravo = join_with(
        &prepared,
        "sim",
        "bravo",
        &[],
        &[],
        &launch.selection,
        &alpha.launcher,
    )
    .unwrap();
    let remaining = prepared
        .remove(
            &bravo.launcher,
            &bravo.copy,
            &launch.selection,
            std::slice::from_ref(&alpha.copy),
        )
        .unwrap();
    assert!(
        !instance(&remaining, "simulation_inst")
            .links
            .contains_key("arm"),
        "`alpha` still pairs into the slot"
    );
}

#[test]
fn a_join_cannot_drop_a_slot_the_stack_binds() {
    let prepared = simulation_with_arm_slot(r#""simulation_inst""#);
    let launch = prepared.launch(&[], &[]).unwrap();
    let err = join(
        &prepared,
        "sim",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .expect_err("a bound slot is what runs");
    assert_matches!(&err, CompositionError::JoinChangesExisting { instance, changes, .. }
            if instance == "simulation_inst" && changes.contains("links.arm"),
        "got: {err}"
    );
}

/// Two copies write different fields of one stack instance: each field
/// has one writer, so they agree.
#[test]
fn copies_writing_different_fields_of_one_stack_instance_agree() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", options: { engine: { deployments: [
                { source: { name: "engine", tag: "v1" }, instances: [
                    { instance_id: "engine_inst", arguments: { hardware: "v2" } }
                ] }
            ] } } },
            { name: "robot", cardinality: "zero_or_more", options: {
                v1: { deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
                      adjustments: [{ target: "engine_inst", set_arguments: { hardware: "v1" } }] },
                tuner: { deployments: [{ source: { name: "tuner", tag: "v1" }, instances: [{ instance_id: "tuner_inst" }] }],
                         adjustments: [{ target: "engine_inst", set_arguments: { rate: 10 } }] }
            } }
        ],
        deployments: [
            { simulation: "engine" },
            { robot: "v1", instances: [{ instance_id: "alpha" }] },
            { robot: "tuner", instances: [{ instance_id: "bravo" }] }
        ]
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let engine = instance(&launch.launcher, "engine_inst");
    assert_eq!(engine.arguments["hardware"], AnyType::String("v1".into()));
    assert_eq!(engine.arguments["rate"], AnyType::Int(10));

    // A join writes only its own fields against what runs.
    let joined = join(
        &prepared,
        "tuner",
        "charlie",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        instance(&joined, "engine_inst").arguments["hardware"],
        AnyType::String("v1".into())
    );
}

/// Every copy of an option that registers itself with a stack observer
/// appends its own minted id, at launch and at join; the appended set is the
/// union, in the order the copies came.
#[test]
fn copies_appending_to_one_stack_slot_union_at_launch_and_at_join() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: {
                wrist: { deployments: [{ source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "wrist" }] }],
                         adjustments: [{ target: "observer_inst", add_links: { robots: ["wrist"] } }] }
            } }
        ],
        deployments: [
            { source: { name: "observer", tag: "v1" }, instances: [
                { instance_id: "observer_inst", links: { robots: ["first"] } }
            ] },
            { source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "first" }] },
            { cameras: "wrist", instances: [{ instance_id: "eye" }, { instance_id: "iris" }] }
        ]
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    assert_eq!(
        instance(&launch.launcher, "observer_inst").links["robots"],
        LinkValue::Bound(Selection::Array(
            daemon_config::launcher::LinkTargets::new(vec![
                target("first"),
                target("eye_wrist"),
                target("iris_wrist"),
            ])
            .unwrap()
        ))
    );
    let joined = join(
        &prepared,
        "wrist",
        "lens",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        targets_of(&instance(&joined, "observer_inst").links["robots"]),
        &["first", "eye_wrist", "iris_wrist", "lens_wrist"]
    );
}

/// A launcher constraint naming a copy axis speaks for each copy of it;
/// the stack launches whether or not a copy runs.
#[test]
fn a_launcher_constraint_naming_a_copy_axis_speaks_for_its_copies() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", cardinality: "zero_or_one", options: { engine: { deployments: [
                { source: { name: "engine", tag: "v1" }, instances: [{ instance_id: "engine_inst" }] }
            ] } } },
            { name: "robot", cardinality: "zero_or_more", options: {
                sim: { deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }] },
                real: { deployments: [{ source: { name: "can_arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }] }
            } }
        ],
        constraints: [
            { requires: [{ robot: "sim" }], reason: "this fleet simulates every robot" }
        ],
        deployments: []
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    join(
        &prepared,
        "sim",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    let error = join(
        &prepared,
        "real",
        "bravo",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("simulates every robot"),
        "{error}"
    );
}

/// An option's own axis cannot carry a launcher axis's name: its guards
/// would read the launcher's selection for their own.
#[test]
fn an_option_axis_cannot_shadow_a_launcher_axis() {
    let error = load_error(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", options: { engine: { deployments: [
                { source: { name: "engine", tag: "v1" }, instances: [{ instance_id: "engine_inst" }] }
            ] } } },
            { name: "robot", cardinality: "zero_or_more", options: {
                sim: { deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] },
                                     { simulation: "local" }],
                       components: [{ name: "simulation", options: { local: {} } }] }
            } }
        ],
        deployments: [{ simulation: "engine" }]
    }"#,
    );
    assert_matches!(&error, CompositionError::AxisInReachTwice { axis, first, .. }
            if axis == "simulation" && first == "the launcher",
        "{error}"
    );
}

/// The options of the axes that run as copies are distinct, since
/// `stack join OPTION:NAME` picks the axis by the option alone.
#[test]
fn copy_options_are_distinct_across_copy_axes() {
    let error = PeppyLauncherParser::from_content(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_more", options: { sim: {} } },
            { name: "cameras", cardinality: "zero_or_more", options: { sim: {} } }
        ],
        deployments: []
    }"#,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("`sim` is an option of both `robot` and `cameras`"),
        "{error}"
    );
}

/// A copy's name is its placement link, so a file copy named `self` or with
/// an overlong name is refused when the launcher is read, naming the copy.
#[test]
fn a_copy_name_is_held_to_a_core_node_name() {
    for name in ["self", &"x".repeat(64)] {
        let document = fleet_document(&format!(
            r#"{{ robot: "sim", instances: [{{ instance_id: "{name}" }}] }}"#
        ));
        let error = PeppyLauncherParser::from_content(&document).unwrap_err();
        assert!(
            error.to_string().contains("give the copy another name")
                || error
                    .to_string()
                    .contains("a copy's name is its placement link"),
            "{name}: {error}"
        );
    }
}

/// A copy's fragments define ids under the copy's name, so an id the stack
/// defines is refused by name.
#[test]
fn a_copy_cannot_reuse_an_id_the_stack_defines() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_more", options: {
                sim: { deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "engine_inst" }] }] }
            } }
        ],
        deployments: [
            { source: { name: "engine", tag: "v1" }, instances: [{ instance_id: "engine_inst" }] }
        ]
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "sim",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::CopyReusesStackId { option, id }
            if option == "sim" && id == "engine_inst",
        "{error}"
    );
}

/// A copy that reuses several stack ids is refused under the same id on
/// every run: the first of them by name.
#[test]
fn a_copy_reusing_several_stack_ids_names_the_first() {
    let instances = r#"[
        { instance_id: "a_inst" }, { instance_id: "b_inst" }, { instance_id: "c_inst" },
        { instance_id: "d_inst" }, { instance_id: "e_inst" }, { instance_id: "f_inst" },
        { instance_id: "g_inst" }, { instance_id: "h_inst" }
    ]"#;
    let prepared = load(&format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "robot", cardinality: "zero_or_more", options: {{
                sim: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: {instances} }}] }}
            }} }}
        ],
        deployments: [
            {{ source: {{ name: "engine", tag: "v1" }}, instances: {instances} }}
        ]
    }}"#
    ));
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "sim",
        "alpha",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::CopyReusesStackId { option, id }
            if option == "sim" && id == "a_inst",
        "{error}"
    );
}

/// A stack fragment file's own adjustment guarded on a copy axis can never
/// run.
#[test]
fn a_stack_fragment_cannot_guard_on_a_copy_axis() {
    let directory = tempfile::tempdir().unwrap();
    write(
        &directory.path().join("engine.json5"),
        &fragment_file(
            r#"deployments: [{ source: { name: "engine", tag: "v1" }, instances: [{ instance_id: "engine_inst" }] }],
               adjustments: [{ target: "engine_inst", when: { robot: "sim" }, set_arguments: { fast: true } }]"#,
        ),
    );
    let parsed = PeppyLauncherParser::from_content(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", options: { engine: "engine.json5" } },
            { name: "robot", cardinality: "zero_or_more", options: {
                sim: { deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }] }
            } }
        ],
        deployments: [{ simulation: "engine" }]
    }"#,
    )
    .unwrap();
    let error = PreparedLauncher::load(&parsed, &directory.path().join("fleet.json5")).unwrap_err();
    assert_matches!(&error, CompositionError::GuardOnCopyAxis { target, axis, .. }
            if target == "engine_inst" && axis == "robot",
        "{error}"
    );
}

/// Removing a copy takes out the members it added to stack sets; a link a
/// copy set on a stack instance keeps it.
#[test]
fn removing_a_copy_takes_out_its_members_and_a_stack_link_keeps_it() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: {
                wrist: { deployments: [{ source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "wrist" }] }],
                         adjustments: [{ target: "observer_inst", add_links: { robots: ["wrist"] } }] }
            } },
            { name: "robot", cardinality: "zero_or_more", options: {
                sim: { deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
                       adjustments: [{ target: "recorder_inst", set_links: { arm: "arm_inst" } }] }
            } }
        ],
        deployments: [
            { source: { name: "observer", tag: "v1" }, instances: [{ instance_id: "observer_inst" }] },
            { source: { name: "recorder", tag: "v1" }, instances: [{ instance_id: "recorder_inst" }] },
            { cameras: "wrist", instances: [{ instance_id: "eye" }] },
            { robot: "sim", instances: [{ instance_id: "alpha" }] }
        ]
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let record_of = |copy_name: &str| {
        launch
            .copies()
            .iter()
            .find(|record| record.name == copy_name)
            .unwrap()
    };
    let without_eye = prepared
        .remove(&launch.launcher, record_of("eye"), &launch.selection, &[])
        .unwrap();
    assert_eq!(
        ids(&without_eye),
        ["observer_inst", "recorder_inst", "alpha_arm_inst"]
    );
    assert!(targets_of(&instance(&without_eye, "observer_inst").links["robots"]).is_empty());
    let error = prepared
        .remove(&launch.launcher, record_of("alpha"), &launch.selection, &[])
        .unwrap_err();
    assert_matches!(&error, CompositionError::CopyStillLinked { copy, links }
            if copy == "alpha" && links == "recorder_inst.arm -> alpha_arm_inst",
        "{error}"
    );
}

fn load_error(document: &str) -> CompositionError {
    let parsed = PeppyLauncherParser::from_content(document).unwrap();
    PreparedLauncher::load(&parsed, Path::new("fleet.json5")).unwrap_err()
}

/// The problems the repository check reports for `document`, read as the
/// launcher at `fleet.json5`.
fn composition_problems(document: &str) -> Vec<String> {
    let parsed = PeppyLauncherParser::from_content(document).unwrap();
    daemon_config::launcher::check_composition(&parsed, Path::new("fleet.json5"))
}

/// A launcher whose copies of `robot` may run beside copies of `cameras`,
/// with `extra` written into the `sim` robot option and `constraints`
/// into the launcher's `constraints` list.
fn two_copy_axes(extra: &str, constraints: &str) -> String {
    format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "simulation", cardinality: "zero_or_one", options: {{ engine: {{ deployments: [
                {{ source: {{ name: "engine", tag: "v1" }}, instances: [{{ instance_id: "engine_inst" }}] }}
            ] }} }} }},
            {{ name: "robot", cardinality: "zero_or_more", options: {{ sim: {{
                deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }}],
                {extra}
            }} }} }},
            {{ name: "cameras", cardinality: "zero_or_more", options: {{ wrist: {{
                deployments: [{{ source: {{ name: "cam", tag: "v1" }}, instances: [{{ instance_id: "cam_inst" }}] }}],
            }} }} }},
        ],
        constraints: [{constraints}],
        deployments: [],
    }}"#
    )
}

/// One fragment file named by two options is one document to the check:
/// a constraint it carries is live when either option runs.
#[test]
fn a_fragment_file_shared_by_two_options_is_one_document_to_the_check() {
    let directory = tempfile::tempdir().unwrap();
    write(
        &directory.path().join("fragments/shared.json5"),
        &fragment_file(
            r#"deployments: [{ source: { name: "arm", tag: "v1" },
                instances: [{ instance_id: "arm_inst" }] }],
            constraints: [{ requires: [{ simulation: "engine" }],
                reason: "the arm is simulated" }]"#,
        ),
    );
    let launcher = write(
        &directory.path().join("fleet.json5"),
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                { name: "simulation", cardinality: "zero_or_one", options: { engine: { deployments: [
                    { source: { name: "engine", tag: "v1" }, instances: [{ instance_id: "engine_inst" }] }
                ] } } },
                { name: "robot", cardinality: "one", options: {
                    a: "fragments/shared.json5", b: "fragments/shared.json5",
                } },
            ],
            constraints: [{ when: { robot: "b" }, requires: [{ simulation: "engine" }], reason: "b is simulated" }],
            deployments: [{ robot: "a" }],
        }"#,
    );
    let parsed = PeppyLauncherParser::from_path(&launcher).unwrap();
    let problems = daemon_config::launcher::check_composition(&parsed, &launcher);
    assert!(
        problems
            .iter()
            .all(|problem| !problem.contains("refuses no selection")),
        "{problems:?}"
    );
}

/// A constraint or guard is refused where it names an axis its unit never
/// fills: a copy axis from a stack option's fragment, another copy axis
/// from a copy's own option entry, two copy axes from the launcher.
#[test]
fn a_fragment_names_no_copy_axis_its_unit_cannot_fill() {
    let error = load_error(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", cardinality: "zero_or_one", options: { engine: {
                deployments: [{ source: { name: "engine", tag: "v1" }, instances: [{ instance_id: "engine_inst" }] }],
                constraints: [{ requires: [{ robot: "sim" }], reason: "the engine simulates a robot" }],
            } } },
            { name: "robot", cardinality: "zero_or_more", options: { sim: {} } },
        ],
        deployments: [],
    }"#,
    );
    assert_matches!(&error, CompositionError::ConstraintOnCopyAxis { origin, axis }
            if origin == "inline option `simulation.engine`" && axis == "robot",
        "{error}"
    );
    let error = load_error(&two_copy_axes(
        r#"constraints: [{ forbids: [{ cameras: "wrist" }], reason: "no cameras on a simulated arm" }],"#,
        "",
    ));
    assert_matches!(&error, CompositionError::ConstraintOnCopyAxis { origin, axis }
            if origin == "inline option `robot.sim`" && axis == "cameras",
        "{error}"
    );
    let error = load_error(&two_copy_axes(
        r#"adjustments: [{ target: "arm_inst", when: { cameras: "wrist" }, set_arguments: { filmed: true } }],"#,
        "",
    ));
    assert_matches!(&error, CompositionError::AdjustmentSpansCopyAxes { target, axes, .. }
            if target == "arm_inst" && axes.contains("`cameras`") && axes.contains("`robot`"),
        "{error}"
    );
    let error = load_error(&two_copy_axes(
        "",
        r#"{ when: { robot: "sim" }, requires: [{ cameras: "wrist" }], reason: "a simulated arm is filmed" }"#,
    ));
    assert_matches!(&error, CompositionError::ConstraintSpansCopyAxes { position: 1, axes }
            if axes.contains("`cameras`") && axes.contains("`robot`"),
        "{error}"
    );
    let error = load_error(&two_copy_axes("", "").replace(
        "constraints: [],",
        r#"constraints: [], adjustments: [{ target: "arm_inst", when: { robot: "sim", cameras: "wrist" }, set_arguments: { filmed: true } }],"#,
    ));
    assert_matches!(&error, CompositionError::AdjustmentSpansCopyAxes { target, axes, .. }
            if target == "arm_inst" && axes.contains("`cameras`") && axes.contains("`robot`"),
        "{error}"
    );
}

/// A copy is placed by its name, so its fragments declare no core node
/// links.
#[test]
fn a_copy_fragment_declares_no_core_node_links() {
    let error = load_error(&two_copy_axes(r#"core_nodes: ["edge"],"#, ""));
    assert_matches!(&error, CompositionError::CopyFragmentCoreNodes { origin, axis }
            if origin == "inline option `robot.sim`" && axis == "robot",
        "{error}"
    );
}

/// A copy the file deploys overrides only instances of the options it
/// selects; the refusal lists those.
#[test]
fn a_file_copy_overrides_only_the_instances_it_selects() {
    let error = load_error(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_more", options: { real: {
                deployments: [
                    { source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] },
                    { commander: "web" },
                ],
                components: [{ name: "commander", options: {
                    web: { deployments: [{ source: { name: "web", tag: "v1" }, instances: [{ instance_id: "web_inst" }] }] },
                    xr: { deployments: [{ source: { name: "xr", tag: "v1" }, instances: [{ instance_id: "xr_inst" }] }] },
                } }],
            } } },
        ],
        deployments: [{ robot: "real", instances: [
            { instance_id: "alpha", with: { commander: "web" }, arguments: { xr_inst: { port: 1 } } }
        ] }],
    }"#,
    );
    assert_matches!(&error, CompositionError::ArgumentTargetAbsent { copy, target, available }
            if copy == "alpha" && target == "xr_inst" && available == "`arm_inst`, `web_inst`",
        "{error}"
    );
}

/// A launch word naming a copy axis with an unknown option is told the
/// axis runs as copies and shown its options; a join word naming nothing
/// the copied option declares is shown the option's own axes.
#[test]
fn copy_selection_refusals_name_the_copied_option() {
    let prepared = fleet("");
    let error = prepared.launch(&words(&["robot=nope"]), &[]).unwrap_err();
    assert_matches!(&error, CompositionError::RepeatableAxisUnknownOption { word, axis, menu }
            if word.to_string() == "robot=nope" && axis == "robot" && menu.contains("real"),
        "{error}"
    );
    assert!(
        error.to_string().contains("peppy stack join OPTION:NAME"),
        "{error}"
    );
    let error = join_onto_launch(&prepared, "real", "alpha", &["nope"], &[]).unwrap_err();
    assert_matches!(&error, CompositionError::UnknownCopySelection { word, option, menu }
            if word.to_string() == "nope" && option == "real" && menu.contains("commander"),
        "{error}"
    );
}

/// The stack unit runs only the launcher adjustments it can apply: one
/// targeting an id only copies define is reported skipped, naming the axis
/// whose copies run it, while a copy option's own adjustments belong to its
/// copies and are not skips. A write a copy makes to a stack instance is
/// reported under the copy's name.
#[test]
fn the_report_files_copy_writes_and_copy_only_adjustments_under_the_copy() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", cardinality: "one", options: { engine: { deployments: [
                { source: { name: "engine", tag: "v1" }, instances: [{ instance_id: "engine_inst", arguments: { hardware: "v2" } }] }
            ] } } },
            { name: "robot", cardinality: "zero_or_more", options: { v1: {
                deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst", arguments: { speed: 1 } }] }],
                adjustments: [{ target: "engine_inst", set_arguments: { hardware: "v1" } }],
            } } },
        ],
        adjustments: [{ target: "arm_inst", set_arguments: { speed: 9 } }],
        deployments: [
            { simulation: "engine" },
            { robot: "v1", instances: [{ instance_id: "alpha" }] },
        ],
    }"#,
    );
    let launched = prepared.launch(&[], &[]).unwrap();
    let report = &launched.report;
    assert_matches!(
            report.skipped.as_slice(),
            [SkippedAdjustment { target, reason: SkipReason::RunsInCopies(axis), origin }]
                if target == "arm_inst" && axis == "robot" && origin == "fleet.json5, top-level `adjustments`",
        "{:?}",
        report.skipped
    );
    let speed = report
        .applied
        .iter()
        .find(|entry| entry.target == "alpha_arm_inst")
        .expect("the copy runs the launcher's adjustment");
    assert_eq!(speed.change.field(), "arguments.speed");
    let hardware = report
        .applied
        .iter()
        .find(|entry| entry.target == "engine_inst")
        .expect("the copy writes the engine's hardware");
    assert!(
        hardware.origin.ends_with(", copy `alpha`"),
        "{}",
        hardware.origin
    );
}

/// A copy pairs into a vacant stack slot from its own instance; a copy
/// fragment binding the slot from the stack side is told the spelling.
#[test]
fn binding_a_vacant_slot_from_the_stack_side_is_refused_with_the_spelling() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "simulation", cardinality: "one", options: { engine: { deployments: [
                { source: { name: "engine", tag: "v1" }, instances: [
                    { instance_id: "engine_inst", links: { arm: { vacant: "a simulated arm pairs here" } } }
                ] }
            ] } } },
            { name: "robot", cardinality: "zero_or_more", options: { sim: {
                deployments: [{ source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] }],
                adjustments: [{ target: "engine_inst", set_links: { arm: "arm_inst" } }],
            } } },
        ],
        deployments: [{ simulation: "engine" }],
    }"#,
    );
    let launched = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "sim",
        "alpha",
        &launched.selection,
        &launched.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::JoinChangesExisting { changes, .. }
            if changes.contains("links.arm is vacant; pair into it from the copy's own instance"),
        "{error}"
    );
}

/// An option entry's own `with` and `arguments` apply to every copy it
/// lists; a copy's own values win per axis and per argument. An entry
/// carrying them without copies is refused.
#[test]
fn an_option_entry_shares_its_settings_with_the_copies_it_lists() {
    let prepared = fleet(
        r#"{ robot: "real", with: { commander: "xr" }, arguments: { arm_inst: { speed: 0.75 } },
            instances: [
              { instance_id: "alpha" },
              { instance_id: "bravo", with: { commander: "web" }, arguments: { arm_inst: { speed: 0.9 } } },
            ] }"#,
    );
    let launched = prepared.launch(&[], &[]).unwrap();
    assert_eq!(
        launched
            .copies()
            .iter()
            .map(|copy| copy.selection.echo())
            .collect::<Vec<_>>(),
        ["robot=real  commander=xr", "robot=real  commander=web"]
    );
    assert_eq!(
        instance(&launched.launcher, "alpha_arm_inst").arguments["speed"],
        AnyType::Float(0.75)
    );
    assert_eq!(
        instance(&launched.launcher, "bravo_arm_inst").arguments["speed"],
        AnyType::Float(0.9)
    );
    assert_eq!(
        ids(&launched.launcher)
            .iter()
            .filter(|id| id.ends_with("commander_inst"))
            .count(),
        2
    );
    assert!(
        instance(&launched.launcher, "alpha_commander_inst")
            .links
            .contains_key("arm")
    );

    // An entry listing no copy is the option's settings alone: a bare launch
    // starts no copy of it.
    let unlisted = PeppyLauncherParser::from_content(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "robot", cardinality: "zero_or_more", options: { real: {} } }],
        deployments: [{ robot: "real", with: { commander: "xr" } }],
    }"#,
    )
    .unwrap();
    assert!(unlisted.option_deployments[0].instances.is_empty());
}

/// A robot whose option carries two axes of its own, the way the OpenArm
/// does: a commander the fragment deploys as the browser panel, and a
/// camera rig that is off unless selected. The rig needs a consumer and
/// the MCP commander needs the rig.
fn rigged_fleet_document(deployments: &str) -> String {
    format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "robot", cardinality: "zero_or_more", options: {{
                arm: {{
                    deployments: [
                        {{ source: {{ name: "arm", tag: "v1" }}, instances: [
                            {{ instance_id: "arm_inst", arguments: {{ speed: 0.25, torque: 1 }} }}
                        ] }},
                        {{ commander: "web" }},
                    ],
                    components: [
                        {{ name: "commander", provides: ["commander_inst"], options: {{
                            web: {{ deployments: [
                                {{ source: {{ name: "panel", tag: "v1" }}, instances: [
                                    {{ instance_id: "commander_inst", arguments: {{ port: 8765 }},
                                      links: {{ arm: "arm_inst" }} }}
                                ] }}
                            ] }},
                            mcp: {{ deployments: [
                                {{ source: {{ name: "mcp", tag: "v1" }}, instances: [
                                    {{ instance_id: "commander_inst", arguments: {{ port: 8900 }},
                                      links: {{ arm: "arm_inst", camera: "camera_inst" }} }}
                                ] }}
                            ] }},
                            xr: {{ deployments: [
                                {{ source: {{ name: "headset", tag: "v1" }}, instances: [
                                    {{ instance_id: "commander_inst", arguments: {{ port: 4444 }},
                                      links: {{ arm: "arm_inst" }} }}
                                ] }}
                            ] }},
                        }} }},
                        {{ name: "rig", cardinality: "zero_or_one", options: {{
                            cameras: {{ deployments: [
                                {{ source: {{ name: "camera", tag: "v1" }}, instances: [
                                    {{ instance_id: "camera_inst" }}
                                ] }}
                            ] }},
                        }} }},
                    ],
                    constraints: [
                        {{ when: {{ rig: "cameras" }}, requires: [{{ commander: ["mcp", "xr"] }}],
                          reason: "the cameras need a consumer" }},
                        {{ when: {{ commander: "mcp" }}, requires: [{{ rig: "cameras" }}],
                          reason: "the MCP commander serves the cameras" }},
                    ],
                }},
                cart: {{
                    deployments: [
                        {{ source: {{ name: "cart", tag: "v1" }}, instances: [
                            {{ instance_id: "cart_inst" }}
                        ] }},
                    ],
                }},
            }} }}
        ],
        deployments: [{deployments}]
    }}"#
    )
}

/// The rigged fleet whose file states its robots once, on the option's
/// entry: the MCP commander and the rig, a port and a speed.
const MCP_ROBOTS: &str = r#"{ robot: "arm",
    with: { commander: "mcp", rig: "cameras" },
    arguments: { commander_inst: { port: 9000 }, arm_inst: { speed: 0.75 } },
    adjustments: [{ target: "arm_inst", set_arguments: { torque: 3 } }],
    instances: [{ instance_id: "alpha" }] }"#;

/// A join under `join_words` and `arguments` onto the launch of `prepared`.
fn join_onto_launch(
    prepared: &PreparedLauncher,
    option: &str,
    copy: &str,
    join_words: &[&str],
    arguments: &[&str],
) -> Result<ComposedJoin, CompositionError> {
    let launch = prepared.launch(&[], &[]).unwrap();
    join_with(
        prepared,
        option,
        copy,
        join_words,
        arguments,
        &launch.selection,
        &launch.launcher,
    )
}

/// The `with`, `arguments` and `adjustments` of an option's entry reach the
/// copies a join adds as they reach the copies the entry lists.
#[test]
fn a_join_with_no_words_takes_the_entrys_settings() {
    let prepared = load(&rigged_fleet_document(MCP_ROBOTS));
    let joined = join_onto_launch(&prepared, "arm", "bravo", &[], &[]).unwrap();
    assert_eq!(
        joined.copy.selection.echo(),
        "robot=arm  commander=mcp  rig=cameras"
    );
    assert_eq!(
        instance_ids(&joined.copy),
        [
            name("bravo_arm_inst"),
            name("bravo_commander_inst"),
            name("bravo_camera_inst")
        ]
    );
    let commander = instance(&joined.launcher, "bravo_commander_inst");
    assert_eq!(commander.arguments["port"], AnyType::Int(9000));
    let arm = instance(&joined.launcher, "bravo_arm_inst");
    assert_eq!(arm.arguments["speed"], AnyType::Float(0.75));
    assert_eq!(arm.arguments["torque"], AnyType::Int(3));
    let origins: Vec<&str> = joined
        .report
        .applied
        .iter()
        .filter(|entry| entry.target == "bravo_arm_inst")
        .map(|entry| entry.origin.as_str())
        .collect();
    assert_eq!(
        origins,
        ["adjustments of `robot: arm`", "arguments of copy `bravo`"]
    );
    // The joined copy is the listed one under another name.
    let alpha = instance(&joined.launcher, "alpha_commander_inst");
    assert_eq!(alpha.arguments, commander.arguments);
}

/// A `--with` word wins on its own axis and leaves the entry's other axes
/// selected, so the constraints judge the join as they judge the launch
/// word `alpha.<option>`.
#[test]
fn a_join_word_overrides_one_axis_and_keeps_the_entrys_others() {
    let prepared = load(&rigged_fleet_document(MCP_ROBOTS));
    let joined = join_onto_launch(&prepared, "arm", "bravo", &["xr"], &[]).unwrap();
    assert_eq!(
        joined.copy.selection.echo(),
        "robot=arm  commander=xr  rig=cameras"
    );
    assert!(
        instance_ids(&joined.copy).contains(&name("bravo_camera_inst")),
        "the entry's rig stays selected: {:?}",
        instance_ids(&joined.copy)
    );

    // The browser panel consumes no camera, and the entry's rig stays on.
    let refused = join_onto_launch(&prepared, "arm", "bravo", &["web"], &[])
        .unwrap_err()
        .to_string();
    assert!(refused.contains("the cameras need a consumer"), "{refused}");
    let at_launch = prepared
        .launch(&words(&["alpha.web"]), &[])
        .unwrap_err()
        .to_string();
    assert!(
        at_launch.contains("the cameras need a consumer"),
        "{at_launch}"
    );
}

/// `--set-arguments` wins per argument over the entry's `arguments`, the
/// entry's other arguments standing. Overriding an entry's value once is
/// not a duplicate; naming one argument twice on the command line is.
#[test]
fn set_arguments_override_the_entrys_arguments_per_argument() {
    let prepared = load(&rigged_fleet_document(MCP_ROBOTS));
    let joined = join_onto_launch(
        &prepared,
        "arm",
        "bravo",
        &[],
        &["commander_inst.port=8910"],
    )
    .unwrap();
    assert_eq!(
        instance(&joined.launcher, "bravo_commander_inst").arguments["port"],
        AnyType::Int(8910)
    );
    assert_eq!(
        instance(&joined.launcher, "bravo_arm_inst").arguments["speed"],
        AnyType::Float(0.75),
        "the entry's other arguments stand"
    );
    assert_eq!(
        instance(&joined.launcher, "alpha_commander_inst").arguments["port"],
        AnyType::Int(9000),
        "the listed copy keeps the entry's port"
    );

    let error = join_onto_launch(
        &prepared,
        "arm",
        "bravo",
        &[],
        &["commander_inst.port=8910", "commander_inst.port=8911"],
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::DuplicateArgumentOverride { target, argument }
            if target == "commander_inst" && argument == "port",
        "{error}"
    );
}

/// An entry that carries no settings, and an option the file deploys no
/// entry for, join as the fragment deploys them.
#[test]
fn a_join_takes_nothing_from_an_entry_without_settings_or_of_another_option() {
    let plain = load(&rigged_fleet_document(
        r#"{ robot: "arm", instances: [{ instance_id: "alpha" }] }"#,
    ));
    let joined = join_onto_launch(&plain, "arm", "bravo", &[], &[]).unwrap();
    assert_eq!(
        joined.copy.selection.echo(),
        "robot=arm  commander=web (from file)  rig=(off)"
    );
    assert_eq!(
        instance(&joined.launcher, "bravo_commander_inst").arguments["port"],
        AnyType::Int(8765)
    );
    assert!(
        joined
            .report
            .applied
            .iter()
            .all(|entry| !entry.target.starts_with("bravo_")),
        "nothing writes to the joined copy: {:?}",
        joined.report.applied
    );
    // The same join under a launcher that lists no copy at all.
    let bare = load(&rigged_fleet_document(""));
    let onto_bare = join_onto_launch(&bare, "arm", "bravo", &[], &[]).unwrap();
    assert_eq!(onto_bare.copy.selection, joined.copy.selection);
    assert_eq!(
        serde_json::to_value(instance(&onto_bare.launcher, "bravo_commander_inst")).unwrap(),
        serde_json::to_value(instance(&joined.launcher, "bravo_commander_inst")).unwrap()
    );

    // The arm's entry says nothing of the cart.
    let prepared = load(&rigged_fleet_document(MCP_ROBOTS));
    let cart = join_onto_launch(&prepared, "cart", "charlie", &[], &[]).unwrap();
    assert_eq!(cart.copy.selection.echo(), "robot=cart");
    assert_eq!(instance_ids(&cart.copy), [name("charlie_cart_inst")]);
}

/// Removing a copy the file deploys and joining it again under its name
/// brings back the copy the file deployed.
#[test]
fn removing_a_file_copy_and_joining_it_again_reproduces_it() {
    let prepared = load(&rigged_fleet_document(MCP_ROBOTS));
    let launch = prepared.launch(&[], &[]).unwrap();
    let alpha = &launch.copies()[0];
    let without = prepared
        .remove(&launch.launcher, alpha, &launch.selection, &[])
        .unwrap();
    assert!(ids(&without).is_empty(), "{:?}", ids(&without));
    let rejoined = join_with(
        &prepared,
        "arm",
        "alpha",
        &[],
        &[],
        &launch.selection,
        &without,
    )
    .unwrap();
    assert_eq!(rejoined.copy.selection, alpha.selection);
    assert_eq!(instance_ids(&rejoined.copy), instance_ids(alpha));
    assert_eq!(
        serde_json::to_value(&rejoined.launcher).unwrap(),
        serde_json::to_value(&launch.launcher).unwrap()
    );
}

/// One entry speaks for every copy of its option, so an option is deployed
/// by one entry.
#[test]
fn an_option_is_deployed_by_one_entry() {
    let error = PeppyLauncherParser::from_content(&rigged_fleet_document(
        r#"{ robot: "arm", with: { commander: "xr" }, instances: [{ instance_id: "alpha" }] },
           { robot: "arm", instances: [{ instance_id: "bravo" }] }"#,
    ))
    .unwrap_err()
    .to_string();
    assert!(
        error.contains(r#"deploys `robot: "arm"` twice"#) && error.contains("one entry"),
        "{error}"
    );
    // Two options of one axis are two entries.
    load(&rigged_fleet_document(
        r#"{ robot: "arm", instances: [{ instance_id: "alpha" }] },
           { robot: "cart", instances: [{ instance_id: "bravo" }] }"#,
    ));
}

/// The repository check composes each join under the entry's settings: a
/// selection the entry's `with` rules out for every copy is not a join to
/// compose, and an entry argument a joinable selection cannot take is a
/// problem.
#[test]
fn the_repository_check_joins_under_the_entrys_settings() {
    let check = |deployments: &str| composition_problems(&rigged_fleet_document(deployments));
    // `commander=web  rig=(off)` is legal on its own, and under this entry
    // no copy runs with the rig off.
    let problems = check(
        r#"{ robot: "arm", with: { commander: "mcp", rig: "cameras" },
            instances: [{ instance_id: "alpha" }] }"#,
    );
    assert!(problems.is_empty(), "{problems:?}");

    let problems = check(
        r#"{ robot: "arm", with: { commander: "mcp", rig: "cameras" },
            arguments: { camera_inst: { exposure: 2 } },
            instances: [{ instance_id: "alpha" }] }"#,
    );
    assert!(problems.is_empty(), "{problems:?}");

    // With the rig left to the join, the entry's camera argument has no
    // instance to land on when a join leaves the rig off.
    let problems = check(
        r#"{ robot: "arm", arguments: { camera_inst: { exposure: 2 } },
            instances: [{ instance_id: "alpha", with: { commander: "xr", rig: "cameras" } }] }"#,
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("camera_inst") && problem.contains("rig=(off)")),
        "{problems:?}"
    );
}

/// An entry's and a copy's own `adjustments` write to the copy's instances
/// after the launcher's adjustments and before its `arguments`, guarded by
/// the copy's selection; a target no option of the copy defines is refused.
#[test]
fn copy_adjustments_run_after_the_launchers_and_before_the_copys_arguments() {
    let prepared = fleet(
        r#"{ robot: "sim",
            adjustments: [{ target: "arm_inst", set_arguments: { speed: 0.6 } }],
            arguments: { arm_inst: { torque: 3 } },
            instances: [
              { instance_id: "alpha" },
              { instance_id: "bravo",
                adjustments: [
                  { target: "commander_inst", when: { commander: "xr" }, set_arguments: { https_port: 4444 } },
                  { target: "arm_inst", set_arguments: { speed: 0.7 } },
                ],
                arguments: { arm_inst: { speed: 0.8 } } },
            ] }"#,
    );
    let launched = prepared.launch(&words(&["engine"]), &[]).unwrap();
    // The entry's argument survives beside the copy's own key.
    assert_eq!(
        instance(&launched.launcher, "bravo_arm_inst").arguments["torque"],
        AnyType::Int(3)
    );
    // The launcher's guarded adjustment sets 0.5, the entry's 0.6 on top.
    assert_eq!(
        instance(&launched.launcher, "alpha_arm_inst").arguments["speed"],
        AnyType::Float(0.6)
    );
    // The copy's adjustment sets 0.7, its `arguments` 0.8 last.
    assert_eq!(
        instance(&launched.launcher, "bravo_arm_inst").arguments["speed"],
        AnyType::Float(0.8)
    );
    assert!(
        !instance(&launched.launcher, "bravo_commander_inst")
            .arguments
            .contains_key("https_port"),
        "the guard on the copy's commander does not hold for the web commander"
    );
    let skipped: Vec<_> = launched
        .report
        .skipped
        .iter()
        .map(|entry| (entry.target.as_str(), entry.origin.as_str()))
        .collect();
    assert!(
        skipped.contains(&("bravo_commander_inst", "adjustments of copy `bravo`")),
        "{skipped:?}"
    );
    let origins = |target: &str| -> Vec<String> {
        launched
            .report
            .applied
            .iter()
            .filter(|entry| entry.target == target)
            .map(|entry| entry.origin.clone())
            .collect()
    };
    assert_eq!(
        origins("alpha_arm_inst"),
        [
            "fleet.json5, top-level `adjustments`",
            "adjustments of `robot: sim`",
            "arguments of copy `alpha`",
        ]
    );
    assert_eq!(
        origins("bravo_arm_inst"),
        [
            "fleet.json5, top-level `adjustments`",
            "adjustments of `robot: sim`",
            "adjustments of copy `bravo`",
            "arguments of copy `bravo`",
            "arguments of copy `bravo`",
        ]
    );

    let error = load_error(&fleet_document(
        r#"{ robot: "sim", instances: [
            { instance_id: "alpha", adjustments: [{ target: "nowhere_inst", set_arguments: { x: 1 } }] },
        ] }"#,
    ));
    assert_matches!(&error, CompositionError::CopyAdjustmentTarget { target, origin, .. }
            if target == "nowhere_inst" && origin == "adjustments of copy `alpha`",
        "{error}"
    );
}

/// A launch word `NAME.axis=option` or `NAME.option` selects one file
/// copy's own axis for that launch, over the file's `with`; a word naming
/// a copy the file does not deploy is refused with the file's copies.
#[test]
fn a_launch_word_selects_a_file_copys_own_axis() {
    let prepared = fleet(
        r#"{ robot: "real", instances: [
            { instance_id: "alpha", with: { commander: "web" } },
            { instance_id: "bravo" },
        ] }"#,
    );
    let launched = prepared.launch(&words(&["alpha.xr"]), &[]).unwrap();
    assert_eq!(
        launched
            .copies()
            .iter()
            .map(|copy| copy.selection.echo())
            .collect::<Vec<_>>(),
        [
            "robot=real  commander=xr",
            "robot=real  commander=web (from file)"
        ]
    );
    let launched = prepared
        .launch(&words(&["bravo.commander=xr", "engine"]), &[])
        .unwrap();
    assert_eq!(
        launched
            .copies()
            .iter()
            .map(|copy| copy.selection.echo())
            .collect::<Vec<_>>(),
        ["robot=real  commander=web", "robot=real  commander=xr"]
    );
    assert!(ids(&launched.launcher).contains(&"engine_inst".to_owned()));

    let error = prepared.launch(&words(&["charlie.xr"]), &[]).unwrap_err();
    assert_matches!(&error, CompositionError::ScopedSelectionUnknownCopy { word, copy, copies }
            if word.to_string() == "charlie.xr" && copy == "charlie"
                && copies.starts_with("the launch starts `alpha`, `bravo`"),
        "{error}"
    );
    let error = prepared.launch(&words(&["alpha.nope"]), &[]).unwrap_err();
    assert_matches!(&error, CompositionError::UnknownCopySelection { word, option, .. }
            if word.to_string() == "alpha.nope" && option == "real",
        "{error}"
    );
}

/// A file copy may leave a `one` axis of its option for a launch word: the
/// file loads, the check composes the copy with each option the word may
/// name, the bare launch names the word to type, and the word fills the
/// axis. A join into the same option is told its own form.
#[test]
fn a_file_copy_may_leave_an_axis_for_a_launch_word() {
    let document = |alpha: &str| {
        format!(
            r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{{ name: "robot", cardinality: "zero_or_more", options: {{ real: {{
            deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }}],
            components: [{{ name: "commander", options: {{
                web: {{ deployments: [{{ source: {{ name: "commander", tag: "v1" }}, instances: [{{ instance_id: "commander_inst" }}] }}] }},
                xr: {{ deployments: [{{ source: {{ name: "headset", tag: "v1" }}, instances: [{{ instance_id: "headset_inst" }}] }}] }},
            }} }}],
        }} }} }}],
        deployments: [{{ robot: "real", instances: [{{ instance_id: "alpha"{alpha} }}] }}],
    }}"#
        )
    };
    let prepared = load(&document(""));
    let error = prepared.launch(&[], &[]).unwrap_err();
    assert_matches!(&error, CompositionError::UnresolvedCopyAxis(unresolved)
            if unresolved.copy == "alpha" && unresolved.axis == "commander",
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("--with alpha.commander=<option>"),
        "{error}"
    );
    let launched = prepared
        .launch(&words(&["alpha.commander=web"]), &[])
        .unwrap();
    assert_eq!(
        launched.copies()[0].selection.echo(),
        "robot=real  commander=web"
    );
    let error = join_with(
        &prepared,
        "real",
        "bravo",
        &[],
        &[],
        &launched.selection,
        &launched.launcher,
    )
    .unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("`--with <option>` on `peppy stack join`") && !text.contains("stack launch"),
        "{text}"
    );
    let problems = composition_problems(&document(""));
    assert!(problems.is_empty(), "{problems:?}");

    // An override of an instance only one option defines is reported for
    // the other option the launch word may name.
    let problems = composition_problems(&document(r", arguments: { headset_inst: { fov: 1 } }"));
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("commander=web") && problem.contains("headset_inst")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .all(|problem| !problem.contains("commander=xr")),
        "{problems:?}"
    );
}

/// A file copy may leave several `one` axes for launch words, and the
/// repository check judges it on every combination the words can fill,
/// each under a label that names the options of that combination.
#[test]
fn a_file_copy_may_leave_two_axes_for_launch_words() {
    let document = |alpha: &str| {
        format!(
            r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{{ name: "robot", cardinality: "zero_or_more", options: {{ real: {{
            deployments: [{{ source: {{ name: "arm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }}],
            components: [
                {{ name: "commander", options: {{
                    web: {{ deployments: [{{ source: {{ name: "commander", tag: "v1" }}, instances: [{{ instance_id: "commander_inst" }}] }}] }},
                    xr: {{ deployments: [{{ source: {{ name: "headset", tag: "v1" }}, instances: [{{ instance_id: "headset_inst" }}] }}] }},
                }} }},
                {{ name: "camera", options: {{
                    usb: {{ deployments: [{{ source: {{ name: "usb_camera", tag: "v1" }}, instances: [{{ instance_id: "camera_inst" }}] }}] }},
                    ip: {{ deployments: [{{ source: {{ name: "ip_camera", tag: "v1" }}, instances: [{{ instance_id: "camera_inst" }}] }}] }},
                }} }},
            ],
        }} }} }}],
        deployments: [{{ robot: "real", instances: [{{ instance_id: "alpha"{alpha} }}] }}],
    }}"#
        )
    };
    let launched = load(&document(""))
        .launch(&words(&["alpha.commander=web", "alpha.camera=usb"]), &[])
        .unwrap();
    assert_eq!(
        launched.copies()[0].selection.echo(),
        "robot=real  commander=web  camera=usb"
    );
    let problems = composition_problems(&document(""));
    assert!(problems.is_empty(), "{problems:?}");

    // An override of an instance only one commander defines is reported for
    // each camera the other commander runs beside.
    let problems = composition_problems(&document(r", arguments: { headset_inst: { fov: 1 } }"));
    for combination in [
        "(commander=web) (camera=usb)",
        "(commander=web) (camera=ip)",
    ] {
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains(combination) && problem.contains("headset_inst")),
            "{combination}: {problems:?}"
        );
    }
    assert!(
        problems
            .iter()
            .all(|problem| !problem.contains("commander=xr")),
        "{problems:?}"
    );
}

/// Refusals of copy adjustments and scoped words: conflicting words for one
/// copy, a guard on a copy axis, a stack instance as target, and settings on
/// a `one` axis entry.
#[test]
fn copy_adjustment_and_scoped_word_refusals_name_the_fix() {
    let prepared = fleet(r#"{ robot: "real", instances: [{ instance_id: "alpha" }] }"#);
    let error = prepared
        .launch(&words(&["alpha.xr", "alpha.commander=web"]), &[])
        .unwrap_err();
    assert_matches!(
        &error,
        CompositionError::ConflictingSelection { .. },
        "{error}"
    );

    let error = load_error(&fleet_document(
        r#"{ robot: "real", instances: [{ instance_id: "alpha",
            adjustments: [{ target: "arm_inst", when: { robot: "sim" }, set_arguments: { speed: 1 } }] }] }"#,
    ));
    assert_matches!(&error, CompositionError::CopyAdjustmentOnCopyAxis { origin, axis }
            if origin == "adjustments of copy `alpha`" && axis == "robot",
        "{error}"
    );
    let error = load_error(&fleet_document(
        r#"{ robot: "sim", adjustments: [{ target: "engine_inst", set_arguments: { hardware: "v1" } }],
            instances: [{ instance_id: "alpha" }] }"#,
    ));
    assert_matches!(&error, CompositionError::CopyAdjustmentTarget { origin, target, available }
            if origin == "adjustments of `robot: sim`" && target == "engine_inst"
                && available == "`arm_inst`, `commander_inst`",
        "{error}"
    );
    let error = load_error(&fleet_document(
        r#"{ robot: "real", instances: [{ instance_id: "alpha",
            adjustments: [{ target: "arm_inst", when: { nope: "x" }, set_arguments: { speed: 1 } }] }] }"#,
    ));
    assert_matches!(&error, CompositionError::AdjustmentGuard { detail }
            if detail.contains("adjustments of copy `alpha`"),
        "{error}"
    );

    let error = PeppyLauncherParser::from_content(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [{ name: "simulation", options: { engine: {} } }],
        deployments: [{ simulation: "engine", with: { x: "y" } }],
    }"#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("takes no `instances`, `with`, `arguments` or `adjustments`"),
        "{error}"
    );
}

/// A join adds only its own instances to a running set: naming an instance
/// the stack runs is refused, naming the set and the instance.
#[test]
fn a_join_cannot_add_a_stack_instance_to_a_running_set() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: {
                wrist: { deployments: [{ source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "wrist" }] }],
                         adjustments: [{ target: "observer_inst", add_links: { robots: ["first"] } }] }
            } }
        ],
        deployments: [
            { source: { name: "observer", tag: "v1" }, instances: [{ instance_id: "observer_inst" }] },
            { source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "first" }] }
        ]
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "wrist",
        "lens",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::JoinAddsStackMember { name, instance, slot, target }
            if name == "lens" && instance == "observer_inst" && slot == "robots" && target.to_string() == "first",
        "{error}"
    );
    assert_eq!(
        error.to_string(),
        "joining `lens` would add `first` to `observer_inst.links.robots`, and `first` is \
         neither one of `lens`'s instances nor an endpoint offered for `lens`; a join adds only its own. In the option's `add_links` name \
         an id the option's fragments deploy (the join mints it as `lens_<id>`), or list `lens` \
         under the option's `instances` in the launcher, then `peppy stack reset` and `peppy \
         stack launch`"
    );
}

/// A running set follows joins in the order they came, whether `stack join`
/// adds them one by one or `--join` names them at launch; removing a copy
/// takes out its member alone, leaving the member the launcher wrote; and a
/// copy rejoining under the same name is a member once, at the end.
#[test]
fn a_running_set_follows_joins_and_removals_and_a_rejoin_appears_once() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: {
                wrist: { deployments: [{ source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "wrist" }] }],
                         adjustments: [{ target: "observer_inst", add_links: { robots: ["wrist"] } }] }
            } }
        ],
        deployments: [
            { source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "eye" }] },
            { source: { name: "observer", tag: "v1" },
              instances: [{ instance_id: "observer_inst", links: { robots: ["eye"] } }] }
        ]
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let join_copy = |copy_name: &str, existing: &PeppyLauncher| {
        join_with(
            &prepared,
            "wrist",
            copy_name,
            &[],
            &[],
            &launch.selection,
            existing,
        )
        .unwrap()
    };
    let robots =
        |flat: &PeppyLauncher| targets_of(&instance(flat, "observer_inst").links["robots"]);
    let alpha = join_copy("alpha", &launch.launcher);
    let bravo = join_copy("bravo", &alpha.launcher);
    assert_eq!(
        robots(&bravo.launcher),
        ["eye", "alpha_wrist", "bravo_wrist"]
    );
    // Two copies named at launch reach the set in the order they were
    // typed, each composed onto what the one before it left.
    let both = prepared
        .launch(
            &[],
            &[launch_join("wrist", "alpha"), launch_join("wrist", "bravo")],
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&both.launcher).unwrap(),
        serde_json::to_value(&bravo.launcher).unwrap()
    );
    assert_eq!(
        bravo.copy.set_members,
        [SetMember {
            instance_id: Name::new("observer_inst").unwrap(),
            link_id: "robots".into(),
            target: target("bravo_wrist"),
        }]
    );
    let without_alpha = prepared
        .remove(
            &bravo.launcher,
            &alpha.copy,
            &launch.selection,
            std::slice::from_ref(&bravo.copy),
        )
        .unwrap();
    assert_eq!(
        robots(&without_alpha),
        ["eye", "bravo_wrist"],
        "the member the launcher wrote stays where it was"
    );
    let rejoined = join_copy("alpha", &without_alpha);
    assert_eq!(
        robots(&rejoined.launcher),
        ["eye", "bravo_wrist", "alpha_wrist"]
    );
}

/// A fragment writes the endpoint that a simulator offers for its robot as a
/// part, and each copy links to its own: on its own instances and in a set of a
/// stack instance, which a removal takes back. An endpoint name with a copy
/// stays as it is written.
#[test]
fn a_copy_links_to_the_endpoints_that_a_stack_instance_offers_for_it() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robots", cardinality: "zero_or_more", options: {
                rover: {
                    deployments: [
                        { source: { name: "backbone", tag: "v1" }, instances: [{ instance_id: "backbone" }] },
                        { source: { name: "relay", tag: "v1" }, instances: [{
                            instance_id: "relay",
                            links: {
                                simulation: "sim_inst/cams/mast",
                                leader: "backbone/leader_arm",
                                others: ["sim_inst/cams/mast", "sim_inst/cams/zed.mast"]
                            }
                        }] }
                    ],
                    adjustments: [{ target: "wall_inst", add_links: { cams: ["sim_inst/cams/mast"] } }]
                }
            } }
        ],
        deployments: [
            { source: { name: "sim", tag: "v1" }, instances: [{ instance_id: "sim_inst" }] },
            { source: { name: "wall", tag: "v1" },
              instances: [{ instance_id: "wall_inst", links: {
                  cams: ["sim_inst/cams/overview"], first: "sim_inst/cams/alpha.mast"
              } }] }
        ]
    }"#,
    );
    let launch = prepared
        .launch(&[], &[launch_join("rover", "alpha")])
        .unwrap();
    let bravo = join_with(
        &prepared,
        "rover",
        "bravo",
        &[],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();

    let link = |id: &str, slot: &str| targets_of(&instance(&bravo.launcher, id).links[slot]);
    for copy in ["alpha", "bravo"] {
        let relay = format!("{copy}_relay");
        assert_eq!(
            link(&relay, "simulation"),
            [format!("sim_inst/cams/{copy}.mast")]
        );
        assert_eq!(
            link(&relay, "leader"),
            [format!("{copy}_backbone/leader_arm")]
        );
        assert_eq!(
            link(&relay, "others"),
            [
                format!("sim_inst/cams/{copy}.mast"),
                "sim_inst/cams/zed.mast".to_owned()
            ]
        );
    }
    let wall = [
        "sim_inst/cams/overview",
        "sim_inst/cams/alpha.mast",
        "sim_inst/cams/bravo.mast",
    ];
    assert_eq!(link("wall_inst", "cams"), wall);
    assert_eq!(link("wall_inst", "first"), ["sim_inst/cams/alpha.mast"]);
    assert_eq!(
        bravo.copy.set_members,
        [SetMember {
            instance_id: Name::new("wall_inst").unwrap(),
            link_id: "cams".into(),
            target: target("sim_inst/cams/bravo.mast"),
        }]
    );

    let without_alpha = prepared
        .remove(
            &bravo.launcher,
            &launch.copies()[0],
            &launch.selection,
            std::slice::from_ref(&bravo.copy),
        )
        .unwrap();
    let wall = instance(&without_alpha, "wall_inst");
    assert_eq!(
        targets_of(&wall.links["cams"]),
        ["sim_inst/cams/overview", "sim_inst/cams/bravo.mast"]
    );
    assert_eq!(
        targets_of(&wall.links["first"]),
        ["sim_inst/cams/alpha.mast"],
        "a link that the stack itself declares waits for the next `alpha`"
    );
}

/// A join cannot append to a running slot holding a single member: the
/// refusal names the slot, its instance and the manifest change that lets a
/// set grow.
#[test]
fn a_join_cannot_add_to_a_slot_holding_a_single_member() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: {
                wrist: { deployments: [{ source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "wrist" }] }],
                         adjustments: [{ target: "observer_inst", add_links: { primary: ["wrist"] } }] }
            } }
        ],
        deployments: [
            { source: { name: "observer", tag: "v1" }, instances: [
                { instance_id: "observer_inst", links: { primary: "first" } }
            ] },
            { source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "first" }] }
        ]
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join(
        &prepared,
        "wrist",
        "lens",
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::AddLinksOnNonArray { target, slot, .. }
            if target == "observer_inst" && slot == "primary",
        "{error}"
    );
    let refusal = error.to_string();
    assert!(
        refusal.contains("`add_links` appends only to a slot bound as an array")
            && refusal.contains(
                "declare it `one_or_more` or `zero_or_more` in the node's `depends_on` and run \
                 `peppy node sync`"
            ),
        "the refusal names the fix: {refusal}"
    );
}

/// A copy adding a stack instance to a running set is launch-only, which the
/// join refuses by name at the time: the repository check composes it without
/// reporting a problem.
#[test]
fn the_repository_check_accepts_a_copy_that_adds_a_stack_instance_to_a_set() {
    let problems = composition_problems(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "cameras", cardinality: "zero_or_more", options: {
                wrist: { deployments: [{ source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "wrist" }] }],
                         adjustments: [{ target: "observer_inst", add_links: { robots: ["first"] } }] }
            } }
        ],
        deployments: [
            { source: { name: "observer", tag: "v1" }, instances: [{ instance_id: "observer_inst" }] },
            { source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "first" }] }
        ]
    }"#,
    );
    assert!(problems.is_empty(), "{problems:?}");
}

// -- parts on other machines --------------------------------------------

/// The part machines of a join, as `(axis, machine)` text pairs.
fn parts(joined: &ComposedJoin) -> Vec<(String, String)> {
    joined
        .part_machines()
        .iter()
        .map(|(axis, machine)| (axis.to_string(), machine.to_string()))
        .collect()
}

/// The own axis that brought each instance of `copy`, by the id the stack
/// runs it under.
fn own_axes(copy: &CopyRecord) -> Vec<(String, Option<String>)> {
    copy.instances
        .iter()
        .map(|instance| {
            (
                instance.instance_id.to_string(),
                instance.own_axis.as_ref().map(ToString::to_string),
            )
        })
        .collect()
}

/// Each instance of a copy records the own axis that brought it, none for
/// its base; a word with a machine places the part its option brings, and
/// a word that repeats the option the fragment deploys places that part.
#[test]
fn a_placed_word_gives_the_machine_of_the_part_its_option_brings() {
    let prepared = fleet("");
    let launch = prepared.launch(&words(&["engine"]), &[]).unwrap();
    let joined = join_with(
        &prepared,
        "sim",
        "alpha",
        &["xr@cn-gpu-box"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        own_axes(&joined.copy),
        [
            ("alpha_arm_inst".to_owned(), None),
            (
                "alpha_commander_inst".to_owned(),
                Some("commander".to_owned())
            ),
        ]
    );
    assert_eq!(
        parts(&joined),
        [("commander".to_owned(), "cn-gpu-box".to_owned())]
    );
    let part: Vec<&str> = joined
        .copy
        .instances_of_own_axis("commander")
        .map(|instance| instance.instance_id.as_str())
        .collect();
    assert_eq!(part, ["alpha_commander_inst"]);
    assert_eq!(
        instance(&joined.launcher, "alpha_commander_inst")
            .core_node
            .as_deref(),
        Some("alpha"),
        "the flat plan places every instance of a copy on its name link"
    );

    // The fragment deploys `web`: writing it again with a machine places it.
    let joined = join_with(
        &prepared,
        "sim",
        "bravo",
        &["web@self"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        parts(&joined),
        [("commander".to_owned(), "self".to_owned())]
    );
    let commander = joined
        .copy
        .selection
        .entries
        .iter()
        .find(|entry| entry.axis == "commander")
        .and_then(|entry| entry.option.as_deref());
    assert_eq!(commander, Some("web"));

    // A word with no machine places nothing.
    let joined = join_with(
        &prepared,
        "sim",
        "charlie",
        &["xr"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert!(joined.part_machines().is_empty());
}

/// A placed part keeps its links to the base and to the other parts: the
/// MCP commander of a rigged arm links its arm and the camera of its rig.
#[test]
fn a_placed_commander_keeps_its_cross_axis_link() {
    let prepared = load(&rigged_fleet_document(""));
    let launch = prepared.launch(&[], &[]).unwrap();
    let joined = join_with(
        &prepared,
        "arm",
        "alpha",
        &["mcp@cn-gpu-box", "cameras"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        parts(&joined),
        [("commander".to_owned(), "cn-gpu-box".to_owned())]
    );
    let commander = instance(&joined.launcher, "alpha_commander_inst");
    assert_eq!(
        targets_of(&commander.links["camera"]),
        &["alpha_camera_inst"]
    );
    assert_eq!(targets_of(&commander.links["arm"]), &["alpha_arm_inst"]);
    assert_eq!(
        own_axes(&joined.copy),
        [
            ("alpha_arm_inst".to_owned(), None),
            (
                "alpha_commander_inst".to_owned(),
                Some("commander".to_owned())
            ),
            ("alpha_camera_inst".to_owned(), Some("rig".to_owned())),
        ]
    );
}

/// A robot whose own axis has an option that brings no instance.
fn camera_choice_document() -> String {
    r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_more", options: {
                arm: {
                    deployments: [
                        { source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] },
                        { camera_rig: "none" },
                    ],
                    components: [
                        { name: "camera_rig", options: {
                            none: {},
                            wrist: { deployments: [
                                { source: { name: "camera", tag: "v1" }, instances: [{ instance_id: "wrist_inst" }] }
                            ] },
                        } },
                    ],
                },
            } },
        ],
    }"#
    .to_owned()
}

/// A placed word whose option brings no instance places nothing, and is
/// refused with the fix.
#[test]
fn a_placed_word_whose_option_brings_no_instance_is_refused() {
    let prepared = load(&camera_choice_document());
    let launch = prepared.launch(&[], &[]).unwrap();
    let error = join_with(
        &prepared,
        "arm",
        "alpha",
        &["none@cn-gpu-box"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert_matches!(&error, CompositionError::PlacedPartBringsNothing { axis, option, machine, .. }
            if axis == "camera_rig" && option == "none" && machine == "cn-gpu-box",
        "{error}"
    );
    assert_eq!(
        error.to_string(),
        "`--with none@cn-gpu-box` places a part of copy `alpha` on `cn-gpu-box`, but option \
         `none` of axis `camera_rig` brings no instance; drop `@cn-gpu-box`"
    );
    join_with(
        &prepared,
        "arm",
        "alpha",
        &["wrist@cn-gpu-box"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .expect("an option that brings an instance can be placed");
}

/// Two words on one axis name one machine, as written: no machine and a
/// machine differ, two machines differ, and `self` differs from any name.
/// The same word twice is one word.
#[test]
fn two_words_on_one_axis_place_it_once() {
    let prepared = fleet("");
    let launch = prepared.launch(&words(&["engine"]), &[]).unwrap();
    for (first, second) in [
        ("xr", "xr@cn-gpu-box"),
        ("xr@cn-gpu-box", "xr@cn-desk"),
        ("commander=xr@self", "xr@cn-desk"),
    ] {
        let error = join_with(
            &prepared,
            "sim",
            "alpha",
            &[first, second],
            &[],
            &launch.selection,
            &launch.launcher,
        )
        .unwrap_err();
        assert_matches!(&error, CompositionError::PartPlacedTwice { copy, axis, .. }
                if copy == "alpha" && axis == "commander",
            "{first} {second}: {error}"
        );
        assert!(
            error.to_string().starts_with(&format!(
                "the words `{first}` and `{second}` place axis `commander` of copy `alpha` twice"
            )),
            "{error}"
        );
    }
    let error = join_with(
        &prepared,
        "sim",
        "alpha",
        &["commander=xr@self", "xr@cn-desk"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .ends_with("(`self` and the coordinator's name are two spellings of one machine)"),
        "{error}"
    );
    let joined = join_with(
        &prepared,
        "sim",
        "alpha",
        &["xr@cn-gpu-box", "commander=xr@cn-gpu-box"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .expect("one machine written twice is one placement");
    assert_eq!(
        parts(&joined),
        [("commander".to_owned(), "cn-gpu-box".to_owned())]
    );
}

/// At launch, `NAME.word@CORE_NODE` reaches the copy NAME, a `--join` one
/// and a file one alike, and the report writes the machine after the part.
#[test]
fn a_launch_word_places_a_part_of_the_copy_it_names() {
    let prepared = fleet(r#"{ robot: "real", instances: [{ instance_id: "bravo" }] }"#);
    let launch = prepared
        .launch(
            &words(&[
                "engine",
                "alpha.xr@cn-gpu-box",
                "bravo.commander=web@cn-desk",
            ]),
            &[launch_join("sim", "alpha")],
        )
        .unwrap();
    let placed = |copy: &str| -> Vec<(String, String)> {
        launch
            .part_machines_of(&copy_name(copy))
            .iter()
            .map(|(axis, machine)| (axis.to_string(), machine.to_string()))
            .collect()
    };
    assert_eq!(
        placed("alpha"),
        [("commander".to_owned(), "cn-gpu-box".to_owned())]
    );
    assert_eq!(
        placed("bravo"),
        [("commander".to_owned(), "cn-desk".to_owned())]
    );
    let lines = launch.report.selection_lines();
    assert!(
        lines.contains(&"copy alpha: robot=sim  commander=xr@cn-gpu-box".to_owned()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"copy bravo: robot=real  commander=web@cn-desk".to_owned()),
        "{lines:?}"
    );

    let error = prepared
        .launch(
            &words(&["engine", "charlie.xr@cn-gpu-box"]),
            &[launch_join("sim", "alpha")],
        )
        .unwrap_err();
    assert_matches!(&error, CompositionError::ScopedSelectionUnknownCopy { copy, .. } if copy == "charlie",
        "{error}"
    );
    let error = prepared
        .launch(
            &words(&["engine", "alpha.nope@cn-gpu-box"]),
            &[launch_join("sim", "alpha")],
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "`--with alpha.nope@cn-gpu-box` names no option of the axes `sim` declares.\n  - \
         commander: `web`, `xr`"
    );
}

/// A copied option whose instances all come from its parts: every instance
/// has its own axis, and each runs on the copy's name link in the flat plan.
#[test]
fn a_copy_of_parts_alone_keeps_its_name_link() {
    let prepared = load(
        r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_more", options: {
                kit: {
                    deployments: [{ tool: "gripper" }],
                    components: [
                        { name: "tool", options: {
                            gripper: { deployments: [
                                { source: { name: "gripper", tag: "v1" }, instances: [{ instance_id: "gripper_inst" }] }
                            ] },
                        } },
                    ],
                },
            } },
        ],
    }"#,
    );
    let launch = prepared.launch(&[], &[]).unwrap();
    let joined = join_with(
        &prepared,
        "kit",
        "alpha",
        &["gripper@cn-gpu-box"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    assert_eq!(
        own_axes(&joined.copy),
        [("alpha_gripper_inst".to_owned(), Some("tool".to_owned()))]
    );
    assert_eq!(
        instance(&joined.launcher, "alpha_gripper_inst")
            .core_node
            .as_deref(),
        Some("alpha")
    );
    assert!(
        joined
            .launcher
            .core_nodes
            .iter()
            .any(|link| link.name() == "alpha")
    );
}

/// A copy's selections, as a listing gives them: each filled own axis in
/// declaration order, with the machine of its part when the part runs away
/// from the copy's machine.
#[test]
fn a_copys_selections_give_the_machine_of_each_part_that_runs_elsewhere() {
    let prepared = load(&rigged_fleet_document(""));
    let launch = prepared.launch(&[], &[]).unwrap();
    let joined = join_with(
        &prepared,
        "arm",
        "alpha",
        &["mcp@cn-gpu-box", "cameras"],
        &[],
        &launch.selection,
        &launch.launcher,
    )
    .unwrap();
    let copy_machine = config::runtime::CoreNodeName::new("cn-jetson-1").unwrap();
    let gpu_box = config::runtime::CoreNodeName::new("cn-gpu-box").unwrap();
    let placements = daemon_config::launcher::Placements::new(
        config::runtime::CoreNodeName::new("cn-desk").unwrap(),
        [
            ("alpha_arm_inst".to_owned(), copy_machine.clone()),
            ("alpha_commander_inst".to_owned(), gpu_box.clone()),
            ("alpha_camera_inst".to_owned(), copy_machine.clone()),
        ]
        .into_iter()
        .collect(),
    );
    let selections: Vec<String> = joined
        .copy
        .axis_selections(&placements, &copy_machine)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(selections, ["commander=mcp@cn-gpu-box", "rig=cameras"]);
    let on_gpu_box: Vec<String> = joined
        .copy
        .axis_selections(&placements, &gpu_box)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        on_gpu_box,
        ["commander=mcp", "rig=cameras@cn-jetson-1"],
        "a part on the copy's machine names no machine"
    );
}
