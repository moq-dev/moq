# [M] Match Rust startup round trips in js/net with an exact RTT test

## Goal

JS reaches first media in as few round trips as Rust over the same transport, held by an exact round-trip test.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes; isolate and fix extra round trips inside `js/net` over mock/shared transports and do not chase upstream QUIC or WebTransport handshake behavior (the transport-layer portion of direct-row delay, where `@moq/web-transport`'s `Server` lacked subprotocol selection, is tracked separately in [moq-dev/web-transport#706](https://github.com/moq-dev/web-transport/issues/706)).

## Plan

Decided 2026-12-24 (maintainer, deliberate exception to the 2026-12-23 `js/net` `[M]` skip policy due to measured cold-connect speech loss):

- ✅ Plan as a `0.22.0` `[M]` quest: mirror Rust's exact RTT test (`rs/moq-net/tests/integration/startup_rtts.rs`) in `js/net`, isolate and fix `js/net`'s extra round trips, and explicitly note [moq-dev/web-transport#706](https://github.com/moq-dev/web-transport/issues/706) for the transport-layer portion of direct-row delay so this quest does not chase upstream QUIC handshake behavior (rejected: skipping `js/net` `[M]` fixes until the `0.23` `rust2-wasm` cutover; chasing upstream QUIC/WebTransport handshake changes inside this quest).

### 1. Mirror `rs/moq-net/tests/integration/startup_rtts.rs` in `js/net`

- Add a deterministic manual-clock exact-RTT test suite in `js/net` (e.g., `js/net/src/startup_rtts.test.ts`) mirroring `rs/moq-net/tests/integration/startup_rtts.rs` (added in [#11530](https://github.com/moq-dev/moq/pull/11530) and extended in [#13238](https://github.com/moq-dev/moq/pull/13238)) over `MockTransport`:
  - **`lite-07` first flight (`lite07_asks_in_the_first_flight`)**: the client's first `ANNOUNCE_REQUEST` goes out before the server's `SETUP` or `AUTH_OK` can arrive (`< 1` RTT).
  - **IETF `SUBSCRIBE` in 1 RTT (`ietf_subscribe_takes_one_round_trip`)**: for `moq-transport-18`, `-20`, `-22`, and `-23`, `SUBSCRIBE` completes within 1 RTT even while the server's `SETUP` is still in flight.
  - **Direct cold connect and warm relay join (`lite07_warm_join_through_a_relay`)**: assert exact `connected`, `discovered`, `catalog`, and `media` RTT counts matching `rs/moq-net/tests/integration/startup_rtts.rs` on current `main` (note: once [drop-lite-07-min-age.md](/quest/0.22.0/drop-lite-07-min-age.md) lands, warm relay joins drop from `RTT * 4 + UPLINK * 2` to 0 uplink RTTs, so match current `main`'s exact Rust numbers). Include a direct cold-connect call-startup case mirroring [#13597](https://github.com/moq-dev/moq/issues/13597)'s `cold-connect-200` path (connect, announce/discover, catalog, audio subscribe -> first frame).
- Run the new tests before changing code and record the exact RTT breakdown ("Explain the number") showing where `js/net` spends extra round trips relative to `rs/moq-net`.

### 2. Isolate and eliminate `js/net`'s extra startup round trips

Audit each serialization barrier on `js/net`'s connect, setup, auth, announce, and subscribe paths against `rs/moq-net` and eliminate every unnecessary wait without weakening protocol or auth enforcement:

- **IETF `SETUP` wait**: `js/net/src/connection/handshake.ts:94-99` (`pinned`) awaits `exchangeSetup` (which awaits `receiveSetup`, a full RTT) before constructing `ietf/Connection`, unlike Rust ([#11530](https://github.com/moq-dev/moq/pull/11530)), which lets `SUBSCRIBE` go out while the server's `SETUP` is still in flight.
- **Auth wait on outbound requests**: `js/net/src/lite/subscriber.ts:1532` (`#runSubscribe`), `:1259` (datagrams), `:2316` (`resolveTrackInfo`), and `:2826` (recovery) await `this.#auth?.ready(broadcast, "subscribe", ...)` before sending requests, and `js/net/src/lite/connection.ts:336` wires `ready: this.#auth.setupAnswered()` into `Publisher` (which `Answer` races before answering announces at `js/net/src/lite/answer.ts:175-176`, alongside client enforcement at `js/net/src/lite/connection.ts:482`). Compare against `rs/moq-net/src/lite/subscriber/route_stream.rs` and `rs/moq-net/src/lite/subscriber.rs` so `js/net` sends first-flight requests on the same schedule as Rust (keeping server-side answer-before-auth-verdict optimization separate in [lite-answer-before-auth-verdict.md](/quest/0.23/lite-answer-before-auth-verdict.md)).
- **Peer `SETUP` / link-cost wait**: `js/net/src/lite/subscriber.ts:621-633` (`#cost()`) waits on `#peerSetup` when `link.cost` is unset; verify whether `Routed` (`js/net/src/lite/routed.ts`) or `forwardAnnounced` (`js/net/src/connection/forward.ts`) stalls discovery or first-flight `ANNOUNCE_REQUEST` behind `#peerSetup`.
- **Connect/accept setup barriers**: inspect `js/net/src/connection/connect.ts:715-723` (`Liveness.watch(session)` and `inspect(session)`), `js/net/src/connection/accept.ts:111`, and `js/net/src/connection/reload.ts` to ensure nothing delays opening `ANNOUNCE_REQUEST` or `SUBSCRIBE` past transport readiness.
- **Catalog-to-media subscribe pipelining**: verify `SUBSCRIBE` goes out alongside `TRACK` (`js/net/src/lite/subscriber.ts:1943`) rather than paying a separate `TRACK` RTT before `SUBSCRIBE`, and check whether `cold-connect-200`'s `Json.Snapshot.Consumer` -> `Container.Consumer` path introduces any extra round trip inside `js/net`.
- **Transport boundary note**: do not chase upstream QUIC handshake timing or WebTransport subprotocol selection here; `@moq/web-transport`'s `Server` subprotocol selection (the transport-layer portion of direct-row delay in `#13597`) is tracked in [moq-dev/web-transport#706](https://github.com/moq-dev/web-transport/issues/706). If a `@moq/web-transport` version bump in `package.json` or `moq-dev/bench` is still needed to pick up `#706`, file or link a small follow-up rather than widening this quest.

### 3. Verification

- Confirm every exact-RTT test in `js/net/src/startup_rtts.test.ts` fails on the extra round trips before the fix and passes matching Rust's exact RTT counts after.
- If `moq-dev/bench` is available locally, rerun `cold-connect-200` (`moq-js-relay` and `moq-js-direct`) and report the measured before/after startup latency, separating any remaining direct-row gap attributable to `@moq/web-transport` (`moq-dev/web-transport#706`).
- Run `just check`, `just api-diff --deny`, and `just test interop --all`.

Public API: none (behavior-only fix). Wire: none.

## Closes

- [#13597](https://github.com/moq-dev/moq/issues/13597)

## Related

- [moq-dev/web-transport#706](https://github.com/moq-dev/web-transport/issues/706) - upstream `@moq/web-transport` `Server` subprotocol selection (transport-layer portion of direct-row delay; out of scope here)
- [Stop using Min Age on moq-lite-07 and delete relay join-placement state](/quest/0.22.0/drop-lite-07-min-age.md) - removes warm relay live-join uplink RTTs on both Rust and JS
- [Answer lite-07 ANNOUNCE_REQUEST before auth verdict](/quest/0.23/lite-answer-before-auth-verdict.md) - `0.23` wire-level server optimization separate from matching Rust's `0.22.0` RTTs
- [Retire hand-written JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - `0.23` cutover; this `0.22.0` fix is an explicit exception due to measured cold-connect speech loss
