//! Launch variables: the environment variables that an instance takes from
//! the environment of the launch, by name. A launcher names them in the
//! `env_from_launch` of an instance and with a `set_env_from_launch`
//! adjustment, so no launcher file holds a value: the names that the
//! instance requires, and the names that it takes when the launch holds them
//! ([`LaunchVariables`]).
//!
//! A launch parses the environment that the CLI forwarded with it against
//! the launch variables of the launcher ([`LaunchValues::parse`]), and the
//! daemon keeps these values, in memory, for the life of the stack. Every
//! instance that the stack starts, in the launch and in each later join,
//! takes the value of each variable that it names and that the launch holds
//! ([`LaunchVariables::values_taken`]), and no other node, add or build
//! receives it. A join reads no environment of its own. The daemon that runs
//! the instance gives it each named variable that the launch leaves out and
//! that this daemon holds under `launch_variables_from_environment`
//! ([`LaunchValues::held`]).
//!
//! The launch is refused when an instance that it starts, or that a join
//! through a `robot_membership` scope can start, requires a variable that
//! the launch does not hold; a join, when an instance that it starts
//! requires one ([`VariableNeeds::check`]). A variable that an instance
//! takes as optional stays absent from the instance when neither the launch
//! nor the daemon that runs it holds it: the node decides what it does
//! without it. The values of the launch stay on the coordinator's machine:
//! an instance on a peer takes none of them, so an instance that requires a
//! launch variable runs on the coordinator only
//! ([`refuse_peer_placements`]), and one that takes optional variables
//! alone starts on a peer with those that the daemon of the peer holds.

use super::types::{DeploymentInstance, Placements};
use crate::internal::env::{
    InvalidEnvVar, SAFE_ENV_VALUE_CHARACTERS, check_launch_variable_name, is_safe_env_value,
};
use config::runtime::Name;
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};

/// The name of one variable that an instance takes from the launch
/// environment: a shell identifier, not a forbidden key, and not a name
/// that the CLI never forwards ([`check_launch_variable_name`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LaunchVariable(String);

impl LaunchVariable {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for LaunchVariable {
    type Error = InvalidEnvVar;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        check_launch_variable_name(&name)?;
        Ok(Self(name))
    }
}

impl From<LaunchVariable> for String {
    fn from(variable: LaunchVariable) -> Self {
        variable.0
    }
}

/// A map or a set of launch variables is read by the name alone: the order,
/// the equality and the hash of a variable are those of its name.
impl Borrow<str> for LaunchVariable {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for LaunchVariable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The key of the variables that an instance requires.
const REQUIRED: &str = "required";
/// The key of the variables that an instance takes when the launch holds
/// them.
const OPTIONAL: &str = "optional";

/// Launch variables that name one variable two times: in one list, or in
/// both.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidLaunchVariables {
    #[error(
        "`{list}` names `{variable}` two times; a list of launch variables names each one once"
    )]
    Repeated {
        list: &'static str,
        variable: LaunchVariable,
    },
    #[error(
        "`{variable}` is in `{REQUIRED}` and in `{OPTIONAL}`; an instance requires a launch \
         variable, or takes it when the launch holds it, not both"
    )]
    RequiredAndOptional { variable: LaunchVariable },
}

/// Whether an instance requires a launch variable, or takes it when the
/// launch holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Requirement {
    Required,
    Optional,
}

/// The variables that one instance takes from the launch environment, as an
/// object of two lists: `{ required: ["A"], optional: ["B", "C"] }`.
///
/// The instance takes each variable of `required`, and the launch or the
/// join that starts it is refused when the launch does not hold one. It
/// takes each variable of `optional` that the launch holds, and starts
/// without the others. Either list can be left out, and an object with no
/// name is the same as no object. Each list is a set: it names a variable
/// once, two lists that name the same variables in another order are the
/// same, and a list writes back in name order. No variable is in both
/// lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchVariables {
    required: BTreeSet<LaunchVariable>,
    optional: BTreeSet<LaunchVariable>,
}

/// The variables of `written`, the list `list`, as a set, refusing a
/// variable that it names a second time.
fn set_of(
    list: &'static str,
    written: Vec<LaunchVariable>,
) -> Result<BTreeSet<LaunchVariable>, InvalidLaunchVariables> {
    let mut variables = BTreeSet::new();
    for variable in written {
        if variables.contains(&variable) {
            return Err(InvalidLaunchVariables::Repeated { list, variable });
        }
        variables.insert(variable);
    }
    Ok(variables)
}

impl LaunchVariables {
    /// The variables that an instance requires and those that it takes when
    /// the launch holds them: each list names a variable once, and no
    /// variable is in both.
    pub fn new(
        required: Vec<LaunchVariable>,
        optional: Vec<LaunchVariable>,
    ) -> Result<Self, InvalidLaunchVariables> {
        let required = set_of(REQUIRED, required)?;
        let optional = set_of(OPTIONAL, optional)?;
        if let Some(variable) = required.intersection(&optional).next() {
            return Err(InvalidLaunchVariables::RequiredAndOptional {
                variable: variable.clone(),
            });
        }
        Ok(Self { required, optional })
    }

    /// Whether the instance takes no variable.
    pub fn is_empty(&self) -> bool {
        self.required.is_empty() && self.optional.is_empty()
    }

    /// The variables that the instance requires, in name order.
    pub fn required(&self) -> impl Iterator<Item = &LaunchVariable> {
        self.required.iter()
    }

    /// The variables that the instance takes when the launch holds them, in
    /// name order.
    pub fn optional(&self) -> impl Iterator<Item = &LaunchVariable> {
        self.optional.iter()
    }

    /// Every variable that the instance can take, each once, in name order,
    /// with whether the instance requires it.
    pub fn iter(&self) -> impl Iterator<Item = (&LaunchVariable, Requirement)> {
        let named: BTreeMap<&LaunchVariable, Requirement> = self
            .required
            .iter()
            .map(|variable| (variable, Requirement::Required))
            .chain(
                self.optional
                    .iter()
                    .map(|variable| (variable, Requirement::Optional)),
            )
            .collect();
        named.into_iter()
    }

    /// Every variable that the instance can take, each once, in name order.
    pub fn names(&self) -> impl Iterator<Item = &LaunchVariable> {
        self.iter().map(|(variable, _)| variable)
    }

    /// The value of each variable that the instance takes, in name order:
    /// each variable that it names, required or optional, that `values`, the
    /// values of the launch of its stack, hold.
    pub fn values_taken<'a>(
        &'a self,
        values: &'a LaunchValues,
    ) -> Vec<(&'a LaunchVariable, &'a str)> {
        self.names()
            .filter_map(|variable| Some((variable, values.value_of(variable.as_str())?)))
            .collect()
    }

    /// The variables that the instance requires, as a message names them:
    /// `` `A`, `B` ``.
    pub fn describe_required(&self) -> String {
        crate::error::format_quoted_list(self.required())
    }

    /// The variables that the instance takes when the launch holds them, as
    /// a message names them: `` `A`, `B` ``.
    pub fn describe_optional(&self) -> String {
        crate::error::format_quoted_list(self.optional())
    }

    /// Every variable that the instance can take that `env_vars` also gives
    /// a value, in name order: each one would get two values.
    pub fn given_in<'a>(
        &'a self,
        env_vars: &'a BTreeMap<String, String>,
    ) -> impl Iterator<Item = &'a LaunchVariable> + 'a {
        self.names()
            .filter(|variable| env_vars.contains_key(variable.as_str()))
    }
}

