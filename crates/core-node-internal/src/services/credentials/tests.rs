use super::*;
use crate::services::raw_calls::RawCallGate;
use core_node_api::ServiceId;
use peppy_machine_proof::test_support::TestMachineCa;
use peppy_machine_proof::{CaKind, MachineIdentity, MachineTrust};
use pmi::{CallReceiver, ServiceQueryKind, SignedCall};

const NAMESPACE: &str = "ws-a";
const DESK: &str = "cn-desk";
const ARM: &str = "cn-arm";
const KEY_EXPR: &str = "cn-desk/cn-desk/*/peppy-cli/service/node/cn-desk/core/*/stack_reset";

/// The keys of the daemon of `core_node`, prepared in `root`, with the
/// certificate of its machine from `ca` when one is given.
fn daemon_keys(
    root: &tempfile::TempDir,
    core_node: &str,
    ca: Option<&TestMachineCa>,
) -> Arc<DaemonKeys> {
    let machine = ca.map(|ca| {
        let files = ca.write_machine(root.path(), core_node);
        MachineCertificate::of_operator(&files.certificate, &files.private_key, &files.trust_anchor)
            .unwrap()
    });
    daemon_keys_with(root, core_node, machine)
}

/// The keys of the daemon of `core_node`, prepared in `root`, with the
/// certificate `machine` of its machine.
fn daemon_keys_with(
    root: &tempfile::TempDir,
    core_node: &str,
    machine: Option<MachineCertificate>,
) -> Arc<DaemonKeys> {
    let keys = Arc::new(DaemonKeys::new(
        PeppyDirs::new(root.path()),
        NAMESPACE,
        core_node,
        &format!("{core_node}-boot"),
        machine,
    ));
    keys.prepare().unwrap();
    keys
}

fn empty_stack(root: &tempfile::TempDir) -> Arc<NodeStack> {
    let root_config = config::node::NodeConfigParser::from_content(
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "cn_desk", tag: "v1", description: ["A test node."] },
            interfaces: {},
            execution: { language: "rust", parameters: {}, build_cmd: ["true"], run_cmd: ["true"] },
        }"#,
    )
    .unwrap();
    Arc::new(NodeStack::new(root_config, None, root.path()))
}

/// The check of `keys`, whose clock reads `at`.
fn check_at(keys: &Arc<DaemonKeys>, stack: &Arc<NodeStack>, at: SystemTime) -> DaemonCallCheck {
    DaemonCallCheck::with_clock(Arc::clone(keys), Arc::clone(stack), Arc::new(move || at))
}

/// When the sender signed `proof`.
fn signed_at(proof: &CallProof) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(proof.timestamp_ms())
}

fn call<'a>(
    core_node: &'a str,
    instance_id: &'a str,
    proof: Option<&'a CallProof>,
) -> ReceivedCall<'a> {
    ReceivedCall {
        caller_core_node: core_node,
        caller_instance_id: instance_id,
        signed: SignedCall {
            namespace: NAMESPACE,
            key_expr: KEY_EXPR,
            kind: ServiceQueryKind::UserRequest,
            payload: b"reset",
        },
        proof,
    }
}

/// The proof of the call of [`call`] by `signer`, for `receiver`.
fn prove(signer: &CallSigner, receiver: CallReceiver) -> CallProof {
    signer.prove(&call("", "", None).signed, receiver)
}

/// The signer of the command line of the daemon of `root`, from its key file.
fn command_line_signer(root: &tempfile::TempDir) -> CallSigner {
    ClientCredential::read(&PeppyDirs::new(root.path()).command_line_key_path())
        .unwrap()
        .into_signer()
}

fn refusal_of(result: Result<VerifiedCaller, Failure>) -> String {
    result
        .expect_err("the call is refused")
        .message()
        .to_owned()
}

#[test]
fn the_command_line_and_the_daemon_of_this_machine_prove_themselves() {
    let root = tempfile::tempdir().unwrap();
    let keys = daemon_keys(&root, DESK, None);
    let stack = empty_stack(&root);

    let proof = prove(&command_line_signer(&root), CallReceiver::ThisMachine);
    let caller = check_at(&keys, &stack, signed_at(&proof))
        .verify(&call(DESK, "peppy-cli", Some(&proof)))
        .unwrap();
    assert_eq!(
        caller,
        VerifiedCaller::new(DESK, "peppy-cli", CallerKind::CommandLine)
    );

    let proof = prove(&keys.daemon_signer(), CallReceiver::ThisMachine);
    let caller = check_at(&keys, &stack, signed_at(&proof))
        .verify(&call(DESK, "cn-desk-boot", Some(&proof)))
        .unwrap();
    assert_eq!(caller.kind(), CallerKind::Daemon);
}

