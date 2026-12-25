# [S] Enforce an allowlisted lint for library polling timers (interval)

## Goal

Add a fast static lint (`sh/rs/interval.py` + `sh/rs/interval.allow`, mirroring `sh/rs/spawn.py` and wired into `just rs lint`) that holds every non-test library `interval(...)` / `interval_at(...)` call (`kio::clock` and `tokio::time`) to a reviewed per-file count and reason, failing when an unreviewed `interval` / `interval_at` call is added or when a removed one leaves a stale entry in `sh/rs/interval.allow`.

Non-goals: banning `interval()` in binaries (`src/bin/`, `src/main.rs`), examples, benchmarks, or test code (`#[cfg(test)]`, `test.rs`, `tests.rs`, `test/`, `tests/`); statically detecting `sleep(...)` / `sleep_until(...)`-in-loop polling (such as `rs/moq-relay/src/cache.rs:329,335` or `rs/moq-hls/src/import.rs:1027`), which stays a code-review check because legitimate one-shot and retry sleeps are common; adding a generic `BoundedMap`/`BoundedSet` container in `kio`; or removing the already-reviewed production intervals in this PR.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` agent-DX audit): ✅ add an allowlisted non-test polling-timer lint matching `sh/rs/spawn.py` (`AGENTS.md` requires learning of state changes through MoQ and asking before adding a polling/timer loop), and drop a generic `BoundedMap`/`BoundedSet` helper in `kio` because recent cap fixes use heterogeneous eviction/budget policies (rejected: adding generic bounded maps in `kio`; leaving the polling-timer rule as prose only).

Verified baseline on `origin/main` (only 4 non-test library files across `rs/` call `kio::clock::interval*` or `tokio::time::interval*`):

- `rs/moq-audio/src/playout.rs` (2: lines 459, 628; periodic playout report folding).
- `rs/moq-relay/src/cluster.rs` (1: line 3502; `CONNECT_API_POLL_INTERVAL` connect-API poll loop).
- `rs/moq-stats/src/produce.rs` (1: line 374; periodic stats snapshot producer).
- `rs/qmux/src/transport/websocket.rs` (1: line 168; WebSocket ping keepalive timer).

Steps:

1. Add `sh/rs/interval.py` and `sh/rs/interval.allow` following `sh/rs/spawn.py` and `sh/rs/spawn.allow`:
   - Reuse `sh/rs/spawn.py`'s `code`, `strip_inline_tests`, `TEST_MOD_FILE`, `TEST_DIRS`, and `read_allow` helpers (just as `sh/rs/c_char.py:11` imports from `spawn`) so library-vs-test filtering stays identical across both lints.
   - Match non-test library calls to `kio::clock::interval`, `kio::clock::interval_at`, `tokio::time::interval`, `tokio::time::interval_at`, `clock::interval*`, `time::interval*`, and unqualified `interval(` / `interval_at(` in files importing them from `kio::clock` or `tokio::time` (not method calls like `.interval()`).
   - Support `--root` and `--write`, and enforce exact counts and non-empty reasons in `sh/rs/interval.allow` (ratcheting down automatically when a polling loop is deleted, such as `moq-relay`'s connect-API poll).
2. Wire `"interval"` into `rs/xtask/src/jobs.rs:101` (`for check in ["hakari", "crypto", "arch", "spawn", "interval"]`) so `just rs lint` and `just ci` run it automatically.
3. Add focused pure unit tests in `sh/rs/interval.test.py` (mirroring `sh/rs/spawn.test.py`: strings/comments/method calls `.interval()` ignored, `#[cfg(test)]`/`test.rs`/`tests/`/`bin/`/`main.rs` ignored, new `interval` fails, removed `interval` must lower allowlist count, missing reason fails), and register `sh/rs/interval.test.py` in `quest.toml` (`[tests.tooling-interval]`) and `sh/gh/test.txt`.
4. Verify with `python3 sh/rs/interval.py`, `python3 sh/rs/interval.test.py`, `python3 sh/quest-tasks.test.py`, and `just ci`.

Public API: none. Wire: none.
