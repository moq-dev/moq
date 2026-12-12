# [S] Tune QUIC startup defaults and reconnect recovery in moq-tokio, kuic, and moq-net

## Goal

`moq-tokio` enables QUIC path MTU discovery by default, `kuic` lowers its default `initial_rtt` from 333 ms to 100 ms (cutting first-packet handshake loss PTO from 999 ms to 300 ms), unexpected drops of a previously healthy session retry after a short jittered delay instead of 500-1000 ms in both Rust and JS (while honoring caller-configured `Backoff::initial`), and ephemeral client QUIC dialers rotate their UDP source port after 1 failed walk instead of 2 (never moving shared relay listener sockets), while keeping the 10-packet initial congestion window unchanged.

Non-goals: raising the initial congestion window to 32-48 KiB, implementing Careful Resume (tracked separately in `/quest/0.24/quic-careful-resume.md`), changing `idle_timeout` / `ping_interval` defaults, or breaking public config signatures.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ enable `mtu_discovery` by default, lower `initial_rtt` to 100 ms, add fast jittered first retry (50-200 ms) and 1-walk NAT port rotation, and keep the 12 KB / 10-packet initial window (rejected: adding a 32-48 KiB initial window; keeping `mtu_discovery` off; keeping current QUIC and reconnect defaults; Careful Resume was later reopened 2026-12-08 in `/quest/0.24/quic-careful-resume.md`).

Items:
1. **Default `mtu_discovery = true` (`rs/moq-tokio/src/quic.rs:789, 921`)**: `moq-tokio` currently overrides `kuic`'s `true` default to `false`, locking every connection to 1200 B packets (~18% more packets/syscalls/ACKs and smaller byte CWND). Flip the default to `true`, update unit test expectations, and verify `kuic`'s PLPMTUD blackhole fallback still recovers cleanly to 1200 B on a 1200 B sim link.
2. **Lower `initial_rtt` to 100 ms (`rs/kuic/src/config/transport/mod.rs:305`)**: Cuts initial PTO (`initial_rtt + 4 * initial_rtt/2`) from 999 ms to 300 ms on first-packet handshake loss (matching Chrome QUICHE). Update the RFC 9002 "per spec" comment at line 305 to cite this decision and QUICHE precedent so a later audit does not revert it. Verify on `kuic`'s sim with both a 40 ms lossy handshake link and a 400 ms high-RTT link (confirming the single early duplicate Initial does not break handshake completion).
3. **Fast first reconnect retry on unexpected healthy-session drop (`rs/moq-net/src/reconnect.rs:118-128`, `js/net/src/connection/reload.ts:151-157`)**: Today an unexpected drop of a healthy session waits `500-1000ms` (`initial = 1s` jittered `[0.5x, 1.0x]`) before the first redial, while GOAWAY dials at 0 ms. Add a short jittered first retry (`50-200ms` default) after a healthy session drops before stepping into exponential backoff on consecutive failures (parity across Rust and JS, preserving `Reconnect` TLA+ invariants). Respect caller-configured `Backoff::initial`: if a caller explicitly raises `Backoff::initial` (for example to protect a fragile origin), honor that value rather than overriding it with a hardcoded 50-200 ms sleep (use a default-derived rule or an optional additive knob, updating Public API notes if a field is added). Check the post-crash thundering-herd burst density in relay load benches and widen jitter if needed.
4. **Rotate ephemeral client UDP source port after 1 failed walk (`rs/moq-tokio/src/connection.rs:1596-1607`, `rs/moq-tokio/src/quic/backend.rs:400-403`)**: Rebind a fresh ephemeral UDP port when `failed_walks >= 1` instead of `>= 2`, cutting wedged-NAT recovery time in half. Keep `fresh_port()`'s fixed-port guard (`self.bind.port() != 0` returns `Ok(())`) and ensure cluster peers sharing a relay listener socket are excluded from port rotation so their dial source address never moves off the listener port peers expect.

Public API: none unless step 3 introduces an additive `Backoff` field (no breaking changes). Wire: none.

## Related

- [Align kongest pacer bursts with BBR3 send_quantum and check relay MAX_ACK_ONLY and Dedup bounds](/quest/m4/perf/quic-pacer-quantum-alignment.md) - also evaluates `BLACK_HOLE_THRESHOLD` for MTU drops
- [kuic's sim pair fails a test that sends an oversized packet](/quest/m4/quic-sim-mtu.md) - MTU sim test coverage
- [kuic's client migrates to a server's preferred address](/quest/m4/quic-preferred-address.md) - follow-on transport path latency win
- [Careful Resume (RFC 9959) over NEW_TOKEN for faster egress reconnects](/quest/0.24/quic-careful-resume.md) - reopened 2026-12-08 as separate reconnect CWND resume work
