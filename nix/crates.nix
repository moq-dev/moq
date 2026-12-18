# One Nix derivation per crate, from crate2nix's generated ../rs/Cargo.nix on
# nixpkgs' buildRustCrate. A change rebuilds only the crates whose source,
# features, or dependencies moved, and nix.moq.dev serves the rest.
#
# ../rs/Cargo.nix is generated from Cargo.lock and the manifests; `just rs
# cargo-nix` regenerates it, and `just check` fails while it is stale.
{
  pkgs,
  rustToolchain,
}:
let
  inherit (pkgs) lib;

  # The files cargo compiles from (.rs and .toml, as crane's filter keeps), plus
  # what crates embed at compile time: moq-video's PTX. A README or CHANGELOG
  # edit rebuilds nothing.
  filterSources =
    path: type:
    type == "directory"
    || lib.hasSuffix ".rs" path
    || lib.hasSuffix ".toml" path
    || lib.hasSuffix ".ptx" path;

  # What sh/notices.sh reads of the workspace: its manifests and lockfile, and the
  # license files a clarification may name in a workspace crate, so a code edit
  # leaves the notices, and the roots built on them, alone.
  noticesSource = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../about.toml
      ../LICENSE-APACHE
      ../sh/notices.sh
      ../notices
      (lib.fileset.fileFilter (
        file:
        file.name == "Cargo.toml"
        ||
          builtins.match "(licen[cs]e|copying|copyright|notice|patents)([-._].*)?" (lib.toLower file.name)
          != null
      ) ../rs)
    ];
  };

  # Every locked crate's source, as `cargo metadata` reads them offline: one
  # directory for crates.io and one for git, as the uniffi fork shares its
  # crates' versions with crates.io's. Registry tarballs share crate2nix's
  # store paths, and git sources its pinned hashes.
  vendor =
    packages: outputHashes:
    (pkgs.rustPlatform.importCargoLock.override {
      fetchurl = args: pkgs.fetchurl (args // { name = lib.removePrefix "crate-" args.name; });
    })
      {
        lockFileContents = lib.concatMapStrings (package: ''
          [[package]]
          name = "${package.name}"
          version = "${package.version}"
          source = "${package.source}"
          ${lib.optionalString (package ? checksum) ''checksum = "${package.checksum}"''}
        '') packages;
        inherit outputHashes;
      };
  lockedFrom =
    prefix:
    lib.filter (package: lib.hasPrefix prefix (package.source or ""))
      (lib.importTOML ../Cargo.lock).package;
  registryVendor = vendor (lockedFrom "registry+") { };
  gitVendor = vendor (lockedFrom "git+") (
    lib.mapAttrs' (
      _: crate: lib.nameValuePair "${crate.crateName}-${crate.version}" crate.src.outputHash
    ) (lib.filterAttrs (_: crate: crate.src.rev or null != null) generated.internal.crates)
  );

  # The THIRD-PARTY-NOTICES of the crates a root links with its features, from
  # cargo-about over the workspace.
  notices =
    crate: features:
    pkgs.runCommand "${key crate}-notices"
      {
        nativeBuildInputs = [
          pkgs.buildPackages.cargo-about
          rustToolchain
        ];
      }
      ''
        cp -r ${noticesSource} source
        chmod -R u+w source
        for manifest in $(find source/rs -name Cargo.toml); do
          mkdir -p "$(dirname "$manifest")/src"
          touch "$(dirname "$manifest")/src/lib.rs"
        done
        export CARGO_HOME=$PWD/cargo-home CARGO_NET_OFFLINE=true
        mkdir -p "$CARGO_HOME"
        {
          sed 's|^directory = "cargo-vendor-dir"$|directory = "${registryVendor}"|' ${registryVendor}/.cargo/config.toml
          # Its own crates-io section would point crates.io at the git directory.
          sed -e '/^\[source\.crates-io\]$/,/^$/d' -e 's|vendored-sources|vendored-git|' \
            -e 's|^directory = "cargo-vendor-dir"$|directory = "${gitVendor}"|' ${gitVendor}/.cargo/config.toml
        } >"$CARGO_HOME/config.toml"
        # The source filter omits code, but cargo-about still asks Cargo for
        # metadata for every workspace target. Create empty files at the paths
        # Cargo reports so explicit benches, examples, tests, and binaries stay
        # discoverable without making source edits rebuild notices.
        (cd source && cargo metadata --locked --offline --no-deps --format-version 1) > metadata.json
        tr ',' '\n' < metadata.json | sed -n 's/.*"src_path":"\([^"]*\)".*/\1/p' | while read -r path; do
          mkdir -p "$(dirname "$path")"
          touch "$path"
        done
        bash source/sh/notices.sh generate --crate ${crate.crateName} \
          --features ${lib.escapeShellArg (lib.concatStringsSep "," features)} \
          --target ${rustTarget} --output $out
      '';

  buildRustCrate = pkgs.buildRustCrate.override {
    rustc = rustToolchain;
    cargo = rustToolchain;
    # nixpkgs' proc-macro-crate override bakes in its own cargo, a second
    # toolchain in every closure; point it at ours.
    defaultCrateOverrides =
      (pkgs.defaultCrateOverrides.override {
        buildPackages = pkgs.buildPackages // {
          cargo = rustToolchain;
        };
      })
      // {
        # jemalloc's configure runs -O0 test builds, which conflict with
        # Nix's _FORTIFY_SOURCE hardening (requires -O).
        tikv-jemalloc-sys = _: { hardeningDisable = [ "fortify" ]; };
      }
      # moq-gst's bindings find GStreamer through pkg-config.
      // lib.genAttrs [ "gstreamer-sys" "gstreamer-base-sys" "gstreamer-audio-sys" ] (
        _: _: {
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [
            pkgs.gst_all_1.gstreamer
            pkgs.gst_all_1.gst-plugins-base
          ];
        }
      );
  };

  # The target's baseline features (./target-features.nix). An unlisted target
  # fails here rather than silently building rind's portable backend.
  rustTarget = pkgs.stdenv.hostPlatform.rust.rustcTarget;
  targetFeatures =
    (import ./target-features.nix).${rustTarget}
      or (throw "nix/target-features.nix lists no baseline features for ${rustTarget}; add `rustc --print cfg --target ${rustTarget}`'s");

  generated = import ../rs/Cargo.nix { inherit pkgs targetFeatures; };

  # crate2nix leaves out the manifest's metadata, which buildRustCrate exports
  # as CARGO_PKG_*: moq-gst's plugin description reads it, and GStreamer
  # refuses a plugin without one. Workspace crates may inherit it.
  workspacePackage = (lib.importTOML ../Cargo.toml).workspace.package;
  manifestMetadata =
    src:
    lib.mapAttrs (name: value: if value.workspace or false then workspacePackage.${name} else value) (
      lib.filterAttrs (
        name: _:
        lib.elem name [
          "description"
          "homepage"
          "license"
          "repository"
          "rust-version"
        ]
      ) (lib.importTOML ((src.origSrc or src) + "/Cargo.toml")).package
    );

  key = c: "${c.crateName}-${c.version}";

  # crate2nix resolves features itself and reads `dep:rustls` as also turning
  # on a crate's same-named `rustls` feature, which in reqwest 0.13 pulls in
  # aws-lc-rs: a crate cargo never builds, so it is not in Cargo.lock and the
  # build fails. Keep only features cargo resolves with every workspace feature
  # on (`resolvedDefaultFeatures`, read through crate2nix's internals).
  cargoFeatures = lib.mapAttrs' (
    _: c: lib.nameValuePair (key c) (c.resolvedDefaultFeatures or null)
  ) generated.internal.crates;

  # rs/Cargo.nix builds proc macros, build scripts' dependencies, and what
  # those depend on from `pkgs.buildPackages`, and the rest from `pkgs`. On a
  # native build both are the same set, so a crate the host and target both use
  # would be one derivation; tag the build side so `profile` builds the host
  # copy apart, as cargo does. Its own buildPackages stays tagged.
  hostPkgs = pkgs.buildPackages // {
    moqHost = true;
    buildPackages = hostPkgs;
  };
  targetPkgs = pkgs // {
    buildPackages = hostPkgs;
  };

  # buildRustCrate names a crate's rlib by its name, version, features, and
  # dependencies, but not its profile, so the host and target copies of a crate
  # share a file name. It also hands a crate every transitive dependency of its
  # proc macros, which would put host copies beside target ones in its
  # target/deps, where one shadows the other. rustc loads a proc macro without
  # its dependencies, so a proc macro passes none on. buildRustCrate reads a
  # dependency's completeDeps through lib.getLib, so this patches that too.
  hideProcMacroDeps =
    crate: drv:
    if crate.procMacro or false then
      drv
      // {
        completeDeps = [ ];
        lib = drv.lib // {
          completeDeps = [ ];
        };
      }
    else
      drv;

  # cargo's release build-override. Opt-level 0 alone would turn on rustc's
  # debug assertions and overflow checks, which the release profile keeps off.
  buildOverride = [
    "-C opt-level=0"
    "-C debug-assertions=off"
    "-C overflow-checks=off"
    "-C embed-bitcode=no"
  ];

  # Cargo.toml's `[profile.release]`, which buildRustCrate does not read:
  # codegen-units 1, and fat LTO and stripped symbols on the final artifact.
  # Like cargo under fat LTO, a target crate only the final link reads
  # compiles to LLVM bitcode alone, and host crates (cargo's build-override)
  # to unoptimized machine code. Every non-root crate is the same derivation
  # in each package whose features resolve it the same way.
  profile =
    {
      root,
      rustflags,
      rootAttrs,
      host,
    }:
    crate:
    assert lib.assertMsg (
      crate.procMacro or false -> host
    ) "nix/crates.nix: proc macro ${key crate} reached the target side";
    let
      isRoot = crate.crateName == root;
      local = lib.isPath crate.src || crate.src ? origSrc;
      resolved = cargoFeatures.${key crate} or null;
      # As cargo does, LTO a library only when all its crate types allow it
      # (moq-gst's cdylib is also an rlib), and compile a dependency to bitcode
      # alone only when everything linking it uses LTO. A root without a crate
      # type links only its binaries, so its own lib is bitcode alone too.
      rootTypes = generated.internal.crates.${root}.type or null;
      libLto = rootTypes != null && lib.all (t: t == "staticlib" || t == "cdylib") rootTypes;
      bitcode = (rootTypes == null || libLto) && !isRoot && !host;
      features =
        if resolved != null then
          lib.filter (f: lib.elem f resolved) (crate.features or [ ])
        else
          crate.features or [ ];
      # Separate tikv-jemalloc-sys's C build from its libc dependency so libc
      # feature changes across roots reuse libjemalloc_pic.a instead of
      # rebuilding jemalloc from source.
      jemallocLib = buildRustCrate (
        crate
        // {
          inherit features;
          dependencies = [ ];
          codegenUnits = 16;
          extraRustcOpts = rustflags ++ buildOverride;
          extraRustcOptsForBuildRs = rustflags ++ buildOverride;
          CARGO_CFG_TARGET_FEATURE = lib.concatStringsSep "," targetFeatures;
          postPatch = ": > src/lib.rs";
        }
      );
    in
    buildRustCrate (
      crate
      // {
        codegenUnits = if host then 16 else 1;
        # Later -C flags win over buildRustCrate's own -C opt-level=3. Cargo.nix
        # turns targetFeatures into `-C target-feature=+...`, which the baseline
        # already enables, so leave rustc's invocation as cargo's.
        extraRustcOpts =
          lib.filter (o: !lib.hasPrefix "-C target-feature=" o) (crate.extraRustcOpts or [ ])
          ++ rustflags
          ++ lib.optionals host buildOverride
          ++ lib.optional bitcode "-C linker-plugin-lto";
        extraRustcOptsForBuildRs = rustflags ++ buildOverride;
        # Cargo exports this to build scripts; buildRustCrate does not.
        CARGO_CFG_TARGET_FEATURE = lib.concatStringsSep "," targetFeatures;
      }
      // lib.optionalAttrs (resolved != null) {
        inherit features;
      }
      // lib.optionalAttrs (crate.crateName == "tikv-jemalloc-sys") {
        JEMALLOC_OVERRIDE = "${jemallocLib.lib}/lib/tikv-jemalloc-sys.out/lib/libjemalloc_pic.a";
        passthru = (crate.passthru or { }) // {
          inherit jemallocLib;
        };
      }
      // lib.optionalAttrs local (manifestMetadata crate.src)
      // lib.optionalAttrs local {
        src = lib.cleanSourceWith {
          inherit (crate) src;
          filter = filterSources;
        };
      }
      # cargo -p builds no dependency's binaries. An explicit empty list also
      # stops buildRustCrate guessing them from src/main.rs.
      // lib.optionalAttrs (local && !isRoot) { crateBin = [ ]; }
      # A dependency is only read as an rlib. Linking its cdylib or staticlib
      # from bitcode fails on macOS, whose ld takes no LTO plugin (crc-fast).
      // lib.optionalAttrs (!isRoot && crate ? type) {
        type = lib.filter (t: t == "lib" || t == "rlib") crate.type;
      }
      // lib.optionalAttrs isRoot (
        let
          # The root's resolved features, as its build enables them.
          rootNotices = notices crate features;
        in
        {
          # Named like the package, not buildRustCrate's rust_<crate>.
          pname = crate.crateName;
          name = "${crate.crateName}-${crate.version}";
          preBuild = ''
            EXTRA_LINK_ARGS_BINS+=" -C lto=fat -C strip=symbols"
            EXTRA_LINK_ARGS_LIB+=" ${
              if libLto then "-C lto=fat " else lib.optionalString (rootTypes == null) "-C linker-plugin-lto "
            }-C strip=symbols"
          '';
        }
        // rootAttrs
        // {
          # Binary redistributions must carry the notices of the third-party
          # code they link.
          postInstall = ''
            install -Dm644 ${rootNotices} "$out/share/doc/${crate.crateName}/THIRD-PARTY-NOTICES"
          ''
          + rootAttrs.postInstall or "";
          passthru = (crate.passthru or { }) // (rootAttrs.passthru or { }) // { notices = rootNotices; };
        }
      )
    );

  # The dependency crates a root links, as the library outputs its build reads.
  deps =
    root:
    map (n: n.drv) (
      builtins.genericClosure {
        startSet = map (d: {
          key = d.outPath;
          drv = d;
        }) (root.dependencies ++ root.buildDependencies);
        operator =
          { drv, ... }:
          map
            (d: {
              key = d.outPath;
              drv = d;
            })
            (
              (drv.dependencies or [ ])
              ++ (drv.buildDependencies or [ ])
              ++ lib.optional (drv ? jemallocLib) drv.jemallocLib.lib
            );
      }
    );
in
{
  # Build workspace crate `root` as `cargo build --release -p <root> --features
  # <features>` would. `deps` links every dependency crate's output, so one
  # path's closure holds what a later build of the root substitutes.
  build =
    {
      root,
      features ? [ ],
      rustflags ? [ ],
      rootAttrs ? { },
    }:
    let
      drv =
        (import ../rs/Cargo.nix {
          inherit targetFeatures;
          pkgs = targetPkgs;
          buildRustCrateForPkgs =
            p: crate:
            hideProcMacroDeps crate (
              profile {
                inherit root rustflags rootAttrs;
                host = p.moqHost or false;
              } crate
            );
        }).workspaceMembers.${root}.build.override
          { features = [ "default" ] ++ features; };
    in
    drv
    // {
      deps = pkgs.linkFarm "${root}-deps" (
        map (d: {
          name = builtins.unsafeDiscardStringContext (baseNameOf d.outPath);
          path = d;
        }) (deps drv)
      );
    };
}
