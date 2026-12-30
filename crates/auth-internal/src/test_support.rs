//! Fixtures for the tests of this crate and of the crates that consume it: a
//! valid enrollment, selection, peer and refusal. A test takes the one it is
//! about and overrides the fields that matter to it with struct update
//! syntax, so one place holds what a valid value looks like.

use daemon_config::consts::PeppyDirs;
use peppy_machine_proof::test_support::TestMachineCa;
pub use peppy_machine_proof::test_support::{EXPIRES_AT, ISSUED_AT};

use crate::client::{PeerStatus, RouterPeer};
use crate::enrollment::{
    CertificateValidity, ENROLLMENT_VERSION, Enrollment, EnrollmentBundle, EnrollmentDocument,
    IssuedMaterial, RouterEndpoint, RouterEndpoints, save,
};
use crate::error::{Problem, ProblemKind};
use crate::selection::{Named, PlatformSelection, SELECTION_VERSION};
use crate::storage::secret;

pub const WORKSPACE: &str = "ws-1";
pub const PROJECT: &str = "550e8400-e29b-41d4-a716-446655440000";
pub const PEER_ID: &str = "peer-1";
pub const PEER_NAME: &str = "robot-7";
pub const ZID: &str = "2f6c1d8e9a0b4c5d6e7f8091a2b3c4d5";
/// The hosts of the two instances of the router of [`PROJECT`].
pub const ROUTER_HOSTS: [&str; 2] = ["rtr-a-p.example", "rtr-b-p.example"];

/// The endpoints at [`ROUTER_HOSTS`], port 7447.
pub fn router_endpoints() -> RouterEndpoints {
    let endpoint = |host| RouterEndpoint::parse(host, 7447).expect("a valid endpoint");
    RouterEndpoints::parse(ROUTER_HOSTS.map(endpoint).to_vec()).expect("not empty")
}

/// The record of a machine enrolled in [`PROJECT`] as [`PEER_ID`], under
/// [`ZID`].
pub fn enrollment_document() -> EnrollmentDocument {
    EnrollmentDocument {
        version: ENROLLMENT_VERSION,
        api_url: "https://api.example".into(),
        workspace_id: WORKSPACE.into(),
        project_id: PROJECT.into(),
        peer_id: PEER_ID.into(),
        peer_name: PEER_NAME.into(),
        honez_id: pmi::RouterId::parse(ZID).expect("a valid router id"),
        namespace: config::namespace::Namespace::parse(PROJECT).expect("a valid namespace"),
        endpoints: router_endpoints(),
        enrolled_at: ISSUED_AT,
    }
}

/// A leaf issued at [`ISSUED_AT`] that expires at [`EXPIRES_AT`].
pub fn certificate_validity() -> CertificateValidity {
    CertificateValidity {
        not_before: ISSUED_AT,
        not_after: EXPIRES_AT,
    }
}

/// [`enrollment_document`] with [`certificate_validity`] and its material at
/// nominal paths, for a test whose enrollment reader is injected and opens
/// nothing.
pub fn enrollment() -> Enrollment {
    Enrollment {
        document: enrollment_document(),
        certificate: certificate_validity(),
        peer_key: "/peer/peer.key".into(),
        peer_certificate: "/peer/peer.crt".into(),
        trust_anchor: "/peer/ca.crt".into(),
        issuer_chain: "/peer/chain.crt".into(),
    }
}

/// A self-signed leaf for [`PEER_NAME`] valid from `not_before` to
/// `not_after` (unix seconds), PEM. Each call mints a new key, so two leaves
/// never read the same.
pub fn leaf_pem(not_before: i64, not_after: i64) -> String {
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("no names");
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, PEER_NAME);
    params.not_before =
        time::OffsetDateTime::from_unix_timestamp(not_before).expect("a date in range");
    params.not_after =
        time::OffsetDateTime::from_unix_timestamp(not_after).expect("a date in range");
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a key");
    params.self_signed(&key).expect("a self-signed leaf").pem()
}

/// [`leaf_pem`] with [`certificate_validity`].
pub fn leaf() -> String {
    leaf_pem(ISSUED_AT, EXPIRES_AT)
}

/// Enrolls the machine under `dirs` with `document`, as `peppy platform
/// enroll` would have: a leaf for [`PEER_NAME`] valid from [`ISSUED_AT`] to
/// [`EXPIRES_AT`] with its key, from an issuer of its own under a CA of the
/// project, as the platform issues it.
pub fn write_enrollment(dirs: &PeppyDirs, document: EnrollmentDocument) {
    let project = TestMachineCa::root("project CA");
    let issuer = project.issuer("issuer of the peer");
    let (leaf_pem, key_pem) = issuer.leaf_pem(PEER_NAME, ISSUED_AT, EXPIRES_AT);
    let bundle = EnrollmentBundle {
        peer_key_pem: secret(key_pem),
        issued: IssuedMaterial {
            document,
            certificate: CertificateValidity::parse_pem(&leaf_pem).expect("a certificate"),
            peer_certificate_pem: leaf_pem,
            trust_anchor_pem: project.trust_anchor_pem(),
            chain_pem: issuer.chain_pem(),
            platform_honez_config: "{}".into(),
        },
    };
    save(dirs, &bundle).expect("write the enrollment");
}

/// One peer of a router as the platform lists it.
pub fn router_peer(id: &str, name: &str, status: PeerStatus) -> RouterPeer {
    RouterPeer {
        id: id.into(),
        name: name.into(),
        certificate_cn: name.into(),
        status,
        certificate_expires_at: "2027-01-01T00:00:00Z".parse().expect("a valid time"),
        created_at: "2026-10-03T00:00:00Z".parse().expect("a valid time"),
    }
}

/// A selection of `user-123` at `https://api.example`: project `Field`
/// (`p-2`) in workspace `Robotics lab` (`ws-2`).
pub fn platform_selection() -> PlatformSelection {
    PlatformSelection {
        version: SELECTION_VERSION,
        api_origin: "https://api.example".into(),
        subject: "user-123".into(),
        workspace: Named {
            id: "ws-2".into(),
            name: "Robotics lab".into(),
        },
        project: Some(Named {
            id: "p-2".into(),
            name: "Field".into(),
        }),
        selected_at: ISSUED_AT,
    }
}

/// The common name of the certificate signing request in the body of an
/// enrollment (`{ "csr": "<pem>" }`), or `None` when the body carries no
/// request that parses and verifies.
pub fn enrollment_request_common_name(body: &[u8]) -> Option<String> {
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    let request = rcgen::CertificateSigningRequestParams::from_pem(body["csr"].as_str()?).ok()?;
    request
        .params
        .distinguished_name
        .iter()
        .find_map(|(kind, value)| match (kind, value) {
            (rcgen::DnType::CommonName, rcgen::DnValue::Utf8String(name)) => Some(name.clone()),
            _ => None,
        })
}

/// A refusal of `kind` with `status`, titled `Refused`, with no detail and
/// no delay.
pub fn problem(kind: ProblemKind, status: u16) -> Problem {
    Problem {
        kind,
        status,
        title: "Refused".into(),
        detail: None,
        retry_after_secs: None,
        pending_removals: None,
    }
}
