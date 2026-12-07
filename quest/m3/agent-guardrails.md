# [M] Static agent guardrails, kio debug lock-order detector, and test-weakening gate

## Goal

Turn the repo's recurring code-review and agent-safety rules into automatic mechanical checks: static lints that stop lock-across-await bugs, raw `tokio::spawn` leaks, and silently dropped un-ended producers; an opt-in `cfg(debug_assertions)` lock-order cycle detector in `kio` (enabled in `moq`'s test harness) that catches `A -> B` / `B -> A` inversions on any test run without needing a timing race; and `RISK.md` high-risk coverage for `test/interop/compat/planned-breaks.json` so PRs that relax wire-compatibility gates are always flagged.

Non-goals: duplicating the untrusted-input panic-lint spike ([panic-lints-spike](/quest/m3/panic-lints-spike.md)), migrating every existing `tokio::spawn` site ([spawn-audit](/quest/m3/spawn-audit.md)), or adding runtime overhead to release builds.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works):

- ✅ Land mechanical agent guardrails, a `kio` debug lock-order cycle detector, and `RISK.md` coverage for test-weakening files in `m3` (rejected: continuing to rely solely on reviewer vigilance; skipping the lock-order detector in favor of TSan alone, which only catches races when both lock paths collide concurrently).

Implementation steps:

- **Static lints and CI checks**:
  - In workspace `Cargo.toml` / `clippy.toml`, enable `clippy::await_holding_lock = "deny"` across the workspace (note `clippy::allow_attributes_without_reason` is already enforced via `-D warnings` and `CARGO_BUILD_WARNINGS=deny`).
  - Add a lightweight check in `sh/rs/` (or `clippy.toml` `disallowed-methods` with an explicit narrow allowlist of runtime adapter files) that rejects new raw `tokio::spawn` and `tokio::task::spawn_blocking` calls in library crates; shrink the allowlist as [spawn-audit](/quest/m3/spawn-audit.md) lands.
  - Audit terminal producer/stream handles in `moq-net` (such as `track::Producer`, `group::Producer`, and similar close-or-abort handles) for `#[must_use]` and, where dropping without explicit finish/abort is a bug rather than an intentional shorthand, add opt-in test checks or document intentional drop semantics clearly so agents cannot silently swallow stream termination.
  - Add `js/watch/verify/README.md` and `js/publish/verify/README.md` to `sh/coverage-tables.py` (wired in `sh/dispatch.sh`) so JS TLA+ coverage tables cannot drift silently before [js-verify-bfs](/quest/m3/js-verify-bfs.md) retires those `.tla` files.
- **Opt-in debug lock-order cycle detector in `kio`**:
  - Inside `rs/kio`'s `Lock` (compiled only under `#[cfg(debug_assertions)]` and gated behind an opt-in environment variable or feature, matching `KIO_DENY_HOST_TIMERS`, so downstream `kio` patch consumers never hit unexpected debug panics), track each thread's currently held lock stack and maintain a process-wide directed lock-order graph keyed by lock class/site (using `#[track_caller]` or explicit lock-site IDs so dynamic per-instance locks of the same role share a class without unbounded graph growth, while distinguishing distinct lock roles). Enable it by default in `moq`'s CI/test harness.
  - On acquisition of lock `B` while holding `A`, record edge `A -> B` and check reachability back to `A`; panic immediately with both acquisition call stacks on any cycle (`A -> ... -> B -> A`).
  - Run the existing workspace test suite with the detector enabled and fix any real lock-order inversions discovered (or document intentional same-type hierarchical ordering with a dedicated ordering helper if a tree/parent-child lock pattern legitimately nests two instances of the same type).
- **Wire-gate weakening protection in `RISK.md`**:
  - Add `test/interop/compat/planned-breaks.json` to `RISK.md` under `## High` so PRs that relax wire-compatibility gates are automatically classified High risk for human review (leaving `sh/gh/test-inventory.allow` and `test/audio-quality/budgets.json` out of `## High` so routine quest-path renames and baseline recalibrations stay at their normal risk tier).

Public API: additive (`#[must_use]` attributes on public producer handles where added; opt-in debug lock-order env/feature in `kio`). Wire: none.

## Related

- [Spike panic-preventing Clippy lints on untrusted-input crates](/quest/m3/panic-lints-spike.md) - separate spike evaluating `unwrap_used`/`indexing_slicing`/`arithmetic_side_effects`/`panic`
- [Spawn audit](/quest/m3/spawn-audit.md) - migrates existing private `tokio::spawn` calls to `kio::Tasks`, shrinking the allowlist introduced here
- [Remove error-variant matches](/quest/m3/error-matches.md) - removes remaining error-matching sites enforced by `AGENTS.md`
- [Replace JS TLA+ flow models with a TypeScript BFS checker](/quest/m3/js-verify-bfs.md) - retires the JS TLA+ tables once replaced
