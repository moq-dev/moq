# [S] Preserve a finished moq-transport group's FIN after byte delivery

## Goal

Let a moq-transport subscriber read clean EOF when a finished group expires with every byte acknowledged and only FIN outstanding. Still reset stale bytes that hold the send window.

## Plan

[The lite rollover fix](https://github.com/moq-dev/moq/pull/11696) found the same unconditional expiry reset in Rust's IETF `GroupState::Closed` and JS's `#runGroup`. Rust's `unacknowledged_fin_expires_with_the_group` in `rs/moq-net/src/ietf/publisher/group_priority_test.rs` uses a sink that acknowledges all bytes by default.

- Reproduce with the FIN held and separately control byte delivery in Rust and JS. Reuse the writers' full-offset checks, counting any end marker. Keep cancellation and range exclusion independent of expiry.
- Check the corresponding fill paths (`RunFill` and JS's per-group fetch) for the same race. Preserve terminal marker accounting and test both the acknowledged and stale-payload paths.
