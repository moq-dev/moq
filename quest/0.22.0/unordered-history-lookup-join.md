# [M] Resolve a history lookup on an unordered read beside a live join (Rust and JS)

## Goal

A `moq-net` unordered reader, in Rust and in `@moq/net`, whose subscription
holds a live join and a history time range resolves the range's lookup once the
fill answers it and hands out the answered group, as an ordered reader already
does, and judges that group on the poll the answer lands by the budget the answer
placed. Each fix has a mirrored Rust/JS regression test. No public API or wire
change.

## Plan

Found while answering review notes on
[moq-dev/moq#11601](https://github.com/moq-dev/moq/pull/11601).

1. **The lookup never resolves.** Repro: copy
   `a_pending_lookup_keeps_its_group_from_an_overlapping_live_join`
   (`rs/moq-net/src/model/track/test.rs`) and read with `poll_recv_group` instead
   of `.ordered()`. After `write_filled(start.accept(5, None), 5)`,
   `resolved_range(1)` stays `None` and group 5 never comes, even with the join's
   `max` set to `None`. Dropping the live join makes the same read hand out 5.
2. **Drift is read before the probe.** `Cursor::poll_peek_recv`
   (`rs/moq-net/src/model/track/cursor.rs`) passes drift taken before `probe` to
   `poll_recv_with`. Take `self.filter.revision` before the probe and re-poll
   drift (and `reoffer`) when it changed, as `poll_peek_next` does. Its
   regression test needs item 1 fixed first.
