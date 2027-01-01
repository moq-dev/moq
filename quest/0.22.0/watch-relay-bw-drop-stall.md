# [M] Reproduce and resolve 25 s watch/relay connection stall after bandwidth drop

## Goal

Reproduce or disprove the 25-second 0 B/s video+audio connection stall on
`moq-js-relay` `bw-drop/receiver` at `HEAD`, localize the blocked layer across
`@moq/watch`, `js/net`, `moq-relay`, and `kuic`, and either fix retained layers
with a deterministic bounded-progress regression test (that fails without the
fix), fold a strictly legacy-`rs/moq-net`-only failure into
[cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md), or close with the
verified matrix if non-reproducible on both commits.

Non-goals: patching legacy `rs/moq-net/src/{model,lite,ietf}` code scheduled
for deletion in `0.23` under the `#14951` waiver in
[quest/0/README.md](/quest/0/README.md); masking an unlocalized stall with a
forced reconnect before identifying the blocked layer; duplicating ABR upgrade
backoff work (tracked in
[watch-abr-upgrade-backoff.md](/quest/0.22.0/watch-abr-upgrade-backoff.md)); or
changing public APIs or wire formats.

## Plan

Imported 2027-01-01 from
[moq-dev/moq#15158](https://github.com/moq-dev/moq/issues/15158).

Decided 2027-01-01 (maintainer, `/quest-import` of `#15158`): ✅ plan `[M]`
repro-first quest in `0.22.0` to verify at `HEAD` whether the 25 s `0 B/s`
connection stall still reproduces after post-`df49b28cc0` fixes, localize the
blocked layer, and branch strictly by verified outcome (rejected: assuming a
relay deadlock from a single pre-fix seed; blindly patching legacy `rs/moq-net`
under the `#14951` waiver).

### Verified baseline and post-pin commits on `origin/main`

- The single-seed `bench.moq.dev` report
  (`moq-js-relay/livetok-parity/bw-drop/receiver/2`, from external harness
  `moq-dev/bench` run `2026-12-29T2219Z-588435b`) ran against `df49b28cc0`
  (`2026-12-27`, `#14479`), where both video and audio dropped to `0–1 kbps`
  at `t=47..70s` after the `4 Mbps -> 700 kbps` drop while the WebTransport
  session stayed open (`sessions: 1`) and the publisher kept encoding all tracks
  (proving `moq-relay` still held active subscriptions).
- `df49b28cc0` predates six relevant stream-preemption, wakeup, queue, and
  recovery fixes already on `origin/main`:
  - [#14839](https://github.com/moq-dev/moq/pull/14839) (`f155391453`,
    2026-12-28): ungrouped stream priority preemption.
  - [#14871](https://github.com/moq-dev/moq/pull/14871) (`2baa517eee`,
    2026-12-29): send-group priority preemption and group changes.
  - [#14877](https://github.com/moq-dev/moq/pull/14877) (`323ad60d26`,
    2026-12-29): lost wakeups and missing history found by the schedule sweep.
  - [#15108](https://github.com/moq-dev/moq/pull/15108) (`da3d5b5425`,
    2027-01-01): `js/watch` caption wedge, video queue cap, and `Signal` flush.
  - [#15124](https://github.com/moq-dev/moq/pull/15124) (`bde6c17d73`,
    2027-01-01): WebCodecs transient decoder recovery reset and `<moq-watch>`
    canvas swaps.
  - [#15147](https://github.com/moq-dev/moq/pull/15147) (`51bc518df3`,
    2027-01-01): `max_local_streams` limiting local streams separately from
    peer streams across `kuic`, `moq-tokio`, and `moq-relay`.
  - (Note: [#15100](https://github.com/moq-dev/moq/pull/15100) / `b4a412d415`
    was Rust-only `rs/moq-watch` duplicate-timestamp prevention and does not
    affect `moq-js-relay`.)

### Step 1: Reproduce and localize on `HEAD` (and compare against `df49b28cc0`)

- Run the reported `livetok-parity/bw-drop/receiver` scenario (`4 Mbps ->
  700 kbps -> 4 Mbps`, 0 ms delay, 100 ms queue, multi-rung video + audio via
  `moq-relay` to browser `@moq/watch`) either with the `moq-dev/bench` harness
  (if accessible in the environment, testing seed 2 plus multi-seed sweeps) or
  locally in this repository using `rs/moq-shaper` (`rs/moq-shaper/README.md`,
  configured with the equivalent `4 Mbps -> 700 kbps -> 4 Mbps` step profile
  and `100 ms` queue in front of `moq-relay` with a browser `@moq/watch`
  viewer) across multiple seeds and matrix cases (video-only, audio-only, A/V,
  and ABR rendition-switch vs no-switch). Test both `HEAD` and `df49b28cc0`
  when checking whether a post-pin commit fixed it.
- Instrument all four candidate boundaries to distinguish a wedged browser
  reader exhausting QUIC `MAX_DATA` from a relay/transport flow-control or
  subscription deadlock:
  - `@moq/watch` subscription & decoder lifecycle: `js/watch/src/media.ts:91-97, 188`
    (`subscribeMedia` / `historyWindow`) and `js/watch/src/video/decoder.ts:645-658, 1090, 1156, 1989`
    (pending rendition fault/cleanup, `#consume`, `#run`, `close()`).
  - `@moq/net` WebTransport stream reads, cancellation, and `MAX_DATA` credit:
    `js/net/src/stream.ts:553` (`stop` cancelling readers on aborted/retired
    streams).
  - `moq-relay` pending sends, active subscriptions, and stream preemption.
  - `kuic` connection/stream `MAX_DATA`, `MAX_STREAMS`, and congestion/pacing
    blocked state.

### Step 2: Branch strictly by verified outcome

Act strictly on what Step 1 proves:

- **(a) Reproduces on `df49b28cc0` (or with an identified post-pin fix
  reverted) and is already fixed on `HEAD`** by `#14839`/`#14871`/`#14877`/
  `#15108`/`#15124`/`#15147`:
  - Add a deterministic bounded-progress regression test covering ABR rendition
    switches across a sharp bandwidth drop that **fails on `df49b28cc0` or with
    the identified fix reverted** (`AGENTS.md`: every regression test must fail
    without the fix) and passes on `HEAD`, then close `#15158`.
- **(b) Reproduces on `HEAD` in retained layers (`js/watch`, `kuic`/`moq-relay`
  transport/flow control, or a small targeted `js/net` stream-credit bug)**:
  - Fix the verified root cause (without masking the stall behind an arbitrary
    reconnect), coordinate with
    [js-watch-publish-signals-regressions.md](/quest/0.22.0/js-watch-publish-signals-regressions.md)
    and [watch-abr-upgrade-backoff.md](/quest/0.22.0/watch-abr-upgrade-backoff.md)
    if `js/watch` is implicated, and add a deterministic bounded-progress
    regression test that fails without the fix.
  - If the cause is a small targeted bug in `js/net` (such as an uncancelled
    reader leaking `MAX_DATA` credit in `js/net/src/stream.ts:553`), fix it
    directly in `js/net` so `0.22` browser viewers do not freeze until `0.23`
    ships (the `#14951` waiver in [quest/0/README.md](/quest/0/README.md)
    covers only `rs/moq-net/src/{model,lite,ietf}`), and record the regression
    test in [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) so it
    stays covered across the JS cutover.
  - If `rs/kuic` or `rs/kongest` is touched, run
    `nix develop --command just bench-kuic count` per `rs/kuic/AGENTS.md`.
- **(c) Reproduces on `HEAD` strictly inside legacy
  `rs/moq-net/src/{model,lite,ietf}` (or legacy `js/net` cache/resume engine
  machinery being deleted wholesale in `0.23`)**:
  - For legacy `rs/moq-net/src/{model,lite,ietf}` (covered by the `#14951`
    waiver in [quest/0/README.md](/quest/0/README.md)), do **not** patch the
    deleted legacy code: record the exact reproducer, root cause, and required
    bounded-progress regression test in
    [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md), move `#15158`
    into `cutover-rs.md`'s `## Closes`, and finish this quest.
  - Only fold into [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)
    if the cause is strictly inside legacy `js/net` cache/resume machinery that
    cannot be safely patched in `0.22` without rewriting it (otherwise fix it
    under branch `(b)`).
- **(d) Reproduces on neither `HEAD` nor `df49b28cc0`** (the single-seed report
  does not reproduce across multi-seed sweeps on either commit):
  - Record the complete reproduction matrix (harness/shaper profile, seeds,
    instrumented layer counters, and zero-stall results on both commits) in PR
    `## Validation`, finish this quest with no speculative code change, and
    close `#15158` as not-reproducible (with reopen criteria if a deterministic
    reproducer or raw trace from `bench.moq.dev` becomes available).

### Verification

- Record the exact reproduction matrix (harness/shaper setup, commits tested,
  seeds, layers instrumented, whether the stall reproduced, and which branch
  `(a)`/`(b)`/`(c)`/`(d)` applied) in PR `## Validation`.
- Run the package-scoped checks for every touched package (`just js fast watch`,
  `just js fast net`, `just rs fast moq-relay`, `just rs fast kuic` as
  applicable), `just test interop --all` if wire/transport behavior changes,
  and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15158](https://github.com/moq-dev/moq/issues/15158)

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - fold target if the stall is strictly inside legacy `rs/moq-net/src/{model,lite,ietf}`
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - JS cutover quest (record regression coverage if `js/net` is implicated)
- [Fix browser watch, publish, renderer, and signals regressions](/quest/0.22.0/js-watch-publish-signals-regressions.md) - sibling `js/watch` regressions from `#15108`/`#15124`; coordinate if `js/watch` is implicated
- [Add exponential backoff for aborted ABR upgrades and rapid down-switches](/quest/0.22.0/watch-abr-upgrade-backoff.md) - sibling ABR rendition-switch quest; coordinate if `js/watch` is implicated
- [Expose cache-eviction, route-failover, preemption, and /nodes error telemetry](/quest/0.24/relay-stall-failover-and-nodes-observability.md) - longer-term relay stall/preemption observability
