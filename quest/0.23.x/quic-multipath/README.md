# [S] QUIC multipath for production (drivers, striping, mobile, and interop)

## Goal

Make `kuic`'s `0.23.0` RFC 10069 multipath implementation
([path-api](https://github.com/moq-dev/moq/pull/14764)) ready for production
across relays (`moq-tokio` and `moq-uring`, including anycast/`lb.forward` and
`preferred_address` parity), Linux bonded contribution (`moq-tokio` + `moq
publish`), active multi-path striping, multipath receive timestamps
(`PATH_ACK_RECEIVE_TIMESTAMPS`), external RFC 10069 interop (`picoquic`), and
Android/iOS mobile failover (`moq-ffi` + active bindings + thin `kt/`/`swift/`
pass-through methods).

This epic's own work, once its children land: write the `doc/` guide to
production multipath covering bonded Linux contribution, mobile Wi-Fi/cellular
failover, relay deployment on tokio and `io_uring` (unicast vs
`[listen.lb.forward]` and `preferred_address`), when backup paths carry
traffic, and how to read per-path stats.

## Plan

All breaking `kuic` and `kuic-sock` public API changes (`path::*`,
`Transmit::local`, and `kuic_sock::udp::Transmit::interface_index` with
`#[non_exhaustive]`) landed for `0.23.0` in
[path-api](https://github.com/moq-dev/moq/pull/14764), keeping all remaining
production work strictly semver-additive in `0.23.x`.

See [the 0.23 multipath plan](https://github.com/moq-dev/moq/blob/6dc47d203b5d1cfecfa1ef238392960abd967406/quest/0.23/quic-multipath/README.md#plan)
for the history of settled protocol, measurement, and failover decisions.

Decided 2026-12-31 (maintainer, `/quest-plan`):

- ✅ Ship production multipath across Linux contribution/relays and Android/iOS
  mobile clients in `0.23.x` (additive, after `0.23.0` cuts), splitting the
  work into parallel `[S]`/`[M]` quests (rejected: Linux-only scope; promoting
  additive driver wiring into `0.23` ahead of `0.23.0`; deferring mobile to
  `0.24`).
- ✅ Include `PATH_ACK_RECEIVE_TIMESTAMPS` (restoring
  [quic-realtime](/quest/0.23.x/quic-realtime.md) in `0.23.x` as its
  prerequisite so `Gcc`/`Scream` and `kongest::Factory::receive_timestamps`
  graduate out of `lab`), client `preferred_address` migration (promoted from
  `0.24`), and external RFC 10069 interop against `picoquic` in `0.23.x`
  (rejected: dropping `receive-ts.md`; per-stream redundancy, `Conn<Many>` CPU
  micro-optimization, and separate soak/telemetry quests; testing interop
  against `noq-proto` instead of `picoquic`).
- ✅ Add `listen.preferred_v4`/`preferred_v6` and `listen.lb.id` +
  `listen.lb.forward` support to `moq-uring` so production `io_uring` relays
  have full routing parity with `moq-tokio` (rejected: leaving `io_uring`
  limited to single-family unicast addresses).
- ✅ Expose multipath in `moq-tokio` and `moq-ffi` (updating active `py/`,
  `cpp/`, and generated `c/` wrappers) plus thin pass-through path methods in
  `kt/` and `swift/` as a narrow exception to the `kt/`/`swift/` wrapper
  freeze, without reviving Swift/Kotlin media or UI stacks (rejected: keeping
  `kt/`/`swift/` completely untouched for mobile multipath; Rust-only mobile
  APIs without `moq-ffi`).
- ✅ Defer macOS and Windows desktop clients to `0.24`
  ([quic-multipath-macos](/quest/0.24/quic-multipath-macos.md),
  [quic-multipath-windows](/quest/0.24/quic-multipath-windows.md)) so `0.23.x`
  focuses on Linux, relays, and mobile (rejected: enabling macOS or Windows in
  `0.23.x`).

## Related

- [A macOS client opens extra paths](/quest/0.24/quic-multipath-macos.md) - desktop follow-up reusing Darwin interface selection from iOS
- [A Windows client opens extra paths](/quest/0.24/quic-multipath-windows.md) - desktop follow-up for Windows egress routing
