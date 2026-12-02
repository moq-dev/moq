# [M] Bound and validate TS import si::Capture tables and clocking

## Goal

`si::Capture` (`rs/moq-mux/src/container/ts/si.rs`) validates CRC-32 on every long-form SI table, bounds per-PID/table/sub-table/generation state against hostile streams, filters DVB Stuffing Tables, keeps SI arriving before PCR #2, and drives `si.flush` timestamps cleanly across discontinuities and audio-only/data-only programs.

## Plan

Defects to fix in `rs/moq-mux/src/container/ts/si.rs` and `rs/moq-mux/src/container/ts/import.rs` (each with a regression test):
1. **CRC-32 on all long-form SI tables**: verify `psi::crc_ok` on every long-form SI section, not only program-filtered `SDT_ACTUAL`.
2. **Bounded SI state**: cap `(pid, table_id)` entries, sub-table keys, and pending generations so untrusted streams cannot grow memory without bound.
3. **DVB Stuffing Table (`0x72`)**: filter `table_id 0x72` instead of capturing stuffing sections as live SI tables.
4. **Early SI & discontinuity clocking**: stop dropping SI arriving between PCR #1 and PCR #2; reset `si::Clock` rate estimate on discontinuity; drive `si.flush` timestamps from audio/PCR clocks on audio-only and data-only programs instead of staying stuck at `0 ms`.

Public API: none. Wire: none.
