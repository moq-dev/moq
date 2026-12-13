# [S] Dogfood vango on kixel-net and moq-net pure sync tests

## Goal

Once Stage 1 of `vango` ships in `kixel-ai/rust2`, differentially verify `vango test --yolo` and `vango test` against `cargo nextest` on `kixel-net`'s pure sync route algebra and `moq-net`'s pure sync codec/varint unit tests, and measure edit-to-test-verdict CPU-seconds and retired instructions against stock Cargo.

Non-goals: replacing stock Cargo and `cargo nextest` for CI, release builds, or `unsafe`/async/QUIC tests.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11228](https://github.com/moq-dev/moq/issues/11228)): ✅ track `vango` dogfooding in `parked` gated on `kixel-ai/rust2` `quest/m2/vango/` Stage 1 (rejected: closing as premature).

Note: PR `#11083` already extracted the route algebra out of `rs/moq-net` into `rs/kixel-net` (`default = []`, pure sync), so dogfooding covers both `rs/kixel-net` and `rs/moq-net`'s pure sync modules (codec, varint).

- Once `vango` Stage 1 (`vm-core`, `warm-cargo`, `bytecode-and-std`) lands in `kixel-ai/rust2`, run `vango test --yolo` and `vango test` on `kixel-net` and `moq-net`'s pure sync unit tests and differentially compare pass/fail verdicts against `cargo nextest`.
- Measure warm edit-to-test-verdict wall time, CPU-seconds, and retired instructions on `kixel-net` and `moq-net` hub edits versus incremental `cargo nextest` and `swole test`, filing upstream issues in `kixel-ai/rust2` for any MIR/std gaps or speed shortfalls.
- Decide from measured results whether to wire `vango` into local dev loops alongside [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md).

Public API: none. Wire: none.

## Waiting

- kixel-ai/rust2: Stage 1 of `quest/m2/vango/` (`vm-core`, `warm-cargo`, `bytecode-and-std`) ships in `kixel-ai/rust2`. Check `kixel-ai/rust2` `quest/m2/vango/` or `vango --version`.

## Closes

- [#11228](https://github.com/moq-dev/moq/issues/11228)

## Related

- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.0/swole-test-rollout.md) - shared fast test-runner dev-loop plan
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - reduces `moq-net` hub-edit rebuild cascades
