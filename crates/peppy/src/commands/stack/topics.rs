//! `peppy stack topics`: the rate, the losses and the delivery latency of
//! each topic of the running stack, gathered from the daemons that run its
//! instances.
//!
//! A topic is published by an instance on one daemon and read wherever its
//! subscribers run, so no single daemon knows the whole picture. Each daemon
//! answers for its own instances: what they publish, and what they receive
//! from each publish key. This asks the core nodes `stack list` asks and
//! joins the answers on the publish key expression, which names the
//! publisher on both sides.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use config::rate::MeasuredHz;
use config::runtime::ProducerRef;
use core_node_api::encoding::{
    DeliveryLatency, PublishedTopic, RateCheck, StackTopicsRequest, StackTopicsResponse, TopicName,
    TopicOwnerKind, TopicSource, TopicSubscription, UnmeasuredInstance,
};
use futures::future::join_all;
use latency_report::format::fmt_duration;
use peppylib::core_node::transport::poll;

use crate::commands::colors::{
    CORE_NODE_COLOR, HEALTH_DEGRADED_COLOR, INSTANCE_COLOR, NODE_COLOR, paint,
};
use crate::commands::table::render_table;
use crate::context::AppContext;
use crate::error::Result;

use super::list::FederationReport;

/// How long the command waits for each daemon: longer than a daemon of this
/// build takes to answer, with time left for the request and the answer to
/// travel between the machines.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const _: () = assert!(
    REQUEST_TIMEOUT.as_nanos() > daemon::STACK_TOPICS_ANSWER_BOUND.as_nanos(),
    "`peppy stack topics` waits longer than a daemon takes to answer `stack_topics`"
);

const HEADERS: [&str; 12] = [
    "TOPIC",
    "FROM",
    "TO",
    "DECLARED",
    "PUBLISHED",
    "RECEIVED",
    "LOST",
    "DROPPED",
    "P50",
    "P90",
    "MEAN",
    "CLOCK",
];

/// What stands in a cell with no value.
const NO_VALUE: &str = "-";
/// What marks a topic below its declared rate, under its published rate.
const BELOW_RATE: &str = "below rate";

/// What each core node the command asked reported, and the ones that gave
/// no answer.
struct Gathered {
    answers: Vec<StackTopicsResponse>,
    failed: Vec<Unreachable>,
}

/// A core node that gave no answer, and why.
struct Unreachable {
    core_node: String,
    reason: String,
}

/// How `stack topics` renders what it gathered.
#[derive(Debug, Clone, Copy)]
pub enum TopicsOutput {
    /// The table, with colors when `colorize` is set, in at most `max_width`
    /// columns when one is given.
    Table {
        colorize: bool,
        max_width: Option<usize>,
    },
    /// One line of JSON.
    Json,
}

pub(super) fn topics(ctx: &Arc<AppContext>, json: bool) -> Result<()> {
    let output = if json {
        TopicsOutput::Json
    } else {
        TopicsOutput::Table {
            colorize: crate::terminal::colors_enabled(),
            max_width: crate::terminal::stdout_width(),
        }
    };
    crate::commands::block_on(topics_collecting(ctx, output))?.print("stack topics")
}

/// Like `topics` but returns the [`FederationReport`] instead of printing
/// and deciding the exit status, as [`super::list_nodes_collecting`] does for
/// `stack list`.
pub async fn topics_collecting(
    ctx: &Arc<AppContext>,
    output: TopicsOutput,
) -> Result<FederationReport> {
    let gathered = gather(ctx).await?;
    let report = TopicsReport::join(&gathered);
    let output = match output {
        TopicsOutput::Json => format!("{}\n", report.render_json()),
        TopicsOutput::Table {
            colorize,
            max_width,
        } => report.render_table(colorize, max_width),
    };
    Ok(FederationReport {
        output,
        failed_names: gathered
            .failed
            .iter()
            .map(|unreachable| unreachable.core_node.clone())
            .collect(),
    })
}

