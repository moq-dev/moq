# [M] Hold origin::Consumer::request until covering routes sync before settling on a local claim

## Goal

`origin::Consumer::request` (`rs/moq-net/src/model/origin.rs`, `Consumer::request` and `Requesting::poll_ok`) defers resolving through a local claim until its covering `discovery.poll_synced()` completes, then ranks local and peer routes together, so a high-cost or full local claim never preempts or refuses a request when a peer session is about to report a cheaper route.

Non-goals: adding wall-clock timers, delaying requests for already-synced origins, or changing `poll_synced` semantics for legacy wire versions that already report synced immediately.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`) and settled 2026-12-11 (maintainer, `/quest-import` of [#10470](https://github.com/moq-dev/moq/issues/10470)): ✅ hold `origin::Consumer::request` until `discovery.poll_synced()` completes before settling on a local claim so local and peer routes rank together (rejected: retrying peer routes only when a local claim refuses while unsynced, which still routes to an accepting high-cost local claim over an unsynced cheaper peer; closing and keeping the downstream `routes().poll_synced()` workaround in `kixel-ai/kixel.ai#455`).

Verified current behavior (`rs/moq-net/src/model/origin.rs:8506-8585, 9482-9484`):
- `Consumer::request` issues an eager `self.lookup(...)` at construction time (`"A requests handler hears an already-routed request at creation time"`), even when `self.discovery` is not yet synced, and `Requesting::poll_ok` only loops back to wait for `discovery.poll_synced()` when that lookup fails with non-refused `Unroutable`.
- When the local origin holds a covering claim (e.g., a full function host claiming `pipe/u` at high cost while another idle host claims `pipe/u` cheaply through a relay), the eager lookup hits the local claim immediately and returns its refusal as final before the peer's cheaper route arrives.

Implementation steps:
- Gate the eager lookup in `Consumer::request` and `Requesting::poll_ok` (`rs/moq-net/src/model/origin.rs`) so that when a finite request owns `discovery` and `discovery` is not yet synced, it defers issuing the lookup against a local claim until `discovery.poll_synced(waiter)` completes (preventing a high-cost or full local claim handler from starting work or returning a premature refusal before peer routes arrive), and then resolves against the full synced set of local and peer routes.
- Preserve immediate creation-time lookup (`origin.rs:9482-9483`) whenever `discovery` is already synced (including origins with no unsynced peer sessions and legacy wire versions without a sync boundary), and check whether locally published broadcasts (as opposed to local claims) should also resolve immediately or wait for sync, measuring any added latency on a fresh session.
- Preserve existing behavior for pinned identity requests and `Closed` / `Unroutable` termination once synced.
- Document this narrow sync exception alongside `poll_synced` in `rs/moq-net/AGENTS.md` / rustdoc (keeping relay forwarding itself non-blocking).
- Add paused-clock tests in `rs/moq-net` covering:
  1. a full/high-cost local claim paired with a cheaper peer claim that arrives before sync completes (must route to the cheaper peer without invoking or returning the local refusal);
  2. an accepting high-cost local claim paired with a cheaper peer claim arriving before sync completes (ranks both and picks the cheaper peer without prematurely starting the local claim handler);
  3. a local-only origin or already-synced session resolving immediately at creation time without extra waits;
  4. a request whose only route is local still resolving cleanly once peer sync finishes.
- Note in the PR that downstream `kixel-ai/kixel.ai` can remove its manual `scope(path).covering().with_hidden(true).routes()` sync workaround once bumped.

Public API: none (behavior fix). Wire: none.

## Closes

- [#10470](https://github.com/moq-dev/moq/issues/10470)
