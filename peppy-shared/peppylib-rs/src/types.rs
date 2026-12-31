pub use core_node_api::Payload;

/// A wrapper around `pmi::TopicMessage` to abstract away the underlying message implementation.
///
/// Cloning copies the envelope's identity strings and bumps the payload's
/// refcount, never the wire bytes. That is what lets a binding whose wrapper
/// outlives the receive call (the Python `TopicMessage`) keep the whole message
/// instead of destructuring it into owned fields and copying the payload out.
#[derive(Clone)]
pub struct Message(pub(crate) pmi::TopicMessage);

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Message")
            .field("instance_id", &self.instance_id())
            .field("core_node", &self.core_node())
            .field("payload", &self.payload())
            .finish()
    }
}

impl Message {
    /// Get the payload of the message as an owned [`Payload`].
    ///
    /// Use this when you need to hand ownership of the bytes onward (e.g.
    /// echoing a payload back as a response). For read-only access (decode,
    /// length, emptiness) prefer [`payload_bytes`](Self::payload_bytes), which
    /// avoids the copy on the common contiguous path.
    pub fn payload(&self) -> Payload {
        Payload::from(self.0.payload().to_bytes())
    }

    /// Borrow the payload bytes without copying when the underlying buffer is
    /// contiguous (the common Honez/mock case); returns an owned buffer only for
    /// a non-contiguous multi-slice payload. Unlike [`payload`](Self::payload),
    /// this does not allocate on the receive hot path for read-only callers.
    pub fn payload_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        self.0.payload().as_bytes()
    }

    /// Get the instance ID of the sender.
    pub fn instance_id(&self) -> &str {
        self.0.instance_id()
    }

    /// Get the core node of the sender.
    pub fn core_node(&self) -> &str {
        self.0.core_node()
    }

    /// The turn of the writer that sent the message, for a topic that the
    /// consumers of a contract emit.
    pub(crate) fn turn(&self) -> Option<config::write_access::TurnId> {
        self.0.turn()
    }

    /// The evidence of the daemon that gave the message, for the response of
    /// a daemon to a call that carries a machine proof; `None` on every other
    /// message.
    pub fn into_evidence(self) -> Option<pmi::ResponseEvidence> {
        self.0.into_evidence()
    }

    /// The address of the sender as a producer of `target`: with the endpoint
    /// that it answers or publishes at when `target` is a contract.
    pub(crate) fn producer_of(
        &self,
        target: &pmi::SenderTarget,
    ) -> crate::error::Result<config::runtime::ProducerRef> {
        Ok(self.0.producer_of(target)?)
    }

    /// Producer's bound `link_id`, parsed from the inbound topic keyexpr.
    /// Returns an empty string for messages that arrived via a non-topic
    /// path (e.g. service responses), where no `link_id` is encoded in the
    /// reply keyexpr's caller slots.
    pub fn link_id(&self) -> &str {
        self.0.link_id()
    }
}

impl From<pmi::TopicMessage> for Message {
    fn from(msg: pmi::TopicMessage) -> Self {
        Self(msg)
    }
}

/// Error returned by non-blocking receive operations when no message is
/// available or the channel has been closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TryRecvError {
    /// The channel is currently empty; no message is available.
    Empty,
    /// The channel has been closed and will not produce further messages.
    Disconnected,
}

impl From<flume::TryRecvError> for TryRecvError {
    fn from(err: flume::TryRecvError) -> Self {
        match err {
            flume::TryRecvError::Empty => Self::Empty,
            flume::TryRecvError::Disconnected => Self::Disconnected,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Message;

    /// Large enough that a copy cannot be recycled onto the source buffer's
    /// address, which would make the pointer comparisons pass for the wrong
    /// reason.
    const WIRE_BUFFER_LEN: usize = 64 * 1024;

    fn received_message(payload: pmi::Payload) -> Message {
        Message::from(pmi::TopicMessage::from_parts(
            "core_node".to_string(),
            "instance".to_string(),
            payload,
        ))
    }

    /// The two accessors return the same bytes, so pointer identity is the only
    /// way to see the difference that matters: `payload_bytes` reaches into the
    /// honez buffer, while `payload` has to allocate and memcpy because it hands
    /// back ownership. Receive paths take the borrowing one.
    #[cfg(feature = "honez")]
    #[test]
    fn payload_bytes_borrows_the_wire_buffer_where_payload_copies_it() {
        let message = received_message(pmi::Payload::from_zbytes(honez::bytes::ZBytes::from(
            vec![4u8; WIRE_BUFFER_LEN],
        )));
        let wire_address = message.payload_bytes().as_ptr();

        assert_ne!(message.payload().as_ref().as_ptr(), wire_address);
        assert_eq!(message.payload().as_ref(), message.payload_bytes().as_ref());
    }

    /// A binding whose wrapper outlives the receive call clones the whole
    /// message rather than copying the body out of it (the Python
    /// `TopicMessage`, reached through `ServiceRequestContext::message`). That
    /// clone has to ride the payload's refcount.
    #[test]
    fn cloning_a_message_leaves_the_payload_buffer_shared() {
        let source = bytes::Bytes::from(vec![6u8; WIRE_BUFFER_LEN]);
        let wire_address = source.as_ptr();
        let message = received_message(pmi::Payload::from_bytes(source));

        assert_eq!(message.payload_bytes().as_ptr(), wire_address);
    }
}