async fn gather(ctx: &Arc<AppContext>) -> Result<Gathered> {
    let conn = ctx.connect_to_daemon().await?;
    let targets = super::list::listing_targets(&conn).await?;

    let answers = join_all(targets.into_iter().map(|(core_node, _)| {
        let messenger = conn.messenger;
        let caller = &conn.core_node_name;
        async move {
            let answer = poll(
                &StackTopicsRequest::new(),
                messenger,
                caller,
                crate::commands::CALLER_INSTANCE_ID,
                &core_node,
                REQUEST_TIMEOUT,
            )
            .await;
            (core_node, answer)
        }
    }))
    .await;

    let mut gathered = Gathered {
        answers: Vec::new(),
        failed: Vec::new(),
    };
    for (core_node, answer) in answers {
        match answer {
            Ok(response) => gathered.answers.push(response),
            Err(error) => gathered.failed.push(Unreachable {
                core_node,
                reason: error.to_string(),
            }),
        }
    }
    Ok(gathered)
}

/// One subscriber of a topic: the instance that reads it, and what it
/// received from one publish key.
struct Subscriber<'a> {
    core_node: &'a str,
    subscription: &'a TopicSubscription,
    source: &'a TopicSource,
}

/// One publish key of the stack: what its publisher measured, when the daemon
/// of the publisher reported it, and each subscriber that received from it.
struct KeyedTopic<'a> {
    keyexpr: &'a str,
    name: &'a TopicName,
    /// The instance that publishes on the key.
    from: ProducerRef,
    publisher: Option<&'a PublishedTopic>,
    subscribers: Vec<Subscriber<'a>>,
}

impl KeyedTopic<'_> {
    fn is_below_rate(&self) -> bool {
        self.publisher
            .is_some_and(|publisher| publisher.check.is_below_rate())
    }
}

/// The picture of the federation: each publish key with its publisher and its
/// subscribers, the instances no daemon could measure, and the daemons that
/// did not answer.
struct TopicsReport<'a> {
    topics: Vec<KeyedTopic<'a>>,
    unmeasured: Vec<(&'a str, &'a UnmeasuredInstance)>,
    unreachable: &'a [Unreachable],
}

impl<'a> TopicsReport<'a> {
    /// Joins the answers of the daemons on the publish key expression. A key
    /// a subscriber received from and no daemon reported as published keeps
    /// its subscribers with no publisher when the core node of its publisher
    /// gave no answer, or was not asked. When that core node answered, no
    /// instance publishes on the key now, and its subscribers are left out.
    /// The topics come in the order of their names, then of their
    /// publishers; the subscribers of a topic in the order of their
    /// instances.
    fn join(gathered: &'a Gathered) -> Self {
        let published_by = published_keys_by_core_node(&gathered.answers);
        let mut subscribers: HashMap<&str, Vec<Subscriber<'a>>> = HashMap::new();
        for answer in &gathered.answers {
            for subscription in &answer.subscriptions {
                for source in &subscription.sources {
                    if is_published_no_more(source, &published_by) {
                        continue;
                    }
                    subscribers
                        .entry(source.keyexpr.as_str())
                        .or_default()
                        .push(Subscriber {
                            core_node: &answer.core_node,
                            subscription,
                            source,
                        });
                }
            }
        }

        let mut topics = Vec::new();
        for answer in &gathered.answers {
            for publisher in &answer.published {
                topics.push(KeyedTopic {
                    keyexpr: &publisher.keyexpr,
                    name: &publisher.name,
                    from: ProducerRef::new(&answer.core_node, &publisher.instance_id)
                        .with_endpoint(publisher.endpoint.clone()),
                    publisher: Some(publisher),
                    subscribers: subscribers
                        .remove(publisher.keyexpr.as_str())
                        .unwrap_or_default(),
                });
            }
        }
        for (keyexpr, subscribers) in subscribers {
            let Some(first) = subscribers.first() else {
                continue;
            };
            topics.push(KeyedTopic {
                keyexpr,
                name: &first.source.name,
                from: first.source.from.clone(),
                publisher: None,
                subscribers,
            });
        }
        for topic in &mut topics {
            topic.subscribers.sort_by(|a, b| {
                (a.core_node, &a.subscription.instance_id)
                    .cmp(&(b.core_node, &b.subscription.instance_id))
            });
        }
        topics.sort_by(|a, b| {
            (&a.name.topic, a.name, &a.from, a.keyexpr).cmp(&(
                &b.name.topic,
                b.name,
                &b.from,
                b.keyexpr,
            ))
        });

        let unmeasured = gathered
            .answers
            .iter()
            .flat_map(|answer| {
                answer
                    .unmeasured
                    .iter()
                    .map(|instance| (answer.core_node.as_str(), instance))
            })
            .collect();
        Self {
            topics,
            unmeasured,
            unreachable: &gathered.failed,
        }
    }