#[test]
fn the_key_of_the_command_line_stays_across_boots_and_only_its_user_reads_it() {
    let root = tempfile::tempdir().unwrap();
    daemon_keys(&root, DESK, None);
    let first = command_line_signer(&root).public_key();
    daemon_keys(&root, DESK, None);
    assert_eq!(command_line_signer(&root).public_key(), first);

    use std::os::unix::fs::PermissionsExt as _;
    let dirs = PeppyDirs::new(root.path());
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dirs.credentials_dir()), 0o700);
    assert_eq!(mode(&dirs.instance_keys_dir()), 0o700);
    assert_eq!(mode(&dirs.command_line_key_path()), 0o600);
}

#[test]
fn a_call_with_no_signature_or_under_another_id_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let keys = daemon_keys(&root, DESK, None);
    let stack = empty_stack(&root);
    let check = check_at(&keys, &stack, SystemTime::now());

    let refused = refusal_of(check.verify(&call(DESK, "peppy-cli", None)));
    assert!(refused.contains("carries no signature"), "{refused}");
    assert!(refused.contains("build it again"), "{refused}");

    let stranger = ClientCredential::new(ClientKey::generate(), None).into_signer();
    let proof = prove(&stranger, CallReceiver::ThisMachine);
    let check = check_at(&keys, &stack, signed_at(&proof));
    let refused = refusal_of(check.verify(&call(DESK, "peppy-cli", Some(&proof))));
    assert!(refused.contains("does not verify"), "{refused}");
    let refused = refusal_of(check.verify(&call(DESK, "arm_inst", Some(&proof))));
    assert!(refused.contains("has no key on this daemon"), "{refused}");
}

#[test]
fn an_instance_whose_process_does_not_run_has_no_key() {
    let root = tempfile::tempdir().unwrap();
    let keys = daemon_keys(&root, DESK, None);
    let stack = empty_stack(&root);
    let issued = keys.issue_instance_key("arm_inst").unwrap();
    let signer = ClientCredential::read(&issued.path).unwrap().into_signer();

    let proof = prove(&signer, CallReceiver::ThisMachine);
    let refused = refusal_of(check_at(&keys, &stack, signed_at(&proof)).verify(&call(
        DESK,
        "arm_inst",
        Some(&proof),
    )));
    assert!(refused.contains("has no key on this daemon"), "{refused}");
}

#[test]
fn each_start_of_an_instance_writes_a_key_file_of_its_own() {
    let root = tempfile::tempdir().unwrap();
    let keys = daemon_keys(&root, DESK, None);
    let first = keys.issue_instance_key("arm_inst").unwrap();
    let second = keys.issue_instance_key("arm_inst").unwrap();
    assert_ne!(first.path, second.path);
    assert_ne!(
        ClientCredential::read(&first.path)
            .unwrap()
            .key()
            .public_key(),
        ClientCredential::read(&second.path)
            .unwrap()
            .key()
            .public_key()
    );

    daemon_keys(&root, DESK, None);
    assert!(
        !first.path.exists() && !second.path.exists(),
        "a boot removes the key files of the instances of an earlier boot"
    );
}

#[test]
fn a_timestamp_outside_the_window_and_a_replayed_call_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let keys = daemon_keys(&root, DESK, None);
    let stack = empty_stack(&root);
    let proof = prove(&command_line_signer(&root), CallReceiver::ThisMachine);

    let skew = TIMESTAMP_WINDOW + Duration::from_millis(1);
    let late = check_at(&keys, &stack, signed_at(&proof) + skew);
    let refused = refusal_of(late.verify(&call(DESK, "peppy-cli", Some(&proof))));
    assert!(refused.contains("outside the window of 30 s"), "{refused}");
    let early = check_at(&keys, &stack, signed_at(&proof) - skew);
    early
        .verify(&call(DESK, "peppy-cli", Some(&proof)))
        .unwrap_err();

    let check = check_at(&keys, &stack, signed_at(&proof) + TIMESTAMP_WINDOW);
    check
        .verify(&call(DESK, "peppy-cli", Some(&proof)))
        .expect("at the edge of the window");
    let refused = refusal_of(check.verify(&call(DESK, "peppy-cli", Some(&proof))));
    assert!(refused.contains("a replayed call"), "{refused}");
}

#[test]
fn the_nonces_of_the_calls_that_left_the_window_are_dropped() {
    let mut window = NonceWindow::default();
    let key = ClientKey::generate().public_key();
    let window_ms = config::duration::saturating_millis(TIMESTAMP_WINDOW);
    assert!(window.take(key, [1; NONCE_LEN], 1_000, 1_000, window_ms));
    assert!(!window.take(key, [1; NONCE_LEN], 1_000, 2_000, window_ms));
    assert!(window.take(key, [2; NONCE_LEN], 40_000, 40_000, window_ms));
    assert_eq!(window.taken.len(), 1, "the first call left the window");
}

