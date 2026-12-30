use super::*;
use crate::test_support::{EXPIRES_AT, ISSUED_AT, TestMachineCa};
use std::assert_matches;
use std::time::Duration;

const NAMESPACE: &str = "ws-a";
const MACHINE: &str = "cn-arm";
const BOOT: &str = "calm-heron-5678";

/// A moment in the validity of the test certificates.
fn during_validity() -> SystemTime {
    SystemTime::UNIX_EPOCH
        + Duration::from_secs(i64::midpoint(ISSUED_AT, EXPIRES_AT).unsigned_abs())
}

fn sender(instance_id: &str) -> ClaimedSender<'_> {
    ClaimedSender {
        namespace: NAMESPACE,
        core_node: MACHINE,
        instance_id,
    }
}

/// The certificate of the machine `common_name` from the operator CA `ca`,
/// written to `directory`.
fn operator_machine(
    ca: &TestMachineCa,
    directory: &tempfile::TempDir,
    common_name: &str,
) -> MachineCertificate {
    let files = ca.write_machine(directory.path(), common_name);
    MachineCertificate::of_operator(&files.certificate, &files.private_key, &files.trust_anchor)
        .unwrap()
}

/// A boot of the machine: its key and its credential.
fn boot(machine: &MachineCertificate) -> (ClientKey, BootCredential) {
    let key = ClientKey::generate();
    let credential =
        machine
            .identity()
            .boot_credential(NAMESPACE, MACHINE, BOOT, &key.public_key());
    (key, credential)
}

#[test]
fn the_proof_of_a_daemon_gives_the_key_of_its_boot() {
    let ca = TestMachineCa::root("operator CA");
    let directory = tempfile::tempdir().unwrap();
    let machine = operator_machine(&ca, &directory, MACHINE);
    let (boot_key, credential) = boot(&machine);

    let proven = machine
        .trust()
        .verify(&credential.daemon_proof(), sender(BOOT), during_validity())
        .unwrap();
    assert_eq!(
        proven,
        ProvenKey {
            key: boot_key.public_key(),
            is_daemon: true
        }
    );
}

#[test]
fn the_proof_of_a_client_gives_the_key_that_the_boot_endorses_for_it_alone() {
    let ca = TestMachineCa::root("operator CA");
    let directory = tempfile::tempdir().unwrap();
    let machine = operator_machine(&ca, &directory, MACHINE);
    let (boot_key, credential) = boot(&machine);
    let client_key = ClientKey::generate().public_key();
    let proof = credential.client_proof("peppy-cli", &client_key, &boot_key);

    let proven = machine
        .trust()
        .verify(&proof, sender("peppy-cli"), during_validity())
        .unwrap();
    assert_eq!(
        proven,
        ProvenKey {
            key: client_key,
            is_daemon: false
        }
    );
    assert_matches!(
        machine
            .trust()
            .verify(&proof, sender("arm_inst"), during_validity()),
        Err(MachineProofError::NoEndorsement(client)) if client == "arm_inst");
}

#[test]
fn a_proof_that_names_another_namespace_or_machine_is_refused() {
    let ca = TestMachineCa::root("operator CA");
    let directory = tempfile::tempdir().unwrap();
    let machine = operator_machine(&ca, &directory, MACHINE);
    let (_, credential) = boot(&machine);
    let proof = credential.daemon_proof();
    let trust = machine.trust();

    let elsewhere = ClaimedSender {
        namespace: "ws-b",
        ..sender(BOOT)
    };
    assert_matches!(
        trust.verify(&proof, elsewhere, during_validity()),
        Err(MachineProofError::NamesAnother {
            field: "the namespace",
            ..
        })
    );
    let other_machine = ClaimedSender {
        core_node: "cn-desk",
        ..sender(BOOT)
    };
    assert_matches!(
        trust.verify(&proof, other_machine, during_validity()),
        Err(MachineProofError::NamesAnother {
            field: "the core node",
            ..
        })
    );
}

#[test]
fn a_certificate_of_another_ca_or_out_of_its_validity_is_refused() {
    let ours = TestMachineCa::root("our CA");
    let theirs = TestMachineCa::root("their CA");
    let our_directory = tempfile::tempdir().unwrap();
    let their_directory = tempfile::tempdir().unwrap();
    let our_machine = operator_machine(&ours, &our_directory, MACHINE);
    let their_machine = operator_machine(&theirs, &their_directory, MACHINE);
    let (_, their_credential) = boot(&their_machine);

    assert_matches!(
        our_machine.trust().verify(
            &their_credential.daemon_proof(),
            sender(BOOT),
            during_validity()
        ),
        Err(MachineProofError::Chain(_))
    );

    let (_, our_credential) = boot(&our_machine);
    let after = SystemTime::UNIX_EPOCH + Duration::from_secs(EXPIRES_AT as u64 + 1);
    assert_matches!(
        our_machine
            .trust()
            .verify(&our_credential.daemon_proof(), sender(BOOT), after),
        Err(MachineProofError::Chain(_))
    );
}

