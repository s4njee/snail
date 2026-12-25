//! Snail's signed release feed. Verify bytes before interpreting any release URL or artifact.
//! The updater only stages packages. Installation replaces binaries, never application data.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use reqwest::{blocking::Client, redirect::Policy};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

pub const MAX_ENVELOPE: u64 = 256 * 1024;
const MAX_PAYLOAD: usize = 150 * 1024;
const MAX_ARTIFACT: u64 = 500 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub app: String,
    pub version: String,
    pub published: i64,
    pub expires: i64,
    pub release_url: String,
    pub notes: String,
    pub artifacts: BTreeMap<String, Artifact>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    payload: String,
    signature: String,
}

#[derive(Clone)]
pub struct Feed {
    address: Url,
    key: VerifyingKey,
    current: Version,
    client: Client,
}

#[derive(Clone, Debug)]
pub struct Release {
    /// Exact signed bytes suitable for restoring a staged update after restart.
    envelope: Vec<u8>,
    manifest: Manifest,
}

impl Release {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

#[derive(Clone, Debug)]
pub struct Staged {
    pub path: PathBuf,
    pub digest: String,
    pub version: String,
    pub expires: i64,
}

impl Feed {
    pub fn new(address: &str, key: &str, version: &str) -> Result<Self> {
        let address = https_url(address)?;
        let key = VerifyingKey::from_bytes(&hex::<32>(key)?)?;
        let client = crate::proxy::http()
            .https_only(true)
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 || !secure_url(attempt.url()) {
                    attempt.error("Untrusted release redirect")
                } else {
                    attempt.follow()
                }
            }))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(240))
            .user_agent(concat!("Snail/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            address,
            key,
            current: Version::parse(version)?,
            client,
        })
    }

    pub fn check(&self, now: i64) -> Result<Option<Release>> {
        let source = self
            .client
            .get(self.address.clone())
            .send()?
            .error_for_status()?;
        self.verify(&read_bounded(source, MAX_ENVELOPE)?, now)
    }

    pub fn verify(&self, source: &[u8], now: i64) -> Result<Option<Release>> {
        ensure!(
            source.len() as u64 <= MAX_ENVELOPE,
            "The update feed is too large."
        );
        let envelope: Envelope =
            serde_json::from_slice(source).context("Malformed signed release envelope")?;
        let payload = STANDARD
            .decode(envelope.payload)
            .context("Malformed signed release payload")?;
        ensure!(
            payload.len() <= MAX_PAYLOAD,
            "The release payload is too large."
        );
        let signature = Signature::from_slice(&STANDARD.decode(envelope.signature)?)?;
        self.key
            .verify_strict(&payload, &signature)
            .context("Release signature does not match Snail’s publishing key")?;
        let manifest: Manifest = serde_json::from_slice(&payload)?;
        ensure!(
            manifest.app == crate::paths::APP_ID,
            "The release belongs to a different app."
        );
        ensure!(
            manifest.published <= now.saturating_add(300)
                && manifest.expires > now
                && manifest.expires > manifest.published
                && manifest.expires.saturating_sub(manifest.published) <= 370 * 86400,
            "The signed release feed has expired or has an invalid publication date."
        );
        let version = Version::parse(&manifest.version)?;
        ensure!(
            manifest.notes.len() <= 24 * 1024 && !manifest.notes.contains('\0'),
            "Invalid release notes."
        );
        https_url(&manifest.release_url)?;
        ensure!(
            manifest.artifacts.len() <= 16,
            "Too many release artifacts."
        );
        for (name, artifact) in &manifest.artifacts {
            ensure!(
                matches!(
                    name.as_str(),
                    "macos-x86_64"
                        | "macos-aarch64"
                        | "linux-x86_64"
                        | "linux-aarch64"
                        | "windows-x86_64"
                ),
                "Unsupported release platform."
            );
            ensure!(
                (1..=MAX_ARTIFACT).contains(&artifact.bytes),
                "Invalid update download size."
            );
            https_url(&artifact.url)?;
            hex::<32>(&artifact.sha256)?;
        }
        if version <= self.current || (self.current.pre.is_empty() && !version.pre.is_empty()) {
            return Ok(None);
        }
        Ok(Some(Release {
            envelope: source.into(),
            manifest,
        }))
    }

    pub fn stage(
        &self,
        release: &Release,
        platform: &str,
        directory: &Path,
        now: i64,
    ) -> Result<Staged> {
        // Re-check freshness at the time the user accepts the update.
        let release = self
            .verify(&release.envelope, now)?
            .context("This release no longer applies.")?;
        let (artifact, path) = artifact_path(&release, platform, directory)?;
        fs::create_dir_all(directory)?;
        let temp = directory.join(format!("update-{:032x}.part", rand::random::<u128>()));
        let mut out = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        let result = (|| {
            let mut response = self
                .client
                .get(https_url(&artifact.url)?)
                .send()?
                .error_for_status()?;
            if let Some(length) = response.content_length() {
                ensure!(
                    length == artifact.bytes,
                    "The update size does not match the signed feed."
                );
            }
            verify_stream(&mut response, &mut out, artifact)?;
            out.sync_all()?;
            drop(out);
            crate::atomic_file::replace_file(&temp, &path)?;
            crate::atomic_file::atomic_write(&directory.join("pending.json"), &release.envelope)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result?;
        Ok(staged(&release, artifact, path))
    }

    pub fn pending(&self, platform: &str, directory: &Path, now: i64) -> Result<Option<Staged>> {
        let file = match fs::File::open(directory.join("pending.json")) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let envelope = read_bounded(file, MAX_ENVELOPE)?;
        let Some(release) = self.verify(&envelope, now)? else {
            let _ = fs::remove_file(directory.join("pending.json"));
            return Ok(None);
        };
        let (artifact, path) = artifact_path(&release, platform, directory)?;
        let mut file = fs::File::open(&path)?;
        verify_stream(&mut file, &mut std::io::sink(), artifact)?;
        Ok(Some(staged(&release, artifact, path)))
    }
}

fn artifact_path<'a>(
    release: &'a Release,
    platform: &str,
    directory: &Path,
) -> Result<(&'a Artifact, PathBuf)> {
    let artifact = release
        .manifest
        .artifacts
        .get(platform)
        .context("This version has no installer for this platform.")?;
    let suffix = match platform.split_once('-').map(|(os, _)| os) {
        Some("macos") => "dmg",
        Some("windows") => "exe",
        Some("linux") => "AppImage",
        _ => anyhow::bail!("Unsupported update platform"),
    };
    // Only a validated SemVer and hex digest contribute to the filename.
    let file = directory.join(format!(
        "snail-{}-{}.{}",
        release.manifest.version,
        artifact.sha256.to_ascii_lowercase(),
        suffix
    ));
    Ok((artifact, file))
}

