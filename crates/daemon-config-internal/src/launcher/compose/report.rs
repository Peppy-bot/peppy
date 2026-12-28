//! The audit trail of one composition: what was selected, which adjustments
//! applied (with the values they replaced), and which were skipped (and
//! why). `peppy stack resolve` prints it; a launch holds it for the echo.

use super::super::composition::copy_adjustments_origin;
use super::super::launch_variables::LaunchVariables;
use super::super::types::LinkValue;
use super::copy::CopyRecord;
use super::select::{PartMachines, UnitSelection};
use config::AnyType;
use config::node::RestartDeclaration;
use config::rate::TopicRateOverrides;
use config::runtime::{CopyName, LinkTarget, Name};
use std::collections::BTreeMap;

/// One field an adjustment wrote, with the value it replaced.
#[derive(Debug, Clone, PartialEq)]
pub enum AppliedChange {
    Argument {
        key: String,
        old: Option<AnyType>,
        new: AnyType,
    },
    LinkSet {
        slot: String,
        old: Option<LinkValue>,
        new: LinkValue,
    },
    LinkAdded {
        slot: String,
        target: LinkTarget,
    },
    LinkRemoved {
        slot: String,
        old: LinkValue,
    },
    Clock {
        old: Option<Name>,
        new: Name,
    },
    /// The scope of one daemon target the instance serves.
    DaemonScope {
        daemon_target: String,
        old: Option<serde_json::Value>,
        new: serde_json::Value,
    },
    /// The restart policy of the instance.
    Restart {
        old: Option<RestartDeclaration>,
        new: RestartDeclaration,
    },
    /// The variables the instance takes from the launch environment.
    EnvFromLaunch {
        old: LaunchVariables,
        new: LaunchVariables,
    },
    /// The rates stated for the topics the instance emits.
    TopicRates {
        old: Option<TopicRateOverrides>,
        new: TopicRateOverrides,
    },
}

impl AppliedChange {
    /// The written field, `arguments.<key>`, `links.<slot>`,
    /// `framework.clock`, `framework.restart`, `framework.topic_rates`,
    /// `daemon_scopes.<target>` or `env_from_launch`.
    pub fn field(&self) -> String {
        match self {
            Self::Argument { key, .. } => format!("arguments.{key}"),
            Self::LinkSet { slot, .. }
            | Self::LinkAdded { slot, .. }
            | Self::LinkRemoved { slot, .. } => format!("links.{slot}"),
            Self::Clock { .. } => String::from("framework.clock"),
            Self::DaemonScope { daemon_target, .. } => {
                format!("daemon_scopes.{daemon_target}")
            }
            Self::Restart { .. } => String::from("framework.restart"),
            Self::EnvFromLaunch { .. } => String::from("env_from_launch"),
            Self::TopicRates { .. } => String::from("framework.topic_rates"),
        }
    }

    /// The value the change leaves in its field, as a conflict names it.
    pub(super) fn written(&self) -> String {
        match self {
            Self::Argument { new, .. } => render_argument(new),
            Self::LinkSet { new, .. } => render(new),
            Self::LinkAdded { target, .. } => format!("+ {target}"),
            Self::LinkRemoved { .. } => String::from("(absent)"),
            Self::Clock { new, .. } => new.to_string(),
            Self::DaemonScope { new, .. } => render(new),
            Self::Restart { new, .. } => new.launcher_spelling(),
            Self::EnvFromLaunch { new, .. } => render(new),
            Self::TopicRates { new, .. } => render(new),
        }
    }

