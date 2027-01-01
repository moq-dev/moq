# [M] Rewrite moq-hls M3U8 playlist engine and LL-HLS export core in native Rattle

## Goal

Replace the hand-written Rust HLS/LL-HLS export state machines and playlist generator in `rs/moq-hls/src/export/` (master/media playlist generation, LL-HLS partial-segment & preload-hint windowing, blocking-reload/delta-update decisions, shared catalog/segment history index, and bounded recording queue accounting) with a proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_hls_export`), emitted via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), preserving all HLS/LL-HLS client compatibility and keeping `m3u8-rs` strictly as the independent dev/fuzz differential test oracle (`rs/moq-hls/Cargo.toml` `[dev-dependencies]` / `_fuzz`).

Non-goals: rewriting HLS import or HTTP server routing here (split into parallel [hls-import-and-server.md](/quest/0.24/rattle-gateways/hls-import-and-server.md)); replacing `axum`/`reqwest` HTTP I/O here (handled in [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md)); changing published `rs/moq-hls` public APIs or HLS playlist wire output.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ rewrite `rs/moq-hls` (~53k LOC) in two parallel `[M]` native Rattle quests (export/playlist here, import/server next) so the entire HLS protocol and playlist engine is proven in 64-bit Rattle MIR while keeping `m3u8-rs` as the dev/fuzz differential oracle guarding the new Rattle parser/writer (rejected: leaving `moq-hls` in Rust as a gateway exception).

### Steps

1. **Build and prove `rattle/moq_hls_export`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for M3U8 master/media playlist formatting/parsing (RFC 8216 + LL-HLS tags), bounded sliding-window segment/part ring, blocking-reload (`_HLS_msn`/`_HLS_part`) & delta-update (`_HLS_skip`) resolution, and shared catalog/recording segment index bounds (incorporating `0.23.x/hls-history-and-ts-recording.md` and `0.24/hls-*` bounds).
   - Prove playlist size caps (`hls-master-size`), bounded part/segment queues (`hls-recorder-queue`), and monotonic media sequence numbers in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/moq-hls/src/export/` over:**
   - Add std-only zero-`build-dep` `rs/moq-hls/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route `rs/moq-hls/src/export/` through `rattle/moq_hls_export`, and delete the superseded Rust export/playlist logic.
   - Document proven-vs-tested trust boundaries in `rs/moq-hls/README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-hls`, `rs/moq-hls` fuzzers/benches, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle HLS/LL-HLS state machines and 64-bit MIR proofs

## Related

- [Rewrite moq-hls import scheduler and HTTP route policy core in native Rattle](/quest/0.24/rattle-gateways/hls-import-and-server.md) - sibling `moq-hls` import/server migration that finishes deleting `m3u8-rs`
- [Redesign HLS shared catalog history and decoupled TS recording export](/quest/0.23.x/hls-history-and-ts-recording.md) - `0.23.x` shared catalog history design to preserve in Rattle

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
