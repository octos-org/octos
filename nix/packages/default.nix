{
  pkgs,
  lib,
}:

let
  octos-cli = pkgs.callPackage ./cli.nix { };
in

pkgs.buildEnv {
  name = "octos";
  paths = [ octos-cli ];

  passthru = {
    inherit octos-cli;
  };

  meta = with lib; {
    description = "Octos - AI agent harness";
    homepage = "https://github.com/octos-org/octos";
    license = licenses.asl20;
    maintainers = [ ];
    platforms = platforms.linux ++ platforms.darwin;
  };
}
