# [S] Measure the moq-archive producer bench after frame-0 group keys

## Goal

Nightly's `Rust supplemental benchmarks` stops flagging `moq-archive/producer`: its six tracks/groups cases either return within noise of `f101d7908e`, fixed at the cause, or this epic's README records the cost as accepted with a measured reason.

## Plan

Found by the Nightly triage of 2026-11-29 (run [46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323)): all six cases are +21 to 30% against `f101d7908e`. [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) is the only change in range that touched the archive bench or backend. It creates groups from their first frame, keyed in milliseconds. This bench times wall clock, and two A/B runs on a busy developer host swung from -56% to +166%, so it is unconfirmed. A/B it on a quiet host (mini) or by instruction count, then profile what #9848 added per group. [moq-dev/moq#9719](https://github.com/moq-dev/moq/pull/9719) also changed the subscription the timed recording path uses, so compare both before attributing it.
