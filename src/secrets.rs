//! Encryption-at-rest for stored connection secrets (A2).
//!
//! Values in `connection_secrets` are encrypted with AES-256-GCM
//! (`ring`), one data key per state folder. The data key lives in
//! the OS keyring where one is usable — the `keyring` crate: kernel
//! keyutils on Linux, Keychain on macOS, Credential Vault on
//! Windows. Where no keyring is usable the key lives in
//! `<state>/secrets.key`, written `0600` on Unix. That fallback is
//! honest, not hidden: `backend()` reports `keyring` or `keyfile`,
//! and the desk settings surface carries it, so the operator can
//! see which one protects their secrets.
//!
//! Stored values are `enc:v1:<base64(nonce | ciphertext)>`. Legacy
//! plaintext rows are decrypted on read and re-encrypted on the
//! spot (migration on read, in `connection_secret_in`). A key that
//! cannot be found where the backend marker (`secrets.key.backend`)
//! says it should be is an error, never a silent re-key: re-keying
//! would orphan every stored secret. On Linux the kernel keyring is
//! session-scoped, so a reboot can lose a `keyring` key — the vault
//! then fails closed with a clear message and the operator re-enters
//! the secrets; that is the documented cost of keeping the key off
//! disk, not a silent rotation.
//!
//! Secrets are never logged; errors name the kind, never the value.

use crate::util::*;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM},
    rand::{SecureRandom, SystemRandom},
};
use std::path::{Path, PathBuf};

/// The `enc:v1:` prefix marking an encrypted stored value.
pub const ENCRYPTED_PREFIX: &str = "enc:v1:";

/// Where the data key lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretBackend {
    Keyring,
    Keyfile,
}

impl SecretBackend {
    pub fn as_str(&self) -> &'static str {
        match self {
            SecretBackend::Keyring => "keyring",
            SecretBackend::Keyfile => "keyfile",
        }
    }
}

/// Which key store to prefer when loading a vault. Tests pin one;
/// production uses `Auto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPreference {
    Auto,
    Keyring,
    Keyfile,
}

const KEYRING_SERVICE: &str = "krino";
const KEYRING_USER: &str = "data-encryption-key";

fn key_file(root: &Path) -> PathBuf {
    root.join("secrets.key")
}

fn backend_marker_file(root: &Path) -> PathBuf {
    root.join("secrets.key.backend")
}

fn read_backend_marker(root: &Path) -> Option<SecretBackend> {
    let raw = std::fs::read_to_string(backend_marker_file(root)).ok()?;
    match raw.trim() {
        "keyring" => Some(SecretBackend::Keyring),
        "keyfile" => Some(SecretBackend::Keyfile),
        _ => None,
    }
}

fn write_backend_marker(root: &Path, backend: SecretBackend) -> Result<()> {
    std::fs::write(backend_marker_file(root), backend.as_str())?;
    Ok(())
}

fn random_key() -> Result<[u8; 32]> {
    let mut key = [0u8; 32];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|e| bad(format!("Could not generate a random encryption key: {e}")))?;
    Ok(key)
}

/// Write a data key to `<state>/secrets.key`, owner-only on Unix.
fn write_key_file(root: &Path, key: &[u8; 32]) -> Result<()> {
    let path = key_file(root);
    let encoded = B64.encode(key);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(encoded.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, encoded.as_bytes())?;
    }
    Ok(())
}

fn read_key_file(root: &Path) -> Result<[u8; 32]> {
    let raw = std::fs::read_to_string(key_file(root))
        .map_err(|_| bad("The encryption key file is missing; stored secrets cannot be decrypted"))?;
    let bytes = B64
        .decode(raw.trim().as_bytes())
        .map_err(|_| bad("The encryption key file is not valid base64"))?;
    bytes
        .try_into()
        .map_err(|_| bad("The encryption key file does not hold a 32-byte key"))
}

fn keyring_get() -> Result<[u8; 32]> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .map_err(|e| bad(format!("OS keyring is unavailable: {e}")))?;
    let raw = entry
        .get_password()
        .map_err(|e| bad(format!("OS keyring has no Krino encryption key: {e}")))?;
    let bytes = B64
        .decode(raw.trim().as_bytes())
        .map_err(|_| bad("The OS keyring holds a malformed Krino encryption key"))?;
    bytes
        .try_into()
        .map_err(|_| bad("The OS keyring holds a malformed Krino encryption key"))
}

fn keyring_set(key: &[u8; 32]) -> Result<()> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .map_err(|e| bad(format!("OS keyring is unavailable: {e}")))?;
    entry
        .set_password(&B64.encode(key))
        .map_err(|e| bad(format!("Could not store the encryption key in the OS keyring: {e}")))?;
    Ok(())
}

