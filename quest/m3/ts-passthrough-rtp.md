# [M] Stream-clocked RTP egress on passthrough for ST 2022-7 pairs

## Goal

`moq export ts --passthrough --rtp udp://HOST:PORT` (backed by a small stream-clocked RTP packetizer in `moq-mux`) emits constant-rate 7-TS-packet RTP datagrams (payload type 33) whose boundaries and sequence numbers derive deterministically from the stream's PCR anchors at an exact agreed multiplex rate plus wall-clock 33-bit wrap count, so two independent MoQ legs merge hitlessly on an ST 2022-7 IRD across late joins, single-leg restarts, and PCR wraps.

Non-goals: VBR or drifting/unlocked sources (refused loudly or withheld), semantic mode RTP egress, or SMPTE 2022-1/2 FEC.

## Plan

Reported in [moq-dev/moq#10120](https://github.com/moq-dev/moq/issues/10120) by a broadcaster trialling ST 2022-7 IRDs behind two independent MoQ relays and importers.

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit):
- ✅ Include stream-clocked RTP egress for CBR passthrough (rejected: deferring `#10120`; keeping RTP out of process).
- ✅ Put the stream-clocked RTP packetizer in `moq-mux` and expose `--rtp udp://HOST:PORT`, `--ssrc`, and exact `--mux-rate` on `moq export ts --passthrough` (rejected: CLI-only implementation with no library packetizer).

Implementation guidance:
- Scope strictly to constant-rate passthrough sources where TS packet positions follow deterministically from PCR at an exact agreed CBR rate; fail loudly if `--mux-rate` is missing or if the incoming stream's PCR-to-packet cadence drifts off that exact rate.
- **Never multiply absolute PCR by `mux_rate::Meter`'s measured `catalog.muxRate`**: `mux_rate::Meter` (`rs/moq-mux/src/container/ts/mux_rate.rs`, `AGREEMENT = 20`, `DRIFT = 10`) is an approximate meter whose published value differs by tens to hundreds of b/s between two independent importers that join at different times, which would diverge by thousands of datagrams over a 26.5 h PCR epoch and prevent ST 2022-7 merging.
- Instead, require an explicit exact `--mux-rate <bps>` configured identically on both legs (alongside `--ssrc`):
  - On join or after a loss/discontinuity gap, anchor the packet index on a received PCR packet by computing its unwrapped 27 MHz PCR (`wrap_count * PCR_WRAP + pcr`, where `wrap_count = round((wall_ticks - pcr) / PCR_WRAP)` from NTP-synced wall clock so legs started on opposite sides of a 26.5 h wrap compute the exact same integer wrap count) and snapping `packet_index = round(unwrapped_pcr * mux_rate / (PACKET_BITS * PCR_HZ))`.
  - Between PCRs, advance `packet_index` by exact `+1` per received 188-byte TS packet rather than recomputing per packet, and verify every subsequent PCR packet matches the running `packet_index` within sub-packet tolerance. If a PCR deviates past half a packet (indicating loss, a discontinuity, or a wandering/non-locked muxer), withhold incomplete/unaligned datagrams and re-anchor on the next verified PCR (or fail loudly if the stream persistently disagrees with `--mux-rate`).
- Emit 7 TS packets (1,316 bytes) per RTP datagram aligned to `packet_index % 7 == 0`, payload type 33, configured SSRC (`--ssrc`, deterministic default), RTP 90 kHz timestamp from the datagram's PCR, and 16-bit RTP sequence number = `(packet_index / 7) mod 2^16`.
- Withhold any datagram a leg cannot fill identically to its partner (e.g., partial run at join or across a loss gap) rather than padding it with nulls, so an ST 2022-7 merger never accepts a padded datagram over the partner's intact one.
- Tests (paused clock): two legs fed by two independent importers joining at different times (confirming identical RTP sequence numbers, timestamps, and payloads even when the importers' measured `catalog.muxRate` values differ), late join, single-leg restart, synthetic restart across a 33-bit PCR wrap, single-leg loss verifying withheld datagrams are not sent while surviving datagrams match byte-for-byte, and refusal/withholding on a drifting or wrong-rate multiplex.

Public API: additive stream-clocked RTP packetizer in `moq-mux` and `--rtp` / `--ssrc` / `--mux-rate` flags on `moq export ts --passthrough`. Wire: standard RFC 2250 / SMPTE ST 2022-7 RTP over UDP egress; no MoQ wire change.

## Required

- [MPEG-TS passthrough carries raw 188-byte packets and converges with MSFTS](/quest/m2/ts-passthrough-msfts.md) - settles passthrough track framing

## Closes

- [#10120](https://github.com/moq-dev/moq/issues/10120)
