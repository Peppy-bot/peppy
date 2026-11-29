@0xbe27c4a91f3d6e58;

# `stack_benchmark` action: measures the per-interface messaging latency that
# wires each node to its direct dependencies, against the already-running stack.
# See docs/src/content/docs/advanced_guides/stack_benchmark.mdx.

struct StackBenchmarkGoal {
    # Timed samples per interface, after warmup. 0 = daemon default.
    samples @0 :UInt32;
    # Warmup samples per interface, discarded before measuring (0 = none).
    warmup @1 :UInt32;
    # Per-sample probe timeout in milliseconds. 0 = daemon default.
    perSampleTimeoutMs @2 :UInt64;
}

# The goal response of an accepted benchmark. The daemon refuses a goal in
# the goal envelope, with a failure kind and a message.
struct StackBenchmarkGoalResponse {
}

enum BenchmarkFeedbackStep {
    enumerating @0;
    probing @1;
    aggregating @2;
}

struct StackBenchmarkFeedback {
    # The stream type: "stdout" or "stderr".
    stream @0 :Text;
    # The line of progress output.
    line @1 :Text;
    # The phase this feedback is from.
    step @2 :BenchmarkFeedbackStep;
}

enum InterfaceKind {
    topic @0;
    service @1;
    action @2;
}

enum MeasurementKind {
    # Round-trip Probe to a service (messaging path, excludes the handler).
    serviceProbe @0;
    # Round-trip Probe to an action's goal service (no goal is created).
    actionProbe @1;
    # Synthetic round-trip for a topic edge: a Probe to the producer node's
    # always-on framework service, reply sized from the topic's message schema.
    # The real topic is never published and no handler runs.
    nodeProbe @2;
}

struct InterfaceLatency {
    fromNode @0 :Text;
    fromTag @1 :Text;
    toNode @2 :Text;
    toTag @3 :Text;
    interfaceName @4 :Text;
    kind @5 :InterfaceKind;
    measurement @6 :MeasurementKind;
    # Aggregated statistics over the timed samples, in nanoseconds.
    p50Ns @7 :UInt64;
    p90Ns @8 :UInt64;
    meanNs @9 :UInt64;
    count @10 :UInt64;
    # Raw per-sample nanosecond timings (for the renderer / baseline).
    samplesNs @11 :List(UInt64);
    # Optional human-readable note (e.g. how the probe reply was sized).
    note @12 :Text;
    # The consumer's dependency link this edge was measured through. Disambiguates
    # rows that share the same producer + interface but are wired via distinct links.
    linkId @13 :Text;
    # "name:tag" of the contract this edge was resolved through when the
    # dependency is a contract-implementation edge (consumer `depends_on.contracts`,
    # producer `manifest.implements`); empty for a direct `depends_on.nodes` edge.
    viaContract @14 :Text;
}

# The result of a completed benchmark. A failed measurement of one
# interface is a row. A failed benchmark gives a failure kind and a
# message, and no result; a cancelled benchmark gives its reason, and no
# result.
struct StackBenchmarkResult {
    # One row per measured interface.
    rows @0 :List(InterfaceLatency);
}
