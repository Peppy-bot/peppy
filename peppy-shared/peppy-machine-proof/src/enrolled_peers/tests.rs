use super::*;
use crate::test_support::{EXPIRES_AT, ISSUED_AT, MachineFiles, TestMachineCa};
use crate::{BootCredential, CaKind, MachineIdentity};
use bytes::Bytes;
use pmi::{
    CallReceiver, CallSigner, CallSigning, ClientCredential, ClientKey, MessengerBackend,
    MockAdapter, Namespace, Payload, ResponseSigning, SenderTarget, ServiceKind, ServiceQueryKind,
    ServiceWireReceiver, ServiceWireSender,
};
use std::assert_matches;
use std::sync::Arc;
use std::time::Duration;

const ARM: &str = "11111111-1111-4111-8111-111111111111";
const DESK: &str = "22222222-2222-4222-8222-222222222222";
const CORE_NODE: &str = "calm-heron";
const FIRST_BOOT: &str = "first-boot";
const SECOND_BOOT: &str = "second-boot";

/// A moment in the validity of the test certificates.
fn during_validity() -> SystemTime {
    at(i64::midpoint(ISSUED_AT, EXPIRES_AT))
}

fn at(unix_seconds: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(unix_seconds.unsigned_abs())
}

/// A project of the platform.
struct Project {
    ca: TestMachineCa,
    directory: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        Self {
            ca: TestMachineCa::root("CA of a project"),
            directory: tempfile::tempdir().unwrap(),
        }
    }

    /// The files of the peer `id`. Every peer has the same common name.
    fn enroll(&self, id: &str) -> MachineFiles {
        let directory = self.directory.path().join(id);
        std::fs::create_dir(&directory).unwrap();
        self.ca.issuer(id).write_machine(&directory, "my-robot")
    }

    fn trust(&self) -> MachineTrust {
        let path = self.directory.path().join("project-ca.crt");
        std::fs::write(&path, self.ca.trust_anchor_pem()).unwrap();
        MachineTrust::read(&path, CaKind::Platform).unwrap()
    }
}

/// The peers `peers`, each with its id and its files.
fn enrolled(peers: &[(&str, &MachineFiles)]) -> EnrolledPeers {
    EnrolledPeers::new(peers.iter().map(|(id, files)| {
        let key = PeerKey::of_certificate_request(&files.certificate_request_pem()).unwrap();
        ((*id).to_owned(), key)
    }))
}

/// A boot of the daemon of the machine of `files` as `core_node`.
struct Boot {
    core_node: &'static str,
    instance_id: &'static str,
    key: ClientKey,
    credential: BootCredential,
}

impl Boot {
    fn of(files: &MachineFiles, core_node: &'static str, instance_id: &'static str) -> Self {
        let key = ClientKey::generate();
        let credential = MachineIdentity::read(&[&files.certificate], &files.private_key)
            .unwrap()
            .boot_credential(
                Namespace::local().as_str(),
                core_node,
                instance_id,
                &key.public_key(),
            );
        Self {
            core_node,
            instance_id,
            key,
            credential,
        }
    }

    /// The evidence of a response that this daemon gives as itself.
    async fn evidence(&self) -> ResponseEvidence {
        let signer = signer(self.key.clone(), self.credential.daemon_proof());
        response_evidence(self.core_node, self.instance_id, signer).await
    }
}

fn signer(key: ClientKey, machine_proof: Bytes) -> Arc<CallSigner> {
    Arc::new(ClientCredential::new(key, Some(machine_proof)).into_signer())
}

