# Prove core invariants and retire Rust TLA+ models

## Goal

Every Rust TLA+ model under `rs/moq-net/verify/` is retired in favor of exact-parity `kla` state machines checked in `cargo nextest`, and focused single-tool, named-property proof quests cover high-value safety, liveness, and arithmetic invariants across `kongest`, `kuic`, `kio`, `moq-uring`, `moq-tokio`, `moq-auth`, and `moq-relay`. Once all children finish, this epic cleans up retired Rust `tla` CI legs and reviews the bugs found to decide whether to expand formal proofs to media, gateways, and bindings.

Boundaries and non-goals: Rust proofs only (replacing `js/{publish,room,watch}/verify/*.tla` with a TypeScript BFS checker lives in [js-verify-bfs](/quest/m3/js-verify-bfs.md), and hand-written `js/net` stays outside this epic); `moq-net` wire-affecting invariants finished in [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446); varint/length Kani proofs finished in [moq-dev/moq#10864](https://github.com/moq-dev/moq/pull/10864); send-credit pure machine stays in [send-credit-machine](/quest/m3/send-credit-machine.md); QMux verification stays in [qmux-consolidation/verify](/quest/m4/qmux-consolidation/verify.md).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ prove core protocol, transport, and runtime layers using code-level tools (`kla`, Verus, Kani, keeping Agda `route-algebra` for unbounded algebra), retire Rust `.tla` specs incrementally, fix small non-breaking root causes inline, and file reproducible fix quests for larger counterexamples.

Decided 2026-12-01 (maintainer, `/quest-import` of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ run model checks and fairness-based liveness on `kla` / `kla::live` ([moq-dev/moq#10047](https://github.com/moq-dev/moq/pull/10047)).

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works): ✅ moved this epic from `m4` to `m3` (sorting into patch-safe verification), split breaking `kio` `model` feature removal into [kio-drop-model](/quest/m3/kio-drop-model.md), and moved `js/{publish,room,watch}/verify/*.tla` replacement to [js-verify-bfs](/quest/m3/js-verify-bfs.md).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split the 6 overloaded `[L]` children (which mixed finite `.tla` retirements with open-ended multi-tool audits across 10-20 files and referenced non-existent `NewReno`) into 4 tight, finite TLA+-retirement quests (`retire-subscribe-tla`, `retire-resume-failover-tla`, `retire-receive-credit-tla`, `retire-handover-tla`) plus 7 focused single-tool, named-property subsystem quests (`kongest-arithmetic-kani` with `gcc` instead of `NewReno`, `kuic-streams-and-recovery`, `kio-primitives-verify`, `moq-uring-safety-kla`, `moq-tokio-driver-kla`, `moq-auth-grants-verus`, `moq-relay-lifecycle-kla`), and reconciled the stale `js/*/verify/*.tla` boundary sentence above with [js-verify-bfs](/quest/m3/js-verify-bfs.md) (rejected: keeping only the 4 TLA+ retirements; keeping 6 giant files in place; Drop).

### Epic's own closing work (once all children merge)

1. Confirm all Rust `.tla` specs under `rs/moq-net/verify/` owned by this epic and [send-credit-machine](/quest/m3/send-credit-machine.md) are retired (keeping `rs/moq-net/verify/warm/` and `.agents/skills/verify-warm/` while [warm-model-kla](/quest/m3/cache-routing/warm-model-kla.md) is still open), remove retired Rust `tla` matrix legs from `.github/workflows/nightly.yml` and obsolete `verify-*` skills from `.agents/skills/` (leaving `rs/moq-net/verify/route-algebra/` intact), update remaining quest references to deleted Rust `.tla` models, and update `REVIEW.md` -> Models.
2. Tally the real bugs and counterexamples uncovered across [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446) and every child quest here, and present a `Maintainer:` decision on whether to expand formal proofs to media, gateways, and bindings.

Public API: none. Wire: none.

## Related

- [moq-net's send credit is a pure state machine checked in cargo test](/quest/m3/send-credit-machine.md) - retires `SendCredit.tla` via `kla`
- [Replace JS TLA+ models with TS BFS](/quest/m3/js-verify-bfs.md) - retires `js/{publish,room,watch}/verify/*.tla`
- [Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance](/quest/m4/qmux-consolidation/verify.md) - covers QMux state machines via `kla`
- [Verus proves moq-net's subscription accounting](/quest/m5/verus-subscribe.md) - speculative Verus proof complementing `kla`
