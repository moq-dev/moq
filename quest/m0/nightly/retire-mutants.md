# [S] Retire cargo-mutants workflow, config, and scripts

## Goal

Remove `cargo-mutants` from Nightly CI and the repository: delete `.github/workflows/mutants.yml`, its call from `.github/workflows/nightly.yml`, `.cargo/mutants.toml`, `sh/rs/mutants.sh`, the `mutants` recipe in `rs/justfile`, and `cargo-mutants` from `flake.nix`, and update remaining quest/doc references so Nightly stops spending ~848 runner-minutes/night (28% of Nightly compute) on mutation shards. Correctness of the route and resume state machines continues to rely on the TLA+ models (`verify/`), fuzzers, and property tests.

Non-goals: deleting or weakening the TLA+ models, fuzzers, or `resume_model.rs` property tests.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- ✅ Delete `cargo-mutants` CI workflow, `.cargo/mutants.toml`, and both mutant quests (`quest/m3/resume-cut-mutants.md`, `quest/m4/mutants-modelled.md`) completely, relying on TLA+, fuzzers, and property tests (rejected: downgrading to a weekly diff/advisory check; keeping Nightly hard-fail mutants while dropping `mutants-modelled`; keeping as-is).
- Why: an empirical audit of all 12 mutant PRs showed that while mutants caught 2 real bug fixes ([moq-dev/moq#9393](https://github.com/moq-dev/moq/pull/9393), [moq-dev/moq#9750](https://github.com/moq-dev/moq/pull/9750)) and untested `Cause::Cut` code from [moq-dev/moq#9687](https://github.com/moq-dev/moq/pull/9687), running it as an 848-min/night hard-fail gate drove ~3,500+ lines of narrow mutant-killing unit tests (`resume.rs` grew to 12.8k test lines for 4.9k prod lines) and 30+ brittle column-pinned regex exclusions in `.cargo/mutants.toml`, with `mutants-modelled.md` queued to more than double that cost.

The planning PR already deleted `quest/m3/resume-cut-mutants.md` and `quest/m4/mutants-modelled.md` and updated [Nightly](/quest/m0/nightly/README.md). This quest removes the implementation artifacts:

- Delete `.github/workflows/mutants.yml`, `.cargo/mutants.toml`, and `sh/rs/mutants.sh` (plus `sh/rs/mutants-cargo.sh` if present).
- Remove the `mutants` job and comments from `.github/workflows/nightly.yml` and any `mutants` entry in `.github/workflows/alert.yml` or other workflows (`git grep mutants`).
- Remove the `mutants` recipe from `rs/justfile` and `cargo-mutants` from `flake.nix` (if unused elsewhere).
- Clean stale `mutants` references in [audit-cost](/quest/m3/audit-cost.md) and [mbx-b2](/quest/m3/ci/mbx-b2.md) (update `mbx-b2`'s Waiting note so it does not expect `mutants.out` logs once the shards are gone).
- Run `just gh check` and `just check` to verify workflow lints, flake syntax, and quest checks pass.

Public API: none. Wire: none.

## Related

- [Nightly passes on main](/quest/m0/nightly/README.md) - removes 12 nightly shards (~848 runner-min/night) and mutant-survivor reds
- [Prune and consolidate redundant unit tests](/quest/m4/prune-tests/README.md) - cleans up the accumulated unit-test bloat in `moq-net`