    fn render(&self) -> String {
        match self {
            Self::Argument { old, new, .. } => render_argument_change(old.as_ref(), new),
            Self::LinkSet { old, new, .. } => {
                format!("{} -> {}", render_option(old.as_ref()), render(new))
            }
            Self::LinkAdded { target, .. } => format!("+ {target}"),
            Self::LinkRemoved { old, .. } => format!("removed (was {})", render(old)),
            Self::Clock { old, new } => transition(old.as_ref().map(Name::to_string), new.as_ref()),
            Self::Restart { old, new } => transition(
                old.as_ref().map(RestartDeclaration::launcher_spelling),
                &new.launcher_spelling(),
            ),
            Self::DaemonScope { old, new, .. } => {
                format!("{} -> {}", render_option(old.as_ref()), render(new))
            }
            Self::EnvFromLaunch { old, new } => {
                format!("{} -> {}", render(old), render(new))
            }
            Self::TopicRates { old, new } => {
                format!("{} -> {}", render_option(old.as_ref()), render(new))
            }
        }
    }
}

/// `old -> new` for a framework knob, `(absent)` standing for a knob the
/// entry did not write.
pub(super) fn transition(old: Option<String>, new: &str) -> String {
    format!(
        "{} -> {new}",
        old.unwrap_or_else(|| String::from("(absent)"))
    )
}

/// What one applied adjustment did: the target and field it touched, the
/// before and after, and the launcher entry it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedAdjustment {
    pub target: String,
    pub change: AppliedChange,
    pub origin: String,
}

/// Why an adjustment did not run.
#[derive(Debug, Clone)]
pub enum SkipReason {
    /// The target the selection resolved to does not define this instance:
    /// a top-level write to `sim_inst` does not run when the robot is real.
    TargetAbsent,
    /// The `when` guard named an axis whose selected option is not the one
    /// the guard requires.
    GuardNotMet(String),
    /// The adjustment runs in each copy of the axis carried here, whose own
    /// report carries it: its guard names the axis, or its target is one
    /// that only the axis's options define. One line per such axis.
    RunsInCopies(String),
}

