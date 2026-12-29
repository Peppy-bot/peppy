@0x9d6f3c1e8a47b2d5;

# The measurements of the topics of a running stack.
#
# Each node measures the topics it publishes and the topics it subscribes to,
# and answers `node_topic_stats` with what it measured. Each daemon reads the
# nodes it runs, judges each topic against the rate declared for it, and
# answers `stack_topics` for its own instances. `peppy stack topics` asks
# every live daemon and joins the answers on the publish key expression. A
# daemon answers `instance_clock` with how the clock of one of its instances
# compares with its own clock, which another daemon needs to correct the
# delivery times of the messages of that instance.
# See docs/src/content/docs/advanced_guides/stack_topics.mdx.

# ─── node_topic_stats ────────────────────────────────────────────────────

struct NodeTopicStatsRequest {
    # Whether the answer holds the delivery times of each source, which are
    # the larger part of it.
    deliverySamples @0 :Bool;
}

struct NodeTopicStatsResponse {
    # When the node read its counters, in nanoseconds on its monotonic clock,
    # counted from a moment the node chose at its start. The difference of
    # two answers of one process is the time between them.
    takenAtNs @0 :UInt64;
    # One entry for each key the node publishes a topic on.
    publishers @1 :List(NodePublisherStats);
    # One entry for each topic subscription of the node.
    subscriptions @2 :List(NodeSubscriptionStats);
    # The wall times at which the node took the request and answered it, in
    # nanoseconds since the Unix epoch, on the clock that stamps its messages,
    # or both 0 when that clock had no time to give. With the times at which
    # the asker sent the request and received the answer, on its own clock,
    # they are one clock exchange.
    wallReceivedNs @3 :UInt64;
    wallAnsweredNs @4 :UInt64;
}

struct NodePublisherStats {
    # The publish key expression.
    keyExpr @0 :Text;
    # The stream the messages belong to. A publisher that starts again has a
    # new one, and its count starts again at zero.
    streamId @1 :UInt64;
    # The messages the stream put on the wire.
    published @2 :UInt64;
}

struct NodeSubscriptionStats {
    # The key expression the subscription was declared with.
    keyExpr @0 :Text;
    # The unread messages a subscription that keeps only the latest messages
    # dropped because its reader was behind. Always 0 for a subscription that
    # waits for its reader.
    queueDropped @1 :UInt64;
    # One entry for each publish key the subscription received from.
    sources @2 :List(NodeSourceStats);
}

struct NodeSourceStats {
    # The publish key expression the messages arrived on.
    keyExpr @0 :Text;
    # The stream of the last message.
    streamId @1 :UInt64;
    # The messages that arrived.
    received @2 :UInt64;
    # The messages the publisher sent and the transport did not deliver,
    # counted from the gaps in the sequence numbers. A message that arrives
    # after newer ones fills its gap, when it is one of the 64 numbers before
    # the newest one.
    transportLost @3 :UInt64;
    # The newest delivery times, oldest first, in nanoseconds: the wall time
    # at which a message arrived less the wall time its publisher stamped. The
    # two clocks are read as they are, so a value is negative when the clock
    # of the publisher leads. Empty when the request asked for no samples.
    deliveryNs @4 :List(Int64);
}

# ─── instance_clock ──────────────────────────────────────────────────────

struct InstanceClockRequest {
    # The id of an instance of the answering daemon.
    instanceId @0 :Text;
}

# How the clock that stamps the messages of one instance compares with the
# clock of the daemon that runs it, which the `clock` service of that daemon
# serves.
struct InstanceClockResponse {
    union {
        # The instance does not run on the answering daemon.
        notRunning @0 :Void;
        # The instance reads the clock of the machine of the daemon.
        daemonClock @1 :Void;
        # The instance runs in the VM of the containers of the daemon, whose
        # clock the daemon measured.
        vmClock @2 :ClockOffset;
        # The instance runs in the VM of the containers of the daemon, and
        # the daemon has no measurement of its clock: the reason.
        unmeasured @3 :Text;
    }
}

# A clock that reads the clock of the daemon plus `offsetNs`, measured in a
# clock exchange that took `roundTripNs`: the offset is exact to within half
# of it.
struct ClockOffset {
    offsetNs @0 :Int64;
    roundTripNs @1 :UInt64;
}

# ─── stack_topics ────────────────────────────────────────────────────────

struct StackTopicsRequest {
}

struct StackTopicsResponse {
    # The name of the answering daemon and the id of its process, which tells
    # two daemons that claim one name apart.
    coreNode @0 :Text;
    instanceId @1 :Text;
    hostName @2 :Text;
    # One entry for each key an instance of the answering daemon publishes a
    # topic of the stack on.
    published @3 :List(PublishedTopic);
    # One entry for each subscription through which an instance of the
    # answering daemon reads a topic of the stack.
    subscriptions @4 :List(TopicSubscription);
    # The running instances whose node gave no measurement.
    unmeasured @5 :List(UnmeasuredInstance);
}

