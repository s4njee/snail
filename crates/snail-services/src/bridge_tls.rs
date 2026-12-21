//! Proton Bridge uses a private certificate. Trust exactly the certificate exported by Bridge,
//! only on the numeric loopback socket; the TLS handshake must still prove its private key.
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        self, DigitallySignedStruct, Error, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature},
        pki_types::{
            CertificateDer, ServerName, UnixTime,
            pem::{PemObject, SectionKind},
        },
    },
};

pub const HOST: &str = "127.0.0.1";

pub fn certificate(pem: &str) -> Result<CertificateDer<'static>> {
    ensure!(
        pem.len() <= 32 * 1024,
        "The Bridge certificate is too large."
    );
    let mut sections = <(SectionKind, Vec<u8>)>::pem_slice_iter(pem.as_bytes());
    match sections.next().transpose()? {
        Some((SectionKind::Certificate, cert)) if sections.next().transpose()?.is_none() => {
            Ok(CertificateDer::from(cert))
        }
        _ => anyhow::bail!("Export a single public TLS certificate from Proton Mail Bridge."),
    }
}

pub fn connector(cert: CertificateDer<'static>) -> Result<TlsConnector> {
    let provider = rustls::crypto::ring::default_provider();
    let verifier = Verifier {
        cert,
        algorithms: provider.signature_verification_algorithms,
    };
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .context("Set up Bridge TLS")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

#[derive(Debug)]
struct Verifier {
    cert: CertificateDer<'static>,
    algorithms: WebPkiSupportedAlgorithms,
}
impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, Error> {
        if name == &ServerName::try_from(HOST).expect("numeric loopback")
            && end_entity == &self.cert
        {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(msg, cert, sig, &self.algorithms)
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(msg, cert, sig, &self.algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pin_only_accepts_the_imported_certificate_on_loopback() {
        let cert = CertificateDer::from(vec![1, 2, 3]);
        let verifier = Verifier {
            cert: cert.clone(),
            algorithms: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        };
        let now = UnixTime::since_unix_epoch(std::time::Duration::ZERO);
        let name = ServerName::try_from(HOST).unwrap();
        assert!(
            verifier
                .verify_server_cert(&cert, &[], &name, &[], now)
                .is_ok()
        );
        assert!(
            verifier
                .verify_server_cert(&CertificateDer::from(vec![3]), &[], &name, &[], now)
                .is_err()
        );
        assert!(
            verifier
                .verify_server_cert(
                    &cert,
                    &[],
                    &ServerName::try_from("example.test").unwrap(),
                    &[],
                    now
                )
                .is_err()
        );
        assert!(
            certificate("-----BEGIN PRIVATE KEY-----\nAQID\n-----END PRIVATE KEY-----").is_err()
        );
        let pem = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        assert_eq!(certificate(pem).unwrap().as_ref(), &[1, 2, 3]);
        assert!(certificate(&pem.repeat(2)).is_err());
    }
}
