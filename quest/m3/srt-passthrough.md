# [M] Add passthrough mode and single-broadcast listener fixes to moq-srt

## Goal

`moq import srt --passthrough` and `moq export srt --passthrough` (and `moq-srt`'s library API) carry whole MPEG-TS multiplexes verbatim over SRT without demuxing or the 1 s semantic delay floor, and single-broadcast `--listen` accepts callers with no SRT stream ID for both import (publish) and export (play).

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ wire passthrough into `moq-srt` so MoQ can serve as a direct drop-in replacement for SRT on broadcast TV trunks (scrambled/BISS-CA feeds, arbitrary PIDs, bit-exact muxes), while keeping semantic mode as the default (rejected: keeping passthrough CLI stdin/stdout only).

Implementation guidance:
- Add a passthrough variant to `moq-srt`'s ingest (`ts::Passthrough`) and generalize `rs/moq-srt/src/ts.rs`'s `Subscriber` over `ts::Follower<T>` so egress reuses `Egress` (`Pacer` + `SrtChunker`) with `Release::discontinuity()`.
- Remove the hardcoded `MIN_DELAY` (`1s`) floor in `rs/moq-srt/src/ts.rs` for passthrough egress so MoQ delay follows the configured SRT latency cleanly.
- Allow callers connecting with no/empty SRT stream ID in single-broadcast CLI `--listen` mode (`Server::accept` / `parse_stream_id` in `rs/moq-srt/src/server.rs`, matching `rs/moq-cli/src/srt.rs`), which real broadcast encoders and IRDs commonly omit. Pass the listener's expected direction (import accepts publishes, export accepts plays) into `Server` (or map empty/bare IDs to that direction) so `listen_export` (`rs/moq-cli/src/srt.rs`) receives `Request::Play` rather than rejecting an empty-ID IRD caller as `Request::Publish` (`Forbidden`).
- Race `socket.send(...)` in `serve_subscribe` (`rs/moq-srt/src/server.rs`) against `wait_closed(&mut socket)` so a caller that disconnects mid-send ends the task promptly. `wait_closed` resolves only on close or error, so a peer that stays connected but stops ACKing is left to the SRT sender's too-late drop (srt-protocol 0.4.4 `sender/buffer.rs`), which keeps `send` from blocking indefinitely; confirm that still holds after [srt-fork](/quest/m3/srt-fork.md).
- Update `doc/bin/srt.md` and `doc/bin/ts.md` to document SRT passthrough.
- Verify loopback `import srt --passthrough -> relay -> export srt --passthrough` byte-for-byte identity, discontinuity re-anchoring, empty stream-ID admission on both `import srt --listen` and `export srt --listen`, mid-send disconnect teardown, and a connected-but-stalled peer not blocking the task.

Public API: additive passthrough mode on `moq-srt` ingest/egress config and `--passthrough` on `moq import srt` / `moq export srt`. Wire: none.

## Required

- [Harden TS passthrough memory, stall shedding, warm stitch, and follower priming](/quest/m3/ts-passthrough-hardening.md) - adds `Release::discontinuity()` and hardens `Passthrough`/`Release`

## Related

- [The SRT stack lives in kodecs as kodecs-srt](/quest/m3/srt-fork.md) - underlying SRT transport stack
- [The TS export releases its multiplex on its PCR](/quest/m3/ts-export-pace.md) - shared egress pacing behavior
