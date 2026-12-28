# [M] Composable CidGenerator across kuic, moq-tokio, moq-uring, and moq-relay

## Goal

`kuic` improves `ConnectionIdGenerator` into an ergonomic `CidGenerator`
trait (changing `generate_cid(&mut self)` to `generate_cid(&self)`, returning
`bool` from `validate(&self, cid: ConnectionId)`, defaulting `cid_lifetime` to
`None`, dropping the empty `InvalidCid` error struct and the
`endpoint::CidGenerator` factory-closure alias, and keeping
`RandomConnectionIdGenerator::set_shard` / `set_generations` as the single
shard CID encoder), re-exported together with `ConnectionId` and
`RandomConnectionIdGenerator` from `moq-tokio`, `moq-uring`, and `moq-relay`.
Embedders can configure a per-listener `Arc<dyn CidGenerator>` or a per-worker
`Fn(u16, Option<Shard>) -> Arc<dyn CidGenerator>` callback (receiving the
0-based worker index plus `Some(member.shard())` with `(index, count,
generations)` for relay-bound `kuic-sock::shard` groups, including two-generation
handoff groups, and `None` for externally steered worker sockets) so a caller
can wrap `RandomConnectionIdGenerator::set_shard` to observe every
server-issued CID on single-socket tokio listeners, multi-worker tokio
listeners, `io_uring` workers (with `grease_quic_bit = false` whenever a custom
generator is supplied, matching tokio), and `--cluster-listen`. Combining a
custom `CidGenerator` with `listen.lb.id` fails loud at startup. Proven by
tests on both tokio and `io_uring` verifying a wrapping generator observes
every issued server CID, receives the group's `Shard` on relay-bound
multi-worker groups (single- and two-generation) so packets steer to the right
worker, works on both `--listen` and `--cluster-listen`, and keeps QUIC-bit
greasing disabled on `io_uring`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ clean up `kuic`'s trait
directly and re-export it across `moq-tokio`, `moq-uring`, and `moq-relay`,
covering both tokio and `io_uring` backends (rejected: wrapping behind a
separate `moq-tokio`-only trait; exposing only a narrow shard config plus
`on_cid` callback; leaving `&mut self` + `InvalidCid` + factory-closure
boilerplate unchanged).

