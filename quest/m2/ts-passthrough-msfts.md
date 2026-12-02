# [M] MPEG-TS passthrough carries raw 188-byte packets and converges with MSFTS

## Goal

`moq import ts --passthrough` and `moq export ts --passthrough` (`ts::Passthrough` and `ts::Release`) carry raw 188-byte MPEG-TS packets with no Hang timestamp prefix, and interoperate through MSF catalogs (`packaging: "mpeg2ts"`, unmodified modes) with MSFTS implementations such as `openmoq/moq2ts`, while semantic mode (`TS -> Hang -> TS` via the `mpegts` Hang catalog extension) remains the default.

Non-goals: MSFTS Mode 3 (filtered per-PID TS packets), changing semantic mode's default Hang access-unit carriage, or splitting SPTS passthrough into multiple tracks.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit):
- ✅ Unify passthrough on raw 188-byte TS packets for both Hang and MSF catalogs, dropping the Hang `legacy` varint timestamp prefix (rejected: keeping Hang timestamp-prefixed framing beside raw MSFTS; read-only MSFTS interop).
- ✅ Keep semantic mode (demuxing elementary streams into Hang tracks with the `mpegts` catalog extension) as the default TS mode; MSFTS convergence applies to passthrough containers only.
- ✅ Place in `m2` before the `0.22.0` cut (rejected: `m3` after the cut): `passthrough.rs` has never shipped on `release` (`origin/release` carries `moq-mpegts-00` only), so landing this wire change in `m2` ships the final raw-packet passthrough wire format in `0.22.0` without a breaking release in the next cycle.

Implementation guidance:
- Add `Mpeg2ts` (`"mpeg2ts"`) to `moq_msf::Packaging` (`rs/moq-msf/src/lib.rs`, marking `Packaging` `#[non_exhaustive]` or noting the enum break before `0.22.0`) and `PackagingSchema` (`js/msf/src/catalog.ts`), plus the MSFTS unmodified-mode track fields (`mpeg2tsMode` `unmodified-program` / `unmodified-multiplex`, `mpeg2tsPacketSize`, `mpeg2tsRandomAccess`, and `mpeg2tsMuxRate` per `draft-gregoire-moq-msfts`).
- Update `ts::Passthrough` (`rs/moq-mux/src/container/ts/passthrough.rs`) to write raw 188-byte TS packet runs with zero container prefix and **no** zero-byte Hang discontinuity marker objects, so every object on a passthrough track is strictly a non-empty multiple of 188 bytes (`len > 0 && len % 188 == 0`) matching MSFTS `unmodified-program`/`unmodified-multiplex` bit-for-bit. Keep `moq-net` frame timestamps on timed `moq-lite` tracks for relay cache/staleness accounting, signal PCR discontinuities by starting a new group at the PCR break (carrying the source's own `discontinuity_indicator` / PCR step in the TS packets), and declare the track in both Hang (`mpegts.passthrough`) and MSF (`packaging: "mpeg2ts"`).
- Update `ts::Release` (`rs/moq-mux/src/container/ts/release.rs`) to accept both Hang `mpegts.passthrough` and MSF `packaging: "mpeg2ts"` tracks (`unmodified-program` / `unmodified-multiplex`):
  - Read passthrough objects through a dedicated raw 188-byte reader rather than `container::raw::Wire::decode` (`rs/moq-mux/src/container/raw.rs:74-77`), which rejects untimed tracks (`timestamp.scale().is_none()`) from external MSFTS publishers such as `openmoq/moq2ts`.
  - **Always** derive passthrough object times and PCR breaks directly from the PCRs inside the 188-byte TS packets (for both Hang and MSF, over both `moq-lite` and `moq-transport`), rather than falling back to PCR only when frame timestamps are absent. On `moq-transport` hops (draft-18/20/22, `rs/moq-net/src/ietf/version.rs:41-42`), every object in a group inherits its group's timestamp (`doc/concept/hang.md:194-198`), so trusting transport timestamps would burst whole groups at once; deriving timing and restarts from PCR solves `moq-transport` pacing, untimed MSFTS sources, and marker-free discontinuity detection in one path.
- Update `drafts/draft-lcurley-moq-mpegts.md` (confirming `-01` was never submitted to the IETF Datatracker, or recording under `-02` if it was; updating section `Objects` from `legacy` framing and rewriting `Mapping onto MSFTS` as direct carriage rather than timestamp stripping), `doc/concept/hang.md` (passthrough framing/timing and why passthrough uses raw packets across `moq-transport` hops via PCR derivation), and `doc/bin/ts.md` (including fixing the stale note claiming MSF cannot name passthrough tracks).
- Verify both directions: `import ts --passthrough -> relay -> export ts --passthrough` under both `--catalog-format hang` and `--catalog-format msf` (over both `moq-lite` and `moq-transport`, asserting paced PCR release rather than per-group bursts), plus catalog and byte-exact payload parity with `openmoq/moq2ts` ([moq-dev/moq#3731](https://github.com/moq-dev/moq/issues/3731)).

Public API: breaking (`!`) addition of `moq_msf::Packaging::Mpeg2ts` (since `Packaging` is not `#[non_exhaustive]`; consider adding `#[non_exhaustive]` in the same PR), plus `@moq/msf` `"mpeg2ts"` packaging and MSFTS metadata fields. Wire: breaking change to unpublished `moq-mpegts-01` passthrough framing (drops Hang `legacy` timestamp prefix and zero-byte discontinuity marker in favor of raw 188-byte TS packet runs).

## Waiting

- Maintainer: `moq import ts --passthrough --pcr-pid` paces on a PID the PMT may not name (`rs/moq-cli/src/args.rs`, `ts::Passthrough`), but the passthrough catalog entry carries only `track` and `random_access`, so `Release` deriving times from in-packet PCRs has no way to know which PID the publisher paced on and following the PMT's `PCR_PID` would pace on a different clock. Found re-reviewing [moq-dev/moq#10124](https://github.com/moq-dev/moq/pull/10124). How should `Release` learn the pacing PID?
  - Declare it in the catalog (Recommended) - add a `pcrPid` field to `mpegts.passthrough` (and the MSFTS field if the draft defines one); `Release` paces and detects breaks on it, falling back to the PMT's `PCR_PID` when none is declared, as for external MSFTS sources. Lands inside the catalog break this quest already makes.
  - Refuse the override on passthrough - `--pcr-pid` with `--passthrough` errors, and `ts::Passthrough::with_pcr_pid` is removed (or the passthrough importer rejects a PID other than the PMT's), so library publishers can't pace on a clock `Release` won't follow. No catalog change, but a source whose PMT names the wrong PCR PID can no longer be carried in passthrough.

## Closes

- [#3731](https://github.com/moq-dev/moq/issues/3731)
