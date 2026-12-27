# Pure-Nix Cargo builds for the published packages.
#
# Cargo owns dependency resolution and release profiles. Nix only vendors the
# locked registry/git sources and runs Cargo in its sandbox. When the optional
# /nix-mbx mounts are present, Cargo is replaced by mbx's Cargo-compatible
# command so unchanged crate actions can be reused across Nix builds.
{
  pkgs,
  rustToolchain,
}:
let
  inherit (pkgs) lib;

  unreleased = lib.importTOML ./unreleased.toml;
  rootManifest = builtins.fromTOML (builtins.readFile ../Cargo.toml);
  lock = builtins.fromTOML (builtins.readFile ../Cargo.lock);

  # Workspace members are listed as rs/* in Cargo.toml. Expand that one glob in
  # pure Nix so no Cargo metadata process is needed while evaluating the flake.
  memberDirs =
    (lib.filter (path: builtins.pathExists (path + "/Cargo.toml")) (
      map (name: ../rs + "/${name}") (builtins.attrNames (builtins.readDir ../rs))
    ))
    ++ lib.optional (builtins.pathExists ../rs/kio/macros/Cargo.toml) ../rs/kio/macros;

  # Only packages in this root's normal/build closure need to be workspace
  # members. Test-only tools such as uniffi-bindgen stay out of release source.
  manifests = lib.listToAttrs (
    map (
      path:
      let
        manifest = builtins.fromTOML (builtins.readFile (path + "/Cargo.toml"));
      in
      lib.nameValuePair manifest.package.name {
        inherit manifest path;
      }
    ) memberDirs
  );

  releaseMembers =
    root:
    pkgs.writeText "${root}-release-workspace-members" (
      lib.concatStringsSep "\n" (
        map (package: lib.removePrefix "${toString ../.}/" (toString manifests.${package.name}.path)) (
          lib.filter (package: manifests ? ${package.name}) (closure root)
        )
      )
    );

  # Cargo's lockfile dependency strings carry a version only when a package
  # name occurs more than once. Resolve those strings against the locked
  # package table, failing loudly on an ambiguous or missing edge.
  packageKey = package: "${package.name} ${package.version} ${package.source or "path"}";
  packageFor =
    dependency: packages:
    let
      words = lib.splitString " " dependency;
      name = builtins.head words;
      version =
        if lib.length words > 1 && lib.hasPrefix "0" (builtins.elemAt words 1) then
          builtins.elemAt words 1
        else if lib.length words > 1 && lib.match "[0-9].*" (builtins.elemAt words 1) != null then
          builtins.elemAt words 1
        else
          null;
      matches = lib.filter (
        package: package.name == name && (version == null || package.version == version)
      ) packages;
    in
    if lib.length matches == 1 then
      builtins.head matches
    else if matches == [ ] then
      throw "nix/crates.nix: lockfile has no package for dependency ${dependency}"
    else
      throw "nix/crates.nix: dependency ${dependency} resolves to multiple locked packages";

  # Normal and build dependencies from a workspace manifest. Target-specific
  # tables are included, while dev-dependencies, benches, examples, and tests
  # remain out of release closures.
  manifestDependencies =
    manifest:
    let
      direct = [
        manifest.dependencies or { }
        manifest.build-dependencies or { }
      ];
      targetTables = lib.attrValues (manifest.target or { });
      target = lib.concatMap (table: [
        table.dependencies or { }
        table.build-dependencies or { }
      ]) targetTables;
    in
    lib.unique (
      lib.concatMap (
        table:
        map (
          name:
          let
            value = table.${name};
          in
          {
            package = if builtins.isAttrs value then value.package or name else name;
          }
        ) (lib.attrNames table)
      ) (direct ++ target)
    );

  directPackages =
    package: packages:
    let
      names =
        if manifests ? ${package.name} then
          manifestDependencies manifests.${package.name}.manifest
        else
          [ ];
      lockedDependencies = package.dependencies or [ ];
      byName =
        name:
        lib.filter (dependency: builtins.head (lib.splitString " " dependency) == name) lockedDependencies;
      resolved =
        dependency:
        let
          exact = byName dependency.package;
        in
        packageFor (if exact == [ ] then dependency.package else builtins.head exact) packages;
    in
    if manifests ? ${package.name} then
      map resolved names
    else
      map (dependency: packageFor dependency packages) lockedDependencies;

  # Breadth-first traversal keeps only the normal/build closure for a package.
  # Registry crates already have Cargo's resolved normal/build edges in the lock
  # file. Workspace crates use their manifests so their dev graph is omitted.
  closure =
    root:
    let
      start =
        let
          matches = lib.filter (package: package.name == root) lock.package;
        in
        if lib.length matches == 1 then
          matches
        else
          throw "nix/crates.nix: package ${root} is absent or ambiguous in Cargo.lock";
      walk =
        seen: pending:
        if pending == [ ] then
          seen
        else
          let
            package = builtins.head pending;
            rest = builtins.tail pending;
            key = packageKey package;
          in
          if lib.elem key seen then
            walk seen rest
          else
            walk (seen ++ [ key ]) (rest ++ directPackages package lock.package);
      keys = walk [ ] start;
    in
    lib.filter (package: lib.elem (packageKey package) keys) lock.package;

  tomlQuote = value: builtins.toJSON value;
  tomlArray = values: "[ ${lib.concatStringsSep ", " (map tomlQuote values)} ]";
  packageToml =
    packages: package:
    let
      # Cargo's lock entries include dev-dependencies, while sourceFor removes
      # those tables from the release manifests. Keep the serialized lock in
      # sync with that source so `--locked` can verify it without resolving a
      # graph that the release build intentionally does not contain.
      rawDependencies =
        if manifests ? ${package.name} then
          let
            names = manifestDependencies manifests.${package.name}.manifest;
          in
          lib.unique (
            lib.concatMap (
              dependency:
              lib.filter (locked: builtins.head (lib.splitString " " locked) == dependency.package) (
                package.dependencies or [ ]
              )
            ) names
          )
        else
          package.dependencies or [ ];
      dependencies = lib.map (
        dependency:
        let
          resolved = packageFor dependency packages;
          sameName = lib.filter (candidate: candidate.name == resolved.name) packages;
        in
        if lib.length sameName > 1 then "${resolved.name} ${resolved.version}" else resolved.name
      ) rawDependencies;
    in
    ''
      [[package]]
      name = ${tomlQuote package.name}
      version = ${tomlQuote package.version}
    ''
    + lib.optionalString (package ? source) ''
      source = ${tomlQuote package.source}
    ''
    + lib.optionalString (package ? checksum) ''
      checksum = ${tomlQuote package.checksum}
    ''
    + lib.optionalString (dependencies != [ ]) ''
      dependencies = ${tomlArray dependencies}
    ''
    + "\n";

  lockFor =
    root:
    let
      packages = closure root;
    in
    "version = ${toString lock.version}\n\n" + lib.concatMapStrings (packageToml packages) packages;

  # Cargo sees a workspace checkout, so copy the filtered tree and replace its
  # lockfile with the package's pruned lock before entering the derivation.
  sourceFor =
    root:
    let
      lockFile = pkgs.writeText "${root}-Cargo.lock" (lockFor root);
      sourceRoot = toString ../.;
      memberPaths = map (
        package: lib.removePrefix "${sourceRoot}/" (toString manifests.${package.name}.path)
      ) (lib.filter (package: manifests ? ${package.name}) (closure root));
      isMemberPath =
        path: lib.any (member: path == member || lib.hasPrefix "${member}/" path) memberPaths;
      isParentPath = path: lib.any (member: lib.hasPrefix "${path}/" member) memberPaths;
      sourceFilter =
        path: type:
        let
          absolute = toString path;
          relative = if absolute == sourceRoot then "" else lib.removePrefix "${sourceRoot}/" absolute;
          name = baseNameOf path;
          member = isMemberPath relative;
          parent = relative == "" || isParentPath relative;
          crateRoot = lib.any (memberPath: dirOf relative == memberPath) memberPaths;
          keepFile = lib.any (suffix: lib.hasSuffix suffix name) [
            ".rs"
            ".toml"
            ".ptx"
            ".spv"
          ];
          rootFile = relative == "Cargo.lock" || relative == "Cargo.toml";
          cargoConfig = relative == ".cargo" || relative == ".cargo/config.toml";
        in
        if type == "directory" then
          (parent || member || cargoConfig)
          && !(lib.elem name unreleased.directories)
          && !(crateRoot && lib.elem name unreleased.crate-directories)
        else
          !(lib.elem name unreleased.files) && (rootFile || cargoConfig || (member && keepFile));
      filteredTree = lib.cleanSourceWith {
        src = ../.;
        filter = sourceFilter;
      };
    in
    pkgs.runCommand "${root}-source" { nativeBuildInputs = [ pkgs.python3 ]; } ''
      mkdir -p "$out"
      cp -a ${filteredTree}/. "$out/"
      chmod -R u+w "$out"
      rm -f "$out/Cargo.lock"
      cp ${lockFile} "$out/Cargo.lock"
      python3 - "$out" ${releaseMembers root} <<'PY'
      import pathlib, re, sys

      members = [line.strip() for line in pathlib.Path(sys.argv[2]).read_text().splitlines() if line.strip()]

      # The release source omits tests, examples, and benches. Remove their
      # manifest targets and dev dependency tables so Cargo never discovers a
      # target whose source was intentionally filtered out.
      section = re.compile(r"^\[(?:\[)?[^]]+(?:\])?\]\s*$")
      drop = re.compile(r"^\[\[(?:bench|test|example)\]\]$|^\[(?:[^]]+\.)?dev-dependencies\]$")
      root = pathlib.Path(sys.argv[1])
      workspace = root / "Cargo.toml"
      text = workspace.read_text()
      text = re.sub(r"^members\s*=.*$", "members = [" + ", ".join(repr(member) for member in members) + "]", text, count=1, flags=re.M)
      text = re.sub(r"^default-members\s*=\s*\[.*?^\]\s*", "", text, count=1, flags=re.M | re.S)
      workspace.write_text(text)

      for path in root.rglob("Cargo.toml"):
          lines = path.read_text().splitlines(keepends=True)
          kept = []
          skipping = False
          for line in lines:
              header = section.match(line.strip())
              if header and drop.match(line.strip()):
                  skipping = True
                  continue
              if header:
                  skipping = False
              if not skipping:
                  kept.append(line)
          path.write_text("".join(kept))
      PY
    '';

  packageVersion =
    root: (manifests.${root}.manifest.package.version or rootManifest.workspace.package.version);

  rustPlatform = pkgs.makeRustPlatform {
    cargo = rustToolchain;
    rustc = rustToolchain;
  };

  mkCargo = lib.makeOverridable (
    {
      root,
      binary ? null,
      features ? [ ],
      library ? false,
      plugin ? false,
    }:
    rustPlatform.buildRustPackage (
      finalAttrs:
      let
        effectiveFeatures = lib.unique (finalAttrs.buildFeatures or [ ]);
      in
      {
        pname = root;
        version = packageVersion root;
        src = sourceFor root;
        cargoDeps = rustPlatform.importCargoLock {
          lockFileContents = lockFor root;
        };
        auditable = false;
        cargoBuildType = "release";
        doCheck = false;
        buildFeatures = features;
        dontCargoBuild = true;
        dontCargoInstall = true;
        nativeBuildInputs = [
          pkgs.pkg-config
          pkgs.jq
        ];
        # Cargo's setup hook otherwise exports a deliberately missing
        # JEMALLOC_OVERRIDE sentinel. The release profiles build jemalloc from
        # the locked crate source, so leave Cargo's vendored native libraries
        # enabled instead of sending that sentinel to tikv-jemalloc-sys.
        dontCargoUseSystemLibs = true;
        buildInputs = lib.optionals plugin [
          pkgs.gst_all_1.gstreamer
          pkgs.gst_all_1.gst-plugins-base
        ];
        hardeningDisable = lib.optional (lib.elem "jemalloc" effectiveFeatures) "fortify";

        # Keep every build path below /build. Nix's link wrapper rejects an
        # impure target directory and mbx canonicalizes paths outside its roots.
        buildPhase = ''
          runHook preBuild
          export CARGO_HOME="$NIX_BUILD_TOP/cargo-home"
          cargoVendor="$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f"
          mkdir -p "$cargoVendor"
          cp -aL "$cargoDeps"/. "$cargoVendor"/
          chmod -R u+w "$cargoVendor"
          rm -rf "$cargoVendor/.cargo"
          rm -f "$cargoVendor/Cargo.lock"
          for cargoConfig in .cargo/config.toml ../.cargo/config.toml; do
            if [[ -f "$cargoConfig" ]]; then
              sed -i "s|directory = \"cargo-vendor-dir\"|directory = \"$cargoVendor\"|" "$cargoConfig"
            fi
          done
          if ! grep -Fq "directory = \"$cargoVendor\"" .cargo/config.toml \
            && ! grep -Fq "directory = \"$cargoVendor\"" ../.cargo/config.toml; then
            echo "cargo vendor source was not configured" >&2
            exit 1
          fi
          export CARGO_TARGET_DIR="$NIX_BUILD_TOP/target"
          export MBX_TARGET_ROOT="$NIX_BUILD_TOP/target"
          export MBX_OUT_DIR_ROOT="$NIX_BUILD_TOP/out"
          export MBX_INCREMENTAL_ROOT="$NIX_BUILD_TOP/incremental"
          export MBX_SHIMS_DIR="$NIX_BUILD_TOP/shims"
          mkdir -p "$MBX_OUT_DIR_ROOT" "$MBX_INCREMENTAL_ROOT" "$MBX_SHIMS_DIR"

          # The lock supplied to importCargoLock is the complete source set for
          # this package's normal/build closure. Cargo may rewrite its dependency
          # edges offline to drop feature-disabled entries that were selected by
          # another workspace member.
          # The source tree and lock are pruned per output, so Cargo must update
          # the package-local lock graph offline after workspace targets vanish.
          # No registry access is possible and the vendored source remains fixed.
          args=(build --release --offline --package ${lib.escapeShellArg root})
            ${lib.optionalString (
              effectiveFeatures != [ ]
            ) "args+=(--features ${lib.escapeShellArg (lib.concatStringsSep "," effectiveFeatures)})"}
            ${lib.optionalString library "args+=(--message-format=json-render-diagnostics)"}

          run_build() {
            if [[ -x /nix-mbx/bin && -d /nix-mbx/cache ]]; then
              (
                export MBX_CACHE_DIR=/nix-mbx/cache
                export MBX_SHARE_WORKSPACE_ROOT=true
                export MBX_SHARE_OUT_DIR=true
                export MBX_SHARED_INCREMENTAL=false
                export MBX_GC_AUTO=false
                export MBX_SCHED_DISABLE=1
                export MBX_TARGET_LANES=false
                umask 0000
                /nix-mbx/bin "''${args[@]}"
              )
            else
              cargo "''${args[@]}"
            fi
          }
          ${lib.optionalString library ''
            set -o pipefail
            run_build | tee "$NIX_BUILD_TOP/cargo.json"
          ''}
          ${lib.optionalString (!library) ''
            run_build
          ''}
          runHook postBuild
        '';

        installPhase = ''
          runHook preInstall
          mkdir -p "$out/bin" "$out/lib" "$out/include"
          ${lib.optionalString (binary != null) ''
            install -Dm755 "$NIX_BUILD_TOP/target/release/${binary}" "$out/bin/${binary}"
          ''}
          ${lib.optionalString library ''
            install -Dm644 "$NIX_BUILD_TOP/target/release/libmoq.a" "$out/lib/libmoq.a"
            header=$(jq -er 'select(.reason == "build-script-executed" and (.package_id | contains("libmoq"))) | .out_dir' "$NIX_BUILD_TOP/cargo.json" 2>/dev/null | tail -n1 || true)
            if [[ -n "$header" && -f "$header/include/moq.h" ]]; then
              header="$header/include"
            elif [[ -z "$header" || ! -f "$header/moq.h" ]]; then
              header=$(find "$NIX_BUILD_TOP/target/release/build" \( -path '*/out/moq.h' -o -path '*/out/include/moq.h' \) -print -quit)
              header=$(dirname "$header")
            fi
            test -n "$header" -a -f "$header/moq.h"
            install -Dm644 "$header/moq.h" "$out/include/moq.h"
          ''}
          ${lib.optionalString plugin ''
            plugin="$NIX_BUILD_TOP/target/release/libgstmoq${pkgs.stdenv.hostPlatform.extensions.sharedLibrary}"
            test -f "$plugin"
            install -Dm755 "$plugin" "$out/lib/$(basename "$plugin")"
          ''}
          rmdir --ignore-fail-on-non-empty "$out/bin" "$out/lib" "$out/include"
          runHook postInstall
        '';
      }
    )
  );

  outputs = {
    moq-relay = mkCargo {
      root = "moq-relay";
      binary = "moq-relay";
      features = [ "jemalloc" ];
    };
    moq-cli = mkCargo {
      root = "moq-cli";
      binary = "moq";
      features = [ "jemalloc" ];
    };
    moq-boy = mkCargo {
      root = "moq-boy";
      binary = "moq-boy";
      features = [
        "jemalloc"
        "openh264"
      ];
    };
    moq-shaper = mkCargo {
      root = "moq-shaper";
      binary = "moq-shaper";
    };
    moq-bench = mkCargo {
      root = "moq-bench";
      binary = "moq-bench";
    };
    libmoq = mkCargo {
      root = "libmoq";
      features = [ "openh264" ];
      library = true;
    };
    moq-gst = mkCargo {
      root = "moq-gst";
      plugin = true;
    };
  };
in
{
  inherit outputs;

  # Compatibility with the overlay's old grouping helper. Each attribute is a
  # regular Cargo derivation, so Nix can substitute or build it independently.
  buildAll = { roots, ... }: lib.mapAttrs (root: _: outputs.${root}) roots;
  build = { root, ... }: outputs.${root};
}