#[test]
fn a_call_of_another_machine_proves_its_key_with_the_certificate_of_its_machine() {
    let ca = TestMachineCa::root("operator CA");
    let desk_root = tempfile::tempdir().unwrap();
    let arm_root = tempfile::tempdir().unwrap();
    let desk = daemon_keys(&desk_root, DESK, Some(&ca));
    let arm = daemon_keys(&arm_root, ARM, Some(&ca));
    let stack = empty_stack(&desk_root);

    let proof = prove(&command_line_signer(&arm_root), CallReceiver::OtherMachine);
    let caller = check_at(&desk, &stack, signed_at(&proof))
        .verify(&call(ARM, "peppy-cli", Some(&proof)))
        .unwrap();
    assert_eq!(
        caller,
        VerifiedCaller::new(ARM, "peppy-cli", CallerKind::CommandLine)
    );

    let proof = prove(&arm.daemon_signer(), CallReceiver::OtherMachine);
    let caller = check_at(&desk, &stack, signed_at(&proof))
        .verify(&call(ARM, "cn-arm-boot", Some(&proof)))
        .unwrap();
    assert_eq!(caller.kind(), CallerKind::Daemon);

    let issued = arm.issue_instance_key("arm_inst").unwrap();
    let signer = ClientCredential::read(&issued.path).unwrap().into_signer();
    let proof = prove(&signer, CallReceiver::OtherMachine);
    let caller = check_at(&desk, &stack, signed_at(&proof))
        .verify(&call(ARM, "arm_inst", Some(&proof)))
        .unwrap();
    assert_eq!(caller.kind(), CallerKind::Instance);

    let refused = refusal_of(check_at(&desk, &stack, signed_at(&proof)).verify(&call(
        ARM,
        "planner_inst",
        Some(&proof),
    )));
    assert!(
        refused.contains("endorses no key for `planner_inst`"),
        "{refused}"
    );
}

#[test]
fn a_call_of_another_machine_without_a_proof_or_a_ca_or_from_another_ca_is_refused() {
    let ours = TestMachineCa::root("our CA");
    let theirs = TestMachineCa::root("their CA");
    let desk_root = tempfile::tempdir().unwrap();
    let arm_root = tempfile::tempdir().unwrap();
    let stranger_root = tempfile::tempdir().unwrap();
    let plain_root = tempfile::tempdir().unwrap();
    let desk = daemon_keys(&desk_root, DESK, Some(&ours));
    daemon_keys(&arm_root, ARM, Some(&theirs));
    daemon_keys(&stranger_root, ARM, None);
    let plain = daemon_keys(&plain_root, DESK, None);
    let stack = empty_stack(&desk_root);

    let proof = prove(&command_line_signer(&arm_root), CallReceiver::OtherMachine);
    let refused = refusal_of(check_at(&desk, &stack, signed_at(&proof)).verify(&call(
        ARM,
        "peppy-cli",
        Some(&proof),
    )));
    assert!(
        refused.contains("does not chain to the CA of this daemon"),
        "{refused}"
    );
    let refused = refusal_of(check_at(&plain, &stack, signed_at(&proof)).verify(&call(
        ARM,
        "peppy-cli",
        Some(&proof),
    )));
    assert!(refused.contains("has no machine certificate"), "{refused}");

    let proof = prove(
        &command_line_signer(&stranger_root),
        CallReceiver::OtherMachine,
    );
    let refused = refusal_of(check_at(&desk, &stack, signed_at(&proof)).verify(&call(
        ARM,
        "peppy-cli",
        Some(&proof),
    )));
    assert!(refused.contains("carries no machine proof"), "{refused}");
}

#[test]
fn a_machine_cannot_give_the_core_node_name_of_another_machine() {
    let ca = TestMachineCa::root("operator CA");
    let desk_root = tempfile::tempdir().unwrap();
    let arm_root = tempfile::tempdir().unwrap();
    let desk = daemon_keys(&desk_root, DESK, Some(&ca));
    daemon_keys(&arm_root, ARM, Some(&ca));
    let stack = empty_stack(&desk_root);

    let proof = prove(&command_line_signer(&arm_root), CallReceiver::OtherMachine);
    let refused = refusal_of(check_at(&desk, &stack, signed_at(&proof)).verify(&call(
        "cn-gripper",
        "peppy-cli",
        Some(&proof),
    )));
    assert!(
        refused.contains("names the core node `cn-arm`"),
        "{refused}"
    );
}

const BRIDGE: &str = "project_bridge";
const BRIDGE_INSTANCE: &str = "bridge_inst";

