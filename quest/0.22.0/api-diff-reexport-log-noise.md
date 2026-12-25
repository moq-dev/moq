# [XS] Stop api-diff from printing cargo-semver-checks failure logs on verified re-exports

## Goal

When `sh/api-diff/run.sh` verifies through `sh/api-diff/reexports.py` that a crate's relocated public items are still re-exported cleanly (`result == re-exported`, exit 0 under `--deny`), `target/api-diff/report.md` no longer prints the superseded `cargo semver-checks` `"Summary semver requires new major version: 1 major ... failed"` failure block under `## Changes`.

Non-goals: suppressing real `break` logs when `reexports.py` cannot verify a relocated item; changing Rust rustdoc batching or caching (tracked in `dev-velocity/api-diff-rust-batching`).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` agent-DX audit): ✅ fix `sh/api-diff/run.sh`'s misleading exit-0 `"1 major"` output on verified `re-exported` crates so agents running `just api-diff` do not loop trying to fix a non-existent semver break (rejected: leaving the noisy raw failure log under `## Changes`).

Root cause verified on `origin/main` in `sh/api-diff/run.sh:384-418`:

- In the `for i in "${relocated[@]}"` loop (`sh/api-diff/run.sh:384-418`), `logs` is unconditionally initialized to `("$out/rust/$name.log")` (`sh/api-diff/run.sh:388`), which holds the raw exit-100 `cargo semver-checks` failure output (`Summary semver requires new major version: ...`) from before `reexports.py` verified the re-export.
- Even when every `source` passes and `result` stays `re-exported`, line 417 passes `"$(semver_body "${logs[@]}")"` into `rust_row`, printing the scary `"1 major ... failed"` log under `## Changes` while `just api-diff --deny` exits 0.

Steps:

1. In `sh/api-diff/run.sh:384-418`, pass `"$(semver_body "${logs[@]}")"` to `rust_row` only when `result == "break"`; when `result == "re-exported"`, pass an empty body (or a concise one-line note naming the verified re-export source crate(s) without raw `cargo semver-checks` failure text).
2. Add an offline regression test in `sh/api-diff/run.test.py` where a published crate moves a public item to a workspace dependency and re-exports it at its original path, asserting:
   - `sh/api-diff/run.sh --deny rust` exits 0 with `| <crate> | 0.1.0 | re-exported |` in the summary table.
   - The report contains no `Summary semver requires new major version` / `checks failed` block.
   - A genuine incompatible break in the re-exported item still sets `| break |`, prints the failure details, and exits 1 under `--deny`.
3. Verify with `python3 sh/api-diff/run.test.py` and `just ci`.

Public API: none. Wire: none.

## Related

- [Run diff-scoped api-diff in just ci and in parallel with Check on main](/quest/0.22.0/ci-local-api-diff.md) - runs `sh/api-diff/run.sh` locally in `just ci`
