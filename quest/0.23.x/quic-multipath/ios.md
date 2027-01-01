# [M] An iOS client opens a path per interface

## Goal

An iOS app using `moq-ffi` / `swift/` keeps one MoQ session across Wi-Fi and
cellular: the app hands the session each interface name it learns from
`NWPathMonitor` with a role (`Available` or `Backup`), `moq-tokio` opens a path
routed over that interface, and a session on Wi-Fi with cellular as `Backup`
keeps playing or publishing when Wi-Fi drops, with no redial (`connects() == 1`).

## Plan

Decided 2026-11-26 (`/quest-plan` via kixel-ai/kixel.ai) and reaffirmed
2026-12-31 (maintainer, `/quest-plan`): ✅ ship iOS multipath in `0.23.x` with
Wi-Fi `Available` and cellular `Backup` as the documented default, adding thin
pass-through path methods in `swift/` as a narrow exception to the `swift/`
wrapper freeze (keeping `swift/` otherwise bug-fix only, with no Swift media or
UI stacks), while deferring macOS desktop enablement to
[quic-multipath-macos](/quest/0.24/quic-multipath-macos.md).

Recommended:

- **Darwin interface selection**: Darwin supports per-packet `IP_PKTINFO` /
  `IPV6_PKTINFO` (`kuic_sock::udp::Transmit::interface_index`) and per-socket
  `IP_BOUND_IF` / `IPV6_BOUND_IF`. Verify on a real iOS device whether iOS
  honors per-packet `IP_PKTINFO`/`IPV6_PKTINFO` interface routing for an app
  across Wi-Fi and cellular; prefer the single-socket per-packet form if iOS
  honors it reliably, otherwise bind a socket per path with
  `IP_BOUND_IF`/`IPV6_BOUND_IF` using `moq-tokio`'s opaque `path::Local`
  multi-socket mechanism (shared with
  [android](/quest/0.23.x/quic-multipath/android.md)). Structure the Darwin
  routing code so [macOS](/quest/0.24/quic-multipath-macos.md) reuses it
  directly.
- **Thin Swift pass-through**: expose thin wrapper methods in `swift/` taking
  an interface name and role, mirroring `moq-tokio`, `moq-ffi`, and `kt/`'s
  path names and returning per-path state/stats. Keep policy in the app: the
  app monitors interfaces via `NWPathMonitor` and hands them to the session.
- **Cross-family cellular paths**: when cellular is IPv6-only alongside IPv4
  Wi-Fi, target the relay's `preferred_address` of that family (same relay,
  never fresh DNS).
- **Verification**: test on a real iOS device with Wi-Fi and cellular (the
  simulator has no second interface): verify the second path validates, turn
  Wi-Fi off mid-session, confirm `connects() == 1` and the relay's handshake
  count stays 1 (FFI redials by default, so an open session alone is not proof),
  confirm media continues over cellular, and report the gap.

Public API: strictly semver-additive in `moq-tokio`, `moq-ffi`, and thin
`swift/` path methods. Wire: none.

## Hosts

- macos - the Swift package builds and device tests run from Xcode

## Required

- [Expose multipath lifecycle and stats in moq-ffi and active bindings](/quest/0.23.x/quic-multipath/ffi-paths.md) - shared FFI path handle and stats surface

## Related

- [kuic's client migrates to a server's preferred address](/quest/0.23.x/quic-multipath/preferred-address.md) - IPv6-only cellular path targeting via relay `preferred_address`
- [A macOS client opens extra paths](/quest/0.24/quic-multipath-macos.md) - enables this Darwin routing on macOS
