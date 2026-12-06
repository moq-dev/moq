# [S] moq-transport relay delivery regains its 12-04 speed

## Goal

The four `moq-transport-22` cells `Nightly (Relay session benchmarks)`
confirmed slower on 12-05 return to their 12-04 speed, or the PR accepts the
slowdown with a measured reason, so the next run reports no regression here:

| Cell (`rust/relay/...`, all `relays=1`, `watch=1`, `frame=64`) | Change |
|---|---|
| `relay_session_delivery_burst/moq-transport-22/publishers=1/broadcasts=16/viewers=1` | +13.1% |
| `relay_session_delivery_fetch_frames/moq-transport-22/publishers=1/broadcasts=1/viewers=16/frames=256/fetch` | +16.6% |
| `relay_session_delivery_fetch_frames/moq-transport-22/publishers=4/broadcasts=1/viewers=1/frames=256/fetch` | +15.4% |
| `relay_session_delivery_group_cost/moq-transport-22/publishers=1/broadcasts=1/viewers=1` | +10.5% |

## Plan

Found in Nightly [47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240)
(`8cdf41b658`), paired against 12-04's `01c79c6a8a` over 3 rounds
(`moq-relay`'s `session` bench, `just gh nightly rust-relay`). Only
moq-transport cells moved, which points at
[moq-dev/moq#10632](https://github.com/moq-dev/moq/pull/10632) (`9579068f0b`,
moq-timestamp Object IDs on every moq-transport draft), which rewrote
`rs/moq-net/src/ietf/publisher.rs` and `subscriber.rs` and moved draft 22 from
dense ordinal IDs to sparse timestamp IDs with `TIMESTAMP_TIE`. A sparse ID now
costs a timestamp derivation per object, and fetches carry the new properties.
Other window commits touching the session path:
[moq-dev/moq#10595](https://github.com/moq-dev/moq/pull/10595) (lite-07
default, which should not move moq-transport cells) and
[moq-dev/moq#10685](https://github.com/moq-dev/moq/pull/10685) (relay byte
bounds).

Bisect with paired runs ([Paired comparison](/bench/README.md#paired-comparison),
`BENCH_BASE=<commit>`) or instruction counts. Then either fix the slowdown, or
accept it if #10632 traded the time for draft parity it needs, recording the
culprit, the before/after numbers, and the reason in the PR.

Public API: none expected. Wire: none; a fix must keep #10632's Object IDs.
