# [S] Fair equal-priority send groups and headroom-aware send_window_full in kuic

## Goal

Under connection-credit saturation (`MAX_DATA` or `send_window`), equal-priority send groups in `kuic` share admission credit fairly without a higher-stream-priority peer in one group starving another group at the same group priority, and `StreamsState::send_window_full()` accounts for reserved admission headroom so congestion control does not misclassify headroom-limited grouped senders as app-limited. No public API or wire change.

## Plan

Follow-up fixes for [moq-dev/moq#11411](https://github.com/moq-dev/moq/pull/11411) (surfaced during review of the `release` backport [moq-dev/moq#11475](https://github.com/moq-dev/moq/pull/11475)):

- **Equal-priority send group fairness (`rs/kuic/src/connection/streams/admission.rs`)**: `Rank { ungrouped, group, stream }` currently compares `stream` priority globally across distinct send groups sharing the same `group` priority, allowing one group with higher per-stream priorities to starve peer groups at the same group priority even though `Schedule` deficit-round-robins equal-priority groups. Order admission by ungrouped vs group priority first, round-robin (or rotate) fairly among waiting groups at the same group priority, and compare `stream` priority only within each selected group.
- **Headroom-aware `send_window_full()` (`rs/kuic/src/connection/streams/state.rs`, `rs/kuic/src/connection/mod.rs`)**: `StreamsState::send_window_full()` currently checks `self.buffered_data >= self.send_window`, returning `false` when grouped writers are blocked at `send_window - headroom`, which causes `Connection` to call `congestion.on_app_limited(...)`. Treat the send window as full when `buffered_data >= send_window` or when waiting writers are blocked on the send window's reserved headroom (not merely `MAX_DATA`), without breaking app-limited detection when no writer is blocked.
- Add targeted unit/property tests in `rs/kuic/src/connection/streams/admission/test.rs` and connection tests in `rs/kuic/src/tests/admission.rs` verifying: (1) two equal-priority send groups with skewed stream priorities both receive grants under sustained saturation, and (2) a headroom-capped grouped sender is not marked `app_limited` while a genuinely idle sender still is.
- Patch-safe for `0.22.0`; verify `just api-diff --deny` is clean.

## Closes

- [#11481](https://github.com/moq-dev/moq/issues/11481)

## Related

- [Expire kuic admission grants by liveness, not credit-event count](/quest/0.22.x/kuic-grant-expiry.md) - sibling follow-up from `#11411`
