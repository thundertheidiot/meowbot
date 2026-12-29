{
  description = "meowbot, a pluggable matrix bot";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # builds the dependencies as their own derivation, so a commit here only
    # rebuilds meowbot itself
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      # headers and libraries libwebrtc (LiveKit, music plugin) builds against
      webrtcInputs =
        pkgs: with pkgs; [
          glib
          libva
          libdrm
          libgbm
          libx11
          libxext
          libxfixes
          libxdamage
          libxrandr
          libxcomposite
          libxtst
          pipewire
        ];
      # webrtc-sys downloads a prebuilt libwebrtc at build time, which the
      # sandbox forbids (and which every fresh target dir would repeat); hand it
      # the same release instead. Bump together with WEBRTC_TAG in
      # webrtc-sys-build when livekit is updated.
      webrtc =
        pkgs:
        let
          release =
            {
              x86_64-linux = {
                arch = "x64";
                hash = "sha256-vPpThrBeJVzcnRWxAqZTWBPz3wOAzaZZJFG6bvKPN64=";
              };
              aarch64-linux = {
                arch = "arm64";
                hash = "sha256-PVbV9skF5oNyIMsQss31agHF6GGDHEsRkLPpO6UR5v0=";
              };
            }
            .${pkgs.stdenv.hostPlatform.system};
        in
        pkgs.fetchzip {
          url = "https://github.com/livekit/rust-sdks/releases/download/webrtc-a545de4/webrtc-linux-${release.arch}-release.zip";
          inherit (release) hash;
        };
    in
    {
      packages = forAll (
        pkgs:
        let
          # webrtc-sys refuses anything but clang (libwebrtc's libc++ ABI)
          craneLib = (crane.mkLib pkgs).overrideScope (_: _: { stdenvSelector = p: p.clangStdenv; });
          args = {
            pname = "meowbot";
            version = "0.1.0";
            # only what cargo reads, so other files don't trigger a rebuild
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./crates
                ./src
                ./examples
                ./vendor/livekit
              ];
            };
            strictDeps = true;
            nativeBuildInputs = [
              pkgs.cmake
              pkgs.perl
              pkgs.pkg-config
              pkgs.makeWrapper
            ];
            # cmake is for aws-lc-sys, not for this package
            dontUseCmakeConfigure = true;
            buildInputs = webrtcInputs pkgs;
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            LK_CUSTOM_WEBRTC = webrtc pkgs;
          };
          # Built in layers, so a commit only rebuilds what it touches: first
          # the crates from Cargo.lock, then our crates that rarely change,
          # with the bot itself still a stub, then the bot.
          deps = craneLib.buildDepsOnly (
            args // { buildPhaseCargoCommand = "cargoWithProfile build --locked"; }
          );
          libs = craneLib.mkCargoDerivation (
            args
            // {
              pname = "meowbot-libs";
              cargoArtifacts = deps;
              cargoVendorDir = craneLib.vendorCargoDeps args;
              src = craneLib.mkDummySrc (
                args
                // {
                  extraDummyScript = ''
                    rm -r $out/crates/matrix $out/vendor/livekit
                    cp -r --no-preserve=mode ${./crates/matrix} $out/crates/matrix
                    cp -r --no-preserve=mode ${./vendor/livekit} $out/vendor/livekit
                  '';
                }
              );
              buildPhaseCargoCommand = "cargoWithProfile build --locked";
              doCheck = true;
              checkPhaseCargoCommand = "cargoWithProfile test --locked --lib --bins --no-run";
              doInstallCargoArtifacts = true;
            }
          );
        in
        {
          default = craneLib.buildPackage (
            args
            // {
              cargoArtifacts = libs;
              # the music plugin decodes songs with ffmpeg
              postInstall = "wrapProgram $out/bin/meowbot --prefix PATH : ${
                pkgs.lib.makeBinPath [ pkgs.ffmpeg-headless ]
              }";
              # the live MeTube test is #[ignore]d, everything else is offline
              doCheck = true;
              # not the examples: they're for development, and the tester
              # compiles matrix-sdk all over again
              cargoTestExtraArgs = "--lib --bins";
              meta = {
                mainProgram = "meowbot";
                license = pkgs.lib.licenses.agpl3Plus;
              };
            }
          );
        }
      );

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
              example = lib.literalExpression "{ radarr_api_key = config.sops.secrets.radarr_api_key.path; }";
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
                inline = lib.filter (k: m ? ${k}) [
                  "password"
                  "access_token"
                ];
                headers = lib.filterAttrs (_: s: (s.headers or { }) != { }) (cfg.settings.services or { });
              in
              map (
                k:
                "services.meowbot.settings.matrix.${k} puts a secret in the world readable nix store; use passwordFile / accessTokenFile"
              ) inline
              ++ lib.mapAttrsToList (
                n: _:
                "services.meowbot.settings.services.${n}.headers ends up in the world readable nix store; put secret headers in header_files with services.meowbot.credentials"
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
        # libwebrtc (music plugin) is built with clang and its own libc++
        default = pkgs.mkShell.override { stdenv = pkgs.clangStdenv; } {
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
            ffmpeg
          ];
          buildInputs = webrtcInputs pkgs;
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
          # lets rust-analyzer find the std sources
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          LK_CUSTOM_WEBRTC = webrtc pkgs;
          # linking the debug binary is most of an incremental rebuild; mold
          # does it in a second or two instead of twenty
          "CARGO_TARGET_${pkgs.stdenv.hostPlatform.rust.cargoEnvVarTarget}_RUSTFLAGS" =
            "-Clink-arg=--ld-path=${pkgs.mold}/bin/ld.mold";

          MEOWBOT_CONFIG = "./meowbot.toml";
        };
      });
    };
}
