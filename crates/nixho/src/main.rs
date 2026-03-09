use clap::Parser;
use nixho_config::{Command, Config};

/// nixho – NixOS deployment and provisioning tool
///
/// All configuration is via environment variables.
/// No CLI arguments are accepted (use --help to see available env vars).
#[derive(Parser)]
#[command(
    name = "nixho",
    version,
    after_help = "\
ENVIRONMENT VARIABLES:
  NIXHO_COMMAND                  Command to run: 'serve' (default) or 'set-ipv4'
  NIXHO_DB                       Path to SQLite database [default: ./nixho.db]
  NIXHO_IPV4_HOST_ADDRESS        Host's own IPv4 address (optional, for DNS apex A record)
  NIXHO_IPV6_HOST_ADDRESS        Host's own IPv6 address (optional, for DNS apex AAAA record)
  NIXHO_ZONE                     DNS zone name [default: nixho.st]
  NIXHO_IPV6_PREFIX              IPv6 prefix address (e.g. fd00:1::) (required)
  NIXHO_IPV6_PREFIX_LEN          IPv6 prefix length (e.g. 64) (required)
  NIXHO_IPV6_PREFIX_CUSTOMER_LEN Per-customer IPv6 block length (e.g. 96) (required)
  NIXHO_DNS_PORT                 DNS port [default: 53]
  NIXHO_SSH_PORT                 SSH port [default: 22]
  NIXHO_LIBVIRT_URI              Libvirt connection URI [default: qemu:///system]
  NIXHO_BASE_IMAGE               Path to base NixOS qcow2 image [default: /var/lib/nixho/base.qcow2]
  NIXHO_VM_MEMORY_KIB            VM memory in KiB [default: 1048576]
  NIXHO_VM_VCPUS                 VM vCPU count [default: 1]
  NIXHO_UPLINK_IFACE             Network interface for proxy NDP [default: eth1]
  NIXHO_IPV4_PREFIX              IPv4 prefix address for customer VMs (e.g. 10.87.0.0)
  NIXHO_IPV4_PREFIX_LEN          IPv4 prefix length (e.g. 16)
  NIXHO_IPV4_PREFIX_CUSTOMER_LEN IPv4 per-customer prefix length (e.g. 28)
  NIXHO_IPV4_INTERNAL_PREFIX     Internal IPv4 prefix for tap links (required, e.g. 192.168.2.0)
  NIXHO_IPV4_INTERNAL_PREFIX_LEN Internal IPv4 prefix length (required, e.g. 24)
  NIXHO_IPV4_NAME                Name to assign IPv4 to (required for set-ipv4)
  NIXHO_IPV4_ADDR                IPv4 address to assign (required for set-ipv4)"
)]
struct Cli {}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env()?;
    let db = nixho_store::Db::open(&config.db_path)?;
    tracing::info!(path = %config.db_path.display(), "opened database");

    match config.command {
        Command::Serve => {
            let dns_service = nixho_dns::DnsService::new(db.clone(), config.dns)?;

            // Create the libvirt backend
            let ipv6_customer_len = dns_service.store().prefix().customer_len;
            let backend_config = nixho_backend::libvirt::LibvirtConfig {
                uri: config.backend.libvirt_uri,
                base_image: config.backend.base_image.clone(),
                state_dir: config.backend.state_dir,
                memory_kib: config.backend.memory_kib,
                vcpus: config.backend.vcpus,
                uplink_interface: config.backend.uplink_interface,
                ipv4_prefix: config.backend.ipv4_prefix,
                ipv4_internal_prefix: config.backend.ipv4_internal_prefix,
                ipv4_internal_prefix_len: config.backend.ipv4_internal_prefix_len,
                ipv6_customer_len,
            };
            let backend_store = nixho_backend::store::BackendStore::new(db.clone())?;
            let backend = std::sync::Arc::new(nixho_backend::libvirt::LibvirtBackend::new(
                backend_config,
                backend_store,
            ));

            let ssh_service = nixho_ssh::SshService::new(
                db,
                dns_service.store().clone(),
                config.ssh,
                backend,
                config.backend.base_image.display().to_string(),
            )?;

            tokio::try_join!(dns_service.serve(), ssh_service.serve())?;
            Ok(())
        }
        Command::SetIpv4 { name, addr } => {
            let service = nixho_dns::DnsService::new(db, config.dns)?;
            let record = service.set_ipv4(&name, addr)?;
            tracing::info!(
                name = %record.name,
                ipv6 = %record.ipv6_addr,
                ipv4 = ?record.ipv4_addr,
                "updated IPv4 address"
            );
            Ok(())
        }
    }
}
