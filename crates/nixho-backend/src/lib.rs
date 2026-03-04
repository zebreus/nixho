pub mod libvirt;
pub mod store;

use std::net::Ipv6Addr;

/// A streaming activation handle returned by [`Backend::activate`].
///
/// The `output` receiver yields raw bytes (stdout + stderr) as they are
/// produced by the inner-VM's `switch-to-configuration` process.  Once the
/// channel is drained (the sender is dropped), callers should `await` the
/// `exit_code` handle to obtain the final exit code.
pub struct ActivationStream {
    /// Byte chunks streamed from the inner VM in real time.
    pub output: tokio::sync::mpsc::Receiver<Vec<u8>>,
    /// Resolves to the exit code once all output has been produced.
    pub exit_code: tokio::task::JoinHandle<Result<u32, BackendError>>,
}

/// Result of provisioning a VM.
#[derive(Debug, Clone)]
pub struct ProvisionResult {
    /// The IPv4 address assigned by the NAT bridge (virbr0 DHCP).
    pub vm_ipv4: std::net::Ipv4Addr,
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
    /// Provision (or reuse) a VM for the given hostname.
    ///
    /// - `hostname`: the DNS name that was resolved (e.g. "deploy1")
    /// - `ipv6_block`: the /96 IPv6 block allocated for this host
    /// - `host_key_pem`: the SSH host key PEM to inject via cloud-init
    /// - `base_image`: path to the base qcow2 image
    ///
    /// Returns the NAT-bridge IPv4 address of the running VM.
    async fn provision(
        &self,
        hostname: &str,
        ipv6_block: Ipv6Addr,
        host_key_pem: &str,
        base_image: &str,
    ) -> Result<ProvisionResult, BackendError>;

    /// Run activation: copy the closure to the inner VM and run
    /// `switch-to-configuration`. Output is streamed in real time via
    /// [`ActivationStream`]; the exit code is available once the stream is
    /// exhausted.
    async fn activate(
        &self,
        hostname: &str,
        system_path: &str,
        vm_ipv4: std::net::Ipv4Addr,
        ipv6_block: std::net::Ipv6Addr,
    ) -> Result<ActivationStream, BackendError>;

    /// Destroy (stop + undefine) the VM for a given hostname.
    async fn destroy(&self, hostname: &str) -> Result<(), BackendError>;

    /// Enable IPv6 forwarding for the given hostname's /96 block.
    ///
    /// Called after a successful activation so that all future connections
    /// (including SSH on port 22) go directly to the inner VM.
    async fn enable_forwarding(
        &self,
        hostname: &str,
        ipv6_block: Ipv6Addr,
    ) -> Result<(), BackendError>;
}
