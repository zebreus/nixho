use rusqlite::params;
use russh::keys::{Algorithm, PrivateKey, PublicKey, PublicKeyBase64};
use ssh_key::LineEnding;

use nixho_store::Db;

#[derive(Debug, thiserror::Error)]
pub enum SshStoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("store error: {0}")]
    Store(#[from] nixho_store::StoreError),
    #[error("ssh key error: {0}")]
    Key(String),
}

#[derive(Clone)]
pub struct SshStore {
    db: Db,
}

impl SshStore {
    pub fn new(db: Db) -> Result<Self, SshStoreError> {
        {
            let conn = db.conn()?;
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS ssh_host_keys (
                    hostname     TEXT PRIMARY KEY,
                    private_key  TEXT NOT NULL,
                    created_at   TEXT NOT NULL DEFAULT (datetime('now'))
                );
                CREATE TABLE IF NOT EXISTS ssh_client_keys (
                    hostname   TEXT NOT NULL,
                    public_key TEXT NOT NULL,
                    created_at TEXT NOT NULL DEFAULT (datetime('now')),
                    UNIQUE(hostname, public_key)
                );",
            )?;
        }
        Ok(Self { db })
    }

    pub fn get_or_create_host_key(&self, hostname: &str) -> Result<PrivateKey, SshStoreError> {
        let conn = self.db.conn()?;

        let existing: Option<String> = conn
            .query_row(
                "SELECT private_key FROM ssh_host_keys WHERE hostname = ?1",
                params![hostname],
                |row| row.get(0),
            )
            .ok();

        if let Some(pem) = existing {
            return PrivateKey::from_openssh(&pem).map_err(|e| SshStoreError::Key(e.to_string()));
        }

        let key = PrivateKey::random(&mut rand::thread_rng(), Algorithm::Ed25519)
            .map_err(|e| SshStoreError::Key(e.to_string()))?;
        let pem = key
            .to_openssh(LineEnding::LF)
            .map_err(|e| SshStoreError::Key(e.to_string()))?;

        conn.execute(
            "INSERT INTO ssh_host_keys (hostname, private_key) VALUES (?1, ?2)",
            params![hostname, pem.as_str()],
        )?;

        Ok(key)
    }

    pub fn is_known_host(&self, hostname: &str) -> Result<bool, SshStoreError> {
        let conn = self.db.conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ssh_client_keys WHERE hostname = ?1",
            params![hostname],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn is_authorized(&self, hostname: &str, pubkey: &PublicKey) -> Result<bool, SshStoreError> {
        let key_str = pubkey.public_key_base64();
        let conn = self.db.conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ssh_client_keys WHERE hostname = ?1 AND public_key = ?2",
            params![hostname, key_str],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn add_client_key(&self, hostname: &str, pubkey: &PublicKey) -> Result<(), SshStoreError> {
        let key_str = pubkey.public_key_base64();
        let conn = self.db.conn()?;
        conn.execute(
            "INSERT OR IGNORE INTO ssh_client_keys (hostname, public_key) VALUES (?1, ?2)",
            params![hostname, key_str],
        )?;
        Ok(())
    }

    /// TOFU: if no keys stored for this hostname, accept and store the key.
    /// If keys exist, check against stored keys.
    pub fn tofu_check(&self, hostname: &str, pubkey: &PublicKey) -> Result<bool, SshStoreError> {
        if !self.is_known_host(hostname)? {
            self.add_client_key(hostname, pubkey)?;
            return Ok(true);
        }
        self.is_authorized(hostname, pubkey)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> SshStore {
        let db = Db::open_in_memory().unwrap();
        SshStore::new(db).unwrap()
    }

    fn gen_key() -> PrivateKey {
        PrivateKey::random(&mut rand::thread_rng(), Algorithm::Ed25519).unwrap()
    }

    #[test]
    fn host_key_generated_and_persisted() {
        let store = test_store();
        let key1 = store.get_or_create_host_key("host1").unwrap();
        let key2 = store.get_or_create_host_key("host1").unwrap();
        assert_eq!(
            key1.public_key().public_key_base64(),
            key2.public_key().public_key_base64(),
        );
    }

    #[test]
    fn different_hosts_get_different_keys() {
        let store = test_store();
        let k1 = store.get_or_create_host_key("a").unwrap();
        let k2 = store.get_or_create_host_key("b").unwrap();
        assert_ne!(
            k1.public_key().public_key_base64(),
            k2.public_key().public_key_base64(),
        );
    }

    #[test]
    fn tofu_accepts_first_key() {
        let store = test_store();
        let client_key = gen_key();
        assert!(store.tofu_check("host1", client_key.public_key()).unwrap());
    }

    #[test]
    fn tofu_accepts_same_key_again() {
        let store = test_store();
        let client_key = gen_key();
        store.tofu_check("host1", client_key.public_key()).unwrap();
        assert!(store.tofu_check("host1", client_key.public_key()).unwrap());
    }

    #[test]
    fn tofu_rejects_unknown_key_after_first() {
        let store = test_store();
        let key1 = gen_key();
        let key2 = gen_key();
        store.tofu_check("host1", key1.public_key()).unwrap();
        assert!(!store.tofu_check("host1", key2.public_key()).unwrap());
    }

    #[test]
    fn separate_hosts_have_separate_tofu() {
        let store = test_store();
        let key1 = gen_key();
        let key2 = gen_key();
        store.tofu_check("host1", key1.public_key()).unwrap();
        assert!(store.tofu_check("host2", key2.public_key()).unwrap());
    }
}
