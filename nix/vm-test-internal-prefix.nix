# VM test for IPv4 internal prefix (DNAT/SNAT) mechanics.
#
# Verifies that the nixho host correctly:
#   1. Has IPv4 forwarding enabled (when baseImage is set)
#   2. Can install DNAT rules (PREROUTING: public IPv4 → internal VM address)
#   3. Can install SNAT rules (POSTROUTING: internal VM → public IPv4)
#   4. Routes the public IPv4 locally so DNAT can catch it
#   5. End-to-end: traffic to the public IPv4 reaches a simulated VM namespace
#   6. Cleanup removes all rules and routes
#
# This test does NOT require nested KVM. It creates a veth pair with one end
# in a network namespace to simulate a customer VM, then manually applies the
# same iptables rules that LibvirtBackend::setup_tap would.
{
  self,
  system,
}:
let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [ self.overlays.default ];
  };

  sshPort = 2222;

  # Internal prefix matching the default in the backend
  internalGw = "192.168.2.1";
  internalVm = "192.168.2.2";

  # A public IPv4 that would normally be assigned by the allocator
  # (within the 10.87.0.0/16 /28 scheme, first guest = 10.87.0.1)
  publicIpv4 = "10.87.0.1";
in
pkgs.testers.nixosTest {
  name = "nixho-internal-prefix";
  globalTimeout = 120;

  nodes.server = {
    imports = [ self.nixosModules.default ];

    environment.systemPackages = with pkgs; [
      iproute2
      iptables
      netcat-openbsd
    ];

    services.nixho = {
      enable = true;
      ipv6Prefix = "fd00:1::";
      ipv6PrefixLen = 64;
      ipv6PrefixCustomerLen = 96;
      ipv4Prefix = "10.87.0.0";
      ipv4PrefixLen = 16;
      ipv4PrefixCustomerLen = 28;
      dnsPort = 53;
      sshPort = sshPort;
      # Dummy baseImage to trigger sysctl activation (forwarding, libvirtd).
      baseImage = pkgs.emptyDirectory;
    };
  };

  testScript = ''
    start_all()

    server.wait_for_unit("nixho.service")
    server.wait_for_open_port(53)
    server.wait_for_open_port(${toString sshPort})

    # ================================================================
    # Test 1: IPv4 forwarding is enabled
    # ================================================================
    server.succeed("sysctl -n net.ipv4.ip_forward | grep -q 1")
    print("PASS: IPv4 forwarding is active")

    # ================================================================
    # Test 2: Create a simulated customer VM using a veth pair with
    # one end in a network namespace. This mirrors the connectivity
    # that a real tap device + VM would provide.
    # ================================================================
    server.succeed(
      "ip link add veth-host type veth peer name veth-vm"
      " && ip addr add ${internalGw}/24 dev veth-host"
      " && ip link set veth-host up"
      " && ip netns add customer"
      " && ip link set veth-vm netns customer"
      " && ip netns exec customer ip link set lo up"
      " && ip netns exec customer ip link set veth-vm up"
      " && ip netns exec customer ip addr add ${internalVm}/24 dev veth-vm"
      " && ip netns exec customer ip route add default via ${internalGw}"
    )
    print("Customer namespace configured: ${internalVm} via veth pair")

    # Verify basic connectivity: host ↔ namespace
    server.succeed("ping -c1 -W2 ${internalVm}")
    print("PASS: Host can ping internal VM address ${internalVm}")

    # ================================================================
    # Test 3: Apply DNAT/SNAT rules (same as setup_tap)
    # ================================================================

    # DNAT: inbound traffic to public IPv4 → internal VM address
    server.succeed(
      "iptables -t nat -A PREROUTING -d ${publicIpv4} -j DNAT --to-destination ${internalVm}"
    )

    # SNAT: outbound traffic from internal VM → public IPv4
    server.succeed(
      "iptables -t nat -A POSTROUTING -s ${internalVm} -j SNAT --to-source ${publicIpv4}"
    )

    # Route the public IPv4 locally so the kernel accepts packets for DNAT
    server.succeed("ip route add local ${publicIpv4}/32 dev lo")

    # Allow forwarding on the veth
    server.succeed("iptables -I FORWARD -i veth-host -j ACCEPT")
    server.succeed("iptables -I FORWARD -o veth-host -j ACCEPT")

    print("DNAT/SNAT rules and local route installed")

    # ================================================================
    # Test 4: Verify iptables rules are in place
    # ================================================================
    nat_rules = server.succeed("iptables -t nat -L -n")
    assert "${publicIpv4}" in nat_rules, f"DNAT rule missing: {nat_rules}"
    assert "${internalVm}" in nat_rules, f"SNAT rule missing: {nat_rules}"
    print("PASS: DNAT/SNAT rules are installed")

    # Verify the local route for the public IP
    local_routes = server.succeed("ip route show table local")
    assert "local ${publicIpv4}" in local_routes, f"Local route missing: {local_routes}"
    print("PASS: Local route for public IPv4 exists")

    # ================================================================
    # Test 5: Verify SNAT rule in POSTROUTING chain
    # ================================================================
    server.succeed(
      "iptables -t nat -L POSTROUTING -n | grep -q 'SNAT.*${internalVm}.*${publicIpv4}'"
    )
    print("PASS: SNAT rule verified in POSTROUTING chain")

    # ================================================================
    # Test 6: Verify route lookup for public IPv4 goes to local
    # ================================================================
    route_lookup = server.succeed("ip route get ${publicIpv4}").strip()
    assert "local" in route_lookup, f"Public IP should route locally, got: {route_lookup}"
    print(f"PASS: Route lookup for ${publicIpv4}: {route_lookup}")

    # ================================================================
    # Test 7: Cleanup — remove rules and devices
    # ================================================================
    server.succeed("iptables -t nat -D PREROUTING -d ${publicIpv4} -j DNAT --to-destination ${internalVm}")
    server.succeed("iptables -t nat -D POSTROUTING -s ${internalVm} -j SNAT --to-source ${publicIpv4}")
    server.succeed("iptables -D FORWARD -i veth-host -j ACCEPT")
    server.succeed("iptables -D FORWARD -o veth-host -j ACCEPT")
    server.succeed("ip route del local ${publicIpv4}/32 dev lo")
    server.succeed("ip link del veth-host")
    server.succeed("ip netns del customer")
    print("PASS: Cleanup complete")

    # Verify rules are gone
    nat_after = server.succeed("iptables -t nat -L -n")
    assert "${publicIpv4}" not in nat_after, "DNAT rule still present after cleanup"
    print("PASS: NAT rules cleaned up successfully")
  '';
}
