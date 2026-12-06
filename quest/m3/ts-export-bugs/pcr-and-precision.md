# [M] Fix TS export PCR, mux-rate, and timestamp precision bugs

## Goal

`ts::Export` and `ts::Schedule` convert timestamps directly to 90 kHz ticks without double truncation, keep PCR monotonic and within +/-500 ns across mid-stream `mux_rate` changes, reject sub-packet `mux_rate` values, and tolerate transient jitter spikes when updating catalog `mux_rate`.

## Plan

Defects to fix (each with a regression test):
1. **`to_ticks()` double truncation** (`fn to_ticks` in `rs/moq-mux/src/container/ts/export.rs`): convert nanoseconds directly to 90 kHz ticks instead of `nanos -> micros -> 90 kHz`, eliminating -1 tick jitter on 29.97/59.94 fps video and 48 kHz AAC.
2. **Mid-stream `mux_rate` PCR accuracy & validation** (`rs/moq-mux/src/container/ts/schedule.rs`, `fn sanitize_mux_rate` in `export.rs`): stop mid-stream `mux_rate` changes from stepping PCR backwards or breaking +/-500 ns accuracy without `discontinuity_indicator`; reject invalid rates `1..=60_160` b/s (`<= PACKET`) in `sanitize_mux_rate`.
3. **Catalog `mux_rate` jitter abort & `revised` re-arming** (`jitter.margin()` check and `revised`/`rate_from` handling in `export.rs`): stop a single transient jitter spike in the last 1 s (`jitter.margin() < 25ms`) from fatally aborting on a catalog `mux_rate` update, and re-arm `revised` when `decode >= rate_from` (clearing `rate_from` if `mux_rate` is cleared).

Public API: none. Wire: none.

## Related

- [A TS export that learns its rate mid-stream keeps its audio on time](/quest/m3/ts-export-audio-rate.md) - edits `rate_from` and audio send-ahead
