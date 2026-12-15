//! Validation of an exposure against its contracts and daemon interfaces,
//! and the catalog it derives.
//!
//! [`build_exposure_bundle`] is a pure function: the exposure document, the
//! resolved contracts and the daemon interfaces go in, the validated
//! exposure (the bundle beside the member behind each of its entries) or the
//! full list of violations comes out. It runs identically in a hub's index
//! check, when a server starts, and in tests; resolving contract bytes out of
//! the repository machinery, and the interfaces out of the ones peppy
//! serves, is the caller's job. A member of a contract and a member of an
//! interface go through one derivation.

use crate::bundle::{
    BundleContractPin, BundleDaemonTarget, BundleIdentity, BundleServer, BundleSurface,
    CallRecordEntry, DescribeEntry, EXPOSURE_BUNDLE_FORMAT, ExposureBundle, ListEntry,
    PictureEntry, ResourceEntry, ResourcePolicies, RobotCatalog, RobotContractPin,
    SCHEMA_MAPPING_VERSION, TaskEntry, ToolEntry,
};
use crate::document::{
    ActionExposure, ArgumentName, ExposureSurface, McpExposure, PictureTool, ROBOT_ARGUMENT,
    RobotSurface, ServiceExposure, TargetSource, TopicExposure,
};
use crate::policy::{GoalBound, ImageRepresentation};
use crate::schema::{
    MaxSerializedSize, empty_object_schema, integer_bounds, max_serialized_json_bytes,
    message_format_to_json_schema, without_root_member,
};
use peppy_config_model::contract_member::ContractMarks;
use peppy_config_model::failure_kind::{ContractKinds, MemberFailureKinds, MemberSection};
use peppy_config_model::fingerprint::ManifestFingerprint;
use peppy_config_model::mark::Marks;
use peppy_config_model::node::{
    InterfaceKind, MessageFormat, NativeEmittedTopic, NativeExposedAction, NativeExposedService,
    SchemaType, TypeToken,
};
use peppy_config_model::type_token_name;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

/// The members a contract or a daemon interface declares, in the contract
/// format, the failure kinds it declares and that each of them gives, and
/// the marks of each member.
#[derive(Debug, Clone, Copy)]
pub struct DeclaredMembers<'a> {
    pub topics: &'a [NativeEmittedTopic],
    pub services: &'a [NativeExposedService],
    pub actions: &'a [NativeExposedAction],
    pub failure_kinds: &'a ContractKinds,
    pub marks: &'a ContractMarks,
}

/// One contract as resolved for validation: its identity, the fingerprint of
/// the exact bytes it was parsed from (so pin equality is checked against
/// content rather than trust), and the members it declares.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedContract<'a> {
    pub name: &'a str,
    pub tag: &'a str,
    pub sha256: &'a ManifestFingerprint,
    pub members: DeclaredMembers<'a>,
}

/// One daemon interface as this peppy serves it: its identity and the
/// members it declares. It carries no fingerprint, because an interface is
/// compiled into peppy and never pinned.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedInterface<'a> {
    pub name: &'a str,
    pub tag: &'a str,
    pub members: DeclaredMembers<'a>,
}

/// The verdict when an exposure does not validate: every violation found,
/// not just the first, so an author fixes the document in one pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExposureValidationError {
    pub violations: Vec<String>,
}

impl fmt::Display for ExposureValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the exposure does not validate against its contracts and daemon interfaces:"
        )?;
        for violation in &self.violations {
            write!(f, "\n  - {violation}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ExposureValidationError {}

/// Where the member behind one catalog entry comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberSource {
    /// The contract slot behind the entry's target; its `link_id` is the
    /// entry's `target`.
    Slot(BundleContractPin),
    /// The daemon interface behind the entry's target, which the daemon
    /// that started the server serves.
    Daemon(BundleDaemonTarget),
}

/// The member behind one catalog entry, as validation resolved it: the
/// source the entry's target draws from, the member it selects as that
/// source declares it, the failure kinds the member can give, and the marks
/// that its source gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundMember<M> {
    pub source: MemberSource,
    pub member: M,
    pub failure_kinds: MemberFailureKinds,
    pub marks: Marks,
}

impl<M: Clone> BoundMember<M> {
    fn new(
        source: &MemberSource,
        member: &M,
        failure_kinds: MemberFailureKinds,
        marks: Marks,
    ) -> Self {
        Self {
            source: source.clone(),
            member: member.clone(),
            failure_kinds,
            marks,
        }
    }
}

