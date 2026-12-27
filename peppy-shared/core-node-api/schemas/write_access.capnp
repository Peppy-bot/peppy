@0xc7a1f0e2b6d8439f;

# Write access to the consumer-emitted topics of a contract.
#
# An endpoint is one contract that one instance, the device, implements. The
# daemon that runs the device is the only authority on who writes to it: it
# holds the links of the writers, gives at most one turn at a time, and
# installs a turn at the device before the writer learns of it. The daemon that
# runs a writer is the only authority on the process of that writer: it makes
# and removes the links, and it alone confirms that a process is gone.

# ─── shared parts ────────────────────────────────────────────────────────

struct Contract {
    name @0 :Text;
    tag @1 :Text;
}

struct Endpoint {
    # The instance that implements the contract, with its core node.
    coreNode @0 :Text;
    instanceId @1 :Text;
    contract @2 :Contract;
}

struct Writer {
    coreNode @0 :Text;
    instanceId @1 :Text;
    # The contract slot of the instance that emits.
    linkId @2 :Text;
    # The start of the instance, as its daemon counts them.
    process @3 :UInt64;
}

enum Access {
    # The writer has a turn for as long as its link exists.
    whileLinked @0;
    # The writer acquires and releases each of its turns.
    onDemand @1;
}

struct Turn {
    # Larger than every turn that the daemon of the device gave before; never 0.
    id @0 :UInt64;
    writer @1 :Writer;
    access @2 :Access;
}

struct State {
    # The start of the daemon of the device. Two states of one epoch are
    # ordered by their sequence.
    epoch @0 :UInt64;
    sequence @1 :UInt64;
    union {
        noWriter @2 :Void;
        turn @3 :Turn;
    }
}

struct WriteAck {
}

# ─── write_link, write_unlink: daemon of the writer to daemon of the device ─

# Links a writer to an endpoint. The link to an endpoint whose device does not
# run yet waits for it. An error reply refuses the link and names the reason: a
# writer that is linked already and excludes this one, or the refusal of the
# device.
struct WriteLinkRequest {
    endpoint @0 :Endpoint;
    writer @1 :Writer;
    access @2 :Access;
}

# Removes the link of a writer and ends its turn. Removing a link that does not
# exist succeeds.
struct WriteUnlinkRequest {
    endpoint @0 :Endpoint;
    writer @1 :Writer;
}

# ─── write_acquire, write_release: writer to daemon of the device ─────────

struct WriteAcquireRequest {
    endpoint @0 :Endpoint;
    writer @1 :Writer;
    # Which attempt of this process on this endpoint this is, counted from 1.
    # A repeat of an attempt gets the answer of that attempt.
    attempt @2 :UInt64;
}

struct WriteAcquireResponse {
    union {
        # The state of the endpoint with the turn of the writer, which the
        # device takes commands of from now on.
        granted @0 :State;
        # Why the writer has no turn.
        refused @1 :Text;
        # The writer that holds the endpoint.
        held @2 :Writer;
    }
}

# Ends the turn of an attempt, and of every attempt before it, whether or not
# the attempt reached the daemon.
struct WriteReleaseRequest {
    endpoint @0 :Endpoint;
    writer @1 :Writer;
    attempt @2 :UInt64;
}

# ─── write_state, write_turns: anyone to and from the daemon of the device ──

struct WriteStateRequest {
    endpoint @0 :Endpoint;
}

# One change of the state of one endpoint.
struct WriteStateChange {
    endpoint @0 :Endpoint;
    state @1 :State;
}

# ─── write_free: operator to daemon of the device ────────────────────────

struct WriteFreeRequest {
    instanceId @0 :Text;
    # One implementation slot of the instance, or empty for each of them.
    linkId @1 :Text;
}

struct WriteFreeResponse {
    freed @0 :List(FreedWriter);
}

# A writer that an operator removed from an endpoint.
struct FreedWriter {
    # The implementation slot of the device.
    linkId @0 :Text;
    writer @1 :Writer;
    # Whether the writer had the turn of the endpoint.
    held @2 :Bool;
}

# ─── writer_linked: daemon of the device to daemon of the writer ─────────

struct WriterLinkedRequest {
    endpoint @0 :Endpoint;
    writer @1 :Writer;
}

struct WriterLinkedResponse {
    # Whether the process runs and is bound to the endpoint.
    linked @0 :Bool;
}

# ─── write_admission, write_turn_update: daemon to its device ────────────

struct WriteAdmissionRequest {
    contract @0 :Contract;
    writer @1 :Writer;
    access @2 :Access;
}

struct WriteAdmissionResponse {
    union {
        accepted @0 :Void;
        # The reason of the device.
        refused @1 :Text;
    }
}

# Replaces the turn of one endpoint of the device. The device answers once no
# command of an earlier turn can have an effect any more.
struct WriteTurnUpdateRequest {
    contract @0 :Contract;
    state @1 :State;
}
