# [S] A lite-06 viewer's join through eight relays regains its 12-05 speed

## Goal

`relay_session_join_broadcasts/moq-lite-06/relays=8/publishers=1/broadcasts=1024/viewers=16/watch=1/frame=64`
(swole's `session_join_broadcasts` case of that shape) returns to its 12-05 speed, or the PR accepts the slowdown with a measured
reason, so the next `Nightly (Relay session benchmarks)` reports no regression
here.

## Plan

Found in Nightly [47670396955](https://github.com/moq-dev/moq/actions/runs/47670396955)
(`20ac31bc18`): +13.2% (rounds +13.2%, +12.5%, +16.1%), paired against
12-05's `8cdf41b658`. The case is `session_join_*` in
`rs/moq-net/benches/session/mod.rs`, run through `moq-relay`'s `session`
bench (`just gh nightly rust-relay`). It times a new viewer connecting,
resolving a broadcast, and reading its first complete group, so a slower
subscription or group delivery counts as well as slower discovery. No other protocol's join cell moved, so look first at
the window's lite-05/06-only changes:
[moq-dev/moq#10791](https://github.com/moq-dev/moq/pull/10791) (`5ab7fb125e`,
drop deferral covers split-off fills) and
[moq-dev/moq#10770](https://github.com/moq-dev/moq/pull/10770) (`075ce293ec`,
a fill's recovery answers a group its subscription drops). Both changed
`rs/moq-net/src/lite/subscriber.rs` and `model/track/fill.rs`. Then look at
[moq-dev/moq#10735](https://github.com/moq-dev/moq/pull/10735) (`6e8e6ea43f`,
`model/origin.rs` claim standby). Only the eight-relay mesh moved, but the
fixture peers every relay pair, so the timed join still crosses one
relay-to-relay hop.

`sh/rs/instructions.sh` does not count this target. The window predates
[moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854)'s move from
Criterion to swole, so bisect it with paired Criterion runs from a checkout
inside the window, using that checkout's own recipe (`BENCH_BASE=<commit>`),
and measure the fix on `main` with swole against a swole-era base
(`just bench <base> --benchmarks <file> -- -p moq-relay --features test-support --bench session`, the
file naming the lite-06 `session_join_broadcasts` case as `swole list` prints it; see [Paired comparison](/bench/README.md#paired-comparison)),
since swole times a Criterion-era base as none. Then either fix the slowdown,
or accept it if the culprit traded the time for a correctness fix. Record the
culprit, the before and after numbers, and the reason in the PR.

Public API: none expected. Wire: none.

Measured in [moq-dev/moq#11500](https://github.com/moq-dev/moq/pull/11500).
On a 32-core x86_64 host the regression does not reproduce (ten alternating
Criterion pairs of the window's ends, median head/base 0.977). On a 64-core
aarch64 host, the Nightly runner's architecture, it does: ten pairs of
`8cdf41b658` against `20ac31bc18` all ran slower, median head/base 1.076
(1.008 to 1.174). A manual bisect over the window's Rust commits pins it on
[moq-dev/moq#10735](https://github.com/moq-dev/moq/pull/10735) (`6e8e6ea43f`):
its parent `d0aad96a15` pairs at 1.00 against the base, `6e8e6ea43f` at 1.09.
Disabling its `Closest` filter (the extra pass over route candidates and the
per-ranking `HashMap` of closest ways) at `6e8e6ea43f` pairs at 0.92 against
it, so that filter is the cost. On `main` (`7cbfc79723`) the filter is a
`HashSet` and costs no more than noise: disabling it measures -1.11% (-4.09%
to -0.07%) under swole, and `main` against `dd4ff9afa2` (the first swole-era
Nightly) measures -2.99% (-6.34% to -0.03%), both on aarch64.