    /// The table: one row for each subscriber of each publish key, and one
    /// row for a key with no subscriber. Under it, the notes: why some
    /// delivery times are flagged, the instances with no measurement, and
    /// the daemons that did not answer.
    fn render_table(&self, colorize: bool, max_width: Option<usize>) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        if self.topics.is_empty() {
            out.push_str("No topic in the running stack.\n");
        } else {
            let rows: Vec<Vec<String>> = self
                .topics
                .iter()
                .flat_map(|topic| topic_rows(topic, colorize))
                .collect();
            render_table(&mut out, &HEADERS, &[rows], max_width);
        }
        for note in self.notes() {
            let _ = writeln!(out, "{note}");
        }
        out
    }

    /// What the table cannot hold in a cell: each reason a delivery latency
    /// is flagged, once, then the instances and the daemons with no
    /// measurement.
    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        for topic in &self.topics {
            for subscriber in &topic.subscribers {
                let DeliveryLatency::Flagged { note } = &subscriber.source.delivery else {
                    continue;
                };
                let line = format!(
                    "flagged: {} from {} to {}: {note}",
                    topic.name,
                    instance_label(&topic.from),
                    instance_label(&ProducerRef::new(
                        subscriber.core_node,
                        &subscriber.subscription.instance_id
                    )),
                );
                if !notes.contains(&line) {
                    notes.push(line);
                }
            }
        }
        for (core_node, instance) in &self.unmeasured {
            notes.push(format!(
                "no measurement from instance `{}` of node `{}:{}` on core node `{core_node}`: {}",
                instance.instance_id, instance.node_name, instance.node_tag, instance.reason
            ));
        }
        for unreachable in self.unreachable {
            notes.push(format!(
                "no answer from core node `{}`: {}",
                unreachable.core_node, unreachable.reason
            ));
        }
        notes
    }

    /// The report as one line of JSON: each publish key with its publisher
    /// and the list of its subscribers.
    fn render_json(&self) -> String {
        let topics: Vec<serde_json::Value> = self.topics.iter().map(topic_json).collect();
        let unmeasured: Vec<serde_json::Value> = self
            .unmeasured
            .iter()
            .map(|(core_node, instance)| {
                serde_json::json!({
                    "core_node": core_node,
                    "instance_id": instance.instance_id,
                    "node": format!("{}:{}", instance.node_name, instance.node_tag),
                    "reason": instance.reason,
                })
            })
            .collect();
        let unreachable: Vec<serde_json::Value> = self
            .unreachable
            .iter()
            .map(|unreachable| {
                serde_json::json!({
                    "core_node": unreachable.core_node,
                    "reason": unreachable.reason,
                })
            })
            .collect();
        serde_json::json!({
            "topics": topics,
            "unmeasured": unmeasured,
            "unreachable": unreachable,
        })
        .to_string()
    }
}

/// The keys the instances of each core node that answered publish on, by the
/// name of the core node. Two daemons that claim one name publish under it
/// together.
fn published_keys_by_core_node(answers: &[StackTopicsResponse]) -> HashMap<&str, HashSet<&str>> {
    let mut published_by: HashMap<&str, HashSet<&str>> = HashMap::new();
    for answer in answers {
        published_by
            .entry(answer.core_node.as_str())
            .or_default()
            .extend(
                answer
                    .published
                    .iter()
                    .map(|published| published.keyexpr.as_str()),
            );
    }
    published_by
}

/// Whether the core node of the publisher of `source` answered with no
/// instance that publishes on its key: the publisher stopped, or publishes
/// to that subscriber no more. A subscriber keeps counting what it received
/// from a publisher that is gone.
fn is_published_no_more(source: &TopicSource, published_by: &HashMap<&str, HashSet<&str>>) -> bool {
    published_by
        .get(source.from.core_node.as_str())
        .is_some_and(|keys| !keys.contains(source.keyexpr.as_str()))
}

