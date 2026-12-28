# [M] Fix deterministic Weekly suite regressions

## Goal

Fix the deterministic regressions surfaced in `Weekly` (`kio` Miri isolation `mkdir` failure, `test soak` missing `jemalloc heap profiling` startup log on `tokio` and `uring`, `raw-audio-bench` idle encode count mismatch, and live Rust/JS/Go dependency advisories) and isolate weekly fuzz/benchmark runner shutdowns or timeouts cleanly so `Weekly` signals real regressions.

## Plan

From Weekly run `52146400616` (`26768e166e`, 67 failed jobs; duplicate alert `#14637` is already closed):

Fix the four deterministic suite regressions in scope:

1. **`kio` Miri isolation `mkdir` failure** (`rs/kio/src/clock/sim/replay.rs:565-619`):
   `clock::sim::replay::tests::a_failure_without_a_report_shows_a_bounded_tail` (line 599) and its sibling `a_divergence_carries_the_failed_replica_log` (line 565) call `tempfile::tempdir()`, which triggers `mkdir` and fails under Miri's default isolation. Fix cleanly without weakening Miri coverage of `kio`'s unsafe or scheduler code (for example, gate filesystem-only replay-report formatting tests on `#[cfg(not(miri))]` or test the formatting helpers on in-memory inputs), and verify with `just rs miri` (and `just rs miri-seeds` if touched).
2. **`test soak` missing `jemalloc heap profiling` log on `tokio` and `uring`** (`test/soak/run.sh:50-53`, `test/soak/cycles.py:23-24`, `test/lib/growth.py:35`, `test/steady/relay.toml`, `rs/moq-relay/src/relay.rs:833-848`):
   `cycles.py` waits on `growth.Process::wait_ready()` for `READY = "jemalloc heap profiling"`, which `moq_tokio::jemalloc` logs at `info` (`rs/moq-tokio/src/jemalloc.rs:106-108`). Investigate why `moq-relay` started with `--features moq-relay/jemalloc`, `RUST_LOG=warn,moq_tokio::jemalloc=info`, and `test/steady/relay.toml` fails to emit that line on both `tokio` and `uring` (e.g., whether CLI/config log setup overrides `RUST_LOG` or suppresses `moq_tokio::jemalloc`, or whether `SOAK_BIN` lacks the `jemalloc` feature in the workflow). Fix the root cause and verify `just test soak` on both `tokio` and `uring`.
3. **`raw-audio-bench` idle encode count mismatch** (`js/publish/bench/audio-page.ts:120-124`, `js/justfile:217`, `.github/workflows/suite-weekly.yml:414-416`):
   `just js raw-audio-bench` failed with `idle encode count: 86 for 100 inputs (onDemand=false)`. Trace why the non-on-demand encoder only produced 86 frames after pushing 100 inputs and advancing the clock + flushing in `audio-page.ts:110-124` (e.g., flush/drain ordering or encoder accounting regression), fix the root cause without loosening the frame-count assertion, and verify `just js raw-audio-bench`.
4. **Live Rust, JS, and Go audit advisories**:
   First inspect open PR [moq-dev/moq#14603](https://github.com/moq-dev/moq/pull/14603) (cargo dependency bump) to avoid duplicating updates already in flight. Do **not** reopen the seven advisories already ignored with documented reasons in `deny.toml` (`RUSTSEC-2026-0192`, `0370`, `0371`, `0372`, `0374`, `0542`, `0543` only logged `advisory-not-detected` warnings on standalone lockfiles). Resolve the live advisories that actually failed run `52146400616`:
   - `just rs audit`: `RUSTSEC-2026-0724` on `zbus 5.19.0` (pulled via `ashpd 0.13.13` in `rs/moq-video/Cargo.toml:303-315`, held on `zbus 5` for Ubuntu 24.04 Flatpak `xdg-dbus-proxy` 0.1.5 compatibility; upgrade to a patched `zbus 5.x` if available, or confirm Flatpak safety with `portal_handshake_waits_for_each_answer` before any `ashpd`/`zbus 6` bump, or document an ignore in `deny.toml` if unpatched on `zbus 5`). Follow `rs/kuic/README.md` if any new advisory touches Quinn/kuic.
   - `just js audit`: `GHSA-p4f5-76q4-ffq7` (`vite < 6.4.6` in `.`), `GHSA-67xj-gfww-g738` (`postcss-selector-parser < 7.1.8` in `.`), and `GHSA-rfgr-cjwv-66j6` (`semver < 7.8.6` across `.`, `demo/pub`, `infra/apt`, `infra/corpus`, `infra/moq-sh`, `infra/nix`, `infra/rpm`).
   - `just go audit`: `GO-2026-7038` in Go stdlib `encoding/json@go1.27.4` (fixed in `go1.27.5`, reachable via `go/wrapper/json/json.go:280`).
   - Confirm `just py audit` remains green.

Separate runner-shutdown and sizing noise from this fix PR:

- Weekly run `52146400616` also had runner shutdowns and timeouts (such as `Relay session benchmark` job `161246945818` timing out after 55 min at case 348/489 with a 307-byte partial `bench-rust-relay` artifact, and runner/host failures correlated with dotfiles `#1878`).
- Do not fold benchmark sharding or weekly fuzz/runner sizing redesign into this PR. If re-running on a quiet healthy host shows weekly fuzz or benchmark jobs genuinely exceed runner budgets, file a dedicated follow-up issue (for `0.24` runner/CI sizing) and link it in the PR's `## Follow-ups`, keeping `#14636` closed by this quest alone.

Public API: none. Wire: none.

## Closes

- [#14636](https://github.com/moq-dev/moq/issues/14636)

## Related

- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - defines the signal-only weekly suite tier and alert model
