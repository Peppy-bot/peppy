//! How a service of the platform joins each daemon of a project to the
//! enrolled peer that it runs on, with real daemons on the mock adapter. The
//! service is the bridge of the project: it runs no daemon, and it reads
//! `stack_list` and `stack_topics` of every live daemon.

mod common;

use common::{create_mock_messenger, default_node_arguments, new_test_data_dir};
use core_node::{CoreNode, CoreNodeConfig};
use core_node_api::ServiceRequest;
use core_node_api::encoding::{StackListRequest, StackTopicsRequest};
use daemon_config::consts::PeppyDirs;
use daemon_config::launcher::LaunchValues;
use daemon_config::peppy_config::PeppyConfig;
use peppy_machine_proof::test_support::{MachineFiles, TestMachineCa};
use peppy_machine_proof::{
    CaKind, EnrolledPeers, MachineCertificate, MachineIdentity, MachineTrust, PeerKey,
    VerifiedDaemon,
};
use peppylib::CoreNodePresenceMessenger;
use peppylib::core_node::transport;
use peppylib::messaging::{CoreNodePresence, MessengerHandle, ProducerRef};
use pmi::{ClientCredential, ClientKey, Messenger};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;
use tokio::sync::Mutex;

const BRIDGE: &str = "project_bridge";
const BRIDGE_INSTANCE: &str = "bridge_inst";
/// The common name of the certificate of each peer: the label that its person
/// chose, the same for all.
const DISPLAY_NAME: &str = "my-robot";
const ARM: &str = "11111111-1111-4111-8111-111111111111";
const DESK: &str = "22222222-2222-4222-8222-222222222222";
const CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// A project of the platform, and the session that its daemons and its bridge
/// share.
struct Project {
    ca: TestMachineCa,
    session: Arc<Mutex<Messenger>>,
    files: TempDir,
}

/// A machine enrolled in the project, under the peer id that the platform
/// gave it.
struct Peer {
    id: &'static str,
    files: MachineFiles,
}

/// One boot of the daemon of a peer.
struct Daemon {
    boot: tokio::task::JoinHandle<core_node::Result<()>>,
    _data_dir: TempDir,
}

impl Daemon {
    async fn stop(self) {
        self.boot.abort();
        let ended = self.boot.await;
        assert!(ended.is_err_and(|error| error.is_cancelled()));
    }
}

impl Project {
    async fn new() -> Self {
        Self {
            ca: TestMachineCa::root("CA of the project"),
            session: create_mock_messenger().await,
            files: tempfile::tempdir().expect("a directory for the certificates"),
        }
    }

    /// Enrolls the peer `id`, whose certificate comes from its own issuer
    /// under the CA of the project.
    fn enroll(&self, id: &'static str) -> Peer {
        let directory = self.files.path().join(id);
        std::fs::create_dir(&directory).expect("a directory for the peer");
        let files = self
            .ca
            .issuer(&format!("issuer of {id}"))
            .write_machine(&directory, DISPLAY_NAME);
        Peer { id, files }
    }

    /// Boots the daemon of `peer` as the core node `core_node`.
    async fn boot(&self, peer: &Peer, core_node: &str) -> Daemon {
        let files = &peer.files;
        let machine = MachineCertificate::new(
            MachineIdentity::read(&[&files.certificate], &files.private_key)
                .expect("the certificate of the peer reads"),
            trust_of(files),
        );
        let data_dir = new_test_data_dir();
        let daemon = CoreNode::new(CoreNodeConfig {
            messenger: Arc::clone(&self.session),
            node_name: Some(core_node.to_owned()),
            arguments: default_node_arguments(),
            host_addresses: Some(core_node::test_host_addresses()),
            root_dir: std::env::current_dir().expect("the current directory"),
            peppy_dirs: PeppyDirs::new(data_dir.path()),
            peppy_config: PeppyConfig::default(),
            namespace: config::namespace::Namespace::local(),
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            log_exporter: log_export::LogExporter::disabled(),
            machine_certificate: Some(machine),
            held_launch_values: LaunchValues::default(),
        })
        .expect("reserve the daemon's write epoch");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let boot = tokio::spawn(async move { daemon.start_with_ready(Some(ready_tx)).await });
        ready_rx.await.expect("the daemon starts");
        Daemon {
            boot,
            _data_dir: data_dir,
        }
    }

    /// The bridge, which knows the certificate request of each of `peers`.
    fn bridge(&self, peers: &[&Peer]) -> Bridge {
        let directory = self.files.path().join("bridge");
        std::fs::create_dir(&directory).expect("a directory for the bridge");
        let files = self
            .ca
            .issuer("workload issuer")
            .write_machine(&directory, "mesh-bridge.project");
        let boot_key = ClientKey::generate();
        let credential = MachineIdentity::read(&[&files.certificate], &files.private_key)
            .expect("the certificate of the bridge reads")
            .boot_credential(
                config::namespace::LOCAL_NAMESPACE,
                BRIDGE,
                "bridge_boot",
                &boot_key.public_key(),
            );
        let key = ClientKey::generate();
        let proof = credential.client_proof(BRIDGE_INSTANCE, &key.public_key(), &boot_key);
        let peers = peers.iter().map(|peer| {
            let key = PeerKey::of_certificate_request(&peer.files.certificate_request_pem())
                .expect("the request of the peer reads");
            (peer.id.to_owned(), key)
        });
        Bridge {
            messenger: MessengerHandle::from_shared(Arc::clone(&self.session))
                .signing_calls_with(ClientCredential::new(key, Some(proof)).into_signer()),
            trust: trust_of(&files),
            peers: EnrolledPeers::new(peers),
        }
    }
}

