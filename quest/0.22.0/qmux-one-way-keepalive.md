# [XS] Keep older one-way QMux senders alive from Rust and JS receivers

## Goal

Both `rs/kuic` and `js/qmux` QMux receivers send a `QX_PING` after one third of the negotiated idle timeout without outbound sends even while continuously receiving inbound data, keeping older `qmux 0.7.x` one-way senders (with independent RTT probes disabled) from timing out.

Non-goals: wire format or public API changes.

## Plan

- Mirror the receiver-side keep-alive fix from [moq-dev/web-transport#660](https://github.com/moq-dev/web-transport/pull/660) in both `rs/kuic/src/connection/mux/timer.rs` (`probe_at`) and `js/qmux/src/session.ts` (`#idleLoop`).
- Currently both schedule keep-alive probes from `last_recv.max(last_ping) + interval`, so continuous inbound datagrams or frames suppress `QX_PING` indefinitely whenever independent RTT probes are off (always the case in `js/qmux`, and configurable in `rs/kuic`), leaving older `qmux 0.7.x` one-way senders without any inbound frame to refresh their idle deadline.
- Track outbound send activity and also schedule a `QX_PING` after `idle / 3` without sending while inbound frames keep arriving, preserving existing idle-timeout rules (one send-reset credit per receive, vanished peers still time out) and backpressure gating.
- Add paused-clock tests in both `rs/kuic` and `js/qmux` exercising continuous inbound datagrams with no other outbound traffic (and RTT probes disabled in `rs/kuic`), verifying a `QX_PING` is emitted before the sender's idle deadline and failing with the outbound trigger removed.

Public API: none. Wire: none.

## Closes

- [#11630](https://github.com/moq-dev/moq/issues/11630)

## Related

- [Jitter kuic's QMux keep-alive probes like its QUIC ones](/quest/0.22.x/qmux-keepalive-jitter.md) - touches the same `rs/kuic/src/connection/mux/timer.rs` timer schedule
