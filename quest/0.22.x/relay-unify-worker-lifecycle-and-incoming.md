# [M] Unify moq-relay worker lifecycles, uring stop signal, and Incoming/Handshake adapters

## Goal

Collapse parallel Tokio vs `io_uring` worker state in `moq-relay`'s `Relay`/`Teardown` into unified internal enums, replace `uring.rs`'s hand-rolled atomic-waker `Stop` primitive with `kio`, and deduplicate `Incoming`/`Handshake`/`Linking` adapter boilerplate across `rs/moq-relay/src/incoming.rs` and `rs/moq-relay/src/uring.rs` while enforcing `Linking` admission ordering at compile time.

Non-goals: any public API, CLI, config, or wire change (`just api-diff --deny` passes); touching `moq_relay::Config`'s programmatic hooks (covered by `/quest/0.23/relay-programmatic-builder.md`); unifying the `moq-tokio` and `moq-uring` transport crates themselves (covered by `/quest/0.24/quic-sansio-driver.md`).

## Plan

Inside `moq-relay`, adding `io_uring` workers left two mutually exclusive `Option` fields (`workers` and `#[cfg(uring)] uring`) duplicated across setup, metrics, and teardown, a custom lock+waker stop primitive, and near-identical `Incoming`/`Handshake`/`Linking` trait implementations that have to be updated in lockstep whenever a `moq_net::server::Handshake` hook or `kixel::Terms` rule changes.

1. **Collapse `Relay` and `Teardown` worker slots into single enums** (`rs/moq-relay/src/relay.rs:107-118,226-290,415-465,730-1055`):
   - Replace `workers: Option<moq_tokio::worker::Workers>` and `#[cfg(uring)] uring: Option<crate::uring::Workers>` on `Relay` with `quic_workers: QuicWorkers` (`enum QuicWorkers { Shared, Tokio(moq_tokio::worker::Workers), #[cfg(uring)] Uring(crate::uring::Workers) }`), giving it methods for `local_addr()`, `certificates()`, `owns_quic()`, `register_metrics(...)`, and `spawn(...) -> anyhow::Result<SpawnedWorkers>`.
   - Replace the paired `workers: Option<moq_tokio::worker::Group>` and `#[cfg(uring)] uring: Option<crate::uring::Spawned>` on `Teardown` (`relay.rs:1021-1028`) with `SpawnedWorkers` (`None | Tokio(Group) | #[cfg(uring)] Uring(Spawned)`) with a single `shutdown()` method, isolating `#[cfg(uring)]` inside those two enums instead of spreading `#[cfg(uring)]` gates across seven sites in `relay.rs`.
2. **Replace hand-rolled `uring::Stop` with `kio`** (`rs/moq-relay/src/uring.rs:40-62,560-575`):
   - Delete `struct Stop { stopped: AtomicBool, waker: Mutex<Option<Waker>> }` and its manual `poll_fn` / `PoisonError` wake protocol; replace it with `kio::Producer<bool>` / `kio::Consumer<bool>` (matching `rs/AGENTS.md` and `REVIEW.md -> State`), checking the consumer directly in `run_worker` (`uring.rs:568`) and awaiting it in the worker stop future.
3. **Deduplicate `Incoming`, `Handshake`, and `Linking` adapters and make admission-before-`ok` structural** (`rs/moq-relay/src/incoming.rs:43-440`, `rs/moq-relay/src/uring.rs:905-1135`, `rs/moq-relay/src/connection.rs`):
   - Add an associated `type Prepared` on `pub(crate) trait Incoming` so `prepare(self, admitted: Scoped) -> Result<(Self::Prepared, auth::Lease)>` and `ok(prepared: Self::Prepared, lease: auth::Lease)` enforce admission ordering in the type system. For `incoming::Linking` (`incoming.rs:256-322`) and `uring::Linking` (`uring.rs:1032-1122`), set `type Prepared = (Self, Terms)` (or wrap the inner request + `Terms`), deleting `terms: Option<Terms>` and both runtime `.context("a link answered before it was admitted")?` checks (`incoming.rs:316`, `uring.rs:1103`).
   - Collapse the nine-method `impl Handshake` passthrough boilerplate on `Accepted` (`incoming.rs:384-440`) and `uring::Request` (`uring.rs:978-1025`) by exposing a single crate-private `map_handshake` / `handshake(&self)` + `handshake_mut(&mut self)` seam on `Handshake` (or passing `&mut moq_net::server::Handshake` through a helper), leaving only `moq_tokio::server::Request` with direct forwarding methods.
   - Extract one `strip_qmux_rates(limits: &mut kuic::Limits, has_qmux: bool)` helper shared by `moq_tokio::server::Request::with_quic_limits` (`incoming.rs:195-202`) and `incoming::Linking::with_quic_limits` (`incoming.rs:297-304`), and share the `kixel::Terms::new(admitted)` prepare helper between `incoming::Linking` and `uring::Linking`.

Verify:

- Run `just check` and `moq-relay` unit/integration tests covering shared runtime, Tokio workers, `io_uring` workers (on Linux with `uring` cfg), and kixel link handshakes.
- Run `just api-diff --deny --changed=origin/main` to confirm zero public API change.

Public API: none. Wire: none.

## Related

- [Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth](/quest/0.23/relay-programmatic-builder.md) - `0.23` public config simplification for `moq-relay`
- [Unify QUIC sans-IO driver across moq-tokio and moq-uring](/quest/0.24/quic-sansio-driver.md) - longer-term transport-layer unification
