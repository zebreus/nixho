pub mod command;
pub mod deployments;
pub mod handler;
pub mod store;

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use nixho_backend::Backend;
use nixho_config::SshConfig;
use nixho_dns::DnsStore;
use russh::MethodKind;
use russh::keys::Algorithm;
use russh::server::Config;

use crate::deployments::DeploymentStore;
use crate::handler::NixhoSshHandler;
use crate::store::SshStore;

pub struct SshService {
    ssh_store: SshStore,
    deployment_store: DeploymentStore,
    dns_store: DnsStore,
    config: SshConfig,
    backend: Arc<dyn Backend>,
    base_image: String,
}

impl SshService {
    pub fn new(
        db: nixho_store::Db,
        dns_store: DnsStore,
        config: SshConfig,
        backend: Arc<dyn Backend>,
        base_image: String,
    ) -> Result<Self, store::SshStoreError> {
        let ssh_store = SshStore::new(db.clone())?;
        let deployment_store = DeploymentStore::new(db)?;
        Ok(Self {
            ssh_store,
            deployment_store,
            dns_store,
            config,
            backend,
            base_image,
        })
    }

    pub async fn serve(&self) -> Result<(), Box<dyn std::error::Error>> {
        let listen = self.config.listen;
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .map_err(|e| format!("failed to bind SSH TCP socket on {listen}: {e}"))?;
        tracing::info!(listen = %listen, "starting SSH server");

        loop {
            let (stream, peer_addr) = listener.accept().await?;
            let local_addr = stream.local_addr()?;

            let hostname = self.resolve_hostname(local_addr.ip());
            tracing::info!(%peer_addr, %local_addr, ?hostname, "new SSH connection");

            let host_key = match &hostname {
                Some(name) => self.ssh_store.get_or_create_host_key(name)?,
                None => {
                    russh::keys::PrivateKey::random(&mut rand::thread_rng(), Algorithm::Ed25519)
                        .map_err(|e| store::SshStoreError::Key(e.to_string()))?
                }
            };

            let mut methods = russh::MethodSet::empty();
            methods.push(MethodKind::PublicKey);

            let config = Arc::new(Config {
                keys: vec![host_key],
                auth_rejection_time: std::time::Duration::from_secs(0),
                methods,
                ..Config::default()
            });

            let handler = NixhoSshHandler::new(
                hostname,
                self.ssh_store.clone(),
                self.deployment_store.clone(),
                self.dns_store.clone(),
                self.backend.clone(),
                self.base_image.clone(),
            );

            tokio::spawn(async move {
                if let Err(e) = russh::server::run_stream(config, stream, handler).await {
                    tracing::warn!(%peer_addr, %e, "SSH session error");
                }
            });
        }
    }

    fn resolve_hostname(&self, ip: IpAddr) -> Option<String> {
        match ip {
            IpAddr::V6(v6) => self.resolve_v6(v6),
            IpAddr::V4(_) => None,
        }
    }

    fn resolve_v6(&self, addr: Ipv6Addr) -> Option<String> {
        self.dns_store.reverse_lookup_v6(addr).ok().flatten()
    }
}
