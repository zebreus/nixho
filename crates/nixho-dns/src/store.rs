use std::net::{Ipv4Addr, Ipv6Addr};

use nixho_config::Ipv6Prefix;
use nixho_store::Db;

use crate::allocator;

#[derive(Debug, Clone)]
pub struct NameRecord {
    pub name: String,
    pub ipv6_prefix_index: u64,
    pub ipv6_addr: Ipv6Addr,
    pub ipv4_addr: Option<Ipv4Addr>,
    pub created_at: String,
}

#[derive(Debug, thiserror::Error)]
pub enum DnsStoreError {
    #[error("store error: {0}")]
    Store(#[from] nixho_store::StoreError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("address pool exhausted")]
    PoolExhausted,
    #[error("name not found: {0}")]
    NotFound(String),
}

/// DNS-specific storage layer that manages the `dns_names` table.
#[derive(Clone)]
pub struct DnsStore {
    db: Db,
    prefix: Ipv6Prefix,
}

impl DnsStore {
    pub fn new(db: Db, prefix: Ipv6Prefix) -> Result<Self, DnsStoreError> {
        {
            let conn = db.conn()?;
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS dns_names (
                    name            TEXT    PRIMARY KEY,
                    prefix_index    INTEGER NOT NULL UNIQUE,
                    ipv4_addr       TEXT,
                    created_at      TEXT    NOT NULL DEFAULT (datetime('now'))
                )",
            )?;
        }
        Ok(Self { db, prefix })
    }

    /// Look up or allocate an IPv6 /96 for the given name.
    /// Allocation is idempotent: repeated calls for the same name return the
    /// same record.
    pub fn get_or_allocate(&self, name: &str) -> Result<NameRecord, DnsStoreError> {
        let conn = self.db.conn()?;

        if let Some(rec) = Self::query_by_name(&conn, name, &self.prefix)? {
            return Ok(rec);
        }

        let next_index: u64 = conn
            .query_row(
                "SELECT COALESCE(MAX(prefix_index) + 1, 0) FROM dns_names",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|v| v as u64)?;

        let max_index = max_index_for_prefix(&self.prefix);
        if next_index > max_index {
            return Err(DnsStoreError::PoolExhausted);
        }

        conn.execute(
            "INSERT INTO dns_names (name, prefix_index) VALUES (?1, ?2)",
            rusqlite::params![name, next_index as i64],
        )?;

        Self::query_by_name(&conn, name, &self.prefix)?
            .ok_or_else(|| DnsStoreError::NotFound(name.to_string()))
    }

    /// Assign an IPv4 address to an existing name.
    pub fn set_ipv4(&self, name: &str, addr: Ipv4Addr) -> Result<NameRecord, DnsStoreError> {
        let conn = self.db.conn()?;
        let updated = conn.execute(
            "UPDATE dns_names SET ipv4_addr = ?1 WHERE name = ?2",
            rusqlite::params![addr.to_string(), name],
        )?;
        if updated == 0 {
            return Err(DnsStoreError::NotFound(name.to_string()));
        }
        Self::query_by_name(&conn, name, &self.prefix)?
            .ok_or_else(|| DnsStoreError::NotFound(name.to_string()))
    }

    /// Look up a name by its exact name.
    pub fn get_record(&self, name: &str) -> Result<Option<NameRecord>, DnsStoreError> {
        let conn = self.db.conn()?;
        Self::query_by_name(&conn, name, &self.prefix)
    }

