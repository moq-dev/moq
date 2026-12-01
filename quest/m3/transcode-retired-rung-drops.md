# [S] A retired transcode rung gives up its groups instead of cancelling

## Goal

When `moq-transcode` retires a rung, it ends the rung's track with an explicit drop (`drop_groups`, or NotFound for what it never produced) instead of aborting with `Error::Cancel`, so `moq-hls` answers 404 for that rung's listed segments again rather than 500. A test retires a rung mid-playlist and checks each listed segment's HTTP status.

## Plan

Decided 2026-12-01 (maintainer, /quest-run, [moq-dev/moq#9969](https://github.com/moq-dev/moq/pull/9969)): ✅ the rung gives up its groups explicitly (rejected: block 0.22 on it; accept the 500).

Found while reconciling errors in [moq-dev/moq#9969](https://github.com/moq-dev/moq/pull/9969): after the fold, loss is only a final drop or NotFound, so a CANCELLED abort reads as a server error in HLS. Reading CANCELLED as a missing row was tried there and reverted, since it lets recordings skip segments that could still be fetched. Retiring lives in `rs/moq-transcode/src/rung.rs`: it aborts the rung's track with `moq_net::Error::Cancel` at the next group boundary (the `producer.abort` calls near lines 169 and 212, and the catch-all ending near line 245).

## Required

- [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) - adds `drop_groups` and `track::Producer::drop_to`
