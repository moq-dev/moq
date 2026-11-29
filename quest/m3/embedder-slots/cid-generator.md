# [M] Composable CidGenerator across moq-quic, moq-tokio, moq-uring, and moq-relay

## Goal

`moq-quic` exposes an ergonomic `CidGenerator` trait (taking `&self`, returning
`bool` from `validate`, defaulting `cid_lifetime` to `None`, dropping the empty
`InvalidCid` error struct, and offering a standalone `ShardCid` implementation
for `moq-sock::shard`'s layout), re-exported together with `ConnectionId` and
`ShardCid` from `moq-tokio`, `moq-uring`, and `moq-relay`. Embedders can
configure a per-listener or per-worker `Arc<dyn CidGenerator>` (for example,
wrapping `ShardCid` to register every server-issued CID in an external BPF
steering map) on single-socket tokio listeners, multi-worker tokio listeners,
`io_uring` workers, and `--cluster-listen`. Combining a custom `CidGenerator`
with `listen.lb.id` fails loud at startup. Proven by tests on both tokio and
`io_uring` verifying a wrapping generator observes every issued server CID and
produces valid shard-encoded CIDs on both `--listen` and `--cluster-listen`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ clean up `moq-quic`'s trait
directly and re-export it across `moq-tokio`, `moq-uring`, and `moq-relay`,
covering both tokio and `io_uring` backends (rejected: wrapping behind a
separate `moq-tokio`-only trait; exposing only a narrow shard config plus
`on_cid` callback).

- **Trait cleanup in `moq-quic` (`rs/moq-quic/src/cid_generator.rs`)**:
  - Rename `ConnectionIdGenerator` -> `CidGenerator` and switch
    `generate(&self) -> ConnectionId` to `&self` so callers pass
    `Arc<dyn CidGenerator>` directly without `Arc<dyn Fn() -> Box<...>>`
    factory closures (interior mutability or thread-local RNG handles state
    inside the generator, and one shared observing wrapper can hold an `Arc` to
    external router state cleanly across workers).
  - Change `validate(&self, cid: &ConnectionId) -> bool` and delete the empty
    `InvalidCid` struct.
  - Default `cid_lifetime(&self) -> Option<Duration>` to `None` and keep
    `cid_len(&self) -> usize` and `entropy_bits(&self) -> u32` (defaulting to
    `cid_len * 8`).
  - Provide a clean `ShardCid` struct (wrapping `moq-sock::shard`'s slot byte 0
    and marker bits, plus generation count) so embedders can compose custom
    observing wrappers around `ShardCid` without reimplementing the shard
    format.
  - Document the trait change in `rs/moq-quic/README.md` per `CONTRIBUTING.md`'s
    fork policy.
- **Re-exports and wiring**:
  - Re-export `CidGenerator`, `ConnectionId`, and `ShardCid` in `moq-tokio`,
    `moq-uring`, and `moq-relay`.
  - Allow `moq_tokio::server::Config`, `moq_uring::quic::server::Config`, and
    `moq_relay::Relay` (for both `--listen` and `--cluster-listen`, and via a
    per-worker callback `Fn(u16) -> Arc<dyn CidGenerator>` when multi-worker
    tokio or `io_uring` workers are enabled) to accept a custom generator.
  - Refuse combining a custom `CidGenerator` with `listen.lb.id` (or
    `moq-sock::shard` auto-generation when an explicit generator is given) with
    a loud configuration error so one source always owns CID generation.
- **Release timing**: breaking API change to `moq-quic`'s `ConnectionIdGenerator`
  trait (`m3` until the `0.22.0` cut, sorting into the next cycle's API-break
  phase per `/quest/README.md`; include the migration note in the PR's
  `## Impact`).
- **Tests**: unit and integration tests on both tokio (single-socket,
  multi-worker, and `--cluster-listen`) and `io_uring` workers (Linux)
  verifying a wrapper around `ShardCid` receives every server-issued CID on
  handshake, preserves `validate()` / `entropy_bits()`, and rejects conflicting
  `listen.lb.id` configuration.
