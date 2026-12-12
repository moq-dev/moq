# [M] Per-session, per-track egress stats in moq-net

## Goal

`moq_net::stats::Session` reports the tracks it serves its peer and each track's egress counts (`Session::tracks()` and `Session::track(&Path, &str) -> Option<TrackEntry>` with nested `TrackEntry.egress: TrackTraffic` covering both stream and datagram tracks), verified with fanout benchmarks and a real-QUIC loopback test in `moq-tokio`.

## Plan

Consumer: embedders and server applications serving multiple sessions from one publisher that need per-session dashboards and per-track egress accounting (requested in [moq-dev/moq#11358](https://github.com/moq-dev/moq/issues/11358) and [moq-dev/moq#11070](https://github.com/moq-dev/moq/pull/11070)).

Settled 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11358](https://github.com/moq-dev/moq/issues/11358) after `quest advise` on [moq-dev/moq#11070](https://github.com/moq-dev/moq/pull/11070)):
- ✅ Keep per-session track stats Rust-only on `moq_net::stats::Session` with the revised nested API (`track(&Path, &str) -> Option<TrackEntry>` plus `tracks() -> Vec<TrackEntry>`, `TrackEntry { path, name, egress: TrackTraffic }`, `TrackTraffic { subscriptions, bytes, frames, groups, datagrams }`), include datagram track narrowing, use a single flat session track map with zero-alloc lookup, sweep fanout benchmarks, and add one real-QUIC loopback test (rejected: PR #11070's flat `carries()` + `sent: Content` stream-only shape; moving per-track stats onto `moq_net::Session` across `@moq/net` and `moq-ffi`; declining per-track stats).

Neither `@moq/net` nor `moq-ffi` exposes `stats::Registry` / `stats::Session` today (only transport-level `session::Stats`), so keeping this on `moq_net::stats::Session` preserves the clean boundary between transport telemetry and model-layer accounting.

Implementation guidance (the core scope-narrowing and single-pointer meter design from [moq-dev/moq#11070](https://github.com/moq-dev/moq/pull/11070) keeps `size_of::<Meter>()` and `group::Consumer` unchanged; build against `main` and credit `#11070` if carrying its commits):
1. **Public API (`rs/moq-net/src/stats.rs`)**: add `Session::tracks(&self) -> Vec<TrackEntry>` and `Session::track(&self, path: &Path, name: &str) -> Option<TrackEntry>`, with `#[non_exhaustive]` `TrackEntry { pub path: Path, pub name: Arc<str>, pub egress: TrackTraffic }` and `TrackTraffic { pub subscriptions: u64, pub bytes: u64, pub frames: u64, pub groups: u64, pub datagrams: u64 }`. Leave `stats::Content` dedicated to `Traffic::stale` so `TrackEntry` stays additive for future `ingress: TrackTraffic` and handles datagrams cleanly. Keep per-track rows off `Registry::report` / `Registry::snapshot` so relay published stats gain no per-track cardinality.
2. **Scope narrowing (`rs/moq-net`)**: narrow egress broadcast lookups to the track name for both stream tracks and datagram tracks (`broadcast::Consumer::track`, `datagrams`, `datagrams_live`). Ensure metadata-only subscriptions (`track_meta`) do not inflate payload `egress.subscriptions`, avoid listing phantom zero-subscription/zero-byte entries from bare `TRACK_INFO` holds or unanswered lookups, and count active datagram consumers without changing `TierCounters` viewer counts or counting passive observers. Stream and datagram tracks sharing `(path, name)` fold into one row.
3. **Storage and hot path**: store per-session tracked entries in a single flat `HashMap<(Path, Arc<str>), Weak<...>>` with a borrowed lookup key so `Session::track(&path, name)` allocates nothing; keep untagged and ingress-only sessions zero-overhead.
4. **Benchmarks**: add narrowed-track write benchmarks in `rs/moq-net/benches/stats.rs` and tagged-session fanout/churn sweeps over `sessions x tracks` (including sequential `FETCH` churn). If always-on overhead on `--stats-enabled` relays is measurable, gate collection behind an explicit `stats::Config` opt-in; otherwise keep it always-on and record the benchmark numbers in the PR.
5. **Tests**: cover `Session::track()`, `Session::tracks()`, stream and datagram tracks across supported versions, `FETCH`, `track_meta`, `TRACK_INFO` holds, and unsubscribe/resubscribe lifecycle in `moq-net` unit and integration tests, plus one real-QUIC loopback test in `rs/moq-tokio/tests/integration/` verifying `Request::with_stats`, ACK-gated `track.egress` counters, and reset-before-ACK exclusion.

Public API: additive on `moq_net::stats` (`Session::tracks`, `Session::track`, `TrackEntry`, `TrackTraffic`). Wire: none.

## Closes

- [#11358](https://github.com/moq-dev/moq/issues/11358)
