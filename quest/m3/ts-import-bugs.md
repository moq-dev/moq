# [L] Fix semantic TS import corruption, unbounded SI, and broadcast resilience

## Goal

`moq import ts` fixes every silent-corruption and unbounded-memory bug found in the MPEG-TS audit, updates `draft-lcurley-moq-mpegts` so metadata-only ES descriptor edits update in place without rotating live tracks, and handles routine broadcast stream events (AAC PCE layout changes, DVB AC-3/E-AC-3, E-AC-3 dependent substreams, MP3 on `0x03`/`0x04`, and truncated PES headers) without crashing healthy streams, while keeping strict fail-loud on genuinely malformed headers.

Non-goals: adding 1080i 2-field PES timing without descriptor `0x2A`, ATSC PSIP `0x1FFB`, LATM AAC decoding, or CEA-608/708 extraction.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit):
- ✅ Fix clear corruption/DoS bugs and add non-breaking broadcast resilience while preserving `#9170`/`#9243`'s fail-loud rule for genuinely malformed headers (rejected: leaving messy broadcast feeds to passthrough only; expanding to full broadcast codecs like LATM AAC / ATSC PSIP / CEA-608/708 now).
- ✅ Update `drafts/draft-lcurley-moq-mpegts.md:119` so non-decoder ES descriptor changes update `mpegts.tracks[name].descriptors` in place (export increments PMT version without closing the MoQ track); keep track rotation for `pid`, `stream_type`, or codec/decoder changes (rejected: rotating the MoQ track on every descriptor edit).

Defects to fix (each with a regression test):
1. **Multi-block ADTS (`blocks > 1`)** (`rs/moq-mux/src/container/ts/import.rs:3946-4034`): handle `header.blocks > 1` (split raw data blocks and per-block CRCs when protected, or reject explicitly if unsupported per block, and advance PTS by `1024 * blocks` instead of hardcoded `1024`).
2. **Private `PesPacket` PTS poisoning shared `PtsUnwrap`** (`import.rs:1340-1367,4814-4826`): do not feed opaque `PesPacket` PTS into the media `PtsUnwrap` or anchor `timebase` / drop `initial_reservation` before checking placement, and never mutate `PtsUnwrap.last`/`offset` on failed `u64::try_from`.
3. **`si::Capture` bounds, CRC-32, and clocking** (`rs/moq-mux/src/container/ts/si.rs:225-248,503-534,624-643`, `import.rs:521,1359-1361`): verify `psi::crc_ok` on all long-form SI tables (not only program-filtered `SDT_ACTUAL`); bound `(pid, table_id)` entries, sub-table keys, and pending generations; filter DVB Stuffing Table (`table_id 0x72`); stop dropping SI arriving between PCR #1 and PCR #2; reset `si::Clock` rate estimate on discontinuity; drive `si.flush` timestamps from audio/PCR clocks on audio-only and data-only programs instead of staying at `0 ms`.
4. **Video AU assembly & timing** (`video.rs:42-72,285-289,391`, `video_timing.rs:95,130-137`): align `video.rs` HEVC layer/NAL classification with `codec/h265/split.rs:169-216` (`nuh_layer_id == 0` base layer check); stop gating cached parameter-set bootstrap on `unit.parameters == true`; clear `self.parameters = false` on EOS/EOB; fix H.264 Data Partition B/C false slice splitting (`video.rs:42-47`, `codec/h264/split.rs:201-207`); guard `vui.time_scale > 0 && vui.num_units_in_tick > 0` and reject negative derived timestamps instead of truncating `(-denominator..0)` to `0`.
5. **Clock breaks, `Steps`, and `Sync` accounting** (`import.rs:643-658,720,1163-1171,1307-1415`, `step.rs:450-505`, `health.rs:785-790`): feed `liveness.pcr` and `mux_rate.pcr` on flagged PCR packets and avoid double-firing `broken()`/`lost()` on the same packet; exclude non-cadenced `PesPacket` streams from `Steps` `timed`; detect PAT/PMT PID-changing encoder switches inside `Ahead::scan`; cap `Sync::drained` to `off` (avoiding double-counting during `Verdict::Hold`); ignore `padding_stream` (`0xBE`) PES on decoded PIDs; fix `ensure_section` marking refused unclocked streams `initialized = true`; scan all `0x05` registration descriptors for Opus (`import.rs:4203-4209`).
6. **Broadcast resilience**:
   - Update `mpegts.tracks[name].descriptors` in place for non-decoder ES descriptor changes (and update `export.rs` + `drafts/draft-lcurley-moq-mpegts.md`).
   - Rotate track cleanly on mid-stream AAC PCE layout changes (`import.rs:3971`) instead of aborting.
   - Recognize DVB AC-3/E-AC-3 (`stream_type 0x06` + descriptor `0x6A`/`0x7A`) as audio, and handle E-AC-3 dependent substreams (`codec/eac3.rs:36-43`) cleanly instead of failing resync.
   - Refuse MP3 on `0x03`/`0x04` per-PID (or carry as `PesPacket`) instead of exhausting resync budget and crashing, and treat PES headers truncated at next PUSI (16-pkt CC-mod-16 burst loss, `import.rs:935-972`) as per-PID damage rather than fatal error.

Public API: none. Wire: relaxes `draft-lcurley-moq-mpegts` to allow in-place metadata descriptor updates on `mpegts.tracks` entries.
