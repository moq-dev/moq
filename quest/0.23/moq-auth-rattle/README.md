# Graduate moq_auth from rattle2 as native Rattle

## Goal

`rs/moq-auth` and `js/auth` (`@moq/auth`) make every authorization decision from one proven native Rattle source (`rattle/moq_auth` plus its `moq`-owned foundation crates `rattle/kio`, `rattle/paths`, and `rattle/kixel_net`), with crypto (`rind`/`rind-jsonwebtoken`, WebCrypto/`jose`), HTTP (`reqwest`/`axum`), and JSON (`serde_json`/Zod) still hand-written and published `crates.io` and npm packages needing no Rattle tooling.

Non-goals: graduating `js/net`, `moq-net`, `moq-mux`, or `kuic` in `0.23`, changing wire/JWT formats beyond already-planned `0.23` auth quests, or retiring `kixel-ai/rattle2`'s shadow port in this repository (handled by `kixel-ai/rattle2`'s `quest/m14/retire-moq-auth.md` once [#13783](https://github.com/moq-dev/moq/issues/13783) closes).

## Plan

This `[XL]` epic commits `0.23` to graduating `auth` only from `kixel-ai/rattle2` (retiring `rust2-wasm`), accepting the 107.8 kB gzipped JS auth bundle unconditionally and allowing public Rust API changes in `0.23` where the generated core prefers them.

Decided 2026-12-26 (maintainer):
- ✅ Move the two non-breaking setup quests (`toolchain-and-ci.md` and `foundation-crates.md`, both `Public API: none. Wire: none.`) into [Prepare standalone snek toolchain and Rattle foundation crates](/quest/0.22.x/moq-auth-rattle/README.md) so `0.22.x` can execute them as soon as upstream `rattle2`/`kodecs` waits clear, keeping the `0.23`-breaking cutovers here (rejected: parking all four quests behind `phase = "breaking"`).

Remaining `0.23` breaking cutovers (after [Prepare standalone snek toolchain and Rattle foundation crates](/quest/0.22.x/moq-auth-rattle/README.md)):

1. Move `moq_auth` into `rattle/moq_auth`, cut `rs/moq-auth` over via a std-only zero-`build-dep` `build.rs`, and wire publish-time `.rs` materialization (`snek rs materialize`) into `crates.io` releases.
2. Cut `js/auth` (`@moq/auth`) over via `rattle2`'s WasmGC web backend (`kixel-ai/rattle2#484` landed `quest/m14/web-cores.md` on `rattle2` `main`, replacing retired `snek js` / `mir2js` removed in `b5e988b06`; `js-cutover.md` remains held on a `Maintainer:` re-plan for WasmGC) with self-contained npm packaging, closing [#13783](https://github.com/moq-dev/moq/issues/13783).

Every graduated package documents the explicit trust boundary: Rattle proves the MIR (64-bit `core`/`alloc`), while `mir2rs`, the selected `rattle2` web backend (WasmGC via `web-cores`; `mir2js` was removed in `b5e988b06`), `rustc`, JS/Wasm runtimes, and downstream tests are tested only.

## Related

- [Prepare standalone snek toolchain and Rattle foundation crates](/quest/0.22.x/moq-auth-rattle/README.md) - non-breaking `0.22.x` prerequisites (`toolchain-and-ci.md` and `foundation-crates.md`)
- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - parent tracking issue (closed by the final quest in this epic)
- [Retire rust2-wasm and commit 0.23 rattle2 graduation to auth](https://github.com/moq-dev/moq/issues/13782) - `0.23` `rattle2` cutover scope decision
- [Graduate kodecs-h265 and rbsp from rattle2 as native Rattle](https://github.com/moq-dev/kodecs/issues/539) - parallel `kodecs` graduation track (`moq-dev/kodecs#642`) exercising standalone `snek` + `crates.io` materialization
- [GrantSchema in @moq/auth accepts already-expired grants](https://github.com/moq-dev/moq/issues/13835) - verified Rust/JS divergence on grant expiry validation
