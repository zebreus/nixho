# nixho – Agent Guide

A NixOS deployment and provisioning tool. Self-contained Rust binary plus SQLite DB.

Components:
- **Authoritative DNS server** that auto-allocates IPv6 /96 blocks from a configurable prefix pool on first lookup.
- **SSH server** that accepts `nixos-rebuild` deployments. Per-hostname host keys, TOFU client auth, pipes `nix-store --serve` for store path transfers, intercepts activation commands.

## Project Structure

```
nixho/
├── crates/
│   ├── nixho/          # Binary: wires services together
│   ├── nixho-config/   # Shared configuration: env var parsing, Ipv6Prefix, DnsConfig, SshConfig
│   ├── nixho-store/    # Shared SQLite DB wrapper (Db struct)
│   ├── nixho-dns/      # DNS server: handler, allocator, store layer, Rust API
│   └── nixho-ssh/      # SSH server: handler, store (host+client keys), deployments, command routing
├── nix/
│   ├── module.nix              # NixOS systemd service module
│   ├── vm-test-resolver.nix    # DNS resolver VM test
│   ├── vm-test-ssh.nix         # SSH basics VM test
│   ├── vm-test-rebuild-nixho.nix     # nixos-rebuild against nixho VM test
│   ├── vm-test-rebuild-reference.nix # nixos-rebuild against reference NixOS VM test
│   ├── vm-test-rebuild-unmapped.nix  # Unmapped IP VM test
│   └── vm-test-rebuild-substituter.nix # Substituter VM test
├── flake.nix           # Nix flake: packages, checks, devShells
└── Cargo.toml          # Rust workspace
```

- **nixho-config**: Centralised configuration. Defines `Config`, `DnsConfig`, `SshConfig`, `Ipv6Prefix` with CIDR parsing, `Command` enum. All env var names and parsing live here.
- **nixho-store**: Thin shared DB layer. `Db` wraps `Arc<Mutex<Connection>>`, cloneable. Service crates manage their own tables via `Db::conn()`.
- **nixho-dns**: Authoritative DNS crate. Manages `dns_names` table, exposes `DnsService` with Rust API (`get_or_allocate`, `set_ipv4`, `reverse_lookup_v6/v4`, `list_all`). Prefix length is configurable (allocator uses u64 indices and u128 arithmetic).
- **nixho-ssh**: SSH server crate using `russh`. Manages `ssh_host_keys`, `ssh_client_keys`, and `deployments` tables. Identifies target hostname via destination IPv6 reverse lookup in DNS store. Routes exec commands: `nix-store --serve` (spawned subprocess), `nix-env --set` (profile namespacing + deployment recording), `switch-to-configuration` (intercepted with "Hello nixho" placeholder). Unmapped IPs return command-not-found errors.
- **nixho** (binary): Reads all config from environment variables via `nixho-config`. Starts DNS and SSH servers concurrently.
- **Nix**: Crane builds the Rust app; the NixOS module runs it as a systemd service with env vars.

## Configuration

All configuration is via environment variables:

| Variable | Description | Default |
|---|---|---|
| `NIXHO_COMMAND` | `serve` or `set-ipv4` | `serve` |
| `NIXHO_DB` | SQLite database path | `./nixho.db` |
| `NIXHO_DNS_ZONE` | DNS zone name | `nixho.st` |
| `NIXHO_DNS_PREFIX` | IPv6 prefix in CIDR notation (e.g. `fd00:1::/64`, `2001:db8::/48`) | (required) |
| `NIXHO_DNS_LISTEN` | DNS listen address | `::` |
| `NIXHO_DNS_PORT` | DNS port | `53` |
| `NIXHO_SSH_LISTEN` | SSH listen address | `::` |
| `NIXHO_SSH_PORT` | SSH port | `22` |
| `NIXHO_IPV4_NAME` | Name for set-ipv4 | (required for set-ipv4) |
| `NIXHO_IPV4_ADDR` | IPv4 address | (required for set-ipv4) |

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