/// The evidence that a caller of another machine gets of a response that
/// `signer` signs, given as the instance `instance_id` of `core_node`.
async fn response_evidence(
    core_node: &str,
    instance_id: &str,
    signer: Arc<CallSigner>,
) -> ResponseEvidence {
    let mut session = MockAdapter::default();
    session.start_session().await.unwrap();
    let target = SenderTarget::node(core_node, "core").unwrap();
    let kind = ServiceKind::Service;
    let endpoint = session
        .listen_service(
            &ServiceWireReceiver::new(core_node, instance_id, target.clone(), "stack_list", kind)
                .unwrap(),
        )
        .await
        .unwrap();
    let caller = self::signer(ClientKey::generate(), Bytes::from_static(b"bridge"));
    let call = ServiceWireSender::new("bridge", "bridge", None, target, "stack_list", kind)
        .unwrap()
        .signed(CallSigning::new(caller, CallReceiver::OtherMachine));
    let mut replies = session
        .call_service(
            &call,
            Payload::from_bytes(Bytes::new()),
            ServiceQueryKind::UserRequest,
            None,
        )
        .await
        .unwrap();
    let request = endpoint.rx.recv_async().await.unwrap();
    let signing = ResponseSigning::answering(&signer, request.proof.as_ref().unwrap()).unwrap();
    request
        .token
        .respond_signed_response(Payload::from_bytes(Bytes::from_static(b"stack")), &signing)
        .await
        .unwrap();
    let reply = replies.rx.recv().await.unwrap();
    reply
        .into_message()
        .into_evidence()
        .expect("the response is signed")
}

fn daemon(peer_id: &str, core_node: &str, instance_id: &str) -> VerifiedDaemon {
    VerifiedDaemon {
        peer_id: peer_id.to_owned(),
        core_node: core_node.to_owned(),
        instance_id: instance_id.to_owned(),
    }
}

#[tokio::test]
async fn each_response_names_the_peer_whose_key_the_daemon_holds() {
    let project = Project::new();
    let (arm, desk) = (project.enroll(ARM), project.enroll(DESK));
    let peers = enrolled(&[(ARM, &arm), (DESK, &desk)]);
    let trust = project.trust();

    for (id, files) in [(ARM, &arm), (DESK, &desk)] {
        let evidence = Boot::of(files, CORE_NODE, FIRST_BOOT).evidence().await;
        assert_eq!(
            peers
                .identify(&trust, Some(&evidence), during_validity())
                .unwrap(),
            daemon(id, CORE_NODE, FIRST_BOOT),
            "the two daemons give one core node, one boot and one common name"
        );
    }
}

#[tokio::test]
async fn a_new_boot_and_a_renewed_certificate_keep_the_peer() {
    let project = Project::new();
    let arm = project.enroll(ARM);
    let peers = enrolled(&[(ARM, &arm)]);
    let trust = project.trust();
    let renewed_until = EXPIRES_AT - 1;
    project
        .ca
        .issuer(ARM)
        .renew_machine(&arm, "my-robot", renewed_until);

    let evidence = Boot::of(&arm, CORE_NODE, SECOND_BOOT).evidence().await;
    assert_eq!(
        peers
            .identify(&trust, Some(&evidence), during_validity())
            .unwrap(),
        daemon(ARM, CORE_NODE, SECOND_BOOT)
    );
}

#[tokio::test]
async fn the_credential_of_a_daemon_proves_no_response_of_another_key() {
    let project = Project::new();
    let arm = project.enroll(ARM);
    let peers = enrolled(&[(ARM, &arm)]);
    let copied = Boot::of(&arm, CORE_NODE, FIRST_BOOT)
        .credential
        .daemon_proof();

    let evidence =
        response_evidence(CORE_NODE, FIRST_BOOT, signer(ClientKey::generate(), copied)).await;
    assert_matches!(
        peers.identify(&project.trust(), Some(&evidence), during_validity()),
        Err(UnidentifiedDaemon::Signature)
    );
}