/// The per-state-folder vault: a data key plus where it lives.
pub struct SecretVault {
    key: LessSafeKey,
    backend: SecretBackend,
}

impl SecretVault {
    /// Load (or create) the vault for a state folder, preferring
    /// the OS keyring where one is usable.
    pub fn load(root: &Path) -> Result<Self> {
        Self::load_with(root, KeyPreference::Auto)
    }

    /// Load (or create) the vault with an explicit key-store
    /// preference. `Keyfile` pins the local key file (deterministic
    /// in tests and on hosts without a keyring); `Keyring` fails
    /// rather than silently falling back, so a test can prove the
    /// keyring path or its absence.
    pub fn load_with(root: &Path, prefer: KeyPreference) -> Result<Self> {
        std::fs::create_dir_all(root)?;
        match (prefer, read_backend_marker(root)) {
            // A recorded backend is authoritative: the key must be
            // found there, or the vault fails closed.
            (_, Some(SecretBackend::Keyring)) => {
                let key = keyring_get().map_err(|e| {
                    bad(format!(
                        "{}. The encryption key was in the OS keyring and is now gone (on Linux the kernel keyring does not survive a reboot); stored secrets cannot be decrypted until their key is restored — re-enter the connection secrets.",
                        e.message
                    ))
                })?;
                Ok(Self { key: less_safe(&key)?, backend: SecretBackend::Keyring })
            }
            (_, Some(SecretBackend::Keyfile)) => {
                let key = read_key_file(root)?;
                Ok(Self { key: less_safe(&key)?, backend: SecretBackend::Keyfile })
            }
            (KeyPreference::Keyfile, None) => {
                let key = random_key()?;
                write_key_file(root, &key)?;
                write_backend_marker(root, SecretBackend::Keyfile)?;
                Ok(Self { key: less_safe(&key)?, backend: SecretBackend::Keyfile })
            }
            (KeyPreference::Keyring, None) => {
                let key = keyring_get()?;
                write_backend_marker(root, SecretBackend::Keyring)?;
                Ok(Self { key: less_safe(&key)?, backend: SecretBackend::Keyring })
            }
            (KeyPreference::Auto, None) => {
                // No marker yet: reuse a keyring key if one is
                // already there, else a key file if one is already
                // there, else mint a fresh key — keyring first, key
                // file when the keyring cannot hold one.
                if let Ok(key) = keyring_get() {
                    write_backend_marker(root, SecretBackend::Keyring)?;
                    return Ok(Self { key: less_safe(&key)?, backend: SecretBackend::Keyring });
                }
                if key_file(root).is_file() {
                    let key = read_key_file(root)?;
                    write_backend_marker(root, SecretBackend::Keyfile)?;
                    return Ok(Self { key: less_safe(&key)?, backend: SecretBackend::Keyfile });
                }
                let key = random_key()?;
                if keyring_set(&key).is_ok() {
                    write_backend_marker(root, SecretBackend::Keyring)?;
                    return Ok(Self { key: less_safe(&key)?, backend: SecretBackend::Keyring });
                }
                write_key_file(root, &key)?;
                write_backend_marker(root, SecretBackend::Keyfile)?;
                Ok(Self { key: less_safe(&key)?, backend: SecretBackend::Keyfile })
            }
        }
    }

    pub fn backend(&self) -> SecretBackend {
        self.backend
    }

    /// Encrypt a secret value for storage.
    pub fn encrypt(&self, plaintext: &str) -> Result<String> {
        let mut nonce_bytes = [0u8; 12];
        SystemRandom::new()
            .fill(&mut nonce_bytes)
            .map_err(|e| bad(format!("Could not generate an encryption nonce: {e}")))?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut in_out = plaintext.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(nonce, Aad::empty(), &mut in_out)
            .map_err(|_| bad("Could not encrypt the secret"))?;
        let mut stored = nonce_bytes.to_vec();
        stored.extend_from_slice(&in_out);
        Ok(format!("{ENCRYPTED_PREFIX}{}", B64.encode(stored)))
    }

