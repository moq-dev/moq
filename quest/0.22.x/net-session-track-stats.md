# [M] Per-session, per-track egress stats in moq-net

## Goal

`moq_net::stats::Session` reports the tracks it serves its peer and each track's egress counts (`Session::tracks()` and `Session::track(&Path, &str) -> Option<TrackEntry>` with nested `TrackEntry.egress: TrackTraffic` covering both stream and datagram tracks), verified with fanout benchmarks and a real-QUIC loopback test in `moq-tokio`.

## Plan

Settled 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11358](https://github.com/moq-dev/moq/issues/11358) after `quest advise` on [moq-dev/moq#11070](https://github.com/moq-dev/moq/pull/11070)):
- ✅ Keep per-session track stats Rust-only on `moq_net::stats::Session` with the revised nested API (`track(&Path, &str) -> Option<TrackEntry>` plus `tracks() -> Vec<TrackEntry>`, `TrackEntry { path, name, egress: TrackTraffic }`, `TrackTraffic { subscriptions, bytes, frames, groups, datagrams }`), include datagram track narrowing, flatten the session track map, sweep fanout benchmarks, and add one real-QUIC loopback test (rejected: PR #11070's flat `carries()` + `sent: Content` stream-only shape; moving per-track stats onto `moq_net::Session` across `@moq/net` and `moq-ffi`; declining per-track stats).

Neither `@moq/net` nor `moq-ffi` exposes `stats::Registry` / `stats::Session` today (only transport-level `session::Stats`), so keeping this on `moq_net::stats::Session` preserves the clean boundary between transport telemetry and model-layer accounting.

Implementation guidance (build on/credit [moq-dev/moq#11070](https://github.com/moq-dev/moq/pull/11070)'s `Account` pointer-sharing mechanism, which keeps `size_of::<Meter>()` and `group::Consumer` unchanged):
1. **Public API (`rs/moq-net/src/stats.rs`)**: add `Session::tracks(&self) -> Vec<TrackEntry>` and `Session::track(&self, path: &Path, name: &str) -> Option<TrackEntry>` (replacing `carries`), with `#[non_exhaustive]` `TrackEntry { pub path: Path, pub name: Arc<str>, pub egress: TrackTraffic }` and `TrackTraffic { pub subscriptions: u64, pub bytes: u64, pub frames: u64, pub groups: u64, pub datagrams: u64 }`. Leave `stats::Content` dedicated to `Traffic::stale` so `TrackEntry` stays additive for future `ingress: TrackTraffic` and handles datagrams cleanly. Keep these off `Registry::report` / `Registry::snapshot` so relay published stats gain no per-track cardinality.
2. **Narrowing semantics (`rs/moq-net/src/model/broadcast.rs`, `track.rs`)**: ensure metadata-only subscriptions (`track_meta`, `meta = true`) do not inflate payload `egress.subscriptions`, and avoid listing phantom zero-subscription/zero-byte entries from bare `TRACK_INFO` holds (`TrackInfoServe`) or unanswered failed lookups.
3. **Datagram tracks (`rs/moq-net/src/model/broadcast.rs`, `stats.rs`)**: narrow `broadcast::Consumer::datagrams` / `datagrams_live`, update `Meter::datagram` to bump `track.egress.datagrams` and `track.egress.bytes`, and count active (`priority.is_some()`) datagram consumers without changing `TierCounters` viewer counts or counting passive `HeldDatagrams` observers. Document that stream and datagram tracks sharing `(path, name)` fold into one row.
4. **Data structure and hot path (`rs/moq-net/src/stats.rs`)**: flatten `SessionInner::tracks` from nested `HashMap`s to a single `HashMap<(Path, Arc<str>), Weak<Account>>` with a borrowed lookup key so `Session::track(&path, name)` allocates nothing; eliminate redundant `resolved` locking in `Scope::track`; keep untagged and ingress-only sessions zero-overhead.
5. **Benchmarks**: add narrowed-track write benchmarks in `rs/moq-net/benches/stats.rs` and tagged-session fanout/churn sweeps over `sessions x tracks` (including sequential `FETCH` churn). If always-on overhead on `--stats-enabled` relays is measurable, gate collection behind an explicit `stats::Config` opt-in; otherwise keep it always-on and record the benchmark numbers in the PR.
6. **Tests**: cover `Session::track()`, `Session::tracks()`, datagram tracks across supported versions, `FETCH`, `track_meta`, `TRACK_INFO` holds, and unsubscribe/resubscribe counter resets in `rs/moq-net/src/stats/tests.rs` and `rs/moq-net/tests/integration/egress_stats.rs`, plus one real-QUIC loopback test in `rs/moq-tokio/tests/integration/` verifying `Request::with_stats`, ACK-gated `track.egress` counters, and reset-before-ACK exclusion.

Public API: additive on `moq_net::stats` (`Session::tracks`, `Session::track`, `TrackEntry`, `TrackTraffic`). Wire: none.

## Closes

- [#11358](https://github.com/moq-dev/moq/issues/11358)
