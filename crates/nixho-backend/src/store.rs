use rusqlite::params;

use nixho_store::Db;

#[derive(Debug, thiserror::Error)]
pub enum BackendStoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("store error: {0}")]
    Store(#[from] nixho_store::StoreError),
}

/// Persistent record of a provisioned customer VM.
#[derive(Debug, Clone)]
pub struct VmRecord {
    pub hostname: String,
    pub domain_name: String,
    pub vm_ipv4: String,
    pub vm_ipv6: String,
    pub tap_device: String,
    pub base_image: String,
    pub overlay_path: String,
    pub created_at: String,
}

#[derive(Clone)]
pub struct BackendStore {
    db: Db,
}

impl BackendStore {
    pub fn new(db: Db) -> Result<Self, BackendStoreError> {
        {
            let conn = db.conn()?;
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS vms (
                    hostname     TEXT PRIMARY KEY,
                    domain_name  TEXT NOT NULL,
                    vm_ipv4      TEXT NOT NULL,
                    vm_ipv6      TEXT NOT NULL DEFAULT '',
                    tap_device   TEXT NOT NULL DEFAULT '',
                    base_image   TEXT NOT NULL,
                    overlay_path TEXT NOT NULL,
                    created_at   TEXT NOT NULL DEFAULT (datetime('now'))
                );",
            )?;
        }
        Ok(Self { db })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert(
        &self,
        hostname: &str,
        domain_name: &str,
        vm_ipv4: &str,
        vm_ipv6: &str,
        tap_device: &str,
        base_image: &str,
        overlay_path: &str,
    ) -> Result<(), BackendStoreError> {
        let conn = self.db.conn()?;
        conn.execute(
            "INSERT INTO vms (hostname, domain_name, vm_ipv4, vm_ipv6, tap_device, base_image, overlay_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(hostname) DO UPDATE SET
                domain_name = excluded.domain_name,
                vm_ipv4 = excluded.vm_ipv4,
                vm_ipv6 = excluded.vm_ipv6,
                tap_device = excluded.tap_device,
                base_image = excluded.base_image,
                overlay_path = excluded.overlay_path",
            params![hostname, domain_name, vm_ipv4, vm_ipv6, tap_device, base_image, overlay_path],
        )?;
        Ok(())
    }

    pub fn get(&self, hostname: &str) -> Result<Option<VmRecord>, BackendStoreError> {
        let conn = self.db.conn()?;
        conn.query_row(
            "SELECT hostname, domain_name, vm_ipv4, vm_ipv6, tap_device, base_image, overlay_path, created_at
             FROM vms WHERE hostname = ?1",
            params![hostname],
            |row| {
                Ok(VmRecord {
                    hostname: row.get(0)?,
                    domain_name: row.get(1)?,
                    vm_ipv4: row.get(2)?,
                    vm_ipv6: row.get(3)?,
                    tap_device: row.get(4)?,
                    base_image: row.get(5)?,
                    overlay_path: row.get(6)?,
                    created_at: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(BackendStoreError::from)
    }

    /// Count the number of provisioned VMs.
    pub fn count(&self) -> Result<u64, BackendStoreError> {
        let conn = self.db.conn()?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM vms", [], |row| row.get(0))?;
        Ok(count as u64)
    }

    /// Get the next available tap device index (max existing index + 1, or 0).
    pub fn next_tap_index(&self) -> Result<u64, BackendStoreError> {
        let conn = self.db.conn()?;
        let max_idx: Option<String> = conn
            .query_row(
                "SELECT tap_device FROM vms ORDER BY rowid DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match max_idx {
            Some(tap) if tap.starts_with("nxh") => {
                let idx: u64 = tap[3..].parse().unwrap_or(0);
                Ok(idx + 1)
            }
            _ => Ok(0),
        }
    }

    pub fn remove(&self, hostname: &str) -> Result<(), BackendStoreError> {
        let conn = self.db.conn()?;
        conn.execute("DELETE FROM vms WHERE hostname = ?1", params![hostname])?;
        Ok(())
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

    fn test_store() -> BackendStore {
        let db = Db::open_in_memory().unwrap();
        BackendStore::new(db).unwrap()
    }

    #[test]
    fn upsert_and_get() {
        let store = test_store();
        store
            .upsert(
                "host1",
                "nixho-host1",
                "10.87.0.1",
                "fd00:1::1:0:0",
                "nxh0",
                "/base.qcow2",
                "/overlay.qcow2",
            )
            .unwrap();
        let record = store.get("host1").unwrap().unwrap();
        assert_eq!(record.hostname, "host1");
        assert_eq!(record.domain_name, "nixho-host1");
        assert_eq!(record.vm_ipv4, "10.87.0.1");
        assert_eq!(record.vm_ipv6, "fd00:1::1:0:0");
        assert_eq!(record.tap_device, "nxh0");
    }

    #[test]
    fn upsert_overwrites() {
        let store = test_store();
        store
            .upsert(
                "host1",
                "nixho-host1",
                "10.87.0.1",
                "fd00:1::1:0:0",
                "nxh0",
                "/base.qcow2",
                "/overlay1.qcow2",
            )
            .unwrap();
        store
            .upsert(
                "host1",
                "nixho-host1",
                "10.87.0.17",
                "fd00:1::2:0:0",
                "nxh1",
                "/base.qcow2",
                "/overlay2.qcow2",
            )
            .unwrap();
        let record = store.get("host1").unwrap().unwrap();
        assert_eq!(record.vm_ipv4, "10.87.0.17");
        assert_eq!(record.vm_ipv6, "fd00:1::2:0:0");
        assert_eq!(record.tap_device, "nxh1");
        assert_eq!(record.overlay_path, "/overlay2.qcow2");
    }

    #[test]
    fn get_nonexistent() {
        let store = test_store();
        assert!(store.get("nope").unwrap().is_none());
    }

    #[test]
    fn remove_works() {
        let store = test_store();
        store
            .upsert(
                "host1",
                "nixho-host1",
                "10.87.0.1",
                "fd00:1::1:0:0",
                "nxh0",
                "/base.qcow2",
                "/overlay.qcow2",
            )
            .unwrap();
        store.remove("host1").unwrap();
        assert!(store.get("host1").unwrap().is_none());
    }

    #[test]
    fn next_tap_index() {
        let store = test_store();
        assert_eq!(store.next_tap_index().unwrap(), 0);
        store
            .upsert(
                "host1",
                "nixho-host1",
                "10.87.0.1",
                "fd00:1::1:0:0",
                "nxh0",
                "/base.qcow2",
                "/overlay.qcow2",
            )
            .unwrap();
        assert_eq!(store.next_tap_index().unwrap(), 1);
        store
            .upsert(
                "host2",
                "nixho-host2",
                "10.87.0.17",
                "fd00:1::2:0:0",
                "nxh5",
                "/base.qcow2",
                "/overlay2.qcow2",
            )
            .unwrap();
        assert_eq!(store.next_tap_index().unwrap(), 6);
    }

    #[test]
    fn count_works() {
        let store = test_store();
        assert_eq!(store.count().unwrap(), 0);
        store
            .upsert(
                "host1",
                "nixho-host1",
                "10.87.0.1",
                "fd00:1::1:0:0",
                "nxh0",
                "/base.qcow2",
                "/overlay.qcow2",
            )
            .unwrap();
        assert_eq!(store.count().unwrap(), 1);
    }
}
