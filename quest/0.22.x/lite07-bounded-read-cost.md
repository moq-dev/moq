# [M] Trim a relay's per-fetch cost on lite-07

## Goal

A lite-07 fetch (an exact bounded `SUBSCRIBE`) costs a relay no more CPU per request than a lite-06 FETCH did, measured by the relay backend's `fetch_range` and `fetch_frames` session benches (`rs/moq-relay/benches/session.rs`).

## Plan

- Since [moq-dev/moq#9889](https://github.com/moq-dev/moq/pull/9889) every lite-07 fetch runs through the full subscription engine (`TrackRun` in `rs/moq-net/src/lite/publisher.rs`): cursor probes, miss judging, record settling, and demand registration. That PR measured a lite-07 fetch at about 1.4 to 3.9x the CPU of the one-shot path it replaced, growing most on the cold path where each fetch misses the relay (16 publishers, 16 viewers).
- Profiles there showed no single hot spot. Profile again, then cut what an exact bounded read never needs, without bringing back a second engine.
