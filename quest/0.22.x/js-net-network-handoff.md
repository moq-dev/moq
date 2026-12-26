# [M] Handle Wi-Fi-to-cellular network handoff automatically in @moq/net

## Goal

Measure real browser WebTransport behavior across Wi-Fi-to-cellular and interface handoffs, then make `@moq/net`'s `Reload` automatically trigger its internal `handover()` on confirmed interface-change events so live browser sessions migrate to a replacement connection instead of blackholing until QUIC idle timeout.

Non-goals: adding a polling or timer-based liveness probe inside `@moq/net` (requires separate approval per `AGENTS.md`), adding a public `Connection.redial()` API in `0.22.x` (tracked in [tokio-connection-monitor-live-spike.md](/quest/0.23/tokio-connection-monitor-live-spike.md)), or re-doing items 1 and 3 of [moq-dev/moq#14079](https://github.com/moq-dev/moq/issues/14079) (already merged in [moq-dev/moq#14089](https://github.com/moq-dev/moq/pull/14089) and [moq-dev/moq#14085](https://github.com/moq-dev/moq/pull/14085)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14079](https://github.com/moq-dev/moq/issues/14079)): ✅ measure Wi-Fi-to-cellular handoff behavior first, then automatically trigger internal `Reload.handover()` on confirmed interface-change events (`navigator.connection` filtered for real interface changes, with no polling/timer probe without separate approval per `AGENTS.md`), and correct the wrong `#redial()` premise in [tokio-connection-monitor-live-spike.md](/quest/0.23/tokio-connection-monitor-live-spike.md).

Verified state on `main`:
- `js/net/src/connection/reload.ts:567-575`: `Reload` listens only to `window` `"online"` (calling `#wake()` or `#redial()`), ignoring `navigator.connection` `"change"` events.
- `js/net/src/connection/reload.ts:1188-1194`: `#redial()` returns early when `!this.#dialing`, so it only restarts an in-flight dial and does nothing on an already-established session.
- `js/net/src/connection/reload.ts:1412-1416`: `Reload.handover()` (`@internal`) already initiates a make-before-break replacement dial on an established session (and coalesces calls while dialing or draining).
- `js/net/src/connection/liveness.ts:27-33`: `Connection.liveness` is `undefined` on WebTransport because WebTransport exposes no ping/liveness probe.
- `js/net/src/connection/index.ts:7`: the exported class is `Connection` (from `./pool.ts`), not `Reload`.

Implementation guidance:
1. **Measure first**: reproduce a real interface switch (Wi-Fi <-> cellular or interface toggle) on Chromium/Android/macOS with WebTransport and record what `navigator.connection` (`type`, `effectiveType`, `downlink`, `rtt`), `window` `"online"`/`"offline"`, and the existing WebTransport session actually do (whether QUIC migrates on its own, stalls, or errors, and how noisy `"change"` events are during normal playback).
2. **Filter for real interface changes**: attach a listener to `navigator.connection` `"change"` (where supported) inside `Reload` (`js/net/src/connection/reload.ts`), filtering out throughput/RTT-only jitter (`downlink`/`rtt`/`effectiveType` fluctuations on the same interface) and reacting only to real interface transitions (e.g. `type` changes when available, or offline->online transitions that didn't fire `window` `"online"`).
3. **Trigger `Reload.handover()`**:
   - When a confirmed interface change occurs on an established session (including `window` `"online"` firing with a session still established, subject to what step 1's measurements show), call `this.handover()` so the live session keeps serving during the handover window while a fresh replacement dials on the new interface.
   - When a dial is in flight or backing off, wake/restart the dial (matching `"online"` behavior while respecting retry deadlines and suspension).
   - Never add a background timer or polling loop to detect blackholes; if measurements show a platform where no interface event fires, record the finding and ask before adding any timer-based probe.
4. **Tests**: add deterministic unit tests in `js/net/src/connection/reload.test.ts` with a mocked `navigator.connection` EventTarget verifying that real interface changes trigger `handover()` on an established session (and wake/redial when dialing/backing off), while noisy `downlink`/`rtt`-only `"change"` events do not cause spurious handovers.

Public API: none (internal `Reload` behavior). Wire: none.

## Closes

- [#14079](https://github.com/moq-dev/moq/issues/14079)

## Related

- [A connection switches sessions without a gap when its credential changes](/quest/0.24/connection-credential-switch.md) - also drives `Reload.handover()`
- [Spike: Stateful Monitor watch cursors, atomic Connection::live snapshot, and Connection::redial in moq-tokio](/quest/0.23/tokio-connection-monitor-live-spike.md) - `0.23` spike for explicit `Connection.redial()` across Rust and JS
