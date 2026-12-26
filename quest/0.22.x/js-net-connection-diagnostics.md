# [M] Expose structured connection state and bounded fault ring-buffer handle on js/net Connection

## Goal

Give browser and Node consumers (`hang.live`, web `obs`) structured, plain-data connection state and a bounded fault timeline directly on `Moq.Connection` so disconnects, reconnect loops, and transport/stream stalls can be diagnosed in <60 seconds without scraping ~180 unstructured `console.*` lines.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` resilience & observability audit):
- ✅ Expose structured state + a bounded fault ring-buffer handle on `Moq.Connection` (handles over callbacks, no heavy custom logger framework across every JS package) while keeping internal `console.debug` sparse (rejected: adding a pluggable `logger`/`onEvent` callback sink across `ConnectProps` replacing all `console.*`; dropping JS diagnostic surface).

Updated 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation): ✅ drop `Connection.version` from this quest because open PR [moq-dev/moq#14085](https://github.com/moq-dev/moq/pull/14085) already implements it, leaving `Connection.reconnects` and `Connection.diagnostics` here.

Verified state on `main`:
- `js/net/api/index.api.md:316-345`: `Connection` already exposes `status`, `error`, `failure`, `transport`, `probe`, `sample`, `liveness`, and `stats()`, while `Connection.Session` exposes `version` and open PR [moq-dev/moq#14085](https://github.com/moq-dev/moq/pull/14085) adds `Connection.version`. `Connection` still does not expose cumulative `reconnects`, structured last close code/reason, or a structured history of recent connection/stream faults.
- Across `js/{net,hang,watch,publish,qmux}`, ~180 raw `console.debug`/`warn`/`error` calls emit unstructured strings with no correlation ID or queryable fault history.

Implementation:
- **Additive `Connection` state (`js/net/src/connection/reload.ts`, `js/net/src/connection/session.ts`)**:
  - Expose additive getters on `Connection`:
    - `readonly reconnects: Getter<number>` (cumulative reconnect/redial count for the current URL sequence)
    - `readonly diagnostics: Connection.Diagnostics` (a lightweight read handle returning plain JSON- and `postMessage`-serializable snapshots/events from a fixed-capacity ring buffer, e.g. latest 64 events)
  - Record structured plain-data fault events in the bounded ring buffer (timestamps in monotonic ms, session sequence ID, event kind such as `connect_failed`, `session_closed`, `goaway`, `fallback`, `credit_stall`, `stream_reset`, typed `SessionCode`/`StreamCode`, and short reason/context, with no `Error` instances or `Duration` class objects so events stay worker-ready).
- **Consolidate noisy fault logging in `js/net`**:
  - Route connection/stream fault points (fatal session exit, protocol violations, `AnnounceStream` break, stream-credit preemption/stall, reconnect failure) into the session's diagnostic ring buffer and trim redundant raw `console.warn`/`console.error` noise while leaving sparse `console.debug` for local debugging.

Verification:
- Deterministic manual-clock unit tests in `js/net/src/connection/`:
  - Verify `reconnects` and `diagnostics` record connect failures, GOAWAY handovers, WebSocket fallbacks, typed `SessionCode` closes, and stream-credit stalls.
  - Verify the ring buffer strictly enforces its fixed capacity (oldest entries evicted without unbounded growth) and round-trips through `JSON.stringify` / `structuredClone`.
- Update `js/net/api/index.api.md` via `just js fix` and verify `quest gate just api-diff --deny js` passes (strictly additive).
- Run `quest gate just js check` and `quest gate just js test`.

Public API: additive (`Connection.reconnects`, `Connection.diagnostics`, and `Connection.Diagnostics` / event types in `@moq/net`; `Connection.version` is tracked in [moq-dev/moq#14085](https://github.com/moq-dev/moq/pull/14085)). Wire: none.

## Related

- [moq-dev/moq#14085](https://github.com/moq-dev/moq/pull/14085) - exposes `Connection.version` on `@moq/net` `Connection`
