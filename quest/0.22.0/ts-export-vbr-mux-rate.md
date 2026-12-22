# [S] Record variable-rate MPEG-TS muxRate as 0 and avoid initial join loss

## Goal

MPEG-TS import publishes `mpegts.muxRate: 0` in the catalog once its 2 s
measurement window finishes with no constant rate (updating
`drafts/draft-lcurley-moq-mpegts.md` in the same PR), so late exporters skip
the 2 s wait on variable-rate sources, and fresh-import joins no longer drop
the start of the stream during the initial measurement wait.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of
[moq-dev/moq#12944](https://github.com/moq-dev/moq/issues/12944)): ✅ publish
`muxRate: 0` in catalog JSON when variable-rate measurement finishes with no
constant rate, and investigate and fix the reported "120 of 180 video packets"
fresh-import loss during the initial 2 s wait (rejected: adding a separate
catalog field; closing the TS 2 s wait as intended).

- **Catalog `muxRate: 0` on VBR measurement**: in
  `rs/moq-mux/src/container/ts/mux_rate.rs:26,166-181`, `Meter::judge` currently
  leaves `published` as `None` when a 2 s window fails stability and clears
  `Some(rate)` back to `None` when a constant-rate source turns variable, so
  `None` means both "not measured yet" and "measured, variable". Model the
  meter's state explicitly (`Unmeasured` / `Variable` / `Constant(rate)` or
  distinct catalog vs pacing accessors) so `ts/import.rs`, `ts/passthrough.rs`,
  and `ts/republish.rs` publish `Some(0)` once measurement settles as
  variable-rate (including transitioning from constant to variable and keeping
  `Some(0)` across subsequent unstable windows rather than reverting to `None`),
  while the fourth `Meter` caller, `rs/moq-mux/src/container/ts/health.rs`
  (`Clock::reading` at `:570-573` and `Clock::due` at `:627-636`), continues
  receiving `None` for variable-rate sources so it never divides by zero and
  keeps advancing health deadlines by arrival time.
- **Wire & docs**: update `drafts/draft-lcurley-moq-mpegts.md:166-168` in the
  same PR per wire rules (absent = not yet measured, `0` = measured
  variable-rate/unpaced, positive = constant multiplex bitrate in b/s), plus
  `rs/moq-mux/src/container/ts/catalog.rs:144` and `doc/bin/ts.md:252-256`.
  Deployed `0.22` exporters (`rs/moq-mux/src/container/ts/export.rs:2681,2941-2957`)
  already treat `Some(0)` as unpadded and skip `awaiting_rate`,
  `Mpegts::validate` accepts `0`, and `js/hang/src/catalog/root.ts` passes
  `mpegts.muxRate` through untouched (`z.looseObject`), so existing peers stay
  compatible.
- **Fresh-import initial-window loss**: reproduce and fix the reported loss
  (120 of 180 video packets on a fresh import) during the initial 2 s
  `awaiting_rate` wait (`rs/moq-mux/src/container/ts/export.rs:2666-2700`,
  introduced in [moq-dev/moq#8829](https://github.com/moq-dev/moq/pull/8829)),
  where waiting for `muxRate` before subscribing misses media published during
  the measurement window.
- **Upstream carry-forward**:
  [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) must carry
  the `mux_rate.rs` update upstream into `moq-dev/kodecs` (`kodecs-mpegts`)
  during its sync audit before deleting local pure-TS modules.
- Add unit/integration tests verifying `muxRate: 0` publication on VBR and
  CBR-to-VBR transitions, `health::Clock` continuing on arrival timing without
  dividing by zero after a VBR window settles, immediate late-join start
  without the 2 s wait, and zero packet loss on fresh-import joins.

Public API: none (`Mpegts::mux_rate` stays `Option<u64>`). Wire: backwards-compatible
`draft-lcurley-moq-mpegts` update (`muxRate: 0` for measured variable-rate;
deployed `0.22` exporters already accept `0` as unpadded and skip the wait).

## Closes

- [#12944](https://github.com/moq-dev/moq/issues/12944)

## Related

- [Stream MKV export blocks in unknown-size clusters](/quest/0.22.0/mkv-export-streaming-clusters.md) - sibling quest for `#12944`
- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - must carry the `mux_rate.rs` change upstream to `kodecs-mpegts` before deleting local modules
