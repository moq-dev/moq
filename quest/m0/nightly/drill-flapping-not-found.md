# [M] A lite-07 relay re-fetches a group cut mid-flight instead of answering "not found"

## Goal

`moq-relay::drills bursts_cross_a_flapping_peer::impaired` passes on a scheduled Nightly on `main`: after the peer link returns, every group the publisher wrote, including the large group in flight at the cut, reaches the subscriber. The fix is in the relay or moq-net, at the cause; the drill's assertion and its impairment are unchanged.

## Plan

Found by the Nightly triage of 2026-11-29 (run [46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323), `Tests (test drill impaired)`): `groups lost: [(29, Failed("not found"))]` at `rs/moq-relay/tests/drills.rs:1363`. It fails with every seed tried, both the Nightly's and random ones, and the loopback lane passes.

[moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) exposed it by pinning the cluster drills to `moq-lite-07-wip`, but did not cause it. #9848's parent fails the same way once the drill is pinned to lite-07. Groups 0 to 28 recover. Group 29 is the last group before the cut, and the only one padded to `ingress_bytes`.

Unverified guess: the large group was still in flight at the cut, so some hop recorded it as a not-found gap and answers the re-fetch from that record. Answering from that record would break AGENTS.md's rule that a cache only makes things faster. The drill harness has no tracing, so start by instrumenting it to find which hop answers "not found". Then fix that hop so it asks upstream again rather than answering from what its copy happens to hold.

## Related

- [drill-sensitivity-lite07](/quest/m0/nightly/drill-sensitivity-lite07.md) - the same #9848 pin moved this drill's recovery onto lite-07 range fills
