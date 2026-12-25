# [S] Pace client GOAWAY sends across the drain window in moq-relay

## Goal

Stagger `Role::Client` `GOAWAY` transmissions across a bounded share of the
drain window in `moq-relay`'s `shutdown::Observer::drain` so draining a
high-fanout edge relay (10k-100k viewers) spreads reconnects evenly onto
replacement relays and `--auth-url` instead of triggering a simultaneous
thundering herd, while keeping zero delay for cluster links and small relays
and never extending the force-close deadline.

Non-goals: adding client-side handover jitter in `moq-net` or `@moq/net`
(rejected so healthy single-client, publisher, and cluster link handovers keep
zero added latency and existing pinned clients benefit immediately); keeping
early-exit duration unchanged on large relays (delaying the final `GOAWAY`
intentionally trades a few seconds of extra grace before exit for a bounded
reconnect rate); changing wire protocols or adding new CLI/config flags unless
needed.

## Plan

Decided 2026-12-25 (maintainer, Year-2 scaling audit planning): ✅ pace
`Role::Client` `GOAWAY` sends server-side in `moq-relay` only (rejected: both
server-paced GOAWAY and client-side handover jitter in `moq-net` + `@moq/net`;
client-side jitter only; dropping storm mitigation).

### Traced baseline

- `rs/moq-relay/src/shutdown.rs:241,557-588,750-758`: a single `watch::Sender`
  wakes every live session simultaneously, and `Observer::drain` immediately
  calls `session.goaway(Goaway::new().with_timeout(Some(remaining)))` on every
  session in one burst.
- Healthy clients (`rs/moq-net/src/reconnect.rs:1592-1595`) intentionally
  migrate immediately on `GOAWAY` without backoff, so draining a 100k-viewer
  edge blasts replacement relays and `--auth-url` with 100k simultaneous
  handshakes + 100k `end` POSTs at `t = 0`.
- `rs/moq-relay/src/lib.rs:66` sets `DEFAULT_DRAIN_TIMEOUT = 10s`.
  `rs/moq-relay/src/shutdown.rs:171,349,389` tracks open connections in
  `state.tally.open` (`tally.open.saturating_sub(state.links)` gives open
  accepted sessions, unlike `state.draining` which starts near zero as sessions
  begin waking up).

### Approach

1. **Snapshot initial open client count when the drain starts**:
   - Capture the open accepted client count from
     `state.tally.open.saturating_sub(state.links)` (alongside a monotonic
     pacing slot counter) once when the shared drain window starts, so the
     first clients to wake see the real fleet size `N` rather than a near-zero
     `state.draining` count.
2. **Bounded pacing window for `Role::Client` only**:
   - In `rs/moq-relay/src/shutdown.rs:557-588`, compute a per-session pre-GOAWAY
     offset only when `role == Role::Client` and this is a shared relay drain
     (never for `drain_session`, `Role::AcceptedLink`, or `Role::DialedLink`,
     which always send `GOAWAY` at `t = 0` so cluster routes move immediately).
   - Compute `spread = min(max_spread, clients / TARGET_RATE)` where
     `TARGET_RATE` is ~500-1,000 clients/sec and `max_spread` leaves a
     guaranteed handover grace margin before `deadline` (e.g.,
     `max_spread = remaining.saturating_sub(min(5s, remaining / 2))`, returning
     `Duration::ZERO` when `clients` is small or `remaining` is zero):
     - Under the 10 s default `drain_timeout`, `max_spread = 5 s` (leaving at
       least 5 s for the final client's handover): ~1,000 clients/sec up to
       5,000 clients, ~2,000/s at 10k clients, and ~20,000/s at 100k clients
       (still a 5x-100x smoothing over an instant burst, bounded by the 10 s
       deadline).
     - Under production edge `drain_timeout` values (e.g., 120 s-300 s),
       `spread` reaches `100s` at 100k clients, holding the full 1,000
       clients/sec target while leaving 20 s-200 s of handover grace and never
       extending the force-close `deadline`.
   - Document on `--drain-timeout` (`rs/moq-relay/src/config.rs:142` and
     relevant relay setup docs) that high-fanout edges should set
     `--drain-timeout` large enough for paced client draining (e.g., 60 s-300 s
     for 50k-100k viewers).
   - Assign each waking client its staggered slot within `0..spread` via the
     drain's atomic slot counter, wait in `tokio::select!` against
     `session.closed()` and any tightened `started.started()` deadline before
     calling `session.goaway(...)`, and pass the freshly computed
     `deadline.saturating_duration_since(now)` as the `GOAWAY` timeout.
3. **Preserve drain metrics and teardown invariants**:
   - Keep `draining` guard registration and `moq_relay_draining_sessions` /
     `moq_relay_drain_forced_total` accounting accurate if a client disconnects
     during its pre-GOAWAY pacing delay, and ensure a zero/short
     `drain_timeout` sends `GOAWAY` immediately without waiting past `deadline`.
4. **Verify**:
   - Add deterministic manual-clock (`kio::clock::sim` / `tokio::time::pause`)
     tests in `rs/moq-relay/src/shutdown.rs` verifying:
     - Cluster links (`AcceptedLink`/`DialedLink`), `drain_session`, and small
       client counts send `GOAWAY` immediately at `t = 0`.
     - A large client batch (e.g., 5,000+ `Role::Client` sessions) sees the
       full `tally.open` count from the very first waker, spreads `GOAWAY`
       timestamps evenly across `0..spread` with accurate remaining timeouts,
       and keeps the final force-close `deadline` unchanged.
     - Client closure during the pre-GOAWAY wait returns immediately without
       leaking draining counts or sending `GOAWAY`.
   - Run `quest gate cargo test -p moq-relay`.

Public API: none. Wire: none.

## Related

- [Replace moq-auth::Server O(N) session-limit scans with O(1) indexes](/quest/0.22.x/auth-server-indexed-session-limits.md) - removes `O(N²)` auth-server bottleneck on the receiving side of a drain wave
- [Add failure breakdown, drain-forced metric, and lite close context](/quest/0.22.x/relay-session-failure-and-drain-metrics.md) - touches `rs/moq-relay/src/shutdown.rs` drain metrics
