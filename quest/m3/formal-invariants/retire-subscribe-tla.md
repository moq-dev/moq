# [M] Retire SubscribeAccounting.tla and SubscribeDedup.tla with kla

## Goal

Every safety and liveness property in `rs/moq-net/verify/subscribe/` (`SubscribeAccounting.tla` and `SubscribeDedup.tla`), plus the cut-`GROUP_END` and full credit-return checks from [moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447), runs directly on the real Rust subscription/demand code via `kla` / `kla::live` in `cargo nextest`, and `rs/moq-net/verify/subscribe/` plus `.agents/skills/verify-subscribe/` are deleted.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split out from monolithic `moq-net-subscribe-machine.md` as a finite, exact-parity TLA+ retirement quest (dropping open-ended "every implicit invariant across session/announce/tracks" mandates).

Scope:
1. Port every safety and liveness rule from `SubscribeAccounting.tla` (including cut `GROUP_END` and plain-reset/WebTransport cases) and `SubscribeDedup.tla` (per-range `Priority`, `Group Order`, `Max Age` demand folding, stale settlement, and relay N-to-1 deduplication) onto pure `kla` / `kla::live` machines driven by `rs/moq-net/src/lite/{publisher,subscriber}.rs`, `src/tail.rs`, and `src/model/track/demand.rs`, with witness reachability assertions.
2. Extend `rs/moq-net/src/lite/publisher/accounting_model.rs` ([moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447)) with a multi-frame group that finishes past the next start so it hits a reset keeping the group header while cutting `GROUP_END`, asserting `SUBSCRIBE_SKIP` names exactly the strictly interior starts (not the group's own start) and that every byte of stream credit returns.
3. Delete `rs/moq-net/verify/subscribe/` and `.agents/skills/verify-subscribe/`, update `sh/coverage-tables.py` and Nightly `tla` matrix legs, and repoint remaining references (`quest/m4/group-takeover.md`, `quest/m5/verus-subscribe.md`) to the `kla` tests. Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.

## Closes

- [#10541](https://github.com/moq-dev/moq/issues/10541)

## Related

- [Verus proves moq-net's subscription accounting](/quest/m5/verus-subscribe.md) - optional unbounded Verus proof on the same Rust code
