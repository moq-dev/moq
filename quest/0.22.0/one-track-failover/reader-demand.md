# [M] A track's combined demand says where each reader stands

## Goal

A track's combined demand carries, for each reader, where its ranges were placed and the frames it already holds, so one subscription to a new route resumes every reader without a gap or a repeat.

## Plan

From the spike, [moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050):

- Its feeder remembered placements per combined range, so a range merging, arriving or leaving lost one. That caused three of its seven `resume_model.rs` failures. Each cursor publishes its own resolved start instead, as `Subscription::placed` does for live joins.
- Without a resume floor and held heads, a replacement route resends frames readers already have (`switch_frame_cap`, `a_replacement_query_carries_the_readers_resume_floor`).
- A live join takes only an answer newer than itself (`JoinAsk::since`), so the demand must make the source ask again when a later reader joins. Missing that broke 30 tests.
- The demand keeps history reads apart from live ones, so a bounded read of history still fetches instead of subscribing (`fetch_only`).

Public API: none. Wire: none.

## Required

- [A track lends its groups to another track without a second read](/quest/0.22.0/one-track-failover/feed-cost.md) - shows the design is worth building
