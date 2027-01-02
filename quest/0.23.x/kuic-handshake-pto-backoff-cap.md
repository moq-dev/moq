# [M] Cap kuic Initial and Handshake PTO retransmit backoff

## Goal

Cap `kuic`'s `Initial`/`Handshake` PTO retransmit backoff (e.g. exponent `2`–`3`, yielding `1.2`–`2.4 s` max interval at `initial_rtt = 100 ms`, mirroring `MAX_DATA_BACKOFF_EXPONENT = 2`) so a dial started during a 10–30 s link outage reconnects within ~1–2 s of link return without breaking slow-RTT handshakes, anti-amplification, sent-packet history bounds, or thundering-herd safety.

Non-goals: shortening `moq-tokio`'s `DEFAULT_TIMEOUT` (`30 s`) so slow handshakes fail; spawning unbounded parallel dials; relaxing RFC 9000 §8.1 server anti-amplification; public API or wire changes.

## Plan

Imported 2027-01-01 from [#15218](https://github.com/moq-dev/moq/issues/15218).

Decided 2027-01-01 (maintainer): cap `kuic`'s `Initial`/`Handshake` PTO backoff in `quest/0.23.x/` (mirroring `MAX_DATA_BACKOFF_EXPONENT = 2`) rather than adding overlapping parallel dials in `moq-net`/`moq-tokio` or shrinking `connect.timeout` (rejected: overlapping parallel dials; shrinking `DEFAULT_TIMEOUT = 30 s` which breaks slow handshakes).

### Verified evidence

- `rs/kuic/src/config/transport/mod.rs:383`: `initial_rtt = Duration::from_millis(100)`.
- `rs/kuic/src/connection/paths.rs:945-947`: `pto_base()` yields `300 ms` before an RTT sample (`100 ms + 4 * 50 ms`).
- `rs/kuic/src/connection/recovery.rs:284-294`: `MAX_DATA_BACKOFF_EXPONENT = 2` caps `SpaceId::Data` PTO backoff (with bare PING probes and `MAX_TRACKED_PROBES = 32`), whereas `MAX_BACKOFF_EXPONENT = 16` leaves `Initial` and `Handshake` PTO backoff effectively unbounded.
- `rs/kuic/src/connection/recovery.rs:651-680, 835-845`: `on_loss_detection_timeout` requeues `Initial`/`Handshake` CRYPTO frames and `pto_time_and_space` computes `base * 2u32.pow(p.pto_count.min(MAX_BACKOFF_EXPONENT))` for non-`Data` spaces. After a 10 s idle timeout, a dial started into a 15 s blackout backs off past 4.8 s (`0.3, 0.6, 1.2, 2.4, 4.8 s`), leaving a 4.6–4.8 s dead zone after the link returns while `moq-net`'s `Config::default().timeout` (`rs/moq-net/src/reconnect.rs:124-133, 231-240`) and `moq-tokio`'s `DEFAULT_TIMEOUT` (`rs/moq-tokio/src/connect.rs:12`) keep waiting up to 30 s.

### Implementation steps

1. **Cap `Initial`/`Handshake` PTO backoff safely in `rs/kuic/src/connection/recovery.rs`:**
   - Replace `MAX_BACKOFF_EXPONENT` for `SpaceId::Initial`/`SpaceId::Handshake` in `pto_time_and_space` (`rs/kuic/src/connection/recovery.rs:835-845`) with a dedicated handshake backoff cap (exponent `2` -> `1.2 s` or `3` -> `2.4 s` at `pto_base = 300 ms`; pick the exact exponent based on sim measurements of 15–30 s blackout reconnect latency vs probe count and slow-RTT safety).
   - Bound handshake retransmit state: because a 30 s blackout dial now sends more PTO probes than an unbounded exponential backoff (~12–25 instead of ~7), verify `sent_packets`, crypto retransmit queues, and `on_loss_detection_timeout` (`rs/kuic/src/connection/recovery.rs:651-680`) stay strictly bounded and do not grow memory or trigger excessive duplicate CRYPTO bursts (`AGENTS.md`).
   - Preserve RFC 9000 §8.1 3x server anti-amplification (note `count = 1` when `!peer_completed_address_validation()` and coalesced handshake probes at `recovery.rs:640-676`) and verify server-side handshake PTO behavior cannot amplify or deadlock.
   - Evaluate thundering-herd safety (e.g. deterministic/per-connection jitter or bounded probe spacing if needed) and verify slow-RTT handshakes (e.g. 400–800 ms RTT where `pto_base` scales with RTT once sampled or stays safe pre-sample) still complete without spurious retransmits or timeouts.
2. **Verify end-to-end with `kuic` and `moq-tokio` deterministic sims:**
   - Add deterministic `kio` sim tests in `rs/kuic` and `rs/moq-tokio` covering:
     - 10 s, 12 s, 15 s, and 20 s full blackouts (direct, one-relay, two-relay, and with a source-IP change), asserting reconnect completes within ~1–2 s of link return (instead of 4.6–4.8 s) with no duplicate sessions or leaked state.
     - Slow-RTT handshakes (e.g. 500 ms RTT), server anti-amplification compliance, and bounded sent-packet / probe history over a full 30 s blackout timeout.
   - Keep `rs/kuic` Kani proofs green and run `nix develop --command just bench-kuic count` on x86-64 Linux per `rs/kuic/AGENTS.md` (reporting the instruction-count table and layout check if connection state changes).
   - Run `just rs fast kuic`, `just rs fast moq-tokio`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15218](https://github.com/moq-dev/moq/issues/15218)

## Related

- [Graduate moq_reconnect and dialer/failover cores from kixel-ai/snek into native Rattle](/quest/0.24/rattle-relay-and-client-cores/reconnect-and-dialer.md) - future Rattle reconnect/dialer core sits above `kuic`'s handshake PTO behavior
- [Extract kuic stack into moq-dev/kuic (renamed from moq-dev/web-transport)](/quest/0.24/extract-kuic-repo/README.md) - if `kuic` extracts before this lands, port the quest/fix into `moq-dev/kuic`