    /// Decrypt a stored value. Returns the plaintext and whether
    /// the row was a legacy plaintext value that still needs
    /// migrating to encrypted storage.
    pub fn decrypt(&self, stored: &str) -> Result<(String, bool)> {
        let Some(b64) = stored.strip_prefix(ENCRYPTED_PREFIX) else {
            // Legacy row: verbatim plaintext. The caller migrates it.
            return Ok((stored.to_owned(), true));
        };
        let bytes = B64
            .decode(b64.as_bytes())
            .map_err(|_| bad("Stored secret is not valid encrypted data"))?;
        if bytes.len() < 12 + 16 {
            return Err(bad("Stored secret is too short to be encrypted data"));
        }
        let (nonce_bytes, ciphertext) = bytes.split_at(12);
        let nonce = Nonce::try_assume_unique_for_key(nonce_bytes)
            .map_err(|_| bad("Stored secret has a bad encryption nonce"))?;
        let mut in_out = ciphertext.to_vec();
        let plaintext = self
            .key
            .open_in_place(nonce, Aad::empty(), &mut in_out)
            .map_err(|_| {
                bad("Stored secret cannot be decrypted with this state folder's key")
            })?;
        Ok((
            String::from_utf8(plaintext.to_vec())
                .map_err(|_| bad("Stored secret is not valid UTF-8"))?,
            false,
        ))
    }
}

fn less_safe(key: &[u8; 32]) -> Result<LessSafeKey> {
    let unbound = UnboundKey::new(&AES_256_GCM, key).map_err(|e| {
        bad(format!("Could not initialise the encryption key: {e}"))
    })?;
    Ok(LessSafeKey::new(unbound))
}

/// Whether a stored value is already encrypted (as opposed to a
/// legacy verbatim row).
pub fn is_encrypted(stored: &str) -> bool {
    stored.starts_with(ENCRYPTED_PREFIX)
}

/// Which backend protects a state folder's secrets, without
/// creating anything: the marker when one was recorded, else a
/// pre-existing key file, else a keyring key that is already there,
/// else `none` (no vault yet — the first secret write creates one).
/// This is the honest status the desk settings surface shows.
pub fn vault_status(root: &Path) -> &'static str {
    if let Some(backend) = read_backend_marker(root) {
        return backend.as_str();
    }
    if key_file(root).is_file() {
        return SecretBackend::Keyfile.as_str();
    }
    if keyring_get().is_ok() {
        return SecretBackend::Keyring.as_str();
    }
    "none"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyfile_vault_round_trips_and_marks_legacy_rows() {
        let dir = tempfile::tempdir().unwrap();
        let vault = SecretVault::load_with(dir.path(), KeyPreference::Keyfile).unwrap();
        assert_eq!(vault.backend(), SecretBackend::Keyfile);
        let stored = vault.encrypt("-----BEGIN PRIVATE KEY-----\nsecret\n").unwrap();
        assert!(is_encrypted(&stored));
        assert!(!stored.contains("secret"));
        let (plain, legacy) = vault.decrypt(&stored).unwrap();
        assert_eq!(plain, "-----BEGIN PRIVATE KEY-----\nsecret\n");
        assert!(!legacy);
        // A fresh load reuses the same key file, so old rows still open.
        let again = SecretVault::load_with(dir.path(), KeyPreference::Keyfile).unwrap();
        assert_eq!(again.decrypt(&stored).unwrap().0, "-----BEGIN PRIVATE KEY-----\nsecret\n");
        // Legacy plaintext decrypts and flags itself for migration.
        let (plain, legacy) = again.decrypt("verbatim-legacy-secret").unwrap();
        assert_eq!(plain, "verbatim-legacy-secret");
        assert!(legacy);
        // A different vault cannot open the row.
        let other_dir = tempfile::tempdir().unwrap();
        let other = SecretVault::load_with(other_dir.path(), KeyPreference::Keyfile).unwrap();
        assert!(other.decrypt(&stored).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("secrets.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "key file must be owner-only");
        }
    }

    #[test]
    fn tampered_ciphertext_does_not_decrypt() {
        let dir = tempfile::tempdir().unwrap();
        let vault = SecretVault::load_with(dir.path(), KeyPreference::Keyfile).unwrap();
        let mut stored = vault.encrypt("refresh-token").unwrap();
        // Flip one base64 character inside the ciphertext.
        let tail = stored.pop().unwrap();
        stored.push(if tail == 'A' { 'B' } else { 'A' });
        assert!(vault.decrypt(&stored).is_err());
    }

    #[test]
    fn keyring_preference_fails_closed_without_a_keyring() {
        // This host has no Secret Service daemon; the kernel keyutils
        // path may or may not work here. Either way the Keyring
        // preference must never silently fall back to a key file:
        // it either loads a real keyring key or errors.
        let dir = tempfile::tempdir().unwrap();
        match SecretVault::load_with(dir.path(), KeyPreference::Keyring) {
            Ok(vault) => assert_eq!(vault.backend(), SecretBackend::Keyring),
            Err(e) => assert!(
                e.message.contains("keyring"),
                "keyring failure must say keyring: {}",
                e.message
            ),
        }
    }
}
