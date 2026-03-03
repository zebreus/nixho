{
  self,
  system,
}: let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [self.overlays.default];
  };
in
  pkgs.testers.nixosTest {
    name = "nixho";
    globalTimeout = 45;

    nodes.machine = {
      imports = [self.nixosModules.default];
      services.nixho = {
        enable = true;
        port = 8080;
      };
    };

    testScript = ''
      machine.wait_for_unit("nixho.service")
      machine.wait_for_open_port(8080)
      response = machine.succeed("curl -f http://localhost:8080")
      assert "Hello from nixho" in response, f"Unexpected response: {response}"
    '';
  }
