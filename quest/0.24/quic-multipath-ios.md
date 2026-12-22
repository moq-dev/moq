# [M] An iOS client opens a path per interface

## Goal

An iOS app using the Swift binding keeps one MoQ session across Wi-Fi and
cellular: the session opens a path on each interface the app names, with a
role, and a session on Wi-Fi with cellular as backup keeps playing or
publishing when Wi-Fi drops, with no redial.

## Plan

Decided 2026-11-26 (`/quest-plan` via kixel-ai/kixel.ai): ✅ Android and iOS
follow Linux at medium priority, wanted more for failover than for
duplication, so the default this documents is Wi-Fi available and cellular
backup (rejected: every platform in the first work).

Recommended:

- Darwin selects an interface with `IP_BOUND_IF` and `IPV6_BOUND_IF` on a
  socket, or per packet through the interface index in `IP_PKTINFO`. Check
  which one iOS honors for an app, and prefer the per-packet form if it
  works, since it keeps one socket as Linux does.
- The Swift API takes an interface and a role, mirroring the Rust session
  handle's names and the Kotlin API from
  [Android](/quest/0.24/quic-multipath-android.md).
- The same Darwin code serves macOS; enabling and testing it there is
  [macOS](/quest/parked/quic-multipath-macos.md)'s.
- The app learns which interfaces exist from `NWPathMonitor`; the library
  opens paths only on what it is handed.

Test on a device with Wi-Fi and cellular, since the simulator has no second
interface: the second path validates, and turning Wi-Fi off mid-session
keeps the original connection, with a bounded gap and media arriving over
the cellular path. A session staying open proves nothing, since the FFI
redials by default: check that `connects()` or the relay's handshake count
stays at 1 (found re-reviewing [moq-dev/moq#9736](https://github.com/moq-dev/moq/pull/9736)). Report the gap.

Public API: additive in moq-ffi and the Swift package. Wire: none.

## Hosts

- macos - the Swift package builds and its device tests run from Xcode

## Required

- [moq-tokio opens extra paths on Linux, and relays accept them](/quest/0.23/quic-multipath/paths-linux.md) - the session handle and a relay that accepts paths

## Related

- [QUIC multipath](/quest/0.23/quic-multipath/README.md) - the decisions this builds on
