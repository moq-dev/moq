# [M] Expose min_rtt across transports and link-scoped PROBE

## Goal

Expose a consistent 60-second windowed `min_rtt` across Rust (`kuic`, `qmux`, `moq-tokio`, `moq-uring`, `kixel-net`, `moq-net`) and JS (`@moq/net`, `@kixel/net`), and carry an optional `Min RTT (opt(i))` field (`0` = unknown, `ms + 1` = known) in `kixel-00-wip` and `moq-lite-08-wip` link-scoped `PROBE` (`0x4`) so every endpoint observes both smoothed `rtt` and windowed baseline `min_rtt` on its local hop (using the same 60 s windowed minimum over `probe.rtt` on frozen `moq-lite-04..07` links).

Non-goals: propagating `min_rtt` or `hops` across `ROUTE`/`CLAIM`/`ANNOUNCE` (owned by [route-min-rtt-and-hops.md](/quest/0.23/path-rtt/route-min-rtt-and-hops.md)), changing RFC 9002's lifetime `self.rtt.min` used for QUIC ACK-delay recovery in `kuic`, changing frozen `moq-lite-01..07` `PROBE` wire framing, or surfacing metrics in `@moq/watch` / `<moq-watch-ui>` / `<moq-publish-ui>` (owned by [expose-path-rtt-and-hops.md](/quest/0.23/path-rtt/expose-path-rtt-and-hops.md) and [ui-path-rtt-stats.md](/quest/0.23/path-rtt/ui-path-rtt-stats.md)).

## Plan

Settled in [path-rtt/README.md](/quest/0.23/path-rtt/README.md) (2026-12-31, maintainer): link-scoped `PROBE` stays strictly single-hop (`path`-free) and carries windowed `Min RTT` alongside `Bitrate` and `RTT` in unpublished `-wip` protocols so viewers measure last-mile bloat (`srtt - min_rtt`) consistently and long-lived connections track permanent path-delay increases (e.g., BGP or Wi-Fi reroutes) instead of freezing on a stale connection-lifetime minimum.

### 1. Uniform 60 s windowed-minimum contract across all transports

