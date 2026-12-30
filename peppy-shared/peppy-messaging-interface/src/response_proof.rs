//! The proof of the daemon that answers a call of another machine.
//!
//! A daemon that has a machine proof signs its response to each call that
//! carries one, with the key of its boot. The signature covers the signature
//! of the call, the key expression of the reply (which holds the core node and
//! the boot of the daemon) and the payload ([`SignedResponse`]). The signature
//! of a call covers its nonce, so a response proves itself to one call alone:
//! a response to an earlier call, or of an earlier boot, never proves a later
//! one.
//!
//! The proof carries the machine proof of the daemon beside the signature.
//! This crate carries it and does not read it: the caller gets both, with what
//! they sign, as the [`ResponseEvidence`] of the response.

use bytes::Bytes;
use std::fmt;
use std::sync::Arc;

use crate::call_proof::{
    CallProof, CallSigner, ClientPublicKey, ProofDecodeError, Reader, SIGNATURE_LEN,
};
use crate::types::{Payload, TopicMessage};
use crate::wire::honez_format::ServiceQueryAttachment;

/// The first byte of an encoded proof.
const PROOF_VERSION: u8 = 0x01;

/// The context that starts the signed bytes of a response, so a signature of a
/// response is never a valid signature of another kind of statement.
const SIGNED_RESPONSE_CONTEXT: &[u8] = b"peppy/response-proof/v1";

/// What the proof of a response signs.
#[derive(Clone, Copy, Debug)]
struct SignedResponse<'a> {
    /// The signature of the call that the response answers, which covers the
    /// namespace of the session and the nonce of the call.
    call_signature: &'a [u8; SIGNATURE_LEN],
    /// The key expression of the reply, without the namespace.
    key_expr: &'a str,
    payload: &'a [u8],
}

impl SignedResponse<'_> {
    /// The bytes that the signature of the response covers. Each field of a
    /// variable length carries its length, so two different responses never
    /// give the same bytes.
    fn signed_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(
            SIGNED_RESPONSE_CONTEXT.len()
                + SIGNATURE_LEN
                + 2 * size_of::<u64>()
                + self.key_expr.len()
                + self.payload.len(),
        );
        bytes.extend_from_slice(SIGNED_RESPONSE_CONTEXT);
        bytes.extend_from_slice(self.call_signature);
        for field in [self.key_expr.as_bytes(), self.payload] {
            bytes.extend_from_slice(&(field.len() as u64).to_be_bytes());
            bytes.extend_from_slice(field);
        }
        bytes
    }
}

/// How a daemon signs its response to one call of another machine.
#[derive(Clone, Debug)]
pub struct ResponseSigning {
    signer: Arc<CallSigner>,
    machine_proof: Bytes,
    call_signature: [u8; SIGNATURE_LEN],
}

impl ResponseSigning {
    /// How `signer` signs the response to the call that `call` proves. `None`
    /// when the call carries no machine proof, as a call of this machine, or
    /// when `signer` has none to give back.
    pub fn answering(signer: &Arc<CallSigner>, call: &CallProof) -> Option<Self> {
        call.machine_proof()?;
        Some(Self {
            signer: Arc::clone(signer),
            machine_proof: signer.machine_proof()?.clone(),
            call_signature: *call.signature(),
        })
    }

    /// The proof of the response `payload` on the reply key expression
    /// `key_expr`.
    pub(crate) fn prove(&self, key_expr: &str, payload: &[u8]) -> ResponseProof {
        let signed = SignedResponse {
            call_signature: &self.call_signature,
            key_expr,
            payload,
        };
        ResponseProof {
            signature: self.signer.sign(&signed.signed_bytes()),
            machine_proof: self.machine_proof.clone(),
        }
    }
}

/// The proof that a signed response carries.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ResponseProof {
    signature: [u8; SIGNATURE_LEN],
    machine_proof: Bytes,
}

