# [L] Replace crate2nix and rs/Cargo.nix with pure-Nix Cargo and mbx cache reuse

## Goal

Delete `rs/Cargo.nix`, `rs/crate-hashes.json`, `nix/target-features.nix`, `sh/rs/cargo-nix.sh`, and `nix/crates.nix`'s `buildRustCrate` Cargo-emulation layer, replacing them with a pure-Nix `rustPlatform.importCargoLock` + real `cargo build --release --offline` builder that reuses `mbx` per-crate caches via `--option extra-sandbox-paths` in CI and local dev while keeping pure external `nix run` / `nix.moq.dev` substitution identical.

Non-goals: changing Nix package names, shipped binaries/libraries/headers/notices, runtime closure minimality, or `[profile.release]` optimization flags; changing downstream `moq-dev/moq.pro`'s own `nix/Cargo.nix`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` after throwaway spike on `azure-arm`): ✅ replace `crate2nix` + `rs/Cargo.nix` with pure-Nix `importCargoLock` + real `cargo` + optional `mbx` sandbox cache reuse via `extra-sandbox-paths` (rejected: pure-Nix multi-tier `depsStable`/`depsAll` without `mbx`; hybrid tiered + `mbx`; pruned `crate2nix`).

Decided 2026-12-25 (maintainer, `/quest-review` trust-boundary decision): ✅ split `.github/workflows/cache.yml` into an unprivileged `build` job reusing Kixel Quest's protected-`main`-only OIDC `setup-mbx` bucket (never GitHub Actions `actions/cache`) and a separate `publish` job holding `cache-write` to sign and push the 4 built closures to `nix.moq.dev`, while keeping `.github/workflows/release-nix.yml` on pure Cargo with zero cache restore (rejected: pure Cargo in `cache.yml`; running `cache.yml` build on a self-hosted runner).

Observed throwaway spike measurements (`azure-arm`, 8 cores/job, fat LTO, across `moq-relay`, `moq`, `moq-boy`, `moq-shaper`):

