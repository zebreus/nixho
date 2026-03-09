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
pub const NIXHO_IPV4_HOST_ADDRESS: &str = "NIXHO_IPV4_HOST_ADDRESS";
pub const NIXHO_IPV6_HOST_ADDRESS: &str = "NIXHO_IPV6_HOST_ADDRESS";
pub const NIXHO_ZONE: &str = "NIXHO_ZONE";
pub const NIXHO_IPV6_PREFIX: &str = "NIXHO_IPV6_PREFIX";
pub const NIXHO_IPV6_PREFIX_LEN: &str = "NIXHO_IPV6_PREFIX_LEN";
pub const NIXHO_IPV6_PREFIX_CUSTOMER_LEN: &str = "NIXHO_IPV6_PREFIX_CUSTOMER_LEN";
pub const NIXHO_DNS_PORT: &str = "NIXHO_DNS_PORT";
pub const NIXHO_IPV4_NAME: &str = "NIXHO_IPV4_NAME";
pub const NIXHO_IPV4_ADDR: &str = "NIXHO_IPV4_ADDR";
pub const NIXHO_IPV4_PREFIX: &str = "NIXHO_IPV4_PREFIX";
pub const NIXHO_IPV4_PREFIX_LEN: &str = "NIXHO_IPV4_PREFIX_LEN";
pub const NIXHO_IPV4_PREFIX_CUSTOMER_LEN: &str = "NIXHO_IPV4_PREFIX_CUSTOMER_LEN";
pub const NIXHO_IPV4_INTERNAL_PREFIX: &str = "NIXHO_IPV4_INTERNAL_PREFIX";
pub const NIXHO_IPV4_INTERNAL_PREFIX_LEN: &str = "NIXHO_IPV4_INTERNAL_PREFIX_LEN";
pub const NIXHO_SSH_PORT: &str = "NIXHO_SSH_PORT";
pub const NIXHO_LIBVIRT_URI: &str = "NIXHO_LIBVIRT_URI";
pub const NIXHO_BASE_IMAGE: &str = "NIXHO_BASE_IMAGE";
pub const NIXHO_VM_MEMORY_KIB: &str = "NIXHO_VM_MEMORY_KIB";
pub const NIXHO_VM_VCPUS: &str = "NIXHO_VM_VCPUS";
pub const NIXHO_UPLINK_IFACE: &str = "NIXHO_UPLINK_IFACE";

// --- IPv6 prefix with prefix length and customer length ---

/// A parsed IPv6 network prefix with configurable customer block size.
///
/// For example, `fd00:1::` with `prefix_len = 64` and `customer_len = 96`
/// means customer blocks are /96 subnets allocated from within `fd00:1::/64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv6Prefix {
    pub addr: Ipv6Addr,
    /// The network prefix length (e.g. 64 for a /64).
    pub prefix_len: u8,
    /// The per-customer block length (e.g. 96 means each customer gets a /96).
    pub customer_len: u8,
}

impl Ipv6Prefix {
    /// Construct and validate an IPv6 prefix.
    ///
    /// - `prefix_len` must be >= 1
    /// - `customer_len` must be > `prefix_len` and <= 128
    /// - The address must not have bits set below the prefix boundary.
    pub fn new(addr: Ipv6Addr, prefix_len: u8, customer_len: u8) -> Result<Self, String> {
        if prefix_len == 0 {
            return Err("prefix length must be >= 1".to_string());
        }
        if customer_len <= prefix_len {
            return Err(format!(
                "customer prefix length ({customer_len}) must be greater than prefix length ({prefix_len})"
            ));
        }
        if customer_len > 128 {
            return Err(format!(
                "customer prefix length must be <= 128, got {customer_len}"
            ));
        }
        // Verify the host bits of the address below the prefix are zero
        let addr_u128 = u128::from(addr);
        let host_bits = 128 - prefix_len as u32;
        let mask = if host_bits >= 128 {
            0
        } else {
            !0u128 >> (128 - host_bits)
        };
        if addr_u128 & mask != 0 {
            return Err(format!(
                "address {addr} has bits set below the /{prefix_len} prefix boundary"
            ));
        }
        Ok(Self {
            addr,
            prefix_len,
            customer_len,
        })
    }

