# [S] Flag per-PID discontinuity_indicator across TS passthrough stitch seams

## Goal

Every `export ts --passthrough --stitch` identity takeover emits per-PID `discontinuity_indicator` seam packets (carrying the replacement's new PCR on the PCR PID) so downstream MPEG-TS receivers and `import ts` cleanly reset their clocks per ISO 13818-1 instead of observing undeclared backward or forward PCR jumps. `doc/bin/ts.md` documents the seam packets and relaxes the "verbatim from that group start" wording across stitch seams.

Non-goals: same-PCR-timeline splicing between redundant importers, rewriting PCR/PTS/DTS values across seams, or altering non-stitched passthrough output.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11936](https://github.com/moq-dev/moq/issues/11936)): ✅ emit per-PID `discontinuity_indicator` seam packets across every passthrough stitch takeover + update `doc/bin/ts.md` (rejected: adding a same-PCR-timeline splicing quest now).

Guidance:

1. **Emit seam packets in `rs/moq-mux/src/container/ts/release.rs`**:
   - Track the set of active PIDs emitted before a stitch takeover (excluding null PID `0x1FFF`), and when `Release::switch_clock` / `Release::take_over` transitions to a replacement identity (`resume_clock == false` after at least one run has been released), synthesize adaptation-only 188-byte MPEG-TS discontinuity packets ahead of the replacement's first packets (reusing or sharing `export.rs`'s `flags()` adaptation-field builder at `rs/moq-mux/src/container/ts/export.rs:5131` so semantic and passthrough seams format identically per ISO 13818-1 §2.4.3.5):
     - Set each seam packet's continuity counter to `(first_cc - has_payload) mod 16` (payload flag 0, adaptation field flag 1, `discontinuity_indicator = 1`), where `has_payload` is `1` if the replacement's first packet on that PID carries a payload and `0` if it is adaptation-only (since only payload packets advance CC per ISO 13818-1 and `rs/moq-mux/src/container/ts/export.rs:4683`, avoiding an unflagged counter advance on adaptation-only PCR packets such as PID 33 in `passthrough_test.rs:190` / `test/ts/pcr-timing.py:161`).
     - On the replacement's PCR PID, also carry the replacement's initial PCR value (extracted from the replacement's opening run before its first PCR packet goes out).
     - On each other previously-seen PID (or each PID appearing across the seam), emit an adaptation-field-only packet with `discontinuity_indicator = 1` and the aligned `(first_cc - has_payload) mod 16` counter so continuity-counter breaks and clock changes on every PID are declared rather than treated as packet loss or clock faults.
   - Ensure non-stitched output (normal steady playback, and initial join before any packet has gone out) remains strictly byte-verbatim with zero injected packets.
   - Check interaction with `--rtp` / `Release::discontinuity()` counter and `Going` byte billing (`self.bill.deliver(...)`) so synthetic seam packets do not corrupt billing offsets or break RTP anchoring invariants.
2. **Update docs and passthrough restart harness (`doc/bin/ts.md`, `doc/bin/cli.md`, `release.rs` rustdoc, `test/ts/passthrough.py`)**:
   - Update the `--follow` / `--stitch` paragraph in `doc/bin/ts.md` (around lines 229–235), `doc/bin/cli.md` (around lines 631–635), and `Release` rustdoc (`rs/moq-mux/src/container/ts/release.rs:51-58`) to document the per-PID `discontinuity_indicator` seam packets ahead of the replacement's verbatim packets, relaxing the previous "verbatim from that group start" claim at the seam itself.
   - Update `test/ts/passthrough.py` (`place()`, exercised by `test/ts/run.sh --passthrough --restart`) to recognize the expected per-PID `discontinuity_indicator` seam packets across a stitch restart instead of rejecting them as rewritten/duplicated packets.
3. **Tests**:
   - Add tests in `rs/moq-mux/src/container/ts/export_test.rs` (or `release` tests) stitching across two identities whose replacement PCR steps backward (e.g. −500 ms) and forward (e.g. +1 s), including an adaptation-only PCR PID packet, asserting:
     - Every PID active across the seam gets a valid 188-byte `discontinuity_indicator` packet with aligned continuity counter `(first_cc - has_payload) mod 16`, with the PCR PID carrying the replacement's PCR.
     - `moq-mux`'s TS meter (`rs/moq-mux/src/container/ts/stats.rs`) reports both `pcr_discontinuity_indicator_error == 0` and `continuity_count_error == 0`.
     - Feeding the stitched output back into `import ts`:
       - Passthrough `import ts` splices both declared breaks (backward −500 ms and forward +1 s) without treating them as unflagged clock faults.
       - Semantic `import ts` continues cleanly on the flagged forward (+1 s) step, and deliberately republishes as a flagged rewind (`Step::Rewind { flagged: true }`, `rs/moq-mux/src/container/ts/step.rs:692`, `republish.rs:214`, matching existing regression `import.rs:8926`) when PCR and media timestamps genuinely step backward together, rather than treating it as an unflagged fault (`flagged: false`).

Public API: none. Wire: none.

## Closes

- [#11936](https://github.com/moq-dev/moq/issues/11936)
