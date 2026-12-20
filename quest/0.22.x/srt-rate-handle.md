# [M] moq-srt per-connection rate handle

## Goal

An embedder can give each `moq-srt` connection a bitrate cap through a rate
handle that stays valid across live rate updates. An SRT pull never sends
more media payload than the cap plus a burst, retransmits included, and an
SRT publish past the cap plus burst is closed with a reason the embedder can
log. The cap counts payload, as the QUIC receive
cap does (its send cap counts whole ack-eliciting packets, QUIC overhead
included), but which payload depends on who muxes. On a pull, it is media payload: TS,
SRT, and UDP overhead sits outside it, because moq-srt picks the muxing and
packet sizes, so the overhead per payload byte is fixed and a viewer can't
inflate it. On a publish, it is the MPEG-TS payload the SRT socket yields,
TS headers, adaptation fields, and padding included, because the publisher
picks the muxing and could otherwise pad without limit. SRT and UDP
headers stay outside both. This backs
moq.pro's ingest and egress caps.

## Plan

Stage one, the publish half, shipped in
[#12348](https://github.com/moq-dev/moq/pull/12348): `Import::rate`,
`Error::RateLimited`, the pre-demux TS charge, a local abort on a failed
ingest, and live cap changes. What remains is the pull half: `Export::rate`,
pacing, group skips, and charging retransmissions.

The fork is kodecs's `kodecs-srt` (decided 2026-11-30), so the sender hook lands in
`kodecs-srt` first and reaches `moq-srt` through a version bump.

Decided 2026-10-20 (maintainer): planned upstream now, because moq.pro's SRT
enforcement needs it and nobody owned it.

- Target `kodecs-srt`, the [SRT fork](https://github.com/moq-dev/kodecs/tree/main/kodecs-srt), which replaced
  the plan to drive upstream `srt-protocol` from the shared-socket driver
  (decided 2026-11-28, maintainer, on
  [moq-dev/moq#9776](https://github.com/moq-dev/moq/issues/9776)). The hook
  goes in the fork's sender, and the shared socket isn't needed for it.
- Pull: pace the TS packets each frame muxes into, charging their media
  contribution, rather than whole frames, so a frame larger than the burst
  is released gradually instead of waiting forever or exceeding cap plus
  burst. Decide drops only before a group starts: past cap plus burst, skip
  to the next group; dropping 188-byte TS packets would leave partial
  frames. As in WHEP, a group (or
  frame) larger than the burst is paced through to its end.
  Retransmissions draw from the same bucket, and one with no credit left is
  skipped, which needs a hook in the fork's sender.
- Publish: SRT has no receiver backpressure, so meter the received TS bytes
  before demuxing and close the established session past cap plus burst. A
  CBR encoder's null packets count, so an embedder sizes the cap to the
  publisher's mux rate, not its media bitrate. An established SRT
  shutdown carries no reason, and `Forbidden` is a handshake rejection sent
  only before `accept`, so it stays for admission refusals; the rate-limit
  reason goes to the embedder instead.
- Burst defaults to about one second of the cap, as on QUIC.
- Tests: a capped pull stays under cap plus burst, including a single frame
  larger than the burst, which still arrives; two pulls with different
  caps, each reporting every packet lost for several burst windows, stay
  under their own; a publisher over the cap is closed mid-session, apart from
  a `Forbidden` admission refusal; a publisher whose TS mux rate, padding
  included, stays under the cap is untouched; under the cap nothing changes.

Public API: a rate handle and a rate-limit close reason on moq-srt's server.
The handle is `moq_net::bandwidth::Limit`, the one WHIP enforces
(2026-11-07, maintainer, /quest-plan from the API shape audit), not a
moq-srt copy. An ingest, `Publish::accept` or `Client::pull`, takes it as
`moq_srt::Import::rate`. The 2026-11-16 plan put it on `moq_mux::Ingest`, but
[#10686](https://github.com/moq-dev/moq/pull/10686) later removed
`Ingest::rate` because the other gateways ignored it, and moved WHIP's cap
onto `whip::Request::rate`. The egress cap is a field on `moq_srt::Export`,
which both `Play::accept` and a dial-out `Client::publish` take, never a
`with_*` setter. Wire: none.

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#355](https://github.com/moq-dev/kodecs/pull/355)
  adds `DuplexConnection::next_packet_with`, the sender hook that lets a
  driver charge or refuse each retransmission. It needs to merge and ship in
  a `kodecs-srt` release, and [moq-dev/moq#12169](https://github.com/moq-dev/moq/pull/12169)
  needs to land the 0.5 bump. Check with `cargo search kodecs-srt`.

## Closes

- [#10162](https://github.com/moq-dev/moq/issues/10162)
