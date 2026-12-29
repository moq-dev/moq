# [S] Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records

## Goal

Bump the synchronized `snek` toolchain pin in `snek.toml`, `flake.nix`/`flake.lock`, and `.github/actions/snek/` from `snek-v0.2.0` to published `snek-v0.3.0` (updating `kixel-ai/rattle2` URLs to `kixel-ai/snek`, `[rattle]` commit/host bundles, any `snek-v0.3.0` manifest or `mir2rs` updates, and `js/net`'s `snek js` integration to `mir2llvm` `wasm32` if `cutover-js.md` landed on `snek js`), refresh every committed `rattle/*/mir/{sources,rpkg}.sha256` record via `snek prove --write` (uploading any changed MIR objects via `snek upload`), and pass `just rattle`, `just rattle-rust`, `snek rs verify-package` (for any materialized Rust crates), `.github/actions/snek` smoke checks, JS/interop checks if `js/net` uses `snek js`, and `just ci`.

Non-goals: public API or wire changes; bumping `snek` ahead of the published `snek-v0.3.0` release; hand-editing `mir/*.sha256` hashes or relaxing `sh/rattle.sh` stale-source checks; cutting `js/net` over from the legacy TS engine (`cutover-js.md`) or graduating new Rattle crates.

## Plan

Imported 2026-12-29 from [#14986](https://github.com/moq-dev/moq/issues/14986).

Decided 2026-12-29 (triage, `/quest-import` of [#14986](https://github.com/moq-dev/moq/issues/14986)): ✅ plan `[S]` in `0.23.x` tracking the synchronized `snek-v0.3.0` toolchain pin bump and one-time `rattle/*/mir/{sources,rpkg}.sha256` refresh once `snek-v0.3.0` publishes, keeping `0.23` lean and avoiding mid-cycle Rattle/`cutover-js` churn (rejected: inline Fix now, blocked until `snek-v0.3.0` cuts; placing in `0.22.0`, risks mid-`0.23` churn and pulling `mir2wasmgc` removal ahead of `cutover-js`; placing in `parked/`, over-gates an imminent internal-org release; dropping `#14986`, leaves committed `mir/` records untracked).

### Implementation steps

1. **Bump synchronized `snek` pin sites on `origin/main`:**
   - `snek.toml:1-27`: update `[upstream.snek]` `url` (`https://github.com/kixel-ai/rattle2` -> `https://github.com/kixel-ai/snek`) and `pins` (`snek-v0.2.0` -> `snek-v0.3.0` + release commit), update `[rattle]` `commit` and `[rattle.hosts.*]` compiler/stdlib hashes (adding `[rattle.hosts.aarch64-darwin]` if `snek-v0.3.0` ships native Apple Silicon macOS proving), and update the stale comment at `snek.toml:19-20` ("Every crate's mir/sources.sha256 attests all of them...") which no longer holds after [kixel-ai/snek#717](https://github.com/kixel-ai/snek/pull/717) decoupled `[rattle.hosts.*]` and unused `rattle/interpret` inputs from `mir/sources.sha256`.
   - `flake.nix:51-54,65,471` and `flake.lock:175-198` (enforced against `snek.toml` by `sh/rattle.sh:11-17,31-45`): point the flake input URL at `github:kixel-ai/snek/snek-v0.3.0` and refresh `flake.lock`. Keep the input name `rattle2` unless renaming consistently across `flake.nix:54,65,471`, `sh/rattle.sh:13,15`, `sh/dispatch.d/rattle.sh:12`, `sh/dispatch.d/nix.sh:8`, `sh/dispatch-query.test.py:1107-1122`, `rattle/README.md:61`, and `snek.toml:9` (`quest.toml:320-347` invokes `[tests.rattle]` through `sh/dispatch.d/rattle.sh:12`).
   - `.github/actions/snek/install.sh:21-31` and `.github/actions/snek/SHA256SUMS:1-4`: update the release download URL at `install.sh:27` (`kixel-ai/rattle2` -> `kixel-ai/snek`) and verify checksums for all four `snek-v0.3.0` platform tarballs (`snek-aarch64-darwin.tar.gz`, `snek-aarch64-linux.tar.gz`, `snek-x86_64-linux.tar.gz`, `snek-x86_64-windows.tar.gz`), consumed by `.github/workflows/action-smoke.yml:42`, `.github/workflows/platform.yml:83,167`, `.github/workflows/release-binary.yml:55,212`, and `.oss-scanner/Dockerfile:24`.
   - Audit `snek-v0.3.0` release notes for manifest or `mir2rs` updates (including merged `[rattle].commit` updates in [kixel-ai/snek#586](https://github.com/kixel-ai/snek/pull/586) and `mir2rs` 32-bit/AVX2 updates in [kixel-ai/snek#675](https://github.com/kixel-ai/snek/pull/675), plus [kixel-ai/snek#702](https://github.com/kixel-ai/snek/pull/702) strict `snek.toml` parsing or [kixel-ai/snek#705](https://github.com/kixel-ai/snek/pull/705) `rpkg` schema v2 if included in `snek-v0.3.0`).
   - If `[rattle.hosts.aarch64-darwin]` joins proving hosts, update `rattle/README.md` / `sh/rattle.sh` comments and account for macOS CI: `sh/rattle.sh:36-45` runs `snek prove --check` whenever `snek toolchain --can-prove` succeeds, which turns `just rattle` in `.github/workflows/action-smoke.yml:34,44` (15-minute timeout) and `.github/workflows/platform.yml:197-199` from fetch-only into downloading ~450 MB and proving every crate. Time a macOS proof run (e.g. via `platform.yml` dispatch or a Mac host) and either raise the `action-smoke.yml` timeout or keep those jobs fetch-only if proving exceeds budget.
2. **Handle `mir2wasmgc` removal (`kixel-ai/snek#592`) for `snek js` consumers and future quests:**
   - [kixel-ai/snek#592](https://github.com/kixel-ai/snek/pull/592) removed `mir2wasmgc` and switched `snek js` to `mir2llvm` `wasm32`. Because this quest runs in `0.23.x` after [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md):
     - If `cutover-js.md` landed on `snek js` (`mir2wasmgc`), update `js/net`'s generation, loader, `dist/` packaging, and runtime/trust-boundary docs (`js/net/README.md`, `doc/lib/js/net.md`) to `snek-v0.3.0`'s `mir2llvm` `wasm32` output (preserving `@moq/net`'s public TypeScript API without raising the runtime floor), and refresh its `[js]` crate `mir/` records in step 3.
     - If `cutover-js.md` landed on the contingency thin TS client (no `snek js` dependency), no `js/net` code change is needed.
   - Update `quest/0.24/moq-auth-rattle/js-cutover.md` and `quest/0.24/moq-auth-rattle/README.md` to replace stale `mir2wasmgc` / `snek-v0.2.0` output and `## Waiting` assumptions with `snek-v0.3.0`'s `mir2llvm` `wasm32` backend so `0.24` does not plan against a removed backend.
3. **Refresh committed `mir/` records and upload changed MIR:**
   - Issue `#14986` references `just mir --upload`, which does not exist in `justfile:149-156` (`justfile` defines `just rattle` and `just rattle-rust`). Run `snek prove --write` and `snek upload` (using `SNEK_R2_*` credentials from `bws`) directly per `rattle/README.md:59-67`. Never hand-edit hashes or relax `sh/rattle.sh` stale-source checks.
   - Refresh every crate with committed `rattle/*/mir/{sources,rpkg}.sha256` records (every crate with `[rs]`, `[c]`, or `[js]` in `snek.toml`; currently 8 `[rs]` crates: `bridge_cases`, `cache_cases`, `ietf_cases`, `lite07_cases`, `lite08_cases`, `live_cases`, `parity`, and `route_cases`, plus any production `[rs]` or `[js]` Rattle crates added by `0.23`'s [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) and [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)).
   - Because line 3 of `mir/rpkg.sha256` hashes `sources.sha256`, and `kixel-ai/snek` `main` past `snek-v0.2.0` also includes `[rattle].commit` updates (`#586`), `mir2rs` updates (`#675`), and potentially strict `snek.toml` parsing (`#702`) or `rpkg` schema v2 (`#705`), expect both `sources.sha256` and `rpkg.sha256` (and uploaded MIR packages on `https://mir.moq.dev`) to refresh; inspect diffs to confirm only intended `mir/` attestations and `snek-v0.3.0` changes appear.
4. **Verify:**
   - Run `just rattle` (exercises `flake.lock` vs `snek.toml` pin sync, `ported.txt`, `snek fetch`, `snek upload --check` readback against `https://mir.moq.dev`, `snek toolchain`, and `snek prove --check`), `just rattle-rust`, and `snek rs verify-package` for every published Rust crate that materializes Rattle output (e.g. `rs/moq-net` and `rs/moq-wire-*` added by `cutover-rs.md`).
   - If step 2 updated `js/net` on `snek js`, run `just js check`, `just js test`, a `just js release` (`DRY_RUN=true`) tarball smoke test, and `just test interop --all`.
   - Run `just ci`, and verify `.github/actions/snek/install.sh` + `.github/actions/snek/SHA256SUMS` against the published `snek-v0.3.0` release artifacts (running `install.sh` into a temporary directory locally and checking all four `SHA256SUMS` entries against the release's `SHA256SUMS` / `gh attestation verify`; `.github/workflows/action-smoke.yml` runs all four platforms after landing).

Public API: none. Wire: none.

## Waiting

- kixel-ai/snek: publish `snek-v0.3.0` (tracked in `kixel-ai/snek` `quest/m19/release-snek-v0-3-0.md`, carrying [kixel-ai/snek#717](https://github.com/kixel-ai/snek/pull/717)). Check: `gh release view snek-v0.3.0 -R kixel-ai/snek` lists all four platform tarballs and `SHA256SUMS`.

## Closes

- [#14986](https://github.com/moq-dev/moq/issues/14986)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands production Rust Rattle crates whose `mir/` records and `snek rs verify-package` checks refresh with this bump
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - note [kixel-ai/snek#592](https://github.com/kixel-ai/snek/pull/592) replaced `mir2wasmgc` with `mir2llvm` `wasm32`
- [Graduate @moq/auth (js/auth) authorization core to WasmGC via snek js](/quest/0.24/moq-auth-rattle/js-cutover.md) - planned around `mir2wasmgc` / `snek-v0.2.0`; update its backend and `## Waiting` assumptions when bumping past `#592`
- [Graduate moq_msf from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-msf.md) - `0.23.x` Rattle graduation sharing the `snek` pin
- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - `0.23.x` Rattle graduation sharing the `snek` pin
- [Spike: evaluate rattle/moq_json graduation for rs/moq-json](/quest/0.23.x/rattle-moq-json-spike.md) - `0.23.x` Rattle evaluation sharing the `snek` pin

## Hosts

- linux - `snek prove --write`, `snek upload`, and `just rattle` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