Decided 2026-12-01 (maintainer, /quest-import of
[#10152](https://github.com/moq-dev/moq/issues/10152)): embedder-only relay
inputs initially rode serde-skipped `Config` fields. **Superseded 2026-12-28
(maintainer, `0.23` audit & roadmap plan):** ✅ wire `moq-relay`'s custom CID
generator hook onto `Relay::builder(config)` from
[relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md) rather
than adding new `#[serde(skip)]` fields onto `moq_relay::Config`, keeping
`moq_relay::Config` pure serializable `PartialEq` data. The same builder
pattern applies to [external sockets](/quest/0.23.x/external-sockets.md) in
`0.23.x`.

Reference implementation: `refs/pull/10136/head`
(`91326a6b109eb0dc0e5ad7587f12702c1eb556e0`, closed draft
[moq-dev/moq#10136](https://github.com/moq-dev/moq/pull/10136); its branch is
deleted). Kept from it, adapted onto `Relay::builder(config)`:

- `moq_tokio::quic::Cids` serves both the per-listener and per-worker forms; a
  shared generator converts in through `From<Arc<dyn CidGenerator>>`.
- On `moq-relay`, attach client and cluster `cids` via `Relay::builder(config)`
  methods rather than `#[serde(skip)]` fields on `moq_relay::Config` (while
  `moq-tokio` and `moq-uring` endpoint configs continue taking `cids`
  programmatically).
- `moq-uring` takes the generator on `quic::endpoint::Config`, beside the other
  endpoint-wide keys (`reset_secret`, `provider`).

Scope:

- **Trait cleanup in `kuic` (`rs/kuic/src/cid_generator.rs`,
  `rs/kuic/src/config/endpoint.rs`)**:
  - Rename `ConnectionIdGenerator` -> `CidGenerator` and switch
    `generate_cid(&mut self) -> ConnectionId` to `generate_cid(&self) -> ConnectionId`
    so callers pass `Arc<dyn CidGenerator>` directly without
    `Arc<dyn Fn() -> Box<...>>` factory closures (delete the old
    `endpoint::CidGenerator` factory type alias in
    `rs/kuic/src/config/endpoint.rs` so the trait name has no clash, and
    store `Option<Arc<dyn CidGenerator>>` on `EndpointConfig`).
  - Change `validate(&self, cid: ConnectionId) -> bool` and delete the empty
    `InvalidCid` struct.
  - Default `cid_lifetime(&self) -> Option<Duration>` to `None` and keep
    `cid_len(&self) -> usize` and `entropy_bits(&self) -> u32` (defaulting to
    `cid_len * 8`).
  - Keep `RandomConnectionIdGenerator::set_shard` / `set_generations` as the
    **single** shard CID implementation (no duplicate `ShardCid` encoder that
    could drift from `kuic-sock::shard`). Embedders wrap a configured
    `RandomConnectionIdGenerator` inside their own `CidGenerator` impl to
    observe issued CIDs without duplicating shard encoding.
  - Document the trait change in `rs/kuic/README.md` per `CONTRIBUTING.md`'s
    fork policy.
  - Coordinate with [reset-token-owner](/quest/0.23/reset-token-owner.md) so
    `CidGenerator::validate` accepts only IDs this endpoint owns now (no
    throwaway additive handoff setter).
- **Re-exports and wiring**:
  - Re-export `CidGenerator`, `ConnectionId`, and `RandomConnectionIdGenerator`
    in `moq-tokio`, `moq-uring`, and `moq-relay`, and re-export
    `kuic_sock::shard::Shard` alongside the worker callback API so callers on
    all platforms can name it cleanly.
  - Let `moq-tokio`, `moq-uring`, and `moq-relay` (for both `--listen` and
    `--cluster-listen`, and via one per-worker callback
    `Fn(u16, Option<Shard>) -> Arc<dyn CidGenerator>` when multi-worker tokio
    or `io_uring` workers are enabled) accept a custom generator through the
    serde-skipped fields above.
  - For relay-bound or handoff-adopted `kuic-sock::shard` groups (`Workers::bind`
    / `Workers::from_group` on tokio, and `crate::uring::Workers::bind` on
    `io_uring`), pass `(member.worker(), Some(member.shard()))` to the
    per-worker callback so the custom generator receives the exact `index`,
    `count`, and `generations` needed to match the CBPF steering filter (even
    when `handoff.supervise` runs two generations). Externally supplied worker
    socket vectors (in `external-sockets.md`) invoke the same callback with
    `(worker_index, None)`.
  - Turn `grease_quic_bit = false` in `moq-uring`
    (`rs/moq-uring/src/quic/driver/mod.rs`) whenever a custom `CidGenerator` is
    used, matching `moq-tokio` so external short-header steering filters can
    always rely on the QUIC fixed bit.
  - Refuse combining a custom `CidGenerator` with `listen.lb.id` with a loud
    configuration error so one source always owns CID generation.
- **Release timing**: breaking API change to `kuic`'s
  `ConnectionIdGenerator` trait, so it waits for `0.23`'s
  `phase = "breaking"`; include the migration note in the PR's `## Impact`.
- **Tests**: unit and integration tests on both tokio (single-socket,
  relay-bound multi-worker including two-generation `Shard`, and
  `--cluster-listen`) and Linux `io_uring` workers (relay-bound multi-worker)
  verifying a wrapper around `RandomConnectionIdGenerator::set_shard` /
  `set_generations` receives every server-issued CID on handshake, routes
  short-header packets to the owning worker without stateless resets, preserves
  `validate()` / `entropy_bits()`, keeps `grease_quic_bit` disabled on
  `io_uring`, and rejects conflicting `listen.lb.id` configuration.

## Required

- [Move moq_relay programmatic hooks onto Relay::builder and type moq_crypto::tls::{Connect, Listen}](/quest/0.23/relay-programmatic-builder.md) - provides `Relay::builder(config)` so `moq-relay`'s CID generator attaches programmatically without `#[serde(skip)]` fields on `Config`

## Closes

- [#10152](https://github.com/moq-dev/moq/issues/10152) - an embedder supplies each QUIC endpoint's CidGenerator