/// A validated exposure: its bundle, and behind each entry the member
/// validation checked it against, so a server binds an entry to that member
/// rather than looking it up again by name.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedExposure {
    pub bundle: ExposureBundle,
    resources: Vec<BoundMember<NativeEmittedTopic>>,
    tools: Vec<BoundMember<NativeExposedService>>,
    tasks: Vec<BoundMember<NativeExposedAction>>,
}

impl ValidatedExposure {
    /// Each resource entry with the topic behind it.
    pub fn resources(
        &self,
    ) -> impl Iterator<Item = (&ResourceEntry, &BoundMember<NativeEmittedTopic>)> {
        self.bundle.resources.iter().zip(&self.resources)
    }

    /// Each tool entry with the service behind it.
    pub fn tools(&self) -> impl Iterator<Item = (&ToolEntry, &BoundMember<NativeExposedService>)> {
        self.bundle.tools.iter().zip(&self.tools)
    }

    /// Each task entry with the action behind it.
    pub fn tasks(&self) -> impl Iterator<Item = (&TaskEntry, &BoundMember<NativeExposedAction>)> {
        self.bundle.tasks.iter().zip(&self.tasks)
    }
}

/// Validate `exposure` against `contracts` and `interfaces` and derive its
/// bundle.
///
/// Validation succeeds only when every selected member exists in the
/// contract or daemon interface its target references, with the expected
/// kind, every message definition translates under the canonical schema
/// mapping, representation policies name real members with the right types,
/// `restrict` bounds fit their members, size limits hold wherever a payload
/// has a finite maximum, every author pin matches the resolved contract's
/// bytes, and every daemon target sits on a fixed surface. The bundle's
/// contract pins carry the resolved fingerprints, which is what a pin-less
/// reference is validated against; its daemon targets carry the interface
/// each one names. A topic that declares a `picture` adds its picture tool to
/// the bundle beside its resource.
pub fn build_exposure_bundle(
    exposure: &McpExposure,
    contracts: &[ResolvedContract<'_>],
    interfaces: &[ResolvedInterface<'_>],
) -> Result<ValidatedExposure, ExposureValidationError> {
    let mut violations = Vec::new();

    let mut by_identity: BTreeMap<(&str, &str), &ResolvedContract<'_>> = BTreeMap::new();
    for resolved in contracts {
        if by_identity
            .insert((resolved.name, resolved.tag), resolved)
            .is_some()
        {
            violations.push(format!(
                "contract `{}:{}` was provided more than once",
                resolved.name, resolved.tag
            ));
        }
    }
    let mut interfaces_by_identity: BTreeMap<(&str, &str), &ResolvedInterface<'_>> =
        BTreeMap::new();
    for resolved in interfaces {
        if interfaces_by_identity
            .insert((resolved.name, resolved.tag), resolved)
            .is_some()
        {
            violations.push(format!(
                "daemon interface `{}:{}` was provided more than once",
                resolved.name, resolved.tag
            ));
        }
    }

    let robots = match &exposure.surface {
        ExposureSurface::Fixed { .. } => None,
        ExposureSurface::PerRobot { robots, .. } => Some(robots),
    };
    // Each contract target's slot with the argument its calls name a member
    // by, which only a per-robot surface's slot carries.
    let mut pins: Vec<(BundleContractPin, Option<String>)> = Vec::new();
    let mut daemon_targets: Vec<BundleDaemonTarget> = Vec::new();
    let mut resources = Vec::new();
    let mut resource_members = Vec::new();
    let mut tools = Vec::new();
    let mut tool_members = Vec::new();
    let mut tasks = Vec::new();
    let mut task_members = Vec::new();
    let mut pictures = Vec::new();

    for (target_name, target, argument) in exposure.surface.targets() {
        let source_label = target.source.to_string();
        let (source, members) = match &target.source {
            TargetSource::Contract(reference) => {
                let Some(contract) =
                    by_identity.get(&(reference.name.as_str(), reference.tag.as_str()))
                else {
                    violations.push(format!(
                        "target `{target_name}` references {source_label}, which was not provided"
                    ));
                    continue;
                };
                if let Some(pinned) = &reference.sha256
                    && contract.sha256 != pinned
                {
                    violations.push(format!(
                        "target `{target_name}` pins {source_label} at sha256 `{pinned}`, but the \
                         resolved document's bytes fingerprint to `{}`",
                        contract.sha256
                    ));
                    continue;
                }
                let slot = BundleContractPin {
                    name: reference.name.as_str().to_string(),
                    tag: reference.tag.clone(),
                    sha256: contract.sha256.to_string(),
                    link_id: target_name.clone(),
                };
                (MemberSource::Slot(slot), contract.members)
            }
            TargetSource::Daemon(reference) => {
                if robots.is_some() {
                    violations.push(format!(
                        "target `{target_name}` names {source_label} on a per-robot surface; a \
                         daemon target belongs in an exposure without `robots`"
                    ));
                    continue;
                }
                let Some(interface) =
                    interfaces_by_identity.get(&(reference.name.as_str(), reference.tag.as_str()))
                else {
                    violations.push(format!(
                        "target `{target_name}` references {source_label}, which was not provided"
                    ));
                    continue;
                };
                let daemon = BundleDaemonTarget {
                    target: target_name.clone(),
                    name: reference.name.as_str().to_string(),
                    tag: reference.tag.clone(),
                };
                (MemberSource::Daemon(daemon), interface.members)
            }
        };
        // The arguments the server adds to every call on this target: the
        // robot's name on a per-robot surface, and the member's name on a
        // target a robot fills any number of times.
        let routing: Vec<&str> = robots
            .is_some()
            .then_some(ROBOT_ARGUMENT)
            .into_iter()
            .chain(argument.map(ArgumentName::as_str))
            .collect();

        for topic in &target.topics {
            let Some(declared) = find_topic(&members, &topic.member) else {
                violations.push(missing_member_violation(
                    target_name,
                    MemberKind::Topic,
                    &topic.member,
                    &source_label,
                    &members,
                ));
                continue;
            };
            let Some(entry) = check_topic(target_name, topic, declared, &mut violations) else {
                continue;
            };
            if let Some(picture) = &topic.picture {
                pictures.push(picture_entry(picture, &entry, &routing));
            }
            resources.push(entry);
            resource_members.push(BoundMember::new(
                &source,
                declared,
                MemberFailureKinds::peppy_only(),
                members.marks.of(InterfaceKind::Topic, &declared.name),
            ));
        }

        for service in &target.services {
            let Some(declared) = find_service(&members, &service.member) else {
                violations.push(missing_member_violation(
                    target_name,
                    MemberKind::Service,
                    &service.member,
                    &source_label,
                    &members,
                ));
                continue;
            };
            let Some(entry) =
                check_service(target_name, service, declared, &routing, &mut violations)
            else {
                continue;
            };
            tools.push(entry);
            let failure_kinds = members
                .failure_kinds
                .of(MemberSection::Service, &declared.name);
            let marks = members.marks.of(InterfaceKind::Service, &declared.name);
            tool_members.push(BoundMember::new(&source, declared, failure_kinds, marks));
        }

        for action in &target.actions {
            let Some(declared) = find_action(&members, &action.member) else {
                violations.push(missing_member_violation(
                    target_name,
                    MemberKind::Action,
                    &action.member,
                    &source_label,
                    &members,
                ));
                continue;
            };
            let Some(entry) = check_action(
                target_name,
                action,
                declared,
                &source_label,
                &routing,
                &mut violations,
            ) else {
                continue;
            };
            tasks.push(entry);
            let failure_kinds = members
                .failure_kinds
                .of(MemberSection::Action, &declared.name);
            let marks = members.marks.of(InterfaceKind::Action, &declared.name);
            task_members.push(BoundMember::new(&source, declared, failure_kinds, marks));
        }
        match source {
            MemberSource::Slot(slot) => pins.push((slot, argument.map(ToString::to_string))),
            MemberSource::Daemon(daemon) => daemon_targets.push(daemon),
        }
    }

    let surface = match robots {
        None => BundleSurface::Fixed {
            contracts: pins.into_iter().map(|(pin, _)| pin).collect(),
            daemon_targets,
        },
        Some(robots) => BundleSurface::PerRobot {
            robots: robot_catalog(robots, &tools, &mut violations),
            contracts: pins
                .into_iter()
                .map(|(pin, argument)| RobotContractPin { pin, argument })
                .collect(),
        },
    };

    if !violations.is_empty() {
        return Err(ExposureValidationError { violations });
    }

    Ok(ValidatedExposure {
        bundle: ExposureBundle {
            bundle_format: EXPOSURE_BUNDLE_FORMAT,
            schema_mapping_version: SCHEMA_MAPPING_VERSION,
            exposure: BundleIdentity {
                name: exposure.manifest.name.as_str().to_string(),
                tag: exposure.manifest.tag.clone(),
            },
            server: BundleServer {
                title: exposure.server.title.clone(),
                instructions: exposure.server.instructions.clone(),
            },
            surface,
            resources,
            tools,
            tasks,
            call_record: exposure.call_record.as_ref().map(|record| CallRecordEntry {
                name: record.tool.as_str().to_string(),
                description: record.description.clone(),
                keep: record.keep,
            }),
            pictures,
        },
        resources: resource_members,
        tools: tool_members,
        tasks: task_members,
    })
}

/// Adds the routing arguments to a tool's derived input schema, as required
/// string properties. A contract request field of the same name is a
/// violation: the server could not tell the two apart. Returns whether the
/// schema is usable.
fn add_routing_arguments(
    context: &str,
    routing: &[&str],
    request_format: Option<&MessageFormat>,
    input_schema: &mut Value,
    violations: &mut Vec<String>,
) -> bool {
    let mut usable = true;
    for argument in routing {
        if request_format.is_some_and(|format| format.0.contains_key(*argument)) {
            violations.push(format!(
                "{context}: the request format declares `{argument}`, the name the server \
                 adds to every call as a routing argument; rename the argument in the exposure"
            ));
            usable = false;
        }
    }
    if !usable {
        return false;
    }
    insert_routing_arguments(routing, input_schema);
    true
}

/// Writes the routing arguments into an input schema, as required string
/// properties.
fn insert_routing_arguments(routing: &[&str], input_schema: &mut Value) {
    if routing.is_empty() {
        return;
    }
    let Some(schema) = input_schema.as_object_mut() else {
        return;
    };
    let properties = schema
        .entry("properties")
        .or_insert_with(|| Value::Object(Default::default()));
    if let Some(properties) = properties.as_object_mut() {
        for argument in routing {
            properties.insert(
                (*argument).to_string(),
                serde_json::json!({ "type": "string" }),
            );
        }
    }
    let required = schema
        .entry("required")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(required) = required.as_array_mut() {
        required.extend(routing.iter().map(|argument| Value::from(*argument)));
    }
}

/// The picture tool of a topic whose resource validates: it takes the
/// routing arguments alone and answers with the document of the resource's
/// snapshot.
fn picture_entry(
    picture: &PictureTool,
    resource: &ResourceEntry,
    routing: &[&str],
) -> PictureEntry {
    let mut input_schema = empty_object_schema();
    insert_routing_arguments(routing, &mut input_schema);
    PictureEntry {
        name: picture.tool.to_string(),
        description: picture.description.clone(),
        target: resource.target.clone(),
        member: resource.member.clone(),
        resource: resource.name.clone(),
        input_schema,
        output_schema: resource.schema.clone(),
    }
}

/// The per-robot surface of the bundle: each `describe` entry resolved to
/// the tool the listing calls it through.
fn robot_catalog(
    robots: &RobotSurface,
    tools: &[ToolEntry],
    violations: &mut Vec<String>,
) -> RobotCatalog {
    let mut describe = Vec::with_capacity(robots.describe.len());
    for (key, entry) in &robots.describe {
        let context = format!("`robots.describe.{key}`");
        // The document check holds every `describe` entry to a service its
        // target selects, so an entry with no tool is one whose member did
        // not validate, already reported under the target.
        let Some(tool) = tools
            .iter()
            .find(|tool| tool.target == entry.target && tool.member == entry.service)
        else {
            continue;
        };
        // The listing calls the service with the robot alone.
        let takes: Vec<&str> = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|properties| properties.keys())
            .map(String::as_str)
            .filter(|name| *name != ROBOT_ARGUMENT)
            .collect();
        if !takes.is_empty() {
            violations.push(format!(
                "{context}: service `{}` of target `{}` takes `{}`, and the listing reads a \
                 service that takes no request; describe the robot through one that takes none",
                entry.service,
                entry.target,
                takes.join("`, `")
            ));
        }
        describe.push(DescribeEntry {
            key: key.clone(),
            target: entry.target.clone(),
            tool: tool.name.clone(),
        });
    }
    RobotCatalog {
        list: ListEntry {
            name: robots.list.tool.to_string(),
            description: robots.list.description.clone(),
        },
        describe,
    }
}

/// The resource entry of a topic that validates; `None` records why it
/// does not. Under a representation the entry's schema is the schema of the
/// snapshot's document: the message without the member the blob carries.
fn check_topic(
    target_name: &str,
    topic: &TopicExposure,
    declared: &NativeEmittedTopic,
    violations: &mut Vec<String>,
) -> Option<ResourceEntry> {
    let context = format!("target `{target_name}` topic `{}`", topic.member);
    let format = declared.message_format.as_ref();
    let schema = derive_schema(format, &context, violations);

    if let Some(representation) = &topic.representation {
        check_representation(&context, representation, format, violations);
    }

    check_topic_size_policy(&context, topic, format, violations);

    let schema = document_schema(schema?, topic.representation.as_ref());
    Some(ResourceEntry {
        name: topic.resource.as_str().to_string(),
        uri: format!("peppy://resource/{}", topic.resource),
        description: topic.description.clone(),
        target: target_name.to_string(),
        member: topic.member.clone(),
        policies: ResourcePolicies {
            freshness: topic.freshness,
            update: topic.update,
            representation: topic.representation.clone(),
            max_result_bytes: topic.max_result_bytes,
            on_oversize: topic.on_oversize,
        },
        schema,
    })
}

/// The schema of what a member's message leaves as the document: the
/// whole message, less the member a representation shows as the picture.
fn document_schema(schema: Value, representation: Option<&ImageRepresentation>) -> Value {
    match representation {
        Some(representation) => without_root_member(schema, representation.data()),
        None => schema,
    }
}

/// A topic with a statically bounded payload is checked at validation; a
/// topic without one must carry the runtime size policy instead. Whether a
/// payload is bounded is read from the message format alone: an image
/// representation changes the content a client sees, not the format the
/// bound is computed from.
fn check_topic_size_policy(
    context: &str,
    topic: &TopicExposure,
    format: Option<&MessageFormat>,
    violations: &mut Vec<String>,
) {
    let max = match format {
        // `{}`.
        None => MaxSerializedSize::Bounded(2),
        Some(format) => max_serialized_json_bytes(format),
    };
    match max {
        MaxSerializedSize::Unbounded => {
            if topic.max_result_bytes.is_none() || topic.on_oversize.is_none() {
                violations.push(format!(
                    "{context}: the topic's payload has no static maximum; declare \
                     `max_result_bytes` and `on_oversize` (`reject` or `downscale`)"
                ));
            }
        }
        MaxSerializedSize::Bounded(max) => {
            if topic.on_oversize.is_some() {
                violations.push(format!(
                    "{context}: the topic's payload is bounded ({max} bytes serialized at \
                     most); `on_oversize` never applies, remove it"
                ));
            }
            if let Some(limit) = topic.max_result_bytes
                && max > limit.get()
            {
                violations.push(format!(
                    "{context}: the payload's maximum serialized size ({max} bytes) exceeds \
                     `max_result_bytes` ({limit})"
                ));
            }
        }
    }
}

/// The tool entry of a service that validates; `None` records why it does
/// not. The entry's input schema is the schema of the request with the
/// routing arguments of its target added. Under a representation the
/// entry's output schema is the schema of the answer's document: the
/// response without the member the blob carries.
fn check_service(
    target_name: &str,
    service: &ServiceExposure,
    declared: &NativeExposedService,
    routing: &[&str],
    violations: &mut Vec<String>,
) -> Option<ToolEntry> {
    let context = format!("target `{target_name}` service `{}`", service.member);
    let request_format = declared.request_message_format.as_ref();
    let response_format = declared.response_message_format.as_ref();
    let input_schema = derive_schema(request_format, &format!("{context} request"), violations);
    let output_schema = derive_schema(response_format, &format!("{context} response"), violations);

    if let Some(representation) = &service.representation {
        check_representation(
            &format!("{context} response"),
            representation,
            response_format,
            violations,
        );
    }

    if let Some(limit) = service.max_result_bytes
        && let Some(response_format) = response_format
        && let MaxSerializedSize::Bounded(max) = max_serialized_json_bytes(response_format)
        && max > limit.get()
    {
        violations.push(format!(
            "{context}: the response's maximum serialized size ({max} bytes) exceeds \
             `max_result_bytes` ({limit})"
        ));
    }

    let (Some(mut input_schema), Some(output_schema)) = (input_schema, output_schema) else {
        return None;
    };
    apply_restrictions(
        &context,
        service,
        request_format,
        &mut input_schema,
        violations,
    );
    if !add_routing_arguments(
        &context,
        routing,
        request_format,
        &mut input_schema,
        violations,
    ) {
        return None;
    }
    let output_schema = document_schema(output_schema, service.representation.as_ref());
    Some(ToolEntry {
        name: service.tool.as_str().to_string(),
        description: service.description.clone(),
        target: target_name.to_string(),
        member: service.member.clone(),
        operation: service.operation,
        deadline_ms: service.deadline_ms,
        representation: service.representation.clone(),
        max_result_bytes: service.max_result_bytes,
        on_oversize: service.on_oversize,
        input_schema,
        output_schema,
    })
}

/// The task entry of an action that validates; `None` records why it does
/// not. The entry's input schema is the schema of the goal request with the
/// routing arguments of its target added.
fn check_action(
    target_name: &str,
    action: &ActionExposure,
    declared: &NativeExposedAction,
    source_label: &str,
    routing: &[&str],
    violations: &mut Vec<String>,
) -> Option<TaskEntry> {
    let context = format!("target `{target_name}` action `{}`", action.member);
    // Recorded here and acted on only before the entry is built: the
    // schema and routing checks below do not depend on the bound, so
    // their violations are reported alongside this one.
    let progress_without_feedback =
        matches!(action.bound, GoalBound::Progress { .. }) && declared.feedback_topic.is_none();
    if progress_without_feedback {
        violations.push(format!(
            "{context}: `progress_timeout_ms` bounds the goal by the signs of progress its \
             feedback carries, and {source_label} declares no `feedback_topic` for the \
             action; bound the goal with `deadline_ms`"
        ));
    }
    let goal_request_format = declared
        .goal_service
        .as_ref()
        .and_then(|goal| goal.request_message_format.as_ref());
    let goal_request = derive_schema(
        goal_request_format,
        &format!("{context} goal request"),
        violations,
    );
    let goal_response = derive_schema(
        declared
            .goal_service
            .as_ref()
            .and_then(|goal| goal.response_message_format.as_ref()),
        &format!("{context} goal response"),
        violations,
    );
    let feedback = declared.feedback_topic.as_ref().map(|feedback_topic| {
        derive_schema(
            Some(&feedback_topic.message_format),
            &format!("{context} feedback"),
            violations,
        )
    });
    let result = derive_schema(
        declared
            .result_service
            .as_ref()
            .and_then(|r| r.response_message_format.as_ref()),
        &format!("{context} result"),
        violations,
    );
    let (Some(mut input_schema), Some(_), Some(output_schema)) =
        (goal_request, goal_response, result)
    else {
        return None;
    };
    if !add_routing_arguments(
        &context,
        routing,
        goal_request_format,
        &mut input_schema,
        violations,
    ) {
        return None;
    }
    let feedback_schema = match feedback {
        Some(Some(schema)) => Some(schema),
        Some(None) => return None,
        None => None,
    };
    if progress_without_feedback {
        return None;
    }
    Some(TaskEntry {
        name: action.tool.as_str().to_string(),
        description: action.description.clone(),
        target: target_name.to_string(),
        member: action.member.clone(),
        operation: action.operation,
        safety_sensitive: action.safety_sensitive,
        confirmation_required: action.confirmation_required,
        bound: action.bound,
        input_schema,
        output_schema,
        feedback_schema,
    })
}

/// Reflect `restrict` bounds into the derived input schema as
/// `minimum`/`maximum`: the shape stays the contract's, the bounds are the
/// exposure's. For the integer members up to 32 bits the derived schema
/// already carries the type's own range, so a one-sided restriction tightens
/// one side and keeps the other.
fn apply_restrictions(
    context: &str,
    service: &ServiceExposure,
    request_format: Option<&MessageFormat>,
    input_schema: &mut Value,
    violations: &mut Vec<String>,
) {
    for (field, bounds) in &service.restrict {
        let bound_context = format!("{context}: `restrict.{field}`");
        let Some(schema_type) = request_format.and_then(|format| format.0.get(field)) else {
            violations.push(format!(
                "{bound_context} names no root member of the request format"
            ));
            continue;
        };
        let Some(token) = schema_type.as_type_token() else {
            violations.push(format!(
                "{bound_context} must name a numeric member, but `{field}` is an object or array"
            ));
            continue;
        };
        let range = match numeric_kind(token) {
            NumericKind::Integer(range) => Some(range),
            NumericKind::Float => None,
            NumericKind::DecimalString => {
                violations.push(format!(
                    "{bound_context}: bounds on a `{}` member cannot be reflected into its \
                     decimal-string schema; narrow the contract type instead",
                    type_token_name(token)
                ));
                continue;
            }
            NumericKind::NotNumeric => {
                violations.push(format!(
                    "{bound_context} must name a numeric member, but `{field}` is `{}`",
                    type_token_name(token)
                ));
                continue;
            }
        };

        // A passing bound comes back as the validated number the schema
        // should carry. An empty range (`min` above `max`) needs no contract
        // to spot, so the document model rejects it at parse time and it
        // cannot reach here.
        let mut checked =
            |bound: &Option<serde_json::Number>, side: &str| -> Option<serde_json::Number> {
                let bound = bound.as_ref()?;
                if let Some((low, high)) = range {
                    let Some(value) = bound.as_i64() else {
                        violations.push(format!(
                            "{bound_context}: `{side}` must be an integer for the `{}` member, \
                             got {bound}",
                            type_token_name(token)
                        ));
                        return None;
                    };
                    if value < low || value > high {
                        violations.push(format!(
                            "{bound_context}: `{side}` ({value}) is outside `{}`'s range \
                             [{low}, {high}]",
                            type_token_name(token)
                        ));
                        return None;
                    }
                }
                Some(bound.clone())
            };
        let min = checked(&bounds.min, "min");
        let max = checked(&bounds.max, "max");

        let Some(properties) = input_schema
            .get_mut("properties")
            .and_then(|properties| properties.get_mut(field))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if let Some(bound) = min {
            properties.insert("minimum".to_string(), Value::Number(bound));
        }
        if let Some(bound) = max {
            properties.insert("maximum".to_string(), Value::Number(bound));
        }
    }
}

enum NumericKind {
    Integer((i64, i64)),
    Float,
    DecimalString,
    NotNumeric,
}

/// How a `restrict` bound applies to a member of type `token`: checked
/// against an integer range, passed through for a float, or refused.
fn numeric_kind(token: &TypeToken) -> NumericKind {
    if let Some(range) = integer_bounds(token) {
        return NumericKind::Integer(range);
    }
    match token {
        TypeToken::F32 | TypeToken::F64 => NumericKind::Float,
        TypeToken::U64 | TypeToken::I64 => NumericKind::DecimalString,
        _ => NumericKind::NotNumeric,
    }
}

struct RepresentationRole<'a> {
    name: &'static str,
    member: &'a str,
    accepts: fn(&SchemaType) -> bool,
    expected: &'static str,
}

