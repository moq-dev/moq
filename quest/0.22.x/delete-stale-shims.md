# [XS] Delete stale pre-0.15 smoke, pre-kuic bench, and moved-package shims

## Goal

Remove live dead shims that are no longer needed on `main` or against `origin/release`: pre-0.15 relay config fallback in `test/smoke`, pre-rename `fuzz`/`moq-quic` compatibility shims in `bench/` and `sh/`, and the retired `@moq/obs` baseline skip in `sh/api-diff/run.sh`.

Non-goals: removing post-0.22 or `0.23`-gated shims (`Cargo.toml` excludes, `moq-tokio` `warn_zero`, `js/publish` `invisible`, `test/smoke` `frameCount`, `sh/size/report.py` `RETIRED` entries), which live in [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md); touching `moq-hls/_bench` or `moq-shaper/test`, which workspace dev-dependencies actively use.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` codebase pruning): ✅ land the immediately deletable shims in a patch-safe quest and fold the `0.23`/post-0.22 shims into `remove-deprecated-apis.md` (rejected: inline fix on the planning branch; keeping as-is).

Steps:

1. Delete `test/smoke/smoke-legacy.toml` and remove its pre-0.15 relay-config fallback branch in `test/smoke/smoke.sh:732-742` (every channel ships `moq-relay >= 0.15`).
2. Delete `bench/legacy_fuzz.py` and `bench/legacy_fuzz.test.py`, drop its callers in `sh/gh/nightly.sh:87` and `sh/rs/instructions.sh:151` (plus any remaining `legacy_fuzz` references), and drop the temporary `moq-quic` pre-`kuic` regex branches in `bench/profile.py:17-18` and `bench/runtime.py:12` (updating `bench/profile.test.py` if pinned).
3. Remove the temporary `@moq/obs` moved-package entry in `sh/api-diff/run.sh:507-520` (`origin/release` no longer carries `js/obs/package.json`).
4. Run `just check` and `just api-diff --deny` to verify smoke, bench Python tests, and API diff stay green.

Public API: none. Wire: none.

## Related

- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - owns the post-0.22 and `0.23`-gated temporary shims
