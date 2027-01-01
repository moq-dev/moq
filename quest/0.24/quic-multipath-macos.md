# [S] A macOS client opens extra paths

## Goal

A `moq-tokio` (and `moq-ffi` / `moq publish`) client on macOS opens a path per
configured interface, as it does on Linux, so a Mac on Wi-Fi and Ethernet or a
tethered phone keeps its session when one link drops. Until then a macOS client
configured to open an extra path refuses to start.

## Plan

Decided 2026-11-26 (`/quest-plan` via kixel-ai/kixel.ai) and reaffirmed
2026-12-31 (maintainer, `/quest-plan`): ✅ defer macOS and Windows desktop
multipath to `0.24` so `0.23.x` focuses on Linux contribution, relays, and
mobile (rejected: enabling macOS alongside iOS in `0.23.x`).

The Darwin interface selection lands with
[iOS](/quest/0.23.x/quic-multipath/ios.md). What is left here is to lift the
macOS startup refusal in `moq-tokio`'s config, enable the Darwin routing path
on macOS, and verify on a Mac with two real interfaces: the second path
validates, and taking the sending interface down keeps the original connection
open (`connects() == 1`) with a bounded gap.

Public API: none (lifts the macOS refusal on existing multipath config). Wire:
none.

## Hosts

- macos - verification requires two real interfaces on a Mac

## Required

- [An iOS client opens a path per interface](/quest/0.23.x/quic-multipath/ios.md) - the Darwin interface selection this enables on macOS

## Related

- [QUIC multipath for production](/quest/0.23.x/quic-multipath/README.md) - the production multipath plan