impl<'a> RepresentationRole<'a> {
    fn data(member: &'a str) -> Self {
        Self {
            name: "data",
            member,
            accepts: is_byte_carrier,
            expected: "`bytes` or an array of `u8`",
        }
    }

    fn dimension(name: &'static str, member: &'a str) -> Self {
        Self {
            name,
            member,
            accepts: is_dimension,
            expected: "`u8`, `u16`, or `u32`",
        }
    }
}

/// Check an image representation's field mapping against the member's
/// message format (a topic's message or a service's response): every role
/// must name a required root member of the right type.
fn check_representation(
    context: &str,
    representation: &ImageRepresentation,
    format: Option<&MessageFormat>,
    violations: &mut Vec<String>,
) {
    let Some(format) = format else {
        violations.push(format!(
            "{context}: the representation names members of the message format, but the \
             member declares none"
        ));
        return;
    };
    let roles = match representation {
        ImageRepresentation::Frame { fields, .. } => [
            RepresentationRole::data(&fields.data),
            RepresentationRole {
                name: "encoding",
                member: &fields.encoding,
                accepts: is_string,
                expected: "`string`",
            },
            RepresentationRole::dimension("width", &fields.width),
            RepresentationRole::dimension("height", &fields.height),
        ],
        ImageRepresentation::Grid { fields, .. } => [
            RepresentationRole::data(&fields.data),
            RepresentationRole::dimension("width", &fields.width),
            RepresentationRole::dimension("height", &fields.height),
            RepresentationRole {
                name: "cell_size",
                member: &fields.cell_size,
                accepts: is_float,
                expected: "`f32` or `f64`",
            },
        ],
    };
    for RepresentationRole {
        name,
        member,
        accepts,
        expected,
    } in roles
    {
        let Some(schema_type) = format.0.get(member) else {
            violations.push(format!(
                "{context}: representation field `{name}` names `{member}`, but the message \
                 format has no root member `{member}`"
            ));
            continue;
        };
        if schema_type.is_optional() {
            violations.push(format!(
                "{context}: representation field `{name}` names `{member}`, which is \
                 `$optional`, and a picture needs it in every message: remove `$optional` from \
                 `{member}`"
            ));
            continue;
        }
        if !accepts(schema_type) {
            violations.push(format!(
                "{context}: representation field `{name}` names `{member}`, which must be \
                 {expected}"
            ));
        }
    }
}

