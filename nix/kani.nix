# Kani, the model checker `just rs kani` runs over the harnesses its recipe registers.
#
# Kani is a rustc driver linked against one exact nightly's librustc_driver, so this wraps
# its release bundle with that toolchain, both patched for Nix, instead of the rustup
# install that `cargo kani setup` makes. Bump `version` and `toolchain` together: the
# bundle's rust-toolchain-version names the toolchain, and the build checks it.
{
  pkgs,
  rust-bin,
}:
let
  version = "0.68.0";
  nightly = "2026-08-21";
  toolchain = rust-bin.nightly.${nightly}.minimal;
  # The release's own digests.
  hashes = {
    x86_64-linux = "sha256:32e2b484d73ede0bbf64a2cf0879c4259422497d8aec4ee67d448de9ae7843d3";
    aarch64-linux = "sha256:0042d2688bf1550270def4a79c96aaeea138631818cb4ab5480120f2d51a942c";
  };
  target = pkgs.stdenv.hostPlatform.rust.rustcTarget;
in
pkgs.stdenv.mkDerivation {
  pname = "kani";
  inherit version;
  src = pkgs.fetchurl {
    url = "https://github.com/model-checking/kani/releases/download/kani-${version}/kani-${version}-${target}.tar.gz";
    hash =
      hashes.${pkgs.stdenv.hostPlatform.system}
        or (throw "kani.nix packages Kani for Linux only; macOS needs its dylibs relinked");
  };
  nativeBuildInputs = [
    pkgs.autoPatchelfHook
    pkgs.makeWrapper
  ];
  buildInputs = [
    toolchain
    pkgs.stdenv.cc.cc.lib
  ];
  dontConfigure = true;
  dontBuild = true;
  # The bundled rlibs carry Kani's own metadata.
  dontStrip = true;
  installPhase = ''
    runHook preInstall
    bundled=$(cat rust-toolchain-version)
    if [ "$bundled" != "nightly-${nightly}-${target}" ]; then
      echo "Kani ${version} needs toolchain $bundled; update nix/kani.nix" >&2
      exit 1
    fi
    # kani-driver finds its libraries, and the toolchain, beside its own bin/.
    mkdir -p $out/libexec/kani $out/bin
    cp -r . $out/libexec/kani
    ln -s ${toolchain} $out/libexec/kani/toolchain
    # One driver, which picks its mode from argv[0], as the rustup proxies do.
    for bin in kani cargo-kani; do
      makeWrapper $out/libexec/kani/bin/kani-driver $out/bin/$bin \
        --argv0 $bin \
        --prefix PATH : $out/libexec/kani/bin:${toolchain}/bin
    done
    runHook postInstall
  '';
}
