# [S] Pair instruction counts and kuic timing bases across swole bumps

## Goal

`sh/rs/instructions.sh compare <base>`, `sh/rs/instructions.sh inspect <benchmark> <base>`, and `bench/kuic.py:timing()` succeed when `<base>` pins a `swole` version whose harness protocol differs from this tree's, by mapping the base through `bench/swole_base.py commit` while keeping `sides.base` and `sides.counted` as the reported commit names in `bench/kuic.py`.

Non-goal: changing `swole` itself.

## Plan

Imported 2026-12-22 from [#13147](https://github.com/moq-dev/moq/issues/13147).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13147](https://github.com/moq-dev/moq/issues/13147)): ✅ map the base through `bench/swole_base.py commit` in both `sh/rs/instructions.sh` (`compare` and `inspect`) and `bench/kuic.py:timing()`, leaving `sides.base` and `sides.counted` as the reported names (rejected: closing [#13147](https://github.com/moq-dev/moq/issues/13147)).

Verified locations on `origin/main`:

- `sh/rs/instructions.sh:140-159`: `compare` takes `base=${1:-}` (line 142) and `inspect` takes `base=${2:-}` (line 148), resolves legacy features via `bench/legacy_fuzz.py "$base" "$features_arg"` (line 153), and passes `"$@"` directly to `swole inspect` (line 156) or `swole sim` (line 158).
- `bench/kuic.py:660-671`: `timing(sides, env, scratch)` calls `nix run <ROOT>#swole -- bench sides.counted` directly (line 666) with `legacy_fuzz.features(sides.counted, f"{PACKAGE}/_fuzz")` (line 668), bypassing `bench/swole.sh`. `markdown()` (lines 782-795) and `count()` (lines 239-267) report `sides.base` and `sides.counted`.
- `bench/legacy_fuzz.py:18-34`: inspects `git show <base>:rs/<package>/Cargo.toml` for the pre-rename `fuzz` feature. Because `bench/swole_base.py commit` rewrites only the root `Cargo.toml` and `Cargo.lock` for `swole`, per-package manifests stay identical on the original base and the pairing commit; keep `legacy_fuzz.py` manifest lookup compatible with both.

Implementation steps:

1. In `sh/rs/instructions.sh`, when `command` is `compare` (`$1`) or `inspect` (optional `$2`), pass `$base` through `python3 "$(dirname "${BASH_SOURCE[0]}")/../../bench/swole_base.py" commit "$base"` and substitute the returned pairing commit in the argument list passed to `swole sim` / `swole inspect`. When `swole_base.py commit` returns the original commit unchanged (same `swole` pin), pass it through without extra work or noise. Preserve `bench/legacy_fuzz.py` manifest compatibility.
2. In `bench/kuic.py:timing()` (lines 660-671), resolve the pairing commit for `sides.counted` via `bench/swole_base.py commit` (or importing `swole_base.commit`) for the `swole bench` invocation only, leaving `sides.base` and `sides.counted` unmodified so `markdown()` and any report output still name the original commits.
3. Add offline tests (in `bench/kuic.test.py` and/or a script test) covering cross-bump base substitution, same-pin pass-through, and unchanged `sides.base` / `sides.counted` reporting.

Verification:

- Run `sh/rs/instructions.sh compare 5cbbd4d66f --benchmarks <file>` against a pre-bump base and confirm it counts cleanly.
- Run one `sh/rs/instructions.sh inspect <benchmark> 5cbbd4d66f` invocation and confirm it completes cleanly.
- Run one `bench/kuic.py` timing row against a pre-bump base and verify the output still reports the original base/counted commit names.
- Verify a same-pin base stays unchanged in both `sh/rs/instructions.sh` and `bench/kuic.py:timing()`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13142](https://github.com/moq-dev/moq/pull/13142) merges to `main`, landing `bench/swole_base.py` (check with `gh pr view 13142 -R moq-dev/moq --json state`)

## Closes

- [#13147](https://github.com/moq-dev/moq/issues/13147)

## Related

- [moq-dev/moq#12523](https://github.com/moq-dev/moq/pull/12523) - also edits `bench/kuic.py` (landing report and control build inputs); coordinate to avoid merge conflicts
