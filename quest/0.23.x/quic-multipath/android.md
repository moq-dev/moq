# [M] An Android client opens a path per network

## Goal

An Android app using `moq-ffi` / `kt/` keeps one MoQ session across Wi-Fi and
cellular: the app hands the session each Android `Network` handle it obtains
from `ConnectivityManager` with a role (`Available` or `Backup`), `moq-tokio`
opens a path bound to that network via a dedicated socket, and a session on
Wi-Fi with cellular as `Backup` keeps playing or publishing when Wi-Fi drops,
with no redial (`connects() == 1`).

## Plan

Decided 2026-11-26 (`/quest-plan` via kixel-ai/kixel.ai) and reaffirmed
2026-12-31 (maintainer, `/quest-plan`): ✅ ship Android multipath in `0.23.x`
with Wi-Fi `Available` and cellular `Backup` as the documented default, adding
thin pass-through path methods in `kt/` as a narrow exception to the `kt/`
wrapper freeze (keeping `kt/` otherwise bug-fix only, with no Kotlin media or
UI stacks).

Recommended:

- **Socket-per-path in `moq-tokio`**: Android routes per network and an app
  selects a network by binding a socket to it with NDK
  `android_setsocknetwork(net_handle, fd)`. Add multi-socket path dispatch to
  `moq-tokio`'s QUIC driver using `kuic`'s opaque `path::Local` handle so each
  Android path owns a UDP socket bound to its `Network` handle (while Linux
  keeps its single-socket `IP_PKTINFO` fast path). Cleanly tear down a path's
  socket when the path is abandoned or the session closes, with no leaked tasks
  or fds.
- **Thin Kotlin pass-through**: expose thin wrapper methods in `kt/` that
  accept an Android `android.net.Network` (extracting `networkHandle` for
  `moq-ffi`) and role, mirroring `moq-tokio` and `moq-ffi`'s path names and
  returning per-path state/stats. Keep the policy in the app: the app owns
  `ConnectivityManager` requests and decides which networks to hand over and
  when.
- **Cross-family cellular paths**: when cellular is IPv6-only alongside IPv4
  Wi-Fi, target the relay's `preferred_address` of that family (same relay,
  never fresh DNS).
- **Verification**: test on an Android emulator or device with two networks
  (Wi-Fi + cellular): verify the second path validates, disable Wi-Fi
  mid-session, confirm `connects() == 1` (and relay handshake count stays 1,
  since FFI redials by default), and report the delivery gap.

Public API: strictly semver-additive in `moq-tokio`, `moq-ffi`, and thin `kt/`
path methods. Wire: none.

## Required

- [Expose multipath lifecycle and stats in moq-ffi and active bindings](/quest/0.23.x/quic-multipath/ffi-paths.md) - shared FFI path handle and stats surface

## Related

- [kuic's client migrates to a server's preferred address](/quest/0.23.x/quic-multipath/preferred-address.md) - IPv6-only cellular path targeting via relay `preferred_address`
