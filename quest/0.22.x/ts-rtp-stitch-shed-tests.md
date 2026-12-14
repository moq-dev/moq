# [XS] Test RTP passthrough export across warm stitch and stall shedding

## Goal

Add release-level RTP passthrough tests covering stall shedding (`Release::shed`) and warm `--stitch` handoffs across paired legs in `rs/moq-mux/src/container/ts/release_test.rs`, fixing `rtp::Packetizer` and `moq-cli`'s `RtpSender` if either misnumbers timestamps/sequences or aborts on discontinuity.

Non-goals: changing the `moq-mpegts-01` wire format or breaking `moq_mux::container::ts::rtp::Packetizer`'s existing public signature.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11176](https://github.com/moq-dev/moq/issues/11176)): ✅ plan in `0.22.x` as integration hardening (growing to `[S]` if the tests uncover a shipped `Packetizer`/`RtpSender` bug).

- Today `rs/moq-mux/src/container/ts/release_test.rs:1477-1489` (`releases_of_independent_imports_send_the_same_rtp`) only tests steady replay through `rtp::Packetizer`, while the stall-shedding (`:1562-1635`) and warm-stitch (`:1642-1719`) tests only assert on raw TS bytes.
- Feed both stall-shedding (`Release::shed`) and warm-stitch (`Follower::with_stitch`) release sequences through `rtp::Packetizer` (`rs/moq-mux/src/container/ts/rtp.rs:239-273`), asserting RTP sequence continuity, monotonic/resynced 90 kHz timestamps, SSRC stability, and zero unexpected `push()` errors.
- Check `rs/moq-cli/src/subscribe.rs:778-805` (`run_ts_passthrough`), which currently ignores `release.export().discontinuity()` and aborts the entire export on any `rtp.push` error. If a shed or warm stitch causes `rtp::Packetizer` to misnumber or fail, add an additive discontinuity/reset hook on `Packetizer` and wire `release.export().discontinuity()` in `subscribe.rs` (plus a test covering that path).
- Run `just check` and `just api-diff --deny rust`.

Public API: none (or additive `Packetizer` reset/discontinuity method if needed). Wire: none.

## Closes

- [#11176](https://github.com/moq-dev/moq/issues/11176)