fn is_byte_carrier(schema: &SchemaType) -> bool {
    match schema {
        SchemaType::Array(array) => array.items.as_ref().as_type_token() == Some(&TypeToken::U8),
        _ => schema.as_type_token() == Some(&TypeToken::Bytes),
    }
}

fn is_string(schema: &SchemaType) -> bool {
    schema.as_type_token() == Some(&TypeToken::String)
}

fn is_dimension(schema: &SchemaType) -> bool {
    matches!(
        schema.as_type_token(),
        Some(TypeToken::U8 | TypeToken::U16 | TypeToken::U32)
    )
}

fn is_float(schema: &SchemaType) -> bool {
    matches!(
        schema.as_type_token(),
        Some(TypeToken::F32 | TypeToken::F64)
    )
}

/// Map a member's format under the canonical mapping, or record why it does
/// not translate. An absent format is the empty payload.
fn derive_schema(
    format: Option<&MessageFormat>,
    context: &str,
    violations: &mut Vec<String>,
) -> Option<Value> {
    let Some(format) = format else {
        return Some(empty_object_schema());
    };
    match message_format_to_json_schema(format) {
        Ok(schema) => Some(schema),
        Err(error) => {
            violations.push(format!("{context}: {error}"));
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum MemberKind {
    Topic,
    Service,
    Action,
}

impl MemberKind {
    fn singular(self) -> &'static str {
        match self {
            Self::Topic => "topic",
            Self::Service => "service",
            Self::Action => "action",
        }
    }

    fn section(self) -> &'static str {
        match self {
            Self::Topic => "topics",
            Self::Service => "services",
            Self::Action => "actions",
        }
    }
}

fn find_topic<'a>(members: &DeclaredMembers<'a>, member: &str) -> Option<&'a NativeEmittedTopic> {
    members.topics.iter().find(|t| t.name == member)
}

