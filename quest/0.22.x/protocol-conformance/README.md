# Cross-language protocol registry and hostile conformance vectors

## Goal

Eliminate recurring wire, limit, and state-machine drift between Rust (`rs/moq-net`, `rs/kuic`, `rs/moq-mux`, `rs/moq-json`), TypeScript (`js/net`, `js/qmux`, `js/hang`, `js/json`), and `drafts/*.md` by establishing `vectors/protocol/`, `vectors/wire/`, and `vectors/state/` as a single checked source of truth that verifies the `0.22.x` dual-implementation stack now and acts as the black-box conformance gate when `0.23`'s `rust2-wasm` retires the hand-written JS port.

Non-goals: relocating existing fixtures already tracked in `/quest/0.24/repo-layout/vectors-and-test-layout.md`, introducing code generation for Rust/TS wire constants, or replacing hand-written codecs before `rust2`/`rattle2`.

## Plan

`vectors/` is already wired into both `rs` and `js` CI dispatch (`sh/dispatch.sh:180,232`), so adding shared manifests and fixtures under `vectors/` automatically gates both stacks without extra routing. Children split cleanly into three independent PRs (registry, wire corpora, and state transcripts) that run in parallel once the underlying `0.22.0` parity fixes land.

## Related

- [Centralize shared vectors/, fix moq-interop paths, and group test/](/quest/0.24/repo-layout/vectors-and-test-layout.md) - relocates older fixtures into `vectors/` in `0.24`
