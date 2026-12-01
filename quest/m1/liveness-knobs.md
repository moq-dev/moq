# [L] Derive session liveness from the idle timeout and PING interval alone

## Goal

Every QUIC and QMux session, in Rust and JS, keeps a peer alive, reports it
`Stale`, and closes it from two knobs, `idle_timeout` and `ping_interval`, and
the unreleased soft/hard keep-alive surface is gone before the `0.22.0` cut
publishes it.

- A session that can probe sends its unheard PING at the configured
  `ping_interval` when it is shorter than the negotiated idle timeout, else at
  3/10 of the effective idle timeout. A peer can't raise that rate: the
  effective idle timeout the interval derives from is floored (at three PTOs
  on QUIC, at one shared constant on QMux in Rust and JS), while a configured
  `ping_interval` is local and not floored.
- `Session::liveness()` reports `Stale` once the peer has been unheard for
  twice the effective probe interval and `Live` on the next packet heard. It
  stays `Option<Liveness>`: `None` where nothing can probe (browser
  WebTransport, qmux-00).
- Only the idle timer closes a quiet peer.
- One probe path: kuic's congestion-window- and pacer-bypassing probe is the
  only unheard-PING path, for every session.
- Per-session tuning after admission and on dial goes through
  `kuic::Limits.ping_interval`, which replaces `transport::Config`'s own
  `ping_interval` field; there is no per-session idle timeout.
- QMux and WebSocket sessions take `quic.idle_timeout`; the WebSocket Ping is
  internal and runs only on qmux-00.

Non-goals: the relay's `[limits.peer.quic] ping_interval` key and route
demotion, which [stale-route
demotion](/quest/m1/stale-route-demotion.md) adds on top of this; new
wire messages; FFI or binding changes (they already carry `idle_timeout` and
`ping_interval`).

## Plan