/// An instance, or an endpoint of it, with its core node, as a cell and a note
/// name it.
fn instance_label(instance: &ProducerRef) -> String {
    format!("{}@{}", instance.link_target(), instance.core_node)
}

/// The cell of an instance: its id, then its core node on a line of its own
/// so the column stays as narrow as the wider of the two.
fn instance_cell(instance: &ProducerRef, colorize: bool) -> String {
    format!(
        "{}\n@{}",
        paint(colorize, INSTANCE_COLOR, &instance.instance_id),
        paint(colorize, CORE_NODE_COLOR, &instance.core_node),
    )
}

/// The cell of a topic: its name, then the contract or the pairing it
/// belongs to, then the endpoint of its publisher, then the peer or the device
/// it is published to, each on a line of its own. A topic below its declared rate is painted as a degraded
/// instance is.
fn topic_cell(topic: &KeyedTopic<'_>, colorize: bool) -> String {
    let name_color = if topic.is_below_rate() {
        HEALTH_DEGRADED_COLOR
    } else {
        NODE_COLOR
    };
    let mut lines = vec![paint(colorize, name_color, &topic.name.topic)];
    match topic.name.owner_kind {
        TopicOwnerKind::Node => {}
        TopicOwnerKind::Contract | TopicOwnerKind::Pairing => lines.push(format!(
            "({} {}:{})",
            topic.name.owner_kind.as_str(),
            topic.name.owner_name,
            topic.name.owner_tag
        )),
    }
    if let Some(endpoint) = &topic.from.endpoint {
        lines.push(format!("on {endpoint}"));
    }
    if let Some(peer) = topic
        .publisher
        .and_then(|publisher| publisher.to_peer.as_ref())
    {
        lines.push(format!("to {}", instance_label(peer)));
    }
    lines.join("\n")
}

fn rate_cell(rate: Option<MeasuredHz>) -> String {
    rate.map_or_else(|| NO_VALUE.to_owned(), |rate| rate.to_string())
}

/// The `DECLARED` and `PUBLISHED` cells of a topic. A topic below its
/// declared rate says so under its published rate, in words, so the flag
/// reads without color too.
fn publisher_cells(topic: &KeyedTopic<'_>, colorize: bool) -> (String, String) {
    let Some(publisher) = topic.publisher else {
        return (NO_VALUE.to_owned(), NO_VALUE.to_owned());
    };
    let declared = publisher
        .check
        .declared()
        .map_or_else(|| NO_VALUE.to_owned(), |declared| declared.to_string());
    let published = match publisher.check {
        RateCheck::BelowRate(_) => paint(
            colorize,
            HEALTH_DEGRADED_COLOR,
            &format!("{}\n{BELOW_RATE}", rate_cell(publisher.rate_hz)),
        ),
        RateCheck::Unchecked | RateCheck::Pending(_) | RateCheck::OnRate(_) => {
            rate_cell(publisher.rate_hz)
        }
    };
    (declared, published)
}

/// The `P50`, `P90`, `MEAN` and `CLOCK` cells of what a subscriber received.
fn delivery_cells(delivery: &DeliveryLatency, colorize: bool) -> [String; 4] {
    let time = |ns: u64| fmt_duration(Duration::from_nanos(ns));
    let stats_cells =
        |p50_ns, p90_ns, mean_ns, clock: String| [time(p50_ns), time(p90_ns), time(mean_ns), clock];
    match delivery {
        DeliveryLatency::NoSample => [
            NO_VALUE.to_owned(),
            NO_VALUE.to_owned(),
            NO_VALUE.to_owned(),
            NO_VALUE.to_owned(),
        ],
        DeliveryLatency::SameHost(stats) => stats_cells(
            stats.p50_ns,
            stats.p90_ns,
            stats.mean_ns,
            delivery.confidence().to_owned(),
        ),
        DeliveryLatency::Corrected {
            stats,
            uncertainty_ns,
        } => stats_cells(
            stats.p50_ns,
            stats.p90_ns,
            stats.mean_ns,
            format!("{}\n±{}", delivery.confidence(), time(*uncertainty_ns)),
        ),
        DeliveryLatency::Flagged { .. } => [
            NO_VALUE.to_owned(),
            NO_VALUE.to_owned(),
            NO_VALUE.to_owned(),
            paint(colorize, HEALTH_DEGRADED_COLOR, delivery.confidence()),
        ],
    }
}

