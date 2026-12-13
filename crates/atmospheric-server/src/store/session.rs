//! Sealed player sessions (M70).
//!
//! A browser sign-in keeps its refresh token and DPoP key here so the server
//! can resume that player's PDS session later. Each session is one file, named
//! by the hash of its DID, holding AES-256-GCM ciphertext. The key is a 32-byte
//! random file in the data directory, created with owner-only permissions. The
//! DID is bound into every ciphertext as associated data, so a file moved or
//! renamed to another account fails to open.
//!
//! Anyone with both the data directory and its key can read the sessions. The
//! key therefore belongs in the same protected place as the data directory.

use crate::{error::ApiError, oauth::StoredSession};
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

const SESSION_DIR: &str = "sessions";
const KEY_FILE: &str = "session.key";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

/// Owner-only session storage. Clones share the same directory and key.
#[derive(Clone)]
pub struct SessionStore {
    dir: PathBuf,
    key: [u8; KEY_LEN],
}

impl std::fmt::Debug for SessionStore {
    // The key never appears in debug output.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl SessionStore {
    /// Open the store under `data_dir`, creating the key on first use.
    pub fn open(data_dir: &Path) -> Result<Self, ApiError> {
        let dir = data_dir.join(SESSION_DIR);
        fs::create_dir_all(&dir)?;
        let key = load_or_create_key(&data_dir.join(KEY_FILE))?;
        Ok(Self { dir, key })
    }

    /// Seal and store a session, replacing any earlier one for the same DID.
    pub async fn put(&self, session: StoredSession) -> Result<(), ApiError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.put_sync(&session)).await?
    }

    /// The stored session for a DID, if one is kept.
    pub async fn get(&self, did: &str) -> Result<Option<StoredSession>, ApiError> {
        let store = self.clone();
        let did = did.to_owned();
        tokio::task::spawn_blocking(move || store.get_sync(&did)).await?
    }

    /// Delete the stored session for a DID. Returns whether one was kept.
    pub async fn delete(&self, did: &str) -> Result<bool, ApiError> {
        let store = self.clone();
        let did = did.to_owned();
        tokio::task::spawn_blocking(move || store.delete_sync(&did)).await?
    }

    fn path_for(&self, did: &str) -> PathBuf {
        let digest = Sha256::digest(did.as_bytes());
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        self.dir.join(format!("{name}.sealed"))
    }

    fn put_sync(&self, session: &StoredSession) -> Result<(), ApiError> {
        let plaintext = serde_json::to_vec(session)?;
        let sealed = self.seal(&session.did, &plaintext)?;
        let path = self.path_for(&session.did);
        let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
        write_private(&temporary, &sealed)?;
        fs::rename(&temporary, &path)?;
        Ok(())
    }

    fn get_sync(&self, did: &str) -> Result<Option<StoredSession>, ApiError> {
        let path = self.path_for(did);
        let sealed = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let plaintext = self.open_sealed(did, &sealed)?;
        let session: StoredSession = serde_json::from_slice(&plaintext)?;
        if session.did != did {
            return Err(ApiError::Corrupt(
                "a stored session does not match its account".into(),
            ));
        }
        Ok(Some(session))
    }

    fn delete_sync(&self, did: &str) -> Result<bool, ApiError> {
        match fs::remove_file(self.path_for(did)) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn seal(&self, did: &str, plaintext: &[u8]) -> Result<Vec<u8>, ApiError> {
        let cipher = Aes256Gcm::new(&self.key.into());
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|_| ApiError::Internal)?;
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: did.as_bytes(),
                },
            )
            .map_err(|_| ApiError::Internal)?;
        let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    fn open_sealed(&self, did: &str, sealed: &[u8]) -> Result<Vec<u8>, ApiError> {
        if sealed.len() <= NONCE_LEN {
            return Err(ApiError::Corrupt("a stored session is truncated".into()));
        }
        let (nonce, ciphertext) = sealed.split_at(NONCE_LEN);
        let cipher = Aes256Gcm::new(&self.key.into());
        cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: did.as_bytes(),
                },
            )
            .map_err(|_| ApiError::Corrupt("a stored session failed to open".into()))
    }
}