fn staged(release: &Release, artifact: &Artifact, path: PathBuf) -> Staged {
    Staged {
        path,
        digest: artifact.sha256.to_ascii_lowercase(),
        version: release.manifest.version.clone(),
        expires: release.manifest.expires,
    }
}

fn verify_stream(
    input: &mut impl Read,
    destination: &mut impl Write,
    artifact: &Artifact,
) -> Result<()> {
    let mut limited = input.take(artifact.bytes + 1);
    let mut actual = 0u64;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let size = limited.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        actual += size as u64;
        ensure!(
            actual <= artifact.bytes,
            "The update is larger than the signed size."
        );
        hash.update(&buffer[..size]);
        destination.write_all(&buffer[..size])?;
    }
    ensure!(
        actual == artifact.bytes
            && <[u8; 32]>::from(hash.finalize()) == hex::<32>(&artifact.sha256)?,
        "The update package does not match the signed release feed."
    );
    Ok(())
}

fn read_bounded(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(limit + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= limit, "The update feed is too large.");
    Ok(data)
}

fn secure_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn https_url(text: &str) -> Result<Url> {
    let url = Url::parse(text)?;
    ensure!(
        secure_url(&url),
        "Updates require HTTPS without embedded credentials."
    );
    Ok(url)
}

fn hex<const N: usize>(text: &str) -> Result<[u8; N]> {
    ensure!(text.len() == 2 * N, "Invalid release digest or key length");
    let mut bytes = [0; N];
    for (b, pair) in bytes.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
        let nibble = |b: u8| {
            char::from(b)
                .to_digit(16)
                .context("Invalid release hex encoding")
        };
        *b = (nibble(pair[0])? * 16 + nibble(pair[1])?) as u8;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    fn envelope(key: &SigningKey, value: &Manifest) -> Vec<u8> {
        let signed = serde_json::to_vec(value).unwrap();
        serde_json::to_vec(&serde_json::json!({"payload":STANDARD.encode(&signed),
            "signature":STANDARD.encode(key.sign(&signed).to_bytes())}))
        .unwrap()
    }

    #[test]
    fn verifies_before_using_metadata_and_rejects_stale_or_downgraded_releases() {
        let key = SigningKey::from_bytes(&[42; 32]);
        let public = key
            .verifying_key()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let feed = Feed::new("https://example.test/feed", &public, "1.0.0").unwrap();
        let mut manifest = Manifest {
            app: crate::paths::APP_ID.into(),
            version: "1.1.0".into(),
            published: 10,
            expires: 100,
            notes: "Hello".into(),
            release_url: "https://example.test/release".into(),
            artifacts: BTreeMap::new(),
        };
        assert!(
            feed.verify(&envelope(&key, &manifest), 50)
                .unwrap()
                .is_some()
        );
        assert!(feed.verify(&envelope(&key, &manifest), 100).is_err());
        let mut bad: serde_json::Value =
            serde_json::from_slice(&envelope(&key, &manifest)).unwrap();
        bad["payload"] = serde_json::json!(STANDARD.encode(b"{}"));
        assert!(feed.verify(&serde_json::to_vec(&bad).unwrap(), 50).is_err());
        manifest.release_url = "http://example.test/release".into();
        assert!(feed.verify(&envelope(&key, &manifest), 50).is_err());
        manifest.release_url = "https://example.test/release".into();
        manifest.version = "0.9.0".into();
        assert!(
            feed.verify(&envelope(&key, &manifest), 50)
                .unwrap()
                .is_none()
        );
        manifest.version = "2.0.0-beta.1".into();
        assert!(
            feed.verify(&envelope(&key, &manifest), 50)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reopening_a_staged_package_requires_both_the_signed_receipt_and_exact_bytes() {
        let key = SigningKey::from_bytes(&[11; 32]);
        let public = key
            .verifying_key()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let feed = Feed::new("https://example.test/feed", &public, "0.1.0").unwrap();
        let built = b"a fixture AppImage";
        let artifact = Artifact {
            url: "https://example.test/snail.AppImage".into(),
            sha256: format!("{:x}", Sha256::digest(built)),
            bytes: built.len() as u64,
        };
        let manifest = Manifest {
            app: crate::paths::APP_ID.into(),
            version: "0.2.0".into(),
            published: 10,
            expires: 100,
            notes: String::new(),
            release_url: "https://example.test/releases/0.2.0".into(),
            artifacts: BTreeMap::from([("linux-x86_64".into(), artifact)]),
        };
        let source = envelope(&key, &manifest);
        let verified = feed.verify(&source, 50).unwrap().unwrap();
        let dir = std::env::temp_dir().join(format!(
            "snail-signed-stage-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&dir).unwrap();
        let (_, path) = artifact_path(&verified, "linux-x86_64", &dir).unwrap();
        fs::write(dir.join("pending.json"), &source).unwrap();
        fs::write(&path, built).unwrap();
        let staged = feed.pending("linux-x86_64", &dir, 60).unwrap().unwrap();
        assert_eq!(staged.path, path);
        assert_eq!(staged.version, "0.2.0");
        assert!(feed.pending("linux-x86_64", &dir, 100).is_err());
        fs::write(&path, b"other bytes").unwrap();
        assert!(feed.pending("linux-x86_64", &dir, 60).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_signed_artifact_must_match_both_size_and_digest() {
        let raw = b"signed package";
        let artifact = Artifact {
            url: "https://example.test/snail.exe".into(),
            sha256: format!("{:x}", Sha256::digest(raw)),
            bytes: raw.len() as u64,
        };
        assert!(verify_stream(&mut raw.as_slice(), &mut std::io::sink(), &artifact).is_ok());
        assert!(
            verify_stream(
                &mut b"picked package".as_slice(),
                &mut std::io::sink(),
                &artifact
            )
            .is_err()
        );
        assert!(
            verify_stream(
                &mut b"truncated".as_slice(),
                &mut std::io::sink(),
                &artifact
            )
            .is_err()
        );
        assert!(
            verify_stream(
                &mut b"signed package plus".as_slice(),
                &mut std::io::sink(),
                &artifact
            )
            .is_err()
        );
    }
}
