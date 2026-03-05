use std::process::Stdio;
use std::sync::Arc;

use russh::keys::PublicKey;
use russh::server::{Auth, Handler, Msg, Session};
use russh::{Channel, ChannelId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Mutex;

use ssh_key::LineEnding;

use nixho_backend::Backend;
use nixho_dns::DnsStore;

use crate::command::{self, ExecCommand};
use crate::deployments::DeploymentStore;
use crate::store::SshStore;

/// Per-connection SSH handler.
pub struct NixhoSshHandler {
    /// Hostname derived from destination IP reverse lookup, or None for unmapped IPs.
    hostname: Option<String>,
    ssh_store: SshStore,
    deployment_store: DeploymentStore,
    dns_store: DnsStore,
    backend: Arc<dyn Backend>,
    base_image: String,
    /// Tracks spawned child processes per channel so `data` can forward stdin.
    children: Arc<Mutex<std::collections::HashMap<ChannelId, tokio::process::Child>>>,
}

impl NixhoSshHandler {
    pub fn new(
        hostname: Option<String>,
        ssh_store: SshStore,
        deployment_store: DeploymentStore,
        dns_store: DnsStore,
        backend: Arc<dyn Backend>,
        base_image: String,
    ) -> Self {
        Self {
            hostname,
            ssh_store,
            deployment_store,
            dns_store,
            backend,
            base_image,
            children: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HandlerError {
    #[error("ssh store error: {0}")]
    Store(#[from] crate::store::SshStoreError),
    #[error("russh error: {0}")]
    Russh(#[from] russh::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("backend error: {0}")]
    Backend(#[from] nixho_backend::BackendError),
    #[error("dns error: {0}")]
    Dns(#[from] nixho_dns::DnsStoreError),
}

impl Handler for NixhoSshHandler {
    type Error = HandlerError;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        public_key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        let Some(hostname) = &self.hostname else {
            return Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            });
        };
        let accepted = self.ssh_store.tofu_check(hostname, public_key)?;
        if accepted {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        tracing::debug!(
            hostname = ?self.hostname,
            channel = ?channel.id(),
            "session channel opened"
        );
        Ok(true)
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd_str = String::from_utf8_lossy(data);
        tracing::info!(hostname = ?self.hostname, cmd = %cmd_str, "exec request");

        let Some(hostname) = &self.hostname else {
            return self.handle_unmapped(channel, &cmd_str, session).await;
        };
        let hostname = hostname.clone();

        match command::classify(&cmd_str) {
            ExecCommand::NixStoreServe { .. } => {
                self.handle_nix_store_serve(channel, &cmd_str, session)
                    .await
            }
            ExecCommand::NixDaemonStdio => {
                self.handle_nix_daemon_stdio(channel, &cmd_str, session)
                    .await
            }
            ExecCommand::NixEnvSet { path, .. } => {
                let rewritten = command::rewrite_profile_command(&cmd_str, &hostname);
                self.handle_nix_env_set(channel, &rewritten, &hostname, path, session)
                    .await
            }
            ExecCommand::Activation { action } => {
                let system_path = command::extract_system_path(&cmd_str).map(String::from);
                self.handle_activation(channel, action, &hostname, system_path.as_deref(), session)
                    .await
            }
            ExecCommand::Unknown(_) => self.handle_unknown(channel, &cmd_str, session).await,
        }
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let mut children = self.children.lock().await;
        if let Some(child) = children.get_mut(&channel)
            && let Some(stdin) = child.stdin.as_mut()
        {
            let _ = stdin.write_all(data).await;
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let mut children = self.children.lock().await;
        if let Some(child) = children.get_mut(&channel) {
            child.stdin.take();
        }
        Ok(())
    }
}

impl NixhoSshHandler {
    async fn handle_unmapped(
        &self,
        channel: ChannelId,
        cmd: &str,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        tracing::warn!(cmd = %cmd, "exec on unmapped IP");
        session.channel_success(channel)?;
        let first_word = cmd.split_whitespace().next().unwrap_or(cmd);
        let msg = format!("bash: {first_word}: command not found\n");
        session.extended_data(channel, 1, msg.as_bytes().into())?;
        session.exit_status_request(channel, 127)?;
        session.close(channel)?;
        Ok(())
    }

    async fn handle_nix_store_serve(
        &self,
        channel: ChannelId,
        cmd: &str,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        session.channel_success(channel)?;
        self.spawn_and_pipe(channel, cmd, session).await
    }

    async fn handle_nix_daemon_stdio(
        &self,
        channel: ChannelId,
        cmd: &str,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        session.channel_success(channel)?;
        self.spawn_and_pipe(channel, cmd, session).await
    }

    async fn handle_nix_env_set(
        &self,
        channel: ChannelId,
        rewritten_cmd: &str,
        hostname: &str,
        system_path: &str,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        session.channel_success(channel)?;

        if let Err(e) = self.deployment_store.record(hostname, system_path) {
            tracing::error!(%e, "failed to record deployment");
        }

        let profile_dir = format!("/nix/var/nix/profiles/nixho/{hostname}");
        if let Err(e) = std::fs::create_dir_all(&profile_dir) {
            tracing::error!(%e, %profile_dir, "failed to create profile directory");
        }

        self.spawn_and_pipe(channel, rewritten_cmd, session).await
    }

    async fn handle_activation(
        &self,
        channel: ChannelId,
        action: &str,
        hostname: &str,
        system_path: Option<&str>,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        tracing::info!(%hostname, %action, ?system_path, "activation intercepted");
        session.channel_success(channel)?;

        let Some(system_path) = system_path else {
            session.extended_data(
                channel,
                1,
                "nixho: no system path found in activation command\n"
                    .as_bytes()
                    .into(),
            )?;
            session.exit_status_request(channel, 1)?;
            session.close(channel)?;
            return Ok(());
        };

        match self
            .do_activation(channel, hostname, system_path, session)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::error!(%hostname, %e, "activation failed");
                let msg = format!("nixho: activation error: {e}\n");
                // Try to send the error to the client; ignore failures
                // (channel may already be closed).
                let _ = session.extended_data(channel, 1, msg.as_bytes().into());
                let _ = session.exit_status_request(channel, 1);
                let _ = session.close(channel);
                Ok(())
            }
        }
    }

    async fn do_activation(
        &self,
        channel: ChannelId,
        hostname: &str,
        system_path: &str,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        // Look up the IPv6 block for this hostname from DNS
        let record = self.dns_store.get_or_allocate(hostname)?;
        let ipv6_block = record.ipv6_addr;

        // Get the SSH host key PEM for this hostname
        let host_key = self.ssh_store.get_or_create_host_key(hostname)?;
        let host_key_pem = host_key
            .to_openssh(LineEnding::LF)
            .map_err(|e| HandlerError::Io(std::io::Error::other(format!("key encode: {e}"))))?
            .to_string();

        // Provision (or reuse) the VM
        session.data(
            channel,
            format!("nixho: provisioning VM for {hostname}...\n")
                .as_bytes()
                .into(),
        )?;
        let result = self
            .backend
            .provision(hostname, ipv6_block, &host_key_pem, &self.base_image)
            .await?;

        session.data(
            channel,
            format!(
                "nixho: VM ready at {} (domain {})\n",
                result.vm_ipv4, result.domain_name
            )
            .as_bytes()
            .into(),
        )?;

        // NOTE: We do NOT publish the VM's NAT IPv4 (192.168.122.x) as a DNS
        // A record — that address is only reachable from the nixho host itself.
        // IPv4 A records should only be set via the explicit `set-ipv4` CLI command
        // with the host's real public IPv4 address.

        // Activate: copy closure + switch-to-configuration, streaming output
        // back to the SSH client as it is produced by the inner VM.
        let activation = self
            .backend
            .activate(hostname, system_path, result.vm_ipv4, ipv6_block)
            .await?;

        // Forward output chunks to the SSH channel in real time.
        let mut output_rx = activation.output;
        while let Some(chunk) = output_rx.recv().await {
            session.data(channel, chunk.into())?;
        }

        // Now that all output has been forwarded, collect the exit code.
        let exit_code = activation.exit_code.await.map_err(|e| {
            HandlerError::Io(std::io::Error::other(format!(
                "activation task panicked: {e}"
            )))
        })??;

        // After successful activation, enable IPv6 forwarding so all future
        // connections (including SSH) go directly to the inner VM.
        if exit_code == 0 {
            if let Err(e) = self.backend.enable_forwarding(hostname, ipv6_block).await {
                tracing::warn!(%e, %hostname, "failed to enable IPv6 forwarding (non-fatal)");
                session.data(
                    channel,
                    format!("nixho: warning: IPv6 forwarding setup failed: {e}\n")
                        .as_bytes()
                        .into(),
                )?;
            } else {
                session.data(
                    channel,
                    format!("nixho: IPv6 forwarding enabled for {hostname}\n")
                        .as_bytes()
                        .into(),
                )?;
            }
        }

        session.exit_status_request(channel, exit_code)?;
        session.close(channel)?;
        Ok(())
    }

    async fn handle_unknown(
        &self,
        channel: ChannelId,
        cmd: &str,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        tracing::warn!(cmd = %cmd, "unknown exec command");
        session.channel_success(channel)?;
        let first_word = cmd.split_whitespace().next().unwrap_or(cmd);
        let msg = format!("bash: {first_word}: command not found\n");
        session.extended_data(channel, 1, msg.as_bytes().into())?;
        session.exit_status_request(channel, 127)?;
        session.close(channel)?;
        Ok(())
    }

    async fn spawn_and_pipe(
        &self,
        channel: ChannelId,
        cmd: &str,
        session: &mut Session,
    ) -> Result<(), HandlerError> {
        let child_result = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .env(
                "PATH",
                "/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/bin:/bin",
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();

        let mut child = match child_result {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(%e, cmd = %cmd, "failed to spawn subprocess");
                let msg = format!("nixho: failed to execute: {e}\n");
                session.extended_data(channel, 1, msg.as_bytes().into())?;
                session.exit_status_request(channel, 126)?;
                session.close(channel)?;
                return Ok(());
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        self.children.lock().await.insert(channel, child);

        let channel_handle = session.handle();
        let children = self.children.clone();

        tokio::spawn(async move {
            let mut tasks = Vec::new();

            if let Some(mut stdout) = stdout {
                let ch = channel_handle.clone();
                tasks.push(tokio::spawn(async move {
                    let mut buf = [0u8; 32768];
                    loop {
                        match stdout.read(&mut buf).await {
                            Ok(0) => break,
                            Ok(n) => {
                                if ch.data(channel, buf[..n].into()).await.is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }));
            }

            if let Some(mut stderr) = stderr {
                let ch = channel_handle.clone();
                tasks.push(tokio::spawn(async move {
                    let mut buf = [0u8; 32768];
                    loop {
                        match stderr.read(&mut buf).await {
                            Ok(0) => break,
                            Ok(n) => {
                                if ch.extended_data(channel, 1, buf[..n].into()).await.is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }));
            }

            for task in tasks {
                let _ = task.await;
            }

            let exit_code = {
                let mut children = children.lock().await;
                if let Some(mut child) = children.remove(&channel) {
                    match child.wait().await {
                        Ok(status) => status.code().unwrap_or(1) as u32,
                        Err(_) => 1,
                    }
                } else {
                    0
                }
            };

            let _ = channel_handle.exit_status_request(channel, exit_code).await;
            let _ = channel_handle.close(channel).await;
        });

        Ok(())
    }
}
