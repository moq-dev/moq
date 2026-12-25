# [M] Wire standalone snek toolchain and MIR verification into moq CI

## Goal

`moq` pins `kixel-ai/rattle2`'s standalone `snek` toolchain in `flake.nix` (and installs prebuilt `snek` release binaries in every workflow that builds `moq-auth` outside the dev shell, including `platform.yml`, `nightly.yml`, and `release-binary.yml`), fetches committed-hash MIR from `https://mir.moq.dev` over unauthenticated HTTPS without `gh auth`, and runs proof and MIR-upload checks (`snek prove --check` on x86-64 Linux, `snek upload --check` everywhere) in `sh/dispatch.sh` and CI when `snek.toml`, `rattle/**`, or the `rattle2` flake input changes.

Non-goals: moving Rattle crates (`kio`, `paths`, `kixel_net`, `moq_auth`) or modifying `rs/moq-auth` / `js/auth` source code.

## Plan

Decided 2026-12-25 (maintainer, [#13782](https://github.com/moq-dev/moq/issues/13782), [#13783](https://github.com/moq-dev/moq/issues/13783)):
- ✅ Retire `rust2-wasm` and commit in `0.23` to graduating `auth` only to `rattle2`, planned as a full `[XL]` epic starting with standalone `snek` + CI wiring (rejected: planning only the toolchain step; replacing all JS protocol packages with `snek js` now; deferring until `rattle2`'s WasmGC spike reports).

Steps:
- **Nix flake & dev shells (`flake.nix`, `flake.lock`):**
  - Add `rattle2` (`github:kixel-ai/rattle2`) to `flake.nix` inputs (matching `swole`'s isolation pattern so `rattle2` builds from its own tested inputs) and add `rattle2.packages.${system}.snek` to the default dev shell as well as `.#rs` and `.#js` (which `release-rs.yml` and `release-js.yml` use). On `x86_64-linux`, `packages.x86_64-linux.snek` brings `rattle-root` and `bubblewrap` automatically.
- **Non-Nix CI runners (`.github/actions/snek`, `.github/workflows/platform.yml`, `.github/workflows/nightly.yml`, `.github/workflows/release-binary.yml`):**
  - Add a local composite action installing the pinned prebuilt `snek` release archive in every workflow job that builds `moq-auth` outside the Nix dev shell (`windows-latest` and macOS runners in `platform.yml`/`nightly.yml`, plus the `windows-latest` and Linux `cargo zigbuild` jobs in `release-binary.yml`, mirroring `.github/actions/nextest` and `quest`'s prebuilt release pattern) so non-Nix Rust/JS builds can run `snek fetch`, `snek rs emit`, and `snek js` with zero Nix or `gh auth`.
- **Root `snek.toml`:**
  - Add root `snek.toml` pinning the Rattle compiler commit/hash, stdlib release/hash, `mir_url = "https://mir.moq.dev"`, and `crates_dir = "rattle"`, reusing the layout proven by Vertical Slice #1 ([moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539)).
- **Diff-scoped CI integration (`sh/dispatch.sh`, `justfile`, `.github/workflows/queue-build.yml`, `.github/workflows/nightly.yml`):**
  - Register a `rattle` module in `sh/dispatch.sh` scoped to `^(snek\.toml|rattle/)` with `flake='rattle2'` so unrelated diffs pay zero check cost.
  - On all hosts, run `snek fetch` (unauthenticated HTTPS GET against `https://mir.moq.dev`, verifying SHA-256 against committed `mir/program.sha256` / `interface.txt` / `sources.sha256`) and `snek upload --check` (unauthenticated HTTPS `HEAD` verifying every committed MIR object is published).
  - On `x86_64-linux` (local x86-64 `just ci`, Nightly, and `release` merge queue; `main`'s merge queue runs on `public-linux-arm64`), also run `snek prove --check`. Keep PR and branch workflows strictly read-only (`GITHUB_TOKEN` read-only, no write secrets).
- **Verification:**
  - Confirm `snek --version` and `snek toolchain` work inside `nix develop` with zero `gh auth`, `sh/dispatch.sh check --query` selects `rattle` only when `snek.toml`, `rattle/**`, or `flake.lock`'s `rattle2` input changes, and `just ci` passes.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rattle2: standalone `snek` packaging (`quest/m9/graduate/snek-standalone.md`), unauthenticated HTTPS MIR fetch/upload (`quest/m9/graduate/mir-https-r2.md`), and `https://mir.moq.dev` cutover (`quest/m9/graduate/r2-bucket-cutover.md`) ship `packages.${system}.snek`, prebuilt Linux/macOS/Windows release binaries, and the pinned stdlib on `https://mir.moq.dev`. Check that `kixel-ai/rattle2` `main` exports `packages.${system}.snek` with published release archives and `https://mir.moq.dev` serves the pinned stdlib.
- moq-dev/kodecs: Vertical Slice #1 ([moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539)) proves the standalone `snek` + `https://mir.moq.dev` downstream CI pattern end-to-end before `moq` mirrors it. Check that `moq-dev/kodecs#539` (or its toolchain PR) has landed.

## Related

- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - parent graduation issue
- [Graduate kodecs-h265 and rbsp from rattle2 as native Rattle](https://github.com/moq-dev/kodecs/issues/539) - Vertical Slice #1 preceding `moq`

## Hosts

- linux - verifying `rattle-root` and `snek prove` sandbox wiring requires x86-64 Linux
- x86_64
