use rusqlite::params;

use nixho_store::Db;

use crate::store::SshStoreError;

#[derive(Debug, Clone)]
pub struct Deployment {
    pub hostname: String,
    pub system_path: String,
    pub deployed_at: String,
}

#[derive(Clone)]
pub struct DeploymentStore {
    db: Db,
}

impl DeploymentStore {
    pub fn new(db: Db) -> Result<Self, SshStoreError> {
        {
            let conn = db.conn()?;
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS deployments (
                    id          INTEGER PRIMARY KEY AUTOINCREMENT,
                    hostname    TEXT NOT NULL,
                    system_path TEXT NOT NULL,
                    deployed_at TEXT NOT NULL DEFAULT (datetime('now'))
                );",
            )?;
        }
        Ok(Self { db })
    }

    pub fn record(&self, hostname: &str, system_path: &str) -> Result<(), SshStoreError> {
        let conn = self.db.conn()?;
        conn.execute(
            "INSERT INTO deployments (hostname, system_path) VALUES (?1, ?2)",
            params![hostname, system_path],
        )?;
        Ok(())
    }

    pub fn latest(&self, hostname: &str) -> Result<Option<Deployment>, SshStoreError> {
        let conn = self.db.conn()?;
        conn.query_row(
            "SELECT hostname, system_path, deployed_at FROM deployments
             WHERE hostname = ?1 ORDER BY id DESC LIMIT 1",
            params![hostname],
            |row| {
                Ok(Deployment {
                    hostname: row.get(0)?,
                    system_path: row.get(1)?,
                    deployed_at: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(SshStoreError::from)
    }

    pub fn list(&self, hostname: &str) -> Result<Vec<Deployment>, SshStoreError> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT hostname, system_path, deployed_at FROM deployments
             WHERE hostname = ?1 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![hostname], |row| {
            Ok(Deployment {
                hostname: row.get(0)?,
                system_path: row.get(1)?,
                deployed_at: row.get(2)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(SshStoreError::from)
    }
}

trait OptionalExt<T> {
    fn optional(self) -> Result<Option<T>, rusqlite::Error>;
}

impl<T> OptionalExt<T> for Result<T, rusqlite::Error> {
    fn optional(self) -> Result<Option<T>, rusqlite::Error> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> DeploymentStore {
        let db = Db::open_in_memory().unwrap();
        DeploymentStore::new(db).unwrap()
    }

    #[test]
    fn record_and_retrieve() {
        let store = test_store();
        store
            .record("host1", "/nix/store/abc-nixos-system")
            .unwrap();
        let latest = store.latest("host1").unwrap().unwrap();
        assert_eq!(latest.hostname, "host1");
        assert_eq!(latest.system_path, "/nix/store/abc-nixos-system");
    }

    #[test]
    fn latest_returns_most_recent() {
        let store = test_store();
        store
            .record("host1", "/nix/store/old-nixos-system")
            .unwrap();
        store
            .record("host1", "/nix/store/new-nixos-system")
            .unwrap();
        let latest = store.latest("host1").unwrap().unwrap();
        assert_eq!(latest.system_path, "/nix/store/new-nixos-system");
    }

    #[test]
    fn no_deployment_returns_none() {
        let store = test_store();
        assert!(store.latest("nonexistent").unwrap().is_none());
    }

    #[test]
    fn list_returns_all_for_host() {
        let store = test_store();
        store.record("host1", "/nix/store/a").unwrap();
        store.record("host1", "/nix/store/b").unwrap();
        store.record("host2", "/nix/store/c").unwrap();
        let list = store.list("host1").unwrap();
        assert_eq!(list.len(), 2);
    }
}
