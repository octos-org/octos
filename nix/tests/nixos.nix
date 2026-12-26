{
  pkgs,
  octosModule,
}:

pkgs.testers.nixosTest {
  name = "octos-nixos-test";

  nodes.machine = {
    imports = [ octosModule ];
    programs.octos = {
      enable = true;
      service = {
        enable = true;
        port = 50080;
        dataDir = "/var/lib/octos-test";
        adminToken = "test-token";
      };
    };
  };

  testScript = ''
    machine.wait_for_unit("octos-serve.service")
    machine.wait_for_open_port(50080)

    # Check if custom data directory was created with correct permissions
    machine.succeed("ls -ld /var/lib/octos-test | grep '^drwxrwx---'")

    # Check if octos version works
    machine.succeed("octos --version")

    # Verify the service is actually responding on the custom port
    machine.succeed("curl -f http://127.0.0.1:50080")
  '';
}
