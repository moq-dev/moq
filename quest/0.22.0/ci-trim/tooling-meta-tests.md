# [M] Prune brittle YAML-mirroring and shell-stub tooling meta-tests

## Goal

Cut ~10k LoC of brittle workflow YAML-mirroring tests and heavy shell-stubbing tests across `sh/`, `bench/`, and `infra/` (currently 18,242 LoC across 85 files and ~65 `quest.toml` tasks), replacing YAML-mirror tests with one concise security-invariant workflow test (~150 LoC) while keeping security-guard script tests, PR diff-selection tests, and pure parser/math tests, and stop `module gh` from running `bench/relay.test.py` and `nightly.test.py` on every PR.

Non-goals: weakening workflow security checks (secrets isolation, protected-ref `workflow_run` gates, `publish` environment rules, `actionlint`, `zizmor`, `sh/gh/dependabot.py` auto-merge guards, `sh/gh/winget.sh` token-scope/fork-sync refusals, `sh/gh/remeasure.ts` pin/evidence logic), deleting PR test-selection behavior tests (`sh/rs/select.test.py`, `sh/js/workspace.test.py`), deleting pure logic/parser tests (`sh/api-diff/breaks.test.sh`, `sh/version.test.py` semver logic, `sh/size/report.test.py` math, `infra/nix/src/worker.test.ts`), or deleting `sh/gh/test-inventory.py` itself.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ delete YAML-mirroring and shell-stub tooling tests; keep ~150 LoC of security invariants + pure parser/math tests + narrow `module gh` (rejected: keeping queue/release wiring YAML tests; dropping tooling test pruning).

Changes:

1. **Replace 4.4k LoC of YAML-mirroring tests with one security-invariant test** (`sh/gh/workflow-security.test.ts`, ~150 LoC):
   - Keep ONLY security invariants in `sh/gh/workflow-security.test.ts`:
     - `queue.yml`, `queue-build.yml`, and `queue-nvidia.yml` never reference `secrets.*`, verify exact `main`/candidate refs before checkout, and enforce read-only permissions.
     - `.github/actions/rust-cache/action.yml` enforces its self-hosted ref/workflow guard before running `mbx`, and hosted users hold `id-token: write` without retired `MBX_B2_*` secrets.
     - Privileged `workflow_run` workflows (`release-py.yml`) verify a protected release tag before executing triggering-commit code.
     - No workflow triggered by `schedule` or `workflow_run` names the `publish` environment.
   - Delete literal YAML-structure/step-index/job-name mirror tests: `sh/gh/queue.test.ts` (706L, e.g. line 606 asserting `Object.keys(platform.jobs)`), `sh/gh/setup.test.ts` (228L), `sh/gh/ffi.test.ts` (212L), `sh/gh/cache.test.ts` (176L), `sh/gh/publish.test.ts` (99L), `sh/gh/nightly.test.py` (693L), `sh/gh/test-inventory.test.py` (224L), and the workflow-mirroring portions of `sh/dispatch-query.test.py` (1,194L).
   - **Keep** behavioral security/script logic tests in `sh/gh/dependabot.test.py` (fail-closed author, double head-SHA, and paginated file-list checks), `sh/gh/winget.test.ts` (`winget.sh` token-scope and fork-sync refusals), and `sh/gh/remeasure.test.ts` (`changedPins`, `keepEvidence`, and protected `workflow_run` guards), trimming only non-security YAML structure assertions from them.
2. **Delete ~5.5k LoC of heavy shell-stub tests** that mock `cargo`/`just`/`nix`/`gh`/`dpkg-deb`/`nfpm` via temp `chmod 0755` scripts:
   - Delete `sh/rs/test-lints.test.py` (188L; compiles and runs `cargo nextest` 18+ times in a temp workspace to test `NEXTEST_NO_FAIL_FAST`), `sh/gh/bench-report.test.py` (804L; keep pure JSON/math formatting tests only), `bench/profile.test.py` (800L), `bench/relay.test.py` (381L), `sh/cpp/ffi.test.py` (308L), `sh/gh/ffi.test.py` (291L), `sh/local.test.py` (205L), `sh/coverage.test.py` (160L), `sh/tla.test.py` (158L), `sh/kt/gradle.test.py` (146L), `sh/size/nightly.test.py` (59L), `sh/rs/tsan.test.sh` (32L), and similar stub-only scripts.
   - **Keep** PR diff-selection behavioral tests in `sh/rs/select.test.py` (including `SelectTest`, `test_calls`, and `tested`, which [moq-wire-crate](/quest/0.23/moq-wire-crate.md) uses, and which guard against missed crate selections once unscoped `Gate` moves to Weekly) and `sh/js/workspace.test.py` (dropping only sub-cases that mirror literal recipe text or workflow YAML), plus pure behavioral/parser tests (`sh/api-diff/breaks.test.sh`, `sh/api-diff/scope.test.py`, `sh/api-diff/floors.test.py`, `sh/version.test.py` core semver checks, `sh/size/report.test.py`, `sh/quest-tasks.test.py`, `infra/nix/src/worker.test.ts`, `infra/go/src/worker.test.ts`, `infra/moq-sh/install.test.sh`).
3. **Narrow `sh/gh/check.txt`, `sh/gh/test.txt`, `quest.toml`, and `sh/dispatch.sh`**:
   - Remove `bench/relay.test.py` and `nightly.test.py` from `sh/gh/check.txt` so `module gh` (which runs on every PR via `sh/dispatch.sh:292`) runs only fast repo-wide invariants (`version.py`, `actionlint`, `zizmor`, `workflow-security.test.ts`, `check-runs.ts`, `test-inventory.py`, plus `alert.sh` until `alert.yml` retires).
   - Remove deleted entries from `sh/gh/test.txt` and `[tests.tooling-*]` in `quest.toml` (shrinking ~65 entries to ~15) and tighten `sh/dispatch.sh:300` (`module tooling`) accordingly.
4. **Validation**: run `just ci` and `just gh test` and report before/after tooling test LoC, file count, and wall time in `## Validation`.

Public API: none. Wire: none.

## Related

- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - unblocks `platform.yml` sharding previously gated by `sh/gh/queue.test.ts:606`
- [Retire alert.yml and Discord workflow alerting](/quest/parked/retire-alert-workflow.md) - removes remaining alert checks
