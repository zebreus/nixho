{
  self,
  system,
}:
let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [ self.overlays.default ];
  };
in
pkgs.testers.nixosTest {
  name = "nixho-dns-resolver";
  globalTimeout = 120;

  nodes.server = {
    imports = [ self.nixosModules.default ];

    services.nixho = {
      enable = true;
      ipv6Prefix = "fd00:1::";
      ipv6PrefixLen = 64;
      ipv6PrefixCustomerLen = 96;
      dnsPort = 53;
    };

    networking.interfaces.eth1.ipv6.addresses = [
      {
        address = "fd00::1";
        prefixLength = 64;
      }
    ];
  };

  nodes.client = {
    environment.systemPackages = [ pkgs.dnsutils ];

    networking.interfaces.eth1.ipv6.addresses = [
      {
        address = "fd00::2";
        prefixLength = 64;
      }
    ];

    services.resolved = {
      enable = true;
      settings.Resolve.Domains = [ "~nixho.st" ];
    };
    networking.nameservers = [ "fd00::1" ];
  };

  testScript = ''
    start_all()

    server.wait_for_unit("nixho.service")
    server.wait_for_open_port(53)

    client.wait_for_unit("systemd-resolved.service")
    client.wait_until_succeeds("ping -6 -c1 fd00::1", timeout=15)

    client.succeed("resolvectl status")

    # --- Test 1: Forward AAAA lookup assigns an address in the prefix ---
    addr1 = client.succeed("dig +short AAAA host1.nixho.st").strip()
    assert addr1, "AAAA query should return an address"
    print(f"host1 got address: {addr1}")

    # --- Test 2: Idempotent – same name returns same address ---
    addr1_again = client.succeed("dig +short AAAA host1.nixho.st").strip()
    assert addr1 == addr1_again, f"Expected same address, got {addr1} vs {addr1_again}"

    # --- Test 3: Different names get different addresses ---
    addr2 = client.succeed("dig +short AAAA host2.nixho.st").strip()
    assert addr2, "AAAA query for host2 should return an address"
    assert addr1 != addr2, f"Different names should differ: {addr1} vs {addr2}"
    print(f"host2 got address: {addr2}")

    # --- Test 4: Addresses are in the expected /64 prefix ---
    assert addr1.startswith("fd00:1:"), f"addr1 should be in fd00:1::/64, got {addr1}"
    assert addr2.startswith("fd00:1:"), f"addr2 should be in fd00:1::/64, got {addr2}"

    # --- Test 5: Reverse PTR lookup (IPv6) ---
    ptr_result = client.succeed(f"dig +short -x {addr1} @fd00::1").strip()
    assert "host1.nixho.st" in ptr_result, f"PTR should contain host1.nixho.st, got: {ptr_result}"

    ptr_result2 = client.succeed(f"dig +short -x {addr2} @fd00::1").strip()
    assert "host2.nixho.st" in ptr_result2, f"PTR should contain host2.nixho.st, got: {ptr_result2}"

    # --- Test 6: SOA record exists ---
    soa = client.succeed("dig SOA nixho.st")
    assert "SOA" in soa, f"SOA query should return SOA record, got: {soa}"
    assert "ns1.nixho.st" in soa, f"SOA should reference ns1.nixho.st, got: {soa}"

    # --- Test 6b: NS record for zone apex ---
    ns_result = client.succeed("dig +short NS nixho.st @fd00::1").strip()
    assert "ns1.nixho.st" in ns_result, f"NS should reference ns1.nixho.st, got: {ns_result}"

    # --- Test 7: A record is empty before set-ipv4, present after ---
    # Use @fd00::1 to bypass resolved caching of the empty response
    a_empty = client.succeed("dig +short A host1.nixho.st @fd00::1").strip()
    assert a_empty == "", f"A record should be empty before set-ipv4, got: {a_empty}"

    server.succeed(
      "NIXHO_COMMAND=set-ipv4 "
      "NIXHO_DB=/var/lib/nixho/nixho.db "
      "NIXHO_IPV6_PREFIX=fd00:1:: "
      "NIXHO_IPV6_PREFIX_LEN=64 "
      "NIXHO_IPV6_PREFIX_CUSTOMER_LEN=96 "
      "NIXHO_IPV4_INTERNAL_PREFIX=192.168.2.0 "
      "NIXHO_IPV4_INTERNAL_PREFIX_LEN=24 "
      "NIXHO_IPV4_NAME=host1 "
      "NIXHO_IPV4_ADDR=192.168.1.100 "
      "${pkgs.nixho}/bin/nixho"
    )

    a_result = client.succeed("dig +short A host1.nixho.st @fd00::1").strip()
    assert a_result == "192.168.1.100", f"A record should be 192.168.1.100, got: {a_result}"

    # --- Test 8: Reverse IPv4 lookup ---
    ptr_v4 = client.succeed("dig +short -x 192.168.1.100 @fd00::1").strip()
    assert "host1.nixho.st" in ptr_v4, f"IPv4 PTR should resolve, got: {ptr_v4}"

    # --- Test 9: getent hosts (NSS integration via systemd-resolved) ---
    getent_out = client.succeed("getent hosts host1.nixho.st").strip()
    assert addr1 in getent_out, f"getent should resolve to {addr1}, got: {getent_out}"
    print(f"getent resolved: {getent_out}")

    # --- Test 10: resolvectl query ---
    resolvectl_out = client.succeed("resolvectl query host1.nixho.st")
    assert addr1 in resolvectl_out, f"resolvectl should show {addr1}, got: {resolvectl_out}"
    print(f"resolvectl resolved: {resolvectl_out}")
  '';
}
