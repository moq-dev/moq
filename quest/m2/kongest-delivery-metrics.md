# [M] kongest hands every controller public raw delivery metrics

## Goal

Every `kongest::Controller`, built in or an application's own, receives the
same per-packet inputs: raw delivery metrics that kongest's shared accounting
stamps on each sent packet and hands back on its acknowledgement or loss, in
public fields. No controller input is `pub(crate)`, and no controller keeps
the connection's delivery accounting itself, so an outside crate can build a
delivery-rate (BBR-family) controller from what kongest publishes.

Non-goals: a public rate sampler (BBR3 keeps its rate math private, reading
the public inputs), and receive timestamps (the
[realtime bake-off](/quest/m5/quic-realtime.md) owns them).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of
[congestion-custom](/quest/m2/congestion-custom.md)):

- ✅ kongest publishes raw metrics, not hidden per-packet state (rejected:
  documenting that outside controllers can't keep per-packet state; exporting
  BBR3's sampler; an opaque per-packet slot). Today `on_sent` returns a
  `kongest::Packet` whose fields (BBR draft-07's `P.delivered`,
  `delivered_time`, `first_send_time`, `lost`, `tx_in_flight`,
  `is_app_limited`) are all `pub(crate)` (`rs/kongest/src/rate.rs`), and only
  BBR3 fills them, through its private `rate::Sampler`
  (`rs/kongest/src/bbr3/mod.rs` `on_sent`); CUBIC and SCReAM return
  `Packet::default()`. A sampler is published only if it is generic.
- ✅ Stamped delivery metrics (rejected: passing only packet numbers, which
  makes every delivery-rate controller re-implement accounting and keep a
  per-connection map beside the transport's sent-packet slots; passing both).
  kongest's shared accounting, which the transport drives once per send, ack,
  and loss, keeps the connection's counters (delivered, delivered time, first
  send time, lost, in flight, app-limited) and stamps each packet with their
  values at send. `Acked` and `Lost` carry that stamp, and every ack and loss
  callback carries the current counters (a loss timer can declare packets
  lost with no ACK following), all public. Per-packet storage stays in the
  transport's slots.

Guidance for the PR:

- The accounting is the draft's delivery-rate-estimation bookkeeping, which
  is algorithm-neutral: move the counter and stamping half of
  `rate::Sampler` into it, and leave BBR3 the part that turns a stamp and the
  counters into its rate sample.
- The accounting's lifetime is the controller's: kuic builds a controller
  per path (`rs/kuic/src/connection/paths.rs`), so a new path starts fresh
  counters, and NAT rebinding and fallback to a previous path clone or restore
  them along with its controller.
- Marking the app-limited interval stays the controller's call too: BBR3
  marks it from ProbeRTT and Startup on its own
  (`rs/kongest/src/bbr3/mod.rs` `handle_probe_rtt`, `on_probe_filled`), not
  only on the transport's starvation report, so the controller can mark the
  shared accounting before the next packet is stamped.
- `Controller::on_sent` stops returning per-packet state; the transport asks
  the accounting for the stamp instead. kuic's sent-packet slot keeps one
  stamp, no larger than today's `Packet` (see
  [idle-conn-memory's quic-state](/quest/m3/idle-conn-memory/quic-state.md)
  for why its size matters).
- Lab-only per-packet fields, such as GCC's probe cluster, follow the same
  rule under the `lab` feature: `on_sent` gets the stamp mutably and writes
  them as public fields of it, since `Acked`/`Lost` carry no key a controller
  could match its own state by. Never `pub(crate)` inputs.
- Verify a second way: BBR3's and CUBIC's results on kuic's sim comparison
  (`just rs quic-sim`) and their existing tests are unchanged, and a test
  controller outside kongest (a dev crate or integration test using only
  the public API) computes the same delivery rate BBR3 does over a sim run.
- Breaking for kongest (`Controller::on_sent`, `Packet`), so it lands before
  the `0.22.0` cut; the PR's Impact section carries the migration note.

## Related

- [Realtime uplink congestion control](/quest/m5/quic-realtime.md) - its candidates read the same public inputs