/// The rows of one publish key: one for each subscriber, or one with no
/// subscriber. The cells follow [`HEADERS`].
fn topic_rows(topic: &KeyedTopic<'_>, colorize: bool) -> Vec<Vec<String>> {
    let (declared, published) = publisher_cells(topic, colorize);
    let leading = |to: String| {
        vec![
            topic_cell(topic, colorize),
            instance_cell(&topic.from, colorize),
            to,
            declared.clone(),
            published.clone(),
        ]
    };
    if topic.subscribers.is_empty() {
        let mut row = leading(NO_VALUE.to_owned());
        row.extend(std::iter::repeat_n(NO_VALUE.to_owned(), 7));
        return vec![row];
    }
    topic
        .subscribers
        .iter()
        .map(|subscriber| {
            let to = ProducerRef::new(subscriber.core_node, &subscriber.subscription.instance_id);
            let mut row = leading(instance_cell(&to, colorize));
            row.push(rate_cell(subscriber.source.rate_hz));
            row.push(subscriber.source.transport_lost.to_string());
            row.push(subscriber.subscription.queue_dropped.to_string());
            row.extend(delivery_cells(&subscriber.source.delivery, colorize));
            row
        })
        .collect()
}

fn topic_json(topic: &KeyedTopic<'_>) -> serde_json::Value {
    let publisher = topic.publisher.map(|publisher| {
        serde_json::json!({
            "core_node": topic.from.core_node,
            "instance_id": publisher.instance_id,
            "node": format!("{}:{}", publisher.node_name, publisher.node_tag),
            "to_peer": publisher.to_peer.as_ref().map(address_json),
            "published": publisher.published,
            "rate_hz": publisher.rate_hz,
            "declared_hz": publisher.check.declared(),
            "state": publisher.check.as_str(),
            "flagged": publisher.check.is_below_rate(),
        })
    });
    let subscribers: Vec<serde_json::Value> = topic
        .subscribers
        .iter()
        .map(|subscriber| {
            serde_json::json!({
                "core_node": subscriber.core_node,
                "instance_id": subscriber.subscription.instance_id,
                "node": format!(
                    "{}:{}",
                    subscriber.subscription.node_name, subscriber.subscription.node_tag
                ),
                "received": subscriber.source.received,
                "rate_hz": subscriber.source.rate_hz,
                "transport_lost": subscriber.source.transport_lost,
                "queue_dropped": subscriber.subscription.queue_dropped,
                "delivery": delivery_json(&subscriber.source.delivery),
            })
        })
        .collect();
    serde_json::json!({
        "topic": topic.name.topic,
        "owner": {
            "kind": topic.name.owner_kind.as_str(),
            "name": topic.name.owner_name,
            "tag": topic.name.owner_tag,
        },
        "key_expr": topic.keyexpr,
        "from": address_json(&topic.from),
        "publisher": publisher,
        "subscribers": subscribers,
    })
}

/// The address of an instance: `endpoint` is `null` for a topic of no contract.
fn address_json(instance: &ProducerRef) -> serde_json::Value {
    serde_json::json!({
        "core_node": instance.core_node,
        "instance_id": instance.instance_id,
        "endpoint": instance.endpoint.as_ref().map(ToString::to_string),
    })
}

fn delivery_json(delivery: &DeliveryLatency) -> serde_json::Value {
    let (uncertainty_ns, note) = match delivery {
        DeliveryLatency::Corrected { uncertainty_ns, .. } => (Some(*uncertainty_ns), None),
        DeliveryLatency::Flagged { note } => (None, Some(note.as_str())),
        DeliveryLatency::NoSample | DeliveryLatency::SameHost(_) => (None, None),
    };
    let stats = delivery.stats();
    serde_json::json!({
        "clock": delivery.confidence(),
        "p50_ns": stats.map(|stats| stats.p50_ns),
        "p90_ns": stats.map(|stats| stats.p90_ns),
        "mean_ns": stats.map(|stats| stats.mean_ns),
        "count": stats.map(|stats| stats.count),
        "uncertainty_ns": uncertainty_ns,
        "note": note,
    })
}

#[cfg(test)]
mod tests;
