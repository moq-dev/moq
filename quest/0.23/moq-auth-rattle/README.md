# Prepare standalone snek toolchain and Rattle foundation crates

## Goal

Land the two patch-safe, non-breaking prerequisites for graduating `moq_auth` to native Rattle while `version.json` is still `phase = "additive"`: wire standalone `snek` and `https://mir.moq.dev` MIR verification into `flake.nix` and CI, and move the `moq`-owned Rattle foundation crates (`rattle/kio`, `rattle/paths`, `rattle/kixel_net`) canonically into `moq`.

Public API: none. Wire: none.

Non-goals: cutting `rs/moq-auth` or `js/auth` over to Rattle or making any public API or wire change (both stay in [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) for `0.24`).

## Plan

Decided 2026-12-26 (maintainer), moved to `0.23.x` on 2026-12-28 (`0.23` audit & roadmap plan), and promoted back to `0.23` on 2026-12-28 (`moq-net` Rattle redesign):
- ✅ Run these two non-breaking prerequisites in `quest/0.23/moq-auth-rattle/` ahead of [Redesign moq-net and moq-lite-08 in native Rattle for 0.23](/quest/0.23/moq-net-redesign/README.md) now that `snek-v0.2.0` has published, while the `moq-auth` Rust and WasmGC JS cutovers stay in [quest/0.24/moq-auth-rattle/](/quest/0.24/moq-auth-rattle/README.md).

Decided 2026-12-27 (afk-unsure, /quest-afk, per [#14480](https://github.com/moq-dev/moq/issues/14480)):
- ✅ Drop the sequential [moq-dev/kodecs#539](https://github.com/moq-dev/kodecs/issues/539) gate so these prerequisites run on `x86_64-linux` and `aarch64-linux` (`azure-arm`) in parallel with `moq-dev/kodecs#642` as soon as bwrap-free `snek-v0.2.0` publishes (rejected: waiting sequentially for `moq-dev/kodecs#539`).

Sequential order:
1. [Wire standalone snek toolchain and MIR verification into moq CI](/quest/0.23/moq-auth-rattle/toolchain-and-ci.md)
2. [Move kio, paths, and kixel_net Rattle foundation crates into moq](/quest/0.23/moq-auth-rattle/foundation-crates.md)

## Related

- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - `0.24` breaking Rust and JS cutover epic building on these foundations
- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - parent graduation issue
- [Graduate kodecs-h265 and rbsp from rattle2 as native Rattle](https://github.com/moq-dev/kodecs/issues/539) - parallel `kodecs` graduation track (`moq-dev/kodecs#642`)
