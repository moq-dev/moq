# [L] Dynamic Allocator::lowest membership for listeners in moq-net and moq-cli

## Goal

`moq-net` supports adding and removing connection allocators at runtime in a `lowest` combination with the same per-track audience isolation and probing semantics as static `Allocator::lowest`, and `moq-cli --listen` wires each inbound publishing session directly onto it (replacing `rs/moq-cli/src/inbound.rs` and deleting the temporary `Session::poll_idle_changed` shim). An idle or unrelated slow viewer (for example, a congested viewer reading only audio) no longer caps unrelated tracks such as video read by faster viewers, and `--listen` matches `--connect` fan-out behavior.

Non-goals: wire protocol changes, runtime error heuristics, `moq-ffi` / native bindings (which do not expose `Allocator::lowest` today), and hand-written `js/net` (`@moq/net`). By maintainer decision (2026-12-20, reversing `@moq/net` mirroring in `0.22.x`), hand-written `js/net` is retiring in `0.23` ([retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), lacks a `Connection.Session`/`accept` allocator, and `@moq/publish` already uses reactive `Getter<Bandwidth.Handle>`; keeping `0.22.x` Rust-only avoids throwaway JS code and `0.23` migration debt so `rust2-wasm` inherits the Rust API directly.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12781](https://github.com/moq-dev/moq/issues/12781)):

- ✅ Plan dynamic `Allocator::lowest` membership in `moq-net` and wire `moq-cli --listen` onto it so inbound sessions are tracked per connection and an idle or unrelated slow viewer does not cap other tracks (rejected: CLI-only allocator rebuild workaround; leaving inbound `--listen` sessions unlimited).
- ✅ Scope `0.22.x` to Rust-only (`rs/moq-net` and `rs/moq-cli`), dropping hand-written `js/net` (`@moq/net`) mirroring because `js/net` retires in `0.23` ([retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), has no `Connection.Session`/`accept` allocator, and `@moq/publish` uses reactive `Getter<Bandwidth.Handle>` (rejected: mirroring `Bandwidth.Lowest` / `Bandwidth.Member` in hand-written `js/net` during `0.22.x`).
- ✅ Add `moq_net::bandwidth::Lowest` (`Clone`, `Default`, `Debug`) and non-`Clone` `#[must_use] moq_net::bandwidth::Member` RAII drop guard additively in `0.22.x`, keeping `Allocator::lowest(iter)` unchanged for fixed sets and renaming the private `struct Lowest` fold helper in `rs/moq-net/src/model/bandwidth.rs` internally (for example, `Fold`) (rejected: explicit `insert(Allocator) -> MemberId` / `remove(MemberId)` IDs that require manual `Drop` guards on async cancellation and allow foreign IDs; mutating methods directly on `Allocator` or replacing `Allocator::lowest` in `0.23`, which makes mutating single-connection allocators a runtime error/no-op and gives every encoder clone write authority).

### Public API (additive in `0.22.x`)

All additions are additive under `version.json` `phase = "additive"` (`RELEASE.md`) and coexist cleanly with `Allocator::lowest(iter)` under their intended names, requiring no `0.23` deprecation or breaking replacement:

- **Rust (`rs/moq-net/src/model/bandwidth.rs`)**:
  - `bandwidth::Lowest` (`Clone`, `Default`, `Debug`): dynamic set of connection allocators with `Lowest::new() -> Self`, `Lowest::allocator(&self) -> Allocator`, `Lowest::add(&self, allocator: Allocator) -> Member`, and `Lowest::set_target(&self, target: Option<Rate>)`.
  - Non-`Clone` `#[must_use] bandwidth::Member`: RAII membership guard whose `Drop` removes the member from the set, releases every live reservation's claim on it, and wakes parked consumers.
  - Rename the private `struct Lowest` fold helper in `rs/moq-net/src/model/bandwidth.rs` internally (for example, `Fold`).
  - Keep `Allocator::lowest(iter)` unchanged for fixed connection lists and compose dynamically with `Lowest::allocator()` (for example `Allocator::lowest([reconnect.allocator(), inbound.allocator()])`, or adding `reconnect.allocator()` directly into `Lowest`) for `moq-cli --listen --connect`.
- **Out of scope**: `moq-ffi` / `libmoq` / language wrappers (`rs/moq-ffi/src/bandwidth.rs` exposes only `MoqAllocator::reserve` and `MoqReservation`, not `lowest`) and hand-written `js/net` (`@moq/net`, retiring in `0.23`).

### Core behavior and concurrency invariants

- **Immediate claim and probe propagation**: `Lowest::add` immediately claims on the new member's `Divider`(s) for every live (non-closed-track) `Reservation` so `reservation.rate()`, `consumer.peek()`, session probing (`Target`), and transport sampling update synchronously without waiting for an async poll. `Member::drop` immediately removes the member, drops every live reservation's `Claim` on it, and wakes all parked `Consumer`s.
- **Composition, cycle guard, and `Divider` deduplication**:
  - Adding the same connection (`Divider` registry identity via `registry.is_clone`) multiple times (whether directly, via a static `Allocator::lowest`, or across nested/composed `Dynamic` sets) refcounts membership per unique `Divider` so each track claims each underlying `Divider` at most once (never competing with itself) and remains active until the last `Member` covering that `Divider` drops.
  - When `Lowest::add` is passed a `Dynamic` allocator, check for reachability/cycles before linking: if adding it would form a cycle (including adding a `Lowest` to itself or transitively through nested `Dynamic` sets), do not panic (`rs/moq-net` warns on `clippy::panic`) and return an inert `Member` whose `Drop` is a no-op.
  - `Allocator::lowest(iter)` holds immutable `One(Divider) | Dynamic(Set)` sources and folds them with `Fold`'s associative monoid while deduplicating overlapping `Divider`s so `Allocator::lowest([reconnect.allocator(), inbound.allocator()])` (as well as adding `reconnect.allocator()` directly into `Lowest`) works without double-claiming or cycles.
- **Lifecycle and terminal closure**: while any `Lowest` handle is alive, an empty set (zero members, or all current estimates closed) reports `None` ("hold your rate") and `probed() == false`, transitioning `Some(r) -> Ok(None)` and staying `Poll::Pending` rather than returning `Err(Error::Dropped)`. Dropping the last `Lowest` handle keeps any still-held `Member`s active while sessions drain; once every `Lowest` handle is dropped and no live member remains, `Consumer::poll_changed` terminates with `Err(Error::Dropped)` and subsequent `allocator.reserve(...)` returns an inert reservation.
- **Reservation updates and closed tracks**: `Reservation::update(new_max)` updates the stored ceiling on the set (so later-joining members receive `new_max`) and resizes every live member `Claim`; dropping `Reservation` removes its entry and releases all member claims; `Lowest::add` skips reservations whose `track::Demand::is_closed()`.
- **Target overrides**: `set_target(Some(rate))` (on `Lowest` or `lowest.allocator()`) applies to all current members and remembers the override for subsequently added members; `set_target(None)` clears the remembered override and clears current members. When `Lowest` has no active override, `add` does not overwrite a member's own target.
- **Locking and hot path**: guard dynamic membership state with one `kio::Producer` lock (`REVIEW.md` -> State) and never nest it with `Grants::plan` or `track::Demand` (drop removed `Claim`s and snapshot `Share`s outside the set lock). Cache per-member `Share`s in `Consumer` keyed by membership generation so estimate and audience wakeups allocate nothing when membership is unchanged.

### `moq-cli --listen` cutover and cleanup

- Delete `rs/moq-cli/src/inbound.rs` and `rs/moq-cli/src/inbound/test.rs`.
- Delete `#[cfg(feature = "_relay")] Session::poll_idle_changed` (`// TODO(#12781)`) and `Work::poll_idle_changed` (if unused elsewhere) plus its unit test in `rs/moq-net/src/session.rs` and `rs/moq-net/src/session/tests.rs`. Keep `Handshake::with_allocator` and `Request::with_allocator` as additive public API.
- In `rs/moq-cli/src/main.rs`:
  - Create `moq_net::bandwidth::Lowest::new()` in `spawn_moq` when `moq.serves() && directions.publish`; pass `inbound.allocator()` (or `Allocator::lowest([reconnect.allocator(), inbound.allocator()])` / adding `reconnect.allocator()` directly into `inbound` when `--connect` is also set) to local encoders.
  - In `Serving::serve`, stop calling `request.with_allocator(...)` so each accepted inbound session keeps its own `Server`-minted `Allocator`, unique `track::Audience`, and `Probing` target.
  - For sessions with `publish.is_some()`, hold `let _member = inbound.map(|inbound| inbound.add(session.allocator()));` across `moq_relay::supervise(...)`, removing the `tokio::select!` and `inbound.follow` task. While no inbound session reads a track, `Lowest` follows static `Allocator::lowest`'s idle rejoin slice across attached publishing sessions; once any session reads a track, idle and non-reading sessions set no ceiling on it.

### Verification, benchmarks, and docs

- **Rust unit tests (`rs/moq-net/src/model/bandwidth/tests.rs`)**: empty/join/leave transitions, per-track audience isolation (slow audio-only viewer vs fast video viewer; idle viewer), pre-existing reservation propagation and probing, `update()` across subsequent joins, duplicate refcounting (direct, static, and nested `Dynamic`), cycle-guard inert `Member` on self/transitive `Dynamic` nesting, `set_target` propagation, graceful drain after `Lowest` drop, closed-track pruning, and dynamic composition inside `Allocator::lowest`.
- **Second independent verification**: seeded randomized differential test in `rs/moq-net/src/model/bandwidth/tests.rs` applying arbitrary sequences of membership, reservation, estimate, audience, and target operations and checking `reservation.rate()`, `consumer.peek()`, `consumer.probed()`, and `consumer.poll_changed()` after every step against a stateless reference oracle recomputed from scratch.
- **`moq-cli` integration test (`rs/moq-cli/src/integration/`)**: `--listen` publisher serving a shaped slow audio-only viewer alongside a fast video viewer proves video stays uncapped by the slow viewer while shared tracks adapt and recover when the slow viewer leaves; also verify `--listen` + `--connect` together.
- **Two-axis swole benchmark (`rs/moq-net/benches/bandwidth.rs`)**: extend `lowest` benchmarks across `LOWEST_CONNECTIONS` x `LOWEST_TRACKS` to measure dynamic membership churn (`add`/`drop`) and dynamic `estimate`/`audience`/`peek` with `BANDWIDTH_COUNTS` allocation and wake counts.
- **Docs and checks**: update `doc/lib/rs/moq-net.md`, and pass `just api-diff --deny rust` and `just ci`.

Public API: additive `moq_net::bandwidth::{Lowest, Member}`. Wire: none.

## Required

- [Add device-independent headless Y4M/WAV I/O and listener bandwidth adaptation to moq CLI](/quest/0.22.x/media-transport-bench/cli-headless-av-io.md) - introduces `rs/moq-cli/src/inbound.rs`, the temporary `Session::poll_idle_changed` shim (`TODO(#12781)`), and the headless `--listen` adaptation harness that this quest replaces and deletes

## Closes

- [#12781](https://github.com/moq-dev/moq/issues/12781)

## Related

- [Adapt publisher encoder bitrate from viewer .echo reports in Rust and @moq/publish](/quest/0.22.x/publish-echo-bitrate-adaptation.md) - complementary publisher bitrate adaptation through relays via viewer `.echo` tracks
