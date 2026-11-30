# [M] The moq-transport peer drill keeps every gap group under impairment

## Goal

`moq-relay::drills bursts_cross_a_transport_peer::impaired` passes on a scheduled Nightly on `main`: every gap group the subscriber FETCHes across a moq-transport peer link arrives. The fix is at the cause, in the relay or moq-net. The drill's assertion and its impairment stay unchanged.

## Plan

Found while validating [moq-dev/moq#9984](https://github.com/moq-dev/moq/pull/9984). On `main` at `5e9347f35e`, 3 of 6 runs of `just test drill bursts_cross_a_transport_peer::impaired` failed at `rs/moq-relay/tests/drills.rs:1363`:

- `groups lost: [(13, Failed("unsupported")), (14, Failed("unsupported"))]`
- `groups lost: [(24, Failed("too far behind")), (25, Failed("unsupported")), (26, Failed("unsupported"))]`
- `groups lost: [(13, Failed("unsupported"))]`

It isn't seed-deterministic: seed `16447826039353739309` failed once and passed twice on replay. Scheduling therefore decides it, not only the shaper's decisions. The loopback lane passes.

Find which hop answers "unsupported". It is likely an IETF FETCH the edge or origin refuses, or a lite-07 range fill it turns into one. Start the way the flapping-peer drill's trace did in #9984: install a `tracing_subscriber` in `cross_cluster` behind an env var for the investigation, and add warn-level probes where fills are refused (`Refusal::answer` in `rs/moq-net/src/lite/subscriber/fills.rs`, `FillGroups::refuse_groups`/`reject_groups` in `rs/moq-net/src/model/track/fill.rs`) and where the IETF publisher rejects a FETCH (`rs/moq-net/src/ietf/publisher.rs`). Then fix that hop so it serves or asks upstream rather than refusing. The `too far behind` loss may be a second cause: check whether a preempted stream's group is still recovered by FETCH.
