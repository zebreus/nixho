use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("required environment variable {0} is not set")]
    MissingEnv(&'static str),
    #[error("invalid value for {var}: {reason}")]
    InvalidValue { var: &'static str, reason: String },
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_required(key: &'static str) -> Result<String, ConfigError> {
    std::env::var(key).map_err(|_| ConfigError::MissingEnv(key))
}

// --- Environment variable names ---

pub const NIXHO_COMMAND: &str = "NIXHO_COMMAND";
pub const NIXHO_DB: &str = "NIXHO_DB";
pub const NIXHO_DNS_ZONE: &str = "NIXHO_DNS_ZONE";
pub const NIXHO_DNS_PREFIX: &str = "NIXHO_DNS_PREFIX";
pub const NIXHO_DNS_LISTEN: &str = "NIXHO_DNS_LISTEN";
pub const NIXHO_DNS_PORT: &str = "NIXHO_DNS_PORT";
pub const NIXHO_IPV4_NAME: &str = "NIXHO_IPV4_NAME";
pub const NIXHO_IPV4_ADDR: &str = "NIXHO_IPV4_ADDR";
pub const NIXHO_SSH_LISTEN: &str = "NIXHO_SSH_LISTEN";
pub const NIXHO_SSH_PORT: &str = "NIXHO_SSH_PORT";
pub const NIXHO_LIBVIRT_URI: &str = "NIXHO_LIBVIRT_URI";
pub const NIXHO_BASE_IMAGE: &str = "NIXHO_BASE_IMAGE";
pub const NIXHO_VM_MEMORY_KIB: &str = "NIXHO_VM_MEMORY_KIB";
pub const NIXHO_VM_VCPUS: &str = "NIXHO_VM_VCPUS";
pub const NIXHO_UPLINK_IFACE: &str = "NIXHO_UPLINK_IFACE";

// --- IPv6 prefix with CIDR length ---

/// A parsed IPv6 network prefix (e.g. `fd00:1::/48`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv6Prefix {
    pub addr: Ipv6Addr,
    pub len: u8,
}

impl Ipv6Prefix {
    /// Parse a CIDR string like `fd00:1::/48`. The prefix length must be
    /// between 1 and 96 inclusive (names always get /96 subnets).
    pub fn parse(s: &str) -> Result<Self, String> {
        let (addr_str, len_str) = s
            .rsplit_once('/')
            .ok_or_else(|| format!("expected CIDR notation (e.g. fd00:1::/64), got: {s}"))?;
        let addr: Ipv6Addr = addr_str
            .parse()
            .map_err(|e| format!("invalid IPv6 address '{addr_str}': {e}"))?;
        let len: u8 = len_str
            .parse()
            .map_err(|e| format!("invalid prefix length '{len_str}': {e}"))?;
        if len == 0 || len > 96 {
            return Err(format!(
                "prefix length must be between 1 and 96 (names get /96 subnets), got /{len}"
            ));
        }
        // Verify the host bits of the address below the prefix are zero
        let addr_u128 = u128::from(addr);
        let host_bits = 128 - len as u32;
        let mask = if host_bits >= 128 {
            0
        } else {
            !0u128 >> (128 - host_bits)
        };
        if addr_u128 & mask != 0 {
            return Err(format!(
                "address {addr} has bits set below the /{len} prefix boundary"
            ));
        }
        Ok(Self { addr, len })
    }

    /// Number of bits available for allocation indices (between prefix and /96).
    pub fn index_bits(&self) -> u32 {
        96 - self.len as u32
    }
}

// --- DNS configuration ---

#[derive(Debug, Clone)]
pub struct DnsConfig {
    pub zone: String,
    pub prefix: Ipv6Prefix,
    pub listen: SocketAddr,
}

// --- SSH configuration ---

#[derive(Debug, Clone)]
pub struct SshConfig {
    pub listen: SocketAddr,
}

// --- Backend configuration ---

#[derive(Debug, Clone)]
pub struct BackendConfig {
    pub libvirt_uri: String,
    pub base_image: std::path::PathBuf,
    pub state_dir: std::path::PathBuf,
    pub memory_kib: u64,
    pub vcpus: u32,
    pub uplink_interface: String,
}

// --- Top-level commands ---

#[derive(Debug, Clone)]
pub enum Command {
    Serve,
    SetIpv4 { name: String, addr: Ipv4Addr },
}

// --- Aggregate config ---

#[derive(Debug, Clone)]
pub struct Config {
    pub command: Command,
    pub db_path: PathBuf,
    pub dns: DnsConfig,
    pub ssh: SshConfig,
    pub backend: BackendConfig,
}

impl Config {
    /// Build configuration entirely from environment variables.
    pub fn from_env() -> Result<Self, ConfigError> {
        let command_str = env_or(NIXHO_COMMAND, "serve");
        let db_path = PathBuf::from(env_or(NIXHO_DB, "./nixho.db"));

        let prefix_str = env_required(NIXHO_DNS_PREFIX)?;
        let prefix =
            Ipv6Prefix::parse(&prefix_str).map_err(|reason| ConfigError::InvalidValue {
                var: NIXHO_DNS_PREFIX,
                reason,
            })?;

        let zone = env_or(NIXHO_DNS_ZONE, "nixho.st");
        let listen_addr = env_or(NIXHO_DNS_LISTEN, "::");
        let port: u16 =
            env_or(NIXHO_DNS_PORT, "53")
                .parse()
                .map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_DNS_PORT,
                    reason: format!("{e}"),
                })?;

        let listen: SocketAddr = format!("[{listen_addr}]:{port}")
            .parse()
            .or_else(|_| format!("{listen_addr}:{port}").parse())
            .map_err(|e| ConfigError::InvalidValue {
                var: NIXHO_DNS_LISTEN,
                reason: format!("{e}"),
            })?;

        let dns = DnsConfig {
            zone,
            prefix,
            listen,
        };

        let ssh_listen_addr = env_or(NIXHO_SSH_LISTEN, "::");
        let ssh_port: u16 =
            env_or(NIXHO_SSH_PORT, "22")
                .parse()
                .map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_SSH_PORT,
                    reason: format!("{e}"),
                })?;

        let ssh_listen: SocketAddr = format!("[{ssh_listen_addr}]:{ssh_port}")
            .parse()
            .or_else(|_| format!("{ssh_listen_addr}:{ssh_port}").parse())
            .map_err(|e| ConfigError::InvalidValue {
                var: NIXHO_SSH_LISTEN,
                reason: format!("{e}"),
            })?;

        let ssh = SshConfig { listen: ssh_listen };

        let libvirt_uri = env_or(NIXHO_LIBVIRT_URI, "qemu:///system");
        let base_image = PathBuf::from(env_or(NIXHO_BASE_IMAGE, "/var/lib/nixho/base.qcow2"));
        let state_dir = PathBuf::from(format!(
            "{}/vms",
            env_or(NIXHO_DB, "./nixho.db").trim_end_matches(".db")
        ));
        let vm_memory_kib: u64 = env_or(NIXHO_VM_MEMORY_KIB, "1048576")
            .parse()
            .map_err(|e| ConfigError::InvalidValue {
                var: NIXHO_VM_MEMORY_KIB,
                reason: format!("{e}"),
            })?;
        let vm_vcpus: u32 =
            env_or(NIXHO_VM_VCPUS, "1")
                .parse()
                .map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_VM_VCPUS,
                    reason: format!("{e}"),
                })?;
        let uplink_interface = env_or(NIXHO_UPLINK_IFACE, "eth1");

        let backend = BackendConfig {
            libvirt_uri,
            base_image,
            state_dir,
            memory_kib: vm_memory_kib,
            vcpus: vm_vcpus,
            uplink_interface,
        };

        let command = match command_str.as_str() {
            "serve" => Command::Serve,
            "set-ipv4" => {
                let name = env_required(NIXHO_IPV4_NAME)?;
                let addr_str = env_required(NIXHO_IPV4_ADDR)?;
                let addr: Ipv4Addr = addr_str.parse().map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_IPV4_ADDR,
                    reason: format!("{e}"),
                })?;
                Command::SetIpv4 { name, addr }
            }
            other => {
                return Err(ConfigError::InvalidValue {
                    var: NIXHO_COMMAND,
                    reason: format!("expected 'serve' or 'set-ipv4', got '{other}'"),
                });
            }
        };

        Ok(Config {
            command,
            db_path,
            dns,
            ssh,
            backend,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cidr_64() {
        let p = Ipv6Prefix::parse("fd00:1::/64").unwrap();
        assert_eq!(p.addr, Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 0, 0, 0));
        assert_eq!(p.len, 64);
        assert_eq!(p.index_bits(), 32);
    }

    #[test]
    fn parse_cidr_48() {
        let p = Ipv6Prefix::parse("2001:db8:abcd::/48").unwrap();
        assert_eq!(p.addr, Ipv6Addr::new(0x2001, 0xdb8, 0xabcd, 0, 0, 0, 0, 0));
        assert_eq!(p.len, 48);
        assert_eq!(p.index_bits(), 48);
    }

    #[test]
    fn parse_cidr_96() {
        let p = Ipv6Prefix::parse("fd00:1:2:3:4:5::/96").unwrap();
        assert_eq!(p.len, 96);
        assert_eq!(p.index_bits(), 0);
    }

    #[test]
    fn parse_cidr_no_slash() {
        assert!(Ipv6Prefix::parse("fd00:1::").is_err());
    }

    #[test]
    fn parse_cidr_too_large() {
        assert!(Ipv6Prefix::parse("fd00:1::/128").is_err());
        assert!(Ipv6Prefix::parse("fd00:1::/97").is_err());
    }

    #[test]
    fn parse_cidr_zero() {
        assert!(Ipv6Prefix::parse("::/0").is_err());
    }

    #[test]
    fn parse_cidr_host_bits_set() {
        assert!(Ipv6Prefix::parse("fd00:1::1/64").is_err());
    }
}
