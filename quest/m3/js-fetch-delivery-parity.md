# [S] JS fetches outlive a subscription giving up their group

## Goal

`@moq/net` matches the Rust fixes from
[moq-dev/moq#10030](https://github.com/moq-dev/moq/pull/10030): a fetched
group still arriving over a subscription survives that subscription giving it
up, and a group fetched alone over moq-transport is never failed by a wider
run's refusal.

## Plan

Decided 2026-11-30 (maintainer, /quest-run): ✅ keep this follow-up in m3, after the cut; the flake that #10030 fixes is Rust-only. (Rejected: move it to m0; drop it.)

- `js/net/src/resume.ts` `#undelivered` has no fetch exemption at all. Rust's
  `Recover::undelivered` (`rs/moq-net/src/model/resume.rs`) treats `Old`,
  `Evicted`, `TooFarBehind`, and `DeliveryTimeout` from a copy as no verdict
  on a fetch, since they judge a subscription's delivery, and asks the route
  again for the rest, once per group.
  Mirror it, with the Rust test `a_fetched_group_outlives_its_delivery_giving_up`
  as the model.
- Check whether `js/net/src/ietf/subscriber.ts` `#runFills` can fold a
  one-group fetch into a multi-group range `FETCH`, which a Rust publisher
  refuses with `NOT_SUPPORTED`. If it can, send a group a reader asked for
  alone (fetched, or a lone missed group) in its own `FETCH`, and keep a
  wider run's refusal from answering it, as Rust's `ServeFill` and
  `FillGroups::reject_run` do.

Public API: none. Wire: none.
