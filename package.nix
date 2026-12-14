# hub: one command for all of my machines (and `mutq`, its queue). nixos-config
# wraps it per host with $HUB_CONFIG (home/hub.nix).
{
  lib,
  rustPlatform,
}:
rustPlatform.buildRustPackage {
  pname = "hub";
  version = "0.5.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  postInstall = ''
    ln -s hub $out/bin/mutq
  '';
  meta = {
    description = "One command for all of my machines: deploy, builds, logs, clipboard, the mutation-testing queue, wake and sleep";
    homepage = "https://github.com/blockgameentity/hub";
    mainProgram = "hub";
    platforms = lib.platforms.unix;
  };
}
