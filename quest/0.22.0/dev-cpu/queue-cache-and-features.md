# [S] Fix self-hosted queue cache waste, workspace feature drift, and duplicate Cargo/binding runs

## Goal

Eliminate the highest-leverage cache misses and duplicate builds in the merge queue and local checks: stop `mbx` from packing/fetching GiBs of unused shared incremental state on self-hosted runners, stop `actions/checkout` from deleting persistent build caches on queue runs, canonicalize workspace test features in `sh/rs/select.sh` so `mbx` hits across different PR selections, and remove redundant Cargo/binding passes (`kuic-many`, `py`, `uniffi-bindgen`, `go`).

Non-goals: changing `moq-ffi` staticlib packaging or `target/ffi-testing` unification (owned by [ffi-and-test-linking](/quest/0.22.0/dev-loops/ffi-and-test-linking.md)); changing `setup-mbx` OIDC on hosted runners (owned by [ci-setup-mbx](/quest/0.22.0/ci-setup-mbx.md)).

## Plan

Baseline (2026-12-10 audit of merge-queue runs `48681438527`, `48690105579`, `48595618025`):

- **Self-hosted `MBX_SHARED_INCREMENTAL` leak** (introduced when `.github/actions/rust-cache/action.yml` gated `MBX_SHARED_INCREMENTAL=false` under `runner.environment != 'self-hosted'`): in `48681438527` (`main`, post-`#11255`), `test rs` fetched 2.5 GiB (42.6s fetch + 12.6s unpacking 7.3 GiB) and uploaded 8.0 GiB of incremental state; `cargo doc` downloaded 7.0 GiB; `rs_cross` packed 1.1 GiB and resumed 0 compilations from it.
- **`actions/checkout` wiping persistent caches** in `.github/workflows/queue-build.yml`: default `clean: true` runs `git clean -ffdx`, deleting 65-119 directories every run (`node_modules/`, `js/*/dist/`, `.fallow/`, `.venv/`, `kt/.gradle/`, `c/moq/build/`, `cpp/moq/build/`, `demo/carla/bridge/target/`), forcing cold `bun install`, cold CMake, cold Gradle, and cold `carla_bridge` builds on every PR.
- **Per-PR workspace feature drift in `sh/rs/select.sh:349-375`**: `select.sh` appends `--features moq-video/capture ... moq-cli/play ... moq-relay/test-support ... moq-net/async` conditional on which crates a PR selected. `cargo-hakari` unifies third-party features, not workspace features, so a 2-crate `moq-transcode` PR (`48595618025`) rebuilt 700 units including `moq-net` (28s), `moq-mux` (19s), `moq-relay` (13s), and `moq-tokio` (12s) with 0 `mbx` hits and 23 not looked up.
- **Duplicate Cargo/binding runs**:
  - `just rs kuic-many` (`rs/justfile:447-448`) invokes `cargo nextest run -p kuic --lib` without the workspace test build's `--features`, recompiling `kuic` (6.7s, 258 MiB cache churn) just to rerun the binary built seconds earlier with `KUIC_TEST_MAX_PATHS=1`.
  - `py/justfile:46-68` runs `uv sync` + `_develop` (`cargo build uniffi-bindgen` + `maturin develop` + `uv pip install`) in both `check` and `test`, executing it twice back-to-back in `sh/dispatch.sh`.
  - `check kt` rebuilds `uniffi-bindgen` in `target/debug` (41s) after `check py` just built it in `target/ffi-testing` (43s).
  - `sh/go/check.sh:74-78` runs `go vet ./...`, then `go build ./...`, then `go test -race ./...` sequentially, redundantly linking CGo.

Implementation steps:

1. **Disable shared incremental unconditionally**: move `echo "MBX_SHARED_INCREMENTAL=false" >> "$GITHUB_ENV"` out of the hosted-only step in `.github/actions/rust-cache/action.yml` so both hosted and self-hosted runners export it before any `mbx`/Cargo call.
2. **Preserve persistent caches across queue checkouts**: in `.github/workflows/queue-build.yml`, set `clean: false` on `actions/checkout` and add an explicit cleanup step (`git clean -ffdx` with `-e` exclusions for `node_modules/`, `js/*/dist/`, `.fallow/`, `.venv/`, `kt/.gradle/`, `c/moq/build/`, `cpp/moq/build/`, `demo/carla/bridge/target/`, and `target/`, while still removing stale untracked source/generated files and respecting `sh/js/install.py`'s fingerprint invalidation). Verify clean behavior when tracked files or lockfiles change.
3. **Canonicalize workspace test feature keys**: ensure `sh/rs/select.sh`'s `test` build activates a stable, canonical feature set for any workspace crate in the compiled dependency graph (so building `-p moq-transcode -p moq-cli` compiles `moq-net`, `moq-mux`, `moq-relay`, `moq-tokio`, `moq-video`, and `moq-audio` with the exact same feature set as a full-workspace test build and hits `mbx` directly). Keep `just rs no-async` / `media-defaults` / `net-fuzz` isolated as before.
4. **Eliminate duplicate passes**:
   - Have `kuic-many` reuse the already-compiled `kuic` test binary (passing matching feature flags / `--no-build` or running the built binary under `nextest` with `KUIC_TEST_MAX_PATHS=1` so Cargo performs 0 recompilations).
   - Avoid running `uv sync` + `_develop` twice when `sh/dispatch.sh` runs `check py` followed immediately by `test py` (e.g., fingerprint/skip `_develop` in `test` when `check` already built the matching editable install, or invoke `pytest` directly from the `test:py` phase after `check:py` succeeded while keeping standalone `just py test` self-contained).
   - Build `uniffi-bindgen` in one shared target directory across `py` and `kt` (keep it out of `target/ffi-testing` so `py` and `kt` share one compiled `uniffi-bindgen` binary).
   - Drop the redundant `go build ./...` in `sh/go/check.sh` while **keeping standalone `go vet ./...`** before `go test -race ./...` (so Go's full analyzer set including `copylocks` stays enforced on both the Go wrapper and staged doc samples, since `go test` only runs a subset of vet analyzers unless `-vet=all` is passed and standalone `go vet` does not pay CGo relink cost). Confirm every non-test package including `docs/` still compiles under `go test -race ./...`.
5. **Verify**: measure before and after `mbx` hit rate, bytes downloaded/uploaded, and wall/CPU seconds on a 2-crate `moq-transcode` edit and a full local `just ci` run; update `sh/rs/select.test.py` and `sh/gh/setup.test.ts`.

Public API: none. Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Single cdylib FFI dev build and consolidated Rust integration test binaries](/quest/0.22.0/dev-loops/ffi-and-test-linking.md) - eliminates the remaining second `moq-ffi` build and `.a` archiving
- [Adopt kixel-ai/quest shared setup-mbx action with OIDC](/quest/0.22.0/ci-setup-mbx.md) - hosted OIDC auth migration for `.github/actions/rust-cache`
