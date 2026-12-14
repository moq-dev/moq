# [S] Stop a lite-07 run loop walking every waiting range per poll

## Goal

Once a lite-07 subscription's delivery resolves, each run-loop pass costs nothing per range still waiting for its SUBSCRIBE_START unless that range's start may have resolved, so a subscriber holding about 8K ranges ahead of the live edge cannot make every wake walk all of them. Measured before and after with `publisher_update::inflight_edit1` (`rs/moq-net/benches/publisher.rs`), which costs 0.36M instructions per update at 16 ranges and 2.0M at 8192.

## Plan

Found by [moq-dev/moq#11523](https://github.com/moq-dev/moq/pull/11523), which bounded the lite-07 publisher's own work per SUBSCRIBE_UPDATE.

- `TrackRun::report_started` (`rs/moq-net/src/lite/publisher.rs`) collects `Ranges::waiting_ids` and asks the track about every one on each pass, as `TrackRun::awaits_upstream` does on a relay's front. Ask only the ranges whose start a new group, a moved live edge, or an upstream placement could have resolved, as `Unpinned::due` already does for pins.
- Profile the rest of the slope first: about 1.1M of the 2.0M is a walk over a `Cover`'s runs (`rs/moq-net/src/model/subscription/cover.rs`, `Runs::next`) whose caller the profile that found it did not attribute.

Public API: none. Wire: none.