/// The variables write as an object that holds each list that names a
/// variable, in name order.
impl Serialize for LaunchVariables {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let lists: Vec<(&str, &BTreeSet<LaunchVariable>)> =
            [(REQUIRED, &self.required), (OPTIONAL, &self.optional)]
                .into_iter()
                .filter(|(_, variables)| !variables.is_empty())
                .collect();
        let mut map = serializer.serialize_map(Some(lists.len()))?;
        for (key, variables) in lists {
            map.serialize_entry(key, variables)?;
        }
        map.end()
    }
}

/// The variables read as [`LaunchVariables::new`] takes them, from an object
/// with the keys `required` and `optional` and no other. Each name is a
/// [`LaunchVariable`], and every refusal keeps the text of its error.
impl<'de> Deserialize<'de> for LaunchVariables {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(LaunchVariablesVisitor)
    }
}

/// The object as it is written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenLaunchVariables {
    #[serde(default)]
    required: Vec<LaunchVariable>,
    #[serde(default)]
    optional: Vec<LaunchVariable>,
}

struct LaunchVariablesVisitor;

impl<'de> serde::de::Visitor<'de> for LaunchVariablesVisitor {
    type Value = LaunchVariables;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "an object of two lists of variable names, `{ required: [...], optional: [...] }`, \
             either of which can be left out",
        )
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        let WrittenLaunchVariables { required, optional } =
            WrittenLaunchVariables::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
        LaunchVariables::new(required, optional).map_err(serde::de::Error::custom)
    }
}

/// One instance that takes `variable` from the launch and also gives it a
/// value in its `env_vars`. `declaration_origin` names the document or the
/// adjustment that wrote the `env_from_launch` of the instance, when the
/// composition knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableGivenTwoValues {
    pub instance: String,
    pub variable: LaunchVariable,
    pub declaration_origin: Option<String>,
}

impl VariableGivenTwoValues {
    /// One for each variable that `instance` takes from the launch and also
    /// gives a value in its `env_vars`, its `env_from_launch` written by
    /// `declaration_origin`.
    pub(crate) fn each_of<'a>(
        instance: &'a DeploymentInstance,
        declaration_origin: Option<&'a str>,
    ) -> impl Iterator<Item = Self> + 'a {
        instance
            .env_from_launch
            .given_in(&instance.env_vars)
            .map(move |variable| Self {
                instance: instance.instance_id.to_string(),
                variable: variable.clone(),
                declaration_origin: declaration_origin.map(str::to_owned),
            })
    }
}

impl std::fmt::Display for VariableGivenTwoValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            instance,
            variable,
            declaration_origin,
        } = self;
        write!(
            f,
            "instance `{instance}` takes `{variable}` from the launch in `env_from_launch`"
        )?;
        if let Some(origin) = declaration_origin {
            write!(f, " (set by {origin})")?;
        }
        f.write_str(" and gives it a value in `env_vars`")
    }
}

/// The refusal of the instances that take a variable from the launch and
/// also give it a value in their `env_vars`: each variable would get two
/// values. It names every such instance and variable at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariablesGivenTwoValues(Vec<VariableGivenTwoValues>);

impl VariablesGivenTwoValues {
    /// The refusal of `found`, or none when `found` is empty.
    pub fn refuse(found: Vec<VariableGivenTwoValues>) -> Result<(), Self> {
        if found.is_empty() {
            Ok(())
        } else {
            Err(Self(found))
        }
    }
}

impl std::fmt::Display for VariablesGivenTwoValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.as_slice() {
            [one] => write!(
                f,
                "{one}, so the variable would get two values; take it out of one of the two"
            ),
            several => write!(
                f,
                "these instances take a variable from the launch and give it a value in \
                 `env_vars`, so each of these variables would get two values; take each one out \
                 of one of the two:{}",
                crate::error::format_bulleted(several)
            ),
        }
    }
}

impl std::error::Error for VariablesGivenTwoValues {}

/// What can start an instance that takes launch variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Starter {
    /// The launch starts it.
    Launch,
    /// A join through the `robot_membership` scope of each instance of
    /// `scopes` can add a copy of `option` that starts it, with the features
    /// `features`: none for a copy with no feature, else the smallest set of
    /// features with which a copy starts it.
    ScopedJoin {
        option: Name,
        features: Vec<Name>,
        scopes: Vec<String>,
    },
    /// The join starts it.
    Join,
}

/// One instance that takes one launch variable, whether it requires it, and
/// what can start the instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableNeed {
    pub variable: LaunchVariable,
    pub requirement: Requirement,
    /// The instance: its id in the stack, or its id in the copy for an
    /// instance of a copy that a join through a scope can add.
    pub instance: String,
    pub starter: Starter,
}

impl VariableNeed {
    /// One need for each variable that `instance` takes, `instance` named
    /// `shown`.
    pub fn each_of<'a>(
        shown: &'a str,
        instance: &'a DeploymentInstance,
        starter: &'a Starter,
    ) -> impl Iterator<Item = Self> + 'a {
        instance
            .env_from_launch
            .iter()
            .map(move |(variable, requirement)| Self {
                variable: variable.clone(),
                requirement,
                instance: shown.to_owned(),
                starter: starter.clone(),
            })
    }

    /// Whether `other` takes the same variable, with the same requirement,
    /// for the same instance.
    fn takes_as(&self, other: &Self) -> bool {
        self.variable == other.variable
            && self.requirement == other.requirement
            && self.instance == other.instance
    }
}

/// The instance that takes the variable and what can start it, as a clause:
/// "`brain_inst` requires it, and the launch starts it", or "`camera_inst`
/// takes it when the launch holds it, and the launch starts it".
impl std::fmt::Display for VariableNeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            instance,
            requirement,
            starter,
            ..
        } = self;
        let takes = match requirement {
            Requirement::Required => "requires it",
            Requirement::Optional => "takes it when the launch holds it",
        };
        match starter {
            Starter::Launch => write!(f, "`{instance}` {takes}, and the launch starts it"),
            Starter::Join => write!(f, "`{instance}` {takes}, and the join starts it"),
            Starter::ScopedJoin {
                option,
                features,
                scopes,
            } => {
                let with = match features.as_slice() {
                    [] => String::new(),
                    [feature] => format!(" with the feature `{feature}`"),
                    _ => format!(
                        " with the features {}",
                        crate::error::format_quoted_list(features)
                    ),
                };
                write!(
                    f,
                    "`{instance}` of option `{option}` {takes}, and stack.join through {} can \
                     add a copy of `{option}`{with}",
                    quoted_series(scopes, "or")
                )
            }
        }
    }
}

/// `items` quoted and joined as a sentence lists them: `a`, `a` and `b`,
/// `a`, `b` and `c`, with `word` before the last one.
fn quoted_series<T: std::fmt::Display>(items: &[T], word: &str) -> String {
    match items {
        [] => String::new(),
        [one] => format!("`{one}`"),
        [rest @ .., last] => format!("{} {word} `{last}`", crate::error::format_quoted_list(rest)),
    }
}

