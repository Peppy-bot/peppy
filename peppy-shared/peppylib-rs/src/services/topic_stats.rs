//! `node_topic_stats` framework service.
//!
//! Every node exposes this. On request, the node answers with what its
//! session measured of the topics it publishes and subscribes to: the
//! messages each publisher put on the wire, and for each subscription the
//! messages that arrived, the messages the transport lost, the unread
//! messages its queue dropped and the newest delivery times. The daemon polls
//! it on a fixed cadence to check the rate of each topic, and when it answers
//! `peppy stack topics`.
//!
//! The answer also holds the wall times at which the node took the request
//! and answered it, on the clock that stamps its messages, so each request is
//! also a clock exchange: the daemon measures with it the clock of a node
//! that does not read the clock of its machine.
//!
//! Like `node_health`, this is framework plumbing: it reads counters and
//! never invokes a user interface handler.

use std::time::Instant;

use core_node_api::ServiceId;
use core_node_api::encoding::{
    AnswerWallTimes, NodePublisherStats, NodeSourceStats, NodeSubscriptionStats,
    NodeTopicStatsRequest, NodeTopicStatsResponse,
};
use pmi::{DeliverySamples, TopicMeters, TopicStatsSnapshot};
use tracing::debug;

use crate::messaging::{Failure, SenderTarget, ServiceAnswer, ServiceRequestContext};
use crate::runtime::TaskHandle;
use crate::{MessengerHandle, PeppyResult, ServiceMessenger};
use config::failure_kind::PeppyFailureKind;

/// Answers every `node_topic_stats` request with what the session of
/// `messenger` measured of its topics, for the instance at
/// `(core_node, instance_id)`.
pub async fn listen_for_node_topic_stats(
    messenger: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    as_identity: SenderTarget,
) -> PeppyResult<TaskHandle<PeppyResult<()>>> {
    let mut endpoint = ServiceMessenger::listen(
        messenger,
        core_node,
        instance_id,
        as_identity,
        ServiceId::NodeTopicStats.name(),
    )
    .await?;
    let meters = messenger.topic_meters().await;
    // The moment the times of the answers count from.
    let started = Instant::now();

    let handle = crate::runtime::spawn(async move {
        endpoint
            .handle_requests(move |context| {
                let answer = answer_topic_stats(&context, &meters, started);
                std::future::ready(answer)
            })
            .await
    });
    Ok(handle)
}

fn answer_topic_stats(
    context: &ServiceRequestContext,
    meters: &TopicMeters,
    started: Instant,
) -> ServiceAnswer {
    let wall_received_ns = meters.wall_now_ns();
    let sender_instance_id = context.message().instance_id().to_string();
    let request = NodeTopicStatsRequest::decode(context.message().payload_bytes().as_ref())
        .map_err(|err| {
            Failure::new(
                PeppyFailureKind::Rejected,
                format!("invalid node_topic_stats request from {sender_instance_id}: {err}"),
            )
        })?;
    debug!("Received `node_topic_stats` request from {sender_instance_id}");

    let samples = if request.delivery_samples {
        DeliverySamples::Included
    } else {
        DeliverySamples::Omitted
    };
    let taken_at_ns = config::duration::saturating_nanos(started.elapsed());
    let snapshot = meters.snapshot(samples);
    let wall_times = AnswerWallTimes::read(wall_received_ns, meters.wall_now_ns());
    wire_answer(snapshot, taken_at_ns, wall_times)
        .encode()
        .map_err(|err| Failure::new(PeppyFailureKind::AttemptFailed, err.to_string()))
}

/// The answer that carries `snapshot`, taken at `taken_at_ns`, for the
/// request the node took and answered at `wall_times`.
fn wire_answer(
    snapshot: TopicStatsSnapshot,
    taken_at_ns: u64,
    wall_times: Option<AnswerWallTimes>,
) -> NodeTopicStatsResponse {
    NodeTopicStatsResponse {
        taken_at_ns,
        wall_times,
        publishers: snapshot
            .publishers
            .into_iter()
            .map(|publisher| NodePublisherStats {
                keyexpr: publisher.keyexpr,
                stream_id: publisher.stream_id,
                published: publisher.published,
            })
            .collect(),
        subscriptions: snapshot
            .subscriptions
            .into_iter()
            .map(|subscription| NodeSubscriptionStats {
                keyexpr: subscription.keyexpr,
                queue_dropped: subscription.queue_dropped,
                sources: subscription
                    .sources
                    .into_iter()
                    .map(|source| NodeSourceStats {
                        keyexpr: source.keyexpr,
                        stream_id: source.stream_id,
                        received: source.received,
                        transport_lost: source.transport_lost,
                        delivery_ns: source.delivery_ns,
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pmi::{PublisherStats, SourceStats, SubscriptionStats};

    #[test]
    fn the_wire_answer_carries_every_number_of_the_snapshot() {
        let snapshot = TopicStatsSnapshot {
            publishers: vec![PublisherStats {
                keyexpr: "publish/key".to_string(),
                stream_id: 7,
                published: 40,
            }],
            subscriptions: vec![SubscriptionStats {
                keyexpr: "subscribe/key".to_string(),
                queue_dropped: 2,
                sources: vec![SourceStats {
                    keyexpr: "source/key".to_string(),
                    stream_id: 9,
                    received: 38,
                    transport_lost: 1,
                    delivery_ns: vec![120, -30],
                }],
            }],
        };
        let wall_times = AnswerWallTimes::read(1_000_000_000, 1_000_000_250);
        assert_eq!(
            wire_answer(snapshot, 5_000, wall_times),
            NodeTopicStatsResponse {
                taken_at_ns: 5_000,
                wall_times,
                publishers: vec![NodePublisherStats {
                    keyexpr: "publish/key".to_string(),
                    stream_id: 7,
                    published: 40,
                }],
                subscriptions: vec![NodeSubscriptionStats {
                    keyexpr: "subscribe/key".to_string(),
                    queue_dropped: 2,
                    sources: vec![NodeSourceStats {
                        keyexpr: "source/key".to_string(),
                        stream_id: 9,
                        received: 38,
                        transport_lost: 1,
                        delivery_ns: vec![120, -30],
                    }],
                }],
            }
        );
    }
}
