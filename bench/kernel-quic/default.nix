# The kernel QUIC module, libquic, the kquic benchmark, and the VM that runs the matrix.
{ pkgs }:
let
  inherit (pkgs) lib;

  # The newest kernel nixpkgs has; the in-kernel QUIC series targets Linux 7.5.
  kernelPackages = pkgs.linuxPackages_latest;
  kernel = kernelPackages.kernel;

  src = pkgs.fetchFromGitHub {
    owner = "lxin";
    repo = "quic";
    rev = "a944c269e4cdacc7320e9b05f4c91773e7d2eed5";
    hash = "sha256-UbGUNHeFzScmxkEyD43Kq1j28ecs6mfENrcegwBV4cc=";
  };
  version = "0-unstable-2026-12-02";

  module = pkgs.stdenv.mkDerivation {
    pname = "linux-quic";
    version = "${version}-${kernel.version}";
    inherit src;

    nativeBuildInputs = kernel.moduleBuildDependencies ++ [
      pkgs.autoreconfHook
      pkgs.pkg-config
    ];
    buildInputs = [ pkgs.gnutls ];

    # configure probes the running kernel's headers for API differences; point it at ours.
    # Nix splits the tree: headers live under source/, Module.symvers under build/.
    postPatch = ''
      substituteInPlace configure.ac \
        --replace-fail \
          'kernel="/lib/modules/`uname -r`"' \
          'kernel="${kernel.dev}/lib/modules/${kernel.modDirVersion}"' \
        --replace-fail \
          'grep -q "$1" $kernel/build/$2' \
          'grep -q "$1" $(test -e $kernel/build/$2 && echo $kernel/build/$2 || echo $kernel/source/$2)'
    '';
    configureFlags = [ "--with-modules=yes" ];

    buildPhase = ''
      runHook preBuild
      make -C modules ${lib.escapeShellArgs kernelPackages.kernelModuleMakeFlags}
      runHook postBuild
    '';
    # modules_install signs the module (the .cer NixOS's module tree expects).
    installPhase = ''
      runHook preInstall
      make -C ${kernel.dev}/lib/modules/${kernel.modDirVersion}/build \
        M=$PWD/modules/net/quic INSTALL_MOD_PATH=$out INSTALL_MOD_DIR=extra \
        ${lib.escapeShellArgs kernelPackages.kernelModuleMakeFlags} modules_install
      runHook postInstall
    '';
  };

  libquic = pkgs.stdenv.mkDerivation {
    pname = "libquic";
    inherit version src;

    nativeBuildInputs = [
      pkgs.autoreconfHook
      pkgs.pkg-config
    ];
    propagatedBuildInputs = [ pkgs.gnutls ];
    configureFlags = [ "--without-modules" ];
    installFlags = [
      "-C"
      "libquic"
    ];
    # lxin's own throughput tool, the matrix's reference for kquic's bulk numbers.
    postInstall = ''
      libtool --mode=install install -Dm755 tests/perf_test $out/bin/quic-perf-test
    '';
  };

  kquic = pkgs.stdenv.mkDerivation {
    pname = "kquic";
    inherit version;
    src = lib.fileset.toSource {
      root = ./.;
      fileset = ./kquic.c;
    };

    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [ libquic ];

    buildPhase = ''
      runHook preBuild
      $CC -O2 -Wall -Wextra -Werror -o kquic kquic.c \
        $(pkg-config --cflags --libs libquic gnutls) -lpthread
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      install -Dm755 kquic $out/bin/kquic
      runHook postInstall
    '';
  };

  # Runs the matrix inside the VM; `run.sh` stages the kuic binary into /tmp/shared.
  matrix = pkgs.writeShellApplication {
    name = "kq-matrix";
    runtimeInputs = [
      kquic
      libquic
      pkgs.iproute2
      pkgs.openssl
      pkgs.util-linux
      pkgs.coreutils
      pkgs.procps
      pkgs.gawk
      pkgs.gnugrep
      pkgs.getconf
      kernelPackages.perf
    ];
    text = builtins.readFile ./matrix.sh;
  };

  vm = pkgs.testers.runNixOSTest {
    name = "kernel-quic-bench";
    nodes.machine = {
      boot.kernelPackages = kernelPackages;
      boot.extraModulePackages = [ module ];
      # The clocksource watchdog times out on a busy host and falls back to acpi_pm, whose every
      # read traps to the host: a quarter of both stacks' samples, since each stamps and paces packets.
      boot.kernelParams = [ "clocksource=kvm-clock" ];
      boot.kernelModules = [
        "quic"
        "sch_netem"
        "sch_tbf"
      ];
      virtualisation = {
        cores = 4;
        memorySize = 4096;
      };
      environment.systemPackages = [ matrix ];
    };
    # Driven from run.sh, outside the sandbox: KQ_BIN is the kuic binary it built, and results
    # land in the driver's --output_directory.
    testScript = ''
      import os

      machine.wait_for_unit("multi-user.target")
      machine.succeed("test -d /sys/module/quic")
      machine.copy_from_host(os.environ["KQ_BIN"], "/root/kq/bin/quic-bench")
      only = os.environ.get("KQ_ONLY", ".")
      reps = int(os.environ.get("KQ_REPS", "3"))
      try:
          machine.succeed(f"KQ_ONLY='{only}' KQ_REPS={reps} kq-matrix /root/kq >&2", timeout=1800 * reps)
      finally:
          machine.copy_from_machine("/root/kq/results", "")
    '';
  };
in
{
  inherit
    module
    libquic
    kquic
    vm
    ;
}
