//! The checks of launch variables that a launch and a join run before they
//! change anything: every instance that requires a launch variable runs on
//! the coordinator, and each variable that an instance requires has a value
//! in the values of the launch of the stack. A launch checks the instances it
//! starts and those a join through a scope can start, against the values it
//! is about to keep; a join checks the instances it starts against the
//! values the launch kept. A variable that an instance takes as optional
//! refuses nothing.

use daemon_config::launcher::{
    DeploymentInstance, LaunchValues, Placements, Starter, VariableChange, VariableNeeds,
    refuse_peer_placements,
};

/// The launch checks of launch variables over `instances`, the instances
/// of the launch, and `scoped`, the needs of the instances a join through a
/// scope of the launch can start, against `values`, the values the launch
/// keeps.
pub(in crate::services::stack) fn check_launch<'a>(
    instances: impl IntoIterator<Item = &'a DeploymentInstance> + Clone,
    placements: &Placements,
    scoped: VariableNeeds,
    values: &LaunchValues,
) -> Result<(), String> {
    let mut needs = needs_of(instances.clone(), &Starter::Launch);
    needs.merge(scoped);
    check(
        instances,
        placements,
        &needs,
        VariableChange::Launch,
        values,
    )
}

/// The join checks of launch variables over `instances`, the instances the
/// join starts, against `kept`, the values the launch of the stack kept.
pub(in crate::services::stack) fn check_join<'a>(
    instances: impl IntoIterator<Item = &'a DeploymentInstance> + Clone,
    placements: &Placements,
    kept: &LaunchValues,
) -> Result<(), String> {
    let needs = needs_of(instances.clone(), &Starter::Join);
    check(instances, placements, &needs, VariableChange::Join, kept)
}

/// Refuses `change` when it places an instance of `instances` that requires
/// a launch variable on a peer, then when `values` lack a variable that
/// `needs` require.
fn check<'a>(
    instances: impl IntoIterator<Item = &'a DeploymentInstance>,
    placements: &Placements,
    needs: &VariableNeeds,
    change: VariableChange,
    values: &LaunchValues,
) -> Result<(), String> {
    if let Some(refusal) = refuse_peer_placements(instances, placements, change) {
        return Err(refusal);
    }
    needs
        .check(change, values)
        .map_err(|refusal| refusal.to_string())
}

