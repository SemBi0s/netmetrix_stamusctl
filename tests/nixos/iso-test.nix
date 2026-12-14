{ pkgs, nmxstamusctl }:

{
  name = "nmxstamusctl-iso-graphical";

  nodes.machine = { config, pkgs, lib, ... }: {
    # Mirror the ISO configuration: LXQt + LightDM + nmxstamusctl
    services.xserver.enable = true;
    services.xserver.desktopManager.lxqt.enable = true;

    services.xserver.displayManager.lightdm = {
      enable = true;
      greeter.enable = false;
      autoLogin.timeout = 0;
    };

    services.displayManager = {
      defaultSession = "lxqt";
      autoLogin = {
        enable = true;
        user = "nixos";
      };
    };

    users.users.nixos = {
      isNormalUser = true;
      extraGroups = [ "wheel" ];
      password = "";
    };

    environment.systemPackages = [ nmxstamusctl ];

    networking.hostName = "nmxstamusctl-live";
    networking.firewall.enable = false;

    virtualisation = {
      memorySize = 4096;
      diskSize = 4096;
      cores = 2;
    };

    system.stateVersion = "25.05";
  };

  testScript = ''
    machine.start()
    machine.wait_for_unit("multi-user.target")

    # 1. Verify display manager starts
    machine.wait_for_unit("display-manager.service")

    # 2. Wait for LXQt desktop session (auto-login)
    machine.wait_until_succeeds("pgrep -u nixos lxqt-session", timeout=60)

    # 3. Verify nmxstamusctl is in PATH
    machine.succeed("which nmxstamusctl")

    # 4. Verify nmxstamusctl runs and outputs version
    output = machine.succeed("nmxstamusctl version")
    print(f"nmxstamusctl version: {output}")
    assert output.strip() != "", "nmxstamusctl version returned empty output"

    # 5. Verify nmxstamusctl help works (basic CLI sanity)
    machine.succeed("nmxstamusctl --help")
  '';
}
