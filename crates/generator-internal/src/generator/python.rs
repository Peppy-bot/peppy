#[cfg(test)]
mod tests;

mod actions;
mod code_builder;
mod deserialization;
mod endpoints;
mod failures;
mod fixtures;
mod identifiers;
mod mock;
mod parameters;
mod ruff;
mod scaffold;
pub use scaffold::{embeds_linux_peppylib, restage_peppylib_for_platform};
mod serialization;
mod services;
mod topics;
mod type_mapping;
mod write_access;

use super::naming::{peer_schema_key, resolve_schema_file_stem, to_camel_case};
use super::types::{
    CapnpSchema, CommandSlot, ConsumedActionMessage, ContractOrigin, DependencyContext, DeviceSlot,
    InterfaceArtifact, InterfaceKind, LanguageGenerator, PairTopicConsumerKind, PeerContext,
    ensure_no_peer_collision, non_empty_message_format, scoped_schema_key,
    validate_generatable_message_format,
};
use crate::error::Result;
use config::node::{
    Cardinality, ConsumedAction, ConsumedService, ConsumedTopic, MessageFormat, NativeEmittedTopic,
    NativeExposedAction, NativeExposedService, TopicRetention,
};
use encoding::MessageFormatMapper;
use std::collections::HashMap;

use super::common::NodeTree;
use std::path::Path;

/// Schema metadata needed by code generation functions to emit capnp load/init code.
pub(crate) struct PythonSchemaInfo {
    pub file_stem: String,
    pub struct_name: String,
}

/// Python-specific implementation of the interface generator.
#[derive(Debug, Default)]
pub struct PythonGenerator {
    sections: Vec<InterfaceArtifact>,
    parameters: config::ParameterSchema,
    schemas: HashMap<String, CapnpSchema>,
    peppylib_platform: scaffold::PeppylibPlatform,
    node_tree: NodeTree,
    testgen: crate::generator::testgen::TestGenRegistry,
    codec_api: crate::generator::common::CodecApi,
}

impl PythonGenerator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the node's manifest identity, enabling the generated `fixtures`
    /// surface (the harness pins the node's own targets with it).
    pub fn set_node_identity(&mut self, name: &str, tag: &str) {
        self.testgen.record_node_identity(name, tag);
    }

    /// Sets the node parameters for code generation.
    pub fn set_parameters(&mut self, parameters: config::ParameterSchema) {
        self.parameters = parameters;
    }

    /// Marks this generator as targeting a container deployment.
    ///
    /// When `true`, the Linux cross-compiled `.so` of the architecture of this
    /// machine is deployed; otherwise the host platform's `.so` is used.
    pub fn set_container(&mut self, is_container: bool) {
        self.peppylib_platform = if is_container {
            scaffold::PeppylibPlatform::LinuxContainer(
                daemon_config::consts::HOST_ARTIFACT_PLATFORM,
            )
        } else {
            scaffold::PeppylibPlatform::Host
        };
    }

    /// Declares what the output tree is, so the fixtures harness knows
    /// whether a path into it is worth baking (see [`NodeTree`]).
    pub fn set_node_tree(&mut self, node_tree: NodeTree) {
        self.node_tree = node_tree;
    }

    /// Sets whether the node asks for the codec API, whose module
    /// `peppylib.codec` and compiler its peppylib then gets.
    pub fn set_codec_api(&mut self, codec_api: crate::generator::common::CodecApi) {
        self.codec_api = codec_api;
    }

    fn push_section(&mut self, section: InterfaceArtifact) {
        if !section.code_output.is_empty() {
            self.sections.push(section);
        }
    }

    #[cfg(test)]
    fn into_artifacts(self) -> Vec<InterfaceArtifact> {
        self.sections
    }

    /// Registers a Cap'n Proto schema for the given message format and returns
    /// metadata needed by code generation to emit `capnp.load()` / `.new_message()`.
    fn register_schema(
        &mut self,
        schema_key: &str,
        format: &MessageFormat,
    ) -> Result<PythonSchemaInfo> {
        validate_generatable_message_format(format, schema_key)?;

        let artifacts = MessageFormatMapper::new(schema_key, format.clone())
            .map_message_format_to_capnpn()
            .map_err(crate::error::Error::MessageEncoding)?;
        let schema_source = artifacts.encoding_schema().to_string();

        let resolved = resolve_schema_file_stem(schema_key);
        let struct_name = format!("{}Message", to_camel_case(&resolved.base_name));

        // A file stem registered twice is the consumer of a slot and the mock
        // publisher of that slot resolving the slot's key for one and the
        // same message: keep the first entry. Two different formats on one
        // stem is a schema-key naming bug; overwriting would silently decode
        // one caller's payloads through the other's schema, so fail instead.
        if let Some(existing) = self.schemas.get(&resolved.file_stem) {
            if existing.source() != schema_source {
                return Err(crate::error::Error::SchemaFileStemCollision {
                    file_stem: resolved.file_stem,
                    first_key: existing.schema_key().to_string(),
                    second_key: schema_key.to_string(),
                });
            }
            return Ok(PythonSchemaInfo {
                file_stem: resolved.file_stem,
                struct_name,
            });
        }

        let schema_text =
            schema_source.replacen("struct Message", &format!("struct {struct_name}"), 1);

        let struct_module = crate::generator::naming::normalize_snake_case(&struct_name);
        self.schemas.insert(
            resolved.file_stem.clone(),
            CapnpSchema::new(
                schema_key.to_string(),
                resolved.file_stem.clone(),
                struct_module,
                schema_source,
                schema_text,
            ),
        );

        Ok(PythonSchemaInfo {
            file_stem: resolved.file_stem,
            struct_name,
        })
    }

    fn register_optional_schema(
        &mut self,
        schema_key: impl AsRef<str>,
        format: Option<&MessageFormat>,
    ) -> Result<Option<PythonSchemaInfo>> {
        non_empty_message_format(format)
            .map(|format| self.register_schema(schema_key.as_ref(), format))
            .transpose()
    }
}

