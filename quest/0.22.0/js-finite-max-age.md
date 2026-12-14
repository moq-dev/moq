# [S] Keep the largest finite live Max Age distinct from unlimited in JS

## Goal

An `@moq/net` reader or relay preserves every safe millisecond value through
lite-07 Live and Joined ranges, updates and stale verdicts. Only `null` means
unlimited in a public range. Keep the API and wire formats unchanged.

## Plan

[The audit](https://github.com/moq-dev/moq/pull/11879) reproduced this on
`SUBSCRIBE` and `SUBSCRIBE_UPDATE`. The codec round-trips
`Number.MAX_SAFE_INTEGER` ms, but `requestedRange` and `toWireRanges` in
`js/net/src/lite/subscribe.ts` both turn it into `null`. For the same finite
budget `givenUp` emits DROP where Rust's `SubscribeResponse::given_up` emits
OLD. The difference is observable as soon as a relay forwards the request.

Rust's internal `Duration::MAX` falls outside the finite wire range.
The JS model's `NO_MAX_DELAY` instead overlaps the last accepted value.
That affects one extreme input (about 285,000 years). Even the ledger's
`grace` returns one second for it, versus the full budget one ms below.

The narrow option moves the existing internal bound to `2 ** 53` ms
and derives `ledger.ts`'s `UNLIMITED` from the same constant. The audit
verified that `Duration.millis` preserves this exact value and `rangesOf`
rejects it as public input. Infinity fails the duration conversion used
in `resume.ts`. Never pass the internal bound as a finite Max Age. Lite-07
encodes unlimited as zero and a finite limit as its value plus one.
Check fixtures that use `NO_MAX_DELAY` as a wire lag, including
`lite/publisher.test.ts` and `parked-expiry.test.ts`. Use a valid lag
there. Preserve lite-03 through lite-06's bare-millisecond convention.

Replay the same inputs in Rust and JS at zero, `2^53 - 2`, `2^53 - 1` and
unlimited. Check both directions through the model and codec, including
an update from finite to unlimited, OLD versus DROP and ledger grace.
Keep a legacy round trip and run `just test interop --all`.

## Waiting

- Maintainer: The JS model treats the largest accepted live Max Age as unlimited and loses its OLD verdict. How should it handle this boundary?
  - Move the internal bound to `2 ** 53` (Recommended) - Preserve numeric comparisons and match Rust's observable behavior. This would retain an internal sentinel outside the accepted input range.
  - Use explicit unlimited state - Remove the sentinel by carrying `number | null` through range folding, joins, retunes and expiry, at the cost of changing comparisons throughout the hot path.
  - Leave the alias in place - Avoid changing the hot path and accept the discrepancy at this extreme value.
