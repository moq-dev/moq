# [M] Trim js/net ietf, resume, and reload test bloat

## Goal

Cut ~28k LoC from `js/net` by pruning `js/net/src/ietf/` unit tests (15.6k LoC), `js/net/src/resume.test.ts` cases duplicated by `resume.model.test.ts` (11.5k LoC), and mock-heavy `js/net/src/connection/reload.test.ts` (3.4k LoC) to cut Bun test runtime (`js/net` is 99.6% of JS unit-test time) and cross-package PR churn.

Non-goals: changing `js/net` runtime/wire behavior, or weakening `js/net/src/resume.model.test.ts`, `just test interop`, `just test js-peers`, or `just test bare-fin`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ trim `js/net`'s highest-churn test piles (`js/net` stays hand-written after [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782) retired `rust2-wasm`, making Bun test runtime and PR churn reduction even more valuable).

Approach:

1. **`js/net/src/ietf/`** (15,633 LoC, 460 tests across 28 files: `publisher.test.ts` 6,146L, `subscriber.test.ts` 2,239L):
   - Delete per-draft unit-test permutations for this low-effort compatibility layer (`AGENTS.md`), keeping **1 wire-codec round-trip smoke test** + cross-language `just test interop` and `just test js-peers`.
2. **`js/net/src/resume.test.ts`** (11,464 LoC, 286 tests):
   - Delete unit tests whose switching/eviction/skip/ordering invariants are already checked by `js/net/src/resume.model.test.ts` (1,165L) and `test/resume-model.sh`, keeping only distinct JS-specific edge cases not modeled there.
3. **`js/net/src/connection/reload.test.ts`** (3,416 LoC, 62 tests, 41 mocks, 32 private/global patches):
   - Collapse into a concise behavioral reconnect/backoff/visibility suite (~600 LoC) with one scoped `WebTransport`/page-lifecycle stub.
4. **Parameterize production-constant runtime traps & apply 30-day empirical `"good tests"` guardrails** (measured baseline: `ietf/` + `resume.test.ts` + `reload.test.ts` are only 2.12 s of `js/net`'s 36.97 s test runtime):
   - `js/net/src/flights.test.ts:19-512` (**2.72 s**, 7.3% of `js/net`): allocates and gzips 40-80 MiB of 1 MiB frames per test across 28 tests solely to cross the 32 MiB tail cap. Verify the 32 MiB constant once and parameterize a small test tail cap (e.g., 4 KiB) for the behavioral flight tests.
   - `js/net/src/lite/proofs.test.ts:127-246` (**2.83 s**, 7.7% of `js/net`; [#10463](https://github.com/moq-dev/moq/issues/10463) saw them hit Bun's 5 s timeout under load, and each now takes 0.35-0.67 s alone and at most 0.75 s with the `js/net` and `js/watch` suites running together): verify `MAX_PROVEN_RUNS` once in a pure ledger test and inject a small test cap on `Subscriber` for the 4 session recovery tests.
   - **Empirical `"good tests"` guardrails (KEEP)**: in `js/net/src/ietf/`, preserve the `fetch fanout: a moq-transport history copy outlives its last counted reader mid-fill` test (caught real regressions in 2 Queue runs: [51629148594](https://github.com/moq-dev/moq/actions/runs/51629148594) and [50193450559](https://github.com/moq-dev/moq/actions/runs/50193450559)) and `an initial announcement write failure disposes its listener`. In `js/net/src/resume.test.ts` (caught bugs in 116 sessions across 4 hosts), delete only cases verified covered by `resume.model.test.ts`.
5. **Validation**: run `just ci` and `just test bare-fin`, reporting before/after `js/net` test LoC, test count, and `bun test` wall time in `## Validation`.

Public API: none. Wire: none.

## Related

- [Consolidate moq-net integration, ietf, and moq-net-tests](/quest/0.22.0/test-consolidation/moq-net-integration-and-ietf.md) - Rust counterpart