/// The keys of the daemon of [`ARM`], a machine enrolled in the project of
/// the CA `project`.
fn enrolled_daemon_keys(root: &tempfile::TempDir, project: &TestMachineCa) -> Arc<DaemonKeys> {
    let files = project
        .issuer("issuer of the peer")
        .write_machine(root.path(), "my-robot");
    let machine = MachineCertificate::new(
        MachineIdentity::read(&[&files.certificate], &files.private_key).unwrap(),
        MachineTrust::read(&files.trust_anchor, CaKind::Platform).unwrap(),
    );
    daemon_keys_with(root, ARM, Some(machine))
}

/// The key of the bridge of the project of the CA `project`, and its proof
/// for `namespace`: the bridge runs no daemon, and signs with a leaf of the
/// workload issuer of its project.
fn bridge_key(project: &TestMachineCa, namespace: &str) -> (ClientKey, bytes::Bytes) {
    let directory = tempfile::tempdir().unwrap();
    let files = project
        .issuer("workload issuer")
        .write_machine(directory.path(), "mesh-bridge.project");
    let identity = MachineIdentity::read(&[&files.certificate], &files.private_key).unwrap();
    let boot_key = ClientKey::generate();
    let credential =
        identity.boot_credential(namespace, BRIDGE, "bridge_boot", &boot_key.public_key());
    let key = ClientKey::generate();
    let proof = credential.client_proof(BRIDGE_INSTANCE, &key.public_key(), &boot_key);
    (key, proof)
}

/// What the check of `robot` says of the call of each service that a bridge
/// reads a robot with, signed with `key` and carrying `machine_proof`.
fn verify_the_reads_of_the_bridge(
    robot: &Arc<DaemonKeys>,
    stack: &Arc<NodeStack>,
    (key, machine_proof): (ClientKey, bytes::Bytes),
) -> [Result<VerifiedCaller, Failure>; 2] {
    let signer = ClientCredential::new(key, Some(machine_proof)).into_signer();
    [ServiceId::StackList, ServiceId::StackTopics].map(|service| {
        let key_expr = format!(
            "{ARM}/{BRIDGE}/*/{BRIDGE_INSTANCE}/service/node/{ARM}/core/*/{}",
            service.name()
        );
        let signed = SignedCall {
            namespace: NAMESPACE,
            key_expr: &key_expr,
            kind: ServiceQueryKind::UserRequest,
            payload: b"",
        };
        let proof = signer.prove(&signed, CallReceiver::OtherMachine);
        check_at(robot, stack, signed_at(&proof)).verify(&ReceivedCall {
            caller_core_node: BRIDGE,
            caller_instance_id: BRIDGE_INSTANCE,
            signed,
            proof: Some(&proof),
        })
    })
}

#[test]
fn the_bridge_of_a_project_reads_the_robots_of_its_project_and_controls_none() {
    let project = TestMachineCa::root("project CA");
    let root = tempfile::tempdir().unwrap();
    let robot = enrolled_daemon_keys(&root, &project);
    let stack = empty_stack(&root);

    let bridge = bridge_key(&project, NAMESPACE);
    for verified in verify_the_reads_of_the_bridge(&robot, &stack, bridge) {
        let caller = verified.unwrap();
        assert_eq!(
            caller,
            VerifiedCaller::new(BRIDGE, BRIDGE_INSTANCE, CallerKind::Instance)
        );
        RawCallGate::new()
            .refusal(ServiceId::StackReset.name(), Some(&caller))
            .expect("the bridge may not change the stack");
    }
}

#[test]
fn a_bridge_of_another_project_or_namespace_or_with_a_tampered_proof_is_refused() {
    let project = TestMachineCa::root("project CA");
    let root = tempfile::tempdir().unwrap();
    let robot = enrolled_daemon_keys(&root, &project);
    let stack = empty_stack(&root);
    let refused = |bridge, reason: &str| {
        for verified in verify_the_reads_of_the_bridge(&robot, &stack, bridge) {
            let message = refusal_of(verified);
            assert!(message.contains(reason), "{message}");
        }
    };

    let other_project = TestMachineCa::root("CA of another project");
    refused(
        bridge_key(&other_project, NAMESPACE),
        "does not chain to the CA of this daemon",
    );
    refused(
        bridge_key(&project, "ws-b"),
        "names the namespace `ws-b`, but the call gives `ws-a`",
    );

    let tampered = |part: &str, field: &str, value: String| {
        let (key, proof) = bridge_key(&project, NAMESPACE);
        let mut proof: serde_json::Value = serde_json::from_slice(&proof).unwrap();
        proof[part][field] = value.into();
        (key, serde_json::to_vec(&proof).unwrap().into())
    };
    let another_key = || ClientKey::generate().public_key().to_string();
    refused(
        tampered("boot", "public_key", another_key()),
        "the boot statement does not verify",
    );
    refused(
        tampered("boot", "instance_id", "another_boot".to_owned()),
        "the boot statement does not verify",
    );
    refused(
        tampered("endorsement", "public_key", another_key()),
        "the endorsement does not verify",
    );
}
