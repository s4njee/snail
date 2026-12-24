//! Servers whose certificate the system does not trust: Proton Bridge on the loopback address, a
//! company or home server with its own certificate. Exactly one certificate is trusted, for one
//! server, and the TLS handshake must still prove its private key. There is no way to accept any
//! certificate: the user sees the fingerprint of the one presented and trusts that one or none.
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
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

/// Where Proton Bridge listens.
pub const HOST: &str = "127.0.0.1";

/// The certificate a server presented to a connection that was never going to be used.
pub type Presented = Arc<Mutex<Option<CertificateDer<'static>>>>;

/// How a connection decides that it reached the right server.
#[derive(Clone, Default)]
pub enum Trust {
    /// The authorities the system trusts.
    #[default]
    System,
    /// This certificate and no other.
    Pinned(CertificateDer<'static>),
    /// None: note the certificate and end the handshake, before anything is signed in.
    Inspect(Presented),
}

/// A certificate the user chose to trust for one server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedCertificate {
    pub host: String,
    pub port: u16,
    /// Base64 of the DER bytes.
    pub certificate: String,
}

impl TrustedCertificate {
    pub fn new(host: &str, port: u16, certificate: &CertificateDer<'_>) -> Self {
        use base64::Engine as _;
        Self {
            host: host.to_ascii_lowercase(),
            port,
            certificate: base64::engine::general_purpose::STANDARD.encode(certificate),
        }
    }

    pub fn der(&self) -> Result<CertificateDer<'static>> {
        use base64::Engine as _;
        Ok(CertificateDer::from(
            base64::engine::general_purpose::STANDARD
                .decode(&self.certificate)
                .context("The saved server certificate could not be read.")?,
        ))
    }

    pub fn fingerprint(&self) -> String {
        self.der().map(|der| fingerprint(&der)).unwrap_or_default()
    }

    fn is_for(&self, host: &str, port: u16) -> bool {
        self.port == port && self.host.eq_ignore_ascii_case(host)
    }
}

/// The certificate trusted for a server, if any.
pub fn trusted<'a>(
    list: &'a [TrustedCertificate],
    host: &str,
    port: u16,
) -> Option<&'a TrustedCertificate> {
    list.iter().find(|entry| entry.is_for(host, port))
}

/// Trust a certificate for its server, in place of any earlier one.
pub fn trust(list: &mut Vec<TrustedCertificate>, certificate: TrustedCertificate) {
    list.retain(|entry| !entry.is_for(&certificate.host, certificate.port));
    list.push(certificate);
}

/// A server presented a certificate that neither the system nor the user has trusted. Nothing was
/// sent to it. The user may trust exactly this certificate and try again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UntrustedCertificate {
    pub certificate: TrustedCertificate,
    /// The user trusted another certificate for this server before.
    pub changed: bool,
}

impl std::fmt::Display for UntrustedCertificate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let host = &self.certificate.host;
        if self.changed {
            write!(
                formatter,
                "The certificate of {host} is not the one you trusted before."
            )
        } else {
            write!(
                formatter,
                "This computer does not trust the certificate of {host}."
            )
        }
    }
}

impl std::error::Error for UntrustedCertificate {}

/// SHA-256 as `AB:CD:…`, the form servers and other clients print.
pub fn fingerprint(certificate: &CertificateDer<'_>) -> String {
    Sha256::digest(certificate)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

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

/// TLS settings that accept only `trust` for `host`. Not for [`Trust::System`], which each protocol
/// sets up its own way.
pub fn client_config(host: &str, trust: &Trust) -> Result<rustls::ClientConfig> {
    let expected = match trust {
        Trust::System => anyhow::bail!("no certificate to pin"),
        Trust::Pinned(certificate) => Expected::Exactly(certificate.clone()),
        Trust::Inspect(presented) => Expected::Nothing(presented.clone()),
    };
    let provider = rustls::crypto::ring::default_provider();
    let verifier = Verifier {
        host: server_name(host)?,
        expected,
        algorithms: provider.signature_verification_algorithms,
    };
    Ok(
        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .context("Set up TLS")?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth(),
    )
}

pub fn connector(host: &str, trust: &Trust) -> Result<TlsConnector> {
    Ok(TlsConnector::from(Arc::new(client_config(host, trust)?)))
}

pub fn server_name(host: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(host.trim_matches(['[', ']']).to_string())
        .context("That is not a server name.")
}

/// The certificate a TLS server presents. The handshake is ended there.
pub fn presented_by(
    host: &str,
    port: u16,
    timeout: std::time::Duration,
) -> Option<CertificateDer<'static>> {
    let presented = Presented::default();
    let connector = connector(host, &Trust::Inspect(presented.clone())).ok()?;
    let name = server_name(host).ok()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?
        .block_on(async {
            let _ = tokio::time::timeout(timeout, async {
                let host = host.trim_matches(['[', ']']);
                let tcp = tokio::net::TcpStream::connect((host, port)).await?;
                connector.connect(name, tcp).await
            })
            .await;
        });
    presented.lock().ok()?.take()
}

#[derive(Debug)]
enum Expected {
    Exactly(CertificateDer<'static>),
    Nothing(Presented),
}

#[derive(Debug)]
struct Verifier {
    host: ServerName<'static>,
    expected: Expected,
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
        match &self.expected {
            Expected::Exactly(certificate) if *name == self.host && end_entity == certificate => {
                return Ok(ServerCertVerified::assertion());
            }
            Expected::Exactly(_) => {}
            Expected::Nothing(presented) => {
                if let Ok(mut presented) = presented.lock() {
                    *presented = Some(end_entity.clone().into_owned());
                }
            }
        }
        Err(Error::InvalidCertificate(
            rustls::CertificateError::ApplicationVerificationFailure,
        ))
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
            host: server_name(HOST).unwrap(),
            expected: Expected::Exactly(cert.clone()),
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
