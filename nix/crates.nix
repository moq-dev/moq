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
  # what crates embed at compile time: moq-video's PTX and SPIR-V. A README,
  # CHANGELOG, or test edit rebuilds nothing. A release build that needs a
  # dropped file fails.
  unreleased = lib.importTOML ./unreleased.toml;
  filterSources =
    src: path: type:
    let
      crateRoot = toString (src.origSrc or src);
      name = baseNameOf path;
    in
    if type == "directory" then
      !(lib.elem name unreleased.directories)
      && !(dirOf path == crateRoot && lib.elem name unreleased.crate-directories)
    else
      !(lib.elem name unreleased.files)
      && lib.any (suffix: lib.hasSuffix suffix path) [
        ".rs"
        ".toml"
        ".ptx"
        ".spv"
      ];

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

  generated = import ../rs/Cargo.nix {
    inherit targetFeatures;
    pkgs = targetPkgs;
  };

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

  # As cargo does, LTO a library only when all its crate types allow it
  # (moq-gst's cdylib is also an rlib), and compile a dependency to bitcode
  # alone only when everything linking it uses LTO. A root without a crate
  # type links only its binaries, so its own lib is bitcode alone too.
  linkage =
    root:
    let
      rootTypes = generated.internal.crates.${root}.type or null;
      libLto = rootTypes != null && lib.all (t: t == "staticlib" || t == "cdylib") rootTypes;
    in
    {
      inherit rootTypes libLto;
      dependencyBitcode = rootTypes == null || libLto;
    };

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
      inherit (linkage root) rootTypes libLto dependencyBitcode;
      bitcode = dependencyBitcode && !isRoot && !host;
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
          filter = filterSources crate.src;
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

  # Third-party crates that build with every feature any root in the group turns
  # on, because a minor difference in one rebuilds every crate above it per root.
  # List only crates whose features add API a binary must call to notice, which
  # fat LTO then drops. A crate whose features change behavior (reqwest's TLS
  # provider) stays per root, as do workspace crates, whose features pick what a
  # binary ships (openh264, jemalloc).
  unifiedCrates = lib.genAttrs [
    "anyhow"
    "bitflags"
    "bytes"
    "cc"
    "crc32fast"
    "crossbeam-utils"
    "derive_more"
    "derive_more-impl"
    "either"
    "equivalent"
    "flate2"
    "form_urlencoded"
    "futures-util"
    "hashbrown"
    "indexmap"
    "linux-raw-sys"
    "log"
    "memchr"
    "mio"
    "num-integer"
    "portable-atomic"
    "semver"
    "serde"
    "serde_core"
    "serde_json"
    "serde_with"
    "simd-adler32"
    "subtle"
    "syn"
    "tokio"
    "tokio-util"
    "toml_datetime"
    "toml_parser"
    "tower"
    "tracing-core"
    "winnow"
    "zeroize"
  ] (_: null);

  # Build each workspace crate in `roots` as `cargo build --release -p <root>
  # --features <features>` would, except for `unifiedCrates`. Roots share every
  # dependency crate they resolve alike. A root's `deps` links every dependency
  # crate's output, so one path's closure holds what a later build of the root
  # substitutes.
  buildAll =
    {
      roots,
      rustflags ? [ ],
    }:
    let
      featuresOf = root: [ "default" ] ++ (roots.${root}.features or [ ]);

      # Every feature the roots turn on, by package. One root alone already has
      # them all.
      allFeatures = lib.optionalAttrs (lib.length (lib.attrNames roots) > 1) (
        lib.foldl' (
          featuresByPackageId: root:
          generated.internal.mergePackageFeatures {
            inherit featuresByPackageId;
            packageId = root;
            features = featuresOf root;
            target = generated.internal.makeDefaultTarget pkgs.stdenv.hostPlatform;
          }
        ) { } (lib.attrNames roots)
      );

      unify = map (
        d:
        if unifiedCrates ? ${d.name} then
          d // { features = (d.features or [ ]) ++ (allFeatures.${d.packageId} or [ ]); }
        else
          d
      );
      crateConfigs = lib.mapAttrs (
        packageId: c:
        c
        // {
          inherit packageId;
          dependencies = unify (c.dependencies or [ ]);
          buildDependencies = unify (c.buildDependencies or [ ]);
        }
      ) generated.internal.crates;

      # `root`'s crate graph. A node's `key` hashes everything its derivation
      # depends on that varies between roots, which costs far less than evaluating
      # the derivation, so nodes with equal keys share one.
      graph = lib.mapAttrs (
        root:
        {
          rootAttrs ? { },
          ...
        }:
        (generated.internal.builtRustCratesWithFeatures {
          inherit crateConfigs;
          packageId = root;
          features = featuresOf root;
          runTests = false;
          buildRustCrateForPkgsFunc =
            p: crate:
            let
              host = p.moqHost or false;
              built = hideProcMacroDeps crate (
                profile
                  {
                    inherit
                      root
                      rustflags
                      rootAttrs
                      host
                      ;
                  }
                  (
                    removeAttrs crate [ "packageId" ]
                    // {
                      dependencies = map drvOf crate.dependencies;
                      buildDependencies = map drvOf crate.buildDependencies;
                    }
                  )
              );
            in
            {
              inherit built;
              inherit (crate) dependencies buildDependencies;
              key = builtins.hashString "sha256" (
                builtins.toJSON [
                  crate.packageId
                  crate.features
                  host
                  (linkage root).dependencyBitcode
                  (map (d: d.key) crate.dependencies)
                  (map (d: d.key) crate.buildDependencies)
                ]
              );
            };
        }).crates.${root}
      ) roots;

      # The derivation of each dependency crate, by key. No root is its own
      # dependency, so none of these carries `rootAttrs`.
      shared = lib.listToAttrs (
        map (node: lib.nameValuePair node.key node.built) (
          builtins.genericClosure {
            startSet = lib.concatMap (r: r.dependencies ++ r.buildDependencies) (lib.attrValues graph);
            operator = node: node.dependencies ++ node.buildDependencies;
          }
        )
      );
      drvOf = node: shared.${node.key};
    in
    lib.mapAttrs (
      root: node:
      node.built
      // {
        deps = pkgs.linkFarm "${root}-deps" (
          map (d: {
            name = builtins.unsafeDiscardStringContext (baseNameOf d.outPath);
            path = d;
          }) (deps node.built)
        );
      }
    ) graph;
in
{
  inherit buildAll;

  # `buildAll` for one crate.
  build =
    {
      root,
      rustflags ? [ ],
      ...
    }@args:
    (buildAll {
      inherit rustflags;
      roots.${root} = removeAttrs args [
        "root"
        "rustflags"
      ];
    }).${root};
}
