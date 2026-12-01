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
- Add `Mpeg2ts` (`"mpeg2ts"`) to `moq_msf::Packaging` (`rs/moq-msf/src/lib.rs`) and `PackagingSchema` (`js/msf/src/catalog.ts`), plus the MSFTS unmodified-mode track fields (`mpeg2tsMode` `unmodified-program` / `unmodified-multiplex`, `mpeg2tsPacketSize`, `mpeg2tsRandomAccess`, and `mpeg2tsMuxRate` per `draft-gregoire-moq-msfts`).
- Switch `ts::Passthrough` (`rs/moq-mux/src/container/ts/passthrough.rs`) from `Wire::legacy(Kind::Data)` to `Wire::raw(Kind::Data)` (`rs/moq-mux/src/container/raw.rs`) so every MoQ object payload is raw 188-byte TS packets with zero prefix (retaining `moq-net` transport timestamps on timed tracks while emitting byte-exact MSFTS payloads), and declare the track in both Hang (`mpegts.passthrough`) and MSF (`packaging: "mpeg2ts"`).
- Update `ts::Release` (`rs/moq-mux/src/container/ts/release.rs`) to accept both Hang `mpegts.passthrough` and MSF `packaging: "mpeg2ts"` tracks (`unmodified-program` / `unmodified-multiplex`), reading raw 188-byte payloads directly and deriving object PCR times from the stream packets when the transport/publisher provides no frame timestamp (as an external `moq-transport` MSFTS publisher like `openmoq/moq2ts` does, handling PCR wraps, discontinuities, and objects without a leading PCR cleanly).
- Update `drafts/draft-lcurley-moq-mpegts.md` and `doc/bin/ts.md` (including fixing the stale note claiming MSF cannot name passthrough tracks).
- Verify both directions: `import ts --passthrough -> relay -> export ts --passthrough` under both `--catalog-format hang` and `--catalog-format msf` (over both `moq-lite` and `moq-transport`), plus catalog/payload parity with `openmoq/moq2ts` (`moq-dev/moq#3731`).

Public API: additive `moq_msf::Packaging::Mpeg2ts`, `@moq/msf` `"mpeg2ts"` packaging, and MSFTS metadata fields. Wire: breaking change to unpublished `moq-mpegts-01` passthrough object framing (switches from `legacy` timestamp-prefixed to `raw` 188-byte packets).

## Closes

- [#3731](https://github.com/moq-dev/moq/issues/3731)
