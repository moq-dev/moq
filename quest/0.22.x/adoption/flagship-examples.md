# [M] Upgrade and add runnable flagship Rust and TypeScript examples

## Goal

Ensure every flagship Rust crate and TypeScript package has concise, CI-checked, runnable standalone examples that demonstrate real end-to-end behavior (without touching the 17 internal `examples/fuzz-seeds.rs` targets or adding native SDK examples yet).

Non-goals: relocating `examples/fuzz-seeds.rs` (wired into `sh/rs/fuzz.sh` and `sh/rs/select.test.py`), upgrading `rs/hang/examples/video.rs` or adding `js/json/examples/` (owned exclusively by [canonical-examples](/quest/0.22.x/cold-start-docs/canonical-examples.md)), or adding Swift, Kotlin, C++, and C standalone examples (deferred to [native-sdk-examples](/quest/0.24/native-sdk-examples.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ fix `moq-relay/examples/embed.rs` and add minimal standalone examples for flagship Rust and JS packages while leaving `fuzz-seeds.rs` untouched and deferring Swift/Kotlin/C++/C examples to `0.24` (rejected: relocating 17 `fuzz-seeds.rs` files; fixing only existing examples; dropping example work).

Updated 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation): ✅ move `rs/hang/examples/video.rs` (decodable H.264/Opus frames) and `js/json/examples/` exclusively into [canonical-examples](/quest/0.22.x/cold-start-docs/canonical-examples.md) so the two example quests touch disjoint files (rejected: duplicating `video.rs` and `js/json/examples/` across both quests).

Steps:

1. **Fix existing weak Rust example**:
   - `rs/moq-relay/examples/embed.rs`: log the actual bound QUIC and HTTP addresses and `/hello` URL after binding `127.0.0.1:0` so a user running `cargo run -p moq-relay --example embed` immediately knows where to connect.
2. **Add missing flagship Rust crate examples** (concise, self-contained, compiled by `cargo test --examples` / `just ci`):
   - `rs/moq-watch/examples/` (subscribe and decode frames from a broadcast, runnable under default features or gated cleanly).
   - `rs/moq-hls/examples/` (embed `moq-hls` HTTP server serving a broadcast as HLS/LL-HLS).
   - `rs/moq-webrtc/examples/` (embed WHIP/WHEP gateway bridging a broadcast).
3. **Add missing flagship TypeScript package examples** (type-checked in each package's `check` script via `examples/tsconfig.json`, mirroring `js/net/examples/` and `js/auth/examples/`):
   - `js/watch/examples/` (headless `Watch.Player` + `<moq-watch>` minimal HTML/TS).
   - `js/publish/examples/` (camera/canvas simulcast `Publish.Broadcast` + `<moq-publish>`).
   - `js/room/examples/` (token mint + `Local` + `Room` multi-participant room).
4. **Wire documentation**:
   - Link every new example (using absolute GitHub URLs in published package READMEs) from its crate/package `README.md` and `doc/setup/examples.md`.
   - Verify with `just ci` and `just js check`.

Public API: none. Wire: none.

## Related

- [canonical-examples](/quest/0.22.x/cold-start-docs/canonical-examples.md) - owns `rs/hang/examples/video.rs` and `js/json/examples/`
- [native-sdk-examples](/quest/0.24/native-sdk-examples.md) - deferred standalone examples for Swift, Kotlin, C++, and C
- [incumbent-migration-guides](/quest/0.22.x/adoption/incumbent-migration-guides.md) - links runnable examples from migration guides
