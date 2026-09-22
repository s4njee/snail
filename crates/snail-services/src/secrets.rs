//! Secrets in the OS keychain (plan.md E2.8 / §1.5). OAuth refresh tokens, iCloud app-specific
//! passwords and the PGP passphrase go here, never into SQLite or JSON.
//!
//! One trait so tests use an in-memory backend, and the "no keyring daemon" Linux case produces a
//! clear error rather than a crash or a silent plaintext fallback.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, anyhow};
use argon2::Argon2;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use zeroize::Zeroizing;

/// The bundle id, used as the keychain service name.
pub const SERVICE: &str = "dev.snail.app";

pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
}

/// The real store, over the OS keychain.
pub struct KeyringStore {
    service: String,
}

static CREDENTIAL_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
static ENCRYPTED_FALLBACK: OnceLock<Mutex<Option<Arc<EncryptedFileStore>>>> = OnceLock::new();

const FALLBACK_MAGIC: &[u8] = b"SNAIL-SECRETS\x01";
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 24;

impl KeyringStore {
    pub fn new() -> Self {
        Self {
            service: SERVICE.to_string(),
        }
    }

    pub fn with_service(service: &str) -> Self {
        Self {
            service: service.to_string(),
        }
    }

    fn entry(&self, key: &str) -> Result<keyring::Entry> {
        keyring::Entry::new(&self.service, key).map_err(|error| explain(error, key))
    }

    fn credential_lock(&self, key: &str) -> Arc<Mutex<()>> {
        let identity = format!("{}\0{key}", self.service);
        CREDENTIAL_LOCKS
            .get_or_init(Default::default)
            .lock()
            .expect("credential lock registry poisoned")
            .entry(identity)
            .or_default()
            .clone()
    }

    fn fallback() -> Option<Arc<EncryptedFileStore>> {
        ENCRYPTED_FALLBACK
            .get_or_init(Default::default)
            .lock()
            .expect("encrypted fallback registry poisoned")
            .clone()
    }

    /// Explicitly switch this process to the encrypted-file backend. The passphrase remains only
    /// in memory and must be entered again after restart.
    pub fn unlock_encrypted_fallback(path: impl Into<PathBuf>, passphrase: &str) -> Result<()> {
        let store = Arc::new(EncryptedFileStore::open(path.into(), passphrase)?);
        *ENCRYPTED_FALLBACK
            .get_or_init(Default::default)
            .lock()
            .expect("encrypted fallback registry poisoned") = Some(store);
        Ok(())
    }

    pub fn encrypted_fallback_unlocked() -> bool {
        Self::fallback().is_some()
    }

    #[cfg(test)]
    fn lock_encrypted_fallback() {
        *ENCRYPTED_FALLBACK
            .get_or_init(Default::default)
            .lock()
            .expect("encrypted fallback registry poisoned") = None;
    }
}

impl Default for KeyringStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretStore for KeyringStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        if let Some(fallback) = Self::fallback() {
            return fallback.get(key);
        }
        let credential_lock = self.credential_lock(key);
        let _guard = credential_lock.lock().expect("credential lock poisoned");
        match self.entry(key)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(explain(error, key)),
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        if let Some(fallback) = Self::fallback() {
            return fallback.set(key, value);
        }
        let credential_lock = self.credential_lock(key);
        let _guard = credential_lock.lock().expect("credential lock poisoned");
        self.entry(key)?
            .set_password(value)
            .map_err(|error| explain(error, key))
    }

    fn delete(&self, key: &str) -> Result<()> {
        if let Some(fallback) = Self::fallback() {
            return fallback.delete(key);
        }
        let credential_lock = self.credential_lock(key);
        let _guard = credential_lock.lock().expect("credential lock poisoned");
        match self.entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(explain(error, key)),
        }
    }
}

/// Passphrase-encrypted fallback for Linux systems without Secret Service. No passphrase, derived
/// key, or plaintext secret is written to disk. Each replacement uses a fresh XChaCha20 nonce.
pub struct EncryptedFileStore {
    path: PathBuf,
    salt: [u8; SALT_BYTES],
    key: Zeroizing<[u8; 32]>,
    values: Mutex<HashMap<String, String>>,
}

