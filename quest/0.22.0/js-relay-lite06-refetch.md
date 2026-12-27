# [S] Deliver a repeated group fetch through a JS relay on lite-06

## Goal

A lite-07 viewer can fetch the same whole group twice through a JS relay with a
lite-06 upstream, even after the first reader closes. Preserve rolling interop
without API or wire changes. Keep lite-06 on `SUBSCRIBE` without reviving `FETCH`.

## Plan

1. In `js/net/src/lite/fetch_fanout.test.ts`, use `fanned(2, 1, "session", ALPN_06)`.
   Call `fetchWhole(clock, chain.viewers[0], 0n)`, advance the manual clock by
   `SECOND` for teardown, then repeat on the same viewer. Require the key, payload
   and clean end both times. Run the same sequence with `ALPN_07` as a control.
2. The report saw a second upstream subscription and group stream. Use
   `chain.subscribes()` and `chain.groups()` to confirm where delivery stops.
   In `js/net/src/lite/subscriber.ts`, follow the subscription ID through
   `#register`, `SUBSCRIBE_START` and `runGroup` into `js/net/src/track.ts`.
   Check which reader gets the group as `#serveStream` releases the old copy or
   `#serveFinished` keeps it for fills. Fix the first transition that loses the
   new read. Retire only the old feed's state and serve a valid cache hit directly.
3. Mirror the two complete reads with `fetch_whole` and
   `fanned("moq-lite-06", "moq-lite-07", 2, 1)` in
   `rs/moq-net/tests/integration/fetch_fanout.rs`. Let the first reader drop
   and its request retire before the second fetch. The frame-limit test starts
   with a partial read, so it misses this teardown.

## Closes

- [#14573](https://github.com/moq-dev/moq/issues/14573)
