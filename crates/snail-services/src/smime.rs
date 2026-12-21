//! Session-scoped S/MIME. Incoming content is never written to the mail store.
use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};
use openssl::{
    asn1::Asn1Time,
    cms::{CMSOptions, CmsContentInfo},
    hash::MessageDigest,
    nid::Nid,
    pkcs7::{Pkcs7, Pkcs7Flags},
    pkcs12::Pkcs12,
    pkey::{PKey, Private},
    stack::Stack,
    symm::Cipher,
    x509::{
        X509, X509Ref,
        store::{X509Store, X509StoreBuilder},
    },
};
use snail_core::smime_mime::{self, Envelope};

const MAX_MESSAGE: usize = 48 * 1024 * 1024;
const MAX_IDENTITIES: usize = 16;

#[derive(Default)]
pub struct IdentityStore {
    identities: Vec<Identity>,
    peers: Vec<X509>,
}

struct Identity {
    cert: X509,
    key: PKey<Private>,
    chain: Option<Stack<X509>>,
}

#[derive(Debug)]
pub struct Certificate {
    pub addresses: Vec<String>,
    pub fingerprint: String,
    pub identity: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    None,
    Signed,
    UntrustedSigner,
    SenderMismatch,
    BadSignature,
    Encrypted,
    Decrypted,
    DecryptedSigned,
    DecryptedUntrusted,
    DecryptedMismatch,
    DecryptedBadSignature,
    Unsupported,
}

impl Status {
    pub fn label(&self) -> Option<&'static str> {
        Some(match self {
            Self::None => return None,
            Self::Signed => "S/MIME signature valid for the From address",
            Self::UntrustedSigner => "S/MIME signature intact, but the certificate is not trusted",
            Self::SenderMismatch => "S/MIME signer does not match the From address",
            Self::BadSignature => "Could not validate the S/MIME signature",
            Self::Encrypted => "S/MIME encrypted. Import the matching identity to read it.",
            Self::Decrypted => "S/MIME decrypted on this device",
            Self::DecryptedSigned => "S/MIME decrypted, signature valid for the From address",
            Self::DecryptedUntrusted => "S/MIME decrypted, signing certificate not trusted",
            Self::DecryptedMismatch => {
                "S/MIME decrypted, but the signer does not match the From address"
            }
            Self::DecryptedBadSignature => {
                "S/MIME decrypted, but the signature could not be validated"
            }
            Self::Unsupported => "This S/MIME format could not be read",
        })
    }
}

pub struct Reading {
    pub status: Status,
    pub content: Option<Vec<u8>>,
}

impl IdentityStore {
    pub fn import_file(
        &mut self,
        path: &std::path::Path,
        password: Option<String>,
    ) -> Result<Certificate> {
        use std::io::Read as _;
        let limit = if password.is_some() {
            2 * 1024 * 1024
        } else {
            512 * 1024
        };
        let file = std::fs::File::open(path)?;
        ensure!(
            file.metadata()?.is_file(),
            "Choose a regular certificate file."
        );
        let mut bytes = zeroize::Zeroizing::new(Vec::new());
        file.take(limit + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= limit,
            "This certificate file is too large."
        );
        if let Some(password) = password {
            let password = zeroize::Zeroizing::new(password);
            self.import_identity(&bytes, &password)
        } else {
            self.import_peer(&bytes)
        }
    }

    pub fn import_identity(&mut self, data: &[u8], password: &str) -> Result<Certificate> {
        ensure!(
            data.len() <= 2 * 1024 * 1024 && !password.contains('\0'),
            "Choose a PKCS#12 file under 2 MB and a valid password."
        );
        let parsed = Pkcs12::from_der(data)?
            .parse2(password)
            .context("Could not open the PKCS#12 identity.")?;
        let cert = parsed
            .cert
            .context("The identity contains no certificate.")?;
        let key = parsed
            .pkey
            .context("The identity contains no private key.")?;
        ensure!(
            cert.public_key()?.public_eq(&key),
            "The certificate and private key do not match."
        );
        let summary = describe(&cert, true)?;
        ensure!(
            !summary.addresses.is_empty(),
            "The certificate has no email address."
        );
        let old = self.identities.iter().position(|old| old.cert == cert);
        ensure!(
            old.is_some() || self.identities.len() < MAX_IDENTITIES,
            "Remove an existing identity before importing another."
        );
        let identity = Identity {
            cert,
            key,
            chain: parsed.ca,
        };
        if let Some(index) = old {
            self.identities[index] = identity;
        } else {
            self.identities.push(identity);
        }
        Ok(summary)
    }

