# [M] Wire standalone snek toolchain and MIR verification into moq CI

## Goal

`moq` pins `kixel-ai/rattle2`'s bwrap-free standalone `snek` toolchain (`snek-v0.2.0`) in `flake.nix` for both `x86_64-linux` and `aarch64-linux` (and installs prebuilt `snek-v0.2.0` release binaries in every workflow that builds `moq-auth` outside the dev shell, including `platform.yml`, `nightly.yml`, and `release-binary.yml`), fetches committed-hash MIR from `https://mir.moq.dev` over unauthenticated HTTPS without `gh auth`, and runs proof and MIR-upload checks (`snek prove --check` on `x86_64-linux` and `aarch64-linux`, including `public-linux-arm64` merge-queue runners; `snek upload --check` everywhere) in `sh/dispatch.sh` and CI when `snek.toml`, `rattle/**`, or the `rattle2` flake input changes.

Non-goals: moving Rattle crates (`kio`, `paths`, `kixel_net`, `moq_auth`) or modifying `rs/moq-auth` / `js/auth` source code.

## Plan

Decided 2026-12-25 (maintainer, [#13782](https://github.com/moq-dev/moq/issues/13782), [#13783](https://github.com/moq-dev/moq/issues/13783)):
- ✅ Retire `rust2-wasm` and commit in `0.23` to graduating `auth` only to `rattle2`, planned as a full `[XL]` epic starting with standalone `snek` + CI wiring (rejected: planning only the toolchain step; replacing all JS protocol packages with `snek js` now; deferring until `rattle2`'s WasmGC spike reports).

Decided 2026-12-27 (afk-unsure, /quest-afk, per [#14480](https://github.com/moq-dev/moq/issues/14480)):
- ✅ Drop the sequential `moq-dev/kodecs#539` wait so `moq` runs in parallel with `moq-dev/kodecs#642` once `snek-v0.2.0` publishes, target bwrap-free staged-tempdir proving on both `x86_64-linux` and `aarch64-linux` (zero Nix `rattle-root` / `bubblewrap` required), enable `snek prove --check` on `public-linux-arm64` merge-queue runners as well as `x86_64-linux`, and add `aarch64` alongside `x86_64` in `## Hosts` so `azure-arm` executes these quests directly (rejected: keeping the sequential `moq-dev/kodecs#539` gate and x86-64-only host restriction).

Steps:
- **Nix flake & dev shells (`flake.nix`, `flake.lock`):**
  - Add `rattle2` (`github:kixel-ai/rattle2`, pinned to `snek-v0.2.0` or later) to `flake.nix` inputs (matching `swole`'s isolation pattern so `rattle2` builds from its own tested inputs) and add `rattle2.packages.${system}.snek` to the default dev shell as well as `.#rs` and `.#js` (which `release-rs.yml` and `release-js.yml` use) for both `x86_64-linux` and `aarch64-linux`. `snek-v0.2.0` uses staged per-step temp dirs + cleared env with zero `bubblewrap` or Nix `rattle-root` required.
- **Non-Nix CI runners (`.github/actions/snek`, `.github/workflows/platform.yml`, `.github/workflows/nightly.yml`, `.github/workflows/release-binary.yml`):**
  - Add a local composite action installing the pinned prebuilt `snek-v0.2.0` release archive in every workflow job that builds `moq-auth` outside the Nix dev shell (`windows-latest` and macOS runners in `platform.yml`/`nightly.yml`, plus the `windows-latest` and Linux `cargo zigbuild` jobs in `release-binary.yml`, mirroring `.github/actions/nextest` and `quest`'s prebuilt release pattern) so non-Nix Rust/JS builds can run `snek fetch`, `snek rs emit`, and proving/emission with zero Nix, `rattle-root`, or `gh auth`.
- **Root `snek.toml`:**
  - Add root `snek.toml` pinning the `snek-v0.2.0` Rattle compiler commit/hash, stdlib release/hash, `mir_url = "https://mir.moq.dev"`, and `crates_dir = "rattle"`, aligned with `moq-dev/kodecs#642` in parallel.
- **Diff-scoped CI integration (`sh/dispatch.sh`, `justfile`, `.github/workflows/queue-build.yml`, `.github/workflows/nightly.yml`):**
  - Register a `rattle` module in `sh/dispatch.sh` scoped to `^(snek\.toml|rattle/)` with `flake='rattle2'` so unrelated diffs pay zero check cost.
  - On all hosts, run `snek fetch` (unauthenticated HTTPS GET against `https://mir.moq.dev`, verifying SHA-256 against committed `mir/program.sha256` / `interface.txt` / `sources.sha256`) and `snek upload --check` (unauthenticated HTTPS `HEAD` verifying every committed MIR object is published).
  - On Linux (`x86_64-linux` and `aarch64-linux`, including local `azure-arm` and x86-64 `just ci`, `main`'s `public-linux-arm64` merge-queue runners, Nightly, and the `release` merge queue), also run `snek prove --check`. Keep PR and branch workflows strictly read-only (`GITHUB_TOKEN` read-only, no write secrets).
- **Verification:**
  - Confirm `snek --version` and `snek toolchain` work inside `nix develop` with zero `gh auth`, `sh/dispatch.sh check --query` selects `rattle` only when `snek.toml`, `rattle/**`, or `flake.lock`'s `rattle2` input changes, and `just ci` passes.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rattle2: `snek-v0.2.0` release published (containing bwrap-free staged-tempdir proving + `aarch64-linux` proving + pre-compiled `aarch64-linux` stdlib on `https://mir.moq.dev`; `snek-v0.1.0` is currently latest). Check that `kixel-ai/rattle2` has published the `snek-v0.2.0` release archives and `https://mir.moq.dev` serves the pinned `aarch64-linux` and `x86_64-linux` stdlib.

## Closes

- [#14480](https://github.com/moq-dev/moq/issues/14480)

## Related

- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - parent graduation issue
- [Graduate kodecs-h265 and rbsp from rattle2 as native Rattle](https://github.com/moq-dev/kodecs/issues/539) - parallel `kodecs` graduation track (`moq-dev/kodecs#642`)

## Hosts

- linux - verifying `snek prove --check` and Linux CI wiring requires Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
