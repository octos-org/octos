{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  openssl,
  features ? [ ],
}:

let
  inherit (lib)
    cleanSource
    concatStringsSep
    lessThan
    optionals
    sort
    unique
    ;

  src = cleanSource ../../.;
  cargoToml = builtins.fromTOML (builtins.readFile (src + "/crates/octos-cli/Cargo.toml"));
  workspaceToml = builtins.fromTOML (builtins.readFile (src + "/Cargo.toml"));

  supportedChannels = [
    "discord"
    "email"
    "feishu"
    "telegram"
    "wecom"
  ];
  supportedFeatures = supportedChannels ++ [ "api" ];

  # sort + dedup ensures same set always produces same derivation hash
  cargoFeatures = unique (sort lessThan features);

  cargoFeaturesString = concatStringsSep "," cargoFeatures;
  rustTarget = stdenv.hostPlatform.rust.rustcTarget;
in

rustPlatform.buildRustPackage {
  inherit src;
  pname = cargoToml.package.name;
  version = workspaceToml.workspace.package.version or cargoToml.package.version;

  cargoLock.lockFile = src + "/Cargo.lock";

  doCheck = false;

  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ openssl ];

  cargoBuildFlags = [
    "-p"
    "octos-cli"
  ]
  ++ optionals (cargoFeatures != [ ]) [
    "--features"
    cargoFeaturesString
  ];

  installPhase = ''
    runHook preInstall
    mkdir -p $out/bin
    install -Dm755 ./target/${rustTarget}/release/octos $out/bin/octos
    runHook postInstall
  '';

  passthru = {
    inherit supportedChannels supportedFeatures;
  };
}
