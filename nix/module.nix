# NixOS module for the Moonshine game streaming server.
#
# Runs moonshine as a *system* service on behalf of a regular user (upstream's
# moonshine@.service template, with start-moonshine.sh's env bootstrapping done
# declaratively), NOT as a systemd user unit: nixos-rebuild switch only manages
# the lifecycle of system units — user units merely get a daemon-reload — so as
# a user unit every change (including a new config store path in ExecStart)
# would need a manual `systemctl --user restart moonshine`. As a system unit
# the switch restarts it automatically whenever the unit or config changes.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.moonshine;

  settingsFormat = pkgs.formats.toml { };

  # The store-managed source of truth, passed straight to the unit. That is
  # safe because moonshine only ever *writes* a config when the given path
  # doesn't exist; all mutable state lives elsewhere and stays out of the
  # store: pairing state in ~/.local/share/moonshine/state.toml and the
  # self-signed TLS cert/key at the $HOME paths in the webserver config
  # ($HOME et al. are expanded by moonshine at runtime via shellexpand).
  configFile = settingsFormat.generate "moonshine-config.toml" cfg.settings;

  runtimeDir = "/run/user/${toString cfg.uid}";

  # The Vulkan implicit-layer manifest on its own, for the driver path below.
  # Everything in hardware.graphics.extraPackages is merged into
  # /run/opengl-driver, and programs.steam puts that lib/ on Steam's FHS
  # library path, so the whole package has no business being in there. The
  # manifest names the layer library by absolute store path, so it is all that
  # needs to go.
  wsiLayer = pkgs.runCommand "ferriscope-wsi-layer" { } ''
    install -Dm644 -t $out/share/vulkan/implicit_layer.d \
      ${cfg.package}/share/vulkan/implicit_layer.d/VkLayer_FERRISCOPE_wsi.*.json
  '';