/// The trust in the CA of the project, as the machine of `files` reads it.
fn trust_of(files: &MachineFiles) -> MachineTrust {
    MachineTrust::read(&files.trust_anchor, CaKind::Platform).expect("the CA reads")
}

struct Bridge {
    messenger: MessengerHandle,
    trust: MachineTrust,
    peers: EnrolledPeers,
}

impl Bridge {
    async fn live_daemons(&self) -> Vec<CoreNodePresence> {
        CoreNodePresenceMessenger::list_live(
            &self.messenger,
            None,
            CoreNodePresenceMessenger::LIST_TIMEOUT,
        )
        .await
        .expect("the presence of the daemons reads")
    }

    /// The response of `daemon` to `request`, and the daemon that its evidence
    /// proves.
    async fn read<R: ServiceRequest>(
        &self,
        daemon: &CoreNodePresence,
        request: &R,
    ) -> (R::Response, VerifiedDaemon) {
        let (response, evidence) = transport::poll_with_evidence(
            request,
            &self.messenger,
            BRIDGE,
            BRIDGE_INSTANCE,
            &ProducerRef::new(&daemon.core_node, &daemon.instance_id),
            CALL_TIMEOUT,
        )
        .await
        .expect("the daemon answers");
        let verified = self
            .peers
            .identify(&self.trust, evidence.as_ref(), SystemTime::now())
            .expect("the evidence proves an enrolled peer");
        (response, verified)
    }

    /// The live daemons, each as its own responses prove it. The stack and the
    /// topics that a daemon gives are of the daemon that the evidence proves.
    async fn identified_daemons(&self) -> BTreeSet<(String, String, String)> {
        let mut identified = BTreeSet::new();
        for daemon in self.live_daemons().await {
            let expected = (daemon.core_node.clone(), daemon.instance_id.clone());
            let (stack, stack_from) = self.read(&daemon, &StackListRequest::new()).await;
            assert_eq!((stack.core_node, stack.instance_id), expected);
            let (topics, topics_from) = self.read(&daemon, &StackTopicsRequest::new()).await;
            assert_eq!((topics.core_node, topics.instance_id), expected);
            assert_eq!(stack_from, topics_from);
            identified.insert((
                stack_from.peer_id,
                stack_from.core_node,
                stack_from.instance_id,
            ));
        }
        identified
    }
}

/// The peer and the core node of each of `daemons`.
fn peers_and_names(daemons: &BTreeSet<(String, String, String)>) -> Vec<(&str, &str)> {
    daemons
        .iter()
        .map(|(peer, core_node, _)| (peer.as_str(), core_node.as_str()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bridge_joins_the_responses_of_each_daemon_to_its_peer() {
    let project = Project::new().await;
    let (arm, desk) = (project.enroll(ARM), project.enroll(DESK));
    let _arm_daemon = project.boot(&arm, "calm-heron").await;
    let _desk_daemon = project.boot(&desk, "brave-otter").await;

    let identified = project.bridge(&[&arm, &desk]).identified_daemons().await;
    assert_eq!(
        peers_and_names(&identified),
        [(ARM, "calm-heron"), (DESK, "brave-otter")],
        "both peers have one display name and one host name"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_starts_again_is_a_new_boot_of_the_same_peer() {
    let project = Project::new().await;
    let arm = project.enroll(ARM);
    let bridge = project.bridge(&[&arm]);
    let first = project.boot(&arm, "calm-heron").await;
    let first_boot = bridge.identified_daemons().await;
    first.stop().await;

    let _second = project.boot(&arm, "calm-heron").await;
    let second_boot = bridge.identified_daemons().await;
    assert_eq!(peers_and_names(&first_boot), [(ARM, "calm-heron")]);
    assert_eq!(peers_and_names(&second_boot), [(ARM, "calm-heron")]);
    assert!(
        first_boot.is_disjoint(&second_boot),
        "the two boots have two instance ids"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_takes_the_name_or_the_id_of_another_peer_stays_its_own_peer() {
    let project = Project::new().await;
    let (arm, desk) = (project.enroll(ARM), project.enroll(DESK));
    let bridge = project.bridge(&[&arm, &desk]);
    project.boot(&arm, "calm-heron").await.stop().await;

    for taken in ["calm-heron", ARM] {
        let daemon = project.boot(&desk, taken).await;
        let identified = bridge.identified_daemons().await;
        assert_eq!(peers_and_names(&identified), [(DESK, taken)]);
        daemon.stop().await;
    }
}
