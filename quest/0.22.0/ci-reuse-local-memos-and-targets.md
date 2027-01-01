# [M] Reuse local check-to-ci memos, scope snapshot() per module, and preserve queue CMake trees

## Goal

Stop compiling, linting, and testing unchanged code repeatedly across local `just check` (990 runs, 143.4h CPU/week), local `just ci` (1,944 runs, 237.3h CPU/week), and the self-hosted `main` merge queue (651 runs, 38.8h wall on 64-core ARM64) without weakening any check, trust boundary, or local disk-usage bound:

1. **Share `CI_STRICT`-invariant memos between `just check` and `just ci`:** Stop baking `CI_STRICT` into `memo_key()` (`sh/dispatch.sh:407-419`) for phases that never branch on `CI_STRICT` (`rs_lint_targets`, `rs_snippets`, `rs_doc`, `rs_cross`, `rs_send_depth`, `rs_minimal`, and `test rs` whenever none of the 5 `CI_STRICT`-reading crates - `moq-uring`, `moq-relay`, `moq-srt`, `moq-tokio`, `moq-mux` - are selected).
2. **Scope `snapshot()` to each memoized module's own inputs:** Currently `sh/dispatch.sh:383-398` hashes the entire working tree (minus `quest/`), so editing a Markdown doc, JS file, or workflow invalidates every Rust `memo` phase (`check rs`, `test rs`, `rs_doc`, `rs_cross`, `rs_send_depth`, `rs_minimal`). Hash each memoized module's actual input set separately (`scope[rs]` for `rs`/`rs_doc`/`rs_lint_targets`/`rs_minimal`, `scope[rs]` + `flake.{nix,lock}` for `rs_cross`/`rs_send_depth`, and `scope[rs]` + `scope[rs_snippets]` for `rs_snippets`) so unrelated edits keep warm memos valid while never letting a stale `rs_snippets` memo mask a broken doc fence.
3. **Preserve CMake build trees on the self-hosted merge-queue runner:** Keep `c/moq/build` and `cpp/moq/build` across runs on the single persistent queue checkout in `.github/workflows/queue-build.yml:87` keyed by a Nix toolchain store-path stamp (automatically wiping them whenever any compiler/tool Nix store path changes), eliminating ~500 CPU-s of cold C/C++ rebuilds on every FFI queue run.

Non-goals: weakening any gate check; enabling `quest test` task-cache skipping on `queue-build.yml` (the merge queue must continue checking every selected module uncached so no ejected batch can poison a runner-local cache); reverting `#14923`'s disposable local `target/send-depth` and `target/check-*` directories (which reclaimed 26.7 GiB + 19.2 GiB across agent worktrees); changing Cargo `RUSTFLAGS` that would re-key `mbx`.

## Plan

Prioritized 2027-01-01 (dev-cycle CPU audit, CPU-hours first): local `just check` + `just ci` burn 380.7 CPU-hours/week across 2,934 runs for 745 merged PRs (~4.0 full local runs per PR), and every FFI merge-queue run recompiles `c/moq` and `cpp/moq` from scratch because `queue-build.yml` wipes their CMake build directories on every run. Respecting `#14923`'s disposable local target directories and `sh/dispatch.sh`'s uncached-queue invariant keeps disk usage bounded and trust boundaries intact while recovering substantial local and queue CPU.

### Steps

1. **Per-module `snapshot()` and `CI_STRICT`-aware `memo_key()` (`sh/dispatch.sh`):**
   - Replace the single whole-tree `snapshot()` with a helper `snapshot_for <module>` that hashes only the files reachable by that module:
     - `rs`, `rs_doc`, `rs_lint_targets`, `rs_minimal`: paths matching `scope[rs]` (which `sh/rs/select.test.py` already guarantees covers every external file in `sh/rs/reads.sh`).
     - `rs_cross`, `rs_send_depth`: paths matching `scope[rs]` plus `flake.nix` and `flake.lock`.
     - `rs_snippets`: paths matching `scope[rs]` plus `scope[rs_snippets]` (`README.md`, `doc/**/*.md`, `rs/*/README.md`, `doc/lib/snippets/`, etc.).
   - Cache identical snapshot groups within one dispatch run (so `rs`, `rs_doc`, `rs_lint_targets`, `rs_minimal` compute the `scope[rs]` tree hash once).
   - Strip `CI_STRICT` from `memo_key()` for phases that never read `CI_STRICT` (`rs_lint_targets`, `rs_snippets`, `rs_doc`, `rs_cross`, `rs_send_depth`, `rs_minimal`).
   - For `test rs`: strip `CI_STRICT` from `memo_key()` when either `CI_STRICT` is already set OR the selected Rust crates include none of the `CI_STRICT`-reading crates (`moq-uring`, `moq-relay`, `moq-srt`, `moq-tokio`, `moq-mux`). Add a mechanical test grepping `rs/` for `CI_STRICT` so any new crate reading `CI_STRICT` fails tests until added to that list.
2. **Preserve queue CMake build trees (`.github/workflows/queue-build.yml`, `sh/c/check.sh`, `sh/cpp/check.sh`):**
   - Add `-e /c/moq/build -e /cpp/moq/build` to `queue-build.yml`'s `git clean -ffdx` step.
   - Inside `sh/c/check.sh` and `sh/cpp/check.sh`, stamp `c/moq/build/.nix-toolchain` / `cpp/moq/build/.nix-toolchain` with the resolved `cc`/`c++`/`cmake`/`ninja`/`uniffi-bindgen-cpp` Nix store paths (and `PKG_CONFIG_PATH`), deleting and recreating the build directory automatically whenever the stamp mismatches or is missing.
3. **Tests & verification:**
   - Add tests in `sh/dispatch-query.test.py` (or `sh/dispatch-memo.test.py`) verifying:
     - `just check` -> `just ci` reuses `test rs` and `rs_lint_targets` memos for non-`CI_STRICT` crates, and still reruns `test rs` when any `CI_STRICT`-reading crate (`moq-uring`, `moq-relay`, `moq-srt`, `moq-tokio`, `moq-mux`) is selected.
     - Mechanical `git grep CI_STRICT rs/` invariant holds against the registered crate list.
     - Editing a `doc/*.md` file (outside `sh/rs/reads.sh`) or `js/` file does NOT invalidate `check rs` / `test rs` / `rs_doc` / `rs_cross` memos, while editing a `doc/*.md` Rust snippet DOES invalidate `rs_snippets`'s memo and editing a `sh/rs/reads.sh` file DOES invalidate `rs`'s memo.
     - Changing `cc` / `cmake` path invalidates the CMake toolchain stamp.
   - Run `just gh check`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Scope check gh to diff-affected invariants, batch select.test.py, and cache sh/xtask](/quest/0.22.0/ci-scope-gh-check-and-xtask.md) - complementary `just ci` overhead reduction
- [Scope just rattle-rust to changed crates, fix Rattle mbx cache misses, and stamp rust-miri](/quest/0.22.0/ci-rattle-scope-and-mbx-cache.md) - Rattle `mbx` cache fixes
- [moq-dev/moq#14922](https://github.com/moq-dev/moq/pull/14922) - earlier queue cache preservation work
- [moq-dev/moq#14923](https://github.com/moq-dev/moq/pull/14923) - made local `target/send-depth` and `target/check-*` disposable to bound worktree disk usage
- [moq-dev/moq#14943](https://github.com/moq-dev/moq/pull/14943) - earlier dispatch lock and task cache narrowing