impl ResponseProof {
    /// Appends the encoded proof to `out`: the version, the signature, then
    /// the machine proof up to the end.
    pub(crate) fn encode_into(&self, out: &mut Vec<u8>) {
        out.push(PROOF_VERSION);
        out.extend_from_slice(&self.signature);
        out.extend_from_slice(&self.machine_proof);
    }

    /// The proof encoded in `bytes`, which hold it whole and nothing after it.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, ProofDecodeError> {
        let mut reader = Reader::new(bytes);
        reader.take_version(PROOF_VERSION)?;
        let signature = reader.take()?;
        let machine_proof = Bytes::copy_from_slice(reader.take_rest());
        Ok(Self {
            signature,
            machine_proof,
        })
    }
}

impl fmt::Debug for ResponseProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseProof")
            .field("machine_proof_len", &self.machine_proof.len())
            .finish_non_exhaustive()
    }
}

/// A signed call that this session sent, which the proofs of its responses
/// answer.
#[derive(Clone, Debug)]
pub(crate) struct SentCall {
    namespace: String,
    signature: [u8; SIGNATURE_LEN],
}

impl SentCall {
    /// The call that `attachment` proves, sent in `namespace`. `None` when the
    /// call is not signed.
    pub(crate) fn of(namespace: &str, attachment: &ServiceQueryAttachment) -> Option<Self> {
        let proof = attachment.proof.as_ref()?;
        Some(Self {
            namespace: namespace.to_owned(),
            signature: *proof.signature(),
        })
    }

    /// The evidence of the reply `message` to this call, which carries
    /// `proof`.
    pub(crate) fn evidence(
        &self,
        message: &TopicMessage,
        proof: ResponseProof,
    ) -> ResponseEvidence {
        ResponseEvidence {
            namespace: self.namespace.clone(),
            core_node: message.core_node().to_owned(),
            instance_id: message.instance_id().to_owned(),
            key_expr: message.key_expr().to_owned(),
            payload: message.payload().clone(),
            call_signature: self.signature,
            proof,
        }
    }
}

/// The evidence of the daemon that gave a response, as the caller received it:
/// the proof of the response and everything that the proof signs. It proves
/// nothing until its machine proof is verified and gives the key that
/// [`Self::is_signed_by`] accepts.
#[derive(Clone)]
pub struct ResponseEvidence {
    namespace: String,
    core_node: String,
    instance_id: String,
    key_expr: String,
    payload: Payload,
    call_signature: [u8; SIGNATURE_LEN],
    proof: ResponseProof,
}

impl ResponseEvidence {
    /// The namespace of the session that sent the call.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The core node that the reply gives as its sender.
    pub fn core_node(&self) -> &str {
        &self.core_node
    }

    /// The instance id that the reply gives as its sender.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// The machine proof of the key that signed the response.
    pub fn machine_proof(&self) -> &[u8] {
        &self.proof.machine_proof
    }

    /// Whether `key` signed this response, to the call that this session sent.
    pub fn is_signed_by(&self, key: &ClientPublicKey) -> bool {
        let signed = SignedResponse {
            call_signature: &self.call_signature,
            key_expr: &self.key_expr,
            payload: &self.payload.as_bytes(),
        };
        key.verifies(&signed.signed_bytes(), &self.proof.signature)
    }
}

