# [M] Test browser publish stream credit in stream-credit

## Goal

`just test stream-credit` also publishes from Chromium and Firefox to a relay with a small stream grant, and passes only when every high-priority group arrives whole and (in Chromium) a default grant resets nothing.

## Plan

`test/stream-credit/` (`driver.ts`, `src/main.ts`) only tests a browser as a subscriber today. Without a real-browser publish test that exhausts the relay's stream grant, [#13467](https://github.com/moq-dev/moq/issues/13467) shipped despite mocks in `js/net/src/open.test.ts:138` (fixed in [#13519](https://github.com/moq-dev/moq/pull/13519)).

1. **Relay stream grant** (`test/stream-credit/run.sh`, `test/stream-credit/relay.toml`):
   - Run a relay configured with a small QUIC stream grant via `--quic-max-streams` (`[quic] max_streams`, `rs/moq-tokio/src/quic.rs`) so the anonymous browser publisher runs out of unidirectional stream credit while holding groups open across tracks, plus a control relay with the default grant. (Do not use `--limits-peer-quic-max-streams`, which only applies to peer-grant sessions and relay-dialed links.)
2. **Browser publish lane** (`test/stream-credit/src/main.ts`, `test/stream-credit/driver.ts`, `test/stream-credit/src/plan.ts`):
   - Add a browser-publish mode alongside the existing browser-read mode: Chromium and Firefox connect over WebTransport only (`websocket: { enabled: false }`) and publish high-priority and low-priority tracks, holding low-priority groups open across intervals so they fill the relay's small grant before high-priority groups start, forcing `js/net/src/open.ts` to preempt lower-priority streams.
   - Have the Bun driver subscribe over WebSocket (large qmux stream cap, so only the relay's grant to the browser binds) and verify: every high-priority group arrives whole with every frame in order, low-priority tracks lose frames proving the small grant bound, and all tracks finish cleanly without stalling.
3. **Default-grant control (Chromium only)**:
   - Run the publish scenario against a relay with the default grant in Chromium and assert zero stream resets/preemptions.
   - Do not assert zero resets in Firefox: Firefox does not read `waitUntilAvailable`, so `js/net/src/open.ts` falls back to its `PATIENCE` (100 ms) timer and would flake on a slow host.
4. **Reporting and docs** (`test/stream-credit/run.sh`, `test/stream-credit/README.md`):
   - Record each browser-publish cell in `HARNESS_RESULTS` (distinct case name, `publisher=js`, `transport=webtransport`) so it appears in the nightly Interop report, and document the publish lane and Chromium-only default-grant check in `test/stream-credit/README.md`.
5. **Verify**: run `just test stream-credit` locally across `chromium` and `firefox` for both `moq-lite-07` and `moq-lite-06`.

## Closes

- [#13515](https://github.com/moq-dev/moq/issues/13515)

## Related

- [Isolate wire-compat in its own Interop job](/quest/0.22.0/ci-isolate-wire-compat.md) - `stream-credit` runs in the nightly Interop workflow
