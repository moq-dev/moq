{
  description = "MoQ - Media over QUIC";

  # nix.moq.dev caches the default branch's dev shells, along with moq-relay,
  # moq and moq-shaper on x86_64 and aarch64 Linux, with a 14-day expiry:
  #   nix run github:moq-dev/moq#moq-relay --accept-flake-config
  # Release Nix retains tagged packages permanently once a release cut
  # carries that workflow from main; earlier tags still build from source.
  #
  # --accept-flake-config opts into the nixConfig below for one command. To
  # trust the cache permanently instead, add these settings to nix.conf.
  #
  # The CI paths expire 14 days after upload, possibly before a path
  # that depends on them; `fallback` builds whatever is missing instead of
  # failing the substitution.
  #
  # nix.kixel.quest serves the toolchains the quest input pins, and quest.toml
  # requires it (`quest check`).
  nixConfig = {
    extra-substituters = [
      "https://nix.moq.dev"
      "https://nix.kixel.quest"
    ];
    extra-trusted-public-keys = [
      "nix.moq.dev-1:BZ0DtCypDFv1ESX3hxuB42yc0vitSA1YHojSmVwB5bk="
      "nix.kixel.quest-2:VxG5pPqlpBKsAoH+pudaBvTehL5DRBbkMtblKZnK8qY="
    ];
    fallback = true;
  };

  inputs = {
    # quest's nixpkgs, so every repository's dev shell gets the same C compiler and mbx
    # shares build scripts, proc-macros, and the crates built on them across repositories.
    nixpkgs.follows = "quest/nixpkgs";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay.follows = "quest/rust-overlay";
    quest = {
      url = "github:kixel-ai/quest";
      inputs.flake-utils.follows = "flake-utils";
    };
    # swole, which counts each bench's instructions under SwoleSim, its own simulator
    # (`just rs instructions`). A bump that moves SwoleSim's version, its guest CPU, or
    # its cycle model starts new Kixel Quest series, since each can count differently.
    # Bump it with the `swole` rev in Cargo.toml, to the same commit.
    swole = {
      url = "github:kixel-ai/swole";
      # No `quest` follows: swole's nixpkgs follows its quest, so swole builds from the
      # inputs its own CI tested.
      inputs.flake-utils.follows = "flake-utils";
    };
    # `snek`, which fetches, proves, and translates the Rattle crates under rattle/. No
    # follows: like swole, it builds from the inputs its own CI tested. Bump it with
    # snek.toml, which names the same release (sh/rattle.sh).
    rattle2.url = "github:kixel-ai/rattle2/snek-v0.2.0";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      quest,
      swole,
      rattle2,
      ...
    }:
    let
      eachSupportedSystem = flake-utils.lib.eachSystem [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    {
      nixosModules = {
        moq-relay = import ./nix/modules/moq-relay.nix;
        github-runner-vm = import ./nix/modules/github-runner-vm.nix;
      };

      overlays.default = import ./nix/overlay.nix;
    }
    // eachSupportedSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        # Keep the dev shell and CI on the rust-toolchain.toml pin. The
        # workspace MSRV is 1.96, but macOS release builds need at least 1.98
        # for dyld to load stripped proc macros and cdylibs reliably.
        rust-stable = pkgs.rust-bin.stable."1.98.1".minimal;
        rust-nightly = pkgs.rust-bin.nightly."2026-10-18".minimal;
        rust-toolchain = rust-stable.override {
          # `minimal` rather than `default`, which adds 740 MB of offline HTML
          # docs to a closure every CI job downloads.
          extensions = [
            "rustfmt"
            "clippy"
            "rust-src"
            "rust-analyzer"
            # llvm-cov and llvm-profdata for `just rs coverage`, which must
            # match rustc's LLVM. cargo-llvm-cov finds them in the sysroot.
            "llvm-tools"
          ];
          targets = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
            "aarch64-apple-darwin"
          ];
        };

        # GStreamer dependencies (for moq-gst plugin)
        gstreamerDeps = with pkgs; [
          glib
          gst_all_1.gstreamer
          gst_all_1.gstreamer.dev
          gst_all_1.gst-plugins-base
          gst_all_1.gst-plugins-good
          gst_all_1.gst-plugins-bad
        ];

        tsduck = pkgs.tsduck.overrideAttrs (
          old:
          pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
            makeFlags = old.makeFlags ++ [ "CXXFLAGS_WARNINGS=" ];
          }
        );

        # rpm 6.1.0 callocs its string pool without constructing the pool's
        # std::shared_mutex, so on Darwin any query that builds a dependency
        # set (--provides, -l) aborts with "mutex lock failed". Backport the
        # upstream fix for 6.1.0 only, so a bump past it drops the patch on its
        # own; Linux keeps the cached build.
        rpm = pkgs.rpm.overrideAttrs (
          old:
          pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.isDarwin && old.version == "6.1.0") {
            patches = (old.patches or [ ]) ++ [
              (pkgs.fetchpatch {
                url = "https://github.com/rpm-software-management/rpm/commit/c1fe256483b4802af27c2fe67a31443ac4045bd4.patch";
                hash = "sha256-Kb9umLIxIJcp8VTx8+kVPTiHLjCiYWQSSqf4tkI1Cl4=";
              })
            ];
          }
        );

        # Bun also launches Rust checks via sh/local.sh. Python and jq drive
        # repository scripts across toolchains.
        baseDeps = with pkgs; [
          just
          git
          curl
          jq
          bun
          uv
          python3
        ];

        # Rust dependencies
        rustDeps =
          with pkgs;
          [
            rust-toolchain
            cmake
            pkg-config
            # Sets LIBCLANG_PATH + BINDGEN_EXTRA_CLANG_ARGS so ffmpeg-sys-next's
            # bindgen finds libc headers (<errno.h>) on hosts without system
            # headers in /usr/include, e.g. the self-hosted runner.
            rustPlatform.bindgenHook
            libressl
            ffmpeg
            # The `vmaf` CLI that scores test/video-quality's frames; it reads Y4M itself.
            libvmaf
            # moq-video's `vpx` feature (VP8/VP9 software decode): libvpx-native-sys
            # finds it through pkg-config, and `VPX_STATIC` below links the archive
            # so nothing built here needs libvpx.so at runtime.
            libvpx
            # MPEG-TS validation (tsp, tsanalyze) for the ts-compliance harness.
            tsduck
            cargo-sort
            cargo-shear
            cargo-edit
            cargo-semver-checks
            cargo-deny
            cargo-bloat
            cargo-fuzz
            # The workspace-hack that gives every build one feature set per dependency.
            cargo-hakari
            # The generated per-crate Nix plan is formatted before release.
            nixfmt
            cargo-nextest
            # Proves the temporary bench relay owns its TCP and UDP sockets.
            lsof
            # Sets versions for a release cut; `sh/version.py` needs 0.4.1 or newer.
            release-plz
            # Source-based test coverage (`just rs coverage`).
            # Its LLVM test helpers must read the compiler's profile format.
            (cargo-llvm-cov.override {
              rustPlatform = makeRustPlatform {
                cargo = rust-toolchain;
                # nixpkgs reads the LLVM its tests use from `rustc.llvmPackages`,
                # which rust-overlay's toolchain lacks.
                rustc = rust-toolchain // {
                  llvmPackages = llvmPackages_22;
                };
              };
            })
          ]
          ++ pkgs.lib.optionals (!pkgs.stdenv.hostPlatform.isDarwin) [
            # cpal's `alsa-sys` (moq-audio `capture` / `playback` features) links
            # libasound on Linux via pkg-config; macOS uses CoreAudio, so no dep
            # there. See `alsaPlugins` below for reaching the default device at
            # runtime.
            pkgs.alsa-lib
            # The `pulse` PCM, for a desktop whose default device routes through
            # PulseAudio rather than the `pipewire` PCM below. Loaded at runtime
            # only, via `alsaPlugins`.
            pkgs.alsa-plugins
            # A private clocked null device for native playback tests.
            (pkgs.lib.getBin pkgs.pulseaudio)
            # A shared session bus for the concurrent private audio server test.
            pkgs.dbus
            # moq-video's `pipewire` screen-capture feature: the pipewire crate
            # links libpipewire-0.3 via pkg-config and generates bindings at build
            # time (bindgenHook above provides libclang). Linux-only; macOS uses
            # ScreenCaptureKit.
            pkgs.pipewire
            # The session manager `rs audio-devices` runs beside a private
            # PipeWire, which links moq-audio's system audio capture to the
            # default output and gives each stream the ports an application
            # capture links.
            pkgs.wireplumber
            # Isolated X11 server for SHM/GetImage capture measurements.
            pkgs.xvfb-run
          ];

        # Where the shell's libasound looks for PCM plugins.
        #
        # ALSA's default device is a plugin on any desktop running a sound
        # server: `pipewire` (shipped by pipewire itself) or `pulse` (from
        # alsa-plugins). The shell's alsa-lib only searches its own store path,
        # which holds neither, so opening the default device fails with ENXIO
        # and audio only works against raw `hw:` devices. The host's plugins are
        # not a substitute: they link the host's libasound and libpipewire, so
        # loading them into a Nix-built binary hits a glibc version mismatch.
        #
        # ALSA_PLUGIN_DIR takes one directory, hence the join.
        alsaPlugins = pkgs.symlinkJoin {
          name = "moq-alsa-plugins";
          paths = [
            pkgs.alsa-plugins
            pkgs.pipewire
          ];
        };

        # JavaScript dependencies
        jsDeps = with pkgs; [
          # Only for NPM publishing
          nodejs_24
          # One browser build for local and CI Playwright checks.
          playwright-driver.browsers
        ];

        # CDN/deployment dependencies
        infraDeps = with pkgs; [
          opentofu
          # The Pages publishers' bucket (sh/gh/pages-bucket.sh) and their tests.
          rclone
        ];

        # IETF Internet-Draft tooling (drafts/justfile). kramdown-rfc renders
        # the kramdown-rfc markdown to RFC XML; xml2rfc produces the txt/html;
        # mmark covers any mmark-format drafts; libxml2 provides xmllint.
        draftsDeps = with pkgs; [
          rubyPackages.kramdown-rfc2629
          xml2rfc
          mmark
          libxml2
        ];

        # Tools for producing .deb/.rpm artifacts. Cross-platform so that
        # `just rs package` works from `nix develop` on both Linux and macOS.
        packagingDeps = with pkgs; [
          nfpm
          rpm
          dpkg
          gettext

          # cargo-zigbuild + zig let CI build a single binary that links
          # against an older glibc (passed as `<triple>.<glibc>`), so the
          # same artifact ships in both .deb and .rpm. No docker needed.
          cargo-zigbuild
          zig
        ];

        # Tools needed to regenerate and sign the apt/rpm repositories.
        # Linux-only because apt and createrepo_c are marked broken on Darwin
        # in nixpkgs. The publish workflows only ever run on Linux runners.
        publishDeps =
          with pkgs;
          lib.optionals (!stdenv.hostPlatform.isDarwin) [
            apt
            createrepo_c
            rclone
            gnupg
            gzip
          ];

        # Use Bun's native CLI and integrity hash without installing the workspace.
        biome = import ./nix/biome-cli.nix {
          inherit pkgs system;
          bunLock = builtins.readFile ./bun.lock;
        };
        biome-cli = biome.package;

        # Scoped Rust and JS checks share these linters. Workflow checks
        # and Swift formatting need the full shell.
        lintDeps = with pkgs; [
          shellcheck
          shfmt
          taplo
          rumdl
          biome-cli
          # The same version uv.lock pins.
          ruff
          nixfmt
        ];

        fullLintDeps =
          with pkgs;
          lintDeps
          ++ [
            actionlint
            zizmor
          ]
          # Apple's formatter, so `just swift check` checks formatting off macOS
          # too; the merge queue is what enforces it. cache.nixos.org stopped
          # carrying a Darwin swift-format, so a Mac would compile the whole
          # Swift toolchain for one formatter; macOS uses Xcode's instead
          # (sh/swift/format.sh).
          ++ lib.optionals stdenv.hostPlatform.isLinux [
            swift-format
          ];

        # Kotlin wrapper (kt/) toolchain so `just kt check` actually compiles
        # the wrapper and runs :moq:jvmTest instead of silently skipping.
        # Pinned to gradle 8.x (Kotlin 2.0.21's Gradle plugin predates Gradle
        # 9) and JDK 17 (the wrapper's jvmTarget). Cross-platform: the kt check
        # builds moq-ffi for the host and runs on both Linux and macOS.
        ktDeps = with pkgs; [
          jdk17
          gradle_8
          # `just kt check` fails on Kotlin it would reformat; `just kt fix` applies it.
          ktfmt
        ];

        # uniffi-bindgen-go renders rs/moq-ffi into the generated half of
        # go/ffi. Not in nixpkgs, so build it from source; without it `just go
        # check` skips itself, which reads as a pass in CI.
        #
        # The tag pairs the generator's own version with the uniffi release it
        # targets (v0.10.0-kixelated.3+v0.32.0 -> uniffi 0.32), and it only
        # understands metadata emitted by that uniffi, so it moves with the `uniffi`
        # dependency in rs/moq-ffi/Cargo.toml. Five other places name the same
        # generator version and must be bumped together: the commit the tag
        # peels to in .github/actions/uniffi-bindgen, which CI jobs outside
        # the dev shell build, and the `cargo install` line in
        # rs/moq-ffi/build.sh, go/ffi/README.md, sh/go/check.sh, and
        # sh/go/stage.sh.
        #
        # This points at a fork rather than NordSecurity because upstream has no
        # uniffi 0.32 generator: the metadata encoding changed in 0.32 even
        # though the contract version did not, so v0.7.1+v0.31.0 fails to read a
        # 0.32-built cdylib at all. The fork carries the port, tracked upstream
        # as NordSecurity/uniffi-bindgen-go#96, renders an enum error's
        # exported Display as its Error(), destroys an async result whose
        # context was cancelled as it completed, and renders each call binding's
        # FFI call once, which cuts its own build from about 15 GB of memory to
        # under 2 GB. Move back to NordSecurity once they tag a 0.32 release
        # carrying all four.
        uniffi-bindgen-go = pkgs.rustPlatform.buildRustPackage rec {
          pname = "uniffi-bindgen-go";
          version = "0.10.0-kixelated.3+v0.32.0";

          src = pkgs.fetchFromGitHub {
            owner = "kixelated";
            repo = "uniffi-bindgen-go";
            rev = "v${version}";
            hash = "sha256-+vg+jvYzsdUjOz5qVsfoDmj78fE5zPajvpPREERATDQ=";
          };

          cargoHash = "sha256-VWLi97JMQjBo3RCJI2rbdTqK4956dcvsiLGq1xVNcl4=";

          # The tag is a virtual workspace whose other members are uniffi test
          # fixtures. Building from the root would compile all of them, and CI
          # has no Nix binary cache, so it would pay for that on every run.
          buildAndTestSubdir = "bindgen";

          # The upstream test suite generates fixtures and compiles them with a
          # Go toolchain, which is a lot of build for a binary we only invoke.
          doCheck = false;
        };

        # Go toolchain (go/) so `just go check` regenerates the bindings and
        # runs `go test -race` on the wrapper instead of skipping. Cross-platform:
        # the check builds moq-ffi for the host and runs on Linux and macOS.
        goDeps = [
          pkgs.go
          uniffi-bindgen-go
          # `just go audit`, nightly.
          pkgs.govulncheck
        ];

        # uniffi-bindgen-cpp renders rs/moq-ffi for the CMake builds of cpp/moq and,
        # with its C backend, c/moq. Not in nixpkgs, so build it from source;
        # without it `just check` skips the c and cpp modules, which CI_STRICT
        # turns into a failure in CI.
        #
        # Like uniffi-bindgen-go, the tag pairs the generator's version with the
        # uniffi release it reads, so it moves with the `uniffi` dependency in
        # rs/moq-ffi/Cargo.toml. The other places name the same tag and must be
        # bumped together: the commit the tag peels to in
        # .github/actions/uniffi-bindgen, which CI jobs outside the dev shell
        # (Windows among them) build, and the `cargo install` lines in
        # rs/moq-ffi/build.sh and cpp/moq/README.md.
        #
        # This points at a fork of LiveKit's async branch (livekit/uniffi-bindgen-cpp
        # PR #1): neither LiveKit nor NordSecurity has a uniffi 0.32 generator,
        # and the fork adds `error_style = "expected"`, `strip_type_prefix`, and
        # `strip_function_prefix`, which cpp/moq/uniffi.toml turns on, and C
        # functions for an object's exported traits (`moq_identity_eq`). Its tags
        # add a `-kixelated.N` pre-release so they never collide with upstream's.
        # Move back upstream once one tags both.
        uniffi-bindgen-cpp = pkgs.rustPlatform.buildRustPackage rec {
          pname = "uniffi-bindgen-cpp";
          version = "0.11.0-kixelated.9+v0.32.2";

          src = pkgs.fetchFromGitHub {
            owner = "kixelated";
            repo = "uniffi-bindgen-cpp";
            rev = "v${version}";
            hash = "sha256-c8ZwLXuG5Naz/Rnj50l6v5gIbhqpWjIJafSECnzQFc0=";
          };

          cargoHash = "sha256-KLethafscQaGKH8m3Ks856FYAUfEl78MJDIotOCHKGg=";

          # The workspace's other member is the fixture crate, which pulls the
          # uniffi examples in from git; build only the generator.
          buildAndTestSubdir = "bindgen";

          # The upstream tests generate fixtures and compile them with CMake,
          # which is a lot of build for a binary we only invoke.
          doCheck = false;
        };

        # C and C++ share the formatter; `just c check` dry-runs a Ninja superbuild.
        cppDeps =
          with pkgs;
          [
            uniffi-bindgen-cpp
            clang-tools
          ]
          ++ lib.optionals (!stdenv.hostPlatform.isDarwin) [ ninja ];

        # Apply our overlay to get the package definitions
        overlayPkgs = pkgs.extend self.overlays.default;

        quest-cli = quest.packages.${system}.default;

        # In the shells whose workflows build and publish moq-auth.
        snek = rattle2.packages.${system}.snek;

        ffiDeps = cppDeps ++ ktDeps ++ goDeps;

        mkDevShell =
          {
            packages ? [ ],
            rust ? false,
            browser ? false,
            full ? false,
            env ? { },
          }:
          pkgs.mkShell {
            packages = baseDeps ++ packages;

            # jemalloc's configure uses -O0 test builds, which conflict with
            # Nix's _FORTIFY_SOURCE hardening (requires -O).
            hardeningDisable = [ "fortify" ];

            shellHook = ''
              # nix-direnv also restores the caller's temporary directory.
              if [[ ''${NIX_BUILD_TOP-} == */nix-shell.* && -d $NIX_BUILD_TOP ]]; then
                rm -rf "$NIX_BUILD_TOP"
                export TMPDIR=''${NIX_BUILD_TOP%/*}
                unset NIX_BUILD_TOP TMP TEMP TEMPDIR
              fi
            ''
            # The pinned toolchain shadows the mbx Cargo shim. setup --status
            # names its path even when unrelated setup checks fail.
            + pkgs.lib.optionalString rust ''
              status=$(mbx setup --status 2>/dev/null || true)
              shim=$(printf '%s\n' "$status" | sed -n '1s/.*: //p')
              if [ -x "$shim" ]; then
                export PATH="$(dirname "$shim"):$PATH"
              fi
            ''
            + pkgs.lib.optionalString (rust && pkgs.stdenv.hostPlatform.isDarwin) ''
              if [ -x "$shim" ]; then
                # mbx shares proc macros across Cargo homes, but rustc hashes
                # their paths. Use physical paths (/tmp aliases /private/tmp)
                # and the same remap as the macOS rust-cache action.
                export CARGO_HOME="''${CARGO_HOME:-$HOME/.cargo}"
                if [ -d "$CARGO_HOME" ]; then
                  CARGO_HOME=$(cd "$CARGO_HOME" && pwd -P)
                fi
                remap="--remap-path-prefix=$CARGO_HOME=/cargo"
                case " ''${CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS-} " in
                  *" $remap "*) ;;
                  *) export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="''${CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS:+$CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS }$remap" ;;
                esac
                unset remap
              fi
            ''
            # Turn on this checkout's macOS-only Cargo profiles, which .cargo/config.toml
            # includes when the link exists. An existing link stays, so a running build
            # never sees it missing.
            + pkgs.lib.optionalString (rust && pkgs.stdenv.hostPlatform.isDarwin) ''
              cargoDir=$(git rev-parse --show-toplevel 2>/dev/null || true)/.cargo
              if [ -f "$cargoDir/macos.toml" ] && [ ! -L "$cargoDir/host.toml" ]; then
                ln -s macos.toml "$cargoDir/host.toml" || true
              fi
              unset cargoDir
            ''
            # Names the checkout this shell was entered for, so `quest test` runs
            # quest.toml's tasks here instead of entering the shell again; quest
            # itself checks that the toolchain matches that checkout's shell. A
            # narrow shell lacks other tasks' tools, so quest enters the default.
            + pkgs.lib.optionalString full ''
              QUEST_DEV_SHELL=$PWD
              while [ ! -f "$QUEST_DEV_SHELL/flake.nix" ] && [ "$QUEST_DEV_SHELL" != / ]; do
                QUEST_DEV_SHELL=$(dirname "$QUEST_DEV_SHELL")
              done
              if [ -f "$QUEST_DEV_SHELL/flake.nix" ]; then
                export QUEST_DEV_SHELL
              else
                unset QUEST_DEV_SHELL
              fi
            ''
            + ''
              # Nested shells repeat PATH entries. mbx encodes PATH in two
              # variables, which can then exceed Linux's per-variable size limit.
              PATH=$(printf '%s' "$PATH" | awk -v RS=: '!seen[$0]++ { printf "%s%s", sep, $0; sep = ":" }')
            '';

            # moq binaries reject any MOQ_* variable they don't read, so the
            # shell must export none.
            env =
              let
                vars = {
                  # Without it, stdenv links every binary with an RPATH to
                  # `<checkout>/outputs/out/lib`, which never exists, so the same
                  # code built in two checkouts differs by its path and counts
                  # different instructions (bench/weekly/README.md, Instruction counts).
                  NIX_NO_SELF_RPATH = "1";
                  # uv otherwise prefers its own user-level interpreters, which can
                  # fail to start under this shell's Python environment.
                  UV_PYTHON_PREFERENCE = "only-system";
                }
                // env
                // pkgs.lib.optionalAttrs full {
                  # What sh/dispatch.sh checks before a scoped `just check` or `just
                  # fix`. IN_NIX_SHELL would also pass inside another project's shell,
                  # and a narrow shell lacks the other modules' tools.
                  IN_MOQ_DEV_SHELL = "1";
                }
                // pkgs.lib.optionalAttrs rust {
                  # Link vpx statically so the Rust binaries need no system codec library.
                  VPX_STATIC = "1";
                }
                // pkgs.lib.optionalAttrs (rust && pkgs.stdenv.hostPlatform.isLinux) {
                  ALSA_PLUGIN_DIR = "${alsaPlugins}/lib/alsa-lib";
                  LLVM_SYMBOLIZER_PATH = pkgs.lib.getExe' pkgs.llvmPackages.llvm "llvm-symbolizer";
                }
                // pkgs.lib.optionalAttrs browser {
                  PLAYWRIGHT_BROWSERS_PATH = "${pkgs.playwright-driver.browsers}";
                  PLAYWRIGHT_VERSION = pkgs.playwright-driver.version;
                  PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS = "true";
                }
                // pkgs.lib.optionalAttrs (browser && pkgs.stdenv.hostPlatform.isLinux) {
                  # Firefox loads these at runtime; harness.ts exposes them only to its process.
                  PLAYWRIGHT_FIREFOX_LIBRARY_PATH = pkgs.lib.makeLibraryPath [
                    pkgs.ffmpeg
                    pkgs.libpulseaudio
                  ];
                };
                moq = builtins.filter (pkgs.lib.hasPrefix "MOQ_") (builtins.attrNames vars);
              in
              assert pkgs.lib.assertMsg (
                moq == [ ]
              ) "dev shell must not export MOQ_* (moq binaries reject them): ${toString moq}";
              vars;
          };

        # Two opt-in Android shells (legacyPackages.android and android-test),
        # x86_64 Linux only: Google ships the NDK's host toolchain for no other
        # Linux host. They share one SDK composition from their own nixpkgs
        # instance, which accepts the Android SDK license and the SDK's unfree
        # terms, so no other output evaluates with them.
        androidShells = pkgs.lib.optionalAttrs (system == "x86_64-linux") (
          let
            androidPkgs = import nixpkgs {
              inherit system;
              config = {
                android_sdk.accept_license = true;
                # Only the SDK evaluates here, and its packages and their
                # source archives are all unfree.
                allowUnfree = true;
              };
            };
            # The NDK the ubuntu-24.04 runner of android.yml's emulator job exported
            # as ANDROID_NDK_HOME when pinned; GitHub moves it on its own schedule.
            ndkVersion = "27.3.13750724";
            # A read-only SDK, so Gradle can't fetch what AGP asks for: the
            # platform kt/'s compileSdk names, AGP's default build tools, and
            # android.yml's API 34 x86_64 emulator image. `.#android` takes only
            # its NDK, a derivation of its own.
            sdk = androidPkgs.androidenv.composeAndroidPackages {
              includeNDK = true;
              inherit ndkVersion;
              platformVersions = [
                "34"
                "35"
              ];
              buildToolsVersions = [ "36.0.0" ];
              includeEmulator = true;
              includeSystemImages = true;
              systemImageTypes = [ "default" ];
              abiVersions = [ "x86_64" ];
            };
            home = "${sdk.androidsdk}/libexec/android-sdk";
            rust = [
              (rust-stable.override {
                extensions = [ "clippy" ];
                # x86_64 for emulators.
                targets = [
                  "aarch64-linux-android"
                  "x86_64-linux-android"
                ];
              })
              pkgs.cargo-ndk
            ];
          in
          {
            android = mkDevShell {
              rust = true;
              packages = rust ++ [ pkgs.android-tools ];
              env.ANDROID_NDK_HOME = "${sdk.ndk-bundle}/libexec/android-sdk/ndk/${ndkVersion}";
            };
            android-test = mkDevShell {
              rust = true;
              packages = rust ++ [
                sdk.androidsdk
                pkgs.jdk17
                # AGP 9 needs Gradle 9; the default shell's Gradle 8 can't
                # configure the Android target (quest/0.24/kt-gradle-9.md).
                pkgs.gradle_9
              ];
              env = {
                ANDROID_HOME = home;
                ANDROID_NDK_HOME = "${home}/ndk/${ndkVersion}";
              };
            };
          }
        );
      in
      {
        packages = (rec {
          default = pkgs.symlinkJoin {
            name = "moq-all";
            paths = [
              moq-relay
              moq
            ];
          };

          # Named after the executable. The overlay keeps `moq-cli` because
          # nixpkgs already has an unrelated `moq`.
          moq = overlayPkgs.moq-cli;

          # The package was `moq-cli` through 0.12.2. Refuse with the new name
          # so `nix run` and `nix profile upgrade` break instead of going stale.
          moq-cli = pkgs.writeShellScriptBin "moq" ''
            echo "error: the moq-cli package is now moq: nix run github:moq-dev/moq/release#moq" >&2
            exit 1
          '';

          # Inherit packages from the overlay
          inherit (overlayPkgs)
            moq-relay
            moq-bench
            moq-shaper
            libmoq
            moq-gst
            ;

          inherit uniffi-bindgen-cpp;

          # The @moq/libav npm package, which js/libav/build.ts copies into js/libav/dist.
          moq-libav = pkgs.callPackage ./js/libav/package.nix { };

          # The quest CLI alone, so quest.yml can validate the tree without
          # realising the whole dev shell.
          quest = quest-cli;

          # Bundle of packaging + repo-publish tooling, pinned via flake.lock.
          # CI builds this and prepends its bin/ to $PATH so subsequent steps
          # use the same versions a local `nix develop` user would.
          packaging = pkgs.symlinkJoin {
            name = "moq-packaging-tools";
            paths = packagingDeps ++ publishDeps;
          };
        });

        # Re-export gst_all_1 so users can pair the plugin with a matching
        # gstreamer in one nix invocation:
        #   nix shell .#moq-gst .#gst_all_1.gstreamer --command gst-inspect-1.0 moq
        # Sourcing from the same nixpkgs the moq-gst build linked against
        # avoids the duplicate-symbol crash you get with
        # `nixpkgs#gst_all_1.gstreamer`, which can resolve to a different
        # store hash. Lives under legacyPackages because nested attrsets
        # are disallowed in the flake `packages` schema.
        legacyPackages = {
          inherit (pkgs) gst_all_1;

          # Run the pinned benchmark tool through this flake so Nix uses
          # our substituters. --inputs-from alone only resolves the pin.
          swole = swole.packages.${system}.default;

          # `nix develop .#android -c just rs android` cross-compiles and lints the
          # Android backends, as android.yml does, fetching only the NDK (plus `adb` for `just rs android-test` against
          # a connected device). Here rather than in devShells so cache-warm
          # never publishes the SDK to nix.moq.dev and `nix flake check` never
          # evaluates it, as for android-test.
          android = androidShells.android or { };

          # `nix develop .#android-test -c just kt android-test` (or `just rs
          # android-test`) builds and runs the device tests on a device or on
          # the x86_64 emulator this shell carries: the full SDK, with about
          # 1.5 GB of system images, a JDK, and Gradle 9.
          android-test = androidShells.android-test or { };

          # Only the Swift interop client needs the compiler on Linux.
          # Avoid downloading it for every default or FFI shell.
          interop-swift = pkgs.swift.out;

          # Nightly conformance needs both pinned Moxygen endpoints. Keep this
          # C++ dependency build out of the default shell and flake checks.
          moxygen = pkgs.callPackage ./nix/moxygen.nix { };

          runner-userns-profile = import ./nix/runner/unshare.nix { inherit pkgs; };

          # The runner VM's NixOS tests boot QEMU guests and build a repart image,
          # which need KVM and user namespaces. runner-vm.yml builds them, so
          # `nix flake check` stays fast and runs on any Linux builder.
          runner-vm = pkgs.lib.optionalAttrs (system == "x86_64-linux") (
            import ./nix/runner/checks.nix { inherit pkgs; }
          );

          # `just ci` and Nightly's `just test route-proof` type-checks the route rule's convergence
          # proof. Its own Agda pin, so neither the dev shell nor `nix flake check`
          # fetches it.
          route-proof = import ./nix/route-proof.nix { inherit system; };

          # `just ci` and Nightly's `just rs verify` uses Verus's own toolchain pin (nix/verus.nix)
          # so neither the dev shell nor `nix flake check` fetches it.
          # Linux only, as Verus's release is.
          verus = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux (
            let
              verus = pkgs.callPackage ./nix/verus.nix { inherit (pkgs) rust-bin; };
            in
            pkgs.mkShell {
              packages = [
                verus
                verus.toolchain
                pkgs.just
              ];
            }
          );

          # `just rs kani` proves the registered harnesses with Kani, in `just ci`
          # and Weekly. Its own toolchain pin (nix/kani.nix), so neither the dev shell
          # nor `nix flake check` fetches it; Linux only, as for Verus.
          kani = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux (
            pkgs.mkShell {
              packages = [
                (pkgs.callPackage ./nix/kani.nix { inherit (pkgs) rust-bin; })
                pkgs.just
              ];
            }
          );

          # The QUIC Interop Runner's host tools (`just test quic-interop`): tshark
          # reads its pcaps, OpenSSL makes its certificates (the dev shell's LibreSSL
          # has no config for them), and Compose drives Podman where Docker's plugin is
          # absent. Kept out of the dev shell, which every CI job downloads.
          quic-interop = pkgs.buildEnv {
            name = "quic-interop-tools";
            paths = [
              pkgs.docker-compose
              pkgs.openssl
              pkgs.wireshark-cli
            ];
          };

          # The gate's `just rs send-depth` proves moq-net's Send futures on it.
          # Pinned so a toolchain release alone never fails that check;
          # bump it on purpose, like the stable toolchain above. Kept out of
          # the dev shell, which every CI job downloads.
          inherit rust-nightly;
          rust-miri = rust-nightly.override {
            extensions = [
              "miri"
              "rust-src"
            ];
          };

          # `nix develop .#tsan -c just rs tsan core`: `.#rs` with that nightly, plus the
          # source `-Zbuild-std` compiles, ahead of the stable toolchain. Nightly's
          # ThreadSanitizer lanes run in it, since the self-hosted runners have no rustup.
          tsan = mkDevShell {
            rust = true;
            packages = [
              (rust-nightly.override { extensions = [ "rust-src" ]; })
            ]
            ++ rustDeps
            ++ gstreamerDeps;
          };

          # The gate's `just rs cross-lint` runs clippy for the macOS, iOS, and
          # Windows targets from Linux with it: the dev shell's compiler plus
          # those targets' std, kept out of the dev shell, which every CI job
          # downloads.
          rust-cross = rust-stable.override {
            extensions = [ "clippy" ];
            targets = [
              "aarch64-apple-darwin"
              "aarch64-apple-ios"
              "x86_64-pc-windows-msvc"
              "wasm32-wasip1"
            ];
          };
        };

        # quest.toml's [land.generated] refreshes standalone Cargo.lock files
        # after a queue drop. The Nix Cargo builder reads the checked-in root
        # lock directly, so there is no generated per-crate plan to refresh.
        apps.land-generated = {
          type = "app";
          program = pkgs.lib.getExe (
            pkgs.writeShellApplication {
              name = "land-generated";
              runtimeInputs = with pkgs; [
                bash
                rust-stable
                cargo-hakari
                git
                coreutils
                diffutils
                gnugrep
                gnused
                python3
              ];
              text = ''
                python3 sh/rs/standalone-locks.py --land
              '';
            }
          );
        };

        devShells = {
          base = mkDevShell { };
          rs = mkDevShell {
            rust = true;
            packages = rustDeps ++ gstreamerDeps ++ lintDeps ++ [ snek ];
            env.IN_MOQ_NARROW_SHELL = "rs";
          };
          js = mkDevShell {
            browser = true;
            packages = jsDeps ++ lintDeps ++ [ snek ];
            env.IN_MOQ_NARROW_SHELL = "js";
          };
          ffi = mkDevShell {
            rust = true;
            packages = rustDeps ++ ffiDeps;
          };
          drafts = mkDevShell { packages = draftsDeps; };
          infra = mkDevShell { packages = infraDeps; };
          default = mkDevShell {
            full = true;
            rust = true;
            browser = true;
            packages =
              rustDeps
              ++ gstreamerDeps
              ++ jsDeps
              ++ ffiDeps
              ++ draftsDeps
              ++ infraDeps
              ++ packagingDeps
              ++ fullLintDeps
              ++ [ snek ]
              # Installer tests use dash.
              ++ [ pkgs.dash ]
              # bench/run.sh uses setsid and taskset for builds, perf and jeprof for profiling.
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
                pkgs.util-linux
                pkgs.perf
                pkgs.jemalloc
              ];
          };
        };

        formatter = pkgs.nixfmt-tree;

        # Heavy Rust CI (clippy / doc / test) runs via `just check` and `just
        # test` (see rs/justfile), reaching mbx through the Cargo shim the dev
        # shell puts on PATH. `nix flake check` validates flake eval and builds
        # the checks below; the dispatcher runs it for Nix and packaging
        # inputs. Release artifacts build per crate (nix/crates.nix).
        #
        # Which compiler cache those runs get is a workflow concern
        # (`.github/actions/rust-cache`); nothing here configures it.
        checks = {
          # A compatible lockfile-only upgrade must use the resolved package version even when
          # package.json keeps its ^2.6.12 range.
          biome-lock-version =
            let
              fixture = biome.resolve ''
                "@biomejs/biome": ["@biomejs/biome@2.6.13", "", {}, "sha512-Zml4dHVyZS1iaW9tZQ=="],
                "@biomejs/cli-linux-x64": ["@biomejs/cli-linux-x64@2.6.13", "", {}, "sha512-Zml4dHVyZS1jbGk="],
                "@biomejs/cli-linux-arm64": ["@biomejs/cli-linux-arm64@2.6.13", "", {}, "sha512-Zml4dHVyZS1jbGk="],
                "@biomejs/cli-darwin-arm64": ["@biomejs/cli-darwin-arm64@2.6.13", "", {}, "sha512-Zml4dHVyZS1jbGk="],
              '';
            in
            assert fixture.version == "2.6.13";
            assert fixture.hash == "sha512-Zml4dHVyZS1jbGk=";
            pkgs.runCommand "biome-lock-version" { } "touch $out";
          # The per-crate source filter keeps what moq-video embeds.
          package-source-assets = pkgs.runCommand "package-source-assets" { } ''
            test -f "${overlayPkgs.moq-cli.src}/rs/moq-video/src/frame/nv12_resize.ptx"
            test -f "${overlayPkgs.moq-cli.src}/rs/moq-video/src/encode/backend/vulkan/nv12.spv"
            touch "$out"
          '';
          # Evaluate every feature override without realizing a Rust derivation.
          moq-feature-overrides = import ./nix/moq-feature-overrides.nix {
            inherit pkgs;
            moq = overlayPkgs.moq-cli;
          };
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          # Pure NixOS module evaluation; the VM tests are legacyPackages.runner-vm.
          github-runner-vm-config = import ./nix/runner/config-test.nix { inherit pkgs; };
        };
      }
    );
}
