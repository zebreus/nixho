use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

use crate::store::BackendStore;
use crate::{Backend, ProvisionResult};

#[derive(Debug, thiserror::Error)]
pub enum LibvirtError {
    #[error("libvirt error: {0}")]
    Virt(#[from] virt::error::Error),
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
}

impl Default for LibvirtConfig {
    fn default() -> Self {
        Self {
            uri: "qemu:///system".to_string(),
            base_image: PathBuf::from("/var/lib/nixho/base.qcow2"),
            state_dir: PathBuf::from("/var/lib/nixho/vms"),
            memory_kib: 1_048_576,
            vcpus: 1,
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

    /// Create a NoCloud cloud-init ISO with the SSH host key.
    async fn create_cloudinit_iso(
        &self,
        hostname: &str,
        host_key_pem: &str,
    ) -> Result<PathBuf, LibvirtError> {
        let iso_dir = self.config.state_dir.join(hostname);
        tokio::fs::create_dir_all(&iso_dir).await?;

        let seed_dir = iso_dir.join("seed");
        tokio::fs::create_dir_all(&seed_dir).await?;

        // meta-data
        let meta_data = format!("instance-id: nixho-{hostname}\nlocal-hostname: {hostname}\n");
        tokio::fs::write(seed_dir.join("meta-data"), &meta_data).await?;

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
        tokio::fs::write(seed_dir.join("user-data"), &user_data).await?;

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

    /// Set up IPv6 routing so the allocated /96 block reaches the VM.
    async fn setup_ipv6_route(
        &self,
        ipv6_block: Ipv6Addr,
        _vm_ipv4: Ipv4Addr,
    ) -> Result<(), LibvirtError> {
        // Add a route for the /96 block pointing to the VM's IPv4 on virbr0.
        // We use proxy NDP + neighbor advertisement so that packets arriving
        // at the /96 get forwarded. For now, add a simple ip route.
        // The VM itself will have this /96 assigned on its interface.
        let block_str = format!("{ipv6_block}/96");

        let status = Command::new("ip")
            .args(["-6", "route", "replace", &block_str, "dev", "virbr0"])
            .status()
            .await?;

        if !status.success() {
            tracing::warn!(%block_str, "failed to add IPv6 route for VM (non-fatal)");
        }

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
    ) -> Result<(u32, Vec<Vec<u8>>), crate::BackendError> {
        self.do_activate(hostname, system_path, vm_ipv4)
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

        // Create cloud-init ISO
        let cloudinit_iso = self.create_cloudinit_iso(hostname, host_key_pem).await?;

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

        // Set up IPv6 routing
        self.setup_ipv6_route(ipv6_block, vm_ipv4).await?;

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

    async fn do_activate(
        &self,
        hostname: &str,
        system_path: &str,
        vm_ipv4: Ipv4Addr,
    ) -> Result<(u32, Vec<Vec<u8>>), LibvirtError> {
        let ip_str = vm_ipv4.to_string();
        let mut output_chunks: Vec<Vec<u8>> = Vec::new();

        // Step 1: Copy the closure to the inner VM
        let msg = format!("nixho: copying closure to {hostname} ({ip_str})...\n");
        output_chunks.push(msg.into_bytes());

        let nix_copy_status = Command::new("nix")
            .args(["copy", "--to", &format!("ssh://root@{ip_str}"), system_path])
            .env(
                "NIX_SSHOPTS",
                "-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null",
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .status()
            .await?;

        if !nix_copy_status.success() {
            let msg = format!("nixho: nix copy failed with status {nix_copy_status}\n");
            output_chunks.push(msg.into_bytes());
            return Ok((nix_copy_status.code().unwrap_or(1) as u32, output_chunks));
        }

        let msg = format!("nixho: activating {system_path} on {hostname}...\n");
        output_chunks.push(msg.into_bytes());

        // Step 2: Set the profile on the inner VM
        let profile_status = Command::new("ssh")
            .args([
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                &format!("root@{ip_str}"),
                &format!("nix-env -p /nix/var/nix/profiles/system --set {system_path}"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .status()
            .await?;

        if !profile_status.success() {
            let msg = format!("nixho: profile set failed with status {profile_status}\n");
            output_chunks.push(msg.into_bytes());
        }

        // Step 3: Run switch-to-configuration on the inner VM
        let child_output = Command::new("ssh")
            .args([
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                &format!("root@{ip_str}"),
                &format!("{system_path}/bin/switch-to-configuration switch"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if !child_output.stdout.is_empty() {
            output_chunks.push(child_output.stdout);
        }
        if !child_output.stderr.is_empty() {
            output_chunks.push(child_output.stderr);
        }

        let code = child_output.status.code().unwrap_or(1) as u32;

        let msg = format!("nixho: activation completed with exit code {code}\n");
        output_chunks.push(msg.into_bytes());

        Ok((code, output_chunks))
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
