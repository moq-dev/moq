# [M] Fix TS import ADTS, PesPacket PtsUnwrap, and broadcast audio/PES resilience

## Goal

`moq import ts` parses multi-block ADTS frames accurately, isolates opaque `PesPacket` PTS from media `PtsUnwrap`, scans all Opus registration descriptors, ignores `padding_stream` PES on decoded PIDs, and handles routine broadcast audio/PES events (AAC PCE layout rotation, DVB AC-3/E-AC-3 and dependent substreams, per-PID MP3 refusal, and truncated PES headers) without aborting healthy streams.

## Plan

Defects to fix (each with a regression test):
1. **Multi-block ADTS (`blocks > 1`)** (`Aac` framing in `rs/moq-mux/src/container/ts/import.rs`): handle `header.blocks > 1` (split raw data blocks and per-block CRCs when protected, or reject explicitly if unsupported per block, and advance PTS by `1024 * blocks` instead of hardcoded `1024`).
2. **Private `PesPacket` PTS poisoning shared `PtsUnwrap`** (`PtsUnwrap` and `PesPacket` ingest in `import.rs`): do not feed opaque `PesPacket` PTS into the media `PtsUnwrap` or anchor `timebase` / drop `initial_reservation` before checking placement, and never mutate `PtsUnwrap.last`/`offset` on failed `u64::try_from`.
3. **Opus registration descriptors & `padding_stream` (`0xBE`)** (`import.rs`): scan all `0x05` registration descriptors for Opus rather than only the first, and ignore `padding_stream` (`0xBE`) PES packets on decoded PIDs.
4. **Broadcast audio & PES resilience**:
   - Rotate the MoQ track cleanly on mid-stream AAC PCE layout changes (`Aac` framing in `import.rs`) instead of aborting.
   - Recognize DVB AC-3/E-AC-3 (`stream_type 0x06` + descriptor `0x6A`/`0x7A`) as audio, and handle E-AC-3 dependent substreams (`rs/moq-mux/src/codec/eac3.rs`) cleanly instead of failing resync.
   - Refuse MP3 on `0x03`/`0x04` per-PID (or carry as `PesPacket`) instead of exhausting resync budget and crashing.
   - Treat PES headers truncated at the next PUSI (16-packet CC-mod-16 burst loss in `import.rs`) as per-PID damage rather than a fatal stream error, while keeping fail-loud on genuinely malformed headers.

Public API: none. Wire: none.
