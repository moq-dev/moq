# [M] Composable CidGenerator across moq-quic, moq-tokio, moq-uring, and moq-relay

## Goal

`moq-quic` improves `ConnectionIdGenerator` into an ergonomic `CidGenerator`
trait (taking `&self` instead of `&mut self`, returning `bool` from `validate`,
defaulting `cid_lifetime` to `None`, dropping the empty `InvalidCid` error
struct and the `endpoint::CidGenerator` factory-closure alias, and keeping
`RandomConnectionIdGenerator::set_shard` / `set_generations` as the single
shard CID encoder), re-exported together with `ConnectionId` and
`RandomConnectionIdGenerator` from `moq-tokio`, `moq-uring`, and `moq-relay`.
Embedders can configure a per-listener `Arc<dyn CidGenerator>` or a per-worker
`Fn(u16) -> Arc<dyn CidGenerator>` callback (for example, wrapping
`RandomConnectionIdGenerator::set_shard` to register every server-issued CID in
an external BPF steering map) on single-socket tokio listeners, multi-worker
tokio listeners, `io_uring` workers (with `grease_quic_bit = false` whenever a
custom generator is supplied, matching tokio), and `--cluster-listen`.
Combining a custom `CidGenerator` with `listen.lb.id` fails loud at startup.
Proven by tests on both tokio and `io_uring` verifying a wrapping generator
observes every issued server CID, produces valid shard-encoded CIDs on both
`--listen` and `--cluster-listen`, and keeps QUIC-bit greasing disabled on
`io_uring`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ clean up `moq-quic`'s trait
directly and re-export it across `moq-tokio`, `moq-uring`, and `moq-relay`,
covering both tokio and `io_uring` backends (rejected: wrapping behind a
separate `moq-tokio`-only trait; exposing only a narrow shard config plus
`on_cid` callback; leaving `&mut self` + `InvalidCid` + factory-closure
boilerplate unchanged).

- **Trait cleanup in `moq-quic` (`rs/moq-quic/src/cid_generator.rs`,
  `rs/moq-quic/src/config/endpoint.rs`)**:
  - Rename `ConnectionIdGenerator` -> `CidGenerator` and switch
    `generate(&self) -> ConnectionId` to `&self` so callers pass
    `Arc<dyn CidGenerator>` directly without `Arc<dyn Fn() -> Box<...>>`
    factory closures (delete the old `endpoint::CidGenerator` factory type
    alias in `rs/moq-quic/src/config/endpoint.rs` so the trait name has no
    clash, and store `Option<Arc<dyn CidGenerator>>` on `EndpointConfig`).
  - Change `validate(&self, cid: &ConnectionId) -> bool` and delete the empty
    `InvalidCid` struct.
  - Default `cid_lifetime(&self) -> Option<Duration>` to `None` and keep
    `cid_len(&self) -> usize` and `entropy_bits(&self) -> u32` (defaulting to
    `cid_len * 8`).
  - Keep `RandomConnectionIdGenerator::set_shard` / `set_generations` as the
    **single** shard CID implementation (no duplicate `ShardCid` encoder that
    could drift from `moq-sock::shard`). Embedders wrap a configured
    `RandomConnectionIdGenerator` inside their own `CidGenerator` impl to
    observe issued CIDs without duplicating shard encoding.
  - Document the trait change in `rs/moq-quic/README.md` per `CONTRIBUTING.md`'s
    fork policy.
- **Re-exports and wiring**:
  - Re-export `CidGenerator`, `ConnectionId`, and `RandomConnectionIdGenerator`
    in `moq-tokio`, `moq-uring`, and `moq-relay`.
  - Allow `moq_tokio::server::Config`, `moq_uring::quic::server::Config`, and
    `moq_relay::Relay` (for both `--listen` and `--cluster-listen`, and via one
    per-worker callback `Fn(u16) -> Arc<dyn CidGenerator>` when multi-worker
    tokio or `io_uring` workers are enabled) to accept a custom generator.
  - Turn `grease_quic_bit = false` in `moq-uring` (`rs/moq-uring/src/quic/driver/mod.rs`)
    whenever a custom `CidGenerator` (or externally bound worker socket) is
    used, matching `moq-tokio` so external short-header steering filters can
    always rely on the QUIC fixed bit.
  - Refuse combining a custom `CidGenerator` with `listen.lb.id` (or automatic
    `moq-sock::shard` generation when an explicit generator is given) with a
    loud configuration error so one source always owns CID generation.
- **Release timing**: breaking API change to `moq-quic`'s `ConnectionIdGenerator`
  trait (`m3` until the `0.22.0` cut, sorting into the next cycle's API-break
  phase per `/quest/README.md`; include the migration note in the PR's
  `## Impact`).
- **Tests**: unit and integration tests on both tokio (single-socket,
  multi-worker, and `--cluster-listen`) and `io_uring` workers (Linux)
  verifying a wrapper around `RandomConnectionIdGenerator::set_shard` receives
  every server-issued CID on handshake, preserves `validate()` /
  `entropy_bits()`, keeps `grease_quic_bit` disabled on `io_uring`, and rejects
  conflicting `listen.lb.id` configuration.
