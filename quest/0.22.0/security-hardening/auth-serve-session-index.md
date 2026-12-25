# [S] Index moq auth serve sessions in O(1) and deduplicate attached tokens

## Goal

Eliminate $O(\text{Sessions} \times \text{Tokens})$ table scans and full-table sweeps under the global `std::sync::Mutex` in `moq auth serve`, and prevent a single session from inserting unbounded duplicate token entries into `slot.tokens`, so concurrency-limited auth servers stay responsive under high connection churn or hostile attach bursts.

Non-goals: changing the `moq-auth` HTTP/JSON wire contract, CLI flags, or public `moq_auth::serve` API.

## Plan

Verified state on `main` (`ca356acb19`):
- `rs/moq-auth/src/serve.rs:604-654,732-785`: when `limits.token` or `limits.remote` is configured, `Server::answer` acquires a global synchronous `std::sync::Mutex` on Tokio async workers and runs `sessions.sweep(cadence)` (full `retain` over all `slots`) on every `Connect`, `Attach`, and `Revalidate`, plus nested scans over every `slot` and `slot.tokens.values()` to count concurrent token/remote usage.
- `rs/moq-auth/src/serve.rs:604-615`: `limits.token` skips counting a token already present on the same session `request.id`, yet still inserts another entry into `slot.tokens` keyed by `request.event.auth()`, allowing one session to grow `slot.tokens` indefinitely with the same JWT and turn every auth lookup into an $O(S \times T)$ scan.

Implementation:
- Maintain $O(1)$ secondary indices inside `Sessions` in `rs/moq-auth/src/serve.rs`:
  - `by_token: HashMap<TokenKey, HashSet<SessionId>>` (or refcount map keyed by token + per-session token refcounts) so `limits.token` checks are $O(1)$ without scanning all sessions.
  - `by_remote: HashMap<IpAddr, usize>` so `limits.remote` checks are $O(1)$.
  - An expiry min-heap (`BinaryHeap<Reverse<(Instant, SessionId, u64)>>` with generation counter per slot) so `sweep(cadence)` pops only actually expired entries in amortized $O(\log N)$ instead of scanning all live sessions on every request.
- Cap/deduplicate attached tokens per session in `slot.tokens`: reject or cap total attached credentials per session (matching `moq-relay`'s 32 cap) and refuse/deduplicate attaching a token already held by that session so `slot.tokens` stays strictly $O(1)$ per session.
- Keep lock hold time minimal (no I/O or heavy crypto inside the mutex; all map updates strictly $O(1)$ / amortized $O(\log N)$).

Verification:
- Unit tests in `rs/moq-auth/src/serve.rs` (using mocked clock):
  - `limits.token` and `limits.remote` enforce exact caps across connect, attach, revalidate, expiry sweep, and end transitions, matching existing semantics.
  - Attaching the same token repeatedly on one session does not grow `slot.tokens` unboundedly or bypass per-session caps.
  - Expiry sweep evicts stale sessions accurately when revalidations refresh deadlines (generation counter prevents premature eviction) and updates secondary indices cleanly with zero leaked counts.
- Run `quest gate cargo test -p moq-auth`.

Public API: none. Wire: none.

## Related

- [Cap per-session AUTH, legacy discovery, and PROBE streams in moq-net, @moq/net, and moq-relay](/quest/0.22.0/security-hardening/net-control-stream-caps.md) - caps in-band `AUTH` streams on the relay/session side