impl PythonGenerator {
    /// Shared schema registration and artifact plumbing for both kinds of
    /// consume-side pairing topic.
    fn add_pair_topic_consumer(
        &mut self,
        topic: &NativeEmittedTopic,
        peer: &PeerContext,
        kind: PairTopicConsumerKind,
    ) -> Result<()> {
        let schema_key = peer_schema_key(&peer.link_id, &topic.name);
        let arguments = topic.message_format.clone().ok_or_else(|| {
            crate::error::Error::PeerTopicMissingMessageFormat {
                link_id: peer.link_id.clone(),
                topic: topic.name.clone(),
            }
        })?;
        let schema_info = self.register_schema(&schema_key, &arguments)?;
        let artifact_kind = match kind {
            PairTopicConsumerKind::Peer => InterfaceKind::PeerConsumedTopic,
            PairTopicConsumerKind::Observed(_) => InterfaceKind::ObservedTopic,
        };
        let code = topics::build_pair_topic_consumer(topic, &arguments, &schema_info, peer, kind)?;
        self.push_pair_topic_section(topic, peer, artifact_kind, code)
    }

    /// Pushes the module of a pairing topic at `[link_id, topic]`, after
    /// checking that no other pairing artifact of the node already sits there.
    fn push_pair_topic_section(
        &mut self,
        topic: &NativeEmittedTopic,
        peer: &PeerContext,
        kind: InterfaceKind,
        code: String,
    ) -> Result<()> {
        let module_path = peer.module_path_for(&topic.name);
        ensure_no_peer_collision(&self.sections, &module_path, peer, topic)?;
        self.push_section(InterfaceArtifact {
            module_path,
            kind,
            code_output: code,
        });
        Ok(())
    }
}

