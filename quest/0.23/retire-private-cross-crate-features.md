# [M] Retire private features that cross crate boundaries

## Goal

No published crate needs another workspace crate's `_`-prefixed Cargo feature in a normal build. Each seam behind one is either a public API under semver or gone, and a check keeps it that way.

`_` features skip `just api-diff` and tell outside users to expect breaks, but published siblings depend on them through caret ranges. Changing a gated item in a patch release can therefore break an already published `moq-tokio` or `moq-relay`, with no check to catch it.

Non-goals: `_fuzz`, and hooks that only tests, benches, or fuzz targets enable.

## Plan

Decided 2026-12-25 (maintainer): ✅ audit and eliminate the cross-crate `_` features, promoting each needed seam to a real public semver API or removing it, and keep `_fuzz` and strictly test or bench-only hooks (rejected: keeping private features that siblings rely on).

Prefer removing: check first whether the caller can use an existing public API. Otherwise promote the narrowest shape that works, documented and without the feature. Starting point per feature:

| Feature | Enabled in normal builds by | Start from |
|---|---|---|
| `kixel-net/_wire` | `moq-net` | Promote the `identity::wire` constructors and `Node::poll_presented`; replace `Few` with a local type if `moq-net` can |
| `kixel-net/_kixel`, `moq-net/_kixel`, `moq-tokio/_kixel`, `moq-relay/_kixel` | `moq-net`, `moq-tokio`, `moq-relay` | Promote once `kixel-00-wip` becomes the relay default and [relay-kixel-embedder-api](/quest/0.23/relay-kixel-embedder-api.md) renames `Cluster::tunnels()` -> `Cluster::kixel()` |
| `moq-net/_archive` | `moq-archive` | Promote `expire_at`, `store_group`, `store_through`, and the bounded fills (`FillGroups::frame_end` and `accept_bounded`) |
| `moq-net/_relay` | `moq-cli`, `moq-tokio/_relay` | Promote session observation (`observe`, `streams`, `sample`), `origin::Inspection`, and `stats::Changes` as one shape. [origin-scope](/quest/0.23/origin-scope/session.md) deletes `Session::scope` and [dynamic-allocator-lowest](/quest/0.23/dynamic-allocator-lowest.md) deletes `Session::poll_idle_changed` (never promote it) |
| `with_ietf` in `moq-net/_relay` and the `ietf` fields in `moq-tokio/_relay` | `moq-relay` | Never promote: `AGENTS.md` bars public API for IETF-only features. Derive the offer from what only a relay already declares, or delete it |
| `moq-net/_web` | `moq-tokio`, `moq-uring` | Promote `transport::web` |
| `moq-net/_loopback` | `moq-auth`, `moq-relay`, `moq-tokio` | Promote `loopback` |
| `moq-tokio/_relay` (the rest) | `moq-relay` | Promote `jemalloc::run_with_workers` (and split relay-only listen config cleanly per [cli-relay-flag-cleanup](/quest/0.23/cli-relay-flag-cleanup.md)) |
| `moq-tokio/_plugin` | `moq-gst` | Absorbed into `Log::init` by [moq-tokio-log-init-handle](/quest/0.23/moq-tokio-log-init-handle.md) |
| `moq-stats/_relay` | `moq-relay` | Promote `Publisher::hold` |
| `kuic/_quiesce` | `moq-tokio`, `moq-uring` | Delete it if a shipping Chrome has [the close fix](/quest/parked/chromium-close-quiesce.md), else promote it |
| `kuic/_multipath` | none (kuic's benches) | [path-api](/quest/0.23/quic-multipath/path-api.md) deletes it |
| `moq-uring/_probe` | `moq-relay/jemalloc` | Not in the maintainer's list, but the same problem: expose the task count without it |

- Add a check over `cargo metadata` that fails when a published crate's normal or build dependency, or one of its non-`_` features, enables another workspace crate's `_` feature. Exempt only a named list of test-only features (today `moq-stats/bench` and `moq-ffi/testing`).
- Remove the features from `Cargo.toml`, `rs/Cargo.nix`, `sh/rs/select.sh`, `sh/api-diff/`, and the docs that call them private (`doc/bin/relay/cluster.md`, the `kixel-net` README and crate docs).
- List every promoted item with its signature in the PR's Impact, since each becomes a semver promise.

Verify: `just check`, `just rs features`, `just api-diff`, and the new check failing on a reintroduced feature.

Public API: adds the promoted items above; removes the listed features (breaking for anyone who enabled one). Wire: none.

## Required

- [Require an explicit group end on finish](/quest/0.23/group-finish-end.md) - gives the promoted bounded fills a supported way to close a cut copy
- [Enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - settles the wire the `_kixel` features gate
- [Rename Cluster::tunnels() to Cluster::kixel() and expose cohesive relay Kixel embedder API](/quest/0.23/relay-kixel-embedder-api.md) - renames `Cluster::tunnels()` to `Cluster::kixel()` before `_kixel` promotes into semver public API
- [Return the reload handle from moq-tokio Log::init](/quest/0.23/moq-tokio-log-init-handle.md) - absorbs `moq-tokio/_plugin` into unified `Log`
- [Event-driven viewer bitrate tracking for moq --listen encoders](/quest/0.23/dynamic-allocator-lowest.md) - removes `Session::poll_idle_changed` so it is not promoted
- [Rename public test-support Cargo feature to _test across all workspace crates](/quest/0.23/rename-test-support-to-private-test.md) - ensures `_test` stays strictly dev/test-only under the new `cargo metadata` check
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - establishes the final crate boundaries before adding the cross-crate `_` feature gate check

## Related

- [Split the wire engines into moq-wire](/quest/0.23/moq-wire-crate.md) - its wire-metadata hook must be public from the start
- [Close WebTransport sessions without rescanning every stream](/quest/0.24/kuic-quiesce.md) - reworks what `_quiesce` gates
