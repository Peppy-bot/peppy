//! The last check of a launch and of a join, once their instances run: no link
//! of the change names a part that its device does not have.

use super::STACK_QUERY_TIMEOUT;
use super::launch::PlannedDeployment;
use crate::services::node::ContractLinkCoordinator;
use config::runtime::{ProducerRef, SlotBindings};
use config::write_access::{ContractEndpoint, ContractKey, Standing};
use futures::future::join_all;
use std::collections::BTreeMap;

/// Refuses the change when the device of a link offers its robot copy without
/// the part that the link names. A link that waits for a device or for a copy
/// is no reason to refuse: it is ready once they are there.
///
/// `planned` are the deployments of the stack and `bindings` what each of their
/// instances is linked to. `of_change` keeps the links that the change makes,
/// told by the instance, its slot and the producer: a link that the stack held
/// before it, such as the one of a reader that names a part wrongly, is not the
/// fault of the change.
pub(super) async fn check_offered_parts<'a>(
    links: &ContractLinkCoordinator,
    planned: impl IntoIterator<Item = &'a PlannedDeployment>,
    bindings: &BTreeMap<String, SlotBindings>,
    of_change: impl Fn(&str, &str, &ProducerRef) -> bool,
) -> Result<(), String> {
    let mut named = Vec::new();
    for item in planned {
        let Some(depends_on) = item.config.manifest.depends_on.as_ref() else {
            continue;
        };
        for instance in &item.deployment.instances {
            let id = instance.instance_id.as_str();
            for slot in &depends_on.contracts {
                let contract = ContractKey::new(slot.name.as_str(), &slot.tag);
                let producers = bindings
                    .get(id)
                    .and_then(|slots| slots.get(&slot.link_id))
                    .into_iter()
                    .flat_map(config::runtime::BoundProducers::producers)
                    .filter(|producer| names_a_part(producer))
                    .filter(|producer| of_change(id, &slot.link_id, producer));
                for producer in producers {
                    let field = format!("`{id}.links.{}`", slot.link_id);
                    let endpoint = ContractEndpoint::at(producer.clone(), contract.clone())
                        .map_err(|error| format!("{field}: {error}"))?;
                    named.push((field, endpoint));
                }
            }
        }
    }
    let wrong: Vec<String> = join_all(named.into_iter().map(async |(field, endpoint)| {
        match links.standing_of(&endpoint, STACK_QUERY_TIMEOUT).await {
            Ok(standing @ Standing::Missing { .. }) => standing.why_not_ready(&endpoint),
            Ok(Standing::Waiting | Standing::Offered) => None,
            Err(reason) => Some(reason),
        }
        .map(|reason| format!("{field}: {reason}"))
    }))
    .await
    .into_iter()
    .flatten()
    .collect();
    if wrong.is_empty() {
        return Ok(());
    }
    Err(format!(
        "these links name an endpoint that their device does not offer:\n  {}",
        wrong.join("\n  ")
    ))
}

fn names_a_part(producer: &ProducerRef) -> bool {
    producer
        .endpoint
        .as_ref()
        .is_some_and(|endpoint| endpoint.member().is_some())
}
