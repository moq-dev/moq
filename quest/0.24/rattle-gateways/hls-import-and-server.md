# [M] Rewrite moq-hls import scheduler and HTTP route policy core in native Rattle

## Goal

Move the remaining hand-written Rust protocol logic in `rs/moq-hls/src/{import,server}/` - HLS-to-MoQ playlist parser and polling/LL-HLS part fetch scheduling, variant selection, discontinuity/keyframe alignment, and HTTP route/cache-header/path-dispatch policy - into a proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_hls_import`), emit via `snek`/`mir2rs`, keep `m3u8-rs` strictly as the dev/fuzz differential oracle (`src/import/playlist/test.rs`), and leave only a thin HTTP transport shell until [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md).

Non-goals: rewriting HLS export/playlist generation here (owned by [hls-playlist-and-export.md](/quest/0.24/rattle-gateways/hls-playlist-and-export.md)); replacing `axum`/`reqwest` HTTP sockets here; changing public `rs/moq-hls` APIs or HTTP routes.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ move HLS import parsing/scheduling and HTTP route/header decisions into native Rattle in parallel with export so `rs/moq-hls` shrinks to a thin HTTP I/O shell while preserving `m3u8-rs` as the differential test oracle (rejected: leaving HLS import/server logic in Rust).

### Steps

1. **Build and prove `rattle/moq_hls_import`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for M3U8 import parsing (sharing the RFC 8216 parser with `rattle/moq_hls_export` or a tiny `rattle/m3u8` crate), variant/rendition discovery, bounded segment/part fetch scheduling, discontinuity handling, and HTTP route/ETag/Cache-Control/CORS/status policy decisions.
   - Prove bounded in-flight fetch queues, bounded playlist/URL lengths, and non-panicking parser behavior on hostile playlists in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/moq-hls/src/{import,server}/` over:**
   - Route import and server decision logic through `rattle/moq_hls_import` via `rs/moq-hls/build.rs`, delete superseded Rust modules, and keep the `m3u8-rs` dev/fuzz differential tests in `src/import/playlist/test.rs` passing against the new Rattle parser.
   - Update `rs/moq-hls/README.md` with proven-vs-tested trust boundaries.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-hls`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle HLS import parser/scheduler and 64-bit MIR proofs

## Related

- [Rewrite moq-hls M3U8 playlist engine and LL-HLS export core in native Rattle](/quest/0.24/rattle-gateways/hls-playlist-and-export.md) - sibling `moq-hls` export/playlist migration
- [Replace axum, reqwest, object_store, and serde_json in moq-auth, moq-hls, moq-archive, and moq-webrtc with native Rattle I/O](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md) - retires `axum`/`reqwest` once native Rattle HTTP lands

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
