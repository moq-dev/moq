# [M] Pre-cutover trim of js/net ietf, resume, and reload test bloat

## Goal

Cut ~28k LoC from `js/net` immediately (before [rust2-wasm](/quest/0.23/rust2-wasm/README.md) retires `js/net` in `0.23`) by pruning `js/net/src/ietf/` unit tests (15.6k LoC), `js/net/src/resume.test.ts` cases duplicated by `resume.model.test.ts` (11.5k LoC), and mock-heavy `js/net/src/connection/reload.test.ts` (3.4k LoC) to cut Bun test runtime (`js/net` is 99.6% of JS unit-test time) and cross-package PR churn.

Non-goals: changing `js/net` runtime/wire behavior, weakening `js/net/src/resume.model.test.ts`, `just test interop`, `just test js-peers`, or `just test bare-fin`, or waiting on `rust2-wasm`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ perform an immediate pre-cutover trim of `js/net`'s highest-churn test piles rather than waiting for `rust2-wasm` (rejected: skipping `js/net` trim until `rust2-wasm`).

Approach:

1. **`js/net/src/ietf/`** (15,633 LoC, 460 tests across 28 files: `publisher.test.ts` 6,146L, `subscriber.test.ts` 2,239L):
   - Delete per-draft unit-test permutations for this low-effort compatibility layer on a retiring port, keeping **1 wire-codec round-trip smoke test** + cross-language `just test interop` and `just test js-peers`.
2. **`js/net/src/resume.test.ts`** (11,464 LoC, 286 tests):
   - Delete unit tests whose switching/eviction/skip/ordering invariants are already checked by `js/net/src/resume.model.test.ts` (1,165L) and `test/resume-model.sh`, keeping only distinct JS-specific edge cases not modeled there.
3. **`js/net/src/connection/reload.test.ts`** (3,416 LoC, 62 tests, 41 mocks, 32 private/global patches):
   - Collapse into a concise behavioral reconnect/backoff/visibility suite (~600 LoC) with one scoped `WebTransport`/page-lifecycle stub.
4. **Validation**: run `just ci` and `just test bare-fin`, reporting before/after `js/net` test LoC, test count, and `bun test` wall time in `## Validation`.

Public API: none. Wire: none.

## Related

- [Retire the JS protocol port on rust2-wasm](/quest/0.23/rust2-wasm/README.md) - retires the remainder of `js/net` in `0.23`
- [Consolidate moq-net integration, ietf, and moq-net-tests](/quest/0.22.0/test-consolidation/moq-net-integration-and-ietf.md) - Rust counterpart