impl SkipReason {
    fn render(&self) -> String {
        match self {
            Self::TargetAbsent => "target is not in this selection".to_owned(),
            Self::GuardNotMet(guard) => format!("guard {guard} is not met"),
            Self::RunsInCopies(axis) => {
                format!("axis {axis} runs as copies; the adjustment runs in each copy")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct SkippedAdjustment {
    pub target: String,
    pub reason: SkipReason,
    pub origin: String,
}

#[derive(Debug, Clone, Default)]
pub struct CompositionReport {
    /// The stack's resolution: the launcher's own axes and those of the
    /// options they selected.
    pub selection: UnitSelection,
    pub copies: Vec<CopyRecord>,
    /// The machine of each placed part of each copy, by copy and own axis:
    /// the parts the words place, which the launch and the join place there.
    pub part_machines: BTreeMap<CopyName, PartMachines>,
    pub applied: Vec<AppliedAdjustment>,
    pub skipped: Vec<SkippedAdjustment>,
}

impl CompositionReport {
    /// What was selected, one line for the stack (when the launcher has
    /// axes of its own) and one per copy, each placed part with its machine:
    /// what a launch echoes before anything runs.
    pub fn selection_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let echo = self.selection.echo();
        if !echo.is_empty() {
            lines.push(format!("components: {echo}"));
        }
        lines.extend(self.copies.iter().map(|copy| {
            format!(
                "copy {}: {}",
                copy.name,
                copy.selection.placed_echo(self.parts_of(&copy.name))
            )
        }));
        lines
    }

    /// The machine of each placed part of the copy `name`, by own axis.
    pub fn parts_of(&self, name: &CopyName) -> &PartMachines {
        static NONE: PartMachines = PartMachines::new();
        self.part_machines.get(name).unwrap_or(&NONE)
    }

    /// Every applied adjustment with the value it replaced, then every
    /// skipped one with its reason.
    fn adjustment_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.applied.is_empty() {
            lines.push(String::from("adjustments applied:"));
            for entry in &self.applied {
                lines.push(format!(
                    "  {}.{}: {}  ({})",
                    entry.target,
                    entry.change.field(),
                    entry.change.render(),
                    entry.origin
                ));
            }
        }
        if !self.skipped.is_empty() {
            lines.push(String::from("adjustments skipped:"));
            for entry in &self.skipped {
                lines.push(format!(
                    "  {}: {}  ({})",
                    entry.target,
                    entry.reason.render(),
                    entry.origin
                ));
            }
        }
        lines
    }

    /// The report body `peppy stack resolve` writes to stderr.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = self.selection_lines();
        lines.extend(self.adjustment_lines());
        lines
    }

    /// Folds one copy of a launch in: its record, and the adjustments it
    /// applied and skipped, attributed.
    pub(super) fn add_copy(
        &mut self,
        copy: CopyRecord,
        parts: PartMachines,
        applied: Vec<AppliedAdjustment>,
        skipped: Vec<SkippedAdjustment>,
    ) {
        if !parts.is_empty() {
            self.part_machines.insert(copy.name.clone(), parts);
        }
        self.applied.extend(applied.into_iter().map(|mut entry| {
            entry.origin = attributed(&copy, &entry.origin, &entry.target);
            entry
        }));
        self.skipped.extend(skipped.into_iter().map(|mut entry| {
            entry.origin = attributed(&copy, &entry.origin, &entry.target);
            entry
        }));
        self.copies.push(copy);
    }

    /// Folds one join's whole report in: its copy and the entries that copy
    /// already carries, attributed when it was composed.
    pub(super) fn absorb(&mut self, joined: Self) {
        self.copies.extend(joined.copies);
        self.part_machines.extend(joined.part_machines);
        self.applied.extend(joined.applied);
        self.skipped.extend(joined.skipped);
    }
}

/// Where one line of a copy's report came from: the origin alone when the
/// copy runs the instance or the line is the copy's own adjustment, the
/// copy behind it otherwise, so a line about an instance the copy does not
/// run says which copy asked for it.
fn attributed(copy: &CopyRecord, origin: &str, target: &str) -> String {
    if copy.owns_instance(target) || origin == copy_adjustments_origin(&copy.name) {
        origin.to_owned()
    } else {
        format!("{origin}, copy `{}`", copy.name)
    }
}

const UNRENDERABLE: &str = "(unrenderable)";

fn render_argument(value: &AnyType) -> String {
    if value.has_only_finite_numbers() {
        return render(value);
    }
    // JSON maps nonfinite numbers to null. Conflict checks compare these strings.
    let Ok(text) = json5::to_string(value) else {
        return UNRENDERABLE.into();
    };
    text.lines().map(str::trim_start).collect()
}

pub(super) fn render_argument_change(old: Option<&AnyType>, new: &AnyType) -> String {
    transition(old.map(render_argument), &render_argument(new))
}

pub(super) fn render<T: serde::Serialize>(value: &T) -> String {
    struct ReportFormat;

    impl serde_json::ser::Formatter for ReportFormat {
        fn write_f64<W: std::io::Write + ?Sized>(
            &mut self,
            writer: &mut W,
            value: f64,
        ) -> std::io::Result<()> {
            write!(writer, "{value}")
        }
    }

    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut bytes, ReportFormat);
    if value.serialize(&mut serializer).is_err() {
        return UNRENDERABLE.into();
    }
    String::from_utf8(bytes).unwrap_or_else(|_| UNRENDERABLE.into())
}

/// Renders an optional value: the value, or `(absent)`.
pub(super) fn render_option<T: serde::Serialize>(value: Option<&T>) -> String {
    match value {
        Some(value) => render(value),
        None => String::from("(absent)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_with_an_invalid_json_key_keeps_the_report_readable() {
        let value = BTreeMap::from([((1, 2), 3)]);
        assert_eq!(render(&value), "(unrenderable)");
    }

    #[test]
    fn a_nonfinite_argument_stays_distinct_from_null_on_one_line() {
        let value = AnyType::Array(vec![AnyType::Float(f64::INFINITY)]);
        let change = AppliedChange::Argument {
            key: "limit".into(),
            old: Some(AnyType::Null),
            new: value.clone(),
        };
        let written = change.written();
        assert_eq!(written.lines().count(), 1);
        assert_eq!(json5::from_str::<AnyType>(&written).unwrap(), value);
        assert_eq!(change.render(), format!("null -> {written}"));
    }
}
