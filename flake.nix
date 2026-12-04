{
  description = "meowbot, a pluggable matrix bot";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAll (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "meowbot";
          version = "0.1.0";
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = with pkgs; [
            cmake
            perl
            pkg-config
          ];
          buildInputs = [ pkgs.sqlite ];
          # nixpkgs sets AWS_LC_SYS_USE_SYSTEM=1, but aws-lc-sys 0.47 needs a
          # newer AWS-LC than nixpkgs ships; build the vendored copy instead
          preBuild = "unset AWS_LC_SYS_USE_SYSTEM";
          # the live MeTube test is #[ignore]d, everything else is offline
          doCheck = true;
          meta = {
            mainProgram = "meowbot";
            license = pkgs.lib.licenses.agpl3Plus;
          };
        };
      });

      nixosModules.default =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        let
          cfg = config.services.meowbot;
          toml = pkgs.formats.toml { };
        in
        {
          options.services.meowbot = {
            enable = lib.mkEnableOption "meowbot matrix bot";
            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
            };
            settings = lib.mkOption {
              type = toml.type;
              default = { };
              description = "meowbot.toml contents, see meowbot.example.toml";
            };
            passwordFile = lib.mkOption {
              type = lib.types.nullOr lib.types.path;
              default = null;
              description = "file with the bot password, only read on first login";
            };
            accessTokenFile = lib.mkOption {
              type = lib.types.nullOr lib.types.path;
              default = null;
              description = "file with an access token (e.g. from continuwuity's `!admin users issue-token`), only read on first start";
            };
            credentials = lib.mkOption {
              type = lib.types.attrsOf lib.types.path;
              default = { };
              example = lib.literalExpression ''{ radarr_api_key = config.sops.secrets.radarr_api_key.path; }'';
              description = ''
                Secret files handed to the service with systemd's LoadCredential,
                so they can stay root-only (the service runs as a DynamicUser,
                which can't read /run/secrets directly). Each one shows up as
                /run/credentials/meowbot.service/<name>; point header_files,
                basic_auth_password_file or a plugin's password_file there.
                Everything in `settings` ends up world readable in the nix store,
                so secrets don't belong there.
              '';
            };
          };

          config = lib.mkIf cfg.enable {
            warnings =
              let
                m = cfg.settings.matrix or { };
                inline = lib.filter (k: m ? ${k}) [ "password" "access_token" ];
                headers = lib.filterAttrs (_: s: (s.headers or { }) != { }) (cfg.settings.services or { });
              in
              map (
                k: "services.meowbot.settings.matrix.${k} puts a secret in the world readable nix store; use passwordFile / accessTokenFile"
              ) inline
              ++ lib.mapAttrsToList (
                n: _: "services.meowbot.settings.services.${n}.headers ends up in the world readable nix store; put secret headers in header_files with services.meowbot.credentials"
              ) headers;
            services.meowbot.settings.matrix = {
              data_dir = lib.mkDefault "/var/lib/meowbot";
              password_file = lib.mkIf (cfg.passwordFile != null) "/run/credentials/meowbot.service/password";
              access_token_file = lib.mkIf (cfg.accessTokenFile != null) "/run/credentials/meowbot.service/token";
            };
            systemd.services.meowbot = {
              description = "meowbot matrix bot";
              wantedBy = [ "multi-user.target" ];
              after = [ "network-online.target" ];
              wants = [ "network-online.target" ];
              serviceConfig = {
                ExecStart = "${lib.getExe cfg.package} ${toml.generate "meowbot.toml" cfg.settings}";
                DynamicUser = true;
                StateDirectory = "meowbot";
                StateDirectoryMode = "0700";
                LoadCredential =
                  lib.optional (cfg.passwordFile != null) "password:${cfg.passwordFile}"
                  ++ lib.optional (cfg.accessTokenFile != null) "token:${cfg.accessTokenFile}"
                  ++ lib.mapAttrsToList (name: path: "${name}:${path}") cfg.credentials;
                Restart = "on-failure";
                RestartSec = 10;
                NoNewPrivileges = true;
                ProtectSystem = "strict";
                ProtectHome = true;
                PrivateTmp = true;
              };
            };
          };
        };

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            rust-analyzer
            cmake
            perl
            pkg-config
            sqlite
            matrix-continuwuity
          ];
          # lets rust-analyzer find the std sources
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";

          MEOWBOT_CONFIG = "./meowbot.toml";
        };
      });
    };
}
