# [XS] Fix flaky js/net lite publisher datagrams-since-TRACK_INFO test

## Goal

`a SUBSCRIBE sends the datagrams written since its TRACK_INFO` (`js/net/src/lite/publisher.test.ts:5115`) passes reliably under load by synchronizing on the datagram send event rather than assuming `legacy.subscribe()` resolves after delivery.

## Plan

Auto-planned per the 2026-11-05 standing flake rule after failing in a local `just check` run on [moq-dev/moq#10883](https://github.com/moq-dev/moq/pull/10883) (`expect(legacy.sent.length).toBe(1)` received `0`).

- Synchronize on the held datagram reaching `legacy.sent` instead of assuming the `SUBSCRIBE` round trip delivers it first, without sleeps or retries.
- Audit the adjacent `legacy.subscribe(...)` datagram-hold tests (`js/net/src/lite/publisher.test.ts:5134-5160`) for the same race and fix them together.

Public API: none. Wire: none.

## Closes

- [#10928](https://github.com/moq-dev/moq/issues/10928)