    /// Reverse-lookup: find the name that owns the given IPv6 address.
    /// Only matches the base address of allocated /96 blocks.
    pub fn reverse_lookup_v6(&self, addr: Ipv6Addr) -> Result<Option<String>, DnsStoreError> {
        let index = match allocator::extract_index(&self.prefix, addr) {
            Some(idx) if allocator::is_base_of_block(&self.prefix, addr) => idx,
            _ => return Ok(None),
        };
        let conn = self.db.conn()?;
        let result = conn.query_row(
            "SELECT name FROM dns_names WHERE prefix_index = ?1",
            [index as i64],
            |r| r.get::<_, String>(0),
        );
        match result {
            Ok(name) => Ok(Some(name)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Reverse-lookup by IPv4 address.
    pub fn reverse_lookup_v4(&self, addr: Ipv4Addr) -> Result<Option<String>, DnsStoreError> {
        let conn = self.db.conn()?;
        let result = conn.query_row(
            "SELECT name FROM dns_names WHERE ipv4_addr = ?1",
            [addr.to_string()],
            |r| r.get::<_, String>(0),
        );
        match result {
            Ok(name) => Ok(Some(name)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// List all name records.
    pub fn list_all(&self) -> Result<Vec<NameRecord>, DnsStoreError> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT name, prefix_index, ipv4_addr, created_at FROM dns_names ORDER BY prefix_index",
        )?;
        let rows = stmt.query_map([], |row| {
            let name: String = row.get(0)?;
            let prefix_index: i64 = row.get(1)?;
            let ipv4_str: Option<String> = row.get(2)?;
            let created_at: String = row.get(3)?;
            Ok((name, prefix_index as u64, ipv4_str, created_at))
        })?;
        let mut records = Vec::new();
        for row in rows {
            let (name, prefix_index, ipv4_str, created_at) = row?;
            records.push(NameRecord {
                name,
                ipv6_addr: allocator::compute_address(&self.prefix, prefix_index),
                ipv6_prefix_index: prefix_index,
                ipv4_addr: ipv4_str.and_then(|s| s.parse().ok()),
                created_at,
            });
        }
        Ok(records)
    }

    pub fn prefix(&self) -> &Ipv6Prefix {
        &self.prefix
    }

    fn query_by_name(
        conn: &rusqlite::Connection,
        name: &str,
        prefix: &Ipv6Prefix,
    ) -> Result<Option<NameRecord>, DnsStoreError> {
        let result = conn.query_row(
            "SELECT prefix_index, ipv4_addr, created_at FROM dns_names WHERE name = ?1",
            [name],
            |row| {
                let prefix_index: i64 = row.get(0)?;
                let ipv4_str: Option<String> = row.get(1)?;
                let created_at: String = row.get(2)?;
                Ok((prefix_index as u64, ipv4_str, created_at))
            },
        );
        match result {
            Ok((prefix_index, ipv4_str, created_at)) => Ok(Some(NameRecord {
                name: name.to_string(),
                ipv6_addr: allocator::compute_address(prefix, prefix_index),
                ipv6_prefix_index: prefix_index,
                ipv4_addr: ipv4_str.and_then(|s| s.parse().ok()),
                created_at,
            })),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

fn max_index_for_prefix(prefix: &Ipv6Prefix) -> u64 {
    let bits = prefix.index_bits();
    if bits == 0 {
        0
    } else if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix64() -> Ipv6Prefix {
        Ipv6Prefix::new("fd00:1::".parse().unwrap(), 64, 96).unwrap()
    }

    fn test_store() -> DnsStore {
        let db = Db::open_in_memory().unwrap();
        DnsStore::new(db, prefix64()).unwrap()
    }

    #[test]
    fn allocate_first_name() {
        let store = test_store();
        let rec = store.get_or_allocate("host1").unwrap();
        assert_eq!(rec.name, "host1");
        assert_eq!(rec.ipv6_prefix_index, 0);
        assert_eq!(rec.ipv6_addr, Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 0, 0, 0));
        assert!(rec.ipv4_addr.is_none());
    }

    #[test]
    fn allocate_is_idempotent() {
        let store = test_store();
        let r1 = store.get_or_allocate("host1").unwrap();
        let r2 = store.get_or_allocate("host1").unwrap();
        assert_eq!(r1.ipv6_addr, r2.ipv6_addr);
        assert_eq!(r1.ipv6_prefix_index, r2.ipv6_prefix_index);
    }

    #[test]
    fn different_names_get_different_addresses() {
        let store = test_store();
        let r1 = store.get_or_allocate("host1").unwrap();
        let r2 = store.get_or_allocate("host2").unwrap();
        assert_ne!(r1.ipv6_addr, r2.ipv6_addr);
        assert_ne!(r1.ipv6_prefix_index, r2.ipv6_prefix_index);
    }

    #[test]
    fn sequential_indices() {
        let store = test_store();
        for i in 0..10u64 {
            let rec = store.get_or_allocate(&format!("host{i}")).unwrap();
            assert_eq!(rec.ipv6_prefix_index, i);
        }
    }

    #[test]
    fn reverse_lookup_v6_works() {
        let store = test_store();
        let rec = store.get_or_allocate("myhost").unwrap();
        let found = store.reverse_lookup_v6(rec.ipv6_addr).unwrap();
        assert_eq!(found.as_deref(), Some("myhost"));
    }

    #[test]
    fn reverse_lookup_v6_unknown() {
        let store = test_store();
        let unknown = Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 99, 0, 0);
        assert_eq!(store.reverse_lookup_v6(unknown).unwrap(), None);
    }

    #[test]
    fn reverse_lookup_v6_non_base_address() {
        let store = test_store();
        store.get_or_allocate("myhost").unwrap();
        let non_base = Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 0, 0, 1);
        assert_eq!(store.reverse_lookup_v6(non_base).unwrap(), None);
    }

    #[test]
    fn set_ipv4_and_lookup() {
        let store = test_store();
        store.get_or_allocate("webserver").unwrap();
        let updated = store
            .set_ipv4("webserver", Ipv4Addr::new(192, 168, 1, 100))
            .unwrap();
        assert_eq!(updated.ipv4_addr, Some(Ipv4Addr::new(192, 168, 1, 100)));
        let found = store
            .reverse_lookup_v4(Ipv4Addr::new(192, 168, 1, 100))
            .unwrap();
        assert_eq!(found.as_deref(), Some("webserver"));
    }

    #[test]
    fn set_ipv4_nonexistent_name() {
        let store = test_store();
        let err = store
            .set_ipv4("ghost", Ipv4Addr::new(10, 0, 0, 1))
            .unwrap_err();
        assert!(matches!(err, DnsStoreError::NotFound(_)));
    }

    #[test]
    fn get_record_found_and_missing() {
        let store = test_store();
        assert!(store.get_record("nope").unwrap().is_none());
        store.get_or_allocate("exists").unwrap();
        assert!(store.get_record("exists").unwrap().is_some());
    }

    #[test]
    fn list_all_returns_ordered() {
        let store = test_store();
        store.get_or_allocate("beta").unwrap();
        store.get_or_allocate("alpha").unwrap();
        store.get_or_allocate("gamma").unwrap();
        let all = store.list_all().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name, "beta");
        assert_eq!(all[1].name, "alpha");
        assert_eq!(all[2].name, "gamma");
    }

    #[test]
    fn store_with_48_prefix() {
        let prefix = Ipv6Prefix::new("2001:db8:abcd::".parse().unwrap(), 48, 96).unwrap();
        let db = Db::open_in_memory().unwrap();
        let store = DnsStore::new(db, prefix).unwrap();
        let r1 = store.get_or_allocate("wide1").unwrap();
        let r2 = store.get_or_allocate("wide2").unwrap();
        assert_ne!(r1.ipv6_addr, r2.ipv6_addr);
        assert!(r1.ipv6_addr.to_string().starts_with("2001:db8:abcd:"));
    }
}
