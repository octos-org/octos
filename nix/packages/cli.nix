{
  lib,
  stdenv,
  rustPlatform,
}:

let
  src = lib.cleanSource ../../.;
  cargoToml = builtins.fromTOML (builtins.readFile (src + "/crates/octos-cli/Cargo.toml"));
  workspaceToml = builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"));
  rustTarget = stdenv.hostPlatform.rust.rustcTarget;
in

rustPlatform.buildRustPackage {
  inherit src;
  pname = cargoToml.package.name;
  version = workspaceToml.workspace.package.version or cargoToml.package.version;

  cargoLock.lockFile = src + "/Cargo.lock";

  doCheck = false;

  cargoBuildFlags = [
    "--bin"
    "octos"
  ];

  installPhase = ''
    runHook preInstall
    mkdir -p $out/bin
    install -Dm755 ./target/${rustTarget}/release/octos $out/bin/octos
    runHook postInstall
  '';
}
