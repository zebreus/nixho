use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::store::BackendStore;
use crate::{ActivationStream, Backend, ProvisionResult};

#[derive(Debug, thiserror::Error)]
pub enum LibvirtError {
    #[error("store error: {0}")]
    Store(#[from] crate::store::BackendStoreError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("vm {0} did not get an IP address within timeout")]
    NoIpAddress(String),
    #[error("no system path provided for activation")]
    NoSystemPath,
    #[error("activation failed with exit code {0}: {1}")]
    ActivationFailed(i32, String),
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
        }
    }
}

pub struct LibvirtBackend {
    config: LibvirtConfig,
    store: BackendStore,
}

impl LibvirtBackend {
    pub fn new(config: LibvirtConfig, store: BackendStore) -> Self {
        Self { config, store }
    }

    /// Ensure an SSH keypair exists in state_dir for connecting to inner VMs.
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

    /// Read the public key for the inner-VM SSH keypair.
    async fn inner_ssh_pubkey(&self) -> Result<String, LibvirtError> {
        let key_path = self.ensure_ssh_key().await?;
        let pub_path = key_path.with_extension("pub");
        let pubkey = tokio::fs::read_to_string(&pub_path).await?;
        Ok(pubkey.trim().to_string())
    }

    /// Generate the libvirt domain XML for a VM.
    fn domain_xml(
        &self,
        name: &str,
        hostname: &str,
        overlay_path: &Path,
        cloudinit_iso: &Path,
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
    <interface type='network'>
      <source network='default'/>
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

    /// Create a NoCloud cloud-init ISO with the SSH host key and IPv6 setup script.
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

        // Get the public key so the outer server can SSH into the inner VM
        let inner_pubkey = self.inner_ssh_pubkey().await?;

        // user-data with SSH host key (kept for cloud-init compat if used)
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

        // Write the authorized key as a separate file on the ISO so the
        // nixho-ipv6 oneshot service in the base image can install it.
        tokio::fs::write(seed_dir.join("authorized_keys"), &inner_pubkey).await?;
        tokio::fs::write(seed_dir.join("user-data"), &user_data).await?;

        // IPv6 setup script — executed by the nixho-ipv6 oneshot service in the base image.
        // Assigns the base address of the /96 block to the first non-lo interface and
        // adds a default route via the gateway (ipv6_block + 1, assigned to virbr0 on
        // the host) so the inner VM can communicate with the outside world.
        // The script waits for a non-loopback interface to appear since it may run
        // before the NIC driver has been loaded (early boot on q35/virtio).
        let gw_ip = Ipv6Addr::from(u128::from(ipv6_block) + 1);
        let ipv6_script = format!(
            r#"#!/bin/sh
set -e
IPV6_ADDR="{ipv6_block}/128"
IPV6_GW="{gw_ip}"

# Wait up to 30 seconds for a non-loopback interface to appear.
# At early boot the NIC may not be UP yet, so check for any non-lo
# interface (don't require UP state — we'll bring it up ourselves).
IFACE=""
for i in $(seq 1 30); do
  IFACE=$(ip -o link show | grep -v '^[0-9]*: lo' | head -1 | cut -d: -f2 | tr -d ' ')
  if [ -n "$IFACE" ]; then
    break
  fi
  echo "nixho-ipv6: waiting for network interface ($i/30)..." >&2
  sleep 1
done

if [ -z "$IFACE" ]; then
  echo "nixho-ipv6: no network interface found after 30s" >&2
  ip link show >&2
  exit 1
fi

echo "nixho-ipv6: using interface $IFACE"
ip link set "$IFACE" up || true
ip -6 addr add "$IPV6_ADDR" dev "$IFACE" || true
ip -6 route replace default via "$IPV6_GW" dev "$IFACE" onlink || true
echo "nixho-ipv6: assigned $IPV6_ADDR to $IFACE, gw $IPV6_GW"
"#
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

    /// Wait for the VM to get a DHCP address on virbr0, polling via libvirt.
    async fn wait_for_ip(&self, domain_name: &str) -> Result<Ipv4Addr, LibvirtError> {
        // Poll for up to 90 seconds (nested KVM can be slow)
        for i in 0..90 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;

            if i % 10 == 9 {
                tracing::info!(%domain_name, elapsed = i + 1, "still waiting for IP address");
            }

            // Use virsh domifaddr which is more reliable across libvirt versions
            let output = Command::new("virsh")
                .args(["domifaddr", domain_name, "--source", "lease"])
                .output()
                .await?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                // Parse output like: "vnet0  52:54:00:xx:xx:xx  ipv4  192.168.122.x/24"
                for line in stdout.lines() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 4
                        && parts[2] == "ipv4"
                        && let Some(ip_str) = parts[3].split('/').next()
                        && let Ok(ip) = ip_str.parse::<Ipv4Addr>()
                    {
                        tracing::info!(%domain_name, %ip, "VM got IP address");
                        return Ok(ip);
                    }
                }
            }
        }