Decided 2026-12-01 (maintainer, `/quest-run` after `/quest-advice` on
[moq-dev/moq#9838](https://github.com/moq-dev/moq/pull/9838), whose
keep-alive half drew findings for several review rounds because the API had
too many overlapping liveness knobs; the read-only inventory counted 13 across
kuic, qmux, moq-net, moq-tokio, the relay, JS and FFI):

- ✅ Shape A′: keep only `idle_timeout` and `ping_interval`, under the names
  as shipped (rejected: the inventory's shape A, with stale at
  `ping_interval + PTO` and a per-peer `idle_timeout`; shape B, an opt-in
  `stale_after` knob; patching soft/hard in place; shape C, idle timeout only
  with a constant NAT cap, which can't demote fast while closing slow).
  - The retired `quic.keep_alive` key keeps pointing at `ping_interval`.
  - JS keeps `idleTimeout`, and adds `pingInterval` only where a JS caller
    needs it: `@moq/qmux` keeps `Config.idleTimeout`, and `@moq/net` keeps
    `websocket.idleTimeout`, which sits beside the other `[quic]` mirrors
    (`maxStreams`, `receiveWindow`) because browser WebTransport takes none.
    Its doc points at `quic.idle_timeout` and its default follows the QMux
    default settled below.
  - Probe interval: the configured `ping_interval` if it is shorter than the
    negotiated idle timeout, else 3/10 of the effective idle timeout. The
    derived interval is floored: on QUIC by
    [moq-dev/moq#10058](https://github.com/moq-dev/moq/pull/10058)'s
    `max(negotiated, 3 * PTO)` effective idle timeout; on QMux, which has no
    PTO, by one shared constant floor on the effective idle timeout, defined
    alike in Rust (kuic's mux) and JS (`@moq/qmux`). A configured
    `ping_interval` is local config a peer can't drive, so it is not floored.
  - Stale: unheard for 2x the effective probe interval, so one lost probe
    doesn't turn the peer stale. Live again on the next packet heard.
  - Close: the idle timer alone (no `hard`).
  - One probe path: kuic's congestion-window- and pacer-bypassing probe
    becomes the only unheard-PING path, so every session's PING moves to it.
    That is a behavior change from 0.21 the implementation PR calls out.
  - Per-peer tuning: one relay key, `[limits.peer.quic] ping_interval`, via a
    new `kuic::Limits.ping_interval` applied after admission
    (`set_limits` / `moq_tokio::server::Request::with_quic_limits`) and on
    dial (`moq-relay` `limits::Quic::dial`). No per-peer `idle_timeout`.
    This quest adds the `kuic::Limits` field and its plumbing; stale-route
    demotion adds the relay key. kuic is unreleased, so `ping_interval` moves
    from `kuic::transport::Config` (and `moq_uring::quic::transport::Config`)
    into the `Limits` both already embed, leaving one field with no
    precedence rule; `moq_tokio::quic::Resolved::limits()` then carries
    `[quic] ping_interval` to QUIC and QMux alike.
  - `Session::liveness()` stays `Option<Liveness>`.
- ✅ Delete, each unreleased unless noted:
  - moq-net: `transport::KeepAlive`, `KeepAliveError`, `with_keep_alive` on
    `Client`, `Server`, and `server::Handshake`, and
    `poll::Session::set_keep_alive`. [moq-dev/moq#9838](https://github.com/moq-dev/moq/pull/9838)'s `unprobed()` path (run a
    keep-alive unprobed on qmux-00) goes with them when it rebases.
  - kuic: `KeepAlive`, `KeepAliveError`, `set_keep_alive` (QUIC and mux), and
    `Timer::Silent`.
  - JS: the `keepAlive` options on connect, accept, pool, and Reload, the
    throw on WebTransport, the pool's refusal to share keep-alive sessions,
    and `@moq/qmux` `Session.keepAlive()`.
  - moq-uring: its re-exported `KeepAlive`/`KeepAliveError` and both
    `set_keep_alive`s (driver connection and `web` session).
  - moq-net `Error::KeepAlive`, if nothing else raises it.
  - moq-tokio: `connect.websocket.idle_timeout`,
    `websocket::Resolved::idle_timeout`, and
    `websocket::Error::IdleTimeoutRange`, which only that key returns. The
    top-level `moq_tokio::Error::IdleTimeoutRange` stays, since
    `quic.idle_timeout` validation returns it.
  - JS exported types: `@moq/qmux` `KeepAlive` and `@moq/net`
    `Connection.KeepAlive`.
  - qmux: public `ws::Ping` and the three `with_ping` builders (shipped in
    0.21 as `ws::KeepAlive`); the WebSocket Ping becomes internal and runs
    only on qmux-00.
- ✅ QMux and WebSocket sessions take `quic.idle_timeout` (one key), after
  checking that backgrounded browser tabs' throttled timers survive its
  default. If they don't, QMux gets its own default but no separate key
  (rejected: keeping `connect.websocket.idle_timeout`). The check also covers
  TCP retransmit backoff, which the release line gave as the reason for
  QMux's 30s (`websocket.rs`: "TCP backs off retransmits too far for QUIC's
  10s"): a loss burst on the TCP/443-only networks the fallback serves must
  not close a session that survives today. If either check fails, QMux keeps
  30s when `quic.idle_timeout` is unset.
- ✅ Migration notes: `ws::Ping` (shipped as `ws::KeepAlive`) goes internal,
  and QMux's 30s idle default becomes `quic.idle_timeout`'s (naming the
  number the check settles).
- ✅ m1, gating the `0.22.0` [cut](/quest/m3/release/cut.md), so the cut
  never publishes the soft/hard surface; then stale-route demotion rebases on
  it (rejected: rescoping [moq-dev/moq#9838](https://github.com/moq-dev/moq/pull/9838) to do it; holding it past the cut). This
  overrides, for this quest, the 2026-11-28 rule that m1 holds only in-flight
  work and that the cut doesn't wait on m1.
- ✅ Fallback if this can't converge before the cut: a deletion-only PR that
  removes the unreleased KeepAlive surface, `connect.websocket.idle_timeout`,
  and public `ws::Ping`, leaving the derivation for later.

Coordination with
[moq-dev/moq#10058](https://github.com/moq-dev/moq/pull/10058) (a
contributor's PR flooring derived PING intervals at 3 PTO; its security pass
found nothing): this quest builds on that floor. If [moq-dev/moq#10058](https://github.com/moq-dev/moq/pull/10058) hasn't landed when
implementing, note the dependency in the PR; don't run or copy the
contributor's code, and implement the floor independently only if the
maintainer later picks a takeover.

Guidance:

- kuic (`rs/kuic/src/connection/mod.rs`, `keep_alive.rs`, `mux/timer.rs`,
  `config/transport/mod.rs`): fold `Liveness` into `reset_keep_alive` so the
  probe timer, the stale report, and the cached `ping_interval` come from one
  derivation, recomputed on re-arm like [moq-dev/moq#10058](https://github.com/moq-dev/moq/pull/10058) does. `heard` is already
  tracked on every connection, so the stale signal costs no extra packets.
- QMux floor: one constant in kuic's mux and `js/qmux`, sized so a peer
  advertising a 1 ms idle timeout can't drive more than a few probes a
  second. Consider whether the QMux idle timer takes the same floor, as
  QUIC's does at three PTOs, so a tiny peer timeout neither loops nor kills
  the session instantly; record the choice.
- moq-net: `Session::liveness()` and `poll_liveness_changed` read the
  transport's report without a start call; keep `transport::Limits` in step
  with `kuic::Limits` if `set_limits` goes through it.
- moq-tokio (`rs/moq-tokio/src/lib.rs`, `websocket.rs`): copy
  `quic.idle_timeout` into QMux on both accept and dial, delete
  `connect.websocket.idle_timeout`, and install the internal WebSocket Ping
  only once qmux-00 is negotiated.
- Browser check: confirm a hidden tab's throttled timers (Chrome aligns
  hidden-tab timers to 1 s, and throttles chained timers further after 5
  minutes hidden) keep a QMux WebSocket session alive at the default idle
  timeout, for example because the relay's QX_PING draws an event-driven
  answer. Record the evidence in the PR.
- Edge cases to document on `ping_interval`, not to engineer around (the
  maintainer fixed stale at 2x the probe interval): a configured value at or
  above half the idle timeout leaves no `Stale` window before the idle close,
  and one under the path's RTT reports `Stale` before each probe's answer can
  arrive. With the idle timeout off and no `ping_interval`, make QUIC and
  QMux agree on whether they probe (QUIC derives from kuic's 30s default
  today; QMux stops); dropping QUIC's shipped NAT probe there is the
  maintainer's call.
- Tests, Rust and JS, QUIC and QMux, with mocked time: a peer advertising a
  1 ms idle timeout can't raise our probe rate; one lost probe doesn't turn
  the peer stale; a configured `ping_interval` applied with `set_limits`
  after admission changes the probe rate; staleness clears on the next packet.
- Update `migrate-0.22/runtime-auth-stats.md` (the `ws::KeepAlive` to
  `ws::Ping` note, and the WebSocket `idle_timeout` and
  `Error::IdleTimeoutRange` entries), `moq-ffi`'s `MoqQuicConfig` doc (it
  says the WebSocket fallback ignores it), and `doc/` pages that name the
  deleted keys or types.

## Related

- [Stale-route demotion](/quest/m1/stale-route-demotion.md) - consumes `Session::liveness()` and adds `[limits.peer.quic] ping_interval`
- [moq-dev/moq#10058](https://github.com/moq-dev/moq/pull/10058) - the QUIC 3 PTO floor this builds on
- [QMux consolidation](/quest/m4/qmux-consolidation/core.md) - later merges the QUIC and QMux timer machines this unifies in behavior
