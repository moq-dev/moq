# Graduate moq_auth from rattle2 as native Rattle

## Goal

`rs/moq-auth` and `js/auth` (`@moq/auth`) make every authorization decision from one proven native Rattle source (`rattle/moq_auth` plus its `moq`-owned foundation crates `rattle/kio`, `rattle/paths`, and `rattle/kixel_net`), with crypto (`rind`/`rind-jsonwebtoken`, WebCrypto/`jose`), HTTP (`reqwest`/`axum`), and JSON (`serde_json`/Zod) still hand-written and published `crates.io` and npm packages needing no Rattle tooling.

Non-goals: graduating `js/net`, `moq-net`, `moq-mux`, or `kuic` here, changing wire/JWT formats beyond already-planned `0.24` auth quests, or retiring `kixel-ai/rattle2`'s shadow port in this repository (handled by `kixel-ai/rattle2`'s `quest/m14/retire-moq-auth.md` once [#13783](https://github.com/moq-dev/moq/issues/13783) closes).

## Plan

This `[XL]` epic graduates `auth` from `kixel-ai/rattle2` (retiring `rust2-wasm`), cutting `@moq/auth` over to `snek-v0.3.0`'s `snek js` (`mir2llvm` `wasm32` backend, standard WebAssembly loaded via ESM top-level `await load()`, replacing the deleted `mir2wasmgc` backend per `kixel-ai/snek#592`) and allowing public Rust API changes in `0.24` where the generated core prefers them.

Decided 2026-12-26 (maintainer):

- ✅ Move the two non-breaking setup quests (`toolchain-and-ci.md` and `foundation-crates.md`, both `Public API: none. Wire: none.`) into an earlier epic so `0.22.x` can execute them as soon as upstream `rattle2`/`kodecs` waits clear, keeping the `0.23`-breaking cutovers here (rejected: parking all four quests behind `phase = "breaking"`).

Remaining breaking cutovers, now that `snek` and `rattle/{kio,paths,kixel_net}` are in `moq`:

1. Move `moq_auth` into `rattle/moq_auth`, cut `rs/moq-auth` over via a std-only zero-`build-dep` `build.rs`, and wire publish-time `.rs` materialization (`snek rs materialize`) into `crates.io` releases.
2. Cut `js/auth` (`@moq/auth`) over via `snek-v0.3.0`'s `snek js` (`mir2llvm` `wasm32`, standard WebAssembly loaded via ESM top-level `await load()`) with self-contained npm packaging, closing [#13783](https://github.com/moq-dev/moq/issues/13783).

Every graduated package documents the explicit trust boundary: Rattle proves the MIR (64-bit `core`/`alloc`), while `mir2rs`, `snek js` (`mir2llvm` `wasm32`), `rustc`, JS/Wasm runtimes, and downstream tests are tested only.

Note 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): keeping `reqwest`/`axum`/`serde_json`/`jsonwebtoken` hand-written here is **Stage 1 only** so this graduation lands cleanly without waiting on upstream Rattle HTTP/JSON/rind-c tooling; replacing those remaining Rust HTTP/JSON/JWT shells in `moq-auth` with native Rattle (`kixel-ai/snek#952`, `#953`, `#957`) is tracked in [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md).

## Related

- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - parent tracking issue (closed by the final quest in this epic)
- [Retire rust2-wasm and commit 0.23 rattle2 graduation to auth](https://github.com/moq-dev/moq/issues/13782) - `0.23` `rattle2` cutover scope decision
- [Graduate kodecs-h265 and rbsp from rattle2 as native Rattle](https://github.com/moq-dev/kodecs/issues/539) - parallel `kodecs` graduation track (`moq-dev/kodecs#642`) exercising standalone `snek` + `crates.io` materialization
- [GrantSchema in @moq/auth accepts already-expired grants](https://github.com/moq-dev/moq/issues/13835) - verified Rust/JS divergence on grant expiry validation
