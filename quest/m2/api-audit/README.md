# Pre-0.22 public API audit fixes

## Goal

Every breaking public API shape fix, cross-language mismatch, and leaky or misnamed export approved in the pre-`0.22.0` API audit lands across Rust, TypeScript, `moq-ffi`, `libmoq`, and all language bindings before `main` cuts into `release`, while non-breaking bug and validation fixes ship in `m3`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` full-codebase API audit):

- ✅ Plan breaking API changes in `m2` and non-breaking bug or validation fixes in `m3` (rejected: `m2` breaking only; only high-severity foot-guns in `m2`; Drop).
- ✅ Keep `MoqTrackInfo.max_age` and `MoqDelay.max` as `Option<Duration>` where `None` means unlimited (rejected: replacing with an explicit enum).
- ✅ Defer splitting `moq-tokio`'s binary/ops scaffolding (`cli`, `jemalloc`, `panic`, `watch`, `secret`) into an internal crate to [moq-tokio-bin-split](/quest/m3/moq-tokio-bin-split.md) in `m3` (rejected: splitting before `0.22.0`).
- Existing quests already own overlapping work and are not duplicated here: [api-review](/quest/m3/release/api-review.md), [grant-alias-delete](/quest/m4/grant-alias-delete.md), [ffi-exporter](/quest/m3/ffi-exporter.md), [serve-session-errors](/quest/m3/serve-session-errors.md), [obs-and-dart-polish](/quest/m3/obs-and-dart-polish.md), [error-matches](/quest/m3/error-matches.md), [hang04-validation-parity](/quest/m3/hang04-validation-parity.md), [wire-and-transport-polish](/quest/m3/wire-and-transport-polish.md), and [js-media-edge-cases](/quest/m3/js-media-edge-cases.md).

Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of the pre-`0.22.0` API audit and `release` -> `main` audit in [BREAKING.md](/BREAKING.md)):

- ✅ Reconcile contested pre-`0.22.0` audit items in `m2` and leave per-package `MIGRATE.md` generation to the release cut (rejected: staging per-package `MIGRATE.md` early; Drop).
- ✅ Take `moq_net::frame::Frame` across Rust group/frame writes and rename `Frame::arrived()` to `Frame::created()` in [moq-dev/moq#9967](https://github.com/moq-dev/moq/pull/9967) (rejected: keeping `(ts, data)`; keeping `arrived()`).
- ✅ Rename `kio::UncountedProducer` / `UncountedConsumer` to `ProducerPassive` / `ConsumerPassive` (landed in [moq-dev/moq#9964](https://github.com/moq-dev/moq/pull/9964); rejected: keeping `Uncounted*`; `ProducerWatch`/`ConsumerWatch`; `ProducerIdle`/`ConsumerIdle`; `ProducerWeak`/`ConsumerWeak`).
- ✅ Revert `@moq/obs` `bitrateBps` to `bitrate` (in bps) and remove `@moq/signals/react` (keeping `@moq/signals/dom` and `@moq/signals/solid` removed so `@moq/signals` is framework-free) in [moq-dev/moq#9956](https://github.com/moq-dev/moq/pull/9956) (rejected: keeping `bitrateBps`; restoring `@moq/signals/dom` or `@moq/signals/solid`).
- ✅ Keep `libmoq` additive-only before `moq-c` replaces it: drop the callback swap and `moq_session_request_reject` ABI break in [moq-dev/moq#9922](https://github.com/moq-dev/moq/pull/9922) and skip `libmoq` in [moq-dev/moq#9970](https://github.com/moq-dev/moq/pull/9970) (rejected: dropping only the callback swap; keeping full `libmoq` ABI breaks).
- ✅ Keep `MoqClient::connect`, `hang::Catalog::subscribe`, and `MoqMediaCatalogConsumer::subscribe` async, with both catalog subscribes resolving track info after starting the consumer (mirroring `moq_mux::catalog::Subscribing`), revising ffi-and-bindings ([moq-dev/moq#9920](https://github.com/moq-dev/moq/pull/9920)) and [moq-dev/moq#9924](https://github.com/moq-dev/moq/pull/9924) (rejected: making `connect` sync; making catalog subscribes sync).
- ✅ Keep `moq-relay::internal`, keep `--max-delay` separate from `--delay`, and keep bare `--listen`/`--connect` on gateway subcommands in [moq-dev/moq#9930](https://github.com/moq-dev/moq/pull/9930) (rejected: prefixing gateway flags `--<proto>-*`; keeping `#9930` as written).
- ✅ Keep `until()` in `@moq/clock` (fixing it to reject with `Unsettled` or return a discriminated result, preserving `moq.pro`'s soak caller) in [net-and-clock](/quest/m2/api-audit/net-and-clock.md) (rejected: moving `until()` out of `@moq/clock`; leaving as-is).
- ✅ Make Rust `Client::connect` and FFI `MoqClient::connect` resolve once the first session is established, with no first-dial retry even for `Dials` (landed in [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979); decided 2026-11-29; rejected: keeping sync `connect` plus `established()`; including JS's reactive `Connection`). This refines the `MoqClient::connect` decision above: it stays async and now waits for the first session.
- ✅ Check in [BREAKING.md](/BREAKING.md) and track the Rust `Sync` auto-trait losses in [migrate-audit](/quest/m3/release/migrate-audit.md) (rejected: deleting `BREAKING.md`; filing a separate `m2` quest for `Sync`).

## Related

- [API shape review before the cut](/quest/m3/release/api-review.md) - recurring post-m2 API shape gate
- [Non-breaking Rust and FFI fixes from the pre-0.22 API audit](/quest/m3/api-audit-rust-and-ffi-fixes.md) - non-breaking Rust, FFI, and C++ fixes from the same audit
- [Non-breaking JS fixes from the pre-0.22 API audit](/quest/m3/api-audit-js-fixes.md) - non-breaking TypeScript and browser fixes from the same audit
- [Split moq-tokio binary scaffolding into an internal crate](/quest/m3/moq-tokio-bin-split.md) - deferred moq-tokio split
