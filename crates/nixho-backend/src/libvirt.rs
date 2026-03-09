use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use nixho_config::Ipv4Prefix;

use crate::store::BackendStore;
use crate::{ActivationStream, Backend, ProvisionResult};

#[derive(Debug, thiserror::Error)]
pub enum LibvirtError {
    #[error("store error: {0}")]
    Store(#[from] crate::store::BackendStoreError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("vm {0} did not become SSH-reachable within timeout")]
    NoSsh(String),
    #[error("no system path provided for activation")]
    NoSystemPath,
    #[error("activation failed with exit code {0}: {1}")]
    ActivationFailed(i32, String),
    #[error(
        "no IPv4 prefix configured (NIXHO_IPV4_PREFIX + NIXHO_IPV4_PREFIX_LEN + NIXHO_IPV4_PREFIX_CUSTOMER_LEN required for VM provisioning)"
    )]
    NoIpv4Prefix,
    #[error("{0}")]
    Other(String),
}

/// Configuration for the libvirt backend.
#[derive(Debug, Clone)]
pub struct LibvirtConfig {
    /// libvirt connection URI, e.g. "qemu:///system"
    pub uri: String,
    /// Path to the base NixOS qcow2 image.
    pub base_image: PathBuf,
    /// Directory for VM overlay images and cloud-init ISOs.
    pub state_dir: PathBuf,
    /// Memory for each VM in KiB (default: 1048576 = 1GiB).
    pub memory_kib: u64,
    /// vCPU count per VM (default: 1).
    pub vcpus: u32,
    /// Network interface for proxy NDP (external-facing uplink).
    pub uplink_interface: String,
    /// IPv4 prefix for customer VM public addresses (DNAT/SNAT).
    pub ipv4_prefix: Option<Ipv4Prefix>,
    /// Internal IPv4 prefix shared across all taps (e.g. 192.168.2.0).
    /// .1 is the gateway (host side), .2 is the VM address.
    pub ipv4_internal_prefix: Ipv4Addr,
    /// Internal IPv4 prefix length (e.g. 24 for /24).
    pub ipv4_internal_prefix_len: u8,
    /// Per-customer IPv6 block length (e.g. 96 for /96).
    pub ipv6_customer_len: u8,
}

impl Default for LibvirtConfig {
    fn default() -> Self {
        Self {
            uri: "qemu:///system".to_string(),
            base_image: PathBuf::from("/var/lib/nixho/base.qcow2"),
            state_dir: PathBuf::from("/var/lib/nixho/vms"),
            memory_kib: 1_048_576,
            vcpus: 1,
            uplink_interface: "eth1".to_string(),
            ipv4_prefix: None,
            ipv4_internal_prefix: Ipv4Addr::new(192, 168, 2, 0),
            ipv4_internal_prefix_len: 24,
            ipv6_customer_len: 96,
        }
    }
}

/// Internal IPv4 gateway offset from the internal prefix base (e.g. .1).
const INTERNAL_GW_OFFSET: u32 = 1;
/// Internal IPv4 VM address offset from the internal prefix base (e.g. .2).
const INTERNAL_VM_OFFSET: u32 = 2;

/// IPv6 link-local address used as the default gateway inside customer VMs.
/// This address is assigned to the host side of each tap device.
const TAP_GATEWAY_V6_SUFFIX: &str = "fe80::1";

pub struct LibvirtBackend {
    config: LibvirtConfig,
    store: BackendStore,
}

impl LibvirtBackend {
    pub fn new(config: LibvirtConfig, store: BackendStore) -> Self {
        Self { config, store }
    }

