//! A throwaway certificate authority, so the Worker↔Hub leg is real TLS.
//!
//! The Hub is served with `axum-server`'s rustls acceptor on a leaf certificate for `localhost`
//! signed by a CA that exists only for the duration of the test. The Worker's `HubLink` is given
//! that CA through `HubLinkConfig::with_custom_ca_cert`, which is the same knob an enterprise
//! TLS-inspecting proxy uses — so "HTTPS with a custom CA" is exercised, not simulated.

/// A minted CA plus the leaf it signed.
pub struct TestCa {
    /// The CA certificate, PEM encoded: the file the Worker trusts.
    pub ca_pem: String,
    /// The `localhost` leaf certificate, PEM encoded.
    pub server_cert_pem: String,
    /// The leaf's private key, PEM encoded.
    pub server_key_pem: String,
}

/// Mint a CA and a `localhost` leaf signed by it.
pub fn mint() -> TestCa {
    let ca_key = rcgen::KeyPair::generate().expect("CA key");
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "panel-e2e root CA");
    let ca_cert = ca_params.self_signed(&ca_key).expect("self-signed CA");

    let leaf_key = rcgen::KeyPair::generate().expect("leaf key");
    let mut leaf_params =
        rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("leaf parameters");
    leaf_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "localhost");
    let issuer = rcgen::Issuer::new(ca_params, ca_key);
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, &issuer)
        .expect("CA-signed leaf");

    TestCa {
        ca_pem: ca_cert.pem(),
        server_cert_pem: leaf_cert.pem(),
        server_key_pem: leaf_key.serialize_pem(),
    }
}