#[test]
fn an_operator_certificate_names_the_core_node_of_its_machine() {
    let ca = TestMachineCa::root("operator CA");
    let directory = tempfile::tempdir().unwrap();
    let impostor = operator_machine(&ca, &directory, "cn-desk");
    let (_, credential) = boot(&impostor);

    assert_matches!(
        impostor
            .trust()
            .verify(&credential.daemon_proof(), sender(BOOT), during_validity()),
        Err(MachineProofError::CommonName { named, .. }) if named == "cn-desk");
}

#[test]
fn a_platform_certificate_chains_to_the_project_ca_through_its_issuer() {
    let project = TestMachineCa::root("project CA");
    let issuer = project.issuer("issuer of the peer");
    let directory = tempfile::tempdir().unwrap();
    let (leaf, key) = issuer.leaf_pem("my robot", ISSUED_AT, EXPIRES_AT);
    let write = |name: &str, content: &str| {
        let path = directory.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    };
    let leaf = write("peer.crt", &leaf);
    let chain = write("chain.crt", &issuer.chain_pem());
    let key = write("peer.key", &key);
    let ca = write("ca.crt", &project.trust_anchor_pem());
    let trust = MachineTrust::read(&ca, CaKind::Platform).unwrap();

    let whole = MachineIdentity::read(&[&leaf, &chain], &key).unwrap();
    let boot_key = ClientKey::generate().public_key();
    let credential = whole.boot_credential(NAMESPACE, MACHINE, BOOT, &boot_key);
    let proven = trust
        .verify(&credential.daemon_proof(), sender(BOOT), during_validity())
        .unwrap();
    assert_eq!(
        proven.key, boot_key,
        "the label of the leaf names no core node"
    );

    let leaf_alone = MachineIdentity::read(&[&leaf], &key).unwrap();
    let credential = leaf_alone.boot_credential(NAMESPACE, MACHINE, BOOT, &boot_key);
    assert_matches!(
        trust.verify(&credential.daemon_proof(), sender(BOOT), during_validity()),
        Err(MachineProofError::Chain(_))
    );
}

#[test]
fn a_tampered_statement_or_endorsement_is_refused() {
    let ca = TestMachineCa::root("operator CA");
    let directory = tempfile::tempdir().unwrap();
    let machine = operator_machine(&ca, &directory, MACHINE);
    let (boot_key, credential) = boot(&machine);
    let trust = machine.trust();

    let mut statement = MachineProof::decode(&credential.daemon_proof()).unwrap();
    statement.boot.public_key = ClientKey::generate().public_key();
    assert_matches!(
        trust.verify(&statement.encode(), sender(BOOT), during_validity()),
        Err(MachineProofError::BootStatement)
    );

    let client_key = ClientKey::generate().public_key();
    let mut endorsed =
        MachineProof::decode(&credential.client_proof("arm_inst", &client_key, &boot_key)).unwrap();
    endorsed
        .endorsement
        .as_mut()
        .expect("a client proof holds an endorsement")
        .public_key = ClientKey::generate().public_key();
    assert_matches!(
        trust.verify(&endorsed.encode(), sender("arm_inst"), during_validity()),
        Err(MachineProofError::Endorsement)
    );

    assert_matches!(
        trust.verify(b"not json", sender(BOOT), during_validity()),
        Err(MachineProofError::Decode(_))
    );
}

#[test]
fn a_key_that_is_not_a_supported_pkcs8_key_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("machine.key");
    std::fs::write(
        &path,
        "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    assert_matches!(
        MachineKey::read(&path).err(),
        Some(MachineProofError::UnsupportedKey)
    );
}

#[test]
fn a_proof_holds_public_material_alone() {
    let ca = TestMachineCa::root("operator CA");
    let directory = tempfile::tempdir().unwrap();
    let machine = operator_machine(&ca, &directory, MACHINE);
    let (boot_key, credential) = boot(&machine);
    let client_key = ClientKey::generate().public_key();

    let proof: serde_json::Value =
        serde_json::from_slice(&credential.client_proof("arm_inst", &client_key, &boot_key))
            .unwrap();
    let certificates: Vec<String> = machine
        .identity()
        .chain
        .iter()
        .map(|certificate| BASE64.encode(certificate))
        .collect();
    assert_eq!(
        proof,
        serde_json::json!({
            "boot": {
                "namespace": NAMESPACE,
                "core_node": MACHINE,
                "instance_id": BOOT,
                "public_key": BASE64.encode(boot_key.public_key().as_bytes()),
                "algorithm": "ecdsa_p256_sha256",
                "signature": proof["boot"]["signature"],
                "certificates": certificates,
            },
            "endorsement": {
                "client": "arm_inst",
                "public_key": BASE64.encode(client_key.as_bytes()),
                "signature": proof["endorsement"]["signature"],
            },
        })
    );
}

#[test]
fn the_debug_output_shows_no_key() {
    let ca = TestMachineCa::root("operator CA");
    let directory = tempfile::tempdir().unwrap();
    let machine = operator_machine(&ca, &directory, MACHINE);
    let (_, credential) = boot(&machine);

    assert_eq!(
        format!("{machine:?}"),
        "MachineCertificate { identity: MachineIdentity { chain: 2, .. }, \
         trust: MachineTrust { anchors: 1, kind: Operator } }"
    );
    assert_eq!(
        format!("{credential:?}"),
        "BootCredential { core_node: \"cn-arm\", instance_id: \"calm-heron-5678\", .. }"
    );
}
