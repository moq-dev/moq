# [S] Isolate wire-compat in its own Interop job

## Goal

`wire-compat` runs in its own hosted job in `.github/workflows/interop.yml` with `contents: read` and no shared build cache, and its results still appear in the single Interop report.

## Plan

`test/interop/compat.sh` installs unlocked npm packages (`bun install`, line 81) and builds unlocked crates (`cargo build`, line 134, for `compat-container` against the released `hang`). Today it runs inside the `interop` job, which grants `id-token: write` and uses `.github/actions/rust-cache` (writing on push or schedule on `main`), exposing the shared build cache to supply-chain poisoning and blocking the rest of `interop.yml` from moving to self-hosted `public-async` runners.

1. **Split `wire-compat` into its own job** (`.github/workflows/interop.yml`):
   - Move the `Released wire compatibility` step (`just test wire-compat`) out of `interop` into a new `wire-compat` job on `ubuntu-latest` with `permissions: { contents: read }`, no `id-token: write`, and no `.github/actions/rust-cache`.
   - Avoid a cold build of this checkout in `wire-compat`: have the `interop` job upload its built `moq`, `moq-relay`, and `interop-boundary` binaries as a short-lived artifact even when a later suite fails (`if: ${{ !cancelled() }}`), and allow `test/interop/compat.sh` to accept prebuilt paths via env vars (skipping its `cargo build --locked -p moq-cli -p moq-relay -p moq-interop ...` step when present, and falling back to building them when the artifact is missing), leaving only the small `compat-container` crate to build cold.
   - Because `wire-compat` depends on `interop` (`needs: interop`) for those binaries, gate it with `if: ${{ !cancelled() && github.ref == 'refs/heads/main' }}` so a failing suite in `interop` never skips `wire-compat`.
   - Upload `wire-compat`'s `results.jsonl` artifact (and failure logs on failure) independently from `interop`.
2. **Keep one combined Interop report** (`test/interop/report.py`, `.github/workflows/interop.yml`):
   - Extend `test/interop/report.py` (and `test/interop/report.test.py`) to accept multiple `results.jsonl` inputs (or merge them before rendering) so one report covers both jobs' case records and step outcomes, including `Released wire compatibility`.
   - Build the combined report after both `interop` and `wire-compat` complete (`needs: [interop, wire-compat]`, `if: ${{ !cancelled() }}`), preserving the `interop-report` artifact on every run and publishing to GitHub Pages only on scheduled `main` runs.
3. **Verify**: run `just check` (including `actionlint`, `zizmor`, `shellcheck`, and `python3 test/interop/report.test.py`) and verify `compat.sh` with prebuilt binaries.

## Closes

- [#13594](https://github.com/moq-dev/moq/issues/13594)

## Related

- [Verify the first public-async runs of the moved x86 Linux CI jobs](/quest/0.22.0/ci-public-async-runners.md) - moving the rest of `interop.yml` onto `public-async` waits on isolating `wire-compat`
- [Test browser publish stream credit in stream-credit](/quest/0.22.0/stream-credit-browser-publish.md) - also runs in the nightly Interop workflow