/// The instances that take launch variables, one entry for each variable of
/// each instance, with what can start the instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VariableNeeds(Vec<VariableNeed>);

impl VariableNeeds {
    /// Adds `need`. A need that an entry already gives is left out: an entry
    /// that takes the same variable, with the same requirement, for the same
    /// instance and option, through a scope of each scope of `need`, with
    /// features that `need` holds. An entry that differs from `need` by its
    /// scopes alone takes the scopes of `need`.
    pub fn add(&mut self, need: VariableNeed) {
        let Starter::ScopedJoin {
            option,
            features,
            scopes,
        } = &need.starter
        else {
            if !self.0.contains(&need) {
                self.0.push(need);
            }
            return;
        };
        for entry in &mut self.0 {
            if !entry.takes_as(&need) {
                continue;
            }
            let Starter::ScopedJoin {
                option: held_option,
                features: held_features,
                scopes: held_scopes,
            } = &mut entry.starter
            else {
                continue;
            };
            if held_option != option {
                continue;
            }
            if held_features == features {
                for scope in scopes {
                    if !held_scopes.contains(scope) {
                        held_scopes.push(scope.clone());
                    }
                }
                return;
            }
            let held_covers = held_features
                .iter()
                .all(|feature| features.contains(feature))
                && scopes.iter().all(|scope| held_scopes.contains(scope));
            if held_covers {
                return;
            }
        }
        self.0.push(need);
    }

    /// Adds one need for each variable that `instance` takes, `instance`
    /// named `shown` and started by `starter`.
    pub fn add_instance(&mut self, shown: &str, instance: &DeploymentInstance, starter: &Starter) {
        self.extend(VariableNeed::each_of(shown, instance, starter));
    }

    /// Adds each need of `other`.
    pub fn extend(&mut self, other: impl IntoIterator<Item = VariableNeed>) {
        for need in other {
            self.add(need);
        }
    }

    /// Adds every need of `other`.
    pub fn merge(&mut self, other: Self) {
        self.extend(other.0);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &VariableNeed> {
        self.0.iter()
    }

    /// Each variable that an instance of these needs takes with
    /// `requirement`, in name order, with each such instance and what can
    /// start it, as one clause.
    pub fn reasons(&self, requirement: Requirement) -> BTreeMap<LaunchVariable, String> {
        let mut grouped: BTreeMap<LaunchVariable, Vec<String>> = BTreeMap::new();
        for need in self.0.iter().filter(|need| need.requirement == requirement) {
            grouped
                .entry(need.variable.clone())
                .or_default()
                .push(need.to_string());
        }
        grouped
            .into_iter()
            .map(|(variable, needs)| (variable, needs.join("; ")))
            .collect()
    }

    /// The refusal of `change` when an instance of these needs requires a
    /// variable that `values`, the values of the launch of the stack, do not
    /// hold: it names each such variable, each instance that requires it and
    /// what can start that instance. A variable that an instance takes as
    /// optional refuses nothing.
    pub fn check(
        &self,
        change: VariableChange,
        values: &LaunchValues,
    ) -> Result<(), MissingLaunchVariables> {
        let missing: BTreeMap<LaunchVariable, String> = self
            .reasons(Requirement::Required)
            .into_iter()
            .filter(|(variable, _)| !values.holds(variable.as_str()))
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(MissingLaunchVariables { change, missing })
        }
    }
}

/// The change that needs launch variables, as a refusal names it: "the
/// launch" or "the join".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariableChange {
    Launch,
    Join,
}

impl std::fmt::Display for VariableChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Launch => "the launch",
            Self::Join => "the join",
        })
    }
}

/// A launch or a join refused because one of its instances requires a
/// launch variable that the launch of the stack does not hold. The CLI does
/// not forward a value with characters that a node cannot receive, and the
/// daemon counts an empty value as no value, so the refusal also names these
/// causes. The values of a stack are those of its launch, so the refusal of
/// a join says to launch the stack again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingLaunchVariables {
    change: VariableChange,
    /// Each missing variable, with what requires it
    /// ([`VariableNeeds::reasons`]).
    missing: BTreeMap<LaunchVariable, String>,
}

impl MissingLaunchVariables {
    /// The variables the change requires and does not get, in name order.
    pub fn variables(&self) -> impl Iterator<Item = &LaunchVariable> {
        self.missing.keys()
    }
}

impl std::fmt::Display for MissingLaunchVariables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let variables: Vec<&LaunchVariable> = self.missing.keys().collect();
        let one = variables.len() == 1;
        let them = if one { "it" } else { "them" };
        let environment = match self.change {
            VariableChange::Launch => {
                format!("the launch environment does not hold {them}, or holds {them}")
            }
            VariableChange::Join => {
                format!("the launch of the stack did not hold {them}, or held {them}")
            }
        };
        let details = if one {
            format!(" {}.", self.missing[variables[0]])
        } else {
            format!(
                "{}.\n",
                crate::error::format_bulleted(
                    self.missing
                        .iter()
                        .map(|(variable, reasons)| format!("`{variable}`: {reasons}")),
                )
            )
        };
        let named = if one {
            format!("`{}`", variables[0])
        } else {
            String::from("each of them")
        };
        let remedy = match self.change {
            VariableChange::Launch => format!("Export {named} in the shell that launches"),
            VariableChange::Join => format!(
                "A join takes each launch variable from the launch of its stack, and none from \
                 its own shell: launch the stack again from a shell that exports {named}"
            ),
        };
        let separator = if one { " " } else { "" };
        write!(
            f,
            "{} needs {}, and {environment} empty or with characters that a node cannot \
             receive:{details}{separator}{remedy}. A value must not be empty, and must hold \
             {SAFE_ENV_VALUE_CHARACTERS} only",
            self.change,
            quoted_series(&variables, "and"),
        )
    }
}

impl std::error::Error for MissingLaunchVariables {}

/// The refusal of a change that places an instance that requires a launch
/// variable on a peer: a value of the launching shell stays on the machine
/// where the user typed it, the coordinator's, so the instance could not
/// get it. `None` when no such instance runs off the coordinator. An
/// instance that takes optional variables alone refuses nothing: on a peer
/// it starts with those that the daemon of the peer holds.
pub fn refuse_peer_placements<'a>(
    instances: impl IntoIterator<Item = &'a DeploymentInstance>,
    placements: &Placements,
    change: VariableChange,
) -> Option<String> {
    let coordinator = placements.coordinator();
    let refusals: Vec<String> = instances
        .into_iter()
        .filter(|instance| instance.env_from_launch.required().next().is_some())
        .filter_map(|instance| {
            let id = instance.instance_id.as_str();
            let machine = placements.of(id);
            (machine != coordinator).then(|| {
                format!(
                    "`{id}` requires {} from the launch, and {change} places it on `{machine}`",
                    instance.env_from_launch.describe_required()
                )
            })
        })
        .collect();
    if refusals.is_empty() {
        return None;
    }
    Some(format!(
        "an instance that requires a launch variable runs on the coordinator `{coordinator}` \
         only, as a value of the launching shell stays on the machine where it was typed; run \
         each of these on the coordinator:{}",
        crate::error::format_bulleted(refusals)
    ))
}

