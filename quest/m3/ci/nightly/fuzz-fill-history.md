# [M] A long max-age subscription costs a relay work linear in its history

## Goal

A peer that subscribes with a long `Subscriber Max Age` (`max_delay` in
`rs/moq-net/src/lite/subscribe.rs`, or none) costs the relay
work proportional to what changes, not to the groups the track has retained, so
`Fuzz (session_lite)` passes its 10 second per-input timeout again. The 12-05
input becomes a regression under `rs/moq-net/fuzz/regressions/session_lite/`
and replays in well under a second on the stable toolchain. Raising the fuzz
timeout or shortening `ADVANCE` in the harness is not a fix: the root
`AGENTS.md` forbids a publisher or peer from causing unbounded work.

## Plan

Found in Nightly [47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240)
(`8cdf41b658`): `Fuzz (session_lite)` stopped on `libFuzzer: timeout after 14
seconds` (the input had run 14 s when the 10 s `-timeout` caught it). The input is in the run's fuzz artifact as
`timeout-d6a05d9fb5e25f805df315996a3f111a78a168bd` (196 bytes; its base64 is in
the job log). Both earlier nights passed this target, but the cost is latent:
`01c79c6a8a` (12-04) replays the same scripts just as slowly.

What the input does, decoded with `Script::next` in
`rs/moq-net/src/fuzz/session.rs`: on lite-05 it sends SETUP, announces, then
writes a SUBSCRIBE for `bystander`/`t` with `max_delay` `0x1fedffffffffff` ms,
and then plays `Advance` actions up to the 600 s `ADVANCE` cap while the
bystander publishes one group a second. Measured with a release replay of
`moq_net::fuzz::session_lite` on the stock harness, varying only the script:

| Variant | Time |
|---|---|
| Same script (255 s of `Advance`), `max_delay` 0 or 1 s | 21 to 23 ms |
| `max_delay` 60 s, 1 h, 1 year, or `MAX_SAFE_DELAY_MS` (no limit) | 2.26 s |
| No SUBSCRIBE, 600 s of `Advance` (the cap) | 34 ms |
| SUBSCRIBE, then 80 / 160 / 320 / 600 s of `Advance` (the last asked for 620, capped by `ADVANCE`) | 9.6 ms / 0.22 s / 5.5 s / 47.7 s |

So it is any retention past a few seconds, not the near-sentinel value, and the
cost grows faster than quadratically with simulated time (the groups held).
Whether the peer accepts and reads the relay's group streams makes no
difference. `perf` puts nearly all the time in `model::track::fill`:
`FillGroups::wanted_except` (`rs/moq-net/src/model/track/fill.rs`, from
`FillGroups::wanted`), `Inner::wanted`, `Inner::untaken_front`,
`Inner::sync_holds`, and `FillGroups::poll_wanted_changed`, with a pending-map
lookup per group under `wanted_except`'s gap walk. Each wake walks every gap of
the wanted span across the whole retained history, and the wakes themselves
scale with the groups, which is where the superlinear cost comes from.

Make the fill's "next wanted group" answer incremental (keep a cursor or an
index of unresolved, untaken keys that updates on each resolve or take) rather
than rescanning the span per wake, and check that `poll_wanted_changed` wakes
only on a change that can alter the answer. Keep the JS copy in step if
`js/net` has the same walk (Cross-Package Sync). Commit the 12-05 input under
`fuzz/regressions/session_lite/` once it replays fast. Confirm with the
replay's timings above, plus a criterion or swole cell that sweeps retained
groups (for example 100, 1,000, and 10,000), so the scaling has a benchmark.

Reproduce: decode the base64 from the job log into a file and replay it with
`cargo nextest run -p moq-net --features _fuzz --lib -E
'test(=fuzz::tests::regressions)'` after dropping it into the regressions
directory (42.7 s in a debug build against 0.24 s without it).

Public API: none expected. Wire: none.
