# [S] Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records

## Goal

Bump the synchronized `snek` toolchain pin in `snek.toml`, `flake.nix`/`flake.lock`, and `.github/actions/snek/` from `snek-v0.2.0` to published `snek-v0.3.0`, adopting all `snek-v0.3.0` breaking manifest/packaging/MIR/FFI updates (`kixel-ai/snek#592`, `#691` if included, `#702`, `#705`, `#706`, `#707`, `#717`) so [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) targets `snek-v0.3.0`'s `mir2llvm` `wasm32` backend directly instead of building throwaway glue on deleted `mir2wasmgc`. Refresh every committed `rattle/*/mir/{sources,rpkg}.sha256` record via `snek prove --write` (uploading schema-v2 MIR packages via `snek upload`), and pass `just rattle`, `just rattle-rust`, `snek rs verify-package` (for any materialized Rust crates), `.github/actions/snek` smoke checks, and `just ci`.

Non-goals: public API or wire changes; bumping `snek` ahead of the published `snek-v0.3.0` release; hand-editing `mir/*.sha256` hashes or relaxing `sh/rattle.sh` stale-source checks; cutting `js/net` over from the legacy TS engine ([cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)) or graduating new Rattle crates.

## Plan

Imported 2026-12-29 from [#14986](https://github.com/moq-dev/moq/issues/14986).

Updated 2026-12-30 (maintainer, `/quest-plan` 24h repository audit): ✅ promote from `0.23.x` into `0.23` ahead of [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) so `@moq/net` targets `mir2llvm` `wasm32` directly (thin TS edge fallback only if `snek-v0.3.0` slips), and fold all five companion `snek` pin-bump issues ([#14999](https://github.com/moq-dev/moq/issues/14999), [#15000](https://github.com/moq-dev/moq/issues/15000), [#15001](https://github.com/moq-dev/moq/issues/15001), [#15003](https://github.com/moq-dev/moq/issues/15003), [#15016](https://github.com/moq-dev/moq/issues/15016)) into this single bump quest (rejected: keeping `mir2wasmgc` in `cutover-js.md`; tracking six separate `snek` bump quests).

### Implementation steps

1. **Bump synchronized `snek` pin sites and adopt `snek-v0.3.0` manifest/freshness rules:**
   - `snek.toml` and crate `rattle/*/snek.toml`:
     - Rename legacy underscore keys to kebab-case per [kixel-ai/snek#702](https://github.com/kixel-ai/snek/pull/702) (`#15003`): root `crates_dir` -> `crates-dir`, `mir_url` -> `mir-url`, and any crate `avx2_roots` -> `avx2-roots`.
     - Update `[upstream.snek]` `url` (`https://github.com/kixel-ai/rattle2` -> `https://github.com/kixel-ai/snek`) and `pins` (`snek-v0.2.0` -> `snek-v0.3.0` + release commit), update `[rattle]` `commit`, and copy `commit`, `compiler`, `stdlib`, AND the required `manifest` hash into each `[rattle.hosts.*]` table per [kixel-ai/snek#706](https://github.com/kixel-ai/snek/pull/706) (`#15000`) (adding `[rattle.hosts.aarch64-darwin]` if `snek-v0.3.0` ships native Apple Silicon proving). Verify no repo script sets removed `SNEK_RUNNER` (replaced by `--unsafe-rust-runner` / `--runner`). Update the stale `snek.toml` comment per [kixel-ai/snek#717](https://github.com/kixel-ai/snek/pull/717) (`#14986`).
   - Fail-closed MIR freshness per [kixel-ai/snek#691](https://github.com/kixel-ai/snek/pull/691) (`#14999`, verify included in `snek-v0.3.0`):
     - Add `rattle/** -text` after `* text=auto eol=lf` in `.gitattributes`.
     - Update any copied `build.rs` templates (e.g. from [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) if landed) to `snek`'s updated `consumer/build.rs` (verifying `src/generated/manifest.sha256` and `mir/sources.sha256`, finding `snek.exe` on Windows), add `/mir/sources.sha256` to `include` in published crates' `Cargo.toml`, and set `SNEK_ALLOW_MATERIALIZED=1` in release build steps that build after `snek rs materialize`.
   - C/FFI contract handshake check per [kixel-ai/snek#707](https://github.com/kixel-ai/snek/pull/707) (`#15016`): check if any `snek ffi` `[c]` crates/callers exist at bump time; if so, regenerate bindings and migrate C callers to direct `snek_status` returns, `out` pointers, and ABI contract handshakes (removing `{lib}_status_holder`), otherwise verify none exist yet (`moq-ffi` currently uses UniFFI) so `#15016` closes cleanly.
   - `flake.nix:51-54,65,471` and `flake.lock:175-198` (enforced against `snek.toml` by `sh/rattle.sh:11-17,31-45`): point the flake input URL at `github:kixel-ai/snek/snek-v0.3.0` and refresh `flake.lock`. Keep the input name `rattle2` unless renaming consistently across `flake.nix`, `sh/rattle.sh`, `sh/dispatch.d/{rattle,nix}.sh`, `sh/dispatch-query.test.py`, `rattle/README.md`, and `snek.toml`.
   - `.github/actions/snek/install.sh:21-31` and `.github/actions/snek/SHA256SUMS:1-4`: update the release download URL (`kixel-ai/rattle2` -> `kixel-ai/snek`) and verify checksums for all four `snek-v0.3.0` platform tarballs (`snek-aarch64-darwin.tar.gz`, `snek-aarch64-linux.tar.gz`, `snek-x86_64-linux.tar.gz`, `snek-x86_64-windows.tar.gz`).
   - If `[rattle.hosts.aarch64-darwin]` joins proving hosts, time macOS proving in `action-smoke.yml` / `platform.yml` and adjust timeouts or keep fetch-only if proving exceeds budget.
2. **Align `snek js` (`mir2llvm` `wasm32`, `kixel-ai/snek#592`) across quests:**
   - Update `quest/0.24/moq-auth-rattle/js-cutover.md` and `quest/0.24/moq-auth-rattle/README.md` to replace stale `mir2wasmgc` / `snek-v0.2.0` references with `snek-v0.3.0`'s `mir2llvm` `wasm32` backend (note [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) already targets `mir2llvm` `wasm32`). If `cutover-js.md` already landed on the thin TS contingency, leave its `snek js` swap to its filed follow-up issue.
3. **Regenerate schema-v2 MIR and upload (`kixel-ai/snek#705` `#15001` + `#717` `#14986`):**
   - Run `snek prove --write` and `snek upload` (using `SNEK_R2_*` credentials from `bws`) directly per `rattle/README.md:59-67` (note `just mir --upload` mentioned in upstream issues does not exist in `justfile`; `justfile` exposes `just rattle` and `just rattle-rust`). Never hand-edit hashes or relax `sh/rattle.sh` stale-source checks.
   - Refresh every crate with committed `rattle/*/mir/{sources,rpkg}.sha256` records (currently 8 `[rs]` harnesses plus any production `[rs]`/`[js]` crates added by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)) so every uploaded `.rpkg.zst` uses `SCHEMA_VERSION = 2` (`#15001`) and `#717` source hashing (`#14986`).
4. **Verify:**
   - Run `just rattle`, `just rattle-rust`, `snek status`, and `snek rs verify-package` for every materialized Rust crate, `just ci`, and test `.github/actions/snek/install.sh` + `SHA256SUMS` into a temporary directory against the published `snek-v0.3.0` release.

Public API: none. Wire: none.

## Waiting

- kixel-ai/snek: publish `snek-v0.3.0` (tracked in `kixel-ai/snek` `quest/m19/release-snek-v0-3-0.md`, carrying `#592`, `#702`, `#705`, `#706`, `#707`, `#717`, and `#691` if included). Check: `gh release view snek-v0.3.0 -R kixel-ai/snek` lists all four platform tarballs and `SHA256SUMS`.

## Closes

- [#14986](https://github.com/moq-dev/moq/issues/14986)
- [#14999](https://github.com/moq-dev/moq/issues/14999)
- [#15000](https://github.com/moq-dev/moq/issues/15000)
- [#15001](https://github.com/moq-dev/moq/issues/15001)
- [#15003](https://github.com/moq-dev/moq/issues/15003)
- [#15016](https://github.com/moq-dev/moq/issues/15016)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands production Rust Rattle crates whose `build.rs`, `Cargo.toml` `include`, `mir/` records, and `snek rs verify-package` checks align with this bump
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - consumes `snek-v0.3.0`'s `mir2llvm` `wasm32` backend once this bump lands
- [Graduate @moq/auth (js/auth) authorization core to WasmGC via snek js](/quest/0.24/moq-auth-rattle/js-cutover.md) - update its stale `mir2wasmgc` / `snek-v0.2.0` references to `mir2llvm` `wasm32` in step 2
- [Graduate moq_msf from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-msf.md) - `0.23.x` Rattle graduation sharing the `snek` pin
- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - `0.23.x` Rattle graduation sharing the `snek` pin
- [Spike: evaluate rattle/moq_json graduation for rs/moq-json](/quest/0.23.x/rattle-moq-json-spike.md) - `0.23.x` Rattle evaluation sharing the `snek` pin

## Hosts

- linux - `snek prove --write`, `snek upload`, and `just rattle` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