#[tokio::test]
async fn a_boot_proves_no_response_under_another_boot_or_core_node() {
    let project = Project::new();
    let arm = project.enroll(ARM);
    let peers = enrolled(&[(ARM, &arm)]);
    let boot = Boot::of(&arm, CORE_NODE, FIRST_BOOT);
    let signer = signer(boot.key.clone(), boot.credential.daemon_proof());

    let evidence = response_evidence(CORE_NODE, SECOND_BOOT, Arc::clone(&signer)).await;
    assert_matches!(
        peers.identify(&project.trust(), Some(&evidence), during_validity()),
        Err(UnidentifiedDaemon::MachineProof(MachineProofError::NoEndorsement(claimed)))
            if claimed == SECOND_BOOT,
        "the evidence of the first boot under the id of the second one"
    );
    let evidence = response_evidence("brave-otter", FIRST_BOOT, signer).await;
    assert_matches!(
        peers.identify(&project.trust(), Some(&evidence), during_validity()),
        Err(UnidentifiedDaemon::MachineProof(
            MachineProofError::NamesAnother {
                field: "the core node",
                ..
            }
        ))
    );
}

#[tokio::test]
async fn a_client_of_a_daemon_does_not_answer_for_it() {
    let project = Project::new();
    let arm = project.enroll(ARM);
    let peers = enrolled(&[(ARM, &arm)]);
    let boot = Boot::of(&arm, CORE_NODE, FIRST_BOOT);
    let node = ClientKey::generate();
    let proof = boot
        .credential
        .client_proof("arm_inst", &node.public_key(), &boot.key);

    let evidence = response_evidence(CORE_NODE, "arm_inst", signer(node, proof)).await;
    assert_matches!(
        peers.identify(&project.trust(), Some(&evidence), during_validity()),
        Err(UnidentifiedDaemon::NotADaemon)
    );
}

#[tokio::test]
async fn a_certificate_of_another_project_or_out_of_its_validity_is_refused() {
    let (ours, theirs) = (Project::new(), Project::new());
    let arm = theirs.enroll(ARM);
    let peers = enrolled(&[(ARM, &arm)]);
    let evidence = Boot::of(&arm, CORE_NODE, FIRST_BOOT).evidence().await;

    assert_matches!(
        peers.identify(&ours.trust(), Some(&evidence), during_validity()),
        Err(UnidentifiedDaemon::MachineProof(MachineProofError::Chain(
            _
        ))),
        "the peer is known, but the certificate comes from another CA"
    );
    for now in [ISSUED_AT - 1, EXPIRES_AT + 1] {
        assert_matches!(
            peers.identify(&theirs.trust(), Some(&evidence), at(now)),
            Err(UnidentifiedDaemon::MachineProof(MachineProofError::Chain(
                _
            )))
        );
    }
}

#[tokio::test]
async fn a_key_of_no_peer_and_a_key_of_two_peers_name_no_peer() {
    let project = Project::new();
    let (arm, desk) = (project.enroll(ARM), project.enroll(DESK));
    let trust = project.trust();
    let evidence = Boot::of(&arm, CORE_NODE, FIRST_BOOT).evidence().await;
    let identify =
        |peers: EnrolledPeers| peers.identify(&trust, Some(&evidence), during_validity());

    assert_matches!(
        identify(enrolled(&[(DESK, &desk)])),
        Err(UnidentifiedDaemon::NotEnrolled)
    );
    assert_matches!(
        identify(enrolled(&[(ARM, &arm), (DESK, &arm)])),
        Err(UnidentifiedDaemon::SharedKey(ids)) if ids.iter().eq([ARM, DESK])
    );
    assert_eq!(
        identify(enrolled(&[(ARM, &arm), (ARM, &arm)])).unwrap(),
        daemon(ARM, CORE_NODE, FIRST_BOOT),
        "one peer given twice"
    );
}

#[test]
fn a_response_without_evidence_names_no_peer() {
    let project = Project::new();
    let arm = project.enroll(ARM);
    assert_matches!(
        enrolled(&[(ARM, &arm)]).identify(&project.trust(), None, during_validity()),
        Err(UnidentifiedDaemon::NoEvidence)
    );
}

#[test]
fn a_text_that_is_no_certificate_request_gives_no_key() {
    let project = Project::new();
    let certificate = std::fs::read_to_string(project.enroll(ARM).certificate).unwrap();
    for text in ["", "a certificate request", &certificate] {
        assert_matches!(PeerKey::of_certificate_request(text), Err(PeerKeyError(_)));
    }
}