fn find_service<'a>(
    members: &DeclaredMembers<'a>,
    member: &str,
) -> Option<&'a NativeExposedService> {
    members.services.iter().find(|s| s.name == member)
}

fn find_action<'a>(members: &DeclaredMembers<'a>, member: &str) -> Option<&'a NativeExposedAction> {
    members.actions.iter().find(|a| a.name == member)
}

/// The names a source declares under one member kind.
fn member_names<'a>(members: &DeclaredMembers<'a>, kind: MemberKind) -> Vec<&'a str> {
    match kind {
        MemberKind::Topic => members.topics.iter().map(|t| t.name.as_str()).collect(),
        MemberKind::Service => members.services.iter().map(|s| s.name.as_str()).collect(),
        MemberKind::Action => members.actions.iter().map(|a| a.name.as_str()).collect(),
    }
}

/// Name the missing member, list what the source does declare of that
/// kind, and point at the right section when a member of the same name
/// exists under another kind.
fn missing_member_violation(
    target_name: &str,
    kind: MemberKind,
    member: &str,
    source_label: &str,
    members: &DeclaredMembers<'_>,
) -> String {
    let declared = member_names(members, kind);
    let mut message = format!(
        "target `{target_name}` selects {} member `{member}`, but {source_label} declares no \
         such {}",
        kind.singular(),
        kind.singular()
    );
    if declared.is_empty() {
        let _ = write!(message, " (it declares no {})", kind.section());
    } else {
        let _ = write!(
            message,
            " (declared {}: `{}`)",
            kind.section(),
            declared.join("`, `")
        );
    }
    for other in [MemberKind::Topic, MemberKind::Service, MemberKind::Action] {
        if other == kind {
            continue;
        }
        if member_names(members, other).contains(&member) {
            let _ = write!(
                message,
                "; a {} with that name exists, select it under `{}`",
                other.singular(),
                other.section()
            );
        }
    }
    message
}

#[cfg(test)]
mod tests;
