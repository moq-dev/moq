# Prove core implicit invariants and retire Rust TLA+ models

## Goal

Every unverified implicit invariant across MoQ's four Rust core pillars (`moq-net`, `kuic` + `kongest`, `kio` + `moq-uring` + `moq-tokio`, and `moq-relay` + `moq-auth`) is systematically extracted and either proved at code level (`kio::model`, Verus, Kani, Agda) or refuted with a concrete counterexample (fixed inline when small and non-breaking, or filed as a reproducible fix quest). Every Rust TLA+ model under `rs/moq-net/verify/` is retired in favor of pure `kio::model` state machines, and once all children finish, this epic reviews the core findings to decide whether to plan a full-repository expansion covering media, gateways, and bindings.

Boundaries and non-goals: Rust proofs only (skip formalizing hand-written `js/net` until [rs2ts-js](/quest/m5/rs2ts-js.md) ships Rust `@moq/net`); leave `js/{publish,room,watch}/verify/*.tla` untouched until those packages have a code-level replacement; `moq-net` wire-affecting invariants run before the `lite-07` freeze in [lite07-wire-invariants](/quest/m2/lite07-wire-invariants/README.md); varint/length Kani proofs stay in [codec-kani](/quest/m4/codec-kani.md); send-credit pure machine stays in [send-credit-machine](/quest/m4/send-credit-machine.md); QMux verification stays in [qmux-consolidation/verify](/quest/m4/qmux-consolidation/verify.md).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- Goal: ✅ Core protocol, transport, and runtime layers first (all four pillars: `moq-net`, `kuic`+`kongest`, `kio`+`moq-uring`+`moq-tokio`, `moq-relay`+`moq-auth`), expanding to the full repository only if the core pass uncovers useful issues (rejected: full repository immediately; inventory only; drop; narrower pillar subsets).
- Timing: ✅ Split: strict `lite-07` wire-affecting invariants in `m2` ([lite07-wire-invariants](/quest/m2/lite07-wire-invariants/README.md)), and this epic in `m4` behind the `0.22.0` release cut (rejected: all after `0.22.0`; all before `0.22.0`).
- Proof tools: ✅ Code-level proofs only (`kio::model` + Verus now, plus Kani in `m4` after [codec-kani](/quest/m4/codec-kani.md), keeping Agda `route-algebra` for unbounded algebra), with no new standalone TLA+ models (rejected: new TLA+ models; one-shot proofs; dropping Kani or Verus).
- TLA+ retirement: ✅ Replace all Rust `rs/moq-net/verify/*.tla` models incrementally with pure `kio::model` state machines (adding fairness-based liveness/SCC checking to `kio::model`), delete the three `*-trace-validation` quests, switch [qmux-consolidation/verify](/quest/m4/qmux-consolidation/verify.md) and [route-forward-states](/quest/m4/route-forward-states.md) to `kio::model`, update [send-credit-machine](/quest/m4/send-credit-machine.md) to retire `SendCredit.tla`, fold `m3/verify-failover-source-closure.md` into [moq-net-resume-failover](/quest/m4/formal-invariants/moq-net-resume-failover.md), and leave `js/{publish,room,watch}/verify/*.tla` untouched (rejected: keep existing `.tla` specs and trace-validation quests; keep TLA+ for liveness models only; keep `verify-failover-source-closure` in `m3`; retire `js/*/verify/*.tla` now).
- JS handling: ✅ Rust proofs only; skip formalizing hand-written `js/net` until `rust2` ships `@moq/net` (rejected: TS BFS checker; conformance vectors on hand-written `js/net`).
- Counterexamples and expansion: ✅ Fix small non-breaking root causes inline, file reproducible fix quests for larger/breaking counterexamples, and gate full-repo expansion on a closing review of core findings (rejected: fix every counterexample inline; file quests only).

Updated 2026-12-01 (maintainer): ✅ the fairness-based liveness checker landed as `kla::live` in kixel-ai/rust2's `kla` crate, moq's model checker moved out of `kio::model`, so the `kio-model-liveness` quest is retired and this epic's liveness checks come from `kla::live`.

### Epic's own closing work (once all children merge)

1. Confirm all Rust `.tla` specs under `rs/moq-net/verify/` owned by this epic and [send-credit-machine](/quest/m4/send-credit-machine.md) are retired (keeping `rs/moq-net/verify/warm/` and `.agents/skills/verify-warm/` if [cache-routing/select](/quest/m3/cache-routing/select.md) is still open, or replacing them with the `kla::live` warm-pull liveness proof here if `select.md` already landed before moq could use `kla`, per the 2026-11-29 decision on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)), remove retired Rust `tla` matrix legs from `.github/workflows/nightly.yml` and obsolete `verify-*` skills from `.agents/skills/` (leaving `js/{publish,room,watch}/verify/` and `rs/moq-net/verify/route-algebra/` intact), update any remaining quest references to deleted Rust `.tla` models (such as `quest/m3/cache-routing/select.md`, `quest/m4/group-takeover.md`, and `quest/m5/verus-subscribe.md`) to point to the `kio::model` checks, and update `REVIEW.md` -> Models accordingly.
2. Tally the real bugs and counterexamples uncovered across [lite07-wire-invariants](/quest/m2/lite07-wire-invariants/README.md) and every child quest here, and run `/quest-plan` (or present a `Maintainer:` decision) on whether to expand the implicit-invariant audit to the rest of the repository (`moq-mux`, `hang`, `moq-archive`, gateways, `moq-ffi` / bindings, `moq-video`, `moq-audio`).

Public API: none. Wire: none.

## Waiting

- Maintainer: How does moq take kixel-ai/rust2's `kla` crate, whose `kla::live` the liveness checks in this epic, [send-credit-machine](/quest/m4/send-credit-machine.md), [qmux-consolidation/verify](/quest/m4/qmux-consolidation/verify.md), and [cache-routing/select](/quest/m3/cache-routing/select.md) need? moq's checks still use `kio::model`, which has no liveness, no moq quest switches them to `kla`, and moq is public while rust2 is private, so moq cannot depend on `kla` by git.
  - Publish kla and plan a moq quest switching to it (Recommended) - publish `kla` to crates.io, then one moq quest moves every `kio::model` check to `kla` and drops `kio`'s `model` feature, so one checker serves safety and liveness
  - Copy kla::live into kio::model - no publish step, but two checkers to keep in sync
  - Keep TLC for liveness until kla ships - dependents port safety checks now and keep the liveness `.tla` specs, reversing part of the 2026-11-28 retirement decision

## Related

- [Prove lite-07 wire-affecting implicit invariants or fix counterexamples](/quest/m2/lite07-wire-invariants/README.md) - pre-freeze lite-07 wire invariant pass
- [moq-net's send credit is a pure state machine checked in cargo test](/quest/m4/send-credit-machine.md) - retires `SendCredit.tla` via `kio::model`
- [Kani proves the varint codecs and length arithmetic for every input](/quest/m4/codec-kani.md) - brings Kani into CI for bounded codec/arithmetic proofs
- [Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance](/quest/m4/qmux-consolidation/verify.md) - covers QMux state machines via `kio::model`
- [Verus proves moq-net's subscription accounting](/quest/m5/verus-subscribe.md) - speculative Verus proof complementing `kio::model`
