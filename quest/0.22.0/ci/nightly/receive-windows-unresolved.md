# [M] An ordered reader never waits on a group the relay neither delivered nor gave up

## Goal

`receive_credit::benchmark_receive_windows` passes every run: in each cell, a
key-ordered reader is handed every group or told it was given up, so no track
times out with a group still unresolved. `Nightly (Rust benchmark tests)` goes
green. Raising the test's `TIMEOUT` or skipping the cell is not a fix.

## Plan

Found in Nightly [47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240)
(`8cdf41b658`): `track 220 timed out with groups [2] unresolved`
(`rs/moq-tokio/tests/integration/receive_credit.rs:1152`) after the four
16-stream and 1-stream rows printed, so in the next streams-axis cell. The
11-25 triage dropped a `group timed out` here as a one-night failure. It now
reproduces locally. Each line below is a run of `bash sh/rs/nextest.sh cargo nextest run
--locked --release --run-ignored only -p moq-tokio --test integration -E
'test(=receive_credit::benchmark_receive_windows)'` (about 20 s when it fails,
75 s when it passes), on a commit:

Failure rates per commit (a flake's rate, not a bisect; see below):

| Commit | Failed |
|---|---|
| `8cdf41b658` (12-05 Nightly) | 3 of 4 |
| `0681f842db` ([moq-dev/moq#10595](https://github.com/moq-dev/moq/pull/10595)) | 0 of 3 |
| `f579be9842` (#10595's parent) | 4 of 5 |
| `a9918a1a37` | 0 of 3 |
| `80db6dacda` | 1 of 3 |
| `01c79c6a8a` (12-04 Nightly) | 0 of 3 |

That is a flake whose rate moves with unrelated commits, not a clean
regression, so bisecting it with three runs a commit misleads. Several tracks
fail together, each on group 2. The cell runs `moq-lite-06` with the reader
connected straight to the publisher (`setup_through`), no relay, with the
optional shaper only shaping traffic. Debug it at the head instead: log, per
track, what the reader saw for the stuck group (a header, frames, a reset, a
`SUBSCRIBE_DROP`, or nothing), what the publisher did with it, and what the QUIC
transport did with its stream, then fix the side that loses the verdict. A reader must learn of every
group either as data or as given up, whatever the window shape; a group
neither delivered nor reported is a lost verdict in moq-net, not a slow host.
If the window is too small for the cell's streams to make progress at all, that
is a credit deadlock and still a bug.

If the cause reaches the stream-credit accounting, run `/verify-credit` and
extend its model with the case. Confirm with 20 consecutive passes on the fix.

Public API: none expected. Wire: none expected.

## Related

- [lite-07 stream-credit fetches](/quest/0.22.0/interop-green/stream-credit-fetch.md) -
  the browser stream-credit cells, a different symptom on the same mechanism