        Err(LibvirtError::NoIpAddress(domain_name.to_string()))
    }

    /// Set up IPv6 forwarding so the allocated /96 block reaches the inner VM.
    ///
    /// This installs a more-specific /96 route that overrides the local /64
    /// route on `lo`, forwarding traffic to `virbr0` where the inner VM lives.
    /// It also adds a proxy NDP entry so the upstream router's NDP for the
    /// base address is answered by the outer host.
    async fn setup_ipv6_forwarding(
        &self,
        hostname: &str,
        ipv6_block: Ipv6Addr,
    ) -> Result<(), LibvirtError> {
        let block_str = format!("{ipv6_block}/96");
        let addr_str = ipv6_block.to_string();
        // Gateway address: ipv6_block + 1, assigned to virbr0 so the server
        // can route traffic to/from inner VMs and serve as their default gw.
        // Use /128 to avoid creating a connected subnet route that would
        // conflict with the throw route in the local table.
        let gw_ip = Ipv6Addr::from(u128::from(ipv6_block) + 1);
        let gw_str = format!("{gw_ip}/128");

        // 0. Ensure IPv6 is enabled on virbr0. Libvirt's default network may
        //    have IPv6 disabled, which would cause the route add to fail with
        //    "IPv6 is disabled on nexthop device".
        //    Toggle disable_ipv6 to force the kernel to re-initialise IPv6.
        let _ = Command::new("sysctl")
            .args(["-w", "net.ipv6.conf.virbr0.disable_ipv6=1"])
            .status()
            .await;
        let _ = Command::new("sysctl")
            .args(["-w", "net.ipv6.conf.virbr0.disable_ipv6=0"])
            .status()
            .await;

        // Give the kernel time to bring up IPv6 (link-local address assignment)
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        // 1. Remove the local route for this /96 from the local routing table.
        //    The module sets `local fd00:1::/64 dev lo` which makes the kernel
        //    treat ALL addresses in the /64 as local. For the specific /96
        //    block that should be forwarded to the inner VM, we need the main
        //    table route to take effect. Deleting the /96 from the local table
        //    and adding a throw route ensures the kernel falls through to the
        //    main table for this prefix.
        let _ = Command::new("ip")
            .args(["-6", "route", "del", "local", &block_str, "table", "local"])
            .output()
            .await;

        // Add a throw route in the local table for the /96 so the kernel skips
        // the broader /64 local route and falls through to the main table.
        let _ = Command::new("ip")
            .args(["-6", "route", "add", "throw", &block_str, "table", "local"])
            .output()
            .await;

        // 2. Add a /96 route via virbr0 in the main table.
        //    Retry a few times since IPv6 initialisation can be slow.
        let mut route_ok = false;
        for attempt in 0..5 {
            let output = Command::new("ip")
                .args(["-6", "route", "replace", &block_str, "dev", "virbr0"])
                .output()
                .await?;

            if output.status.success() {
                route_ok = true;
                if attempt > 0 {
                    tracing::info!(%block_str, attempt, "IPv6 /96 route added on retry");
                }
                break;
            }

            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!(%block_str, attempt, %stderr, "failed to add IPv6 /96 route, retrying");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }

        if !route_ok {
            tracing::error!(%block_str, "exhausted retries for IPv6 /96 route");
        }

        // 3. Add proxy NDP entry for the base address on the uplink interface
        //    so that external hosts can reach the inner VM via NDP.
        //    The interface is configurable via NIXHO_UPLINK_IFACE (default: eth1).
        let status = Command::new("ip")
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
            .await?;

        if !status.success() {
            tracing::warn!(%addr_str, "failed to add proxy NDP entry (non-fatal)");
        }

        // 4. Assign a gateway address to virbr0 so the server can communicate
        //    with inner VMs via IPv6 and serve as their default gateway.
        let _ = Command::new("ip")
            .args(["-6", "addr", "replace", &gw_str, "dev", "virbr0"])
            .status()
            .await;

        // 5. Add a static neighbor entry for the inner VM on virbr0.
        //    This avoids relying on NDP which may not work across the bridge.
        let domain_name = format!("nixho-{hostname}");
        let domiflist_output = Command::new("virsh")
            .args(["domiflist", &domain_name])
            .output()
            .await;

        if let Ok(output) = domiflist_output {
            let text = String::from_utf8_lossy(&output.stdout);
            // Parse the MAC from the last non-empty line of domiflist output
            // Format: "Interface  Type  Source  Model  MAC"
            if let Some(mac) = text
                .lines()
                .rfind(|l| !l.is_empty() && !l.starts_with('-') && !l.contains("Interface"))
                .and_then(|l| l.split_whitespace().last())
            {
                let neigh_status = Command::new("ip")
                    .args([
                        "-6",
                        "neigh",
                        "replace",
                        &addr_str,
                        "dev",
                        "virbr0",
                        "lladdr",
                        mac,
                        "nud",
                        "reachable",
                    ])
                    .status()
                    .await;
                match neigh_status {
                    Ok(s) if s.success() => {
                        tracing::info!(%addr_str, %mac, "added static neighbor entry on virbr0");
                    }
                    _ => {
                        tracing::warn!(%addr_str, "failed to add static neighbor entry (non-fatal)");
                    }
                }
            }
        }

        tracing::info!(%block_str, %addr_str, "IPv6 forwarding configured for inner VM");
        Ok(())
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
        vm_ipv4: Ipv4Addr,
        ipv6_block: Ipv6Addr,
    ) -> Result<ActivationStream, crate::BackendError> {
        self.do_activate(hostname, system_path, vm_ipv4, ipv6_block)
            .await
            .map_err(crate::BackendError::other)
    }

    async fn destroy(&self, hostname: &str) -> Result<(), crate::BackendError> {
        self.do_destroy(hostname)
            .await
            .map_err(crate::BackendError::other)
    }

    async fn enable_forwarding(
        &self,
        hostname: &str,
        ipv6_block: Ipv6Addr,
    ) -> Result<(), crate::BackendError> {
        self.setup_ipv6_forwarding(hostname, ipv6_block)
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

            // Verify it's still running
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
                        .map_err(|e| LibvirtError::Other(format!("bad stored IP: {e}")))?;
                    return Ok(ProvisionResult {
                        vm_ipv4,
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
        }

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

        // Create cloud-init ISO (includes SSH host key + IPv6 setup script)
        let cloudinit_iso = self
            .create_cloudinit_iso(hostname, host_key_pem, ipv6_block)
            .await?;

        // Generate domain XML and define + start
        let xml = self.domain_xml(&domain_name, hostname, &overlay_path, &cloudinit_iso);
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

        tracing::info!(%hostname, %domain_name, "VM started, waiting for IP");

        // Wait for DHCP lease
        let vm_ipv4 = self.wait_for_ip(&domain_name).await?;

        // Wait for SSH to be available (tries key auth first, then sshpass)
        tracing::info!(%hostname, %vm_ipv4, "waiting for SSH on inner VM");
        let key_auth_works = self.wait_for_ssh(vm_ipv4).await?;

        // Install authorized_keys (if needed) and apply IPv6 address
        tracing::info!(%hostname, %vm_ipv4, "setting up inner VM (keys + IPv6)");
        self.setup_inner_vm(vm_ipv4, ipv6_block, key_auth_works)
            .await?;

        // Record in store
        self.store.upsert(
            hostname,
            &domain_name,
            &vm_ipv4.to_string(),
            base.to_str().unwrap_or(""),
            overlay_path.to_str().unwrap_or(""),
        )?;

        Ok(ProvisionResult {
            vm_ipv4,
            domain_name,
        })
    }

    /// Wait until the inner VM accepts SSH connections.
    /// Tries key-based auth first (cloud-init may have already installed
    /// authorized_keys), then falls back to sshpass with empty password.
    /// Returns `true` if key-based auth worked, `false` if sshpass was needed.
    async fn wait_for_ssh(&self, vm_ipv4: Ipv4Addr) -> Result<bool, LibvirtError> {
        let ip_str = vm_ipv4.to_string();
        let key_path = self.ensure_ssh_key().await?;
        let key_str = key_path.to_str().unwrap_or("").to_string();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);

        while tokio::time::Instant::now() < deadline {
            // Try key-based auth first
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
                return Ok(true);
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
                tracing::info!(%ip_str, "sshpass-based SSH ready (key auth not available)");
                return Ok(false);
            }

            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }

        Err(LibvirtError::Other(format!(
            "inner VM at {ip_str} did not become SSH-reachable within 120s"
        )))
    }

    /// Set up the inner VM after it boots: ensure authorized_keys are
    /// installed and the IPv6 address is applied.
    ///
    /// If `key_auth_works` is true (cloud-init already installed keys), uses
    /// key-based SSH.  Otherwise, falls back to sshpass with empty password.
    async fn setup_inner_vm(
        &self,
        vm_ipv4: Ipv4Addr,
        ipv6_block: Ipv6Addr,
        key_auth_works: bool,
    ) -> Result<(), LibvirtError> {
        let ip_str = vm_ipv4.to_string();
        let key_path = self.ensure_ssh_key().await?;
        let key_str = key_path.to_str().unwrap_or("").to_string();

        // Helper: run a command on the inner VM, trying key auth or sshpass
        let run_cmd = |cmd: String| {
            let ip = ip_str.clone();
            let key = key_str.clone();
            async move {
                if key_auth_works {
                    Command::new("ssh")
                        .args([
                            "-i",
                            &key,
                            "-o",
                            "StrictHostKeyChecking=no",
                            "-o",
                            "UserKnownHostsFile=/dev/null",
                            "-o",
                            "ConnectTimeout=10",
                            "-o",
                            "BatchMode=yes",
                            &format!("root@{ip}"),
                            &cmd,
                        ])
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .status()
                        .await
                } else {
                    Command::new("sshpass")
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
                            &format!("root@{ip}"),
                            &cmd,
                        ])
                        .env("SSHPASS", "")
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .status()
                        .await
                }
            }
        };

        // If key auth doesn't work, install authorized_keys via sshpass
        if !key_auth_works {
            let pubkey = self.inner_ssh_pubkey().await?;
            let install_keys_cmd = format!(
                "mkdir -p /root/.ssh && chmod 700 /root/.ssh && \
                 echo '{}' >> /root/.ssh/authorized_keys && \
                 chmod 600 /root/.ssh/authorized_keys",
                pubkey
            );
            match run_cmd(install_keys_cmd).await {
                Ok(s) if s.success() => {
                    tracing::info!(%ip_str, "installed authorized_keys on inner VM via sshpass");
                }
                Ok(s) => {
                    tracing::warn!(%ip_str, status = %s, "failed to install authorized_keys via sshpass");
                }
                Err(e) => {
                    tracing::warn!(%ip_str, %e, "SSH to install authorized_keys failed");
                }
            }
        }

        // Apply IPv6 address
        let gw_ip = Ipv6Addr::from(u128::from(ipv6_block) + 1);
        let ipv6_cmd = format!(
            "IFACE=$(ip -o link show | grep -v '^[0-9]*: lo' | head -1 | cut -d: -f2 | tr -d ' ') && \
             ip link set \"$IFACE\" up 2>/dev/null; \
             ip -6 addr add {ipv6_block}/128 dev \"$IFACE\" 2>/dev/null || true; \
             ip -6 route replace default via {gw_ip} dev \"$IFACE\" onlink 2>/dev/null || true"
        );
        match run_cmd(ipv6_cmd).await {
            Ok(s) if s.success() => {
                tracing::info!(%ip_str, %ipv6_block, "applied IPv6 address on inner VM");
            }
            Ok(s) => {
                tracing::warn!(%ip_str, status = %s, "failed to apply IPv6 address");
            }
            Err(e) => {
                tracing::warn!(%ip_str, %e, "SSH to apply IPv6 address failed");
            }
        }

        // Verify key-based SSH now works (should work after authorized_keys install)
        let verify = Command::new("ssh")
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
            .await?;

        if !verify.success() {
            return Err(LibvirtError::Other(format!(
                "key-based SSH to inner VM at {ip_str} failed after setup"
            )));
        }

        Ok(())
    }

    async fn do_activate(
        &self,
        hostname: &str,
        system_path: &str,
        vm_ipv4: Ipv4Addr,
        ipv6_block: Ipv6Addr,
    ) -> Result<ActivationStream, LibvirtError> {
        let ip_str = vm_ipv4.to_string();
        let key_path = self.ensure_ssh_key().await?;
        let key_str = key_path.to_str().unwrap_or("").to_string();
        let ssh_opts =
            format!("-i {key_str} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null");
        let hostname = hostname.to_string();
        let system_path = system_path.to_string();

        // Channel with a generous buffer so the background task rarely blocks.
        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

        // Helper: send a status line, ignoring send errors (client may have
        // disconnected but we still want activation to complete).
        macro_rules! send {
            ($tx:expr, $msg:expr) => {
                let _ = $tx.send($msg.into_bytes()).await;
            };
        }

        let handle = tokio::spawn(async move {
            // Step 1: Copy the closure to the inner VM via `nix copy`.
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

            // Stream stderr of nix copy (progress output goes there).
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

            // Step 2: Set the system profile on the inner VM.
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

            // Step 3: Run switch-to-configuration on the inner VM, streaming
            // its stdout and stderr to the client in real time.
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

            // Stream stdout.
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

            // Stream stderr.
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

            // Step 4: Re-apply the IPv6 address on the inner VM.
            // switch-to-configuration may reset network interfaces, removing
            // the address set up during initial boot by nixho-ipv6.sh.
            if code == 0 {
                let ipv6_addr = format!("{ipv6_block}/128");
                let gw_ip = Ipv6Addr::from(u128::from(ipv6_block) + 1);
                let ipv6_cmd = format!(
                    "IFACE=$(ip -o link show | grep -v '^[0-9]*: lo' | head -1 | cut -d: -f2 | tr -d ' ') && \
                     ip link set \"$IFACE\" up 2>/dev/null; \
                     ip -6 addr add {ipv6_addr} dev \"$IFACE\" 2>/dev/null || true; \
                     ip -6 route replace default via {gw_ip} dev \"$IFACE\" onlink 2>/dev/null || true"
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
                        &ipv6_cmd,
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
                match reapply {
                    Ok(s) if s.success() => {
                        tracing::info!(%hostname, %ipv6_block, "re-applied IPv6 address after activation");
                    }
                    Ok(s) => {
                        tracing::warn!(%hostname, status = %s, "failed to re-apply IPv6 address")
                    }
                    Err(e) => tracing::warn!(%hostname, %e, "SSH to re-apply IPv6 address failed"),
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
