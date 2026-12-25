# [S] Replace moq-auth::Server O(N) session-limit scans with O(1) indexes

## Goal

Eliminate `O(N²)` admission CPU collapse in `moq-auth`'s reference auth server
(`rs/moq-auth/src/serve.rs`) during high-concurrency reconnect storms by
replacing per-request full-table `sweep()` and linear `slots.values()` limit
scans under the global `Sessions` mutex with `O(1)` amortized secondary indexes
and ordered expiry eviction.

Non-goals: changing `moq-auth`'s HTTP contract, `Limits` semantics, or public
API; altering the `0.23` Rattle graduation scope (which keeps `serve.rs`'s HTTP
and session-table layer hand-written Rust).

## Plan

Decided 2026-12-25 (maintainer, Year-2 scaling audit planning): ✅ index
`moq-auth::serve::Sessions` for `O(1)` amortized `connect`, `attach`,
`revalidate`, `end`, and expiry eviction so 100k-viewer edge restarts do not
serialize `O(N²)` table scans under one global `Mutex`.

### Traced baseline

- `rs/moq-auth/src/serve.rs:647,722-734`: every `Event::Connect`,
  `Event::Attach`, and `Event::Revalidate` acquires the single
  `Arc<Mutex<Sessions>>` and calls `sessions.sweep(cadence)`.
- `rs/moq-auth/src/serve.rs:586-590`: `Sessions::sweep` runs
  `self.slots.retain(...)` over every live session in the table on every single
  request.
- `rs/moq-auth/src/serve.rs:595-619`: `Sessions::connect` then iterates
  `self.slots.values()` twice more: once to count sessions holding `token`
  (`limits.token`) and once to count sessions from `remote` (`limits.remote`).
- At 100k live sessions during an edge reconnect storm, verifying 100k sessions
  performs ~1.5 × 10¹⁰ HashMap iterations serialized on one mutex, saturating
  around ~1k–2k sessions/sec.

### Approach

1. **Secondary reference-count maps in `Sessions`**:
   - Maintain `token_counts: HashMap<u64, usize>` (number of distinct live
     sessions holding at least one credential with token hash `h`) and
     `remote_counts: HashMap<IpAddr, usize>` (number of live sessions per
     canonical remote IP) alongside `slots: HashMap<String, Slot>`.
   - Preserve exact multi-attachment semantics for `Event::Attach` and
     `Event::End { auth: Some(..) }`: a session presenting the same token hash
     on multiple credentials counts once toward `token_counts[h]`, and
     decrements `token_counts[h]` only when the session's last credential with
     hash `h` ends (or the whole session ends/expires).
   - Remove zero-count keys from `token_counts` and `remote_counts` immediately
     so map size stays strictly bounded by active sessions.
2. **Ordered expiry queue for `O(expired)` `sweep()`**:
   - Track `(slot.seen, session_id)` in a `BTreeSet<(Instant, String)>` (or
     monotonic `VecDeque` / min-heap keyed by generation so `revalidate`
     updates are `O(log N)` or `O(1)`).
   - `Sessions::sweep(cadence)` pops only entries older than
     `now - cadence * 2`, removing each expired slot and updating
     `token_counts`/`remote_counts` in `O(expired)` instead of scanning all
     live sessions on every request.
3. **Verify**:
   - Add unit tests in `rs/moq-auth/src/serve/test.rs` verifying exact parity
     with the previous linear semantics across:
     - `limits.token` and `limits.remote` admission/refusal boundaries,
     - `Event::Attach` with both repeated and distinct token hashes on one
       session, and partial `Event::End { auth: Some(..) }` cleanup,
     - `Event::Revalidate` refreshing expiry order (including re-registering an
       expired slot without double-counting), and stale expiry sweep removing
       both `slots` and secondary counters cleanly.
   - Add a property/differential test comparing indexed `Sessions` against a
     simple reference model over random `Connect`/`Attach`/`Revalidate`/`End`/
     clock-advance sequences, plus a 10k-session timing check confirming flat
     per-connect cost.
   - Run `quest gate cargo test -p moq-auth`.

Public API: none. Wire: none.

## Related

- [Pace client GOAWAY sends across the drain window in moq-relay](/quest/0.22.x/relay-paced-client-goaway-drain.md) - smooths incoming edge-drain reconnect waves reaching the auth server
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.23/moq-auth-rattle/README.md) - keeps `serve.rs` hand-written Rust
- [Cache parsed auth key files with a file watcher](/quest/0.24/auth-key-cache.md) - complementary `moq-auth::Server` hot-path speedup
