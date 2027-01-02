# [M] Diagnose and fix post-blackout stall on concurrent relayed group fetches

## Goal

Reproduce the post-3 s-blackout 146-concurrent-`fetch_group` 1- and 2-relay scenario deterministically in `kio` simulation on the Rattle-backed `rs/moq-net` + `kuic` stack after [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md), diagnose and fix any remaining Rattle (`fetch_coalesce` / `moq_host`) or `kuic`/`kongest` persistent-congestion CWND-recovery stall where groups trickle in ~2 per RTT, and pin a regression test (or confirm legacy deletion resolved it and keep the regression test).

Non-goals: patching deleted legacy `rs/moq-net/src/lite/subscriber/{serve,sub_fill,fills}.rs` under the `#14951` legacy waiver (`quest/0/README.md:32-41`); hiding the stall with retries or lowering the fetch concurrency without an explicit fairness/budget contract; public API or wire changes.

## Plan

Imported 2027-01-01 from [#15219](https://github.com/moq-dev/moq/issues/15219).

Decided 2027-01-01 (maintainer): gate on [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) in `quest/0.23.x/` so investigation and any fix target the Rattle-backed `rs/moq-net` + `kuic` stack rather than legacy `rs/moq-net/src/lite/` (rejected: debugging or patching legacy `rs/moq-net/src/lite/subscriber/{serve,sub_fill,fills}.rs` before deletion).

### Verified evidence

- In [#15219](https://github.com/moq-dev/moq/issues/15219), after a 3 s bidirectional UDP blackout (40 ms RTT, single session, 80-byte frames, 20 ms groups), issuing ~146 concurrent `fetch_group` requests through 1 relay (1/12 slow at 7.4 s) or 2 relays (6/12 slow at 7.6–8.2 s) sometimes trickled groups at ~2 per RTT, while a bounded `Range` subscription over the same groups (0/36 slow), direct `fetch_group` (0/12 slow), 100 ms groups (0/13 slow), and 150 fetches without a preceding blackout (0/40 slow) never stalled.
- Candidate layers on the post-cutover stack:
  - `rattle/fetch_coalesce/src/lanes.rt:6`: `MAX_LANES = 16` bounds concurrent upstream fetch lanes per track; check lane coalescing, scheduling, and stream-credit / backpressure interactions in `rattle/fetch_coalesce` and `rattle/moq_host` when 146 single-group fetches fan through 1–2 relays.
  - `rs/kuic/src/connection/recovery.rs:102-148` and `rs/kuic/src/config/transport/mod.rs:384` (`persistent_congestion_threshold = 3`): after a 3 s blackout on a 40 ms RTT path, persistent congestion collapses CWND (`2 * smss` / minimum window); check why 146 concurrent tiny-frame uni/bidi fetch streams through a relay stay pinned around ~2 groups/RTT while a bounded `Range` subscription recovers promptly (e.g., stream-credit pacing, small-packet ACK/delivery-rate sampling, or BBR/KBR recovery exit).

### Implementation steps

1. **Build deterministic `kio` simulation reproducer on the Rattle-backed stack:**
   - Reproduce direct, 1-relay, and 2-relay topologies with a 3 s bidirectional blackout (40 ms RTT, 80-byte frames, 20 ms and 100 ms groups, cold and warm relay caches) issuing 146 concurrent `fetch_group` calls vs a bounded `Range` subscription on the same missing span, sweeping seeds to trigger the post-blackout stall deterministically.
2. **Diagnose and fix (or confirm resolved by legacy deletion):**
   - Instrument per-hop fetch admission (`rattle/fetch_coalesce` `MAX_LANES`, `moq_host` stream/credit queues), QUIC stream limits, and `kuic`/`kongest` CWND + persistent-congestion state across the 3 s blackout and recovery.
   - If the stall reproduces on the Rattle-backed stack, fix the root cause (in Rattle `fetch_coalesce`/`moq_host` or `kuic`/`kongest`) while preserving bounded peer memory, cancellation, completeness, and zero head-of-line blocking (`AGENTS.md`, `VISION.md`).
   - If deleting legacy `rs/moq-net` eliminated the stall completely, record the causal proof (which legacy mechanism caused it and why Rattle + `kuic` do not) and keep the deterministic regression suite so it cannot regress.
3. **Verification:**
   - Pin deterministic regression tests covering direct, 1-relay, and 2-relay post-3 s-blackout recovery for 146 concurrent 20 ms `fetch_group` calls, 100 ms groups, bounded `Range` parity, cold/warm caches, and slow-reader cancellation.
   - If any `rattle/` crate changes, run `snek prove --check` / `just rattle` and `just rattle-rust`.
   - If `rs/kuic` or `rs/kongest` `src/` changes, run `nix develop --command just bench-kuic count` per `rs/kuic/AGENTS.md` and `just bench-cc` if `kongest` changes.
   - Run `just ci`.

Public API: none. Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - replaces legacy `rs/moq-net` with the Rattle engine before diagnosing or fixing any remaining post-blackout fetch stall

## Closes

- [#15219](https://github.com/moq-dev/moq/issues/15219)