/// The needs of each instance of `instances` that takes launch variables,
/// one for each variable that it requires or takes as optional, each
/// started by `starter`.
fn needs_of<'a>(
    instances: impl IntoIterator<Item = &'a DeploymentInstance>,
    starter: &Starter,
) -> VariableNeeds {
    let mut needs = VariableNeeds::default();
    for instance in instances {
        needs.add_instance(instance.instance_id.as_str(), instance, starter);
    }
    needs
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::runtime::{CoreNodeName, Name};
    use daemon_config::launcher::hosted_brain::{self, API_KEY, BASE, PROVIDER_KEY};
    use daemon_config::launcher::{LaunchVariable, LaunchVariables};
    use std::collections::{BTreeMap, BTreeSet};

    const SERIAL: &str = "CAMERA_SERIAL";
    const UPLOAD_TOKEN: &str = "UPLOAD_TOKEN";

    fn variable(name: &str) -> LaunchVariable {
        LaunchVariable::try_from(name.to_owned()).unwrap()
    }

    /// The instance `id`, which requires `CAMERA_SERIAL` and takes
    /// `UPLOAD_TOKEN` when the launch holds it.
    fn camera(id: &str) -> DeploymentInstance {
        let mut instance = DeploymentInstance::empty(Name::new(id).unwrap());
        instance.env_from_launch =
            LaunchVariables::new(vec![variable(SERIAL)], vec![variable(UPLOAD_TOKEN)]).unwrap();
        instance
    }

    fn on_coordinator() -> Placements {
        Placements::all_on(CoreNodeName::new("coordinator").unwrap())
    }

    /// The values a launch whose environment is `entries` keeps, for a
    /// launcher whose launch variables are those of the camera.
    fn kept(entries: &[(&str, &str)]) -> LaunchValues {
        LaunchValues::parse(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
            &BTreeSet::from([variable(SERIAL), variable(UPLOAD_TOKEN)]),
        )
    }

    /// A launch whose environment holds the variable that each instance it
    /// starts requires passes, with or without the optional one; without
    /// the required one, or with an empty value of it, the refusal names the
    /// variable and the instance that the launch starts, and no value.
    #[test]
    fn a_launch_needs_the_variables_that_its_instances_require() {
        let instances = [camera("camera_inst")];
        for held in [
            kept(&[(SERIAL, "sentinel-serial")]),
            kept(&[
                (SERIAL, "sentinel-serial"),
                (UPLOAD_TOKEN, "sentinel-token"),
            ]),
        ] {
            check_launch(
                &instances,
                &on_coordinator(),
                VariableNeeds::default(),
                &held,
            )
            .expect("the launch holds the serial");
        }

        for missing in [
            kept(&[]),
            kept(&[(SERIAL, "")]),
            kept(&[(UPLOAD_TOKEN, "sentinel-token")]),
        ] {
            let refusal = check_launch(
                &instances,
                &on_coordinator(),
                VariableNeeds::default(),
                &missing,
            )
            .expect_err("the launch does not hold the serial");
            assert!(
                refusal.contains(
                    "the launch needs `CAMERA_SERIAL`, and the launch environment does not \
                     hold it"
                ) && refusal.contains("`camera_inst` requires it, and the launch starts it")
                    && refusal.contains("Export `CAMERA_SERIAL` in the shell that launches"),
                "{refusal}"
            );
            assert!(
                !refusal.contains(UPLOAD_TOKEN) && !refusal.contains("sentinel"),
                "{refusal}"
            );
        }
    }

    /// A launch checks the variables that an instance a join through its
    /// scope can start requires, as it checks those of its own instances.
    #[test]
    fn a_launch_needs_the_variables_that_a_scoped_join_requires() {
        let mut scoped = VariableNeeds::default();
        scoped.add_instance(
            "camera_inst",
            &camera("camera_inst"),
            &Starter::ScopedJoin {
                option: Name::new("demo_arm").unwrap(),
                features: Vec::new(),
                scopes: vec!["framework_controls_inst".to_owned()],
            },
        );
        let none: [DeploymentInstance; 0] = [];

        check_launch(
            &none,
            &on_coordinator(),
            scoped.clone(),
            &kept(&[(SERIAL, "sentinel-serial")]),
        )
        .expect("the launch holds the serial of the copy");
        let refusal = check_launch(&none, &on_coordinator(), scoped, &kept(&[]))
            .expect_err("the launch does not hold the serial of the copy");
        assert!(
            refusal.contains(
                "`camera_inst` of option `demo_arm` requires it, and stack.join through \
                 `framework_controls_inst` can add a copy of `demo_arm`"
            ),
            "{refusal}"
        );
    }

    /// A join reads the values the launch kept and no other: it passes when
    /// they hold the variable that its instance requires, and is refused
    /// when they do not, naming the launch of the stack as their source.
    #[test]
    fn a_join_reads_the_values_that_the_launch_kept() {
        let instances = [camera("alpha_camera_inst")];
        check_join(
            &instances,
            &on_coordinator(),
            &kept(&[(SERIAL, "sentinel-serial")]),
        )
        .expect("the launch kept the serial");

        let refusal = check_join(
            &instances,
            &on_coordinator(),
            &kept(&[(UPLOAD_TOKEN, "sentinel-token")]),
        )
        .expect_err("the launch kept no serial");
        assert!(
            refusal.contains(
                "the join needs `CAMERA_SERIAL`, and the launch of the stack did not hold it"
            ) && refusal.contains("`alpha_camera_inst` requires it, and the join starts it")
                && refusal.contains(
                    "A join takes each launch variable from the launch of its stack, and none \
                     from its own shell: launch the stack again from a shell that exports \
                     `CAMERA_SERIAL`"
                ),
            "{refusal}"
        );
        assert!(!refusal.contains("sentinel"), "{refusal}");
    }

    /// An instance that requires a launch variable is refused on a peer at
    /// a launch and at a join, whatever the values hold. One that takes
    /// optional variables alone is placed there, at a launch and at a join.
    #[test]
    fn an_instance_that_requires_a_launch_variable_is_refused_on_a_peer() {
        let core_node = |value: &str| CoreNodeName::new(value).unwrap();
        let on_a_peer = |id: &str| {
            Placements::new(
                core_node("coordinator"),
                BTreeMap::from([(id.to_owned(), core_node("peer_b"))]),
            )
        };
        let held = kept(&[(SERIAL, "sentinel-serial")]);

        let camera_instances = [camera("camera_inst")];
        let launch = check_launch(
            &camera_instances,
            &on_a_peer("camera_inst"),
            VariableNeeds::default(),
            &held,
        )
        .expect_err("the launch places the camera on a peer");
        assert!(
            launch.contains(
                "`camera_inst` requires `CAMERA_SERIAL` from the launch, and the launch places \
                 it on `peer_b`"
            ),
            "{launch}"
        );
        let join = check_join(&camera_instances, &on_a_peer("camera_inst"), &held)
            .expect_err("the join places the camera on a peer");
        assert!(
            join.contains("and the join places it on `peer_b`"),
            "{join}"
        );

        let brain_instances = [hosted_brain::brain("brain_inst")];
        check_launch(
            &brain_instances,
            &on_a_peer("brain_inst"),
            VariableNeeds::default(),
            &LaunchValues::default(),
        )
        .expect("a brain that takes optional variables alone runs on a peer");
        check_join(&brain_instances, &on_a_peer("brain_inst"), &held)
            .expect("a join places it there too");
    }

    /// A brain whose every provider variable is optional starts in a launch
    /// and in a join with a direct provider key, with an endpoint and its
    /// key, with an endpoint without its key, and with no provider at all:
    /// the node decides what each one means.
    #[test]
    fn a_missing_optional_variable_refuses_no_launch_and_no_join() {
        let instances = [hosted_brain::brain("brain_inst")];
        for held in [
            hosted_brain::values(&[(PROVIDER_KEY, "sentinel-provider-key")]),
            hosted_brain::values(&[
                (BASE, "http://127.0.0.1:8000/v1"),
                (API_KEY, "sentinel-api-key"),
            ]),
            hosted_brain::values(&[(BASE, "http://127.0.0.1:8000/v1")]),
            hosted_brain::values(&[]),
        ] {
            check_launch(
                &instances,
                &on_coordinator(),
                VariableNeeds::default(),
                &held,
            )
            .expect("every variable of the brain is optional");
            check_join(&instances, &on_coordinator(), &held)
                .expect("every variable of the brain is optional");
        }
    }
}
