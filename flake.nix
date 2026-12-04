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
          };

          config = lib.mkIf cfg.enable {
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
                  ++ lib.optional (cfg.accessTokenFile != null) "token:${cfg.accessTokenFile}";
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
