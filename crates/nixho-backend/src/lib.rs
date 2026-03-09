pub mod libvirt;
pub mod store;

use std::net::{Ipv4Addr, Ipv6Addr};

/// A streaming activation handle returned by [`Backend::activate`].
///
/// The `output` receiver yields raw bytes (stdout + stderr) as they are
/// produced by the customer VM's `switch-to-configuration` process.  Once the
/// channel is drained (the sender is dropped), callers should `await` the
/// `exit_code` handle to obtain the final exit code.
pub struct ActivationStream {
    /// Byte chunks streamed from the customer VM in real time.
    pub output: tokio::sync::mpsc::Receiver<Vec<u8>>,
    /// Resolves to the exit code once all output has been produced.
    pub exit_code: tokio::task::JoinHandle<Result<u32, BackendError>>,
}

/// Result of provisioning a customer VM.
#[derive(Debug, Clone)]
pub struct ProvisionResult {
    /// The customer VM's public IPv4 address (from the customer IPv4 prefix, DNAT/SNAT).
    pub vm_ipv4: Ipv4Addr,
    /// The customer VM's IPv6 address (base of the customer block).
    pub vm_ipv6: Ipv6Addr,
    /// The tap device name (e.g. "nxh0").
    pub tap_device: String,
    /// The libvirt domain name.
    pub domain_name: String,
}

/// Errors returned by backend operations.
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("{0}")]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl BackendError {
    pub fn other(e: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Other(Box::new(e))
    }
}

/// Trait abstracting over VM hosting backends.
///
/// The first (and currently only) implementation is [`libvirt::LibvirtBackend`].
#[async_trait::async_trait]
pub trait Backend: Send + Sync + 'static {
    /// Provision (or reuse) a customer VM for the given hostname.
    ///
    /// Creates a tap device (`nxh<index>`), assigns IPv4 (from the customer
    /// prefix via DNAT/SNAT) and IPv6 (from the customer block), sets up
    /// routing and NAT, and boots the VM with the tap as its sole network
    /// interface.
    async fn provision(
        &self,
        hostname: &str,
        ipv6_block: Ipv6Addr,
        host_key_pem: &str,
        base_image: &str,
    ) -> Result<ProvisionResult, BackendError>;

    /// Run activation: copy the closure to the customer VM and run
    /// `switch-to-configuration`. Output is streamed in real time via
    /// [`ActivationStream`]; the exit code is available once the stream is
    /// exhausted.
    async fn activate(
        &self,
        hostname: &str,
        system_path: &str,
        result: &ProvisionResult,
    ) -> Result<ActivationStream, BackendError>;

    /// Destroy (stop + undefine) the customer VM for a given hostname,
    /// removing the tap device and associated routes.
    async fn destroy(&self, hostname: &str) -> Result<(), BackendError>;
}