    /// Number of bits available for allocation indices
    /// (between prefix_len and customer_len).
    pub fn index_bits(&self) -> u32 {
        (self.customer_len - self.prefix_len) as u32
    }
}

// --- IPv4 prefix with prefix and customer lengths ---

/// A parsed IPv4 customer prefix (e.g. `10.87.0.0` with prefix /16 and
/// customer /28). The prefix defines the overall address pool,
/// and each customer VM gets a /`customer_len` subnet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Prefix {
    /// Base address of the IPv4 prefix (e.g. `10.87.0.0`).
    pub addr: Ipv4Addr,
    /// Overall prefix length (e.g. 16 for `10.87.0.0/16`).
    pub prefix_len: u8,
    /// Per-customer prefix length (e.g. 28 for /28 subnets).
    pub customer_len: u8,
}

impl Ipv4Prefix {
    /// Construct and validate an IPv4 prefix from an address, prefix
    /// length, and per-customer prefix length.
    pub fn new(addr: Ipv4Addr, prefix_len: u8, customer_len: u8) -> Result<Self, String> {
        if prefix_len == 0 || prefix_len > 30 {
            return Err(format!("prefix length must be 1..30, got /{prefix_len}"));
        }
        if customer_len <= prefix_len || customer_len > 30 {
            return Err(format!(
                "customer prefix length must be >/{prefix_len} and <=30, got /{customer_len}"
            ));
        }
        // Verify the host bits below the prefix are zero
        let addr_u32 = u32::from(addr);
        let host_mask = if prefix_len >= 32 {
            0
        } else {
            !0u32 >> prefix_len
        };
        if addr_u32 & host_mask != 0 {
            return Err(format!(
                "address {addr} has bits set below the /{prefix_len} prefix boundary"
            ));
        }
        Ok(Self {
            addr,
            prefix_len,
            customer_len,
        })
    }

    /// Number of bits available for allocation indices (between prefix
    /// and customer prefix). Each customer gets a /customer_len subnet.
    pub fn index_bits(&self) -> u32 {
        (self.customer_len - self.prefix_len) as u32
    }

    /// Compute the customer IPv4 subnet base address for a given allocation
    /// index. The index occupies bits between prefix_len and customer_len.
    pub fn customer_addr(&self, index: u64) -> Ipv4Addr {
        let base = u32::from(self.addr);
        let shift = 32 - self.customer_len as u32;
        let offset = (index as u32) << shift;
        Ipv4Addr::from(base | offset)
    }

