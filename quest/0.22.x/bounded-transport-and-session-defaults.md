# [M] Give lower-layer transport, session, and cache configs finite safe defaults

## Goal

Four lower-layer configuration structs that currently default to unbounded memory or infinite waits adopt finite safe defaults with explicit opt-out: `kuic::Limits::receive_window` (4 MiB), `moq-uring` `handshake::Config::timeout` (30s), `moq-net` `session::Limits::live_edges` (256 MiB), and `moq-relay` `cluster::Options::cache` (governed 10% headroom pool).

Non-goals: changing public struct field types, breaking callers that explicitly opt into unlimited/custom values, or changing `kixel-net` `Goaway::timeout` (since `Goaway::new()`/`redirect()` are also used on `moq-lite`/`ietf` receive paths where no timeout was sent and on `reconnect.rs`'s intentional no-deadline handover).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit, revised on review):
- ✅ Give all four lower-layer defaults finite safe bounds with explicit opt-out, dropping `kixel-net` `Goaway::timeout` because `Goaway` is shared with receive paths and no-deadline handovers while production senders wanting deadlines already pass `.with_timeout(Some(...))` (rejected: splitting/changing `Goaway`'s type in `0.23`; leaving lower layers unbounded).

Steps:
- `rs/kuic/src/limits.rs` & `rs/kuic/src/config/transport/mod.rs`: when `Limits::receive_window` is `None`, default the connection receive window to `4 MiB` instead of unlimited (aligning with `moq-tokio` and `moq-uring`, and matching `stream_receive_window` / `send_window` which are already finite when `None`). Update `rs/moq-tokio/src/quic.rs` doc comments noting the old divergence.
- `rs/moq-uring/src/quic/handshake.rs`: default `handshake::Config::timeout` to `Some(Duration::from_secs(30))` (matching `moq-net::Server` and `moq-tokio::listen::Config`), with explicit `None` disabling the total handshake deadline.
- `rs/moq-net/src/session.rs`: default `session::Limits::live_edges` to `Some(256 << 20)` (256 MiB, matching `moq-relay`'s client default and the other bounded `Limits` fields), with explicit `None` opting out (ensure relay peer limits still explicitly pass `None` where intended).
- `rs/moq-relay/src/cluster.rs`: when `cluster::Options::cache` is `None`, construct the governed default pool (`cache::Config::default()`: 10% headroom governor + standard idle window) instead of an unbounded pool; keep an explicit unbounded pool constructor (`cache::Cache::unbounded()` or equivalent) for callers/tests that want no byte cap.
- Add behavioral tests where the default alters runtime behavior (e.g., `Cluster::new(Options::default())` enforcing the governed cache pool and `moq-uring` timing out a stalled handshake by default).

Public API: default value changes only (no struct field type or signature breaks). Wire: none.
