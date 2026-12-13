{self}: {
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.srvctl;
  inherit (lib) mkOption types;
  # Runtime files are named by path and loaded by systemd, never copied to the store.
  runtimePath = types.addCheck types.str (p:
    lib.hasPrefix "/" p
    && !lib.hasPrefix "/nix/store/" p
    && !builtins.hasContext p);
  transport = pkgs.writeShellScript "srvctl-ssh" ''
    exec ${pkgs.openssh}/bin/ssh -F /dev/null -a -o BatchMode=yes \
      -o IdentitiesOnly=yes -o IdentityAgent=none -o ConnectTimeout=15 \
      -o StrictHostKeyChecking=yes -o UpdateHostKeys=no -o GlobalKnownHostsFile=/dev/null \
      -o "UserKnownHostsFile=$CREDENTIALS_DIRECTORY/known_hosts" \
      -i "$CREDENTIALS_DIRECTORY/identity" "$@"
  '';
  # The same wrapped program serves the unit and the operator, so `status`
  # and `retry` use the tools and the checkout the poll uses.
  cli = pkgs.runCommand "srvctl-wrapped" {nativeBuildInputs = [pkgs.makeWrapper];} ''
    makeWrapper ${lib.getExe cfg.package} $out/bin/srvctl \
      --prefix PATH : ${lib.makeBinPath [pkgs.coreutils pkgs.gitMinimal pkgs.docker-client pkgs.docker-compose pkgs.curl]} \
      --set-default SRVCTL_DIRECTORY ${lib.escapeShellArg cfg.directory}
  '';
in {
  options.services.srvctl = {
    enable = lib.mkEnableOption "deployment of Compose projects from a Git checkout";
    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "srvctl.packages.<system>.default";
      description = "Package providing the srvctl executable.";
    };
    directory = mkOption {
      type = runtimePath;
      default = "/srv";
      description = "The checkout of the service repository. The runner fast-forwards it and runs Compose in it.";
    };
    user = mkOption {
      type = types.str;
      description = "Owner of the checkout and member of the docker group. The service runs as this user.";
    };
    interval = mkOption {
      type = types.strMatching "[1-9][0-9]*(s|min|h|d)";
      default = "5min";
      description = "Delay from the end of one poll to the next, e.g. 30s or 5min.";
    };
    ssh = {
      urlFile = mkOption {
        type = runtimePath;
        description = "Path to a file containing the ssh:// URL of the repository.";
      };
      identityFile = mkOption {
        type = runtimePath;
        description = "Path to a dedicated read-only SSH deploy key.";
      };
      knownHostsFile = mkOption {
        type = runtimePath;
        description = "Path to the pinned SSH host keys of the forge.";
      };
    };
    forge = {
      type = mkOption {
        type = types.enum ["forgejo"];
        default = "forgejo";
        description = "How to ask for a commit's validation status. forgejo also fits Gitea.";
      };
      tokenFile = mkOption {
        type = runtimePath;
        description = "Path to a read-only API token for the repository.";
      };
      context = mkOption {
        type = types.str;
        example = "srv-validate / validate (push)";
        description = "Name of the commit status that must succeed before a commit is deployed.";
      };
    };
    failureUnits = mkOption {
      type = types.listOf types.str;
      default = [];
      description = "Systemd units to start when a poll fails, which it does once per new problem.";
      example = ["notify-admin@%N.service"];
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [cli];
    systemd.services.srvctl = {
      description = "Bring ${cfg.directory} and its Compose projects to validated main";
      onFailure = cfg.failureUnits;
      # A rebuild must not kill Compose in the middle of a rollout. The next
      # poll runs the new version.
      restartIfChanged = false;
      after = ["network-online.target" "docker.service"];
      wants = ["network-online.target"];
      unitConfig.RequiresMountsFor = [cfg.directory];
      environment = {
        SRVCTL_FORGE = cfg.forge.type;
        SRVCTL_CONTEXT = cfg.forge.context;
        GIT_SSH = toString transport;
        GIT_SSH_VARIANT = "ssh";
        GIT_ALLOW_PROTOCOL = "ssh";
      };
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${cli}/bin/srvctl sync";
        User = cfg.user;
        # Every step has its own limit, and a poll over many projects may take
        # long. This only ends a poll that hangs, so that it fails visibly.
        TimeoutStartSec = "12h";
        # Files that Git writes into the checkout must stay readable for containers.
        UMask = "0022";
        LoadCredential = [
          "url:${cfg.ssh.urlFile}"
          "identity:${cfg.ssh.identityFile}"
          "known_hosts:${cfg.ssh.knownHostsFile}"
          "token:${cfg.forge.tokenFile}"
        ];
        # The docker group is equivalent to root, so none of this is a boundary.
        # It keeps mistakes of the runner itself inside the checkout. Nothing
        # is hidden: the runner has to see the host's paths, /dev and /tmp
        # included, to tell whether a bind source exists.
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ReadWritePaths = [cfg.directory "/tmp"];
        ProtectHome = "read-only";
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictSUIDSGID = true;
        RestrictAddressFamilies = ["AF_UNIX" "AF_INET" "AF_INET6"];
      };
    };
    systemd.timers.srvctl = {
      description = "Poll for srvctl";
      wantedBy = ["timers.target"];
      timerConfig = {
        OnBootSec = "1min";
        OnUnitInactiveSec = cfg.interval;
        AccuracySec = "1s";
        Unit = "srvctl.service";
      };
    };
  };
}
