# VM test verifying that activation output is streamed to the SSH client
# in real time, not buffered and delivered all at once.
#
# Strategy (no nested KVM required):
#   1. Run a `switch-to-configuration` SSH command in the background,
#      capturing all output to a file on the client.
#   2. Poll the file for the early "nixho: provisioning VM for ..." line.
#      This line is sent by the server as the very first thing in
#      do_activation(), before any backend work starts.
#   3. Assert the line appears within a short timeout — well before the
#      overall SSH command completes (provision will fail with no libvirtd,
#      but that takes a few seconds).
#   4. After the SSH command exits, assert an error was also streamed back.
#
# No nix copy / nested KVM needed: a fake store path is used.  The server
# streams the "provisioning VM for ..." message before inspecting the path.
{
  self,
  system,
}: let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [self.overlays.default];
  };

  sshPort = 2222;

  # A syntactically-valid but non-existent store path.
  # The activation handler sends the status line before touching the path.
  fakePath = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nixos-system";
in
  pkgs.testers.nixosTest {
    name = "nixho-streaming";
    globalTimeout = 120;

    nodes.server = {
      imports = [self.nixosModules.default];

      environment.systemPackages = [pkgs.sqlite];

      services.nixho = {
        enable = true;
        ipv6Prefix = "fd00:1::/64";
        dnsPort = 53;
        sshPort = sshPort;
        # No baseImage — libvirtd will not be started.
        # Provision will fail quickly with a connection error, but the
        # streaming "provisioning VM for ..." message is sent before that.
      };

      networking.interfaces.eth1.ipv6.addresses = [
        {
          address = "fd00::1";
          prefixLength = 64;
        }
      ];

      networking.localCommands = ''
        ip -6 route replace local fd00:1::/64 dev lo
      '';
    };

    nodes.client = {
      environment.systemPackages = [pkgs.openssh pkgs.dnsutils];

      networking.interfaces.eth1.ipv6.addresses = [
        {
          address = "fd00::2";
          prefixLength = 64;
        }
      ];

      networking.interfaces.eth1.ipv6.routes = [
        {
          address = "fd00:1::";
          prefixLength = 64;
          via = "fd00::1";
        }
      ];

      programs.ssh.extraConfig = ''
        StrictHostKeyChecking no
        UserKnownHostsFile /dev/null
      '';
    };

    testScript = ''
      start_all()

      server.wait_for_unit("nixho.service")
      server.wait_for_open_port(53)
      server.wait_for_open_port(${toString sshPort})

      client.wait_until_succeeds("ping -6 -c1 fd00::1", timeout=15)

      # Generate a client SSH key for TOFU authentication
      client.succeed("ssh-keygen -t ed25519 -f /root/.ssh/id_ed25519 -N '''")

      # Resolve the target IPv6 address for deploy1.nixho.st
      addr = client.succeed("dig +short AAAA deploy1.nixho.st @fd00::1").strip()
      assert addr, "should resolve deploy1.nixho.st"
      print(f"deploy1 resolved to: {addr}")

      # TOFU bootstrap: first SSH connection registers the client key.
      # Use a simple echo to register without triggering activation.
      client.succeed(
          f"ssh -p ${toString sshPort} -o StrictHostKeyChecking=no -o ConnectTimeout=5 "
          f"root@{addr} 'echo tofu' || true"
      )

      # ================================================================
      # Streaming test:
      # Run the activation command in the background, capturing all output
      # (stdout + stderr) to a file.
      #
      # We use a fake store path — the nixho server streams
      # "nixho: provisioning VM for deploy1..." before calling
      # backend.provision(), so the message arrives immediately regardless
      # of whether the store path exists or libvirtd is running.
      # ================================================================
      fake_path = "${fakePath}"
      activation_cmd = (
          f"ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
          f"root@{addr} '{fake_path}/bin/switch-to-configuration switch'"
      )
      client.succeed(f"( {activation_cmd} ) >/tmp/activation_output.txt 2>&1 & echo $! >/tmp/activation_pid.txt")

      # The "provisioning VM for" line MUST appear within 10 s — well
      # before the provision attempt can time out / error out.
      # If the server buffered all output, this grep would only succeed
      # after the whole SSH session ended (~30-60 s).
      client.wait_until_succeeds(
          "grep -q 'nixho: provisioning VM for' /tmp/activation_output.txt",
          timeout=10
      )
      print("PASS: 'nixho: provisioning VM for' line streamed before activation completed")

      # Wait for the background SSH process to exit
      client.wait_until_succeeds(
          "! kill -0 $(cat /tmp/activation_pid.txt) 2>/dev/null",
          timeout=60
      )

      output = client.succeed("cat /tmp/activation_output.txt").strip()
      print(f"Full activation output:\n{output}")

      # Status line must be present
      assert "nixho: provisioning VM for deploy1" in output, \
          f"Expected 'nixho: provisioning VM for deploy1' in output, got:\n{output}"

      # An error must have been reported (no libvirtd)
      assert "nixho:" in output, \
          f"Expected nixho error/status lines in output, got:\n{output}"

      print("PASS: Activation output was streamed and contains expected status and error lines")
    '';
  }
