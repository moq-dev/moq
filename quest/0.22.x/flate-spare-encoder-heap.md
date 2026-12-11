# [S] Compressed tracks stop parking a 384 KiB deflate encoder each

## Goal

A publisher or relay holding many idle `Compression::Deflate` tracks keeps
deflate encoder heap bounded by the groups it is compressing (plus a bounded
reuse pool), not one parked `flate::Encoder` per track for the track's whole
life. `session_high_streams` (`rs/moq-net/benches/session/mod.rs`) shows the
deflate cases' `setup_bytes` falling to within about 10% of the plain cases'.

Non-goals: changing the DEFLATE wire format, level, or window
(`draft-lcurley-moq-flate`).

## Plan

Found by `session_high_streams` (PR https://github.com/moq-dev/moq/pull/11339):
`setup_bytes` is 595 MB at 1,000 tracks, 2.38 GB at 4,000, and 5.97 GB at 10,000
deflated tracks, against 215 MB, 857 MB, and 2.17 GB plain (same on the
`moq-relay` backend): about 380 KB more per track, matching
`flate::ENCODER_HEAP` (`12 * 32 KiB`). `cache.rs`'s per-track `encoder:
Mutex<Option<flate::Encoder>>` parks one finished group's encoder until "another
group needs it or the account drops", so a sparse telemetry track that writes
one snapshot group a tick pins a full encoder between ticks.

Decided 2026-12-11 (maintainer, /quest-run): a finished group's encoder
returns to one shared, capped compressor pool (encoders are interchangeable
after `reset()`), so busy tracks keep reuse while idle tracks hold nothing;
pick and document the cap's default (rejected: free the encoder when each
group ends; free the per-track spare after the track sits idle).

Rerun `session_high_streams` before and after and report `setup_bytes` and
per-update time for both deflate and plain.