impl EncryptedFileStore {
    pub fn open(path: PathBuf, passphrase: &str) -> Result<Self> {
        anyhow::ensure!(
            passphrase.chars().count() >= 10,
            "The encrypted-file passphrase must be at least 10 characters."
        );
        if path.exists() {
            let bytes = std::fs::read(&path)?;
            let minimum = FALLBACK_MAGIC.len() + SALT_BYTES + NONCE_BYTES + 16;
            anyhow::ensure!(
                bytes.len() >= minimum && bytes.starts_with(FALLBACK_MAGIC),
                "The encrypted secrets file is damaged or has an unknown version."
            );
            let salt_start = FALLBACK_MAGIC.len();
            let nonce_start = salt_start + SALT_BYTES;
            let cipher_start = nonce_start + NONCE_BYTES;
            let salt: [u8; SALT_BYTES] = bytes[salt_start..nonce_start].try_into().unwrap();
            let key = derive_key(passphrase, &salt)?;
            let cipher = XChaCha20Poly1305::new((&*key).into());
            let plaintext = cipher
                .decrypt(
                    XNonce::from_slice(&bytes[nonce_start..cipher_start]),
                    Payload {
                        msg: &bytes[cipher_start..],
                        aad: FALLBACK_MAGIC,
                    },
                )
                .map_err(|_| {
                    anyhow!("That passphrase does not unlock the encrypted secrets file.")
                })?;
            let values = serde_json::from_slice(&plaintext)
                .map_err(|_| anyhow!("The encrypted secrets file contains invalid data."))?;
            restrict_permissions(&path)?;
            Ok(Self {
                path,
                salt,
                key,
                values: Mutex::new(values),
            })
        } else {
            let mut salt = [0; SALT_BYTES];
            rand::rngs::OsRng.fill_bytes(&mut salt);
            let store = Self {
                path,
                salt,
                key: derive_key(passphrase, &salt)?,
                values: Mutex::new(HashMap::new()),
            };
            store.persist(&HashMap::new())?;
            Ok(store)
        }
    }

    fn persist(&self, values: &HashMap<String, String>) -> Result<()> {
        let plaintext = Zeroizing::new(serde_json::to_vec(values)?);
        let mut nonce = [0; NONCE_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let cipher = XChaCha20Poly1305::new((&*self.key).into());
        let encrypted = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &plaintext,
                    aad: FALLBACK_MAGIC,
                },
            )
            .map_err(|_| anyhow!("could not encrypt the secrets file"))?;
        let mut bytes =
            Vec::with_capacity(FALLBACK_MAGIC.len() + SALT_BYTES + NONCE_BYTES + encrypted.len());
        bytes.extend_from_slice(FALLBACK_MAGIC);
        bytes.extend_from_slice(&self.salt);
        bytes.extend_from_slice(&nonce);
        bytes.extend_from_slice(&encrypted);
        snail_core::atomic_file::atomic_write(&self.path, &bytes)?;
        restrict_permissions(&self.path)?;
        Ok(())
    }
}

impl SecretStore for EncryptedFileStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.values.lock().unwrap().get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        let mut values = self.values.lock().unwrap();
        values.insert(key.to_string(), value.to_string());
        self.persist(&values)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let mut values = self.values.lock().unwrap();
        values.remove(key);
        self.persist(&values)
    }
}

fn derive_key(passphrase: &str, salt: &[u8; SALT_BYTES]) -> Result<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0; 32]);
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut *key)
        .map_err(|error| anyhow!("could not derive the encrypted-file key: {error}"))?;
    Ok(key)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

/// A test double, and the shape E3's account flows use in tests.
#[derive(Default)]
pub struct MemoryStore {
    values: Mutex<HashMap<String, String>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemoryStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.values.lock().unwrap().get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.values
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.values.lock().unwrap().remove(key);
        Ok(())
    }
}

/// Turn a keyring error into something a user can act on (E3.6, E3.8).
fn explain(error: keyring::Error, key: &str) -> anyhow::Error {
    match error {
        keyring::Error::PlatformFailure(inner) => anyhow!(
            "no OS keychain is available ({inner}); on Linux install a Secret Service such as \
             gnome-keyring or KWallet, or choose the encrypted-file fallback (E3.8)"
        ),
        other => anyhow!("keychain error for {key}: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_store_round_trips_and_deletes() {
        let store = MemoryStore::new();
        assert_eq!(store.get("gmail:refresh").unwrap(), None);
        store.set("gmail:refresh", "secret-token").unwrap();
        assert_eq!(
            store.get("gmail:refresh").unwrap().as_deref(),
            Some("secret-token")
        );
        store.delete("gmail:refresh").unwrap();
        assert_eq!(store.get("gmail:refresh").unwrap(), None);
    }

    #[test]
    fn keys_are_independent() {
        let store = MemoryStore::new();
        store.set("a", "1").unwrap();
        store.set("b", "2").unwrap();
        assert_eq!(store.get("a").unwrap().as_deref(), Some("1"));
        assert_eq!(store.get("b").unwrap().as_deref(), Some("2"));
    }

    #[test]
    fn encrypted_file_round_trips_without_plaintext() {
        let dir = std::env::temp_dir().join(format!(
            "snail-secrets-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secrets.enc");
        {
            let store = EncryptedFileStore::open(path.clone(), "correct horse battery").unwrap();
            store.set("icloud", "abcd-efgh-ijkl-mnop").unwrap();
        }
        let bytes = std::fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("abcd-efgh"));
        let reopened = EncryptedFileStore::open(path.clone(), "correct horse battery").unwrap();
        assert_eq!(
            reopened.get("icloud").unwrap().as_deref(),
            Some("abcd-efgh-ijkl-mnop")
        );
        assert!(EncryptedFileStore::open(path, "wrong passphrase").is_err());
        KeyringStore::lock_encrypted_fallback();
    }
}
