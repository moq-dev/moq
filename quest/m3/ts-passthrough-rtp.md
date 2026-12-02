# [M] Stream-clocked RTP egress on passthrough for ST 2022-7 pairs

## Goal

`moq export ts --passthrough --rtp udp://HOST:PORT` (backed by a small stream-clocked RTP packetizer in `moq-mux`) emits constant-rate 7-TS-packet RTP datagrams (payload type 33) whose boundaries, sequence numbers, and 90 kHz RTP timestamps derive deterministically from the stream's PCR anchors at an exact agreed multiplex rate (`--rtp-rate`) plus wall-clock 33-bit wrap count, so two independent MoQ legs merge hitlessly on an ST 2022-7 IRD across late joins, single-leg restarts, and PCR wraps.

Non-goals: VBR or drifting/unlocked sources (refused loudly or withheld), semantic mode RTP egress, or SMPTE 2022-1/2 FEC.

## Plan

Reported in [moq-dev/moq#10120](https://github.com/moq-dev/moq/issues/10120) by a broadcaster trialling ST 2022-7 IRDs behind two independent MoQ relays and importers.

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit):
- ✅ Include stream-clocked RTP egress for CBR passthrough (rejected: deferring `#10120`; keeping RTP out of process).
- ✅ Put the stream-clocked RTP packetizer in `moq-mux` and expose `--rtp udp://HOST:PORT`, `--ssrc`, and `--rtp-rate` on `moq export ts --passthrough` (rejected: CLI-only implementation with no library packetizer).

Implementation guidance:
- Scope strictly to constant-rate passthrough sources where TS packet positions follow deterministically from PCR at an exact agreed CBR rate; fail loudly if `--rtp-rate` is missing or if the incoming stream's PCR-to-packet cadence drifts off that exact rate.
- **Keep `--mux-rate` separate from `--rtp-rate`**: `--mux-rate` already exists on `moq export ts` (`rs/moq-cli/src/args.rs`, `Transport::mux_rate`) meaning "pad semantic output with null packets to this rate", and `Transport::passthrough` explicitly declares `conflicts("--mux-rate")`. Preserve that conflict and use a distinct `--rtp-rate <bps>` flag for stream-clocked RTP slot indexing (avoiding overloaded CLI semantics).
- **Never multiply absolute PCR by `mux_rate::Meter`'s measured `catalog.muxRate`**: `mux_rate::Meter` (`rs/moq-mux/src/container/ts/mux_rate.rs`, `AGREEMENT = 20`, `DRIFT = 10`) is an approximate meter whose published value differs by tens to hundreds of b/s between two independent importers that join at different times, which would diverge by thousands of datagrams over a 26.5 h PCR epoch and prevent ST 2022-7 merging.
- **Deterministic PCR anchoring without `.5`-phase split-brain**:
  - Require an explicit exact `--rtp-rate <bps>` configured identically on both legs (alongside `--ssrc`).
  - On join or after a loss/discontinuity gap, do not round from a single PCR packet (a stream whose constant PCR phase sits near `x.5` packets with +/-500 ns jitter would round up on one leg and down on the other, shifting every datagram by 1 packet). Instead, acquire over a short window of consecutive verified PCR packets, computing each PCR's unwrapped 27 MHz value (`wrap_count * PCR_WRAP + pcr`, where `wrap_count = round((wall_ticks - pcr) / PCR_WRAP)` from NTP-synced wall clock so legs started on opposite sides of a 26.5 h wrap compute the exact same integer wrap count) and averaging the residual `unwrapped_pcr_k - packet_offset_k * T_pkt` across the acquisition window before snapping `anchor_packet_index`.
  - Decline acquisition loudly whenever the window's averaged phase lies within its own error bound of a `0.5` packet rounding boundary, not only when the measured spread crosses it: two jittery legs whose windows average 0.49 and 0.51 each pass a spread check, settle one packet apart, and then stay inside the tracking tolerance below. The bound is the PCR's +/-500 ns accuracy plus the window average's error (the measured spread over the window), and the accuracy term stays even at zero measured spread: two importers can each see a constant PCR error of opposite sign, measure no spread, and round apart. A stream whose phase sits in that band, jitter-free `.5` included, is refused loudly; supporting it would need a shared phase reference between legs, which this quest does not add.
  - `Release` hands the packetizer each cut, skipped group, and late drop it already knows of. Packets after one get no `packet_index` and emit no datagram until a verified PCR acquisition window re-anchors them, since counting `+1` per received packet cannot see a loss before the next PCR.
  - Once anchored, advance `packet_index` by exact `+1` per received 188-byte TS packet between PCRs, and verify every subsequent PCR against the **anchored phase** (`anchor_pcr + (packet_index - anchor_packet_index) * T_pkt`, not against the integer `0.0` grid) within a tolerance such as `+/-0.5` packet. Checking against the anchored phase ensures a stream anchored near the `.5` band has near-zero tracking residual and never chatters or spuriously re-anchors. If a PCR deviates beyond that tolerance (indicating loss, a discontinuity, or a wandering/non-locked muxer), withhold incomplete/unaligned datagrams and re-anchor on the next verified acquisition window (or fail loudly if the stream persistently disagrees with `--rtp-rate`).
- Emit 7 TS packets (1,316 bytes) per RTP datagram aligned to `packet_index % 7 == 0`, payload type 33, configured SSRC (`--ssrc`, deterministic default), 16-bit RTP sequence number = `(packet_index / 7) mod 2^16`, and deterministic 90 kHz RTP timestamp for every datagram (whether or not it contains a PCR): `rtp_ts = (u128::from(packet_index) * u128::from(PACKET_BITS) * 90_000 / u128::from(rtp_rate)) as u32` (mod `2^32`).
- Withhold any datagram a leg cannot fill identically to its partner (e.g., partial run at join or across a loss gap) rather than padding it with nulls, so an ST 2022-7 merger never accepts a padded datagram over the partner's intact one.
- Tests (paused clock): two legs fed by two independent importers joining at different times (confirming identical RTP sequence numbers, RTP timestamps on both PCR-bearing and non-PCR datagrams, and payloads even when the importers' measured `catalog.muxRate` values differ); a CBR multiplex whose PCR phase sits at `.5` packets (jitter-free, and with +/-500 ns jitter, and with opposite constant PCR errors on the two legs, each refused loudly with no datagram rather than a silent 1-packet split); one whose phase sits just outside that band (verifying identical `packet_index` with zero re-anchor chatter); late join; single-leg restart; synthetic restart across a 33-bit PCR wrap; single-leg loss verifying withheld datagrams are not sent while surviving datagrams match byte-for-byte; CLI `--passthrough --mux-rate` still rejected while `--passthrough --rtp --rtp-rate` succeeds; and refusal/withholding on a drifting or wrong-rate multiplex.

Public API: additive stream-clocked RTP packetizer in `moq-mux` and `--rtp` / `--ssrc` / `--rtp-rate` flags on `moq export ts --passthrough`. Wire: standard RFC 2250 / SMPTE ST 2022-7 RTP over UDP egress; no MoQ wire change.

## Required

- [MPEG-TS passthrough carries raw 188-byte packets and converges with MSFTS](/quest/m2/ts-passthrough-msfts.md) - settles passthrough track framing

## Closes

- [#10120](https://github.com/moq-dev/moq/issues/10120)
