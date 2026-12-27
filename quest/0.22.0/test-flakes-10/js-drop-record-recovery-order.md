# [S] Make JS drop recovery order contract explicit

## Goal

The JS drop-record integration test accepts the contractually unordered arrival of drops from concurrent recovery subscriptions while still proving that every non-overlapping range arrives exactly once, all groups and completion arrive, and the publisher-side main wire stream keeps its ordered delivery. The relay's downstream main stream is checked as a duplicate-free, non-overlapping set because its concurrent upstream recoveries can decide its arrival order. The test is deterministic under the manual clock and does not add sleeps, retries, or production serialization.

## Hosts

- linux - run the Bun test with its guarded manual clock and reproduce the concurrent recovery scheduling on the supported JS test host.

## Plan

Issue [#14508](https://github.com/moq-dev/moq/issues/14508) reports that the two recovery subscriptions in `js/net/src/lite/drop_record.test.ts:373-413` can deliver `201..400` before `1..200`. Verify the contract before changing the assertion. The lite draft at `drafts/draft-lcurley-moq-lite.md:425-428` makes Group Order transmission-only and requires subscribers to tolerate out-of-order Group arrival. Its `SUBSCRIBE_DROP` rules at `:919-935` make each drop final only for its own subscription, so concurrent recovery subscriptions have no cross-subscription ordering promise. The mirrored Rust test at `rs/moq-net/tests/integration/drop_record.rs:460-540` collects delivery in a `BTreeSet`, which also proves that test does not require arrival order.

- Keep `wire.main("up")` as an exact ordered assertion because the origin sends both drops on one publisher stream. Check `wire.main("down")` as an exact duplicate-free, non-overlapping set because the relay forwards the order selected by its concurrent recovery subscriptions. The `tap()` helper at `js/net/src/lite/drop_record.test.ts:54-120` already distinguishes main subscriptions from recovery subscriptions. For the reader result, filter out the two groups, assert the expected set of drop ranges, assert each range is unique and half-open ranges do not overlap, then assert the groups and terminal completion. Do not sort away duplicate evidence or weaken the ordered upstream assertion.
- Make the regression deterministic by extending the existing `tap()` hold/release hook rather than waiting on host time. Identify the viewer-owned recovery reader explicitly, hold its first recovery drop until the other recovery has been decoded, then release it after the later range is observed. Keep `using clock = manual()` and drive each release through the existing event/clock helpers. This must demonstrate the legal reversed arrival on `got` on every run while retaining the same no-reoffer checks after widening, narrowing, and finish.
- Confirm the merge points before editing production code. `js/net/src/track.ts:10505-10523` explicitly folds drops from different copies in whatever order they arrive and sorts only the internal gap queue, while `js/net/src/resume.ts:2601-2618` collects each serving-copy run without imposing cross-subscription wire order. `js/clock/src/host.ts:1-70` guards host-clock reads, so the test must use `useManualClock()` and event-driven progress. No production ordering change is warranted under the verified contract.
- Run the focused Bun test repeatedly through the package recipe, including the deterministic reversed-recovery case, then run `quest check --fix --base origin/main`, `just ci`, and the applicable JS checks selected by CI. Keep Rust/JS parity by preserving the Rust set-based expectation and leave the shared `quest/0.22.0/test-flakes-10/README.md` unchanged.

Public API: none. Wire: none.

## Closes

- [#14508](https://github.com/moq-dev/moq/issues/14508)
