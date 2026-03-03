# nixho – Agent Guide

A new kind of nixos deployment and provisioning tool. Self contained rust binary plus sqlite db.

## Project Structure

```
nixho/
├── crates/
│   ├── nixho/          # Main binary
├── nix/
│   ├── module.nix      # NixOS systemd service module
│   └── vm-test.nix     # NixOS VM integration test
├── flake.nix           # Nix flake: packages, checks, devShells
└── Cargo.toml          # Rust workspace
```

- **Rust**: Workspace with `nixho` (binary) and `nixho-lib` (library). Keep logic in the lib crate; the binary handles HTTP and CLI.
- **Nix**: Crane builds the Rust app; the NixOS module runs it as a systemd service. VM test verifies the service in a real NixOS VM.

## Build & Run

```bash
# For fast iterations use cargo
cargo build
```

## Testing

**Build rust and run rust unit tests:**
```bash
# Actually also runs rust unit tests even though it's just called nix build
nix build .#nixho
```

**Run the entire test suite** (clippy, tests, fmt, VM test):
```bash
nix flake check
```

- Always run `nix build .#nixho` before committing Rust changes.
- Run `nix flake check` before merging to ensure all checks pass.
- Add or update tests when changing behavior; prefer tests in the lib crates for logic.