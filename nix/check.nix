{
  self,
  nixpkgs,
  system,
}: let
  pkgs = nixpkgs.legacyPackages.${system};
  inherit (nixpkgs) lib;
  evaluate = settings:
    (lib.nixosSystem {
      inherit system;
      modules = [
        self.nixosModules.default
        {
          boot.isContainer = true;
          system.stateVersion = "26.05";
          services.srvctl = settings;
        }
      ];
    }).config;
  settings = {
    enable = true;
    user = "deploy";
    directory = "/opt/stacks";
    interval = "30s";
    ssh = {
      urlFile = "/run/keys/url";
      identityFile = "/run/keys/identity";
      knownHostsFile = "/run/keys/known_hosts";
    };
    forge = {
      tokenFile = "/run/keys/token";
      context = "srv-validate / validate (push)";
    };
    failureUnits = ["notify@%N.service"];
  };
  off = evaluate {};
  on = evaluate settings;
  service = on.systemd.services.srvctl;
  unit = on.systemd.units."srvctl.service".text;
  includes = s: lib.hasInfix s unit;
  # Whether an option of the changed settings fails to evaluate.
  rejected = option: change:
    !(builtins.tryEval (builtins.deepSeq (lib.getAttrFromPath option (evaluate (lib.recursiveUpdate settings change)).services.srvctl) true)).success;
  cli = lib.removeSuffix " sync" service.serviceConfig.ExecStart;
in
  assert !(off.systemd.services ? srvctl) && !(off.systemd.timers ? srvctl);
  assert service.serviceConfig.User == "deploy";
  assert lib.hasSuffix "/bin/srvctl sync" service.serviceConfig.ExecStart;
  assert service.onFailure == ["notify@%N.service"];
  assert !service.restartIfChanged;
  assert service.environment.SRVCTL_FORGE == "forgejo";
  assert service.environment.SRVCTL_CONTEXT == "srv-validate / validate (push)";
  assert service.serviceConfig.LoadCredential
  == [
    "url:/run/keys/url"
    "identity:/run/keys/identity"
    "known_hosts:/run/keys/known_hosts"
    "token:/run/keys/token"
  ];
  assert includes "ReadWritePaths=/opt/stacks" && includes "ProtectSystem=strict";
  # Git must not create files in the checkout that containers cannot read.
  assert includes "UMask=0022" && !(includes "DynamicUser");
  # A hidden /dev or /tmp would make an existing bind source look missing.
  assert !(includes "PrivateDevices") && !(includes "PrivateTmp");
  assert on.systemd.timers.srvctl.timerConfig.OnUnitInactiveSec == "30s";
  assert !(rejected ["interval"] {});
  assert rejected ["interval"] {interval = "0min";};
  assert rejected ["ssh" "identityFile"] {ssh.identityFile = "/nix/store/fake-private-key";};
  assert rejected ["forge" "type"] {forge.type = "github";};
  # Settings of 0.1 fail loudly instead of being ignored.
  assert rejected ["interval"] {mode = "auto";};
  assert rejected ["interval"] {ciTokenFile = "/run/keys/token";};
  assert !(builtins.tryEval (evaluate {enable = true;}).systemd.units."srvctl.service".text).success;
    pkgs.runCommand "srvctl-module-check" {} ''
      ${cli} --version
      # The operator's commands find the checkout that the unit uses.
      grep -q /opt/stacks ${cli}
      touch "$out"
    ''
