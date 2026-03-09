pub mod allocator;
pub mod handler;
pub mod store;

pub use handler::NixhoDnsHandler;
pub use store::{DnsStore, DnsStoreError, NameRecord};

use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::time::Duration;

use hickory_server::ServerFuture;
use hickory_server::proto::rr::Name;
use nixho_config::DnsConfig;

/// High-level DNS service: owns the store and can serve DNS or provide a Rust API.
pub struct DnsService {
    store: DnsStore,
    config: DnsConfig,
}

impl DnsService {
    pub fn new(db: nixho_store::Db, config: DnsConfig) -> Result<Self, DnsStoreError> {
        let store = DnsStore::new(db, config.prefix)?;
        Ok(Self { store, config })
    }

    /// Start serving DNS on the configured address (blocks until shutdown).
    pub async fn serve(&self) -> Result<(), Box<dyn std::error::Error>> {
        let zone = fqdn(&self.config.zone)?;
        let handler = NixhoDnsHandler::new(self.store.clone(), zone);

        let listen = self.config.listen;
        let udp = tokio::net::UdpSocket::bind(listen)
            .await
            .map_err(|e| format!("failed to bind DNS UDP socket on {listen}: {e}"))?;
        let tcp = tokio::net::TcpListener::bind(listen)
            .await
            .map_err(|e| format!("failed to bind DNS TCP socket on {listen}: {e}"))?;

        tracing::info!(
            listen = %listen,
            zone = %self.config.zone,
            prefix = %self.config.prefix.addr,
            prefix_len = self.config.prefix.prefix_len,
            "starting DNS server"
        );

        let mut server = ServerFuture::new(handler);
        server.register_socket(udp);
        server.register_listener(tcp, Duration::from_secs(5));
        server.block_until_done().await?;
        Ok(())
    }

    // --- Rust API for querying mappings ---

    pub fn get_or_allocate(&self, name: &str) -> Result<NameRecord, DnsStoreError> {
        self.store.get_or_allocate(name)
    }

    pub fn get_record(&self, name: &str) -> Result<Option<NameRecord>, DnsStoreError> {
        self.store.get_record(name)
    }

    pub fn set_ipv4(&self, name: &str, addr: Ipv4Addr) -> Result<NameRecord, DnsStoreError> {
        self.store.set_ipv4(name, addr)
    }

    pub fn reverse_lookup_v6(&self, addr: Ipv6Addr) -> Result<Option<String>, DnsStoreError> {
        self.store.reverse_lookup_v6(addr)
    }

    pub fn reverse_lookup_v4(&self, addr: Ipv4Addr) -> Result<Option<String>, DnsStoreError> {
        self.store.reverse_lookup_v4(addr)
    }

    pub fn list_all(&self) -> Result<Vec<NameRecord>, DnsStoreError> {
        self.store.list_all()
    }

    pub fn store(&self) -> &DnsStore {
        &self.store
    }
}

/// Ensure a zone string becomes a fully-qualified DNS Name (trailing dot).
fn fqdn(zone: &str) -> Result<Name, hickory_server::proto::ProtoError> {
    if zone.ends_with('.') {
        Name::from_str(zone)
    } else {
        Name::from_str(&format!("{zone}."))
    }
}
