{
  pkgs,
  system,
  bunLock,
}:

let
  platform =
    {
      x86_64-linux = "linux-x64";
      aarch64-linux = "linux-arm64";
      aarch64-darwin = "darwin-arm64";
    }
    .${system};

  resolve =
    lock:
    let
      lines = pkgs.lib.splitString "\n" lock;
      packageEntry =
        pkgs.lib.findSingle (pkgs.lib.hasInfix ''"@biomejs/biome": ["@biomejs/biome@'') null null
          lines;
      version = builtins.head (builtins.match ''.*"@biomejs/biome@([^\"]+)".*'' packageEntry);
      name = "cli-${platform}";
      entry = pkgs.lib.findSingle (pkgs.lib.hasInfix ''"@biomejs/${name}@${version}"'') null null lines;
    in
    {
      inherit entry version;
      hash = builtins.head (builtins.match ".*(sha512-[A-Za-z0-9+/=]+).*" entry);
    };

  resolved = resolve bunLock;
in
{
  inherit (resolved) entry hash version;
  inherit resolve;

  package = pkgs.stdenvNoCC.mkDerivation {
    pname = "biome";
    inherit (resolved) version;
    src = pkgs.fetchurl {
      url = "https://registry.npmjs.org/@biomejs/cli-${platform}/-/cli-${platform}-${resolved.version}.tgz";
      inherit (resolved) hash;
    };
    nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.autoPatchelfHook ];
    buildInputs = [ pkgs.stdenv.cc.cc.lib ];
    installPhase = "install -Dm755 biome $out/bin/biome";
  };
}
