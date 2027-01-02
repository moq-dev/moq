# [S] Publish pure-Rattle crates.io packages with cross-crate mir2rs linking and retire Cargo monorepo plumbing

## Goal

Adopt `kixel-ai/snek#945` (publishing pure-Rattle `snek.toml`-only crates to `crates.io` via `mir2rs` without maintaining a checked-in Cargo workspace) and `kixel-ai/snek#960` (cross-crate `mir2rs` dependency linking so published `crates.io` crates import upstream `mir2rs` crates such as `kio`, `kongest`, `kuic`, `kixel-net`, `moq-net`, and `kodecs-*` with shared Rust type identity instead of re-inlining monolithic transitive `mir.rs` blobs), migrate remaining fuzz/test/dev suites onto `snek fuzz` (`kixel-ai/snek#958`) and native Rattle test/bench runners (`kixel-ai/snek#936`), and retire the Rust monorepo plumbing crates (`rs/xtask`, `rs/test-env`, `rs/moq-net-tests`, `rs/moq-interop`, `rs/workspace-hack`, `rs/workspace-features`) while keeping `crates.io` Rust users cleanly supported via `snek release` and a lightweight `crates.io` consumer smoke test.

Non-goals: dropping `crates.io` publication for `moq-*` crates (`snek`/`mir2rs` continues publishing offline-buildable Rust crates); breaking crates.io OIDC trusted publishing (`release-rs.yml` + `environment: publish`).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ keep publishing every `moq-*` library crate to `crates.io` via `snek`/`mir2rs` while retiring the hand-maintained Rust monorepo (`Cargo.toml` workspace, `workspace-hack`, `workspace-features`, `xtask`, `test-env`, `moq-net-tests`, `moq-interop`) once `kixel-ai/snek#936`, `#945`, `#958`, and `#960` land (rejected: keeping a 40-crate Rust Cargo monorepo forever solely to wrap `mir2rs` outputs; dropping `crates.io` publication).

### Steps

1. **Cross-crate `mir2rs` linking & `snek.toml`-only `crates.io` publishing:**
   - Enable `kixel-ai/snek#960` cross-crate `mir2rs` dependency linking across `moq-dev/moq`'s published crates (`kixel-net`, `moq-wire*`, `moq-net`, `moq-auth`, `moq-json`, `moq-msf`, `hang`, `moq-mux`, `moq-archive`, `moq-hls`, `moq-webrtc`, `moq-rtmp`, `moq-rtsp`, `moq-srt`, `moq-watch`, `moq-publish`, `moq-transcode`, `moq-audio`, `moq-video`, `moq-stats`) against upstream `moq-dev/kuic` and `moq-dev/kodecs` `mir2rs` crates, verifying every `.crate` tarball stays well below `crates.io`'s 10 MiB limit and passes `snek rs verify-package` offline with zero duplicate transitive `mir.rs`.
   - Adopt `kixel-ai/snek#945` in `snek release` (`release-rs.yml`, preserving `environment: publish` OIDC) so crates with no hand-written Rust shell publish directly from `rattle/` without checked-in `rs/` boilerplate (retaining only genuinely Rust-facing thin adapters like `moq-tokio` if still needed).
2. **Retire Rust harness & monorepo crates:**
   - Move `rs/moq-net-tests`, `rs/test-env`, `rs/moq-interop`, and `rs/xtask` coverage onto native Rattle test/bench runners (`kixel-ai/snek#936`), `snek fuzz` (`kixel-ai/snek#958`), and a minimal external-consumer `crates.io` Rust smoke harness (`test/interop/clients/rs/`).
   - Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ retire the former `quest/0.24/strict-tests/` epic (2026-12-22 Vango `vango test` rewrite of ~472 Rust tests across `cli`/`media`/`relay`/`tokio`/`uring`) because the committed full zero-Rust Rattle/snek exit extracts `moq-uring` to `moq-dev/kuic` and replaces those Rust suites with native Rattle tests under `kixel-ai/snek#936` here; the deterministic-clock rules were recorded in [test-flakes-16](https://github.com/moq-dev/moq/blob/a990745dedcca0720e552a0f1fd720846c214bfa/quest/0.22.0/test-flakes-16/README.md) (and `kixel-ai/rust2`'s recipe switch no longer waits on a Rust `strict-tests` sweep in `moq-dev/moq`).
   - Delete `rs/workspace-hack`, `rs/workspace-features`, `rs/xtask`, `rs/test-env`, `rs/moq-net-tests`, and `rs/moq-interop` once no remaining Cargo crate requires them, updating `quest.toml`, `sh/dispatch.d/`, and `justfile`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek release plan`, `snek rs verify-package` across every published crate, `just test interop --changed origin/main`, and `just ci`.

Public API: none (published `crates.io` crates remain compatible and offline-buildable). Wire: none.

## Role

- advice - `snek release` / `mir2rs` packaging architecture and Cargo monorepo retirement

## Waiting

- kixel-ai/snek: land pure-Rattle `crates.io` publishing without a Cargo workspace (`#945`), cross-crate `mir2rs` dependency linking (`#960`), native Rattle test/bench runner (`#936`), and `snek fuzz` (`#958`). Check that `#936`, `#945`, `#958`, and `#960` are closed and published in the pinned `snek` release.

## Required

- [Adopt snek release to replace release-plz](/quest/0.23.x/snek-release/README.md) - prerequisite `snek release` adoption
- [Shrink rs/moq-tokio to a thin optional crates.io Rust-Tokio adapter](/quest/0.24/rattle-relay-and-client-cores/moq-tokio-thin-adapter.md) - thin Rust-Tokio adapter kept for external Tokio consumers

## Hosts

- linux - `snek release`, `snek rs verify-package`, and `snek prove --check` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