in
{
  options.services.moonshine = {
    enable = lib.mkEnableOption "Moonshine, a game streaming server for Moonlight clients";

    package = lib.mkPackageOption pkgs "moonshine" { };

    user = lib.mkOption {
      type = lib.types.str;
      example = "alice";
      description = ''
        User to run moonshine as. Streamed applications run as this user, in
        a sandbox, so it should be the user whose Steam library / applications
        you want to stream.
        Lingering is enabled for this user automatically.
      '';
    };

    uid = lib.mkOption {
      type = lib.types.nullOr lib.types.int;
      default = config.users.users.${cfg.user}.uid or null;
      defaultText = lib.literalExpression "config.users.users.<user>.uid";
      example = 1000;
      description = ''
        Numeric uid of {option}`services.moonshine.user`, used to locate the
        user's runtime dir (`/run/user/<uid>`) and session D-Bus socket, and
        to order the service after `user@<uid>.service`. Only needs to be set
        explicitly when the user's uid is allocated rather than declared
        (check with `id -u <user>`).
      '';
    };

    settings = lib.mkOption {
      inherit (settingsFormat) type;
      default = { };
      example = lib.literalExpression ''
        {
          name = "Moonshine";
          application = [
            {
              title = "Steam";
              command = [ "/run/current-system/sw/bin/steam" "-steamos3" "steam://open/bigpicture" ];
              steam_integration = true;
            }
          ];
        }
      '';
      description = ''
        Moonshine configuration, generated into a TOML file in the store and
        passed to the daemon. Settings left out fall back to upstream's
        defaults (note: the default application list points at
        `/usr/bin/steam`, so you will want to at least set `application`).
        See <https://github.com/hgaiser/moonshine> for the format.
      '';
    };

    logFilter = lib.mkOption {
      type = lib.types.str;
      default = "moonshine=info";
      example = "moonshine=info,moonshine::tls=error";
      description = ''
        Value for `MOONSHINE_LOG` (env_logger-style filter). The example
        additionally silences the WARN logged for every dropped TLS probe —
        a Moonlight client idling on its Computers screen polls the HTTPS
        port every 5s, spamming "TLS handshake failed" into the journal.
      '';
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Open Moonshine's ports in the firewall: HTTP pairing/discovery,
        HTTPS, RTSP and the control panel over TCP; mDNS discovery, the
        browser stream, and video/control/audio/microphone over UDP. Port
        numbers follow {option}`services.moonshine.settings` where set. The
        control panel and the browser stream still refuse other computers
        until `settings.ui.allowed_networks` allows them. Moonshine is not
        designed for public networks — only enable this on a LAN or
        VPN-facing firewall.
      '';
    };
  };

  disabledModules = [ "services/networking/moonshine.nix" ];

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.uid != null;
        message = ''
          services.moonshine.uid could not be derived: users.users.${cfg.user}.uid
          is not declared. Set services.moonshine.uid to `id -u ${cfg.user}`
          (or declare a fixed uid for the user).
        '';
      }
    ];

    # Puts `moonshine` on PATH for the healthcheck and pairing subcommands, and
    # is how the polkit rule below gets picked up.
    environment.systemPackages = [ cfg.package ];

    # ferriscope's WSI layer routes a game's swapchain frames into the
    # compositor. It is an *implicit* layer, so the loader has to find its
    # manifest by scanning, and a store path is only scanned when it is listed
    # in XDG_DATA_DIRS. Nothing here has that: a systemd system service gets no
    # XDG_DATA_DIRS, and neither does the user instance that launches the games
    # when it was started by lingering rather than by a graphical login.
    # Without it everything silently falls back to rendering through Xwayland.
    #
    # nixpkgs builds the loader with SYSCONFDIR=/run/opengl-driver/share, which
    # it always scans, environment or not. So install the layer there: the
    # NixOS counterpart of the /etc/vulkan/implicit_layer.d drop that upstream's
    # install script does on atomic distributions. Only the 64-bit driver path:
    # the layer is built for the host architecture only, and a 32-bit game
    # presents through Xwayland, as it does under gamescope.
    hardware.graphics = {
      # Needed regardless of the layer: this option is what creates
      # /run/opengl-driver, which is where the package resolves its Vulkan
      # loader and the NVIDIA userspace driver from.
      enable = true;
      extraPackages = [ wsiLayer ];
    };

    # Grants the `input` group + active-seat ACLs on /dev/uhid, which Moonshine
    # uses to create the virtual gamepads, and on /dev/uinput, which its uinput
    # proxy uses for the devices that sandboxed applications create.
    services.udev.packages = [ cfg.package ];

    # Loads uinput and gives /dev/uinput to the `uinput` group. Its rule runs
    # after the package's, so on NixOS that group (not `input`) owns
    # /dev/uinput; the active-seat ACL still applies.
    hardware.uinput.enable = true;

    # Group that the suspend-inhibit polkit rule (shipped in the package)
    # allows to hold a block-type sleep inhibitor. The service runs with it
    # (SupplementaryGroups below), so the user does not have to join it:
    # polkit gets the groups of the process from the D-Bus daemon. See TIPS.md.
    # The rule itself needs no wiring here: nixpkgs builds polkit with
    # --datadir=/run/current-system/sw/share and its module links
    # /share/polkit-1 into the system path, so
    # share/polkit-1/rules.d/50-moonshine-inhibit-sleep.rules is picked up
    # from environment.systemPackages above. Without polkitd, logind refuses the
    # inhibitor to every process that does not run as root.
    security.polkit.enable = true;
    users.groups.moonshine = { };

    # Moonshine's virtual gamepads (upstream ships this as a modules-load.d
    # drop-in). uinput comes from hardware.uinput above.
    boot.kernelModules = [
      "uhid"
      # Moonshine's uinput proxy for applications in the sandbox.
      "cuse"
    ];

    # Keep the user's systemd instance and its session D-Bus alive from boot,
    # independent of any graphical login — moonshine needs both. This is what
    # upstream's `loginctl enable-linger` install step does.
    users.users.${cfg.user}.linger = true;

    systemd.services.moonshine = {
      description = "Moonshine game streaming server (Moonlight protocol)";
      wantedBy = [ "multi-user.target" ];
      # The user manager owns the runtime dir and the session bus, and its
      # environment is the base of the applications' environment.
      requires = [ "user@${toString cfg.uid}.service" ];
      after = [ "user@${toString cfg.uid}.service" ];
      # The compositor spawns Xwayland (X11 games, i.e. most of Steam, run
      # under it) from the unit's PATH.
      # bubblewrap: Moonshine starts every application in a sandbox.
      # pipewire and wireplumber: each session runs its own, for its audio.
      path = [
        pkgs.xwayland
        pkgs.bubblewrap
        pkgs.pipewire
        pkgs.wireplumber
      ];
      environment = {
        MOONSHINE_LOG = cfg.logFilter;
        # What the user manager would have provided, set by hand as in
        # upstream's start-moonshine.sh: the Wayland socket goes in the
        # runtime dir, and the apps get the session bus.
        XDG_RUNTIME_DIR = runtimeDir;
        DBUS_SESSION_BUS_ADDRESS = "unix:path=${runtimeDir}/bus";
      };
      serviceConfig = {
        User = cfg.user;
        # /dev/dri render nodes are video-group on NixOS. The `input` group is
        # deliberately NOT granted here: the games in the sandbox inherit the
        # service's groups, and `input` would give them every input device.
        # Headless users who want gamepads must add the user to `uinput` and
        # `input`.
        # `moonshine` gives the service and its games the stream's gamepads and
        # /dev/cuse (the uinput proxy), and lets it keep the computer awake.
        SupplementaryGroups = [
          "video"
          "moonshine"
        ];
        ExecStart = "${lib.getExe cfg.package} ${configFile}";
        Restart = "on-failure";
        RestartSec = 5;
        # The sandbox gives each application a systemd user manager of its own,
        # which must create its own cgroups. Moonshine runs in the `main` subgroup.
        Delegate = true;
        DelegateSubgroup = "main";
      };
    };

    networking.firewall = lib.mkIf cfg.openFirewall {
      allowedTCPPorts = [
        (cfg.settings.ui.port or 47990)
        (cfg.settings.webserver.port_https or 47984)
        (cfg.settings.webserver.port or 47989)
        (cfg.settings.stream.port or 48010)
      ];
      allowedUDPPorts = [
        5353
        (cfg.settings.ui.port or 47990)
        (cfg.settings.stream.video.port or 47998)
        (cfg.settings.stream.control.port or 47999)
        (cfg.settings.stream.audio.port or 48000)
        (cfg.settings.stream.audio.microphone_port or 48001)
      ];
    };
  };
}
