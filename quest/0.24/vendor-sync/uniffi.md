# [S] UniFFI generator forks are current

## Goal

moq's UniFFI forks carry every fix their upstreams have landed since the last
check that moq's generated bindings need, and moq pins the updated forks:

- [kixelated/uniffi-rs](https://github.com/kixelated/uniffi-rs) from
  [mozilla/uniffi-rs](https://github.com/mozilla/uniffi-rs), pinned in
  `rs/uniffi-bindgen/Cargo.toml`
- [kixelated/uniffi-bindgen-go](https://github.com/kixelated/uniffi-bindgen-go)
  from [NordSecurity/uniffi-bindgen-go](https://github.com/NordSecurity/uniffi-bindgen-go)
- [kixelated/uniffi-bindgen-cpp](https://github.com/kixelated/uniffi-bindgen-cpp)
  from [livekit/uniffi-bindgen-cpp](https://github.com/livekit/uniffi-bindgen-cpp)

## Plan

Recurring child of the [vendor sync](/quest/0.24/vendor-sync/README.md), which
says how each run works and recurs. UniFFI stays supported (and its forks stay
synced) until [snek ffi v2](/quest/parked/snek-ffi-v2.md) replaces UniFFI
(after retiring `quest/0.23/ffi-exporter.md` in
[moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)); the next run
after that cutover drops this child. Until then, carry each non-obvious
generator fix into [snek-ffi-v2.md](/quest/parked/snek-ffi-v2.md)'s
carried-over list so the replacement retains it.
[rust2 removed its UniFFI fork](https://github.com/kixel-ai/rust2/pull/690).

A port means a commit on the corresponding `kixelated` fork and a pin bump in
moq (`rs/uniffi-bindgen/Cargo.toml` and `Cargo.lock` for Mozilla; `flake.nix`
and the copies its comments list for Go and C++), with regenerated bindings
diffed, each wrapper's check run, and `just test interop --all`.

Last checked 2026-12-14 ([moq-dev/moq#11805](https://github.com/moq-dev/moq/pull/11805)),
with public advisories:

| Upstream | Pin | Head checked |
|---|---|---|
| mozilla/uniffi-rs | `a9921d39b` (base `v0.32.2`) | [`584e99cf`](https://github.com/mozilla/uniffi-rs/commit/584e99cffb10f9c2a40b61f4b50ef3ee97dba2ff) |
| NordSecurity/uniffi-bindgen-go | `v0.10.0-kixelated.3+v0.32.0` | [`0b7fb4ce`](https://github.com/NordSecurity/uniffi-bindgen-go/commit/0b7fb4ceef12021bd7f790cc516fa9133e001813) |
| livekit/uniffi-bindgen-cpp | `v0.11.0-kixelated.8+v0.32.2` | [`20bef754`](https://github.com/livekit/uniffi-bindgen-cpp/commit/20bef754391023df147267482513c35120dee343) |

For Mozilla's
[GHSA-mrxp-mvfr-53r7](https://github.com/mozilla/uniffi-rs/security/advisories/GHSA-mrxp-mvfr-53r7),
[kixelated/uniffi-rs#2](https://github.com/kixelated/uniffi-rs/pull/2) keeps
Kotlin wrappers reachable through JNA handle cloning on Android API 26+ and
the JVM; keep the explicit close guard too. The 0.32 contract stays until a
coordinated upgrade.

Check first: whether the crates.io runtime carries the
[async destructor](https://github.com/mozilla/uniffi-rs/commit/74db9d799e43afe3a319980218ea4c8143caa2d6)
and [panic payload](https://github.com/mozilla/uniffi-rs/commit/aba8ff347b15c3630a136ed56b3405e04ae8d129)
fixes, both later than 0.33.0. No known MoQ destructor needs a runtime fork.

Ruled out unless MoQ starts using the feature: fixes for borrowed byte slices,
foreign-implementable traits, custom types, dollar-bearing defaults, recursive
enums, and renamed types have no consumer; recheck these uses before skipping
one. The Android nullability fix needs the newer status buffer. Upstream's
parser, JNI backend, mutable bytes, and library-mode removal belong to a
generator redesign, not a port.

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run once per release cycle
