# [M] Investigate KBR probe recovery after sparse first-packet-after-idle loss

## Goal

Investigate whether positive delivery evidence from the revealing ACK of a sparse short-RTT media burst safely lets `kongest` KBR resume duplicate probing after first-packet-after-idle loss without weakening genuine full-flight loss, timer-only loss, CE, shallow shared-queue drops, or [#12179](https://github.com/moq-dev/moq/issues/12179)'s competing-flow hold. Implement, test, and prove the classifier in Kani if safe; otherwise document the concrete counterexample showing why no classifier safely separates first-packet radio loss from a shallow-queue drop and keep the conservative hold with regression tests.

Non-goals: relaxing `AGENTS.md`'s bufferbloat impairment rule (keep any random-loss test narrowly scoped to [#15153](https://github.com/moq-dev/moq/issues/15153)'s radio-loss carve-out); globally ignoring diagnostic/app-limited losses; changing public `kongest` API or wire formats.

## Plan

Imported 2027-01-01 from [#15220](https://github.com/moq-dev/moq/issues/15220) (follow-up to merged [#15187](https://github.com/moq-dev/moq/issues/15187) at `ff040e014b`).

Decided 2027-01-01 (maintainer): plan `[M]` in `quest/0.24/` beside [bbr3-probe-burst-estimate.md](/quest/0.24/bbr3-probe-burst-estimate.md) and [kongest-kbr-bulk-drop-tail.md](/quest/0.24/kongest-kbr-bulk-drop-tail.md), explicitly allowing either a Kani-proven safe positive-evidence classifier or a proven-conservative keep-hold outcome (rejected: relaxing the whole-flight loss guard unconditionally).

### Verified baseline on `main`

- `rs/kongest/src/bbr3/mod.rs:1829-1881` (`Bbr3::app_limited_loss`): computes `flight = u64::from(lost.packet.tx_in_flight)` and `surviving = flight.saturating_sub(lost_bytes)`. When the first packet of a sparse 3-packet media burst after idle is lost, its `tx_in_flight` stamp is `1200 B` (`surviving == 0`), so `app_limited_loss` returns `false` even when the ACK revealing that loss confirms delivery of the rest of the burst.
- `rs/kongest/src/bbr3/mod.rs:1889-1944` (`process_lost_packet`, `note_loss`, `start_congestion_round`): a non-discounted loss calls `note_loss()` -> `start_congestion_round()`, setting `probe_rtt_congested = Some(Duration::from_secs(u64::MAX))`.
- `rs/kongest/src/bbr3/mod.rs:2135-2165` (`probe_inflight`): returns `None` while `self.probe_rtt_congested.is_some()`, holding duplicate probes across the probe window.
- `rs/kongest/src/sim.rs`, `rs/kongest/src/bbr3/test.rs:934-1030, 1223-1315`, and `rs/kongest/src/bbr3/proofs.rs:45-149` (`media_loss`): existing `#15187` simulator, `#15153` radio-loss test, `#12179` competing-flow hold test, and Kani proof on `main`.

### Investigation, implementation, and verification steps

1. **Reproduce `#15220` in `rs/kongest/src/sim.rs`:**
   - Wire the exact `#15220` scenario: 8 Mbit/s link, 10 ms propagation RTT, three 1200-byte media packets every 30 ms, seed 7, ACK threshold 2, 25 ms ACK timer (passed to the controller), 9 s warmup, 3 s at 0.5% random forward loss, then 5 s duplicate fill (verifying the baseline stays near `264,706 B/s` peak / `119,760 B/s` delivery with two `1,200 B`-stamped lost packets).
2. **Evaluate positive-evidence classification against adversarial shallow-queue scenarios:**
   - Analyze whether positive delivery evidence from the revealing ACK (e.g. confirming later packets of the same burst arrived at clear RTT) can distinguish single first-packet radio loss from:
     - genuine full-flight loss (all packets of the burst dropped),
     - timer-only loss without an ACK,
     - ECN CE marks,
     - a 2-packet (or 1–3 packet) shared shallow FIFO queue drop where a competing flow or microburst drops the first packet while later packets slip in, and
     - `#12179`'s competing-flow hold (where a rival keeps the queue full while media runs light).
   - **If a safe classifier exists:** implement it in `rs/kongest/src/bbr3/mod.rs` (preserving `#7671`'s sparse-sender recovery and `#15187`'s `app_limited_loss` invariants) and extend `rs/kongest/src/bbr3/proofs.rs` (`media_loss` / `congestion_signals`) so Kani proves full-flight loss, timer-only loss, CE, shallow-queue drops, and competing-flow holds cannot be discounted.
   - **If no classifier safely separates first-packet radio loss from a shallow-queue drop:** keep the conservative hold, document the counterexample clearly in code comments and PR `## Validation`, and keep the regression tests locking in the conservative boundary.
3. **Verification:**
   - Add deterministic `kongest` tests (narrowly scoped to `#15153`'s radio-loss carve-out) covering:
     - `#15220`'s 8 Mbit/s / 10 ms / 3×1200 B / 30 ms / seed-7 repro,
     - first-packet vs middle-packet loss,
     - ACK thresholds 1 and 2,
     - timer-only loss without ACK,
     - CE mark handling,
     - 2-packet shallow shared FIFO queue drops, and
     - `#12179` competing-flow holds.
   - Run Kani proofs (`rs/kongest/src/bbr3/proofs.rs`), `just rs fast kongest`, `just bench-cc`, `nix develop --command just bench-kuic count` (per `rs/kuic/AGENTS.md` if `rs/kongest/src/` changes), and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15220](https://github.com/moq-dev/moq/issues/15220)

## Related

- [Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.24/bbr3-probe-burst-estimate.md) - sibling `0.24` `rs/kongest` KBR probing quest
- [Tighten KBR's worst-case lossless capacity-drop tail on bulk flows](/quest/0.24/kongest-kbr-bulk-drop-tail.md) - sibling `0.24` `rs/kongest` KBR congestion-control quest
- [Extract kuic stack into moq-dev/kuic (renamed from moq-dev/web-transport)](/quest/0.24/extract-kuic-repo/README.md) - if `kongest` extracts with `kuic` before this lands, port the quest/fix into `moq-dev/kuic`
