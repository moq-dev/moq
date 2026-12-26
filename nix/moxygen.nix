{
  lib,
  stdenv,
  fetchFromGitHub,
  cmake,
  ninja,
  pkg-config,
  gperf,
  python3,
  perl,
  openssl,
  glog,
  gflags,
  fmt,
  double-conversion,
  boost,
  libevent,
  libsodium,
  zstd,
  zlib,
  c-ares,
  libunwind,
}:
let
  pins = import ./moxygen-sources.nix;
  sources = lib.mapAttrs (_: pin: fetchFromGitHub pin) pins;
in
stdenv.mkDerivation {
  pname = "moxygen-conformance";
  version = "unstable-2026-10-30";
  src = sources.moxygen;
  cmakeDir = "../standalone";
  patches = [
    # The relay conformance profile: request the configured fixture's start,
    # accept track-level priority and END_OF_TRACK after its last object.
    # Its server hunk leaves the CONNECT token check to Proxygen, patched below.
    ./moxygen-profile.patch
  ];
  nativeBuildInputs = [
    cmake
    ninja
    pkg-config
    gperf
    python3
    perl
  ];
  buildInputs = [
    openssl
    glog
    gflags
    fmt
    double-conversion
    boost
    libevent
    libsodium
    zstd
    zlib
    c-ares
    libunwind
  ];
  # The standalone client uses blockingWait, which needs Folly's concrete executor.
  postPatch =
    lib.concatStringsSep "\n" (
      lib.mapAttrsToList (name: source: ''
        cp -R ${source} .vendor-${name}
        chmod -R u+w .vendor-${name}
        patchShebangs .vendor-${name}
        # The upstream export lost Meta's revision files. Restore CMake's
        # metadata from the same pins as the vendored sources.
        mkdir -p build/deps/github_hashes/${pins.${name}.owner}
        printf 'Subproject commit %s\n' '${pins.${name}.rev}' \
          > build/deps/github_hashes/${pins.${name}.owner}/${name}-rev.txt
      '') (builtins.removeAttrs sources [ "moxygen" ])
    )
    + ''
      # Accept the draft 15+ `webtransport-h3` CONNECT token, which clients send
      # because this Proxygen advertises WT_ENABLED=1.
      patch -p1 -d .vendor-proxygen < ${./moxygen-proxygen.patch}
      substituteInPlace moxygen/moqtest/CMakeLists.txt \
        --replace-fail 'moqtest_client PUBLIC' \
          'moqtest_client PUBLIC Folly::folly_executors_manual_executor'
    '';
  preConfigure = lib.concatStringsSep "\n" (
    lib.mapAttrsToList (name: _: ''
      cmakeFlagsArray+=("-DFETCHCONTENT_SOURCE_DIR_${lib.toUpper name}=$PWD/.vendor-${name}")
    '') (builtins.removeAttrs sources [ "moxygen" ])
  );
  cmakeFlags = [
    "-DBUILD_TESTS=OFF"
    "-DBUILD_MOQTEST=ON"
    "-DBUILD_SAMPLES=OFF"
    "-DFETCHCONTENT_FULLY_DISCONNECTED=ON"
  ];
  ninjaFlags = [
    "moqtest_client"
    "moqtest_server"
    "moqtest_verifier_test"
  ];
  installPhase = ''
    runHook preInstall
    mkdir -p $out/bin $out/libexec/moxygen/moqtest $out/share/moxygen
    for executable in moqtest_client moqtest_server; do
      install -m755 moxygen/moqtest/$executable $out/libexec/moxygen/moqtest/$executable
      ln -s $out/libexec/moxygen/moqtest/$executable $out/bin/$executable
    done
    install -m755 $src/moxygen/moqtest/conformance_test.sh $out/share/moxygen/conformance_test.sh
    cp ${./moxygen-sources.nix} $out/share/moxygen/sources.nix
    runHook postInstall
  '';
  meta = {
    description = "Pinned Moxygen client and origin for relay conformance";
    homepage = "https://github.com/facebookexperimental/moxygen";
    license = lib.licenses.asl20;
    platforms = lib.platforms.linux;
  };
}