fn load_or_create_key(path: &Path) -> Result<[u8; KEY_LEN], ApiError> {
    let bytes = match read_key(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let mut key = [0u8; KEY_LEN];
            getrandom::fill(&mut key).map_err(|_| ApiError::Internal)?;
            match create_private(path) {
                Ok(mut file) => {
                    file.write_all(&key)?;
                    file.sync_all()?;
                    key.to_vec()
                }
                // Another process created it first: use theirs.
                Err(error) if error.kind() == ErrorKind::AlreadyExists => read_key(path)?,
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    <[u8; KEY_LEN]>::try_from(bytes.as_slice())
        .map_err(|_| ApiError::Corrupt("the session key file is not 32 bytes".into()))
}

fn read_key(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(KEY_LEN);
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), ApiError> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("atmospheric-session-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn sample(did: &str) -> StoredSession {
        StoredSession {
            did: did.into(),
            handle: "alice.example".into(),
            pds: "https://pds.example".into(),
            token_endpoint: "https://auth.example/oauth/token".into(),
            client_id: "https://links.example/oauth-client-metadata.json".into(),
            refresh_token: "refresh-secret-value".into(),
            dpop_secret: "c2VjcmV0LWtleS1ieXRlcy1mb3ItdGVzdHMtMzI=".into(),
        }
    }

    #[tokio::test]
    async fn a_sealed_session_round_trips_and_is_not_plain_text() {
        let dir = temp_dir("round-trip");
        let store = SessionStore::open(&dir).unwrap();
        let did = "did:plc:alice";
        store.put(sample(did)).await.unwrap();
        assert_eq!(store.get(did).await.unwrap(), Some(sample(did)));
        // The refresh token must not appear anywhere on disk in plain text.
        for entry in fs::read_dir(dir.join(SESSION_DIR)).unwrap() {
            let bytes = fs::read(entry.unwrap().path()).unwrap();
            assert!(
                !bytes
                    .windows(20)
                    .any(|window| window == b"refresh-secret-value")
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_session_reopens_with_the_same_key() {
        let dir = temp_dir("reopen");
        SessionStore::open(&dir)
            .unwrap()
            .put(sample("did:plc:bob"))
            .await
            .unwrap();
        let reopened = SessionStore::open(&dir).unwrap();
        assert_eq!(
            reopened.get("did:plc:bob").await.unwrap(),
            Some(sample("did:plc:bob"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_file_moved_to_another_account_does_not_open() {
        let dir = temp_dir("moved");
        let store = SessionStore::open(&dir).unwrap();
        store.put(sample("did:plc:carol")).await.unwrap();
        let from = store.path_for("did:plc:carol");
        let to = store.path_for("did:plc:mallory");
        fs::rename(&from, &to).unwrap();
        assert!(store.get("did:plc:mallory").await.is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_tampered_session_fails_to_open() {
        let dir = temp_dir("tamper");
        let store = SessionStore::open(&dir).unwrap();
        store.put(sample("did:plc:dan")).await.unwrap();
        let path = store.path_for("did:plc:dan");
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&path, bytes).unwrap();
        assert!(store.get("did:plc:dan").await.is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delete_removes_the_session_and_reports_whether_one_existed() {
        let dir = temp_dir("delete");
        let store = SessionStore::open(&dir).unwrap();
        store.put(sample("did:plc:erin")).await.unwrap();
        assert!(store.delete("did:plc:erin").await.unwrap());
        assert_eq!(store.get("did:plc:erin").await.unwrap(), None);
        assert!(!store.delete("did:plc:erin").await.unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_key_and_sessions_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let store = SessionStore::open(&dir).unwrap();
        store.put(sample("did:plc:frank")).await.unwrap();
        let key_mode = fs::metadata(dir.join(KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(key_mode & 0o777, 0o600);
        let session_mode = fs::metadata(store.path_for("did:plc:frank"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(session_mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_debug_output_never_shows_the_key() {
        let dir = temp_dir("debug");
        let store = SessionStore::open(&dir).unwrap();
        let shown = format!("{store:?}");
        let hex: String = store.key.iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(!shown.contains(&hex));
        assert!(!shown.contains("key"));
        let _ = fs::remove_dir_all(&dir);
    }
}
