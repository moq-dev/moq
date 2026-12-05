# [M] Fix relay zero-bound configs, split moq-tokio connect::Config, and fix moq-uring metrics/Histogram

## Goal

Remove contradictory `"0"`-means-unbounded config keys in `moq-relay`, split `moq-tokio`'s `connect::Config` into dial template plus target, trim accidental `moq-tokio` exports, add `#[non_exhaustive]` fences across `moq-tokio`/`moq-relay`, and clean up `moq-uring`'s `Config::clone()` and fixed-length `Histogram` arrays before `0.22.0` publishes them.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ land all `moq-relay`, `moq-tokio`, and `moq-uring` breaking fixes in `m2` and keep `moq-uring` on the shared `0.22.0` version line (rejected: deferring `moq-tokio` `connect::Config` split; leaks/fences only; exempting `moq-uring` in `version.json`; deferring all to `m3`). Keep `rs/moq-tokio/src/cli/bound.rs`'s `ZERO_PARSED` migration warning untouched for `0.22.0` (it is a `TODO(next release)` upgrade shim for `0.21 -> 0.22`), and leave the broader binary-scaffolding crate extraction in [moq-tokio-bin-split](/quest/m3/moq-tokio-bin-split.md).

Scope:

1. **`moq-relay` (`rs/moq-relay`):**
   - Replace contradictory zero-means-unbounded settings (`cache.headroom = "0"` in `rs/moq-relay/src/cache.rs:40-55` and `limits.{client,peer}.live_edges = 0` in `rs/moq-relay/src/limits.rs:32-87`, which contradict `cache.capacity = "0"` meaning 0 bytes) with a single typed bound parser where `"none"` means unbounded and `0` means zero (matching `moq-tokio`'s `Bound`).
   - Change the peer `live_edges` default in `rs/moq-relay/src/limits.rs:97` from `0` to `none` (unbounded) so relay-to-relay sessions do not get a zero live-edge budget once `0` means zero, and update `doc/bin/relay/config.md:190`.
   - Add `#[non_exhaustive]` on `moq_relay::session::{Filter, Remote, List, Nudged}`.
2. **`moq-tokio` (`rs/moq-tokio`):**
   - Split `connect::Config` into a reusable dial template plus per-target (`url`/`token`) struct so `moq-relay` can drop its `Box::leak` spec surgery and `check_connect()` workaround.
   - Disambiguate `Client::with_token`, `Client::with_tokens`, and `Client::with_dials` (`rs/moq-tokio/src/client.rs:276-298`) onto a clear, non-overlapping builder surface.
   - Cut `Server::serve_publish`, migrating its sole caller at `rs/moq-cli/src/complete.rs:440` onto the standard publish/accept path. Keep `deprecated()` public (required by `rs/AGENTS.md:21` and called by `moq-relay`, `moq-cli`, `moq-bench`, and `moq-boy`) and keep `websocket::Listener` public alongside public field `server::Config.websocket` (`rs/moq-tokio/src/server.rs:182`).
   - Add `#[non_exhaustive]` on `moq_tokio::listen::{Resolved, LoadBalancer}` (`listen.rs:276,1033`) and `moq_tokio::connection::{Phase, Observation}`.
3. **`moq-uring` (`rs/moq-uring`):**
   - Stop implementing `Clone` on `moq_uring::Config` (`rs/moq-uring/src/worker.rs:104-113`) if fresh-metrics cloning is surprising (never share `Metrics` across cloned configs via `Arc`, since `worker.rs:80-82,106-107` deliberately keeps per-worker metrics separate).
   - Replace fixed-length arrays `moq_uring::metrics::Histogram::{buckets: [u64; 11], BOUNDS: [Option<u64>; 11]}` (`rs/moq-uring/src/metrics.rs:82`) with slice accessors (`&[u64]` / `&[Option<u64>]`) so bucket changes are non-breaking.
4. **`moq-cli` (`rs/moq-cli`):**
   - If `SessionFilter` exposes untyped `Option<String>` fields as public API, type them cleanly (or keep `SessionFilter` internal if binary-only).

Public API: breaking in `moq-relay`, `moq-tokio`, and `moq-uring` (list every config/API migration in `## Impact`). Wire: none.

## Related

- [Split moq-tokio binary scaffolding](/quest/m3/moq-tokio-bin-split.md) - deferred post-`0.22.0` binary utility extraction