    pub fn import_peer(&mut self, data: &[u8]) -> Result<Certificate> {
        ensure!(
            data.len() <= 512 * 1024,
            "Choose an X.509 certificate under 512 KB."
        );
        ensure!(
            !data
                .windows(b"PRIVATE KEY".len())
                .any(|window| window == b"PRIVATE KEY"),
            "Import a public certificate here, not a private key."
        );
        let cert = X509::from_pem(data)
            .or_else(|_| X509::from_der(data))
            .context("Choose a PEM or DER X.509 certificate.")?;
        let summary = describe(&cert, false)?;
        ensure!(
            !summary.addresses.is_empty(),
            "The certificate has no email address."
        );
        if !self.peers.iter().any(|old| old == &cert) {
            ensure!(
                self.peers.len() < 256,
                "Remove an existing certificate before importing another."
            );
            self.peers.push(cert);
        }
        Ok(summary)
    }

    pub fn list(&self) -> Vec<Certificate> {
        self.identities
            .iter()
            .filter_map(|key| describe(&key.cert, true).ok())
            .chain(
                self.peers
                    .iter()
                    .filter_map(|key| describe(key, false).ok()),
            )
            .collect()
    }

    pub fn clear(&mut self) {
        self.identities.clear();
        self.peers.clear();
    }

    pub fn read(&self, raw: &[u8]) -> Reading {
        if !smime_mime::is_smime(raw) {
            return Reading {
                status: Status::None,
                content: None,
            };
        }
        self.read_using(raw, system_roots())
    }

    fn read_using(&self, raw: &[u8], roots: Option<&X509Store>) -> Reading {
        if raw.len() > MAX_MESSAGE {
            return Reading {
                status: Status::Unsupported,
                content: None,
            };
        }
        let Some(envelope) = smime_mime::envelope(raw) else {
            return Reading {
                status: Status::None,
                content: None,
            };
        };
        let from = smime_mime::sender(raw);
        inspect(raw, envelope, from.as_deref(), &self.identities, roots)
    }

