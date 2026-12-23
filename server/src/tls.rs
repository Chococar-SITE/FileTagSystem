//! TLS for the connections we make (sign-in with GitHub or Google, PostgreSQL).
//!
//! What is sent today can be recorded and read once there are quantum
//! computers, if the key was agreed on with elliptic curves alone. So we agree
//! on it with ML-KEM (FIPS 203) in addition: X25519MLKEM768 (RFC 10024). Data
//! at rest and session tokens only use symmetric keys of 256 bits, which such
//! computers do not break (§7.2).
//!
//! Certificates are still signed with ECDSA or RSA, as no authority issues any
//! other kind yet. That cannot be broken afterwards, only during a connection.

use crate::error::{Error, Result};
use rustls::crypto::{aws_lc_rs, CryptoProvider};
use rustls::pki_types::{pem::PemObject, CertificateDer};
use rustls::{version, ClientConfig, RootCertStore};
use std::sync::Arc;

fn provider() -> CryptoProvider {
    use aws_lc_rs::kx_group;
    CryptoProvider {
        kx_groups: vec![
            kx_group::X25519MLKEM768,
            kx_group::SECP384R1MLKEM1024,
            // For servers without ML-KEM.
            kx_group::X25519,
        ],
        ..aws_lc_rs::default_provider()
    }
}

/// TLS 1.3 only: earlier versions have no post-quantum key exchange.
fn config(roots: RootCertStore) -> Result<ClientConfig> {
    Ok(ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&version::TLS13])
        .map_err(Error::internal)?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// For servers with a certificate from an authority of one's own (PEM).
pub fn private(authority: &[u8]) -> Result<ClientConfig> {
    let invalid = |_| Error::invalid("the CA certificate cannot be read; it must be in PEM format");
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(authority) {
        let cert = cert.map_err(|_| invalid(()))?;
        roots.add(cert).map_err(|_| invalid(()))?;
    }
    if roots.is_empty() {
        return Err(invalid(()));
    }
    config(roots)
}

/// For servers with a certificate from a public authority.
pub fn public() -> Result<ClientConfig> {
    config(RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::crypto::SupportedKxGroup;
    use rustls::{ClientConnection, NamedGroup, ServerConfig, ServerConnection};

    /// Connects to a server with these groups and says which one was used.
    fn negotiated(groups: Vec<&'static dyn SupportedKxGroup>) -> Option<NamedGroup> {
        let made = rcgen::generate_simple_self_signed(["localhost".into()]).unwrap();
        let cert = made.cert.der().clone();
        let key = made.signing_key.serialize_der().try_into().unwrap();
        let theirs = CryptoProvider {
            kx_groups: groups,
            ..aws_lc_rs::default_provider()
        };
        let theirs = ServerConfig::builder_with_provider(Arc::new(theirs))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert).unwrap();
        let ours = Arc::new(config(roots).unwrap());
        let mut c = ClientConnection::new(ours, "localhost".try_into().unwrap()).unwrap();
        let mut s = ServerConnection::new(Arc::new(theirs)).unwrap();
        while c.is_handshaking() || s.is_handshaking() {
            let mut wire = Vec::new();
            c.write_tls(&mut wire).unwrap();
            s.read_tls(&mut &wire[..]).unwrap();
            s.process_new_packets().ok()?;
            wire.clear();
            s.write_tls(&mut wire).unwrap();
            c.read_tls(&mut &wire[..]).unwrap();
            c.process_new_packets().ok()?;
        }
        Some(c.negotiated_key_exchange_group()?.name())
    }

    #[test]
    fn keys_are_agreed_on_with_ml_kem() {
        use super::aws_lc_rs::{kx_group, ALL_KX_GROUPS};
        // Whatever the server likes best.
        let mut all = ALL_KX_GROUPS.to_vec();
        assert_eq!(negotiated(all.clone()), Some(NamedGroup::X25519MLKEM768));
        all.reverse();
        assert_eq!(negotiated(all), Some(NamedGroup::X25519MLKEM768));
        // One that has none is still reached, though not with P-256.
        let old = vec![kx_group::SECP256R1, kx_group::X25519];
        assert_eq!(negotiated(old), Some(NamedGroup::X25519));
        assert_eq!(negotiated(vec![kx_group::SECP256R1]), None);
    }

    #[test]
    fn public_authorities_are_known() {
        assert!(public().is_ok());
    }
}