/// The value of each launch variable of a launcher that the environment of
/// its launch holds: not empty, and of characters that a node receives as
/// written. The daemon keeps them, in memory, for the life of the stack, and
/// every instance that the stack starts takes the values of its launch from
/// them. A daemon keeps the values of its own environment in the same form
/// ([`Self::held`]). The debug output names the variables only.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LaunchValues(BTreeMap<LaunchVariable, String>);

impl LaunchValues {
    /// Reads `entries`, the environment that the CLI sent with a launch, in
    /// the order it arrived, against `launch_variables`, every launch
    /// variable of the launcher: the values that the launch keeps, and the
    /// launch variables that the environment holds with no value that a
    /// node can use. An entry that is no launch variable is dropped: it
    /// reaches no node, add or build. An empty value is no value: a shell
    /// that sources a `.env` template with an unset key exports one, and
    /// the CLI sends one for a value that it cannot send as written. So is
    /// a value that a node cannot receive as written
    /// ([`is_safe_env_value`]). The CLI sends each key once; when a goal
    /// gives a launch variable two times, the later entry wins, as it does
    /// in a process environment.
    pub fn read(
        entries: impl IntoIterator<Item = (String, String)>,
        launch_variables: &BTreeSet<LaunchVariable>,
    ) -> (Self, UnusableLaunchVariables) {
        let mut values = BTreeMap::new();
        let mut unusable = BTreeSet::new();
        for (key, value) in entries {
            let Some(variable) = launch_variables.get(key.as_str()) else {
                continue;
            };
            if value.is_empty() || !is_safe_env_value(&value) {
                values.remove(variable);
                unusable.insert(variable.clone());
            } else {
                unusable.remove(variable);
                values.insert(variable.clone(), value);
            }
        }
        (Self(values), UnusableLaunchVariables(unusable))
    }

    /// The value of each of `variables` that `look_up` gives, as a daemon
    /// reads the variables it holds from its own environment, and the
    /// variables it gives no value of that a node can use: absent, empty, or
    /// with characters that a node cannot receive as written.
    pub fn held(
        variables: &BTreeSet<LaunchVariable>,
        look_up: impl Fn(&str) -> Option<String>,
    ) -> (Self, Vec<&LaunchVariable>) {
        let values = Self::parse(
            variables.iter().filter_map(|variable| {
                Some((variable.as_str().to_owned(), look_up(variable.as_str())?))
            }),
            variables,
        );
        let unheld = variables
            .iter()
            .filter(|variable| !values.holds(variable.as_str()))
            .collect();
        (values, unheld)
    }

    /// The values alone of [`Self::read`].
    pub fn parse(
        entries: impl IntoIterator<Item = (String, String)>,
        launch_variables: &BTreeSet<LaunchVariable>,
    ) -> Self {
        Self::read(entries, launch_variables).0
    }

    /// The value of the variable `name`.
    pub fn value_of(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Whether these values hold the variable `name`.
    pub fn holds(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
}

impl std::fmt::Debug for LaunchValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LaunchValues")
            .field(
                &self
                    .0
                    .keys()
                    .map(LaunchVariable::as_str)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// The launch variables that the environment of a launch holds with no value
/// that a node can use: empty, or with characters that a node cannot receive
/// as written. The launch keeps no value of them, so no instance gets one
/// from the launch.
/// A launch that goes on names them, as a required one refuses the launch
/// and an optional one would else be absent with no word.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnusableLaunchVariables(BTreeSet<LaunchVariable>);

impl UnusableLaunchVariables {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The variables, in name order.
    pub fn iter(&self) -> impl Iterator<Item = &LaunchVariable> {
        self.0.iter()
    }
}

impl std::fmt::Display for UnusableLaunchVariables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let variables: Vec<&LaunchVariable> = self.0.iter().collect();
        let them = if variables.len() == 1 { "it" } else { "them" };
        write!(
            f,
            "the shell that launches holds {} empty or with characters that a node cannot \
             receive, so the launch keeps no value of {them} and no instance gets {them} from \
             the launch. A value must not be empty, and must hold {SAFE_ENV_VALUE_CHARACTERS} only",
            quoted_series(&variables, "and"),
        )
    }
}

/// The launch variables of a hosted brain, which the tests of this crate and
/// of the crates that use it share: every way the brain reaches its models
/// is optional, so the brain starts with no provider, and the node decides
/// which way it uses and what an incomplete one means.
#[cfg(any(test, feature = "test-support"))]
pub mod hosted_brain {
    use super::{DeploymentInstance, LaunchValues, LaunchVariables};
    use config::runtime::Name;