- Pruned `crate2nix` eliminated only **30.0% (18/60)** of recent `rs/Cargo.nix` commits (160 touches/30d); **70.0% (42/60)** still collided, and even after [PR #13880](https://github.com/moq-dev/moq/pull/13880) `nix build --dry-run` still built **562 `rust_*` derivations** (including 3 distinct `moq-net` and 2 distinct `kio`/`moq-mux`/`hang`).
- All 11 git entries in `Cargo.lock` (`swole*`, `uniffi*`, `weedle2`) belong only to dev-deps or non-Nix crates; pure-Nix `builtins.fromTOML` BFS pruning drops them so `importCargoLock` fetches crates.io tarballs individually via existing lockfile checksums with zero `outputHashes` and zero `ipetkov/crane` input.
- Pure-Nix Cargo + `mbx` inside strict `sandbox = true` Nix achieved:
  - 1-line `rs/moq-relay/src/main.rs` edit: **338/341 `mbx` hits (99.1%)** restored in **0.44 s** (`752 MiB`), **3m 52s** total (3m 51s LLVM fat-LTO link).
  - `Cargo.lock` + `/nix/store` vendor hash change + `moq-relay` edit (without `.git` in the sandbox): **338/341 `mbx` hits (99.1%)** in **1.54 s**, **3m 59s** total.
  - 1-line `rs/moq-net/src/lib.rs` edit across all 4 runtime binaries: `moq-shaper` **86/86 hits in 0.60 s**, `moq-boy` **450/459 hits**, `moq-relay` **332/341 hits**, `moq` **515/536 hits**.
  - Direct host dev-shell `mbx` -> Nix sandbox sharing: **69/86 hits (80.2%)** on `moq-shaper` (remaining 17 were `build.rs` crates from differing `MBX_SHIMS_DIR`).
  - Zero `.deps` NARs pushed to `nix.moq.dev`; clean binary runtime closures (`moq-relay` 86.5 MiB, `moq` 110.0 MiB, `moq-boy` 80.3 MiB, `moq-shaper` 58.3 MiB).

Implementation:

1. **Replace `nix/crates.nix` with a pure-Nix Cargo + optional `mbx` builder (`nix/rust.nix` or rewritten `nix/crates.nix`)**:
   - Parse `../Cargo.lock` and workspace `Cargo.toml`s in pure Nix (`builtins.fromTOML`), BFS-pruning to each package group's normal+build closure (dropping `dev-dependencies`, `[[bench]]`, `[[test]]`, `[[example]]`, `workspace-hack`, non-Nix members, and unreachable git deps) and feeding `lockFileContents` to `pkgs.rustPlatform.importCargoLock`.
   - Keep `nix/unreleased.toml` source filtering so test/bench/proof/doc edits never bust release derivations, and keep `moq-video`'s embedded `.ptx`/`.spv` assets verified by `flake.nix`'s `checks.package-source-assets`.
   - Copy (not symlink) vendored crates into `$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f` inside `/build` and configure `[source.vendored-sources]` there: `mbx` canonicalizes symlinks and rejects paths outside `CARGO_HOME`/workspace, and copying into `/build` also prevents `/nix/store/<hash>-cargo-vendor-dir` panic paths from leaking into runtime closures (verified 848 MiB -> 86.5 MiB).
   - Keep `CARGO_TARGET_DIR`, `MBX_TARGET_ROOT`, `MBX_OUT_DIR_ROOT`, `MBX_INCREMENTAL_ROOT`, and `MBX_SHIMS_DIR` under `/build` so Nix's `ld-wrapper` never rejects an impure link path outside `$NIX_BUILD_TOP`.
   - When `/nix-mbx/bin` and `/nix-mbx/cache` exist (mounted via `--option extra-sandbox-paths`), invoke `/nix-mbx/bin build --release --offline ...` inside a subshell with `MBX_CACHE_DIR=/nix-mbx/cache`, `MBX_SHARE_WORKSPACE_ROOT=true`, `MBX_SHARE_OUT_DIR=true`, `MBX_SHARED_INCREMENTAL=false`, `MBX_GC_AUTO=false`, `MBX_SCHED_DISABLE=1`, `MBX_TARGET_LANES=false`, and `umask 0000` scoped to the subshell so `$out` keeps normal `0555`/`0755` permissions (avoiding Nix's suspicious-permission rejection). When `/nix-mbx` is absent, run plain `cargo build --release --offline ...` with the exact same `/nix/store/<hash>` output path.
   - Support all 7 Nix outputs in `nix/overlay.nix`: `moq-relay`, `moq` (`moq-cli`), `moq-boy`, `moq-shaper`, `moq-bench`, `libmoq` (reading `moq.h` from Cargo's `--message-format=json` `build-script-executed` `OUT_DIR` alongside `target/release/libmoq.a`), and `moq-gst` (with `pkg-config` + `gst_all_1.gstreamer` + `gst_all_1.gst-plugins-base`, keeping macOS `install_name_tool` fixup and `moq-gst` `symlinkJoin` smoke check).
   - Preserve `hardeningDisable = [ "fortify" ]` for `tikv-jemalloc-sys`, `RUSTFLAGS="-C force-frame-pointers=yes"` on runtime binaries, `NIX_NO_SELF_RPATH=1`, CA bundles, and third-party license notices (`LICENSE-OPUS`, `LICENSE-IJG`, `LICENSE-OPENH264`).
   - Consider building `moq` before `moq-relay`/`moq-boy` in `sh/gh/cache-runtime.sh` (or sharing one build pass) so parallel builds don't redundantly compile `moq-net` on a cold/net-edit cache miss.
2. **Wire CI caching safely and drop `.deps` NAR publishing**:
   - Never restore from GitHub Actions `actions/cache` (`jdx/mr-boxington-action` `github-cache-mode: objects`) in a signing job or any job feeding `cache-write`: `.github/workflows/smoke.yml`'s `cloudflare` and `moxygen` jobs run on `refs/heads/main` and write `actions/cache` after compiling unreviewed third-party Git HEAD, so a shared `main` Actions cache is not a signing trust boundary.
   - Split `.github/workflows/cache.yml` into two jobs and update `sh/gh/cache-runtime.sh` to drop `.deps` builds/uploads/refreshes (so `nix.moq.dev` stores only the 4 stripped runtime binaries):
     - `build` (unprivileged: `permissions: { contents: read, id-token: write }`, no `cache-write` environment and no signing/B2 secrets): uses `./.github/actions/rust-cache` / `kixel-ai/quest`'s OIDC-gated `setup-mbx` bucket (admitting only reviewed `refs/heads/main` trees, excluding `smoke.yml`), runs `mbx prefetch`, passes `--option extra-sandbox-paths "/nix-mbx/cache=$MBX_CACHE_DIR /nix-mbx/bin=$(readlink -f $(which mbx))"` into `nix build .#moq-relay .#moq .#moq-boy .#moq-shaper`, and uploads only the 4 built Nix store closures as a workflow artifact.
     - `publish` (`needs: build`, `environment: cache-write`): imports the 4 store closures, signs them with `NIX_SIGNING_KEY`, pushes them to `nix.moq.dev`, and updates/refreshes the runtime GC roots.
   - Extend `sh/gh/workflow-security.test.ts` so its `cache-write` invariant rejects any direct `mr-boxington`, `mbx`, or `actions/cache` usage inside any job holding `cache-write` (not only `./.github/actions/rust-cache`), and asserts `cache.yml`'s `build` job grants `id-token: write` without `cache-write`.
   - Keep `.github/workflows/release-nix.yml` (Linux + macOS permanently signed release tags) on the pure Cargo fallback with zero cache restore.
3. **Delete `crate2nix` artifacts and clean every caller**:
   - Delete `rs/Cargo.nix`, `rs/crate-hashes.json`, `sh/rs/cargo-nix.sh`, `nix/target-features.nix`, `flake.nix`'s `checks.rust-target-features`, and `rs/justfile`'s `cargo-nix` recipe.
   - Remove `module cargo_nix` from `sh/dispatch.d/nix.sh` and `sh/dispatch-query.test.py`, remove `cargo-nix.sh` / `CRATE2NIX` from `flake.nix`'s `apps.land-generated` and `quest.toml`'s `[land.generated]`, and update `sh/quest-tasks.test.py`, `sh/gh/cache.test.ts`, `.github/workflows/release-rs.yml`, `.github/workflows/platform.yml`, `.github/dependabot.yml`, `.gitattributes`, `CONTRIBUTING.md`, `Cargo.toml`'s `[profile.release]` comment, and `doc/`.
   - Update `flake.nix`'s `checks.package-source-assets` to verify the filtered source tree contains `rs/moq-video/src/frame/nv12_resize.ptx` and `rs/moq-video/src/encode/backend/vulkan/nv12.spv`.
4. **Verify**:
   - Build all 7 Nix packages (`moq-relay`, `moq`, `moq-boy`, `moq-shaper`, `moq-bench`, `libmoq`, `moq-gst`) and run `nix flake check` through `quest gate`.
   - Verify both `mbx`-accelerated (warm hit rate, binary execution, closure size) and pure no-`mbx` fallback produce working binaries with clean closures (zero `/nix/store/*-cargo-vendor-dir` references).
   - Run `just gh test` and `just ci`.

Follow-up (non-blocking, outside this repo): configure optional `/nix-mbx` `extra-sandbox-paths` in `kixel-ai/dotfiles` for local dev hosts that want `nix build` to share local `mbx` caches.

Public API: none. Wire: none.

## Required

- [Auto-discover tooling tests/benches, split sh/dispatch.sh and rs/justfile, and group quest.toml tooling tasks](/quest/0.22.0/dev-velocity/decouple-dispatch-registries-and-quest-toml.md) - splits `sh/dispatch.sh` into `sh/dispatch.d/nix.sh` and restructures `quest.toml` first so removing `cargo_nix` never collides

## Related

- [Tier local just check for fast feedback and add just rs/js fast inner loops](/quest/0.22.0/dev-velocity/local-check-tiering-and-fast-loop.md) - runs in parallel after the dispatch split on disjoint `sh/dispatch.d/` files
