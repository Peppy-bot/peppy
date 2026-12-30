//! The enrolled peers of a project, and the check that joins the response of a
//! daemon to one of them.

use pmi::ResponseEvidence;
use rustls_pki_types::CertificateDer;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::time::SystemTime;
use x509_parser::prelude::{FromDer, X509CertificationRequest};
use x509_parser::x509::SubjectPublicKeyInfo;

use crate::{ClaimedSender, MachineProof, MachineProofError, MachineTrust};

/// The public key of an enrolled peer: the algorithm and the bits of the key,
/// which the certificate request of the peer and each of its certificates
/// give alike.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PeerKey {
    algorithm: String,
    bits: Vec<u8>,
}

impl PeerKey {
    /// The public key of the PEM certificate request `request`, which the
    /// platform took from the peer. The platform checks at the enrollment that
    /// the peer holds the private key: this does not check it again.
    pub fn of_certificate_request(request: &str) -> Result<Self, PeerKeyError> {
        let (_, pem) = x509_parser::pem::parse_x509_pem(request.as_bytes())
            .map_err(|error| PeerKeyError(error.to_string()))?;
        let (_, request) = X509CertificationRequest::from_der(&pem.contents)
            .map_err(|error| PeerKeyError(error.to_string()))?;
        Ok(Self::of(&request.certification_request_info.subject_pki))
    }

    /// The public key of the certificate `der`.
    fn of_certificate(der: &CertificateDer<'_>) -> Result<Self, MachineProofError> {
        let (_, certificate) = x509_parser::parse_x509_certificate(der.as_ref())
            .map_err(|error| MachineProofError::Decode(error.to_string()))?;
        Ok(Self::of(certificate.public_key()))
    }

    fn of(key: &SubjectPublicKeyInfo<'_>) -> Self {
        Self {
            algorithm: key.algorithm.algorithm.to_id_string(),
            bits: key.subject_public_key.data.to_vec(),
        }
    }
}

impl fmt::Debug for PeerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerKey")
            .field("algorithm", &self.algorithm)
            .finish_non_exhaustive()
    }
}

/// The text is not a certificate request in PEM.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the certificate request of the peer does not parse: {0}")]
pub struct PeerKeyError(String);

/// The live daemon that gave a response, and the peer that it runs on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VerifiedDaemon {
    /// The id of the enrolled peer, as the caller gave it to
    /// [`EnrolledPeers::new`].
    pub peer_id: String,
    pub core_node: String,
    /// The instance id of the boot of the daemon, which a restart changes.
    pub instance_id: String,
}

/// Why a response is joined to no enrolled peer.
#[derive(Debug, thiserror::Error)]
pub enum UnidentifiedDaemon {
    /// The peppy of the daemon signs no response, or signs it in a format that
    /// the peppy of the caller does not read, or the call carried no machine
    /// proof.
    #[error("the response carries no readable evidence of the daemon that gave it")]
    NoEvidence,
    #[error("the machine proof of the response is refused: {0}")]
    MachineProof(#[from] MachineProofError),
    /// A client of the daemon signed it, such as an instance of a node.
    #[error("the sender of the response is not the daemon of its machine")]
    NotADaemon,
    #[error("the signature of the response does not verify with the key of the daemon")]
    Signature,
    #[error("the machine of the daemon is no enrolled peer of the project")]
    NotEnrolled,
    #[error("the peers {0:?} are enrolled with one key, so the key names none of them")]
    SharedKey(BTreeSet<String>),
}

/// The enrolled peers of one project, by the public key of their certificate
/// request. It holds the peers that the project trusts now: a revoked peer
/// keeps a certificate that verifies until it expires, so leave it out.
#[derive(Clone, Debug, Default)]
pub struct EnrolledPeers {
    ids: HashMap<PeerKey, BTreeSet<String>>,
}

impl EnrolledPeers {
    /// The peers `peers`, each with its id and its key.
    pub fn new(peers: impl IntoIterator<Item = (String, PeerKey)>) -> Self {
        let mut ids = HashMap::<_, BTreeSet<_>>::new();
        for (id, key) in peers {
            ids.entry(key).or_default().insert(id);
        }
        Self { ids }
    }

    /// The daemon that gave the response of `evidence`, and its peer. `trust`
    /// is the CA of the project, and `now` the time that the certificate of
    /// the peer must be valid at.
    ///
    /// The evidence is of one response to one call. It says nothing of another
    /// response, so identify the daemon of each response with its own
    /// evidence, and give the content of the response to the peer that this
    /// returns, never to the one that the call was meant for.
    pub fn identify(
        &self,
        trust: &MachineTrust,
        evidence: Option<&ResponseEvidence>,
        now: SystemTime,
    ) -> Result<VerifiedDaemon, UnidentifiedDaemon> {
        let evidence = evidence.ok_or(UnidentifiedDaemon::NoEvidence)?;
        let proof = MachineProof::decode(evidence.machine_proof())?;
        let sender = ClaimedSender {
            namespace: evidence.namespace(),
            core_node: evidence.core_node(),
            instance_id: evidence.instance_id(),
        };
        let proven = trust.verify_decoded(&proof, sender, now)?;
        if !proven.is_daemon {
            return Err(UnidentifiedDaemon::NotADaemon);
        }
        if !evidence.is_signed_by(&proven.key) {
            return Err(UnidentifiedDaemon::Signature);
        }
        let key = PeerKey::of_certificate(&proof.boot.certificates[0])?;
        Ok(VerifiedDaemon {
            peer_id: self.id_of(&key)?.to_owned(),
            core_node: evidence.core_node().to_owned(),
            instance_id: evidence.instance_id().to_owned(),
        })
    }

    /// The id of the one peer that is enrolled with `key`.
    fn id_of(&self, key: &PeerKey) -> Result<&str, UnidentifiedDaemon> {
        let ids = self.ids.get(key).ok_or(UnidentifiedDaemon::NotEnrolled)?;
        match ids.iter().collect::<Vec<_>>()[..] {
            [id] => Ok(id),
            _ => Err(UnidentifiedDaemon::SharedKey(ids.clone())),
        }
    }
}

#[cfg(test)]
mod tests;