    /// Maximum allocation index (exclusive) for this prefix.
    pub fn max_index(&self) -> u64 {
        1u64 << self.index_bits()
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
    /// IPv4 prefix for customer VM addresses (DNAT/SNAT — transparent to VM).
    pub ipv4_prefix: Option<Ipv4Prefix>,
    /// Internal IPv4 prefix shared across all taps (e.g. 192.168.2.0).
    /// .1 is the gateway (host side), .2 is the VM address.
    pub ipv4_internal_prefix: Ipv4Addr,
    /// Internal IPv4 prefix length (e.g. 24 for /24).
    pub ipv4_internal_prefix_len: u8,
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
    pub ipv4_host_address: Option<Ipv4Addr>,
    pub ipv6_host_address: Option<Ipv6Addr>,
    pub dns: DnsConfig,
    pub ssh: SshConfig,
    pub backend: BackendConfig,
}

impl Config {
    /// Build configuration entirely from environment variables.
    pub fn from_env() -> Result<Self, ConfigError> {
        let command_str = env_or(NIXHO_COMMAND, "serve");
        let db_path = PathBuf::from(env_or(NIXHO_DB, "./nixho.db"));

        // Host addresses (optional — used for DNS A/AAAA apex records)
        let ipv4_host_address: Option<Ipv4Addr> = std::env::var(NIXHO_IPV4_HOST_ADDRESS)
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse().map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_IPV4_HOST_ADDRESS,
                    reason: format!("{e}"),
                })
            })
            .transpose()?;

        let ipv6_host_address: Option<Ipv6Addr> = std::env::var(NIXHO_IPV6_HOST_ADDRESS)
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse().map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_IPV6_HOST_ADDRESS,
                    reason: format!("{e}"),
                })
            })
            .transpose()?;

        let prefix_addr_str = env_required(NIXHO_IPV6_PREFIX)?;
        let prefix_addr: Ipv6Addr =
            prefix_addr_str
                .parse()
                .map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_IPV6_PREFIX,
                    reason: format!("{e}"),
                })?;
        let prefix_len: u8 = env_required(NIXHO_IPV6_PREFIX_LEN)?.parse().map_err(|e| {
            ConfigError::InvalidValue {
                var: NIXHO_IPV6_PREFIX_LEN,
                reason: format!("{e}"),
            }
        })?;
        let customer_len: u8 = env_required(NIXHO_IPV6_PREFIX_CUSTOMER_LEN)?
            .parse()
            .map_err(|e| ConfigError::InvalidValue {
                var: NIXHO_IPV6_PREFIX_CUSTOMER_LEN,
                reason: format!("{e}"),
            })?;
        let prefix = Ipv6Prefix::new(prefix_addr, prefix_len, customer_len).map_err(|reason| {
            ConfigError::InvalidValue {
                var: NIXHO_IPV6_PREFIX,
                reason,
            }
        })?;

        let zone = env_or(NIXHO_ZONE, "nixho.st");
        let dns_port: u16 =
            env_or(NIXHO_DNS_PORT, "53")
                .parse()
                .map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_DNS_PORT,
                    reason: format!("{e}"),
                })?;

        let dns_listen: SocketAddr = SocketAddr::from((Ipv6Addr::UNSPECIFIED, dns_port));

        let dns = DnsConfig {
            zone,
            prefix,
            listen: dns_listen,
        };

        let ssh_port: u16 =
            env_or(NIXHO_SSH_PORT, "22")
                .parse()
                .map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_SSH_PORT,
                    reason: format!("{e}"),
                })?;

        let ssh_listen: SocketAddr = SocketAddr::from((Ipv6Addr::UNSPECIFIED, ssh_port));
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

        let ipv4_prefix: Option<Ipv4Prefix> = std::env::var(NIXHO_IPV4_PREFIX)
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| -> Result<Ipv4Prefix, ConfigError> {
                let addr: Ipv4Addr = s.parse().map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_IPV4_PREFIX,
                    reason: format!("{e}"),
                })?;
                let prefix_len: u8 = env_required(NIXHO_IPV4_PREFIX_LEN)?.parse().map_err(|e| {
                    ConfigError::InvalidValue {
                        var: NIXHO_IPV4_PREFIX_LEN,
                        reason: format!("{e}"),
                    }
                })?;
                let customer_len: u8 = env_required(NIXHO_IPV4_PREFIX_CUSTOMER_LEN)?
                    .parse()
                    .map_err(|e| ConfigError::InvalidValue {
                        var: NIXHO_IPV4_PREFIX_CUSTOMER_LEN,
                        reason: format!("{e}"),
                    })?;
                Ipv4Prefix::new(addr, prefix_len, customer_len).map_err(|reason| {
                    ConfigError::InvalidValue {
                        var: NIXHO_IPV4_PREFIX,
                        reason,
                    }
                })
            })
            .transpose()?;

        let ipv4_internal_prefix_str = env_required(NIXHO_IPV4_INTERNAL_PREFIX)?;
        let ipv4_internal_prefix: Ipv4Addr =
            ipv4_internal_prefix_str
                .parse()
                .map_err(|e| ConfigError::InvalidValue {
                    var: NIXHO_IPV4_INTERNAL_PREFIX,
                    reason: format!("{e}"),
                })?;
        let ipv4_internal_prefix_len: u8 = env_required(NIXHO_IPV4_INTERNAL_PREFIX_LEN)?
            .parse()
            .map_err(|e| ConfigError::InvalidValue {
                var: NIXHO_IPV4_INTERNAL_PREFIX_LEN,
                reason: format!("{e}"),
            })?;

        let backend = BackendConfig {
            libvirt_uri,
            base_image,
            state_dir,
            memory_kib: vm_memory_kib,
            vcpus: vm_vcpus,
            uplink_interface,
            ipv4_prefix,
            ipv4_internal_prefix,
            ipv4_internal_prefix_len,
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
            ipv4_host_address,
            ipv6_host_address,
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
    fn ipv6_prefix_64_96() {
        let p = Ipv6Prefix::new("fd00:1::".parse().unwrap(), 64, 96).unwrap();
        assert_eq!(p.addr, Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 0, 0, 0));
        assert_eq!(p.prefix_len, 64);
        assert_eq!(p.customer_len, 96);
        assert_eq!(p.index_bits(), 32);
    }

    #[test]
    fn ipv6_prefix_48_96() {
        let p = Ipv6Prefix::new("2001:db8:abcd::".parse().unwrap(), 48, 96).unwrap();
        assert_eq!(p.addr, Ipv6Addr::new(0x2001, 0xdb8, 0xabcd, 0, 0, 0, 0, 0));
        assert_eq!(p.prefix_len, 48);
        assert_eq!(p.customer_len, 96);
        assert_eq!(p.index_bits(), 48);
    }

    #[test]
    fn ipv6_prefix_64_128() {
        // Each customer gets a single /128 address
        let p = Ipv6Prefix::new("fd00:1::".parse().unwrap(), 64, 128).unwrap();
        assert_eq!(p.prefix_len, 64);
        assert_eq!(p.customer_len, 128);
        assert_eq!(p.index_bits(), 64);
    }

    #[test]
    fn ipv6_prefix_customer_must_be_greater() {
        // customer_len == prefix_len should fail
        assert!(Ipv6Prefix::new("fd00:1::".parse().unwrap(), 64, 64).is_err());
        // customer_len < prefix_len should fail
        assert!(Ipv6Prefix::new("fd00:1::".parse().unwrap(), 64, 48).is_err());
    }

    #[test]
    fn ipv6_prefix_customer_too_large() {
        assert!(Ipv6Prefix::new("fd00:1::".parse().unwrap(), 64, 129).is_err());
    }

    #[test]
    fn ipv6_prefix_zero() {
        assert!(Ipv6Prefix::new(Ipv6Addr::UNSPECIFIED, 0, 96).is_err());
    }

    #[test]
    fn ipv6_prefix_host_bits_set() {
        assert!(Ipv6Prefix::new("fd00:1::1".parse().unwrap(), 64, 96).is_err());
    }

    // --- IPv4 prefix tests ---

    #[test]
    fn ipv4_prefix_basic() {
        let p = Ipv4Prefix::new(Ipv4Addr::new(10, 87, 0, 0), 16, 28).unwrap();
        assert_eq!(p.addr, Ipv4Addr::new(10, 87, 0, 0));
        assert_eq!(p.prefix_len, 16);
        assert_eq!(p.customer_len, 28);
        assert_eq!(p.index_bits(), 12);
        assert_eq!(p.max_index(), 4096);
    }

    #[test]
    fn ipv4_prefix_customer_addr() {
        let p = Ipv4Prefix::new(Ipv4Addr::new(10, 87, 0, 0), 16, 28).unwrap();
        // Index 0 → 10.87.0.0
        assert_eq!(p.customer_addr(0), Ipv4Addr::new(10, 87, 0, 0));
        // Index 1 → 10.87.0.16 (each /28 is 16 addresses)
        assert_eq!(p.customer_addr(1), Ipv4Addr::new(10, 87, 0, 16));
        // Index 2 → 10.87.0.32
        assert_eq!(p.customer_addr(2), Ipv4Addr::new(10, 87, 0, 32));
    }

    #[test]
    fn ipv4_prefix_host_bits_set() {
        assert!(Ipv4Prefix::new(Ipv4Addr::new(10, 87, 0, 1), 16, 28).is_err());
    }

    #[test]
    fn ipv4_prefix_bad_lengths() {
        // customer_len must be > prefix_len
        assert!(Ipv4Prefix::new(Ipv4Addr::new(10, 87, 0, 0), 16, 16).is_err());
        assert!(Ipv4Prefix::new(Ipv4Addr::new(10, 87, 0, 0), 16, 8).is_err());
        // customer_len > 30
        assert!(Ipv4Prefix::new(Ipv4Addr::new(10, 87, 0, 0), 16, 31).is_err());
    }
}
