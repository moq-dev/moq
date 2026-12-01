# [M] Harden TS passthrough memory, stall shedding, warm stitch, and follower priming

## Goal

`ts::Passthrough`, `ts::Release`, and `ts::Follower` bound heap amplification and pending object queues, shed overdue buffered runs on sink stalls instead of bursting, keep the old passthrough track playing during `--stitch` acquisition, and never lose a reconnected publisher during `Follower::new` priming.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ fix all passthrough and follower defects found in the audit in `m3` after [ts-passthrough-msfts](/quest/m2/ts-passthrough-msfts.md) settles raw passthrough framing (rejected: bug-only plan without passthrough/SRT work; deferring).

Concrete defects to fix (each with a regression test):
1. **8x RSS amplification & unbounded object queue** (`rs/moq-mux/src/container/ts/passthrough.rs:524,536-543,714`): replace per-object `BytesMut::with_capacity(1504)` with a reusable split buffer so small objects do not pin 1,504 bytes invisible to `moq-net`'s cache governor, and bound queued object count (not only payload bytes) before `Error::PcrGap`.
2. **Flagged forward PCR jump & `mux_rate` wipe** (`passthrough.rs:579-594`, `mux_rate.rs:131-136`): stop a flagged forward PCR jump from advancing MoQ group start timestamps by hours inside one broadcast identity (which triggers `moq-net` `Start::Live { max }` eviction of the pre-break group tail), and avoid wiping a valid `muxRate` from the catalog for 2 s across a routine clock discontinuity on the same CBR multiplex.
3. **Co-resident `mux_rate` clobber, EOF probe, stream-type drift, and hygiene** (`passthrough.rs:50-62,315,427-431,453-466,741-751,856-862`): stop the first `record()` from overwriting a co-resident lane's `mux_rate`; tighten `probe_packet_size(true)` so a single stray `0x47` at EOF is not accepted as 188-byte TS; call `mux_rate.discontinuity()` immediately on `pcr_pid` remap; share `VIDEO_STREAM_TYPES` with `psi.rs:449-454`; drain `scratch` before returning mid-buffer errors; expose or remove the unread `crc_errors` field.
4. **`Release` stall shedding, warm stitch, billing, and errors** (`rs/moq-mux/src/container/ts/release.rs:184-212,269-383,401-408,467-499`):
   - Call `source.isolate()` and `source.bill()` in `Release::new`, billing payload bytes on emission as `Export` does.
   - Call `jitter.shed()` when a stalled sink falls behind instead of dumping overdue runs in a burst.
   - Keep the old track playing while `--stitch` acquires the replacement (warm handoff like `Export::followed`), and require a group start on the new identity rather than emitting mid-group packets because `self.released` stayed `true`.
   - Refuse data-only or MPEG-2-only demuxed broadcasts (non-empty `mpegts.tracks` or `text.renditions`) instead of hanging silently.
   - Expose `Release::discontinuity(&self) -> u64` for downstream pacers such as `moq-srt`.
5. **`Follower::new` priming race** (`rs/moq-mux/src/container/ts/follower.rs:198-222,495-498`): check `broadcast.is_clone(&self.export.source().broadcast())` in the `Some(identity)` arm so a publisher that reconnected while `catalog().await` ran is treated as `Serving::Return(broadcast)` rather than discarded as `Serving::Ours`.

Public API: additive `ts::Release::discontinuity(&self) -> u64`. Wire: none.

## Required

- [MPEG-TS passthrough carries raw 188-byte packets and converges with MSFTS](/quest/m2/ts-passthrough-msfts.md) - settles passthrough object framing before editing `passthrough.rs` and `release.rs`
