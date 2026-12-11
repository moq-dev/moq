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

Rerun `session_high_streams` before and after and report `setup_bytes` and
per-update time for both deflate and plain.

## Waiting

- Maintainer: Where should a finished group's deflate encoder go instead of a per-track spare?
  - Pool-wide bounded free list (Recommended) - encoders are interchangeable after `reset()`, so one `cache::Pool`-level stack capped by count keeps reuse for busy tracks while idle tracks hold nothing; the cap needs a default
  - Drop the encoder when its group finishes - simplest and zero idle heap, but every group allocates and zeroes 384 KiB, which hurts high-rate compressed tracks
  - Keep the per-track spare but free it after the track goes idle for one expiry window - keeps today's reuse, adds a timer-driven sweep per track