impl fmt::Debug for ResponseEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseEvidence")
            .field("namespace", &self.namespace)
            .field("core_node", &self.core_node)
            .field("instance_id", &self.instance_id)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_proof::{CallReceiver, ClientCredential, ClientKey, SignedCall};
    use crate::wire::ServiceQueryKind;

    const REPLY: &str = "cn-cloud/cn-desk/bridge/first_boot/service/node/cn-desk/core/_/stack_list";

    fn signer(machine_proof: Option<&'static [u8]>) -> Arc<CallSigner> {
        let machine_proof = machine_proof.map(Bytes::from_static);
        Arc::new(ClientCredential::new(ClientKey::generate(), machine_proof).into_signer())
    }

    /// A call that a caller with a machine proof signs for `receiver`, as its
    /// attachment and as the call that the caller keeps.
    fn call_for(receiver: CallReceiver) -> (CallProof, SentCall) {
        let proof = signer(Some(b"machine of the caller")).prove(
            &SignedCall {
                namespace: "ws-a",
                key_expr: "cn-desk/first_boot/cn-cloud/bridge/service/node/cn-desk/core/_/stack_list",
                kind: ServiceQueryKind::UserRequest,
                payload: b"request",
            },
            receiver,
        );
        let attachment = ServiceQueryAttachment {
            kind: ServiceQueryKind::UserRequest,
            proof: Some(proof.clone()),
        };
        let sent = SentCall::of("ws-a", &attachment).expect("the call is signed");
        (proof, sent)
    }

    fn message(key_expr: &str, payload: &'static [u8]) -> TopicMessage {
        TopicMessage::new(key_expr, Payload::from_bytes(Bytes::from_static(payload)))
            .expect("a reply key expression")
    }

    #[test]
    fn a_response_proves_the_key_of_the_daemon_that_answers_the_call() {
        let daemon = signer(Some(b"machine of the daemon"));
        let (call, sent) = call_for(CallReceiver::OtherMachine);
        let proof = ResponseSigning::answering(&daemon, &call)
            .expect("the daemon signs its response")
            .prove(REPLY, b"stack");

        let evidence = sent.evidence(&message(REPLY, b"stack"), proof);
        assert_eq!(evidence.namespace(), "ws-a");
        assert_eq!(evidence.core_node(), "cn-desk");
        assert_eq!(evidence.instance_id(), "first_boot");
        assert_eq!(evidence.machine_proof(), b"machine of the daemon");
        assert!(evidence.is_signed_by(&daemon.public_key()));
        assert!(!evidence.is_signed_by(&signer(None).public_key()));
    }

    #[test]
    fn a_response_does_not_prove_another_payload_sender_or_call() {
        let daemon = signer(Some(b"machine"));
        let key = daemon.public_key();
        let (call, sent) = call_for(CallReceiver::OtherMachine);
        let proof = ResponseSigning::answering(&daemon, &call)
            .expect("the daemon signs its response")
            .prove(REPLY, b"stack");
        let is_signed =
            |sent: &SentCall, message| sent.evidence(&message, proof.clone()).is_signed_by(&key);
        assert!(is_signed(&sent, message(REPLY, b"stack")));

        assert!(!is_signed(&sent, message(REPLY, b"other")), "the payload");
        for (from, to) in [
            ("first_boot", "second_boot"),
            ("cn-cloud/cn-desk", "cn-cloud/cn-lab"),
            ("stack_list", "stack_topics"),
        ] {
            let other = REPLY.replace(from, to);
            assert_ne!(other, REPLY);
            assert!(!is_signed(&sent, message(&other, b"stack")), "{other}");
        }
        let (_, later) = call_for(CallReceiver::OtherMachine);
        assert!(
            !is_signed(&later, message(REPLY, b"stack")),
            "an identical later call"
        );
    }

    #[test]
    fn a_daemon_signs_its_response_to_a_call_that_carries_a_machine_proof_alone() {
        let (local, _) = call_for(CallReceiver::ThisMachine);
        assert!(ResponseSigning::answering(&signer(Some(b"machine")), &local).is_none());

        let (remote, _) = call_for(CallReceiver::OtherMachine);
        assert!(ResponseSigning::answering(&signer(None), &remote).is_none());
        assert!(ResponseSigning::answering(&signer(Some(b"machine")), &remote).is_some());
    }

    #[test]
    fn an_unsigned_call_gets_no_evidence() {
        let attachment = ServiceQueryAttachment {
            kind: ServiceQueryKind::UserRequest,
            proof: None,
        };
        assert!(SentCall::of("ws-a", &attachment).is_none());
    }
}