impl LanguageGenerator for PythonGenerator {
    fn add_emitted_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        origin: Option<&ContractOrigin>,
    ) -> Result<()> {
        self.testgen.record_emitted_topic(topic, origin);
        let scoped_key = scoped_schema_key(origin, &topic.name);
        let schema_info = topic
            .message_format
            .as_ref()
            .map(|fmt| self.register_schema(&scoped_key, fmt))
            .transpose()?;

        let code = topics::build_emitted_topic(topic, schema_info.as_ref(), origin)?;
        self.push_section(InterfaceArtifact::for_leaf(
            origin,
            &topic.name,
            InterfaceKind::EmittedTopic,
            code,
        ));
        Ok(())
    }

    fn add_exposed_service(
        &mut self,
        service: &NativeExposedService,
        origin: Option<&ContractOrigin>,
    ) -> Result<()> {
        self.testgen.record_exposed_service(service, origin);
        let request_schema_info = self.register_optional_schema(
            scoped_schema_key(origin, &format!("{}_request", service.name)),
            service.request_message_format.as_ref(),
        )?;
        let response_schema_info = self.register_optional_schema(
            scoped_schema_key(origin, &format!("{}_response", service.name)),
            service.response_message_format.as_ref(),
        )?;

        let code = services::build_exposed_service(
            service,
            request_schema_info.as_ref(),
            response_schema_info.as_ref(),
            origin,
        )?;
        self.push_section(InterfaceArtifact::for_leaf(
            origin,
            &service.name,
            InterfaceKind::ExposedService,
            code,
        ));
        Ok(())
    }

    fn add_exposed_action(
        &mut self,
        action: &NativeExposedAction,
        origin: Option<&ContractOrigin>,
    ) -> Result<()> {
        self.testgen.record_exposed_action(action, origin);
        let goal_request_schema_info = self.register_optional_schema(
            scoped_schema_key(origin, &format!("{}_goal_request", action.name)),
            action
                .goal_service
                .as_ref()
                .and_then(|goal_service| goal_service.request_message_format.as_ref()),
        )?;
        let goal_response_schema_info = self.register_optional_schema(
            scoped_schema_key(origin, &format!("{}_goal_response", action.name)),
            action
                .goal_service
                .as_ref()
                .and_then(|goal_service| goal_service.response_message_format.as_ref()),
        )?;

        // The cancel-ack reply is encoded by the peppylib engine (a fixed
        // format), so the exposed server needs no per-action cancel-response
        // schema.

        let result_response_schema_info = self.register_optional_schema(
            scoped_schema_key(origin, &format!("{}_result_response", action.name)),
            action
                .result_service
                .as_ref()
                .and_then(|result_service| result_service.response_message_format.as_ref()),
        )?;
        let feedback_schema_info = self.register_optional_schema(
            scoped_schema_key(origin, &format!("{}_feedback", action.name)),
            action
                .feedback_topic
                .as_ref()
                .map(|feedback_topic| &feedback_topic.message_format),
        )?;

        let code = actions::build_exposed_action(
            action,
            goal_request_schema_info.as_ref(),
            goal_response_schema_info.as_ref(),
            result_response_schema_info.as_ref(),
            feedback_schema_info.as_ref(),
            origin,
        )?;
        self.push_section(InterfaceArtifact::for_leaf(
            origin,
            &action.name,
            InterfaceKind::ExposedAction,
            code,
        ));
        Ok(())
    }

    fn add_consumed_topic(
        &mut self,
        topic: &ConsumedTopic,
        arguments: MessageFormat,
        retention: TopicRetention,
        dependency: &DependencyContext,
    ) -> Result<()> {
        self.testgen
            .record_consumed_topic(topic, &arguments, retention, dependency);
        let schema_key = crate::generator::naming::consumed_topic_schema_key(
            topic.link_id.as_str(),
            topic.name.as_str(),
        );
        let schema_info = self.register_schema(&schema_key, &arguments)?;
        let code =
            topics::build_consumed_topic(topic, &arguments, retention, &schema_info, dependency)?;
        self.push_section(InterfaceArtifact {
            module_path: vec![topic.link_id.clone(), topic.name.clone()],
            kind: InterfaceKind::ConsumedTopic,
            code_output: code,
        });
        Ok(())
    }

    fn add_consumed_service(
        &mut self,
        service: &ConsumedService,
        request_arguments: &MessageFormat,
        response_arguments: &MessageFormat,
        dependency: &DependencyContext,
    ) -> Result<()> {
        self.testgen.record_consumed_service(
            service,
            request_arguments,
            response_arguments,
            dependency,
        );
        let producer_name = dependency.producer_name.as_str();
        let request_schema_info = self.register_optional_schema(
            crate::generator::naming::consumed_service_request_schema_key(
                producer_name,
                &service.name,
            ),
            Some(request_arguments),
        )?;
        let response_schema_info = self.register_optional_schema(
            crate::generator::naming::consumed_service_response_schema_key(
                producer_name,
                &service.name,
            ),
            Some(response_arguments),
        )?;

        let code = services::build_consumed_service(
            service,
            request_arguments,
            response_arguments,
            request_schema_info.as_ref(),
            response_schema_info.as_ref(),
            dependency,
        )?;
        self.push_section(InterfaceArtifact {
            module_path: vec![service.link_id.clone(), service.name.clone()],
            kind: InterfaceKind::ConsumedService,
            code_output: code,
        });
        Ok(())
    }

    fn add_peer_emitted_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        peer: &PeerContext,
    ) -> Result<()> {
        self.testgen.record_peer_emitted_topic(topic, peer);
        let schema_key = peer_schema_key(&peer.link_id, &topic.name);
        let schema_info = topic
            .message_format
            .as_ref()
            .map(|fmt| self.register_schema(&schema_key, fmt))
            .transpose()?;

        let code = topics::build_peer_emitted_topic(topic, schema_info.as_ref(), peer)?;
        self.push_pair_topic_section(topic, peer, InterfaceKind::PeerEmittedTopic, code)
    }

    fn add_peer_consumed_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        peer: &PeerContext,
    ) -> Result<()> {
        self.testgen.record_peer_consumed_topic(topic, peer);
        self.add_pair_topic_consumer(topic, peer, PairTopicConsumerKind::Peer)
    }

    fn add_observed_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        observer: &PeerContext,
        cardinality: Cardinality,
    ) -> Result<()> {
        self.testgen
            .record_observed_topic(topic, observer, cardinality);
        self.add_pair_topic_consumer(
            topic,
            observer,
            PairTopicConsumerKind::Observed(cardinality),
        )
    }

    fn add_device_slot(&mut self, slot: &DeviceSlot) -> Result<()> {
        self.testgen.record_device_slot(slot);
        write_access::add_device_slot(self, slot)
    }

    fn add_command_slot(&mut self, slot: &CommandSlot) -> Result<()> {
        self.testgen.record_command_slot(slot);
        write_access::add_command_slot(self, slot)
    }

    fn add_consumed_action(
        &mut self,
        action: &ConsumedAction,
        messages: &ConsumedActionMessage,
        dependency: &DependencyContext,
    ) -> Result<()> {
        self.testgen
            .record_consumed_action(action, messages, dependency);
        let action_schema_keys = crate::generator::naming::consumed_action_schema_keys(
            dependency.producer_name.as_str(),
            action.name.as_str(),
        );
        let goal_request_schema_info = self.register_optional_schema(
            &action_schema_keys.goal_request,
            messages.goal_request.as_ref(),
        )?;
        let goal_response_schema_info = self.register_optional_schema(
            &action_schema_keys.goal_response,
            messages.goal_response.as_ref(),
        )?;

        // The cancel reply is the framework-owned cancel-ack, decoded Rust-side
        // by the peppylib binding (`cancel_goal` returns a typed reply), so the
        // generated client needs no per-action cancel payload schema.
        let feedback_schema_info = self
            .register_optional_schema(&action_schema_keys.feedback, messages.feedback.as_ref())?;
        let result_response_schema_info = self.register_optional_schema(
            &action_schema_keys.result_response,
            messages.result_response.as_ref(),
        )?;

        let code = actions::build_consumed_action(
            action,
            messages,
            actions::ConsumedActionSchemaInfo {
                goal_request: goal_request_schema_info.as_ref(),
                goal_response: goal_response_schema_info.as_ref(),
                feedback: feedback_schema_info.as_ref(),
                result_response: result_response_schema_info.as_ref(),
            },
            dependency,
        )?;
        self.push_section(InterfaceArtifact {
            module_path: vec![action.link_id.clone(), action.name.clone()],
            kind: InterfaceKind::ConsumedAction,
            code_output: code,
        });
        Ok(())
    }

    fn build(
        mut self,
        to_path: impl AsRef<Path>,
        peppy_dirs: &daemon_config::consts::PeppyDirs,
        _deploy_mode: crate::generator::common::CrateDeployMode,
    ) -> Result<()> {
        let to_path = to_path.as_ref();
        std::fs::create_dir_all(to_path)?;

        // Render the test surfaces first: their codecs register on the same
        // schema keys production used (dedupe by file stem), so this must run
        // before the schema set is written.
        let registry = std::mem::take(&mut self.testgen);
        mock::render(&mut self, &registry)?;
        fixtures::render(&mut self, &registry, to_path)?;

        scaffold::add_peppylib_dependencies(
            to_path,
            peppy_dirs,
            self.peppylib_platform,
            self.codec_api,
        )?;
        scaffold::add_capnp_schemas(&self.schemas, to_path)?;
        scaffold::add_artifacts_to_lib(to_path, self.sections)?;
        scaffold::add_parameters_to_lib(&self.parameters, to_path)?;

        // Last step, lint the project
        let ruff = ruff::RuffFacade::new()?;
        ruff.check_and_fix(to_path)?;
        ruff.format(to_path)?;

        Ok(())
    }
}
