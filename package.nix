# hub: one command for all of my machines. nixos-config
# wraps it per host with $HUB_CONFIG (home/hub.nix).
{
  lib,
  rustPlatform,
}:
rustPlatform.buildRustPackage {
  pname = "hub";
  version = "0.6.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  meta = {
    description = "One command for all of my machines: deploy, builds, logs, clipboard, wake and sleep";
    homepage = "https://github.com/blockgameentity/hub";
    mainProgram = "hub";
    platforms = lib.platforms.unix;
  };
}
