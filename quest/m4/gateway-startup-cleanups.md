# [XS] Cut redundant catalog and playlist round trips in moq-rtmp and moq-hls

## Goal

`moq-rtmp` `Play::accept` resolves the broadcast catalog once instead of opening a second catalog subscription for `FlvExport`, and `moq-hls` `Import::step` fetches variant playlists and segments concurrently instead of sequentially in a `for` loop.

Non-goals: changing RTMP egress `--delay` defaults, HLS `ANCHOR_SEGMENTS`, LL-HLS export (`/quest/m4/ll-hls-spike.md`), or public gateway APIs.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ include low-risk gateway startup cleanups alongside RTT and transport latency work (rejected: round trips only; revisiting RTMP/SRT/HLS steady-state delay defaults; drop).

Two small startup fixes:
1. **`rs/moq-rtmp/src/server.rs:783-860` (`Play::accept`)**: Currently subscribes to the catalog to check codec capabilities, drops it, and then creates a fresh subscription inside `FlvExport`. Reuse the resolved catalog consumer / state so RTMP play startup avoids a redundant catalog subscription pass.
2. **`rs/moq-hls/src/import.rs:1043-1087` (`Import::step`)**: Currently iterates through video variants and audio sequentially in a `for` loop, fetching playlists and segments one by one while holding the catalog reservation. Fetch variants concurrently (bounded concurrency, preserving deterministic ordering of catalog updates) so multi-rendition HLS ingest startup scales with the slowest variant rather than the sum of all variants.

Public API: none. Wire: none.

## Related

- [Spike on-demand Low-Latency HLS export](/quest/m4/ll-hls-spike.md) - covers LL-HLS egress latency
