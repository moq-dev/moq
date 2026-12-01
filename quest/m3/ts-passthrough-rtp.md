# [M] Stream-clocked RTP egress on passthrough for ST 2022-7 pairs

## Goal

`moq export ts --passthrough --rtp udp://HOST:PORT` (backed by a small stream-clocked RTP packetizer in `moq-mux`) emits constant-rate 7-TS-packet RTP datagrams (payload type 33) whose boundaries and sequence numbers derive deterministically from the stream's PCR at its `muxRate` plus wall-clock 33-bit wrap count, so two independent MoQ legs merge hitlessly on an ST 2022-7 IRD across late joins, single-leg restarts, and PCR wraps.

Non-goals: VBR/unpaced sources (refused loudly), semantic mode RTP egress, or SMPTE 2022-1/2 FEC.

## Plan

Reported in [moq-dev/moq#10120](https://github.com/moq-dev/moq/issues/10120) by a broadcaster trialling ST 2022-7 IRDs behind two independent MoQ relays and importers.

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit):
- ✅ Include stream-clocked RTP egress for CBR passthrough (rejected: deferring `#10120`; keeping RTP out of process).
- ✅ Put the stream-clocked RTP packetizer in `moq-mux` and expose `--rtp udp://HOST:PORT` + `--ssrc` on `moq export ts --passthrough` (rejected: CLI-only implementation with no library packetizer).

Implementation guidance:
- Scope strictly to constant-rate passthrough sources (where packet position follows from PCR at `muxRate`); fail loudly when `muxRate` is absent or unstable.
- Emit 7 TS packets (1,316 bytes) per RTP datagram, payload type 33, configurable SSRC (`--ssrc`, deterministic default), RTP 90 kHz timestamp from the datagram's PCR, and 16-bit RTP sequence number = `datagram_index mod 2^16`.
- Derive `datagram_index` from the stream's PCR position at `muxRate` rather than importer packet counts (so two independent importers of one contribution agree), counting 33-bit PCR wraps from wall clock so a leg restarted on the other side of a 26.5 h wrap still aligns with its partner.
- Withhold any datagram a leg cannot fill identically to its partner (e.g., partial run at join or across a loss gap) rather than padding it with nulls, so an ST 2022-7 merger never accepts a padded datagram over the partner's intact one.
- Tests (paused clock): two legs with late join, single-leg restart, synthetic restart across a 33-bit PCR wrap, and single-leg loss verifying withheld datagrams are not sent while surviving datagrams match sequence number, RTP timestamp, and payload byte-for-byte.

Public API: additive stream-clocked RTP packetizer in `moq-mux` and `--rtp` / `--ssrc` flags on `moq export ts --passthrough`. Wire: standard RFC 2250 / SMPTE ST 2022-7 RTP over UDP egress; no MoQ wire change.

## Required

- [MPEG-TS passthrough carries raw 188-byte packets and converges with MSFTS](/quest/m2/ts-passthrough-msfts.md) - settles passthrough track framing

## Closes

- [#10120](https://github.com/moq-dev/moq/issues/10120)
