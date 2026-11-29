# [M] Align moq-loc, hang, moq-json, and moq-archive public APIs

## Goal

`moq-loc`/`@moq/loc`, `hang`/`@moq/hang`, `moq-json`/`@moq/json`, and `moq-archive` ship symmetric Rust/JS public APIs with no sentinel values, dead exports, leaked internals, or panicking config setters in `0.22.0`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Fix `moq-loc` APIs in `m2`, including changing `rs/moq-loc` `encode` to take `&Frame` and making `@moq/loc` pure wire `encode`/`decode` with the hang adapter moved to `@moq/hang` (rejected: keeping `@moq/loc`'s stateful `Format` class; bugfixes only).
- ✅ Take all `hang`, `@moq/hang`, and `moq-archive` breaking API cleanups in `m2` (rejected: deferring `moq-archive` or `CatalogExt` to `m3`).
- Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of [moq-dev/moq#9924](https://github.com/moq-dev/moq/pull/9924)): ✅ Keep `hang::Catalog::subscribe` `async` and make it resolve track info on the subscribed catalog (mirroring `moq_mux::catalog::Subscribing`: construct `Consumer::new(track.clone(), ...)` first so its subscription runs, then await `track.info().await?` without adding an extra round trip) so a refused or missing catalog fails at subscribe time (reversing the 2026-11-28 plan item to make it sync; rejected: sync `Catalog::subscribe`).
- ✅ Take all Rust and JS `moq-json` API and parity fixes in `m2` (rejected: splitting additive parity to `m3`; Drop).
- Additive and non-breaking fixes (`moq_msf::Catalog::serialize` runtime error, `js/msf` `generatedAt`/`isComplete`/`DEFAULT_NAME` and `jitter`/`delay` validation, `js/loc` `BigInt` overflow, `hang::health` `Deserialize`, `Projection`/`AudioConfig` serialize checks, `moq-archive` `NotFound` handling, `moq-json` lock-poisoning consistency) live in [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) and [api-audit-js-fixes](/quest/m3/api-audit-js-fixes.md) in `m3`.

Changes:

1. **`moq-loc` / `@moq/loc` (`rs/moq-loc/src/lib.rs`, `js/loc/src/index.ts`, `js/hang/src/container/`):**
   - Change `rs/moq-loc::encode` to take `&Frame` (supporting `timescale`), symmetric with `decode`.
   - Reshape `@moq/loc` into pure wire `encode` / `decode` matching `rs/moq-loc`, and move the stateful `@moq/hang` `Format` adapter into `js/hang/src/container/loc.ts`.
2. **`hang` / `@moq/hang` (`rs/hang/`, `rs/moq-mux/src/catalog/hang/`, `js/hang/`):**
   - Keep `hang::Catalog::subscribe` `async`, mirroring `moq_mux::catalog::Subscribing` (create `Consumer::new(track.clone(), ...)` first so the subscription starts immediately, then resolve `track.info().await?` before returning `Consumer`), so a refused or missing catalog fails on subscribe without paying an extra round trip.
   - Replace the `u64::MAX` / `2 ** 64` saturation sentinel in `health::bitrate()` (`rs/hang/src/health.rs`, `js/hang/src/health.ts`) with `Option<u64>` / `number | undefined`.
   - Make `hang::catalog::Clock::wall` private (validated via constructor/setter).
   - Move `CatalogExt` and `Extra` (and reserved-key checks) from `moq-mux` into `hang` so `moq-mux` stops duplicating `hang`'s reserved keys.
   - In `js/hang`: delete dead `TrackSchema`/`Track` (`catalog/track.ts`), stop re-exporting internal schema helpers (`u8Schema`, `u53Schema`, `hex`, `path`) from `catalog/index.ts`, align `Catalog.track` argument order with Rust `Reference::track`, and replace raw millisecond `number`s in `stats.ts`/`echo.ts`/`Health.interval` with `@moq/clock` `Duration`.
3. **`moq-json` / `@moq/json` (`rs/moq-json/`, `js/json/`):**
   - Change `window::Config::checkpoint_records` to `Option<NonZeroUsize>` (removing panicking `assert!`), and add `demand()` to `window::Finished`.
   - In `js/json`: remove internal `diff`, `merge`, `deepEqual`, `Diff`, and `next` from package root; add `abort()` to `Snapshot.Producer` and `Stream.Producer`, `close()` to `Stream.Consumer` and `Window.Consumer`, `schema` to `Window.Consumer.Config`, and `end`/`range` on `Window.{Producer,Consumer,Decoder}`.
4. **`moq-archive` (`rs/moq-archive/src/`):**
   - Change `Info::timescale` from `Option<u64>` to `Option<moq_net::Timescale>`, mark `Info` `#[non_exhaustive]`, and store `moq_net::Error` in `Error::Moq` instead of a flattened `String`.

Public API: breaking in `moq-loc`, `@moq/loc`, `hang`, `@moq/hang`, `moq-json`, `@moq/json`, and `moq-archive` (additive MSF/hang items live in `m3`). Wire: none.

## Related

- [Non-breaking Rust and FFI fixes from the pre-0.22 API audit](/quest/m3/api-audit-rust-and-ffi-fixes.md) - `moq-msf` serialize panic, `Projection`/`AudioConfig` checks, `moq-archive` `NotFound`
- [Non-breaking JS fixes from the pre-0.22 API audit](/quest/m3/api-audit-js-fixes.md) - `js/loc` `BigInt` overflow
- [Reconcile hang-04 catalog validation and codec parsing edge cases](/quest/m3/hang04-validation-parity.md) - `Catalog::from_str` `check_renditions()`
