# [M] Detect one-way cuts in kuic connection liveness

## Goal

A `kuic` QUIC connection that keeps receiving authenticated packets during a one-way cut transitions to `Stale` within `2 * probe_interval()` when its own ack-eliciting 1-RTT sends go unacknowledged, and within `3 * probe_interval()` when it is only replying with ACK-only packets (by bundling a 1-byte `PING` into outbound ACK-only replies after `probe_interval`, RFC 9000 §13.2.4, covering idle/standby links and audio/datagram/low-bitrate receive-only connections). It stays `Stale` across non-ACKing peer packets and duplicate ACKs, recovers to `Live` on genuine 1-RTT ACK progress, and avoids false `Stale` transitions or `Stale`/`Live` flapping under steady bufferbloat or brief loss bursts.

Non-goals: public API or wire changes (keep `Limits::ping_interval` as the sole liveness knob), or QMux timer changes (deferred to [qmux-consolidation/core](/quest/0.24/qmux-consolidation/core.md)).

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12790](https://github.com/moq-dev/moq/issues/12790)):

- ✅ Plan a standalone `kuic` connection-liveness quest in `0.22.x` to unblock downstream [kixel-ai/kixel.ai#682](https://github.com/kixel-ai/kixel.ai/pull/682) (where the hearing end on a one-way LAN cut fails over in 11–13 s at idle timeout instead of the deaf end's ~2 s) (rejected: folding into [qmux-consolidation/core](/quest/0.24/qmux-consolidation/core.md) and leaving `kixel.ai#682` blocked until `m4`; closing and accepting idle-timeout failover on one-way cuts).

Decided 2026-12-21 (afk, `/quest-afk`):

- ✅ Bundle a 1-byte `PING` into outbound ACK-only replies after `probe_interval` (RFC 9000 §13.2.4) per `quest advise`. The prior premise that busy receivers already send frequent ack-eliciting flow-control frames does not hold in `rs/kuic`: a 4 MiB `receive_window` emits `MAX_DATA` every 512 KiB (~64 s at 64 kbps audio, ~8 s at 500 kbps video, and never for datagrams), leaving both idle/standby links and audio/datagram/low-bitrate receive-only subscribers blind to one-way cuts until idle timeout (rejected: keeping the ACK-only exclusion; unifying on a single `confirmed: Instant` clock, which halves bufferbloat hysteresis and doubles idle UDP packets).

Root cause: [moq-dev/moq#9698](https://github.com/moq-dev/moq/pull/9698) (unified onto `Limits::ping_interval` in [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130)) tracks liveness solely from `self.heard` (`rs/kuic/src/connection/mod.rs:248-251`, `3139-3151`, `3265-3268`). Every authenticated packet advances `self.heard`, clears `self.stale`, and pushes `Timer::Stale` out to `self.heard + keep_alive::stale_after(interval)`, so a peer that keeps sending `PING`s or stream data masks a one-way cut until the peer's idle timeout closes the session.

### Liveness state machine (`rs/kuic/src/connection/keep_alive.rs`)

- Replace `Conn`'s parallel `stale: bool` and `heard: Instant` with a single `keep_alive::Liveness` state machine (`REVIEW.md` -> State, also keeping the logic self-contained for [qmux-consolidation/core](/quest/0.24/qmux-consolidation/core.md)):
  - Store `heard: Instant` and one lifecycle enum carrying `Outbound`:
    - `Outbound::Idle { acked: Instant }`: no ack-eliciting 1-RTT packet is currently in flight on the data path; `acked` is initialized at `State::Established` and advanced on genuine 1-RTT ACK progress with nothing left in flight.
    - `Outbound::InFlight { since: Instant }`: at least one ack-eliciting 1-RTT packet is in flight; `since` is when the current unacknowledged stretch began (or last saw ACK progress while still in flight).
    - `Live(Outbound)`: neither direction has timed out.
    - `Unheard(Outbound)`: `Stale` only because `heard` expired; cleared by an authenticated packet unless `Outbound::InFlight { since }` has also elapsed by `now`, in which case promote in place to `Unanswered` (staying `Stale` with zero wakeups or flapping).
    - `Unanswered`: `Stale` because ack-eliciting 1-RTT sends went unacknowledged past `stale_after(interval)`; cleared only by genuine 1-RTT ACK progress.
  - Expose `should_ping_on_ack(now, interval) -> bool`: returns `true` only in `Idle { acked }` (under `Live` or `Unheard`) when `now >= acked + interval`, using the unjittered `interval` so healthy idle peers with equal intervals only bundle every ~2 intervals (~0.5 extra peer ACK datagrams per interval on idle links, 0 extra UDP datagrams on receive-only media streams, and zero extra bytes in `Connection`).
- **Liveness bound and congestion hysteresis**:
  - Reuse `keep_alive::stale_after(interval)` (`2 * probe_interval()`), matching `Limits::ping_interval`'s existing contract: symmetric `2 * ping_interval` failover on deaf and active hearing ends when `ping_interval` is configured (and `<= 3 * ping_interval` on ACK-only hearing ends: at most `1 * probe_interval` until the bundled `PING` plus `2 * probe_interval` unacknowledged), with no PTO inflation that would stretch failover when Wi-Fi RTT degrades right before a cut, and automatically PTO-floored through `max(idle_timeout, 3 * max_pto(SpaceId::Data))` when `ping_interval` is unset.
  - Anchor `Outbound::InFlight { since: now }` on the `Idle -> InFlight` edge at the first ack-eliciting 1-RTT send, and on genuine 1-RTT ACK progress transition to `Live(if remaining { Outbound::InFlight { since: now } } else { Outbound::Idle { acked: now } })` rather than scanning `sent_packets` for the oldest remaining `time_sent`. This keeps the ACK hot path O(1) without touching `SentPackets` (`sent_packets/*` benches stay flat) and preserves full `2 * probe_interval` bufferbloat hysteresis without false `Stale` / flapping even when queueing delay exceeds `2 * ping_interval`, because continuous ACK arrivals keep advancing `since`; re-entering `Stale` after recovery always requires a full `stale_after(interval)` without ACK progress.
  - While `Live(outbound)`, arm `Timer::Stale` to `min(heard + stale_after(interval), since.map(|t| t + stale_after(interval)))` (where `since` is `Some(since)` only for `Outbound::InFlight { since }`, using `checked_add` to match existing overflow handling). While `Unheard` or `Unanswered`, stop `Timer::Stale` so no extra wakeups fire while already stale.
  - On `Timer::Stale` expiry at `now`, check `Outbound::InFlight { since }` first so an expired send stretch enters `Unanswered` directly (including after an event-loop stall), else `Unheard(outbound)`, and wake `self.streams.waits.wake_stale()`.

### Connection & multipath wiring (`rs/kuic/src/connection/{mod.rs,packet_builder.rs,multipath.rs}`)

- **ACK-only PING bundling (`transmit_on`, `rs/kuic/src/connection/mod.rs:958-1356`)**: when `DATA && space_id == SpaceId::Data && can_send.acks && !can_send.other && !bandwidth_probe && !close` and `self.probe_interval().is_some_and(|i| self.liveness.should_ping_on_ack(now, i))`:
  - Promote `ack_eliciting = true` ahead of the `cwnd`, pacing, and `send_rate` checks so the bundled `PING` respects all send limits and falls back cleanly to an ACK-only packet whenever `held` is set.
  - Right before `populate_packet`, when `!held`, set `numbers.ping_pending = true` (without `IMMEDIATE_ACK`, so active senders bundle their ACK onto media for free).
- **Send (`PacketBuilder::finish_and_track`)**: when `space_id == SpaceId::Data && size != 0 && ack_eliciting && path == R::data_path(conn)`, call `liveness.on_sent(now)` (`Idle -> InFlight { since: now }`). Only arm `Timer::Stale` on the cold `Idle -> InFlight` edge when `State::Established` and `Live`, so steady-state sends add one predictable branch and zero timer writes. Gating on `R::data_path(conn)` (and `DATA` in `transmit_on`) compiles out on `Conn<One>` and prevents a dead backup path on `Conn<Many>` from marking a healthy connection `Stale`.
- **Receive (`on_packet_authenticated`)**: advance `heard`, transition `Unheard(outbound) -> Live(outbound)` only if `Outbound::InFlight { since }` has not elapsed (promoting expired `Unheard` to `Unanswered` without waking), never clear `Unanswered`, and re-arm keep-alive / `Timer::Stale`.
- **ACK progress (`on_ack_received`)**: on `space == SpaceId::Data && open`, treat `ack_eliciting_acked || new_largest` as genuine ACK progress, covering both newly acknowledged ack-eliciting packets and ACKs of forgotten keep-alive / capped-PTO probes (`newly_acked.is_empty() && new_largest`, matching `rs/kuic/src/connection/mod.rs:2501-2510`) while ignoring duplicate ACKs (`newly_acked.is_empty() && !new_largest`) and late ACKs of abandoned paths.
  - Run after `detect_lost_packets` so packets declared lost by the same ACK do not falsely count as still in flight. Loss detection without an ACK (`due_to_ack = false`) and `MAX_TRACKED_PROBES` eviction must never clear `InFlight { since }`.
  - Compute remaining ack-eliciting 1-RTT flight on `R::data_path(self)` in O(1) as `p.data.in_flight.ack_eliciting > 0 && p.spaces[SpaceId::Data].sent_packets.has_in_flight()` (avoiding false positives from an unconfirmed `Handshake` packet or unpadded ACK-only packets, with zero changes to `SentPackets`).
  - Transition any liveness state to `Live(if remaining { Outbound::InFlight { since: now } } else { Outbound::Idle { acked: now } })`, wake `self.streams.waits.wake_stale()` once if previously `Stale`, and re-arm `Timer::Stale`.
- **One-way heal probing**: while ack-eliciting packets remain in flight during a one-way cut, `PathTimer::LossDetection` continues firing (capped at `4 * base` via `MAX_DATA_BACKOFF_EXPONENT` and sending bare `PING + IMMEDIATE_ACK` past cwnd/pacing once capped), so healing draws an ACK and restores `Live` promptly even while peer traffic keeps resetting `PathTimer::KeepAlive`.
- **Lifecycle**: initialize/advance `Outbound::Idle { acked: now }` and keep `arm_keep_alive(None)` on `State::Established` and `set_limits` (`Limits::ping_interval`) so shortening `ping_interval` past an already-elapsed `InFlight { since }` stretch fires `Timer::Stale` on the next timeout; move `liveness` directly in `Conn<One>::promote`; keep `Timer::Stale` stopped in `close_common` and ignored in `Conn::is_idle`.
- **Docs**: update the liveness contract prose in `rs/kuic/src/limits.rs`, `rs/kuic/src/connection/forward.rs`, `rs/kuic/src/connection/keep_alive.rs`, `rs/kixel-net/src/transport.rs`, `rs/moq-tokio/src/quic.rs`, and `rs/kuic/README.md` (A stale signal).

### Verification & performance

- **Simulator tests (`rs/kuic/src/tests/keep_alive.rs`, deterministic `kuic::sim::Link` and `Bottleneck`)**:
  - One-way cut while active (`to_server` collapsed, `to_client` delivering periodic peer `PING`s and duplicate ACKs): transitions to `Stale` within `2 * ping_interval` with one `poll_stale` wakeup, stays `Stale` across continued peer packets, and returns to `Live` promptly on ACK progress after healing.
  - One-way cut on an idle hearing end answering peer `PING`s: bundles a 1-byte `PING` onto an outbound ACK reply after `ping_interval`, turns `Stale` within `3 * ping_interval` before any `SUBSCRIBE` is sent, and recovers to `Live` on heal.
  - One-way cut on a low-bitrate / datagram receive-only subscriber: turns `Stale` within `3 * ping_interval` on a one-way cut, and stays `Live` with zero flapping under steady bufferbloat between `ping_interval` and `2 * ping_interval`.
  - Two-way cut with in-flight sends + peer straggler packet (no new ACK) after `since` elapsed: stays `Stale` without flapping, then recovers on heal ACK (confirming existing `straggler_does_not_end_full_window_probes` and `late_straggler_keeps_probing` stay green).
  - Bufferbloat and brief loss bursts (`Bottleneck` queues filling and tail-dropping, steady queueing delay including queues above `2 * ping_interval` with continuous ACK progress, brief outbound cuts under `2 * ping_interval`, and forgotten-probe ACK recovery): zero false `Stale` transitions and zero `Stale`/`Live` flapping.
  - Shortening `Limits::ping_interval` on a live connection with an already-overdue unacknowledged send turns `Stale` on the next timeout.
  - Multipath (`Conn<Many>`): one-way cut on a backup path keeps the connection `Live`; one-way cut on the data path (including a receive-only `data_path`) fails over to a healthy backup path without turning `Stale`; one-way cut across all open paths turns `Stale` within `2 * ping_interval` when active or `3 * ping_interval` when receive-only.
  - Regression guard: confirm existing `busy_session_pays_nothing`, `stale_within_two_intervals_and_live_once_healed`, `probes_keep_to_the_send_rate_cap`, and `unacknowledged_distance_closes` stay green.
- **Second independent verification**:
  - Extend `rs/kuic/src/connection/keep_alive/proofs.rs` with Kani proofs for `Liveness`, `Outbound::Idle`/`InFlight`, and `should_ping_on_ack` (non-ACKing packets never clear `Unanswered` or flap an expired `Unheard`, `stale_deadline` stays bounded by `stale_after(interval)`, `should_ping_on_ack` fires only in `Idle { acked }` once `now >= acked + interval`, and `on_ack_progress` always restores `Live`).
- **Performance & layout (`rs/kuic/AGENTS.md`)**:
  - Run `nix develop --command just bench-kuic count` on x86-64 Linux, confirming `sent_packets/*` and `schedule/*` control rows do not move, and paste the instruction table + explanation under PR `## Validation`.
  - Report production and test `Connection` sizes (`one_path_layout`) and pass `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - SwoleSim instruction counts (`just bench-kuic count`) run on Linux (`rs/kuic/AGENTS.md`)
- x86_64 - `just bench-kuic count` requires x86_64 Linux

## Closes

- [#12790](https://github.com/moq-dev/moq/issues/12790)

## Related

- [Unify QMux and kuic sans-IO connection state machines](/quest/0.24/qmux-consolidation/core.md) - later consolidation of QUIC and QMux keep-alive/stale timers that will absorb `keep_alive::Liveness`
- [kixel-ai/kixel.ai#682](https://github.com/kixel-ai/kixel.ai/pull/682) - downstream LAN link-quality failover blocked on one-way-cut `Stale` detection (11–13 s vs ~2 s)
