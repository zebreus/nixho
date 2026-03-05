# nixho – Agent Guide

A NixOS deployment and provisioning tool. Self-contained Rust binary plus SQLite DB.

Components:

- **Authoritative DNS server** that auto-allocates IPv6 /96 blocks from a configurable prefix pool on first lookup.
- **SSH server** that accepts `nixos-rebuild` deployments. Per-hostname host keys, TOFU client auth, pipes `nix-store --serve` for store path transfers, intercepts activation commands.
- **Libvirt VM backend** that provisions qcow2 overlay VMs via `virsh` CLI, streams activation output, and configures IPv6 forwarding.

## CI / Nested KVM

**CI will ALWAYS support nested KVM.** All VM tests rely on nested virtualisation (libvirt/QEMU inside a NixOS VM test). Do not add checks or workarounds for missing KVM — it is guaranteed to be available.

## Networking Model

- **IPv6**: Each hostname gets a /96 block allocated from a configurable prefix (e.g. `fd00:1::/64`). Inner VMs are reachable from **outside** the nixho host via their /96 addresses. The nixho host acts as a router: it adds a /96 route to virbr0, sets up proxy NDP on the uplink interface, and assigns a gateway address on virbr0.
- **IPv4**: Inner VMs get a NATted IPv4 address from libvirt's default network (virbr0 DHCP, typically 192.168.122.x). This address is **internal only** — used for nixho↔VM communication (nix copy, SSH during activation). It is **never** published as a DNS A record. IPv4 A records should only be set via the explicit `NIXHO_COMMAND=set-ipv4` CLI with the host's real public IPv4.

## Project Structure

```
nixho/
├── crates/
│   ├── nixho/          # Binary: wires services together
│   ├── nixho-config/   # Shared configuration: env var parsing, Ipv6Prefix, DnsConfig, SshConfig, BackendConfig
│   ├── nixho-store/    # Shared SQLite DB wrapper (Db struct)
│   ├── nixho-dns/      # DNS server: handler, allocator, store layer, Rust API
│   ├── nixho-ssh/      # SSH server: handler, store (host+client keys), deployments, command routing
│   └── nixho-backend/  # VM backend: libvirt provisioning, activation streaming, IPv6 forwarding
├── nix/
│   ├── module.nix                      # NixOS systemd service module
│   ├── vm-test-resolver.nix            # DNS resolver VM test
│   ├── vm-test-ssh.nix                 # SSH basics VM test
│   ├── vm-test-rebuild-nixho.nix       # nixos-rebuild against nixho VM test
│   ├── vm-test-rebuild-reference.nix   # nixos-rebuild against reference NixOS VM test
│   ├── vm-test-rebuild-unmapped.nix    # Unmapped IP VM test
│   ├── vm-test-rebuild-substituter.nix # Substituter VM test
│   ├── vm-test-deploy-vm.nix           # Full end-to-end deploy with nested VM
│   ├── vm-test-deploy-config.nix       # Shared deploy config for VM tests
│   ├── vm-test-ipv6-routing.nix        # IPv6 routing/forwarding VM test
│   └── vm-test-streaming.nix           # Activation output streaming VM test
├── flake.nix           # Nix flake: packages, checks, devShells
└── Cargo.toml          # Rust workspace
```

- **nixho-config**: Centralised configuration. Defines `Config`, `DnsConfig`, `SshConfig`, `BackendConfig`, `Ipv6Prefix` with CIDR parsing, `Command` enum. All env var names and parsing live here.
- **nixho-store**: Thin shared DB layer. `Db` wraps `Arc<Mutex<Connection>>`, cloneable. Service crates manage their own tables via `Db::conn()`.
- **nixho-dns**: Authoritative DNS crate. Manages `dns_names` table, exposes `DnsService` with Rust API (`get_or_allocate`, `set_ipv4`, `reverse_lookup_v6/v4`, `list_all`). Prefix length is configurable (allocator uses u64 indices and u128 arithmetic).
- **nixho-ssh**: SSH server crate using `russh`. Manages `ssh_host_keys`, `ssh_client_keys`, and `deployments` tables. Identifies target hostname via destination IPv6 reverse lookup in DNS store. Routes exec commands: `nix-store --serve` (spawned subprocess), `nix-env --set` (profile namespacing + deployment recording), `switch-to-configuration` (intercepted, triggers backend activation).
- **nixho-backend**: VM hosting backend. `Backend` trait with `provision`, `activate`, `destroy`, `enable_forwarding`. `LibvirtBackend` uses `virsh` CLI (not the `virt` C library) to manage qcow2 overlays, cloud-init ISOs, and domain XML. Activation streams output via `ActivationStream` (mpsc channel + JoinHandle). Manages `vms` table via `BackendStore`.
- **nixho** (binary): Reads all config from environment variables via `nixho-config`. Starts DNS and SSH servers concurrently.
- **Nix**: Crane builds the Rust app; the NixOS module runs it as a systemd service with env vars.

## Configuration

All configuration is via environment variables:

| Variable              | Description                                                        | Default                     |
| --------------------- | ------------------------------------------------------------------ | --------------------------- |
| `NIXHO_COMMAND`       | `serve` or `set-ipv4`                                              | `serve`                     |
| `NIXHO_DB`            | SQLite database path                                               | `./nixho.db`                |
| `NIXHO_DNS_ZONE`      | DNS zone name                                                      | `nixho.st`                  |
| `NIXHO_DNS_PREFIX`    | IPv6 prefix in CIDR notation (e.g. `fd00:1::/64`, `2001:db8::/48`) | (required)                  |
| `NIXHO_DNS_LISTEN`    | DNS listen address                                                 | `::`                        |
| `NIXHO_DNS_PORT`      | DNS port                                                           | `53`                        |
| `NIXHO_SSH_LISTEN`    | SSH listen address                                                 | `::`                        |
| `NIXHO_SSH_PORT`      | SSH port                                                           | `22`                        |
| `NIXHO_LIBVIRT_URI`   | Libvirt connection URI                                             | `qemu:///system`            |
| `NIXHO_BASE_IMAGE`    | Path to base NixOS qcow2 image                                     | `/var/lib/nixho/base.qcow2` |
| `NIXHO_VM_MEMORY_KIB` | VM memory in KiB                                                   | `1048576`                   |
| `NIXHO_VM_VCPUS`      | VM vCPU count                                                      | `1`                         |
| `NIXHO_UPLINK_IFACE`  | Network interface for proxy NDP                                    | `eth1`                      |
| `NIXHO_IPV4_NAME`     | Name for set-ipv4                                                  | (required for set-ipv4)     |
| `NIXHO_IPV4_ADDR`     | IPv4 address                                                       | (required for set-ipv4)     |

The prefix length is parsed from the CIDR notation. It must be between /1 and /96 (names always get /96 subnets). Common values: /48, /56, /64.

## Build & Run

```bash
# Fast Rust iterations
cargo build

# Quick test run (not on port 53/22 to avoid needing root)
NIXHO_DNS_PREFIX=fd00:1::/64 NIXHO_DNS_PORT=5300 NIXHO_SSH_PORT=2222 cargo run
```

## Testing

**Build and run Rust unit tests:**

```bash
nix build .#nixho
```

**Run the entire test suite** (clippy, tests, fmt, VM tests):

```bash
nix flake check
```

- Always run `nix build .#nixho` before committing Rust changes.
- Run `nix flake check` before merging to ensure all checks pass.
- Add or update tests when changing behavior; prefer tests in the library crates for logic.
