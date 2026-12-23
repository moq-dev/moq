# [M] Spike: Poll::Pending(WaitToken) with decidable WaitKey predicates

## Goal

A measured verdict on whether replacing `&Waiter` polling with `Poll::Pending(WaitToken)` and decidable `WaitKey` predicates earns its cost on `kio::Queue` plus one `kio::Channel` path. The spike is a draft PR that never merges: it isolates the remaining wake-all, spurious-wake, and `Hold` thread-local overhead on `main`, checks zero lost wakes with `klaw`, tests the owned-target and `TrackState`-predicate risks, and delivers a clear keep/drop recommendation with numbers.

Non-goals: changing published `kio` public API (`version.json` is `phase = "additive"`, with ~348 `pub fn poll_*` signatures across `rs/` plus `web-transport`, `rust2`, and `moq.pro` consumers); migrating callers across the workspace; replacing foreign-future `Waker` handling.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` triage): ✅ spike `Poll::Pending(WaitToken)` and decidable `WaitKey` predicates now in `0.22.0` (ready immediately, no wait on [moq-dev/moq#13172](https://github.com/moq-dev/moq/pull/13172)) to get a measured verdict on `kio::Queue` plus one `kio::Channel` path before any breaking `kio` migration (rejected: closing `#13169`; deferring the spike to `m4` after `#13172`).

Verified baseline on `main` (do not re-measure already-solved costs):

- `Park::poll` (`rs/kio/src/waiter.rs:515-521`, landed in [moq-dev/moq#11789](https://github.com/moq-dev/moq/pull/11789)) already releases the parked `Waiter` (`self.0 = None`) on `Poll::Ready` and reuses it across `Pending` polls while `will_wake` and `reusable()` hold.
- `Waiter::parked` (`[AtomicU64; 16]`, `rs/kio/src/waiter.rs:39,51`), `Waiter::holds` (`rs/kio/src/waiter.rs:136-149`), and `WaiterList::tag` (`rs/kio/src/waiter.rs:215,259-297`) already skip duplicate registrations across unchanged drain rounds.
- `Channel<T>` (`rs/kio/src/channel.rs:44-54,167-218`) already splits `value: Mutex<T>` from `waiters: Mutex<Waiters>`, mirrors `value_tag: AtomicU64` beside `version: AtomicU64`, skips the waiter lock in `repoll`/`park_value` when `waiter.holds(value_tag)` and `version == seen`, and rechecks `version::raced` under the waiter lock to close the TOCTOU window.
- Session idle-half skipping (`util::Idle::poll`, landed in [moq-dev/moq#13049](https://github.com/moq-dev/moq/pull/13049)) already skips polling untouched control, subscriber, and supervisor halves, cutting relay instructions/frame by 7.9% to 9.5% on `chat` (9.5% at 2 workers, 7.9% at 16 workers) and 8.9% on `fanout` at 2 workers.

What remains unaddressed on `main` for this spike to isolate:

- Wake-all thundering herds on `kio::Queue` (`rs/kio/src/queue.rs:50-58,113,134,162,187,204`, waking every waiter on `waiters_pop`/`waiters_push`) and `kio::Channel::wake` (`rs/kio/src/channel.rs:89-96,253-276`, waking every `value` waiter on any mutation).
- Protocol-spurious wakeups when a channel mutation does not satisfy a parked reader's predicate.
- Stale `Weak<Waker>` entries left on moved-on wait lists and the `Hold` / `HELD` thread-local (`rs/kio/src/waiter.rs:364-441`) needed for reentrant wakes.
- Value-type poll state and decidable wait keys for state-graph lost-wakeup verification in `klaw`.

What to prototype and measure:

1. Build a private/internal prototype in `kio` (no public API changes) returning `Poll::Pending(WaitToken { target, seen_gen, key })` for `kio::Queue` plus one `kio::Channel` path (with deferred registration and decidable `WaitKey` predicates such as `AtLeast(n)`, `Closed`, `NonEmpty`, `HasSpace`).
2. Run paired before/after benchmarks on a quiet host:
   - `cargo bench -p kio --bench waiter` (`rs/kio/benches/waiter.rs`)
   - `cargo bench -p kio --bench channel` (`rs/kio/benches/channel.rs`)
   - `cargo bench -p kio --bench contended` (`rs/kio/benches/contended.rs`)
   - Relay `chat` and `fanout` instructions per frame (`just bench-profile instructions`) on the prototyped path.
3. Verify zero lost wakes on the prototyped `Queue` and `Channel` paths with `klaw`, checking whether decidable `WaitKey` predicates enable a side-effect-free wakeup oracle and full state deduplication.
4. Explicitly evaluate two design risks with data:
   - Whether owned or type-erased `WaitToken` targets add per-poll refcount or allocation overhead relative to the existing borrowed `&Waiter` + `value_tag` lockless re-poll path.
   - Whether structured `WaitKey` predicates can actually express arbitrary `TrackState` (`rs/moq-net/src/model/track.rs:1040`, `State<CacheState>`) wait conditions without degenerating back into opaque wake-all closures.
5. Publish a clear keep/drop verdict with the benchmark tables and `klaw` findings in the PR summary (closing `#13169`). If the verdict is keep, file a follow-up GitHub issue for the breaking `kio` migration in a future breaking cycle.

Public API: none (spike). Wire: none.

## Closes

- [#13169](https://github.com/moq-dev/moq/issues/13169)