    /// Compute the internal IPv4 gateway address (.1 offset from internal prefix).
    fn internal_gw_v4(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.config.ipv4_internal_prefix) + INTERNAL_GW_OFFSET)
    }

    /// Compute the internal IPv4 VM address (.2 offset from internal prefix).
    fn internal_vm_v4(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.config.ipv4_internal_prefix) + INTERNAL_VM_OFFSET)
    }

    /// Ensure an SSH keypair exists in state_dir for connecting to customer VMs.
    /// Returns the path to the private key.
    async fn ensure_ssh_key(&self) -> Result<PathBuf, LibvirtError> {
        let key_path = self.config.state_dir.join("nixho_inner_key");
        if !key_path.exists() {
            tokio::fs::create_dir_all(&self.config.state_dir).await?;
            let output = Command::new("ssh-keygen")
                .args([
                    "-t",
                    "ed25519",
                    "-f",
                    key_path.to_str().unwrap_or(""),
                    "-N",
                    "",
                    "-q",
                ])
                .output()
                .await?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(LibvirtError::Other(format!("ssh-keygen failed: {stderr}")));
            }
        }
        Ok(key_path)
    }

    /// Read the public key for the customer-VM SSH keypair.
    async fn inner_ssh_pubkey(&self) -> Result<String, LibvirtError> {
        let key_path = self.ensure_ssh_key().await?;
        let pub_path = key_path.with_extension("pub");
        let pubkey = tokio::fs::read_to_string(&pub_path).await?;
        Ok(pubkey.trim().to_string())
    }

    /// Generate the libvirt domain XML for a customer VM.
    ///
    /// The VM uses `<interface type='ethernet'>` with a pre-created tap device
    /// instead of the libvirt default network.
    fn domain_xml(
        &self,
        name: &str,
        hostname: &str,
        overlay_path: &Path,
        cloudinit_iso: &Path,
        tap_device: &str,
    ) -> String {
        let memory_kib = self.config.memory_kib;
        let vcpus = self.config.vcpus;
        let overlay = overlay_path.display();
        let iso = cloudinit_iso.display();
        let console_log = self.config.state_dir.join(hostname).join("console.log");
        let console_log = console_log.display();

        format!(
            r#"<domain type='kvm'>
  <name>{name}</name>
  <memory unit='KiB'>{memory_kib}</memory>
  <vcpu>{vcpus}</vcpu>
  <cpu mode='host-passthrough'/>
  <features>
    <acpi/>
    <apic/>
  </features>
  <os>
    <type arch='x86_64' machine='q35'>hvm</type>
    <boot dev='hd'/>
  </os>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='{overlay}'/>
      <target dev='vda' bus='virtio'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='{iso}'/>
      <target dev='sda' bus='sata'/>
      <readonly/>
    </disk>
    <interface type='ethernet'>
      <target dev='{tap_device}' managed='no'/>
      <model type='virtio'/>
    </interface>
    <serial type='file'>
      <source path='{console_log}'/>
      <target port='0'/>
    </serial>
    <console type='file'>
      <source path='{console_log}'/>
      <target type='serial' port='0'/>
    </console>
  </devices>
</domain>"#
        )
    }

    /// Create a NoCloud cloud-init ISO with the SSH host key and network config.
    ///
    /// The cloud-init ISO contains:
    /// - SSH host key (for nixos-rebuild to verify host identity)
    /// - authorized_keys (for nixho to SSH into the customer VM)
    /// - Network setup script with internal IPv4 + public IPv6 configuration
    ///
    /// The VM only sees the internal IPv4 address. DNAT/SNAT on the host makes
    /// the public `ipv4_prefix` address transparent to the VM.
    async fn create_cloudinit_iso(
        &self,
        hostname: &str,
        host_key_pem: &str,
        ipv6_block: Ipv6Addr,
    ) -> Result<PathBuf, LibvirtError> {
        let iso_dir = self.config.state_dir.join(hostname);
        tokio::fs::create_dir_all(&iso_dir).await?;

        let seed_dir = iso_dir.join("seed");
        tokio::fs::create_dir_all(&seed_dir).await?;

        // meta-data
        let meta_data = format!("instance-id: nixho-{hostname}\nlocal-hostname: {hostname}\n");
        tokio::fs::write(seed_dir.join("meta-data"), &meta_data).await?;

        // Get the public key so nixho can SSH into the customer VM
        let inner_pubkey = self.inner_ssh_pubkey().await?;

        // user-data with SSH host key
        let user_data = format!(
            r#"#cloud-config
ssh_keys:
  ed25519_private: |
{indented_key}
"#,
            indented_key = host_key_pem
                .lines()
                .map(|l| format!("    {l}"))
                .collect::<Vec<_>>()
                .join("\n")
        );

        tokio::fs::write(seed_dir.join("authorized_keys"), &inner_pubkey).await?;
        tokio::fs::write(seed_dir.join("user-data"), &user_data).await?;

        // Network setup script — configures internal IPv4 + public IPv6 on the VM's interface.
        // The VM uses the internal prefix for IPv4 (DNAT/SNAT on host makes public address transparent).
        // Uses link-local addresses as gateways (set by the host on the tap device).
        let internal_vm = self.internal_vm_v4();
        let internal_gw = self.internal_gw_v4();
        let ipv6_script = format!(
            r#"#!/bin/sh
set -e
VM_IPV4="{internal_vm}"
VM_IPV6="{ipv6_block}"
GW_V4="{internal_gw}"
GW_V6="{gw_v6}"

# Wait up to 30 seconds for a non-loopback interface to appear.
IFACE=""
for i in $(seq 1 30); do
  IFACE=$(ip -o link show | grep -v '^[0-9]*: lo' | head -1 | cut -d: -f2 | tr -d ' ')
  if [ -n "$IFACE" ]; then
    break
  fi
  echo "nixho-net: waiting for network interface ($i/30)..." >&2
  sleep 1
done

if [ -z "$IFACE" ]; then
  echo "nixho-net: no network interface found after 30s" >&2
  ip link show >&2
  exit 1
fi

echo "nixho-net: using interface $IFACE"
ip link set "$IFACE" up || true

# IPv4: internal address + gateway (DNAT/SNAT on host makes public addr transparent)
ip addr add "$VM_IPV4/32" dev "$IFACE" 2>/dev/null || true
ip route add "$GW_V4/32" dev "$IFACE" scope link 2>/dev/null || true
ip route add default via "$GW_V4" dev "$IFACE" onlink 2>/dev/null || true

# IPv6: public address + link-local gateway (routed)
ip -6 addr add "$VM_IPV6/128" dev "$IFACE" 2>/dev/null || true
ip -6 route replace default via "$GW_V6" dev "$IFACE" 2>/dev/null || true

echo "nixho-net: configured $IFACE: v4=$VM_IPV4 gw=$GW_V4, v6=$VM_IPV6 gw=$GW_V6"
"#,
            gw_v6 = TAP_GATEWAY_V6_SUFFIX,
        );
        tokio::fs::write(seed_dir.join("nixho-ipv6.sh"), &ipv6_script).await?;

        let iso_path = iso_dir.join("cloudinit.iso");

        let output = Command::new("genisoimage")
            .args([
                "-output",
                iso_path.to_str().unwrap_or(""),
                "-volid",
                "cidata",
                "-joliet",
                "-rock",
                seed_dir.to_str().unwrap_or(""),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(LibvirtError::Other(format!(
                "genisoimage failed with status {}: {stderr}",
                output.status
            )));
        }

        Ok(iso_path)
    }

    /// Create and configure a tap device for a customer VM.
    ///
    /// - Creates tap device `nxh<index>`
    /// - Assigns internal IPv4 gateway (.1) to tap
    /// - Assigns IPv6 link-local gateway address
    /// - Routes internal VM address (.2) via tap
    /// - Adds a route for the customer's IPv6 block via the tap
    /// - Sets up DNAT/SNAT so the public IPv4 address is transparent to the VM
    /// - Adds proxy NDP on the uplink for the customer's IPv6 base address
    async fn setup_tap(
        &self,
        tap_device: &str,
        public_ipv4: Ipv4Addr,
        ipv6_block: Ipv6Addr,
    ) -> Result<(), LibvirtError> {
        let internal_gw = self.internal_gw_v4();
        let internal_vm = self.internal_vm_v4();
        let internal_len = self.config.ipv4_internal_prefix_len;
        let customer_len = self.config.ipv6_customer_len;

        // Create the tap device
        let status = Command::new("ip")
            .args(["tuntap", "add", "dev", tap_device, "mode", "tap"])
            .status()
            .await?;
        if !status.success() {
            return Err(LibvirtError::Other(format!(
                "failed to create tap device {tap_device}"
            )));
        }

        // Bring it up
        let _ = Command::new("ip")
            .args(["link", "set", tap_device, "up"])
            .status()
            .await?;

        // Assign internal IPv4 gateway address to the tap (host side)
        let gw_v4_str = format!("{internal_gw}/{internal_len}");
        let _ = Command::new("ip")
            .args(["addr", "add", &gw_v4_str, "dev", tap_device])
            .status()
            .await?;

        // Assign IPv6 link-local gateway address to the tap (host side)
        let gw_v6_str = format!("{TAP_GATEWAY_V6_SUFFIX}/128");
        let _ = Command::new("ip")
            .args(["-6", "addr", "add", &gw_v6_str, "dev", tap_device])
            .status()
            .await?;

        // Route the internal VM address via the tap
        let internal_vm_str = format!("{internal_vm}/32");
        let _ = Command::new("ip")
            .args([
                "route",
                "add",
                &internal_vm_str,
                "dev",
                tap_device,
                "scope",
                "link",
            ])
            .status()
            .await?;

        // Route the customer's IPv6 block via the tap
        let block_str = format!("{ipv6_block}/{customer_len}");

        // Remove any local table route for this block that might override our
        // main-table route (the NixOS module adds `local <prefix> dev lo`
        // which makes the kernel treat all addresses as local).
        let _ = Command::new("ip")
            .args(["-6", "route", "del", "local", &block_str, "table", "local"])
            .output()
            .await;
        let _ = Command::new("ip")
            .args(["-6", "route", "add", "throw", &block_str, "table", "local"])
            .output()
            .await;

        // Add the customer block route via the tap in the main table
        let mut route_ok = false;
        for attempt in 0..5 {
            let output = Command::new("ip")
                .args(["-6", "route", "replace", &block_str, "dev", tap_device])
                .output()
                .await?;
            if output.status.success() {
                route_ok = true;
                if attempt > 0 {
                    tracing::info!(%block_str, attempt, "IPv6 customer route added on retry");
                }
                break;
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!(%block_str, attempt, %stderr, "failed to add IPv6 customer route, retrying");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        if !route_ok {
            tracing::error!(%block_str, "exhausted retries for IPv6 customer route");
        }

        // Add proxy NDP entry for the base address on the uplink interface
        let addr_str = ipv6_block.to_string();
        let _ = Command::new("ip")
            .args([
                "-6",
                "neigh",
                "add",
                "proxy",
                &addr_str,
                "dev",
                &self.config.uplink_interface,
            ])
            .status()
            .await;

        // Set up DNAT: traffic destined for the public IPv4 → internal VM address
        let public_str = public_ipv4.to_string();
        let internal_vm_only = internal_vm.to_string();
        let _ = Command::new("iptables")
            .args([
                "-t",
                "nat",
                "-A",
                "PREROUTING",
                "-d",
                &public_str,
                "-j",
                "DNAT",
                "--to-destination",
                &internal_vm_only,
            ])
            .status()
            .await;

        // Set up SNAT: outbound traffic from internal VM → public IPv4
        let _ = Command::new("iptables")
            .args([
                "-t",
                "nat",
                "-A",
                "POSTROUTING",
                "-s",
                &internal_vm_only,
                "-j",
                "SNAT",
                "--to-source",
                &public_str,
            ])
            .status()
            .await;

        // Route the public IPv4 to the host so DNAT can catch it
        let public_route_str = format!("{public_ipv4}/32");
        let _ = Command::new("ip")
            .args(["route", "add", "local", &public_route_str, "dev", "lo"])
            .status()
            .await;

        // Allow forwarding for this tap device
        let _ = Command::new("ip6tables")
            .args(["-I", "FORWARD", "-i", tap_device, "-j", "ACCEPT"])
            .status()
            .await;
        let _ = Command::new("ip6tables")
            .args(["-I", "FORWARD", "-o", tap_device, "-j", "ACCEPT"])
            .status()
            .await;
        let _ = Command::new("iptables")
            .args(["-I", "FORWARD", "-i", tap_device, "-j", "ACCEPT"])
            .status()
            .await;
        let _ = Command::new("iptables")
            .args(["-I", "FORWARD", "-o", tap_device, "-j", "ACCEPT"])
            .status()
            .await;

        tracing::info!(%tap_device, %public_ipv4, %internal_vm, %ipv6_block, "tap device configured with DNAT/SNAT and routing");
        Ok(())
    }

    /// Tear down a tap device and remove associated routes/NAT rules.
    async fn teardown_tap(
        &self,
        tap_device: &str,
        public_ipv4: Ipv4Addr,
        ipv6_block: Ipv6Addr,
    ) -> Result<(), LibvirtError> {
        let internal_vm = self.internal_vm_v4();
        let internal_vm_str = format!("{internal_vm}/32");
        let customer_len = self.config.ipv6_customer_len;
        let block_str = format!("{ipv6_block}/{customer_len}");
        let addr_str = ipv6_block.to_string();
        let public_str = public_ipv4.to_string();
        let internal_vm_only = internal_vm.to_string();

        // Remove DNAT rule
        let _ = Command::new("iptables")
            .args([
                "-t",
                "nat",
                "-D",
                "PREROUTING",
                "-d",
                &public_str,
                "-j",
                "DNAT",
                "--to-destination",
                &internal_vm_only,
            ])
            .status()
            .await;

        // Remove SNAT rule
        let _ = Command::new("iptables")
            .args([
                "-t",
                "nat",
                "-D",
                "POSTROUTING",
                "-s",
                &internal_vm_only,
                "-j",
                "SNAT",
                "--to-source",
                &public_str,
            ])
            .status()
            .await;

        // Remove forwarding rules
        let _ = Command::new("ip6tables")
            .args(["-D", "FORWARD", "-i", tap_device, "-j", "ACCEPT"])
            .status()
            .await;
        let _ = Command::new("ip6tables")
            .args(["-D", "FORWARD", "-o", tap_device, "-j", "ACCEPT"])
            .status()
            .await;
        let _ = Command::new("iptables")
            .args(["-D", "FORWARD", "-i", tap_device, "-j", "ACCEPT"])
            .status()
            .await;
        let _ = Command::new("iptables")
            .args(["-D", "FORWARD", "-o", tap_device, "-j", "ACCEPT"])
            .status()
            .await;

        // Remove proxy NDP
        let _ = Command::new("ip")
            .args([
                "-6",
                "neigh",
                "del",
                "proxy",
                &addr_str,
                "dev",
                &self.config.uplink_interface,
            ])
            .status()
            .await;

        // Remove routes
        let _ = Command::new("ip")
            .args(["route", "del", &internal_vm_str])
            .status()
            .await;
        let public_route_str = format!("{public_ipv4}/32");
        let _ = Command::new("ip")
            .args(["route", "del", "local", &public_route_str, "dev", "lo"])
            .status()
            .await;
        let _ = Command::new("ip")
            .args(["-6", "route", "del", &block_str])
            .status()
            .await;

        // Remove the throw route from local table and restore local route
        let _ = Command::new("ip")
            .args(["-6", "route", "del", "throw", &block_str, "table", "local"])
            .output()
            .await;

        // Delete the tap device
        let _ = Command::new("ip")
            .args(["link", "del", tap_device])
            .status()
            .await;

        tracing::info!(%tap_device, "tap device and routes removed");
        Ok(())
    }

    /// Wait until the customer VM accepts SSH connections via key-based auth.
    async fn wait_for_ssh(&self, ip_str: &str) -> Result<(), LibvirtError> {
        let key_path = self.ensure_ssh_key().await?;
        let key_str = key_path.to_str().unwrap_or("").to_string();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);

        while tokio::time::Instant::now() < deadline {
            // Try key-based auth
            let key_result = Command::new("ssh")
                .args([
                    "-i",
                    &key_str,
                    "-o",
                    "StrictHostKeyChecking=no",
                    "-o",
                    "UserKnownHostsFile=/dev/null",
                    "-o",
                    "ConnectTimeout=5",
                    "-o",
                    "BatchMode=yes",
                    &format!("root@{ip_str}"),
                    "true",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;

            if let Ok(status) = key_result
                && status.success()
            {
                tracing::info!(%ip_str, "key-based SSH ready");
                return Ok(());
            }

            // Try sshpass with empty password as fallback
            let sshpass_result = Command::new("sshpass")
                .args([
                    "-e",
                    "ssh",
                    "-o",
                    "StrictHostKeyChecking=no",
                    "-o",
                    "UserKnownHostsFile=/dev/null",
                    "-o",
                    "ConnectTimeout=5",
                    "-o",
                    "PreferredAuthentications=password,keyboard-interactive",
                    &format!("root@{ip_str}"),
                    "true",
                ])
                .env("SSHPASS", "")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;

            if let Ok(status) = sshpass_result
                && status.success()
            {
                tracing::info!(%ip_str, "sshpass-based SSH ready (key auth not available yet)");
                // Install authorized_keys via sshpass so key auth works for activation
                let pubkey = self.inner_ssh_pubkey().await?;
                let install_cmd = format!(
                    "mkdir -p /root/.ssh && chmod 700 /root/.ssh && \
                     echo '{}' >> /root/.ssh/authorized_keys && \
                     chmod 600 /root/.ssh/authorized_keys",
                    pubkey
                );
                let _ = Command::new("sshpass")
                    .args([
                        "-e",
                        "ssh",
                        "-o",
                        "StrictHostKeyChecking=no",
                        "-o",
                        "UserKnownHostsFile=/dev/null",
                        "-o",
                        "ConnectTimeout=10",
                        "-o",
                        "PreferredAuthentications=password,keyboard-interactive",
                        &format!("root@{ip_str}"),
                        &install_cmd,
                    ])
                    .env("SSHPASS", "")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
                return Ok(());
            }

            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }

        Err(LibvirtError::NoSsh(ip_str.to_string()))
    }
}

#[async_trait::async_trait]
impl Backend for LibvirtBackend {
    async fn provision(
        &self,
        hostname: &str,
        ipv6_block: Ipv6Addr,
        host_key_pem: &str,
        base_image: &str,
    ) -> Result<ProvisionResult, crate::BackendError> {
        self.do_provision(hostname, ipv6_block, host_key_pem, base_image)
            .await
            .map_err(crate::BackendError::other)
    }

    async fn activate(
        &self,
        hostname: &str,
        system_path: &str,
        result: &ProvisionResult,
    ) -> Result<ActivationStream, crate::BackendError> {
        self.do_activate(hostname, system_path, result)
            .await
            .map_err(crate::BackendError::other)
    }

    async fn destroy(&self, hostname: &str) -> Result<(), crate::BackendError> {
        self.do_destroy(hostname)
            .await
            .map_err(crate::BackendError::other)
    }
}

impl LibvirtBackend {
    async fn do_provision(
        &self,
        hostname: &str,
        ipv6_block: Ipv6Addr,
        host_key_pem: &str,
        base_image: &str,
    ) -> Result<ProvisionResult, LibvirtError> {
        let domain_name = format!("nixho-{hostname}");

        // Check if VM already exists and is running
        if let Ok(Some(existing)) = self.store.get(hostname) {
            tracing::info!(%hostname, domain = %existing.domain_name, "VM already provisioned, reusing");

            let check = Command::new("virsh")
                .args(["domstate", &existing.domain_name])
                .output()
                .await?;

            if check.status.success() {
                let state = String::from_utf8_lossy(&check.stdout).trim().to_string();
                if state == "running" {
                    let vm_ipv4: Ipv4Addr = existing
                        .vm_ipv4
                        .parse()
                        .map_err(|e| LibvirtError::Other(format!("bad stored IPv4: {e}")))?;
                    let vm_ipv6: Ipv6Addr = existing
                        .vm_ipv6
                        .parse()
                        .map_err(|e| LibvirtError::Other(format!("bad stored IPv6: {e}")))?;
                    return Ok(ProvisionResult {
                        vm_ipv4,
                        vm_ipv6,
                        tap_device: existing.tap_device,
                        domain_name: existing.domain_name,
                    });
                }
            }

            // Not running — destroy and recreate
            tracing::info!(%hostname, "existing VM not running, recreating");
            let _ = Command::new("virsh")
                .args(["destroy", &existing.domain_name])
                .status()
                .await;
            let _ = Command::new("virsh")
                .args(["undefine", &existing.domain_name])
                .status()
                .await;
            // Clean up old tap device
            if !existing.tap_device.is_empty()
                && let (Ok(v4), Ok(v6)) = (
                    existing.vm_ipv4.parse::<Ipv4Addr>(),
                    existing.vm_ipv6.parse::<Ipv6Addr>(),
                )
            {
                let _ = self.teardown_tap(&existing.tap_device, v4, v6).await;
            }
        }

        // Allocate a tap device index and compute addresses
        let ipv4_prefix = self.config.ipv4_prefix.ok_or(LibvirtError::NoIpv4Prefix)?;
        let tap_index = self.store.next_tap_index()?;
        let tap_device = format!("nxh{tap_index}");
        // Public IPv4 address for this customer (used for DNAT/SNAT, SSH routing)
        let public_ipv4 = {
            let base = ipv4_prefix.customer_addr(tap_index);
            Ipv4Addr::from(u32::from(base) + 1)
        };
        // The VM itself only sees the internal address
        let internal_vm = self.internal_vm_v4();

        // Create overlay disk
        let base = if base_image.is_empty() {
            &self.config.base_image
        } else {
            Path::new(base_image)
        };

        let overlay_path = {
            let overlay_dir = self.config.state_dir.join(hostname);
            tokio::fs::create_dir_all(&overlay_dir).await?;

            let overlay_path = overlay_dir.join("disk.qcow2");

            let output = Command::new("qemu-img")
                .args([
                    "create",
                    "-f",
                    "qcow2",
                    "-b",
                    base.to_str().unwrap_or(""),
                    "-F",
                    "qcow2",
                    overlay_path.to_str().unwrap_or(""),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .await?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(LibvirtError::Other(format!(
                    "qemu-img create overlay failed with status {}: {stderr}",
                    output.status
                )));
            }

            overlay_path
        };

        // Set up the tap device with routing and DNAT/SNAT before starting the VM
        self.setup_tap(&tap_device, public_ipv4, ipv6_block).await?;

        // Create cloud-init ISO (includes SSH host key + network setup script)
        let cloudinit_iso = self
            .create_cloudinit_iso(hostname, host_key_pem, ipv6_block)
            .await?;

        // Generate domain XML and define + start
        let xml = self.domain_xml(
            &domain_name,
            hostname,
            &overlay_path,
            &cloudinit_iso,
            &tap_device,
        );
        tracing::debug!(%hostname, "defining libvirt domain");

        // Write domain XML to file for reliable virsh define
        let xml_path = self.config.state_dir.join(hostname).join("domain.xml");
        tokio::fs::write(&xml_path, &xml).await?;

        // Create the console.log file so libvirt can open it
        let console_log_path = self.config.state_dir.join(hostname).join("console.log");
        tokio::fs::write(&console_log_path, "").await?;

        let define_output = Command::new("virsh")
            .args(["define", xml_path.to_str().unwrap_or("")])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if !define_output.status.success() {
            let stderr = String::from_utf8_lossy(&define_output.stderr);
            return Err(LibvirtError::Other(format!(
                "virsh define failed with status {}: {stderr}",
                define_output.status
            )));
        }

        let start_output = Command::new("virsh")
            .args(["start", &domain_name])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if !start_output.status.success() {
            let stderr = String::from_utf8_lossy(&start_output.stderr);
            return Err(LibvirtError::Other(format!(
                "virsh start failed with status {}: {stderr}",
                start_output.status
            )));
        }

        tracing::info!(%hostname, %domain_name, %tap_device, %public_ipv4, %internal_vm, %ipv6_block, "VM started, waiting for SSH");

        // Wait for SSH to be available (via internal IPv4 through the tap)
        self.wait_for_ssh(&internal_vm.to_string()).await?;

        // Record in store (store the public IPv4, not internal)
        self.store.upsert(
            hostname,
            &domain_name,
            &public_ipv4.to_string(),
            &ipv6_block.to_string(),
            &tap_device,
            base.to_str().unwrap_or(""),
            overlay_path.to_str().unwrap_or(""),
        )?;

        Ok(ProvisionResult {
            vm_ipv4: public_ipv4,
            vm_ipv6: ipv6_block,
            tap_device,
            domain_name,
        })
    }

    async fn do_activate(
        &self,
        hostname: &str,
        system_path: &str,
        provision: &ProvisionResult,
    ) -> Result<ActivationStream, LibvirtError> {
        // SSH to the VM using the internal address (DNAT routes public → internal)
        let internal_vm = self.internal_vm_v4();
        let ip_str = internal_vm.to_string();
        let ipv6_block = provision.vm_ipv6;
        let key_path = self.ensure_ssh_key().await?;
        let key_str = key_path.to_str().unwrap_or("").to_string();
        let ssh_opts =
            format!("-i {key_str} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null");
        let hostname = hostname.to_string();
        let system_path = system_path.to_string();
        let internal_gw = self.internal_gw_v4();

        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

        macro_rules! send {
            ($tx:expr, $msg:expr) => {
                let _ = $tx.send($msg.into_bytes()).await;
            };
        }

        let handle = tokio::spawn(async move {
            // Step 1: Copy the closure to the customer VM via `nix copy`.
            send!(
                tx,
                format!("nixho: copying closure to {hostname} ({ip_str})...\n")
            );

            let mut nix_copy = Command::new("nix")
                .args([
                    "copy",
                    "--to",
                    &format!("ssh://root@{ip_str}"),
                    &system_path,
                ])
                .env("NIX_SSHOPTS", &ssh_opts)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| {
                    crate::BackendError::other(std::io::Error::other(format!(
                        "nix copy spawn failed: {e}"
                    )))
                })?;

            if let Some(mut stderr) = nix_copy.stderr.take() {
                let tx2 = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match stderr.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let _ = tx2.send(buf[..n].to_vec()).await;
                            }
                        }
                    }
                });
            }

            let nix_copy_status = nix_copy.wait().await.map_err(|e| {
                crate::BackendError::other(std::io::Error::other(format!(
                    "nix copy wait failed: {e}"
                )))
            })?;

            if !nix_copy_status.success() {
                send!(
                    tx,
                    format!("nixho: nix copy failed with status {nix_copy_status}\n")
                );
                return Ok::<u32, crate::BackendError>(nix_copy_status.code().unwrap_or(1) as u32);
            }

            send!(
                tx,
                format!("nixho: activating {system_path} on {hostname}...\n")
            );

            // Step 2: Set the system profile on the customer VM.
            let profile_status = Command::new("ssh")
                .args([
                    "-i",
                    &key_str,
                    "-o",
                    "StrictHostKeyChecking=no",
                    "-o",
                    "UserKnownHostsFile=/dev/null",
                    &format!("root@{ip_str}"),
                    &format!("nix-env -p /nix/var/nix/profiles/system --set {system_path}"),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .map_err(|e| {
                    crate::BackendError::other(std::io::Error::other(format!(
                        "ssh profile set failed: {e}"
                    )))
                })?;

            if !profile_status.success() {
                send!(
                    tx,
                    format!("nixho: profile set failed with status {profile_status}\n")
                );
            }

            // Step 3: Run switch-to-configuration on the customer VM, streaming output.
            let mut child = Command::new("ssh")
                .args([
                    "-i",
                    &key_str,
                    "-o",
                    "StrictHostKeyChecking=no",
                    "-o",
                    "UserKnownHostsFile=/dev/null",
                    &format!("root@{ip_str}"),
                    &format!("{system_path}/bin/switch-to-configuration switch"),
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| {
                    crate::BackendError::other(std::io::Error::other(format!(
                        "ssh switch-to-config spawn failed: {e}"
                    )))
                })?;

            if let Some(mut stdout) = child.stdout.take() {
                let tx2 = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match stdout.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let _ = tx2.send(buf[..n].to_vec()).await;
                            }
                        }
                    }
                });
            }

            if let Some(mut stderr) = child.stderr.take() {
                let tx2 = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match stderr.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let _ = tx2.send(buf[..n].to_vec()).await;
                            }
                        }
                    }
                });
            }

            let status = child.wait().await.map_err(|e| {
                crate::BackendError::other(std::io::Error::other(format!(
                    "ssh switch-to-config wait failed: {e}"
                )))
            })?;
            let code = status.code().unwrap_or(1) as u32;

            // Step 4: Re-apply the network config on the customer VM.
            // switch-to-configuration may reset network interfaces.
            if code == 0 {
                let gw_v6 = TAP_GATEWAY_V6_SUFFIX;
                let net_cmd = format!(
                    "IFACE=$(ip -o link show | grep -v '^[0-9]*: lo' | head -1 | cut -d: -f2 | tr -d ' ') && \
                     ip link set \"$IFACE\" up 2>/dev/null; \
                     ip addr add {ip_str}/32 dev \"$IFACE\" 2>/dev/null || true; \
                     ip route add {internal_gw}/32 dev \"$IFACE\" scope link 2>/dev/null || true; \
                     ip route add default via {internal_gw} dev \"$IFACE\" onlink 2>/dev/null || true; \
                     ip -6 addr add {ipv6_block}/128 dev \"$IFACE\" 2>/dev/null || true; \
                     ip -6 route replace default via {gw_v6} dev \"$IFACE\" 2>/dev/null || true",
                );
                let reapply = Command::new("ssh")
                    .args([
                        "-i",
                        &key_str,
                        "-o",
                        "StrictHostKeyChecking=no",
                        "-o",
                        "UserKnownHostsFile=/dev/null",
                        &format!("root@{ip_str}"),
                        &net_cmd,
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
                match reapply {
                    Ok(s) if s.success() => {
                        tracing::info!(%hostname, %ipv6_block, "re-applied network config after activation");
                    }
                    Ok(s) => {
                        tracing::warn!(%hostname, status = %s, "failed to re-apply network config");
                    }
                    Err(e) => {
                        tracing::warn!(%hostname, %e, "SSH to re-apply network config failed");
                    }
                }
            }

            send!(
                tx,
                format!("nixho: activation completed with exit code {code}\n")
            );
            Ok(code)
        });

        Ok(ActivationStream {
            output: rx,
            exit_code: handle,
        })
    }

    async fn do_destroy(&self, hostname: &str) -> Result<(), LibvirtError> {
        let domain_name = format!("nixho-{hostname}");

        // Look up existing record for tap cleanup
        if let Ok(Some(existing)) = self.store.get(hostname)
            && !existing.tap_device.is_empty()
            && let (Ok(v4), Ok(v6)) = (
                existing.vm_ipv4.parse::<Ipv4Addr>(),
                existing.vm_ipv6.parse::<Ipv6Addr>(),
            )
        {
            let _ = self.teardown_tap(&existing.tap_device, v4, v6).await;
        }

        let _ = Command::new("virsh")
            .args(["destroy", &domain_name])
            .status()
            .await;

        let _ = Command::new("virsh")
            .args(["undefine", &domain_name])
            .status()
            .await;

        // Clean up overlay and cloud-init files
        let vm_dir = self.config.state_dir.join(hostname);
        if vm_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&vm_dir).await;
        }

        self.store.remove(hostname)?;

        tracing::info!(%hostname, %domain_name, "VM destroyed and cleaned up");
        Ok(())
    }
}