# What a topic belongs to.
enum TopicOwnerKind {
    # A topic a node declares itself.
    node @0;
    contract @1;
    pairing @2;
}

# The name of a topic: its owner and its name in that owner.
struct TopicName {
    ownerKind @0 :TopicOwnerKind;
    ownerName @1 :Text;
    ownerTag @2 :Text;
    topic @3 :Text;
}

# How a measured rate compares with the declared one.
enum RateState {
    # No rate is declared for the topic.
    unchecked @0;
    # A rate is declared, and the daemon has not measured the topic for one
    # full window yet.
    pending @1;
    # The measured rate is at the declared rate.
    onRate @2;
    # The measured rate is below the declared rate.
    belowRate @3;
}

# A rate measured over a window. `known` is false while the daemon has not
# measured for one full window, and `hz` is then 0.
struct MeasuredRate {
    known @0 :Bool;
    hz @1 :Float64;
}

struct PublishedTopic {
    # The publish key expression, which a `TopicSource` of any daemon repeats.
    keyExpr @0 :Text;
    name @1 :TopicName;
    # The publishing instance and its node.
    instanceId @2 :Text;
    nodeName @3 :Text;
    nodeTag @4 :Text;
    # The one instance the topic is published to, with its core node: the peer of
    # a pairing topic, or the device of a topic that the consumers of a contract
    # emit. Both empty for a topic that goes to every subscriber.
    toCoreNode @5 :Text;
    toInstanceId @6 :Text;
    # The endpoint of the device, or empty for the peer of a pairing topic.
    toEndpoint @11 :Text;
    # The endpoint of the publishing instance that the topic is published at, or
    # empty for a topic of a node, of a pairing or to a device.
    endpoint @12 :Text;
    # The messages the node put on the wire since it declared the publisher.
    published @7 :UInt64;
    # The rate over the window of the topic: 5 seconds, or 5 periods of the
    # declared rate when that is longer.
    rate @8 :MeasuredRate;
    # The rate declared for the topic, in hertz, or 0 when none is declared.
    declaredHz @9 :Float64;
    state @10 :RateState;
}

struct TopicSubscription {
    # The subscribing instance and its node.
    instanceId @0 :Text;
    nodeName @1 :Text;
    nodeTag @2 :Text;
    # The unread messages the queue of the subscription dropped because its
    # reader was behind.
    queueDropped @3 :UInt64;
    # One entry for each publish key the subscription received from.
    sources @4 :List(TopicSource);
}

struct TopicSource {
    # The publish key expression the messages arrived on.
    keyExpr @0 :Text;
    name @1 :TopicName;
    # The publishing instance and its core node, as the key expression names
    # them.
    fromCoreNode @2 :Text;
    fromInstanceId @3 :Text;
    # The endpoint of the publishing instance that a contract topic comes from;
    # empty for any other topic.
    fromEndpoint @8 :Text;
    # The messages that arrived since the subscription was declared.
    received @4 :UInt64;
    # The rate over the last 5 seconds.
    rate @5 :MeasuredRate;
    # The messages the publisher sent and the transport did not deliver.
    transportLost @6 :UInt64;
    delivery @7 :DeliveryLatency;
}

# How far the delivery times of a source can be trusted.
enum ClockConfidence {
    # No message gave a delivery time.
    noSample @0;
    # The publisher and the subscriber read one clock of one core node: the
    # clock of its machine, or the clock of the VM of its containers. One clock
    # stamped both ends, and the delivery times are exact.
    sameHost @1;
    # Two clocks stamped the two ends, and the delivery times are corrected
    # with the measured offset between them. They are exact to within
    # `uncertaintyNs`.
    corrected @2;
    # The delivery times are not usable: the two clocks are too far apart, or
    # an offset the correction needs has no measurement. The numbers are 0, and
    # `note` says why.
    flagged @3;
}

# The delivery latency of the messages of one source: from the publish to the
# arrival at the subscription, before the message waits for its reader.
struct DeliveryLatency {
    confidence @0 :ClockConfidence;
    p50Ns @1 :UInt64;
    p90Ns @2 :UInt64;
    meanNs @3 :UInt64;
    # The delivery times the numbers are computed from.
    count @4 :UInt64;
    # Half the round trip of each clock exchange that measured the offset,
    # added up: how far a corrected delivery time can be from the real one. 0
    # with one clock.
    uncertaintyNs @5 :UInt64;
    # Why the delivery times are flagged; empty otherwise.
    note @6 :Text;
}

struct UnmeasuredInstance {
    instanceId @0 :Text;
    nodeName @1 :Text;
    nodeTag @2 :Text;
    # Why the node gave no measurement.
    reason @3 :Text;
}
