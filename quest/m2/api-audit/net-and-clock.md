# [L] Reconcile moq-net, @moq/net, and @moq/clock breaking APIs

## Goal

`moq-net`, `@moq/net`, and `@moq/clock` share consistent error codes, clock types, path validation, timeout representation, and non-shadowing exports across Rust and TypeScript before `0.22.0` freezes them.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Standardize application error codes on 0-based codes adding 64 on the wire in both Rust and JS (rejected: raw wire codes `>= 64` in both; leave as-is).
- ✅ Unify `Auth.Grant.expires` on `Wall` in Rust and JS, and rename Rust `moq_net::time` to `clock` (rejected: `Wall` only keeping `time`; `Instant` in both; leave as-is).
- ✅ Include foot-guns, renames, and collapsing `moq_net::Error` flat duplicates in `m2` (rejected: deferring `Error` collapse to `m3`; foot-guns only; Drop).
- Decided 2026-11-29 (maintainer, `/quest-plan` relitigation): ✅ Keep `until()` exported from `@moq/clock` (`moq.pro/cdn/relay/soak.ts` imports `{ Duration, Unsettled, until }`), fixing it so timeout either rejects with `Unsettled` or returns a discriminated result instead of resolving with an `Error` subclass (rejected: moving `until()` into moq-internal test utils; leaving `until()`/`Unsettled` as-is).

Changes:

1. **Application error codes and `Error` cleanup (`rs/moq-net/src/error.rs`, `js/net/src/error.ts`, `js/net/src/index.ts`):**
   - Make JS `SessionCode` / `StreamCode` accept 0-based app codes (e.g. `SessionCode.app(code)` / `StreamCode.app(code)` adding 64 on the wire, matching Rust `SessionError::App(u16)` / `StreamError::App(u16)`).
   - Collapse duplicate flat variants in `moq_net::Error` (`Cancel`, `NotFound`, `Unauthorized`, `Old`, `Evicted`, `Lagged`) into `Session(...)` / `Stream(...)`.
   - Rename JS root `export * as Error` in `js/net/src/index.ts` (e.g. `Errors` or flat named error classes) so importing it does not shadow the global `Error`.
2. **Clocks, time modules, and `Timestamp` parity (`rs/moq-net/src/auth.rs`, `rs/moq-net/src/lib.rs`, `js/net/src/time.ts`, `js/clock/src/until.ts`):**
   - Change `rs/moq-net/src/auth.rs` `Grant::expires` from `Option<Instant>` to `Option<Wall>`, matching JS `Auth.Grant.expires?: Wall`.
   - Rename Rust `moq_net::time` to `moq_net::clock` so it no longer inverts JS `Clock` (runtime) vs `Time` (media `Timestamp`/`Timescale`).
   - Add `fromSecs`/`fromNanos`/`asSecs`/`asNanos` to JS `Timestamp`, replace the throwing `.value` getter on unscaled keys `> 2^53 - 1` with a safe method or `bigint`, and remove the module-global `let building` hack.
   - Align `max_age` sub-millisecond wire rounding between `rs/moq-net/src/model/track.rs` (currently truncates) and `js/net/src/track.ts` (currently rounds up).
   - Keep `@moq/clock` `until()` (`js/clock/src/until.ts`) exported, and fix it so timeout rejects cleanly with `Unsettled` or returns a discriminated result instead of resolving with an `Error` subclass.
3. **Path, timeout, datagram, keep-alive, and version fixes:**
   - Enforce `MAX_PARTS` (32) on every resolved absolute Rust `Path` constructor (`new`, `join`, `resolve`, `from_static` in `rs/moq-net/src/path/mod.rs`, matching how `MAX_BYTES` is enforced) and enforce both `MAX_BYTES` and `MAX_PARTS` on JS `Path.from` as well as the final results of JS `join`, `resolve`, and `tryResolve` (`js/net/src/path.ts`). Preserve existing relative-reference validation in Rust `Relative::new` and JS `normalizeRelative` (a relative path between two valid 18-part broadcast paths can contain 35 segments with `..` steps) and apply the 32-part limit only to the resolved absolute path. Update JS `Path.join` callers for the new bounds: translate join overflow into `ProtocolViolation` in `js/net/src/lite/subscriber.ts:718,849` (preserving the session-close behavior tested by `js/net/src/lite/subscriber.test.ts:1090`), and have `js/watch/src/echo.ts:101` return `undefined` when joining `<name>.echo` overflows so the old feedback route is retracted. Keep JS `Path.relative(target, base)` order unchanged (it mirrors Rust `Path::relative(&self, base)` and swapping two `Path.Valid` args breaks callers silently).
   - Replace sentinel-zero timeouts (`Duration.ZERO` = unlimited) in `js/net/src/connection/{connect,accept,pool}.ts` with `Duration | null` (matching `Backoff.timeout` and `WebSocketProps.idleTimeout`).
   - Rename `Versions::all()` (`rs/moq-net/src/version.rs`) to `Versions::default()` or `Versions::stable()` so it stops colliding with `Version::ALL` (which includes wip versions).
   - Require `info` in JS `Datagram.Producer` construction (`js/net/src/datagram.ts`) so an unaccepted producer cannot be created.
   - Allow JS `connect()` / `new Connection()` callers to disable WebTransport (e.g. `webtransport: false` or `{ enabled: false }`) so `keepAlive` is usable in browsers that support WebTransport.
   - Change `transport::Metrics::estimated_send_rate` (`rs/moq-net/src/transport.rs`) from `Option<u64>` bps to `Option<bandwidth::Rate>`, and validate `KeepAlive::new` at construction.
4. **Hide internal leaks and migrate `routes_refused`:**
   - Make `stats::Presence::{WIRE_FIELDS, wire_mut}` `pub(crate)` (`rs/moq-net/src/stats.rs`). Removing redundant `Presence::routes_refused` is a stats format change: migrate the Rust counter-reset check, JS `js/stats` schema/reader, and `doc/concept/stats.md` to `routes.refused` in the same quest (documenting the stats format migration).
   - Move `server::Admission` / `Admitted` (`rs/moq-net/src/server.rs`, which reads `kio::clock::now()` directly) out of `moq-net` into `moq-tokio` (or take explicit `Instant`).
   - Stop leaking `@internal` helpers via `export *` in `js/net/src/{index,varint,auth,meta,group,origin,track}.ts` (and remove the `Connection.Connection` stutter).

Public API: breaking in `moq-net`, `@moq/net`, and `@moq/clock`; stats wire format migrates `Presence.routes_refused` to `routes.refused`. Wire: none on MoQ transport (0-based app codes encode the same `64 + code` values on the wire).

## Related

- [The last error-variant matches outside moq-lite stop](/quest/m3/error-matches.md) - clean-end `Ok(None)` changes
