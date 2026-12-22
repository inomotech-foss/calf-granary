{
  description = "Build caches for CI runners";

  inputs.ephemeris.url = "git+https://git.inomo.app/inonix/ephemeris";

  outputs =
    inputs@{ ephemeris, ... }:
    ephemeris.lib.mkFlake { inherit inputs; } {
      imports = [
        ephemeris.presets.inomotech
        ./ephemeris.nix
        ./dev.nix
      ];
    };
}
