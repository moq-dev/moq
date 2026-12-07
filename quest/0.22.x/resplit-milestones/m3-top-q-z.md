# [L] Re-split legacy m3 top-level quests (q-z)

## Goal

Every unclaimed top-level quest `quest/m3/[q-z]*.md` whose `Required`
prerequisites allow moving is classified by release compatibility and downstream
importance and moved into `0-urgent`, `0.22.x`, `0.22.x-later`, `0.23.0`,
`0.23.0-wire`, `0.24.0`, or `parked`.

## Plan

Follow the shared rubric, downstream consumer map, and mechanical rules in
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md).

Scope:
- Top-level files matching `quest/m3/[q-z]*.md` (excluding `README.md`). Touch
  no subdirectories and no files outside `[q-z]*.md`.

Notes:
- Watch for Wave 1 `0.22.x` downstream priorities (`quic-path-return.md`,
  `tls-any-client-cert.md`, `relay-psi-cache-eviction.md`, RTMP/SRT/TS
  passthrough and bug fixes) vs Wave 2 `0.22.x-later` (`qos-publisher-timeliness.md`,
  `rate-websocket.md`, `rtc-pacing.md`, `srt-rate-handle.md`, `route-wakes.md`,
  `session-outcome-records.md`, `uring-demux.md`, `quic-address-discovery.md`,
  `relay-one-socket.md`, `sim-metamorphic-cache.md`, `tsan-ffi-media-relay.md`,
  `watch-av-replay-gate.md`, `vaapi-render-tests.md`) vs `0.23.0` breaking API
  (`vulkan-encode.md` if breaking, etc.) vs `0.23.0-wire` (`session-handover.md`,
  `tracks-limit.md`, `ts-descriptor-in-place.md`, etc.).
- Skip any quest currently claimed by an open PR or carrying a `Required` link
  to a quest still in `m1`/`m3`, and list skipped paths in the PR body for the
  closing sweep.
- If `quest/m3/vaapi-render-tests.md` moves, update its path in
  `sh/gh/test-inventory.allow` in the same PR.
- Move with `quest mv` and verify with `quest check` and `just check`.