    /// The base address of an OpenAI-compatible API.
    pub const BASE: &str = "OPENAI_COMPATIBLE_API_BASE";
    /// The key of that API.
    pub const API_KEY: &str = "OPENAI_COMPATIBLE_API_KEY";
    /// The key of the provider of a model, which the brain calls directly.
    pub const PROVIDER_KEY: &str = "GEMINI_API_KEY";
    /// The declaration as a launcher writes it, out of name order.
    pub const DECLARATION: &str = r#"{ optional: [
        "OPENAI_COMPATIBLE_API_KEY",
        "OPENAI_COMPATIBLE_API_BASE",
        "GEMINI_API_KEY",
    ] }"#;

    /// The declaration, parsed.
    pub fn variables() -> LaunchVariables {
        json5::from_str(DECLARATION).expect("the declaration of the hosted brain parses")
    }

    /// The instance `id`, which takes the declaration.
    pub fn brain(id: &str) -> DeploymentInstance {
        let mut brain = DeploymentInstance::empty(Name::new(id).expect("an instance id"));
        brain.env_from_launch = variables();
        brain
    }

    /// The values that a launch whose environment is `entries` keeps, for a
    /// launcher whose launch variables are those of the declaration.
    pub fn values(entries: &[(&str, &str)]) -> LaunchValues {
        LaunchValues::parse(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
            &variables().names().cloned().collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::runtime::CoreNodeName;

    fn variable(name: &str) -> LaunchVariable {
        LaunchVariable::try_from(name.to_owned()).expect("a launch variable")
    }

    fn name(value: &str) -> Name {
        Name::new(value).expect("a name")
    }

    fn parsed(written: &str) -> LaunchVariables {
        json5::from_str(written).expect(written)
    }

    fn names<'a>(variables: impl IntoIterator<Item = &'a LaunchVariable>) -> Vec<&'a str> {
        variables.into_iter().map(LaunchVariable::as_str).collect()
    }

    /// Launch values that hold each variable of `held`.
    fn values(held: &[&str]) -> LaunchValues {
        LaunchValues(
            held.iter()
                .map(|name| (variable(name), "value".to_owned()))
                .collect(),
        )
    }

    fn entries(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn need(
        variable_name: &str,
        requirement: Requirement,
        instance: &str,
        starter: Starter,
    ) -> VariableNeed {
        VariableNeed {
            variable: variable(variable_name),
            requirement,
            instance: instance.to_owned(),
            starter,
        }
    }

    fn scoped_starter(features: &[&str], scopes: &[&str]) -> Starter {
        Starter::ScopedJoin {
            option: name("demo_arm"),
            features: features.iter().map(|feature| name(feature)).collect(),
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
        }
    }

    fn scoped(
        variable_name: &str,
        instance: &str,
        features: &[&str],
        scopes: &[&str],
    ) -> VariableNeed {
        need(
            variable_name,
            Requirement::Required,
            instance,
            scoped_starter(features, scopes),
        )
    }

    /// The object names the variables that the instance requires and those
    /// that it takes when the launch holds them, each list in name order,
    /// and writes back as the object that it reads.
    #[test]
    fn the_object_names_the_required_and_the_optional_variables() {
        let declared =
            parsed(r#"{ required: ["CAMERA_SERIAL"], optional: ["UPLOAD_URL", "UPLOAD_TOKEN"] }"#);
        assert_eq!(names(declared.required()), ["CAMERA_SERIAL"]);
        assert_eq!(names(declared.optional()), ["UPLOAD_TOKEN", "UPLOAD_URL"]);
        assert_eq!(
            declared.iter().collect::<Vec<_>>(),
            [
                (&variable("CAMERA_SERIAL"), Requirement::Required),
                (&variable("UPLOAD_TOKEN"), Requirement::Optional),
                (&variable("UPLOAD_URL"), Requirement::Optional),
            ]
        );
        assert!(!declared.is_empty());
        let written = json5::to_string(&declared).unwrap();
        assert_eq!(
            json5::from_str::<serde_json::Value>(&written).unwrap(),
            serde_json::json!({
                "required": ["CAMERA_SERIAL"],
                "optional": ["UPLOAD_TOKEN", "UPLOAD_URL"],
            })
        );
        assert_eq!(parsed(&written), declared);
    }

    /// Either list can be left out, and an object with no name is the same
    /// as no object: it writes back as an empty object.
    #[test]
    fn either_list_can_be_left_out() {
        let required = parsed(r#"{ required: ["A_KEY"] }"#);
        assert_eq!(names(required.required()), ["A_KEY"]);
        assert_eq!(required.optional().count(), 0);
        assert_eq!(
            json5::from_str::<serde_json::Value>(&json5::to_string(&required).unwrap()).unwrap(),
            serde_json::json!({ "required": ["A_KEY"] })
        );

        let optional = parsed(r#"{ optional: ["A_KEY"] }"#);
        assert_eq!(optional.required().count(), 0);
        assert_eq!(names(optional.optional()), ["A_KEY"]);

        for written in ["{}", "{ required: [] }", "{ required: [], optional: [] }"] {
            let none = parsed(written);
            assert!(none.is_empty(), "{written}");
            assert_eq!(none, LaunchVariables::default(), "{written}");
        }
        assert_eq!(
            json5::from_str::<serde_json::Value>(
                &json5::to_string(&LaunchVariables::default()).unwrap()
            )
            .unwrap(),
            serde_json::json!({})
        );
    }

    /// Two objects that name the same variables in another order are the
    /// same, and a variable that one requires and the other takes as
    /// optional makes them differ.
    #[test]
    fn the_order_of_the_names_of_a_list_is_no_part_of_it() {
        let ab = parsed(r#"{ required: ["A_KEY", "B_KEY"], optional: ["C_KEY", "D_KEY"] }"#);
        let ba = parsed(r#"{ optional: ["D_KEY", "C_KEY"], required: ["B_KEY", "A_KEY"] }"#);
        assert_eq!(ab, ba);
        assert_ne!(
            parsed(r#"{ required: ["A_KEY"] }"#),
            parsed(r#"{ optional: ["A_KEY"] }"#)
        );
    }

    /// Each name follows the rules of a launch variable, a list names a
    /// variable once, no variable is in both lists, and the object holds the
    /// two keys and no other. Any other form is refused with the form that
    /// the key takes.
    #[test]
    fn a_declaration_that_an_instance_cannot_use_is_refused() {
        for (written, expected) in [
            (
                r#"{ required: ["A", "B", "A"] }"#,
                "`required` names `A` two times; a list of launch variables names each one once",
            ),
            (
                r#"{ optional: ["B", "B"] }"#,
                "`optional` names `B` two times; a list of launch variables names each one once",
            ),
            (
                r#"{ required: ["A", "B"], optional: ["C", "B"] }"#,
                "`B` is in `required` and in `optional`; an instance requires a launch variable, \
                 or takes it when the launch holds it, not both",
            ),
            (
                r#"{ required: ["has-dash"] }"#,
                "`has-dash` is not a valid shell identifier",
            ),
            (
                r#"{ optional: ["LD_PRELOAD"] }"#,
                "`LD_PRELOAD` is reserved",
            ),
            (
                r#"{ required: ["TMPDIR"] }"#,
                "`TMPDIR` is never forwarded by the CLI",
            ),
            (
                r#"{ required: ["A"], sometimes: ["B"] }"#,
                "unknown field `sometimes`, expected `required` or `optional`",
            ),
            (
                r#"["A", "B"]"#,
                "expected an object of two lists of variable names, `{ required: [...], \
                 optional: [...] }`, either of which can be left out",
            ),
            (
                r#""A""#,
                "expected an object of two lists of variable names",
            ),
            (r#"{ required: "A" }"#, "expected opening bracket"),
        ] {
            let error = json5::from_str::<LaunchVariables>(written)
                .expect_err(written)
                .to_string();
            assert!(error.contains(expected), "{written}: {error}");
        }
    }

    /// An instance takes the value of each variable that it names and that
    /// the launch holds, required or optional, in name order, and no value
    /// of a variable that it does not name.
    #[test]
    fn an_instance_takes_each_variable_that_it_names_and_that_the_launch_holds() {
        let declared =
            parsed(r#"{ required: ["CAMERA_SERIAL"], optional: ["UPLOAD_URL", "UPLOAD_TOKEN"] }"#);
        let held = LaunchValues::parse(
            entries(&[
                ("UPLOAD_URL", "https://uploads.example/v1"),
                ("CAMERA_SERIAL", "A12"),
                ("OTHER_KEY", "other"),
            ]),
            &BTreeSet::from([
                variable("CAMERA_SERIAL"),
                variable("UPLOAD_URL"),
                variable("UPLOAD_TOKEN"),
                variable("OTHER_KEY"),
            ]),
        );
        assert_eq!(
            declared.values_taken(&held),
            [
                (&variable("CAMERA_SERIAL"), "A12"),
                (&variable("UPLOAD_URL"), "https://uploads.example/v1"),
            ]
        );
        assert!(declared.values_taken(&LaunchValues::default()).is_empty());
        assert!(
            LaunchVariables::default().values_taken(&held).is_empty(),
            "an instance that names no variable takes none"
        );
    }

    /// A message names the variables of each list of the declaration, in
    /// name order.
    #[test]
    fn a_message_names_the_variables_of_each_list() {
        let declared = parsed(r#"{ required: ["B_KEY", "A_KEY"], optional: ["D_KEY", "C_KEY"] }"#);
        assert_eq!(declared.describe_required(), "`A_KEY`, `B_KEY`");
        assert_eq!(declared.describe_optional(), "`C_KEY`, `D_KEY`");
    }

    /// Each variable of either list that `env_vars` also gives is found, in
    /// name order.
    #[test]
    fn every_variable_that_env_vars_also_gives_is_found() {
        let declared = parsed(r#"{ required: ["C_KEY", "B_KEY"], optional: ["A_KEY"] }"#);
        let env_vars = BTreeMap::from([
            ("C_KEY".to_owned(), "c".to_owned()),
            ("A_KEY".to_owned(), "a".to_owned()),
            ("OTHER".to_owned(), "o".to_owned()),
        ]);
        assert_eq!(names(declared.given_in(&env_vars)), ["A_KEY", "C_KEY"]);
    }

    /// The refusal of one variable given two values is one sentence; the
    /// refusal of several lists each instance and variable.
    #[test]
    fn the_refusal_of_variables_given_two_values_names_each_one() {
        let one = VariableGivenTwoValues {
            instance: "brain_inst".to_owned(),
            variable: variable("GEMINI_API_KEY"),
            declaration_origin: Some("the adjustment in demo.json5".to_owned()),
        };
        let other = VariableGivenTwoValues {
            instance: "planner_inst".to_owned(),
            variable: variable("PLANNER_KEY"),
            declaration_origin: None,
        };
        VariablesGivenTwoValues::refuse(Vec::new()).unwrap();
        assert_eq!(
            VariablesGivenTwoValues::refuse(vec![one.clone()])
                .expect_err("one")
                .to_string(),
            "instance `brain_inst` takes `GEMINI_API_KEY` from the launch in `env_from_launch` \
             (set by the adjustment in demo.json5) and gives it a value in `env_vars`, so the \
             variable would get two values; take it out of one of the two"
        );
        assert_eq!(
            VariablesGivenTwoValues::refuse(vec![one, other])
                .expect_err("two")
                .to_string(),
            "these instances take a variable from the launch and give it a value in `env_vars`, \
             so each of these variables would get two values; take each one out of one of the \
             two:\n  - instance `brain_inst` takes `GEMINI_API_KEY` from the launch in \
             `env_from_launch` (set by the adjustment in demo.json5) and gives it a value in \
             `env_vars`\n  - instance `planner_inst` takes `PLANNER_KEY` from the launch in \
             `env_from_launch` and gives it a value in `env_vars`"
        );
    }

    /// An instance gives one need for each variable that it names, with its
    /// requirement.
    #[test]
    fn an_instance_gives_one_need_for_each_variable_that_it_names() {
        let mut camera = DeploymentInstance::empty(name("camera_inst"));
        camera.env_from_launch =
            parsed(r#"{ required: ["CAMERA_SERIAL"], optional: ["UPLOAD_URL"] }"#);
        let mut needs = VariableNeeds::default();
        needs.add_instance("camera_inst", &camera, &Starter::Launch);
        needs.add_instance("camera_inst", &camera, &Starter::Launch);
        assert_eq!(
            needs.iter().cloned().collect::<Vec<_>>(),
            [
                need(
                    "CAMERA_SERIAL",
                    Requirement::Required,
                    "camera_inst",
                    Starter::Launch
                ),
                need(
                    "UPLOAD_URL",
                    Requirement::Optional,
                    "camera_inst",
                    Starter::Launch
                ),
            ]
        );
        assert!(!needs.is_empty());
        assert!(VariableNeeds::default().is_empty());
    }

    /// A need through a scope that a smaller feature set of the same scope
    /// already gives is left out, and the same need through another scope
    /// adds that scope. The same variable with another requirement is
    /// another need.
    #[test]
    fn a_scoped_need_keeps_its_smallest_feature_sets_and_every_scope() {
        let mut needs = VariableNeeds::default();
        needs.add(scoped("KEY", "brain_inst", &["router"], &["controls_inst"]));
        needs.add(scoped(
            "KEY",
            "brain_inst",
            &["router", "camera"],
            &["controls_inst"],
        ));
        needs.add(scoped("KEY", "brain_inst", &["router"], &["applier_inst"]));
        needs.add(scoped("KEY", "brain_inst", &["camera"], &["controls_inst"]));
        needs.add(scoped(
            "OTHER",
            "brain_inst",
            &["router", "camera"],
            &["controls_inst"],
        ));
        let optional = need(
            "KEY",
            Requirement::Optional,
            "brain_inst",
            scoped_starter(&["router", "camera"], &["controls_inst"]),
        );
        needs.add(optional.clone());

        assert_eq!(
            needs.iter().cloned().collect::<Vec<_>>(),
            [
                scoped(
                    "KEY",
                    "brain_inst",
                    &["router"],
                    &["controls_inst", "applier_inst"]
                ),
                scoped("KEY", "brain_inst", &["camera"], &["controls_inst"]),
                scoped(
                    "OTHER",
                    "brain_inst",
                    &["router", "camera"],
                    &["controls_inst"]
                ),
                optional,
            ]
        );
    }

    /// The reasons group the needs of one requirement by variable, in name
    /// order, and name what the instance does with the variable.
    #[test]
    fn the_reasons_group_the_needs_of_a_requirement_by_variable() {
        let mut needs = VariableNeeds::default();
        needs.add(need(
            "B_KEY",
            Requirement::Required,
            "planner_inst",
            Starter::Launch,
        ));
        needs.add(scoped("A_KEY", "brain_inst", &[], &["controls_inst"]));
        needs.add(need(
            "B_KEY",
            Requirement::Required,
            "helper_inst",
            Starter::Launch,
        ));
        needs.add(need(
            "B_KEY",
            Requirement::Optional,
            "camera_inst",
            Starter::Launch,
        ));
        needs.add(need(
            "C_KEY",
            Requirement::Optional,
            "brain_inst",
            scoped_starter(&["router"], &["controls_inst"]),
        ));

        assert_eq!(
            needs.reasons(Requirement::Required),
            BTreeMap::from([
                (
                    variable("A_KEY"),
                    "`brain_inst` of option `demo_arm` requires it, and stack.join through \
                     `controls_inst` can add a copy of `demo_arm`"
                        .to_owned()
                ),
                (
                    variable("B_KEY"),
                    "`planner_inst` requires it, and the launch starts it; `helper_inst` \
                     requires it, and the launch starts it"
                        .to_owned()
                ),
            ])
        );
        assert_eq!(
            needs.reasons(Requirement::Optional),
            BTreeMap::from([
                (
                    variable("B_KEY"),
                    "`camera_inst` takes it when the launch holds it, and the launch starts it"
                        .to_owned()
                ),
                (
                    variable("C_KEY"),
                    "`brain_inst` of option `demo_arm` takes it when the launch holds it, and \
                     stack.join through `controls_inst` can add a copy of `demo_arm` with the \
                     feature `router`"
                        .to_owned()
                ),
            ])
        );
    }

    /// The refusal of one variable is one sentence: the variable, each
    /// instance that requires it with what can start it, and what to export.
    #[test]
    fn the_refusal_of_one_variable_names_each_instance_and_what_starts_it() {
        let mut needs = VariableNeeds::default();
        needs.add(scoped(
            "GEMINI_API_KEY",
            "brain_inst",
            &[],
            &["framework_controls_inst"],
        ));
        needs.add(need(
            "GEMINI_API_KEY",
            Requirement::Required,
            "planner_inst",
            Starter::Launch,
        ));

        let refusal = needs
            .check(VariableChange::Launch, &values(&[]))
            .expect_err("nothing holds the key")
            .to_string();
        assert_eq!(
            refusal,
            "the launch needs `GEMINI_API_KEY`, and the launch environment does not hold it, or \
             holds it empty or with characters that a node cannot receive: `brain_inst` of \
             option `demo_arm` requires it, and stack.join through `framework_controls_inst` \
             can add a copy of `demo_arm`; `planner_inst` requires it, and the launch starts \
             it. Export `GEMINI_API_KEY` in the shell that launches. A value must not be empty, \
             and must hold letters, digits and `_ - . / : , = @ + %` only"
        );
        needs
            .check(VariableChange::Launch, &values(&["GEMINI_API_KEY"]))
            .unwrap();
    }

    /// The refusal of several variables lists each one, with its own
    /// instances, and names the features and every scope of a scoped need.
    #[test]
    fn the_refusal_of_several_variables_lists_each_one() {
        let mut needs = VariableNeeds::default();
        needs.add(scoped(
            "B_KEY",
            "brain_inst",
            &["router"],
            &["a_inst", "b_inst"],
        ));
        needs.add(scoped(
            "A_KEY",
            "brain_inst",
            &["router", "camera"],
            &["a_inst"],
        ));
        needs.add(need(
            "C_KEY",
            Requirement::Required,
            "planner_inst",
            Starter::Launch,
        ));

        let refusal = needs
            .check(VariableChange::Launch, &values(&["C_KEY"]))
            .expect_err("two keys are missing");
        assert_eq!(names(refusal.variables()), ["A_KEY", "B_KEY"]);
        assert_eq!(
            refusal.to_string(),
            "the launch needs `A_KEY` and `B_KEY`, and the launch environment does not hold \
             them, or holds them empty or with characters that a node cannot receive:\n  - \
             `A_KEY`: `brain_inst` of option `demo_arm` requires it, and stack.join through \
             `a_inst` can add a copy of `demo_arm` with the features `router`, `camera`\n  - \
             `B_KEY`: `brain_inst` of option `demo_arm` requires it, and stack.join through \
             `a_inst` or `b_inst` can add a copy of `demo_arm` with the feature `router`.\n\
             Export each of them in the shell that launches. A value must not be empty, and \
             must hold letters, digits and `_ - . / : , = @ + %` only"
        );
    }

    /// The refusal of a join names the launch of the stack as the one source
    /// of its values, for one variable and for several.
    #[test]
    fn the_refusal_of_a_join_says_to_launch_the_stack_again() {
        let mut needs = VariableNeeds::default();
        needs.add(need(
            "TOOL_KEY",
            Requirement::Required,
            "alpha_tool_inst",
            Starter::Join,
        ));
        assert_eq!(
            needs
                .check(VariableChange::Join, &values(&[]))
                .expect_err("the launch did not hold the key")
                .to_string(),
            "the join needs `TOOL_KEY`, and the launch of the stack did not hold it, or held it \
             empty or with characters that a node cannot receive: `alpha_tool_inst` requires \
             it, and the join starts it. A join takes each launch variable from the launch of \
             its stack, and none from its own shell: launch the stack again from a shell that \
             exports `TOOL_KEY`. A value must not be empty, and must hold letters, digits and \
             `_ - . / : , = @ + %` only"
        );

        needs.add(need(
            "OTHER_KEY",
            Requirement::Required,
            "alpha_tool_inst",
            Starter::Join,
        ));
        assert_eq!(
            needs
                .check(VariableChange::Join, &values(&[]))
                .expect_err("the launch held neither key")
                .to_string(),
            "the join needs `OTHER_KEY` and `TOOL_KEY`, and the launch of the stack did not \
             hold them, or held them empty or with characters that a node cannot receive:\n  - \
             `OTHER_KEY`: `alpha_tool_inst` requires it, and the join starts it\n  - \
             `TOOL_KEY`: `alpha_tool_inst` requires it, and the join starts it.\nA join takes \
             each launch variable from the launch of its stack, and none from its own shell: \
             launch the stack again from a shell that exports each of them. A value must not \
             be empty, and must hold letters, digits and `_ - . / : , = @ + %` only"
        );
    }

    /// A variable that an instance takes as optional refuses nothing: the
    /// check passes with no value of it, in a launch and in a join.
    #[test]
    fn a_missing_optional_variable_refuses_nothing() {
        let mut needs = VariableNeeds::default();
        needs.add_instance(
            "brain_inst",
            &hosted_brain::brain("brain_inst"),
            &Starter::Launch,
        );
        assert_eq!(needs.iter().count(), 3);
        for change in [VariableChange::Launch, VariableChange::Join] {
            needs
                .check(change, &values(&[]))
                .expect("every variable of the brain is optional");
            needs
                .check(change, &values(&[hosted_brain::API_KEY]))
                .expect("the node decides what an endpoint key without its endpoint means");
        }
    }

    /// An instance that requires a launch variable is refused on a peer,
    /// naming the instance, the variables that it requires and the peer.
    /// One that takes optional variables alone, and one with none, may run
    /// there.
    #[test]
    fn an_instance_that_requires_a_launch_variable_is_refused_on_a_peer() {
        let mut brain = DeploymentInstance::empty(name("brain_inst"));
        brain.env_from_launch =
            parsed(r#"{ required: ["GEMINI_API_KEY"], optional: ["TRACE_KEY"] }"#);
        let mut uploader = DeploymentInstance::empty(name("uploader_inst"));
        uploader.env_from_launch = parsed(r#"{ optional: ["UPLOAD_TOKEN"] }"#);
        let mut camera = DeploymentInstance::empty(name("camera_inst"));
        camera.core_node = Some("rig".to_owned());
        let core_node = |value: &str| CoreNodeName::new(value).unwrap();
        let placements = Placements::new(
            core_node("coordinator"),
            BTreeMap::from([
                ("brain_inst".to_owned(), core_node("peer_b")),
                ("uploader_inst".to_owned(), core_node("peer_b")),
                ("camera_inst".to_owned(), core_node("peer_b")),
            ]),
        );

        let refusal = refuse_peer_placements(
            [&brain, &uploader, &camera],
            &placements,
            VariableChange::Join,
        )
        .expect("the brain runs on a peer");
        assert!(
            refusal.contains(
                "`brain_inst` requires `GEMINI_API_KEY` from the launch, and the join places it \
                 on `peer_b`"
            ),
            "{refusal}"
        );
        for runs_on_the_peer in ["uploader_inst", "camera_inst", "TRACE_KEY"] {
            assert!(!refusal.contains(runs_on_the_peer), "{refusal}");
        }
        assert!(
            refuse_peer_placements([&uploader, &camera], &placements, VariableChange::Launch)
                .is_none(),
            "optional variables alone refuse no placement"
        );
        assert!(
            refuse_peer_placements(
                [&brain],
                &Placements::all_on(core_node("coordinator")),
                VariableChange::Launch
            )
            .is_none()
        );
    }

    /// The values of a launch hold each launch variable of the launcher that
    /// its environment holds, the later of two, and no other entry: an
    /// entry that is no launch variable is dropped.
    #[test]
    fn the_values_of_a_launch_hold_its_launch_variables_and_no_other_entry() {
        let launch_variables = BTreeSet::from([
            variable("GEMINI_API_KEY"),
            variable("TWICE_KEY"),
            variable("ABSENT_KEY"),
        ]);
        let held = LaunchValues::parse(
            entries(&[
                ("PATH", "/usr/bin"),
                ("GEMINI_API_KEY", "sentinel-value"),
                ("TWICE_KEY", "first"),
                ("UNDECLARED_KEY", "undeclared"),
                ("TWICE_KEY", "second"),
            ]),
            &launch_variables,
        );

        assert_eq!(held.value_of("GEMINI_API_KEY"), Some("sentinel-value"));
        assert_eq!(held.value_of("TWICE_KEY"), Some("second"));
        assert!(!held.holds("ABSENT_KEY"));
        for dropped in ["PATH", "UNDECLARED_KEY"] {
            assert!(!held.holds(dropped), "`{dropped}` is no launch variable");
        }
    }

    /// A daemon holds the value of each variable that its environment gives
    /// with a usable value, and names each other one: absent, empty, or with
    /// characters that a node cannot receive. It reads no other variable.
    #[test]
    fn a_daemon_holds_the_usable_values_of_its_variables_and_names_the_others() {
        let variables = BTreeSet::from([
            variable("GEMINI_API_KEY"),
            variable("ABSENT_KEY"),
            variable("EMPTY_KEY"),
            variable("UNSAFE_KEY"),
        ]);
        let asked = std::cell::RefCell::new(Vec::new());
        let (held, unheld) = LaunchValues::held(&variables, |name| {
            asked.borrow_mut().push(name.to_owned());
            match name {
                "GEMINI_API_KEY" => Some("sentinel-key".to_owned()),
                "EMPTY_KEY" => Some(String::new()),
                "UNSAFE_KEY" => Some("$(whoami)".to_owned()),
                _ => None,
            }
        });

        assert_eq!(held.value_of("GEMINI_API_KEY"), Some("sentinel-key"));
        assert_eq!(names(unheld), ["ABSENT_KEY", "EMPTY_KEY", "UNSAFE_KEY"]);
        assert_eq!(
            asked.into_inner(),
            ["ABSENT_KEY", "EMPTY_KEY", "GEMINI_API_KEY", "UNSAFE_KEY"]
        );
    }

    /// An empty value and a value that a node cannot receive as written are
    /// no value, and a later one takes back an earlier value.
    #[test]
    fn an_empty_or_unsafe_value_of_a_launch_variable_is_no_value() {
        let launch_variables = BTreeSet::from([variable("GEMINI_API_KEY")]);
        for unusable in ["", "key~with-tilde", "two words", "$(whoami)"] {
            let alone =
                LaunchValues::parse(entries(&[("GEMINI_API_KEY", unusable)]), &launch_variables);
            assert!(!alone.holds("GEMINI_API_KEY"), "`{unusable}`");
            let after_a_value = LaunchValues::parse(
                entries(&[("GEMINI_API_KEY", "first"), ("GEMINI_API_KEY", unusable)]),
                &launch_variables,
            );
            assert!(!after_a_value.holds("GEMINI_API_KEY"), "`{unusable}`");
        }
    }

    /// A launch variable that the environment holds with no usable value is
    /// named, and no other entry is: not a variable with a usable value, not
    /// one that a later entry gives a usable value, and not an entry that
    /// is no launch variable.
    #[test]
    fn a_launch_variable_held_with_no_usable_value_is_named() {
        let launch_variables = BTreeSet::from([
            variable("GEMINI_API_KEY"),
            variable("OPENAI_COMPATIBLE_API_BASE"),
            variable("OPENAI_COMPATIBLE_API_KEY"),
            variable("TRACE_KEY"),
        ]);
        let (values, unusable) = LaunchValues::read(
            entries(&[
                ("GEMINI_API_KEY", "provider-key"),
                ("OPENAI_COMPATIBLE_API_BASE", ""),
                ("OPENAI_COMPATIBLE_API_KEY", "two words"),
                ("TRACE_KEY", ""),
                ("TRACE_KEY", "trace"),
                ("UNDECLARED", ""),
            ]),
            &launch_variables,
        );

        assert!(values.holds("GEMINI_API_KEY"));
        assert!(values.holds("TRACE_KEY"));
        assert!(!values.holds("OPENAI_COMPATIBLE_API_BASE"));
        assert_eq!(
            unusable
                .iter()
                .map(LaunchVariable::as_str)
                .collect::<Vec<_>>(),
            ["OPENAI_COMPATIBLE_API_BASE", "OPENAI_COMPATIBLE_API_KEY"]
        );
        assert_eq!(
            unusable.to_string(),
            "the shell that launches holds `OPENAI_COMPATIBLE_API_BASE` and \
             `OPENAI_COMPATIBLE_API_KEY` empty or with characters that a node cannot receive, \
             so the launch keeps no value of them and no instance gets them from the launch. \
             A value must not be empty, and must hold letters, digits and `_ - . / : , = @ + \
             %` only"
        );

        let (_, one) = LaunchValues::read(
            entries(&[("GEMINI_API_KEY", "key~with-tilde")]),
            &launch_variables,
        );
        assert_eq!(
            one.to_string(),
            "the shell that launches holds `GEMINI_API_KEY` empty or with characters that a \
             node cannot receive, so the launch keeps no value of it and no instance gets it \
             from the launch. A value must not be empty, and must hold letters, digits and \
             `_ - . / : , = @ + %` only"
        );
        assert!(
            LaunchValues::read(entries(&[("GEMINI_API_KEY", "key")]), &launch_variables)
                .1
                .is_empty()
        );
    }

    /// The debug output of the launch values names the variables only.
    #[test]
    fn the_debug_output_names_the_variables_only() {
        let held = LaunchValues::parse(
            entries(&[("GEMINI_API_KEY", "sentinel-value"), ("PATH", "/usr/bin")]),
            &BTreeSet::from([variable("GEMINI_API_KEY")]),
        );
        assert_eq!(format!("{held:?}"), r#"LaunchValues(["GEMINI_API_KEY"])"#);
    }

    /// The hosted brain takes a direct provider key, an endpoint with its
    /// key, an endpoint without its key, and no provider at all: every one
    /// reaches the instance as the launch holds it.
    #[test]
    fn the_hosted_brain_takes_what_the_launch_holds_of_its_providers() {
        use hosted_brain::{API_KEY, BASE, PROVIDER_KEY};
        let brain = hosted_brain::variables();
        let taken = |held: &[(&str, &str)]| -> Vec<(String, String)> {
            brain
                .values_taken(&hosted_brain::values(held))
                .into_iter()
                .map(|(variable, value)| (variable.as_str().to_owned(), value.to_owned()))
                .collect()
        };
        assert_eq!(
            taken(&[(PROVIDER_KEY, "provider-key")]),
            entries(&[(PROVIDER_KEY, "provider-key")])
        );
        assert_eq!(
            taken(&[(API_KEY, "api-key"), (BASE, "http://127.0.0.1:8000/v1")]),
            entries(&[(BASE, "http://127.0.0.1:8000/v1"), (API_KEY, "api-key")])
        );
        assert_eq!(
            taken(&[(BASE, "http://127.0.0.1:8000/v1")]),
            entries(&[(BASE, "http://127.0.0.1:8000/v1")])
        );
        assert!(taken(&[]).is_empty());
    }
}
