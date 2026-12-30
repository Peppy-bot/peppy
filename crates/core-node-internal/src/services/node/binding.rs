//! The daemon's authority for producer-binding delivery: when a join grows a
//! running consumer's producer set or a removal shrinks it, it pushes the slot's
//! whole set to the instance over the `binding_update` service and records the
//! set the instance holds on the node stack. A consumer's boot config carries
//! the set it starts with, so only changes are delivered.

use super::common::unanswered;
use config::runtime::{BoundProducers, Name, ProducerRef};
use node_stack::NodeStack;
use peppylib::encoding::binding_update::{BindingUpdateRequest, BindingUpdateResponse};
use peppylib::messaging::{BINDING_UPDATE_SERVICE, SenderTarget, ServiceTarget};
use peppylib::{MessengerHandle, ServiceMessenger};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct BindingCoordinator {
    node_stack: Arc<NodeStack>,
    messenger: MessengerHandle,
    core_node_name: String,
    caller_instance_id: String,
    /// The number of the last delivery. It starts at the time the daemon
    /// started, so an instance that outlives a restart of the daemon refuses a
    /// late delivery of the daemon before it.
    sequence: AtomicU64,
}

impl BindingCoordinator {
    pub(crate) fn new(
        node_stack: Arc<NodeStack>,
        messenger: MessengerHandle,
        core_node_name: impl Into<String>,
        caller_instance_id: impl Into<String>,
    ) -> Self {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, config::duration::saturating_millis);
        Self {
            node_stack,
            messenger,
            core_node_name: core_node_name.into(),
            caller_instance_id: caller_instance_id.into(),
            sequence: AtomicU64::new(started),
        }
    }

    /// Delivers `producers` as the set slot `link_id` of `consumer_instance_id`
    /// holds from now on, and records it on the node stack once the instance
    /// takes it; an instance answering that it already holds a later set keeps
    /// its record. Returns the reason when the set is not in place: this daemon
    /// does not track the instance, it refused or missed the delivery, or it
    /// stopped running as it took it.
    pub(crate) async fn replace_slot(
        &self,
        consumer_instance_id: &Name,
        link_id: &str,
        producers: BoundProducers,
    ) -> Result<(), String> {
        let response = self
            .deliver(
                consumer_instance_id,
                BindingUpdateRequest {
                    link_id: link_id.to_string(),
                    sequence: self.sequence.fetch_add(1, Ordering::Relaxed) + 1,
                    producers: producers.clone(),
                },
            )
            .await?;
        if response.stale_sequence {
            return Ok(());
        }
        if self
            .node_stack
            .set_instance_slot_binding(consumer_instance_id, link_id, producers)
        {
            return Ok(());
        }
        Err("the instance stopped running as it took the set".to_string())
    }

    /// Sends `request` to the instance `instance_id` this daemon runs, and
    /// returns its answer, or why it refused or missed the request.
    async fn deliver(
        &self,
        instance_id: &Name,
        request: BindingUpdateRequest,
    ) -> Result<BindingUpdateResponse, String> {
        let (node_name, node_tag) = self
            .node_stack
            .find_entity_label_for_instance_id_any_state(instance_id)
            .ok_or_else(|| "instance is no longer tracked".to_string())?;
        let target =
            SenderTarget::node(&node_name, &node_tag).map_err(|error| error.to_string())?;
        let instance = ProducerRef::new(&self.core_node_name, instance_id.as_str());
        let payload = request.encode().map_err(|error| error.to_string())?;
        let reply = self
            .node_stack
            .time()
            .bounded(
                self.node_stack.reply_bounds().binding_update,
                |bound| {
                    ServiceMessenger::poll(
                        &self.messenger,
                        &self.core_node_name,
                        &self.caller_instance_id,
                        target,
                        BINDING_UPDATE_SERVICE,
                        ServiceTarget::Producer(&instance),
                        payload,
                        bound,
                    )
                },
                unanswered(Some(&instance.instance_id), BINDING_UPDATE_SERVICE),
            )
            .await
            .map_err(|error| match error.failure() {
                // The instance refused the delivery: its error reply says why.
                Some(failure) if failure.message().is_empty() => {
                    "binding_update rejected".to_string()
                }
                Some(failure) => failure.message().to_owned(),
                None => error.to_string(),
            })?;
        BindingUpdateResponse::decode(&reply.payload_bytes()).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pmi::{Messenger, MessengerAdapter, MockAdapter};

    const ROOT_CONFIG: &str = r#"{
        peppy_schema: "node/v1",
        manifest: { name: "core_a", tag: "v1", description: ["A test node."] },
        interfaces: {},
        execution: {
            language: "rust",
            parameters: {},
            build_cmd: ["true"],
            run_cmd: ["true"],
        },
    }"#;

    #[tokio::test]
    async fn replacing_a_slot_of_an_instance_this_daemon_does_not_track_fails() {
        let directory = tempfile::tempdir().unwrap();
        let root_config = config::node::NodeConfigParser::from_content(ROOT_CONFIG)
            .expect("test root config parses");
        let stack = Arc::new(NodeStack::new(
            root_config,
            Some(Name::new("core_root_inst").unwrap()),
            directory.path(),
        ));
        let messenger = MessengerHandle::from_shared(Arc::new(tokio::sync::Mutex::new(
            Messenger::new(MessengerAdapter::Mock(MockAdapter::default())),
        )));
        let coordinator = BindingCoordinator::new(stack, messenger, "core_a", "core_root_inst");
        let error = coordinator
            .replace_slot(
                &Name::new("planner_inst").unwrap(),
                "robots",
                BoundProducers::from(ProducerRef::new("core_a", "alpha_arm_inst")),
            )
            .await
            .unwrap_err();
        assert!(error.contains("no longer tracked"), "{error}");
    }
}