Define one shared **60-second windowed minimum** (`6 x 10 s` sub-window ring buffer on the monotonic clock, using the same bucketed structure as `BaseDelay` in `rs/kongest/src/scream.rs:79-84,530` with 6 buckets instead of 10, matching `moq-net`'s 60 s `drift` window):
- Returns `None` until at least one real RTT sample is observed.
- Holds steady at the propagation floor across transient bufferbloat episodes up to ~60 s, then converges upward to the new floor after a lasting reroute (e.g., 30 ms to 90 ms without connection migration).
- Never modifies RFC 9002's connection-lifetime `self.rtt.min` inside `kuic` recovery (`rs/kuic/src/connection/paths.rs:969`).

- **`rs/kuic`**: track the 60 s windowed minimum per path beside `RttEstimator` (`rs/kuic/src/connection/paths.rs:965-985`, fed each `latest` RTT sample with the packet's `now: Instant` and reset on path migration) and expose `pub fn min_rtt(&self) -> Option<Duration>` on `kuic::Connection` (`rs/kuic/src/connection/mod.rs:764`, `forward.rs:504`, `mux/mod.rs:293`).
- **`rs/qmux`**: add `fn min_rtt(&self) -> Option<Duration>` to `qmux::socket::Socket` (`rs/qmux/src/socket.rs:21`) and `qmux::Session` (`rs/qmux/src/session.rs:519`), backed by the same 60 s (`6 × 10 s`) windowed minimum over observed `rtt()` samples (seeding the initial bucket from `TCP_INFO` `tcpi_min_rtt` on Linux/Android when present via `has_field` at `rs/qmux/src/socket/native.rs:387`, and returning `None` until measured on transports without RTT).
- **`rs/kixel-net` & `rs/moq-net` / `rs/moq-tokio` / `rs/moq-uring`**:
  - Add `fn min_rtt(&self) -> Option<Duration> { None }` on `kixel_net::transport::Metrics` (`rs/kixel-net/src/transport.rs:307`) and forward it through `moq_net::transport::Metrics` (`rs/moq-net/src/transport/boxed.rs:911`), `moq-tokio` (`rs/moq-tokio/src/quic/driver/connection.rs:671`, `quic/web/session.rs:908`, `link/session.rs:299`), and `moq-uring` (`rs/moq-uring/src/quic/driver/connection.rs:817`).
  - Expose `pub min_rtt: Option<Duration>` on `kixel_net::link::probe::Report` (`rs/kixel-net/src/link/probe.rs:19`) and `moq_net::session::Stats` (matching `rtt`).

### 2. Wire & codec updates (`kixel-00-wip` & `moq-lite-08-wip` `PROBE` `0x4`)

- **Drafts (`drafts/draft-lcurley-kixel.md`, `drafts/draft-lcurley-moq-lite.md`):**
  - Append `Min RTT (opt(i))` (`0` = unknown or from the opener; else `ms + 1`, so `0 ms` loopback encodes as `1` and `None` as `0`, defined as the sender's 60 s windowed minimum RTT) to `PROBE` (`drafts/draft-lcurley-kixel.md:656`, `drafts/draft-lcurley-moq-lite.md:919`).
  - Leave published `moq-lite-01..07` `PROBE` wire framing strictly untouched (`AGENTS.md`).
- **Rust (`rs/kixel-net`) & Rattle (`rattle/moq_lite08_wire`):**
  - Update `wire::Probe` (`rs/kixel-net/src/wire/control.rs:48`) and `link::probe` (`rs/kixel-net/src/link/probe.rs`) to encode/decode `min_rtt: Option<Duration>` as `opt(i)` (`0` = `None`, `ms + 1` = `Some(ms)`) and trigger a report when `min_rtt` moves past the existing `wait()` threshold alongside `bitrate` and `rtt`. Update golden wire tests (`rs/kixel-net/src/wire/tests.rs:240`) and fuzz target (`rs/kixel-net/src/fuzz.rs:225`).
  - Update `moq_lite08_wire::control::Probe` (`rattle/moq_lite08_wire/src/control.rt:14`) with `pub min_rtt: Option<u64>` (`w.varint_opt` / `r.varint_opt`), update its AnTT specs/proofs (`rattle/moq_lite08_wire/specs/Control.antt`), run `snek prove --write moq_lite08_wire` (and any affected downstream MIR crates), and upload MIR via `snek upload`.
- **JS (`js/kixel-net` & `js/net`):**
  - Update `Probe`, `decodeProbe`, `encodeProbe`, and tests in `js/kixel-net/src/wire.ts:382-405` and `js/kixel-net/src/wire.test.ts:135`.
  - Track the same 60 s (`6 × 10 s`) windowed minimum over observed `smoothedRtt` in `js/net/src/connection/stats.ts:101-175` (never using a connection-lifetime `minRtt` that freezes on reroutes, and treating Safari's all-zero `getStats()` stub as absent).
  - Expose `minRtt?: Duration` on `Connection.Probe` (`js/net/api/index.Connection.api.md:87`): use `probe.minRtt` directly when the peer reports it (`kixel-00-wip` / `moq-lite-08-wip`), and apply the same 60 s (`6 × 10 s`) windowed minimum over observed `probe.rtt` on `moq-lite-04..07` connections.

### 3. Verification

- Unit & round-trip wire tests covering `None` (`0`), exact `0 ms` (`1`), and positive `min_rtt` across `rs/kixel-net`, `rattle/moq_lite08_wire` (MIR proof + Miri), `js/kixel-net`, and `js/net`.
- Deterministic manual-clock `kuic`, `qmux`, and `js/net` windowed-minimum tests (with negative controls):
  - A 20 s bufferbloat spike (+250 ms) holds `min_rtt` steady at the baseline while `rtt` (`srtt`) rises.
  - A lasting path reroute from 30 ms to 90 ms without connection migration raises `min_rtt` to 90 ms once the 60 s window rotates (failing if `kuic` returns lifetime `self.rtt.min`).
  - Removing `min_rtt` from `wire::Probe` fails the round-trip and interop checks.
- Run `snek prove --check`, `snek upload --check`, `just check`, and `just test interop --all`.

Public API: additive `min_rtt` on `kuic::Connection`, `qmux::Session`, `kixel_net::transport::Metrics`, `kixel_net::link::probe::Report`, `moq_net::session::Stats`, `@kixel/net` `Probe`, and `@moq/net` `Connection.Probe` / `Connection.Sample`. Wire: breaking within unpublished `kixel-00-wip` and `moq-lite-08-wip` (`PROBE` appends `Min RTT (opt(i))`); published `moq-lite-01..07` unchanged.

## Related

- [#15136](https://github.com/moq-dev/moq/issues/15136) - foundational transport & `PROBE` `min_rtt` layer for full-path RTT and last-mile bloat
- [Propagate non-ranking min_rtt and hops through ROUTE and CLAIM](/quest/0.23/path-rtt/route-min-rtt-and-hops.md) - consumes `Metrics::min_rtt()` on links and routes

## Hosts

- linux - `snek prove --check`, `snek upload --check`, Linux `TCP_INFO` `tcpi_min_rtt` check, and `just test interop --all`
- x86_64
- aarch64
