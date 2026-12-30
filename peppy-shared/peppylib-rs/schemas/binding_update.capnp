@0xb7c4e2a91f3d6058;

# Producer-binding delivery for the framework `binding_update` service.
#
# The daemon pushes ABSOLUTE binding state (never deltas) for one consumer
# slot: the slot's complete ordered producer set, in the order the plan listed
# it. A delivery replaces the slot wholesale, so a producer the delivery omits
# is gone from the slot. `sequence` orders deliveries so a retried request can
# never roll a slot back: the node rejects strictly-smaller sequences
# (`staleSequence = true`) and treats an equal sequence as an idempotent retry.
#
# A node that refuses a delivery (an unknown slot, a member count the slot's
# cardinality forbids, a sequence it already holds with other state, a caller
# that is not its daemon) gives an error reply with the failure kind `rejected`
# and the reason.

struct BindingUpdateRequest {
    linkId @0 :Text;
    # The receiving node's own consumer-slot link_id being updated.
    sequence @1 :UInt64;
    producers @2 :List(BoundMember);
    # Every member bound to this slot right now, in plan order.
}

struct BindingUpdateResponse {
    staleSequence @0 :Bool;
    # True when the request's sequence was strictly older than the slot's
    # current one (a delayed retry): the node kept the state it holds, and
    # the daemon treats the delivery as already superseded.
}

struct BoundMember {
    coreNode @0 :Text;
    instanceId @1 :Text;
    copy @2 :Text;
    # The copy the producer's instance belongs to; empty for an instance run
    # outside a copy.
    instanceIdInCopy @3 :Text;
    # The id the copy's fragment wrote for the instance, which the copy runs
    # as `<copy>_<instanceIdInCopy>`, or the part of an endpoint that a shared
    # instance offers for the copy. Set exactly when `copy` is; the node
    # refuses a delivery that names one without the other.
    endpoint @4 :Text;
    # The endpoint of the instance that the member is: its implementation slot,
    # followed by `/` and the name of the endpoint in a slot that offers
    # several. Empty for a producer that a `depends_on.nodes` slot binds.
}
