//! A CA for the tests of this crate and of the crates that sign or check a
//! machine proof.

/// The validity of the certificates of a [`TestMachineCa`], unix seconds.
pub const ISSUED_AT: i64 = 1_700_000_000;
/// See [`ISSUED_AT`].
pub const EXPIRES_AT: i64 = 2_000_000_000;

/// A CA that mints the machine certificates of a test federation: the CA of
/// an operator, or the CA of a project of the platform with an issuer under
/// it.
#[derive(Debug)]
pub struct TestMachineCa {
    issuer: rcgen::CertifiedIssuer<'static, rcgen::KeyPair>,
    /// The certificates above `issuer`, nearest first: empty for a root.
    above: Vec<String>,
}

/// The files of a machine certificate: the leaf then the certificates above
/// it, its private key, and the CA that the machines of the federation trust.
#[derive(Debug, Clone)]
pub struct MachineFiles {
    pub certificate: std::path::PathBuf,
    pub private_key: std::path::PathBuf,
    pub trust_anchor: std::path::PathBuf,
}

impl MachineFiles {
    /// The certificate request of the machine, PEM: the public key that every
    /// certificate of the machine holds.
    pub fn certificate_request_pem(&self) -> String {
        rcgen::CertificateParams::new(Vec::<String>::new())
            .expect("no names")
            .serialize_request(&self.key())
            .expect("a certificate request")
            .pem()
            .expect("the request in PEM")
    }

    fn key(&self) -> rcgen::KeyPair {
        let pem = std::fs::read_to_string(&self.private_key).expect("read the machine key");
        rcgen::KeyPair::from_pem(&pem).expect("the machine key parses")
    }
}

impl TestMachineCa {
    /// A root CA named `name`.
    pub fn root(name: &str) -> Self {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a key");
        let issuer = rcgen::CertifiedIssuer::self_signed(ca_params(name), key).expect("a root CA");
        Self {
            issuer,
            above: Vec::new(),
        }
    }

    /// An issuing CA named `name` under this CA, as the platform gives each
    /// peer of a project its own issuer under the CA of the project.
    #[must_use]
    pub fn issuer(&self, name: &str) -> Self {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a key");
        let issuer = rcgen::CertifiedIssuer::signed_by(ca_params(name), key, &self.issuer)
            .expect("an issuing CA");
        let mut above = vec![self.issuer.pem()];
        above.extend(self.above.iter().cloned());
        Self { issuer, above }
    }

    /// The certificate of the root of this CA, PEM: the one that the machines
    /// of the federation trust.
    pub fn trust_anchor_pem(&self) -> String {
        self.above
            .last()
            .cloned()
            .unwrap_or_else(|| self.issuer.pem())
    }

    /// A leaf for client authentication whose common name is `common_name`,
    /// valid from `not_before` to `not_after` (unix seconds), and its key, PEM.
    pub fn leaf_pem(&self, common_name: &str, not_before: i64, not_after: i64) -> (String, String) {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a key");
        let leaf = self.leaf_of_key(&key, common_name, not_before, not_after);
        (leaf, key.serialize_pem())
    }

    fn leaf_of_key(
        &self,
        key: &rcgen::KeyPair,
        common_name: &str,
        not_before: i64,
        not_after: i64,
    ) -> String {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("no names");
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, common_name);
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        params.not_before =
            time::OffsetDateTime::from_unix_timestamp(not_before).expect("a date in range");
        params.not_after =
            time::OffsetDateTime::from_unix_timestamp(not_after).expect("a date in range");
        params.signed_by(key, &self.issuer).expect("a leaf").pem()
    }

    /// The certificates above a leaf of this CA, nearest first, PEM.
    pub fn chain_pem(&self) -> String {
        let mut chain = vec![self.issuer.pem()];
        chain.extend(self.above.iter().cloned());
        chain.concat()
    }

    /// Writes, in `directory`, the machine certificate of `common_name`
    /// (valid from [`ISSUED_AT`] to [`EXPIRES_AT`]) with the chain above it,
    /// its key, and the CA, and gives their paths.
    pub fn write_machine(&self, directory: &std::path::Path, common_name: &str) -> MachineFiles {
        let (leaf, key) = self.leaf_pem(common_name, ISSUED_AT, EXPIRES_AT);
        let files = MachineFiles {
            certificate: directory.join(format!("{common_name}.crt")),
            private_key: directory.join(format!("{common_name}.key")),
            trust_anchor: directory.join("ca.crt"),
        };
        std::fs::write(&files.certificate, format!("{leaf}{}", self.chain_pem()))
            .expect("write the machine certificate");
        std::fs::write(&files.private_key, key).expect("write the machine key");
        std::fs::write(&files.trust_anchor, self.trust_anchor_pem()).expect("write the CA");
        files
    }

    /// Writes a new certificate for the key of `machine`, valid up to
    /// `not_after` (unix seconds), over its certificate, as a renewal does.
    pub fn renew_machine(&self, machine: &MachineFiles, common_name: &str, not_after: i64) {
        let leaf = self.leaf_of_key(&machine.key(), common_name, ISSUED_AT, not_after);
        std::fs::write(&machine.certificate, format!("{leaf}{}", self.chain_pem()))
            .expect("write the renewed certificate");
    }
}

fn ca_params(name: &str) -> rcgen::CertificateParams {
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("no names");
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    params.not_before = time::OffsetDateTime::from_unix_timestamp(ISSUED_AT).expect("a date");
    params.not_after = time::OffsetDateTime::from_unix_timestamp(EXPIRES_AT).expect("a date");
    params
}
