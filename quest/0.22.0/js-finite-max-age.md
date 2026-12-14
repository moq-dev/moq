# [M] Keep the largest finite live Max Age distinct from unlimited in JS

## Goal

An `@moq/net` reader or relay preserves every safe millisecond value through
lite-07 Live and Joined ranges, updates and stale verdicts. Only `null` means
unlimited. Keep the public API and published wire formats unchanged.

## Plan

[The audit](https://github.com/moq-dev/moq/pull/11879) reproduced this on
`SUBSCRIBE` and `SUBSCRIBE_UPDATE`. The codec round-trips
`Number.MAX_SAFE_INTEGER` ms, but `requestedRange` and `toWireRanges` in
`js/net/src/lite/subscribe.ts` both turn it into `null`. For the same finite
budget `givenUp` emits DROP where Rust's `SubscribeResponse::given_up` emits
OLD. The difference is observable as soon as a relay forwards the request.

Remove the `NO_MAX_DELAY = Varint.MAX_U53` alias from the JS model. Carry
`number | null` through range folding, join answers, retunes and expiry
with explicit ordering (unlimited is widest). Preserve the distinction
between an unjudged OLD and one judged without a finite limit. Keep the
released lite-03 through lite-06 bare-millisecond convention confined to
their codec. Lite-07 already encodes the optional limit as zero or value
plus one.

Replay the same inputs in Rust and JS at zero, `2^53 - 2`, `2^53 - 1` and
unlimited. Check both directions through the model and codec, including
an update from finite to unlimited and the resulting OLD versus DROP.
Keep a legacy round trip and run `just test interop --all`.

## Waiting

- Maintainer: The JS model widens the largest accepted live Max Age to unlimited on lite-07 and loses its OLD verdict. Should the model keep the full finite domain?
  - Remove the numeric sentinel (Recommended) - Preserve the documented range and Rust parity at the cost of updating budget comparisons.
  - Leave the alias in place - Avoid touching the hot path and accept the discrepancy at this extreme value.
