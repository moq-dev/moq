# [M] Narrow Nix source filters, unify release derivations, and memoize Cargo.nix

## Goal

Nix runtime builds (`moq-relay`, `moq`, `moq-boy`, `moq-shaper`) ignore
test/bench/example/proof files, share one base dependency derivation graph
across the 4 binaries, trigger `cache.yml` only on runtime-affecting paths, and
avoid re-evaluating the full 70k-line `rs/Cargo.nix` dependency graph for every
root package.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ unify non-conflicting base
third-party dependency features across `[moq-relay, moq, moq-boy, moq-shaper]`
in `nix/crates.nix` (keeping heavy optional features such as `openh264` and
`jemalloc` isolated per binary and verifying `sh/size/report` stays flat under
fat LTO) alongside narrowing `filterSources`, tightening `cache.yml` paths,
adding `framePointers` to `moq-shaper`, and memoizing `import ../rs/Cargo.nix`
(rejected: skipping base-dep feature unification).

Measured across live `cache.yml` run
([51708944619](https://github.com/moq-dev/moq/actions/runs/51708944619), ~18.1
runner-hrs/day repo-wide) and `quest gate` Nix audits:

- Across `[moq-relay, moq, moq-boy, moq-shaper]`, Nix builds **815 unique
  `rust_*` derivations** (vs 480 in `moq-cli` = **335 redundant builds**),
  including **4 distinct `kio` & `kuic-sock`**, **3 distinct `moq-net`,
  `kixel-net`, `kuic`, `moq-json`, `qmux`, `moq-tokio`**, **2 distinct `hang`,
  `moq-mux`, `moq-uring`, `moq-auth`, `moq-stats`, `moq-audio`, `moq-video`**,
  and **0/68 cache overlap for `moq-shaper`** (because `nix/overlay.nix:93`
  omits `rustflags = framePointers`). Diffing `kio`'s `.drv` inputs showed base
  crates (`bytes`, `serde`, `serde_core`, `serde_json`, `bitflags`, `hashbrown`,
  `indexmap`, `tokio`, `nix`, `serde_with`) build separately per root due to
  minor feature diffs and cascade upward through every workspace crate.
- `nix/crates.nix:17-22` (`filterSources`) includes **150 `tests/` files, 39
  `benches/` files, 2 `examples/` files, plus `fuzz/`, `verify/`,
  `verify-verus/`** inside `moq-net`'s Nix source derivation, so any
  test/bench/proof edit busts the fat-LTO release cache.
- `.github/workflows/cache.yml:12-13` triggers on all `rs/**`, rebuilding on
  edits to tests, benches, proofs, `rs/xtask/**`, `rs/moq-ffi/**`,
  `rs/libmoq/**`, `rs/moq-gst/**`, and `rs/**/*.md`.
- `nix/crates.nix:59,274` imports the 2.1 MB / 70,655-line `rs/Cargo.nix` 8
  separate times (`nix eval` for 1 pkg = **2.56 s**, 7 pkgs = **19.31 s**).

Downstream check: `moq-dev/bench` consumes `moq-relay`, `moq`, and `moq-shaper`
from this flake; `moq-dev/moq.pro` builds `moq-relay` via its own
`nix/Cargo.nix`. Preserving binary names, features (`jemalloc`/`openh264`
isolation), and behavior keeps all downstream consumers unaffected.

Implementation:

1. **Exclude non-release directories in `nix/crates.nix:17-22` and
   `.github/workflows/cache.yml:12-13`**:
   - Filter out `/tests/`, `/benches/`, `/examples/`, `/fuzz/`, `/verify/`,
     `/verify-verus/`, and `/proptest-regressions/` in `filterSources` (keep
     any path actually referenced by `include_*!` or `build.rs`, verified by
     building all runtime packages).
   - Add matching `!`-exclusions to `.github/workflows/cache.yml`'s `on.push.paths`
     (excluding `rs/**/tests/**`, `rs/**/benches/**`, `rs/**/examples/**`,
     `rs/**/verify*/**`, `rs/**/*.md`, `rs/xtask/**`, `rs/moq-ffi/**`,
     `rs/libmoq/**`, `rs/moq-gst/**`) and update `sh/gh/cache.test.ts` so its
     input-coverage invariant stays accurate and enforces the filter.
2. **Unify `moq-shaper` rustflags and base third-party dep features
   (`nix/overlay.nix:93`, `nix/crates.nix`)**:
   - Pass `rustflags = framePointers` to `moq-shaper` in `nix/overlay.nix:93`.
   - Unify the base third-party dependency features causing the 4-way fan-out
     (`bytes`, `serde`, `serde_core`, `serde_json`, `bitflags`, `hashbrown`,
     `indexmap`, `tokio`, `nix`, `serde_with`, etc.) across the shared
     `framePointers` release profile in `nix/crates.nix` while keeping heavy
     optional features (`openh264`, `jemalloc`, `vpx`, etc.) isolated per root.
   - Verify via `sh/size/report` (or comparing output binary sizes before/after)
     that fat LTO strips unused code and binary sizes stay flat.
3. **Split shared dependency evaluation from per-root build attrs
   (`nix/crates.nix:59,139-278`)**:
   - Note that `profile` in `nix/crates.nix:139-243` captures `root` and
     `rootAttrs` (`isRoot` controls `crateBin = [ ]`, `pname`, fat-LTO
     `preBuild`, and `postInstall`), and `workspaceMembers.${root}.build.override`
     resolves features per root; caching the entire `Cargo.nix` attrset by
     `(rustflags, libLto)` alone would mis-build other roots with `crateBin = [ ]`
     and missing `postInstall`/license files.
   - Instead, evaluate a shared non-root dependency graph once per
     `(rustflags, bitcode)` profile (with `isRoot = false` for all deps) and
     apply `isRoot` / `rootAttrs` / `preBuild` / `postInstall` only to the
     selected root crate's derivation, or hoist the parsed `cargoNix = import
     ../rs/Cargo.nix` and share evaluated dependency derivations across roots
     while keeping each root's `pname`, `crateBin`, `preBuild`, and
     `postInstall` intact.
4. **Verify**:
   - Compare `nix-store -qR` unique `rust_*` derivation counts across
     `[moq-relay, moq, moq-boy, moq-shaper]`, `nix eval` wall time for all
     packages, binary sizes, and confirm each built package still ships its
     expected executable (`moq-relay`, `moq`, `moq-boy`, `moq-shaper`), CA
     bundle, and `share/doc/*/LICENSE-*` notices, and that editing a
     test/bench/proof file leaves all 4 `.drv` paths identical.
   - Run `bun test sh/gh/cache.test.ts`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - evaluates Linux Nix runtime closures
- nix - builds and audits Nix derivations via `nix-store -qR`
