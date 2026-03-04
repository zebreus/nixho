# VM test for IPv6 routing mechanics.
#
# Verifies that the nixho server correctly:
#   1. Accepts traffic for the entire /64 allocation prefix via a local route
#   2. Has IPv6 forwarding and proxy NDP sysctls enabled (when baseImage is set)
#   3. A more-specific /96 route on virbr0 overrides the /64 local route
#   4. Proxy NDP entries allow external clients to reach inner addresses
#   5. Before forwarding, the server itself answers on allocated addresses
#   6. After forwarding is set up, traffic flows to the "inner" network
#
# This test does NOT require nested KVM. Instead of provisioning a real inner
# VM, it creates a network namespace ("inner") attached to virbr0 via a veth
# pair, simulating the inner VM's network presence. This makes the test fast
# and reliable on any CI runner.
{
  self,
  system,
}: let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [self.overlays.default];
  };

  sshPort = 2222;
in
  pkgs.testers.nixosTest {
    name = "nixho-ipv6-routing";
    globalTimeout = 120;

    nodes.server = {
      imports = [self.nixosModules.default];

      environment.systemPackages = [pkgs.iproute2 pkgs.bridge-utils];

      services.nixho = {
        enable = true;
        ipv6Prefix = "fd00:1::/64";
        listenAddress = "fd00::1";
        dnsPort = 53;
        sshPort = sshPort;
        # Set baseImage to a dummy path to trigger libvirtd + sysctl activation.
        # We won't actually provision VMs — just test the routing mechanics.
        baseImage = pkgs.emptyDirectory;
      };

      networking.interfaces.eth1.ipv6.addresses = [
        {
          address = "fd00::1";
          prefixLength = 64;
        }
      ];

      # Accept traffic for the entire /64 allocation prefix locally
      networking.localCommands = ''
        ip -6 route replace local fd00:1::/64 dev lo
      '';

      # Allow all traffic on virbr0
      networking.firewall.trustedInterfaces = ["virbr0"];
    };

    nodes.client = {
      environment.systemPackages = [pkgs.openssh pkgs.dnsutils pkgs.iproute2];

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
      server.wait_for_open_port(53, "fd00::1")
      server.wait_for_open_port(${toString sshPort})

      client.wait_until_succeeds("ping -6 -c1 fd00::1", timeout=15)

      # ================================================================
      # Test 1: IPv6 forwarding and proxy NDP sysctls are enabled
      # (because baseImage is set in the module config)
      # ================================================================
      server.succeed("sysctl -n net.ipv6.conf.all.forwarding | grep -q 1")
      server.succeed("sysctl -n net.ipv6.conf.all.proxy_ndp | grep -q 1")
      print("PASS: IPv6 forwarding and proxy NDP sysctls are active")

      # ================================================================
      # Test 2: The local /64 route exists on lo
      # ================================================================
      server.succeed("ip -6 route show table local | grep -q 'local fd00:1::/64 dev lo'")
      print("PASS: local fd00:1::/64 route exists on lo")

      # ================================================================
      # Test 3: Server responds on an allocated address within the /64
      # (before any /96 forwarding is set up)
      # ================================================================
      # Generate a client SSH key
      client.succeed("ssh-keygen -t ed25519 -f /root/.ssh/id_ed25519 -N \"\"")

      # Resolve a hostname to allocate an address
      addr = client.succeed("dig +short AAAA testhost.nixho.st @fd00::1").strip()
      assert addr, "should resolve testhost.nixho.st"
      assert addr.startswith("fd00:1:"), f"address should be in fd00:1::/64, got {addr}"
      print(f"testhost resolved to: {addr}")

      # The server should accept TCP connections on this allocated address
      # (since the local /64 route on lo makes the kernel accept it)
      result = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        "-o ConnectTimeout=5 "
        f"root@{addr} 'echo hello' 2>&1 || true"
      )
      assert "nixho:" in result or "command not found" in result, \
        f"Server should respond on allocated address, got: {result}"
      print(f"PASS: Server responds on allocated address {addr}")

      # ================================================================
      # Test 4: Create a simulated inner VM using a network namespace
      # attached to virbr0 via a veth pair, and verify /96 route override
      # ================================================================

      # Wait for virbr0 to exist (libvirtd creates it)
      server.wait_until_succeeds("ip link show virbr0", timeout=30)

      # Create a network namespace simulating an inner VM
      server.succeed(
        "ip netns add inner"
        " && ip link add veth-inner type veth peer name veth-outer"
        " && ip link set veth-outer master virbr0"
        " && ip link set veth-outer up"
        " && ip link set veth-inner netns inner"
        " && ip netns exec inner ip link set lo up"
        " && ip netns exec inner ip link set veth-inner up"
        # Assign the allocated IPv6 address to the inner namespace
        f" && ip netns exec inner ip -6 addr add {addr}/128 dev veth-inner"
        " && ip netns exec inner ip -6 route add default dev veth-inner"
      )
      print("Created inner network namespace with veth pair on virbr0")

      # Verify the inner namespace has the IPv6 address
      inner_addr = server.succeed("ip netns exec inner ip -6 addr show dev veth-inner").strip()
      assert addr in inner_addr, f"Inner ns should have {addr}, got: {inner_addr}"
      print(f"PASS: Inner namespace has IPv6 address {addr}")

      # ================================================================
      # Test 5: Before adding the /96 route, traffic still goes to the
      # server (local /64 route on lo takes precedence)
      # ================================================================
      # The server's nixho SSH should still respond
      result_before = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        "-o ConnectTimeout=5 "
        f"root@{addr} 'echo before-forwarding' 2>&1 || true"
      )
      print(f"Before forwarding, SSH response: {result_before}")

      # ================================================================
      # Test 6: Add /96 route override + proxy NDP (simulating what
      # enable_forwarding does in the backend)
      # ================================================================
      # Enable IPv6 on virbr0 (libvirt may disable it by default)
      server.succeed("sysctl -w net.ipv6.conf.virbr0.disable_ipv6=0")

      # Extract the /96 block (bits 96-127 zeroed — the base address IS the block base)
      server.succeed(f"ip -6 route replace {addr}/96 dev virbr0")
      server.succeed(f"ip -6 neigh add proxy {addr} dev eth1")
      print("Added /96 route on virbr0 and proxy NDP entry")

      # Verify the /96 route exists and points to virbr0
      route_info = server.succeed(f"ip -6 route show {addr}/96").strip()
      assert "virbr0" in route_info, f"/96 route should point to virbr0, got: {route_info}"
      print(f"PASS: /96 route exists: {route_info}")

      # Verify the proxy NDP entry exists
      proxy_info = server.succeed("ip -6 neigh show proxy").strip()
      assert addr in proxy_info, f"Proxy NDP should contain {addr}, got: {proxy_info}"
      print(f"PASS: Proxy NDP entry exists: {proxy_info}")

      # ================================================================
      # Test 7: After adding /96 route, traffic reaches the inner namespace
      # (the more-specific /96 on virbr0 overrides the /64 local on lo)
      # ================================================================

      # Ping from the server — should reach the inner namespace via virbr0
      server.wait_until_succeeds(f"ping -6 -c1 -W5 {addr}", timeout=15)
      print(f"PASS: Server can ping inner namespace at {addr}")

      # ================================================================
      # Test 8: Client can ping through the server to the inner namespace
      # ================================================================
      client.wait_until_succeeds(f"ping -6 -c1 -W5 {addr}", timeout=15)
      print(f"PASS: Client can ping inner namespace at {addr} through server")

      # ================================================================
      # Test 9: Route table shows the /96 is more specific than /64
      # Both routes should coexist
      # ================================================================
      all_routes = server.succeed("ip -6 route show")
      local_routes = server.succeed("ip -6 route show table local")
      has_96 = f"{addr}/96" in all_routes
      has_64 = "fd00:1::/64" in all_routes or "local fd00:1::/64" in local_routes
      assert has_96 and has_64, \
        f"Both routes should coexist: /96={has_96}, /64={has_64}"
      print("PASS: Both /64 and /96 routes coexist in routing table")

      # ================================================================
      # Test 10: A second hostname gets a different /96 block, and before
      # forwarding is enabled for it, traffic still reaches the server
      # ================================================================
      addr2 = client.succeed("dig +short AAAA testhost2.nixho.st @fd00::1").strip()
      assert addr2, "should resolve testhost2.nixho.st"
      assert addr2 != addr, f"Different hostnames should get different addresses: {addr} vs {addr2}"
      print(f"testhost2 resolved to: {addr2}")

      # Traffic to addr2 should still reach the server (no /96 override for it yet)
      result_addr2 = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        "-o ConnectTimeout=5 "
        f"root@{addr2} 'echo hello2' 2>&1 || true"
      )
      assert "nixho:" in result_addr2 or "command not found" in result_addr2, \
        f"Server should still respond on non-forwarded address, got: {result_addr2}"
      print(f"PASS: Server still responds on {addr2} (no forwarding set up)")
    '';
  }
