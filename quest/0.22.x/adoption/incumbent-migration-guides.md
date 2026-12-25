# [M] Write four CI-checked 5-minute incumbent migration guides (doc/migrate/)

## Goal

Add a `doc/migrate/` section with four concise, side-by-side "before/after" migration guides (WebRTC/LiveKit, HLS/LL-HLS, raw WebSockets, and RTMP/SRT/RTSP ingest) whose MoQ TypeScript and Rust code blocks are type-checked in CI by `doc/lib/snippets/check.py` so they never rot across releases.

Non-goals: replacing MoQ-to-MoQ semver notes in `doc/setup/upgrade.md`, or duplicating full API reference tables already in TSDoc/rustdoc.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ ship all four CI-checked incumbent migration guides (`livekit.md`, `hls.md`, `websockets.md`, `ingest.md`) wired into `doc/.vitepress/config.ts` and `doc/lib/snippets/check.py` (rejected: top-2 media guides only; dropping migration guides).

Steps:

1. **Create `doc/migrate/` pages** (concise concept-mapping table + side-by-side before/after code + incremental gateway bridge + honest caveats):
   - `doc/migrate/livekit.md`: LiveKit/WebRTC SFU + `AccessToken` + `livekit-client` + `DataChannel` + Python LiveKit Agents -> `moq-relay` + `@moq/auth` `Key.sign(claims(room, id))` + `@moq/room` (`Local`/`Room`) + `@moq/json` + Python `moq-rs` with `<moq-watch lookahead="30s">` and `reset()` barge-in, plus zero-downtime `moq import/export webrtc` WHIP/WHEP bridge and Safari/React unmount/AEC caveats.
   - `doc/migrate/hls.md`: FFmpeg/RTMP packager + `hls.js` (`lowLatencyMode`) + DVR -> `moq import rtmp/ts` + `moq-relay` + `<moq-watch delay="300ms">` with `<moq-watch-support>` progressive fallback to `moq export hls --low-latency` + `hls.js` off the same broadcast, plus `moq export archive` + `mode="dvr"`, `-bf 0`/GOP checklist, L7 proxy warning, and DRM caveat.
   - `doc/migrate/websockets.md`: Custom `ws`/Socket.IO + Redis pub/sub fan-out -> `moq-relay` (or embedded `moq_relay::Relay`) + `@moq/json`/`moq-json` `Snapshot` (RFC 7396 merge-patch + late-joiner state + stale-state shedding), `Window`, `Stream`, and datagrams, noting automatic `@moq/qmux` WebSocket fallback.
   - `doc/migrate/ingest.md`: `nginx-rtmp`/MediaMTX always-on push & IP camera walls -> `moq import {rtmp,srt,rtsp}`, multi-stage single-process `moq` routing (`--`), pull-on-demand camera grids (`<moq-watch visible="20%">`), and redundant ingest failover.
2. **Wire navigation & CI snippet checking**:
   - Add a `Migrate` group to `doc/.vitepress/config.ts` sidebar (and cross-link from `doc/concept/use-case/{conferencing,distribution,contribution,ai,cameras,compare}.md`, `doc/index.md`, and `README.md`).
   - Register preludes in `doc/lib/snippets/{ts,rust}.txt` and ensure `doc/lib/snippets/check.py` scans `doc/migrate/*.md` (and `doc/**/*.md` if currently top-level globbed) so every MoQ snippet compiles in `just ci`.
   - Verify with `python3 doc/lib/snippets/check.py ts`, `python3 doc/lib/snippets/check.py rust`, and `just ci`.

Public API: none. Wire: none.

## Related

- [readme-first-screen](/quest/0.22.x/adoption/readme-first-screen.md) - links to `doc/migrate/`
- [flagship-examples](/quest/0.22.x/adoption/flagship-examples.md) - runnable standalone examples backing the guides
