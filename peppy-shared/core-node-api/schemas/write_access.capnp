@0xc7a1f0e2b6d8439f;

# The links of the consumers of a contract to its endpoints, and the write
# access to the consumer-emitted topics of an endpoint.
#
# An endpoint is one name at which one instance, the device, implements a
# contract. The daemon that runs the device is the only authority on it: it
# holds the links of the consumers, tells the device whether it has one, gives
# at most one turn to write at a time, and installs a turn at the device before
# the writer learns of it. The daemon that runs a consumer is the only authority
# on the process of that consumer: it makes and removes the links, and it alone
# confirms that a process is gone.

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
    # The implementation slot of the instance, followed by `/` and the name of
    # the endpoint in a slot that offers several: `leader_left_arm`,
    # `rgb_cameras/alpha.wrist_left`.
    name @3 :Text;
}

struct Consumer {
    coreNode @0 :Text;
    instanceId @1 :Text;
    # The contract slot of the instance.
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

# What the link of a consumer allows it.
struct LinkAccess {
    union {
        # To read the topics of the endpoint and to call it.
        read @0 :Void;
        # To write its consumer-emitted topics too.
        write @1 :Access;
    }
}

struct Turn {
    # Larger than every turn that the daemon of the device gave before; never 0.
    id @0 :UInt64;
    writer @1 :Consumer;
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
    # Whether the device offers the endpoint.
    standing :union {
        # Not yet: the device does not run, or the robot copy of the endpoint is
        # not attached to it.
        waiting @4 :Void;
        offered @5 :Void;
        # The device offers that copy without this part. The value names the
        # parts that it offers at the slot.
        missing @6 :List(Text);
    }
    # Whether a consumer that can be reached is linked to the endpoint.
    linked @7 :Bool;
    # The group of the device that offers the endpoint, as EndpointOfferRequest
    # counts it; 0 for the endpoint of a slot that offers one, and for one that
    # no group offers.
    group @8 :UInt64;
}

struct LinkAck {
}

# ─── contract_link, contract_unlink: daemon of the consumer to daemon of the device ─

# Links a consumer to an endpoint. The link to an endpoint that the device does
# not offer yet waits for it. An error reply refuses the link of a writer and
# names the reason: a writer that is linked already and excludes this one, or
# the refusal of the device.
struct ContractLinkRequest {
    endpoint @0 :Endpoint;
    consumer @1 :Consumer;
    access @2 :LinkAccess;
}

# Removes the link of a consumer and ends its turn. Removing a link that does
# not exist succeeds.
struct ContractUnlinkRequest {
    endpoint @0 :Endpoint;
    consumer @1 :Consumer;
}

# ─── write_acquire, write_release: writer to daemon of the device ─────────

struct WriteAcquireRequest {
    endpoint @0 :Endpoint;
    writer @1 :Consumer;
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
        held @2 :Consumer;
    }
}

# Ends the turn of an attempt, and of every attempt before it, whether or not
# the attempt reached the daemon.
struct WriteReleaseRequest {
    endpoint @0 :Endpoint;
    writer @1 :Consumer;
    attempt @2 :UInt64;
}

# ─── endpoint_state, endpoint_states: anyone to and from the daemon of the device ──

struct EndpointStateRequest {
    endpoint @0 :Endpoint;
}

# One change of the state of one endpoint.
struct EndpointStateChange {
    endpoint @0 :Endpoint;
    state @1 :State;
}

# ─── endpoint_offer, endpoint_withdraw: device to its daemon ─────────────

# The device offers a group of endpoints: those of one robot copy, or those of
# no copy. The reply comes once each writer that waited for one of them has its
# answer.
struct EndpointOfferRequest {
    # The copy, or empty for the group of no copy.
    copy @0 :Text;
    slots @1 :List(OfferedSlot);
    # Which group of the process this is, counted from 1. A repeat of a group
    # changes nothing, and another group of the same copy takes its place.
    group @2 :UInt64;
}

struct OfferedSlot {
    # An implementation slot of the device that offers several endpoints.
    slot @0 :Text;
    # The endpoints of the slot in this group, without the name of the copy.
    parts @1 :List(Text);
}

# The device withdraws a group. The turns on its endpoints end, and the links
# wait for the next offer. Withdrawing a group that is not offered succeeds.
struct EndpointWithdrawRequest {
    copy @0 :Text;
    group @1 :UInt64;
}

# ─── write_free: operator to daemon of the device ────────────────────────

struct WriteFreeRequest {
    instanceId @0 :Text;
    # One implementation slot of the instance, one endpoint of a slot that offers
    # several, or empty for each of them.
    endpoint @1 :Text;
}

struct WriteFreeResponse {
    freed @0 :List(FreedWriter);
}

# A writer that an operator removed from an endpoint.
struct FreedWriter {
    # The endpoint, by its name on the instance.
    endpoint @0 :Text;
    writer @1 :Consumer;
    # Whether the writer had the turn of the endpoint.
    held @2 :Bool;
}

# ─── consumer_linked: daemon of the device to daemon of the consumer ─────

struct ConsumerLinkedRequest {
    endpoint @0 :Endpoint;
    consumer @1 :Consumer;
}

struct ConsumerLinkedResponse {
    # Whether the process runs and is bound to the endpoint.
    linked @0 :Bool;
}

# ─── write_admission, endpoint_update: daemon to its device ──────────────

struct WriteAdmissionRequest {
    # The endpoint, by its name on the device.
    endpoint @0 :Text;
    writer @1 :Consumer;
    access @2 :Access;
}

struct WriteAdmissionResponse {
    union {
        accepted @0 :Void;
        # The reason of the device.
        refused @1 :Text;
    }
}

# Replaces the state of one endpoint of the device. The device answers once no
# command of an earlier turn can have an effect any more.
struct EndpointUpdateRequest {
    # The endpoint, by its name on the device.
    endpoint @0 :Text;
    state @1 :State;
}