    pub fn protect(
        &self,
        raw: &[u8],
        from: &str,
        recipients: &[String],
        sign: bool,
        encrypt: bool,
    ) -> Result<Vec<u8>> {
        if !(sign || encrypt) {
            return Ok(raw.to_vec());
        }
        ensure!(
            raw.len() <= MAX_MESSAGE,
            "This message is too large for S/MIME."
        );
        if encrypt {
            let parsed = snail_core::mime::parse_raw(raw)?;
            ensure!(
                parsed.bcc.is_empty(),
                "S/MIME recipient certificates could reveal Bcc recipients. Send each blind copy separately."
            );
        }
        let now = Asn1Time::days_from_now(0)?;
        let identity = self
            .identities
            .iter()
            .filter(|identity| has_address(&identity.cert, from) && current(&identity.cert, &now))
            .max_by(|a, b| {
                a.cert
                    .not_after()
                    .compare(b.cert.not_after())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .context("Import a current S/MIME identity for the sending address.")?;
        let (outer, mut content) = snail_core::pgp_mime::split_rfc822(raw)?;
        if sign {
            let signature = CmsContentInfo::sign(
                Some(&identity.cert),
                Some(&identity.key),
                identity.chain.as_deref(),
                Some(&content),
                CMSOptions::BINARY,
            )?
            .to_der()?;
            content = smime_mime::entity(&signature, true);
        }
        if encrypt {
            let mut certs = Stack::new()?;
            certs.push(identity.cert.clone())?; // Keep the sender's Sent copy readable.
            let mut missing = Vec::new();
            for address in recipients {
                let cert = self
                    .peers
                    .iter()
                    .chain(self.identities.iter().map(|identity| &identity.cert))
                    .filter(|cert| has_address(cert, address) && current(cert, &now))
                    .max_by(|a, b| {
                        a.not_after()
                            .compare(b.not_after())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                match cert {
                    Some(cert) if !certs.iter().any(|prior| prior == cert.as_ref()) => {
                        certs.push(cert.clone())?
                    }
                    Some(_) => {}
                    None => missing.push(address.as_str()),
                }
            }
            ensure!(
                missing.is_empty(),
                "No current S/MIME certificate for {}.",
                missing.join(", ")
            );
            let encrypted = CmsContentInfo::encrypt(
                &certs,
                &content,
                Cipher::aes_256_cbc(),
                CMSOptions::BINARY,
            )?
            .to_der()?;
            content = smime_mime::entity(&encrypted, false);
        }
        Ok(snail_core::pgp_mime::join_rfc822(outer, &content))
    }
}

fn inspect(
    raw: &[u8],
    envelope: Envelope,
    from: Option<&str>,
    keys: &[Identity],
    roots: Option<&X509Store>,
) -> Reading {
    match envelope {
        Envelope::Detached => verify(Pkcs7::from_smime(raw), from, roots),
        Envelope::Opaque { bytes, signed } => {
            let parsed = Pkcs7::from_der(&bytes);
            if signed
                || parsed
                    .as_ref()
                    .ok()
                    .and_then(|data| data.type_())
                    .is_some_and(|kind| kind.nid() == Nid::PKCS7_SIGNED)
            {
                return verify(parsed.map(|data| (data, None)), from, roots);
            }
            let Ok(encrypted) = CmsContentInfo::from_der(&bytes) else {
                return Reading {
                    status: Status::Unsupported,
                    content: None,
                };
            };
            let Some(content) = keys
                .iter()
                .find_map(|key| encrypted.decrypt(&key.key, &key.cert).ok())
            else {
                return Reading {
                    status: Status::Encrypted,
                    content: None,
                };
            };
            if let Some(signed) = smime_mime::envelope(&content) {
                // Only unwrap one encrypted layer and one signature. Never return encrypted or
                // unverified nested bytes as the signed payload.
                let checked = match signed {
                    Envelope::Detached => verify(Pkcs7::from_smime(&content), from, roots),
                    Envelope::Opaque {
                        bytes,
                        signed: true,
                    } => verify(
                        Pkcs7::from_der(&bytes).map(|data| (data, None)),
                        from,
                        roots,
                    ),
                    _ => {
                        return Reading {
                            status: Status::Unsupported,
                            content: None,
                        };
                    }
                };
                let status = match checked.status {
                    Status::Signed => Status::DecryptedSigned,
                    Status::UntrustedSigner => Status::DecryptedUntrusted,
                    Status::SenderMismatch => Status::DecryptedMismatch,
                    _ => Status::DecryptedBadSignature,
                };
                Reading {
                    status,
                    content: checked.content,
                }
            } else {
                Reading {
                    status: Status::Decrypted,
                    content: Some(content),
                }
            }
        }
    }
}

fn verify(
    parsed: Result<(Pkcs7, Option<Vec<u8>>), openssl::error::ErrorStack>,
    from: Option<&str>,
    roots: Option<&X509Store>,
) -> Reading {
    let failure = || Reading {
        status: Status::BadSignature,
        content: None,
    };
    let Ok((signed, detached)) = parsed else {
        return failure();
    };
    if !signed
        .type_()
        .is_some_and(|kind| kind.nid() == Nid::PKCS7_SIGNED)
    {
        return failure();
    }
    let Ok(certs) = Stack::new() else {
        return failure();
    };
    let Ok(empty) = X509StoreBuilder::new().map(X509StoreBuilder::build) else {
        return failure();
    };
    let mut content = Vec::new();
    let valid = signed
        .verify(
            &certs,
            roots.unwrap_or(&empty),
            detached.as_deref(),
            Some(&mut content),
            Pkcs7Flags::BINARY,
        )
        .is_ok();
    if !valid
        && signed
            .verify(
                &certs,
                &empty,
                detached.as_deref(),
                Some(&mut content),
                Pkcs7Flags::BINARY | Pkcs7Flags::NOVERIFY,
            )
            .is_err()
    {
        return failure();
    }
    // NOVERIFY above checks the signature but never grants trust or a positive UI state.
    let signer_matches = signed
        .signers(&certs, Pkcs7Flags::empty())
        .ok()
        .is_some_and(|signers| {
            signers.len() == 1 && from.is_some_and(|from| has_address(&signers[0], from))
        });
    let status = if !signer_matches {
        Status::SenderMismatch
    } else if valid {
        Status::Signed
    } else {
        Status::UntrustedSigner
    };
    Reading {
        status,
        content: Some(content),
    }
}

fn current(cert: &X509Ref, time: &openssl::asn1::Asn1TimeRef) -> bool {
    cert.not_before()
        .compare(time)
        .is_ok_and(|value| !value.is_gt())
        && cert
            .not_after()
            .compare(time)
            .is_ok_and(|value| value.is_gt())
}

fn has_address(cert: &X509Ref, address: &str) -> bool {
    addresses(cert)
        .iter()
        .any(|certified| certified.eq_ignore_ascii_case(address))
}

fn addresses(cert: &X509Ref) -> Vec<String> {
    let alternatives = cert.subject_alt_names();
    let mut values: Vec<String> = alternatives
        .as_ref()
        .into_iter()
        .flat_map(|names| names.iter())
        .filter_map(|name| name.email().map(str::to_string))
        .collect();
    // RFC 5280 permits the legacy subject attribute when there is no emailAddress SAN.
    if values.is_empty() {
        values.extend(
            cert.subject_name()
                .entries_by_nid(Nid::PKCS9_EMAILADDRESS)
                .filter_map(|entry| entry.data().to_string().ok()),
        );
    }
    values.retain(|value| value.contains('@') && !value.contains(char::is_control));
    values.sort();
    values.dedup();
    values
}

fn describe(cert: &X509Ref, identity: bool) -> Result<Certificate> {
    Ok(Certificate {
        addresses: addresses(cert),
        identity,
        fingerprint: cert
            .digest(MessageDigest::sha256())?
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    })
}

fn system_roots() -> Option<&'static X509Store> {
    static ROOTS: LazyLock<Option<X509Store>> = LazyLock::new(|| {
        let mut store = X509StoreBuilder::new().ok()?;
        for der in rustls_native_certs::load_native_certs().certs {
            if let Ok(cert) = X509::from_der(der.as_ref()) {
                let _ = store.add_cert(cert);
            }
        }
        Some(store.build())
    });
    ROOTS.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::{
        asn1::Asn1Integer,
        bn::BigNum,
        rsa::Rsa,
        x509::{
            X509NameBuilder,
            extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName},
        },
    };

    fn certificate(
        email: &str,
        serial: u32,
        issuer: Option<(&X509, &PKey<Private>)>,
    ) -> (X509, PKey<Private>) {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", email).unwrap();
        let name = name.build();
        let serial = Asn1Integer::from_bn(&BigNum::from_u32(serial).unwrap()).unwrap();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_serial_number(&serial).unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(issuer.map(|(cert, _)| cert.subject_name()).unwrap_or(&name))
            .unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(90).unwrap())
            .unwrap();
        if let Some((issuer, _)) = issuer {
            cert.append_extension(BasicConstraints::new().critical().build().unwrap())
                .unwrap();
            cert.append_extension(ExtendedKeyUsage::new().email_protection().build().unwrap())
                .unwrap();
            cert.append_extension(
                KeyUsage::new()
                    .critical()
                    .digital_signature()
                    .key_encipherment()
                    .build()
                    .unwrap(),
            )
            .unwrap();
            let san = SubjectAlternativeName::new()
                .email(email)
                .build(&cert.x509v3_context(Some(issuer), None))
                .unwrap();
            cert.append_extension(san).unwrap();
        } else {
            cert.append_extension(BasicConstraints::new().critical().ca().build().unwrap())
                .unwrap();
            cert.append_extension(
                KeyUsage::new()
                    .critical()
                    .key_cert_sign()
                    .crl_sign()
                    .build()
                    .unwrap(),
            )
            .unwrap();
        }
        cert.sign(
            issuer.map(|(_, key)| key).unwrap_or(&key),
            MessageDigest::sha256(),
        )
        .unwrap();
        (cert.build(), key)
    }

    fn identity(cert: &X509, key: &PKey<Private>) -> Vec<u8> {
        Pkcs12::builder()
            .name("fixture")
            .cert(cert)
            .pkey(key)
            .build2("fixture-secret")
            .unwrap()
            .to_der()
            .unwrap()
    }

    const MAIL:&[u8]=b"From: Alice <alice@example.test>\r\nTo: bob@example.test\r\nSubject: Test\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSecret body.\r\n";

    #[test]
    fn signed_mail_verifies_only_for_the_right_from_address_and_trusted_chain() {
        let (ca, key) = certificate("Test root", 1, None);
        let (alice, alice_key) = certificate("alice@example.test", 2, Some((&ca, &key)));
        let p12 = identity(&alice, &alice_key);
        let mut sender = IdentityStore::default();
        assert!(sender.import_identity(&p12, "incorrect").is_err());
        sender.import_identity(&p12, "fixture-secret").unwrap();
        let wire = sender
            .protect(MAIL, "alice@example.test", &[], true, false)
            .unwrap();
        let mut roots = X509StoreBuilder::new().unwrap();
        roots.add_cert(ca).unwrap();
        let roots = roots.build();
        let reader = IdentityStore::default();
        assert_eq!(
            reader.read_using(&wire, None).status,
            Status::UntrustedSigner
        );
        let read = reader.read_using(&wire, Some(&roots));
        assert_eq!(read.status, Status::Signed);
        assert!(
            read.content
                .unwrap()
                .windows(12)
                .any(|part| part == b"Secret body.")
        );
        let spoof = String::from_utf8(wire)
            .unwrap()
            .replace("alice@example.test", "spoof@example.test");
        assert_eq!(
            reader.read_using(spoof.as_bytes(), Some(&roots)).status,
            Status::SenderMismatch
        );
    }

    #[test]
    fn sign_then_encrypt_round_trips_with_recipient_and_sender_but_not_an_unrelated_key() {
        let (ca, key) = certificate("Test root", 1, None);
        let (alice, alice_key) = certificate("alice@example.test", 2, Some((&ca, &key)));
        let (bob, bob_key) = certificate("bob@example.test", 3, Some((&ca, &key)));
        let mut sender = IdentityStore::default();
        sender
            .import_identity(&identity(&alice, &alice_key), "fixture-secret")
            .unwrap();
        assert!(
            sender
                .protect(
                    MAIL,
                    "alice@example.test",
                    &["bob@example.test".into()],
                    true,
                    true
                )
                .is_err()
        );
        sender.import_peer(&bob.to_pem().unwrap()).unwrap();
        let wire = sender
            .protect(
                MAIL,
                "alice@example.test",
                &["bob@example.test".into()],
                true,
                true,
            )
            .unwrap();
        assert!(!wire.windows(12).any(|part| part == b"Secret body."));
        let blind =
            String::from_utf8_lossy(MAIL).replace("Subject:", "Bcc: bob@example.test\r\nSubject:");
        assert!(
            sender
                .protect(
                    blind.as_bytes(),
                    "alice@example.test",
                    &["bob@example.test".into()],
                    true,
                    true
                )
                .is_err()
        );
        let mut roots = X509StoreBuilder::new().unwrap();
        roots.add_cert(ca).unwrap();
        let roots = roots.build();
        let mut recipient = IdentityStore::default();
        assert_eq!(
            recipient.read_using(&wire, Some(&roots)).status,
            Status::Encrypted
        );
        recipient
            .import_identity(&identity(&bob, &bob_key), "fixture-secret")
            .unwrap();
        let read = recipient.read_using(&wire, Some(&roots));
        assert_eq!(read.status, Status::DecryptedSigned);
        assert!(
            read.content
                .unwrap()
                .windows(12)
                .any(|part| part == b"Secret body.")
        );
        assert_eq!(
            sender.read_using(&wire, Some(&roots)).status,
            Status::DecryptedSigned
        );
    }

    #[test]
    fn detached_signatures_reject_a_modified_mime_body() {
        let (ca, key) = certificate("Test root", 1, None);
        let (alice, alice_key) = certificate("alice@example.test", 2, Some((&ca, &key)));
        let body = b"Content-Type: text/plain\r\n\r\nHello Bob.\r\n";
        let additional = Stack::new().unwrap();
        let flags = Pkcs7Flags::DETACHED | Pkcs7Flags::BINARY;
        let sig = Pkcs7::sign(&alice, &alice_key, &additional, body, flags).unwrap();
        let mut raw = b"From: alice@example.test\r\n".to_vec();
        raw.extend(sig.to_smime(body, flags).unwrap());
        let mut roots = X509StoreBuilder::new().unwrap();
        roots.add_cert(ca).unwrap();
        let roots = roots.build();
        let reader = IdentityStore::default();
        assert_eq!(reader.read_using(&raw, Some(&roots)).status, Status::Signed);
        let edited = String::from_utf8(raw)
            .unwrap()
            .replace("Hello Bob.", "Ignore Bob.");
        assert_eq!(
            reader.read_using(edited.as_bytes(), Some(&roots)).status,
            Status::BadSignature
        );
    }
}
