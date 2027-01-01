# [M] Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records

## Goal

Bump the synchronized `snek` pin in `snek.toml`, `flake.nix`/`flake.lock`, and `.github/actions/snek/` (adding Windows `.zip` handling) from `snek-v0.2.0` to published `snek-v0.3.0` (`d365086ff`), adopt its kebab-case manifest (deleting redundant `crates_dir`), fail-closed `rattle/** -text` + `build.rs` freshness (`snek#691`), and `[rattle]` host `manifest` pins (or inherited bundled pins), and refresh/upload all 9 committed `rattle/*/mir/{sources,rpkg}.sha256` records directly from `rpkg` v1 to v3 (`#[non_exhaustive]` preserved). Pass `just rattle`, `just rattle-rust`, `snek status`, `snek rs verify-package` (for any materialized Rust crates), `.github/actions/snek` smoke checks, and `just ci`.

Non-goals: public API or wire changes; hand-editing `mir/*.sha256` hashes or relaxing `sh/rattle.sh` stale-source checks; cutting `js/net` over from the legacy TS engine ([cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)) or graduating new Rattle crates.

## Plan

Imported 2026-12-29 from [#14986](https://github.com/moq-dev/moq/issues/14986).

Updated 2026-12-30 (maintainer, `/quest-plan` 24h repository audit): ✅ promote from `0.23.x` into `0.23` ahead of [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) so `@moq/net` targets `mir2llvm` `wasm32` directly (thin TS edge fallback only if `snek-v0.3.0` slips), and fold all five companion `snek` pin-bump issues ([#14999](https://github.com/moq-dev/moq/issues/14999), [#15000](https://github.com/moq-dev/moq/issues/15000), [#15001](https://github.com/moq-dev/moq/issues/15001), [#15003](https://github.com/moq-dev/moq/issues/15003), [#15016](https://github.com/moq-dev/moq/issues/15016)) into this single bump quest (rejected: keeping `mir2wasmgc` in `cutover-js.md`; tracking six separate `snek` bump quests).

Updated 2026-12-31 (`/quest-import`): `kixel-ai/snek` published `snek-v0.3.0` at `d365086ff6a24bdb2ec04ad92686643d0d7663aa` carrying `#592`, `#685`, `#691`, `#702`, `#705`, `#706`, `#707`, `#717`, `#752`, `#781`, `#799`/`#783`, and `#805`. Cleared the satisfied `## Waiting` gate, upgraded size `[S]` -> `[M]`, dropped already-closed `#15016` from `## Closes`, and folded [#15116](https://github.com/moq-dev/moq/issues/15116) (`snek-v0.3.0` `rpkg` v1 -> v3 consolidated migration) and [#15117](https://github.com/moq-dev/moq/issues/15117) (delete `crates_dir = "rattle"` instead of renaming to `crates-dir`) into this quest.

### Implementation steps

1. **Bump synchronized `snek` pin sites and adopt `snek-v0.3.0` manifest/freshness rules:**
   - Root `snek.toml` and crate `rattle/*/snek.toml`:
     - Adopt kebab-case manifest keys per [kixel-ai/snek#702](https://github.com/kixel-ai/snek/pull/702) (`#15003`): rename `mir_url` -> `mir-url`, and **delete `crates_dir = "rattle"`** from `snek.toml:2` instead of renaming it to `crates-dir` (`#15117`). `crates-dir` is already optional with default `"rattle"` in `snek-v0.3.0` (`snek-manifest/src/lib.rs:66-68,107-109`), and [kixel-ai/snek#825](https://github.com/kixel-ai/snek/pull/825) removes `crates-dir` in favor of default `crates = ["rattle/*"]`; zero `.rt`/`snek.toml` files exist outside `rattle/*`, no `skipped` key is set, and no repo script reads `crates_dir`.
     - Update `[upstream.snek]` `url` (`https://github.com/kixel-ai/rattle2` -> `https://github.com/kixel-ai/snek`) and `pins` (`"snek-v0.2.0"` -> `"snek-v0.3.0" = "d365086ff6a24bdb2ec04ad92686643d0d7663aa"`), and update the stale `snek.toml` comment per [kixel-ai/snek#717](https://github.com/kixel-ai/snek/pull/717) (`#14986`).
     - Either omit the `[rattle]` table to inherit `snek-v0.3.0`'s bundled pins, or pin `[rattle]` to `commit = "02de178b9799f273b1f11f84d6f565fd8d326263"` and copy `compiler`, `stdlib`, and the required `manifest` hash into `[rattle.hosts.{x86_64-linux,aarch64-linux,aarch64-darwin}]` from `snek-v0.3.0` per [kixel-ai/snek#706](https://github.com/kixel-ai/snek/pull/706) (`#15000`).
     - Verified no-ops: zero `[foreign]`, `*.axioms` (`kixel-ai/snek#752`), `avx2_roots`, `skipped`, or `SNEK_RUNNER` references exist in `snek.toml`, `rattle/`, `sh/`, or `.github/`, and no `snek ffi` `[c]` crates/callers exist (`moq-ffi` uses UniFFI; `#15016` already closed).
   - Fail-closed MIR freshness per [kixel-ai/snek#691](https://github.com/kixel-ai/snek/pull/691) (`#14999`):
     - Add `rattle/** -text` after `* text=auto eol=lf` in `.gitattributes`.
     - Update all 9 harness `rattle/*/build.rs` files (`bridge_cases`, `cache_cases`, `ietf_cases`, `lite07_cases`, `lite08_cases`, `live_cases`, `moq_host`, `parity`, `route_cases`), plus any production crate `build.rs` added by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) if landed, to match `snek-v0.3.0:snek/tests/consumer/build.rs` (verifying `src/generated/manifest.sha256` and `mir/sources.sha256`, finding `snek.exe` on Windows, and failing closed on stale `src/generated`). For any published materialized crate, include `/mir/sources.sha256` in `Cargo.toml`'s `include` and set `SNEK_ALLOW_MATERIALIZED=1` in release build steps that build after `snek rs materialize`.
   - `flake.nix:51-54,65,471` and `flake.lock:175-200` (enforced against `snek.toml` by `sh/rattle.sh:11-17`): point the flake input URL at `github:kixel-ai/snek/snek-v0.3.0` and refresh `flake.lock`. Keep the input name `rattle2` unless renaming consistently across `flake.nix`, `sh/rattle.sh:11-17`, `sh/dispatch.d/{rattle,nix}.sh`, `sh/dispatch-query.test.py:1335-1352`, `rattle/README.md`, and `snek.toml`.
   - `.github/actions/snek/install.sh:21-31` and `.github/actions/snek/SHA256SUMS:1-4`:
     - Update the release download URL from `kixel-ai/rattle2` to `kixel-ai/snek`.
     - Handle `.zip` on Windows (`snek-x86_64-windows.zip`, not `.tar.gz`) in `.github/actions/snek/install.sh:26-30` while keeping `.tar.gz` extraction for Linux and macOS.
     - Update `.github/actions/snek/SHA256SUMS` with all four `snek-v0.3.0` archive checksums (`snek-x86_64-linux.tar.gz`, `snek-aarch64-linux.tar.gz`, `snek-aarch64-darwin.tar.gz`, `snek-x86_64-windows.zip`).
   - Because `snek-v0.3.0` ships native `aarch64-darwin` proving, time macOS proving in `.github/workflows/action-smoke.yml` / `.github/workflows/platform.yml`; adjust timeouts or keep macOS fetch-only if proving exceeds budget, and if `aarch64-darwin` joins proving hosts update `rattle/README.md:60-61` and `sh/rattle.sh:2-4` (which currently state only Linux proves).
   - Update remaining stale `WasmGC` references in `rattle/AGENTS.md:1`, `VISION.md:20`, and `quest/0.23.x/rattle-playout-spike.md:5,41-46` to `wasm32` alongside the pin bump (`quest/0.24/moq-auth-rattle/{js-cutover.md,README.md}` and [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) already target `snek-v0.3.0`'s `mir2llvm` `wasm32` backend).
2. **Regenerate and upload all 9 harnesses directly from `rpkg` v1 to v3 (`kixel-ai/snek#705`, `#717`, `#799`/`#783`):**
   - Run `snek prove --write` and `snek upload` (using `SNEK_R2_*` credentials from `bws`) directly per `rattle/README.md:59-67` (note `just mir --upload` mentioned in older upstream issues does not exist in `justfile`; `justfile` exposes `just rattle` and `just rattle-rust`). Never hand-edit hashes or relax `sh/rattle.sh` stale-source checks.
   - Refresh all 9 harnesses with committed `rattle/*/mir/{sources,rpkg}.sha256` records (`bridge_cases`, `cache_cases`, `ietf_cases`, `lite07_cases`, `lite08_cases`, `live_cases`, `moq_host`, `parity`, `route_cases`, plus any production `[rs]`/`[js]` crates added by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) if landed) in one pass so every uploaded `.rpkg.zst` moves directly from `rpkg` v1 to v3 (`#[non_exhaustive]` preserved per `kixel-ai/snek#799`) with `#717` source hashing (`#14986`).
   - Coordination note: concurrent PRs `#15091` and `#15092` also touch `rattle/*/mir/*`; whichever lands later re-proves and uploads its touched harnesses.
3. **Verify:**
   - Run `just rattle`, `just rattle-rust`, `snek status`, `snek prove --check`, `snek upload --check`, `snek rs verify-package` (for any materialized Rust crates), `just ci`, and test `.github/actions/snek/install.sh` + `SHA256SUMS` into a temporary directory against the published `snek-v0.3.0` release.
   - Dispatch `.github/workflows/action-smoke.yml` on the branch and require its `windows-latest` (exercising the new `.zip` branch in `install.sh`) and `macos-latest` `snek` jobs to pass before landing.

Public API: none. Wire: none.

## Closes

- [#14986](https://github.com/moq-dev/moq/issues/14986)
- [#14999](https://github.com/moq-dev/moq/issues/14999)
- [#15000](https://github.com/moq-dev/moq/issues/15000)
- [#15001](https://github.com/moq-dev/moq/issues/15001)
- [#15003](https://github.com/moq-dev/moq/issues/15003)
- [#15116](https://github.com/moq-dev/moq/issues/15116)
- [#15117](https://github.com/moq-dev/moq/issues/15117)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands production Rust Rattle crates whose `build.rs`, `Cargo.toml` `include`, `mir/` records, and `snek rs verify-package` checks align with this bump
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - consumes `snek-v0.3.0`'s `mir2llvm` `wasm32` backend once this bump lands
- [Graduate @moq/auth (js/auth) authorization core to wasm32 via snek js](/quest/0.24/moq-auth-rattle/js-cutover.md) - consumes `snek-v0.3.0`'s `mir2llvm` `wasm32` backend
- [Graduate moq_msf from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-msf.md) - `0.23.x` Rattle graduation sharing the `snek` pin
- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - `0.23.x` Rattle graduation sharing the `snek` pin
- [Spike: evaluate rattle/moq_json graduation for rs/moq-json](/quest/0.23.x/rattle-moq-json-spike.md) - `0.23.x` Rattle evaluation sharing the `snek` pin

## Hosts

- linux - `snek prove --write`, `snek upload`, and `just rattle` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
