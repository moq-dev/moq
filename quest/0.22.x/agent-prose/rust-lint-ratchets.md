# [M] Enforce Rust library tokio, size_of, lint-mirror, Version, and Verus checks

## Goal

Convert the enforceable Rust rules in `AGENTS.md`, `rs/AGENTS.md`, and `rs/moq-net/AGENTS.md` into automated checks in `just rs lint`, `just check`, and `just ci`: shrinking allowlist ratchets for non-test library `tokio::select!` and `tokio::sync`, balanced-delimiter Python checks for `pin!(` inside `kio::wait(` and hardcoded struct byte budgets (`size_of::<T>()`), `deny` for `allow_attributes` and `allow_attributes_without_reason`, `sh/rs/arch.py` enforcement of workspace clippy-lint mirroring, Verus manifest coverage, and non-test external `moq_net::Version` branching, plus a `moq-net` driver-drop contract test.

Non-goals: removing existing allowlisted `tokio::select!` / `tokio::sync` sites in this PR (only ratcheting them so new library code cannot add more); changing public `moq_net::Version` or `moq_net::track::Info` APIs (`phase = "additive"`); adding a TLA+ sync-commit freshness check in `sh/coverage-tables.py` (since `verify-resume` and `verify-failover` are retiring into `klaw`); or banning `moq_net::track::Info::default()` in `rs/moq-mux` (where non-media JSON/SI tracks legitimately use it with `.with_timescale(...)`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` text-debt audit): ✅ encode high-signal Rust and JS prose rules as shrinking allowlist ratchets and static checks in `just check`/`just ci`, and skip a `sh/coverage-tables.py` TLA+ sync-commit check because `verify-resume` ([moq-dev/moq#13987](https://github.com/moq-dev/moq/pull/13987)) and `verify-failover` ([moq-net-failover-chain](/quest/0.24/formal-invariants/moq-net-failover-chain.md)) are already retiring into `klaw` (rejected: Rust-only checks; adding a TLA+ sync-commit check; prose-only cleanup).

Steps:

1. **Add `tokio::select!` and `tokio::sync` library ratchets** (following `sh/rs/interval.py` from [moq-dev/moq#13965](https://github.com/moq-dev/moq/pull/13965) and reusing `sh/rs/spawn.py`'s `library_files` and `ratchet` helpers):
   - Add `sh/rs/tokio_select.py` + `sh/rs/tokio_select.allow` and `sh/rs/tokio_sync.py` + `sh/rs/tokio_sync.allow` (or one shared module), counting non-test library `tokio::select!` / `select! {` and `tokio::sync::` occurrences per file with mandatory non-empty reasons and `--write` support.
   - Wire both into `rs/xtask/src/jobs.rs` (`for check in [...]`), add focused unit tests (`sh/rs/tokio_select.test.py`, `sh/rs/tokio_sync.test.py`), and register them in `sh/gh/test.txt` and `quest.toml`.
2. **Add balanced-delimiter `pin!(`-in-`kio::wait(` and hardcoded `size_of` checks in `sh/rs/arch.py` (or a dedicated `sh/rs/` Python check reusing `spawn.py`'s `code()` stripper)** (with unit tests in `sh/rs/arch.test.py`):
   - Scan balanced `kio::wait(...)` call spans across lines in `rs/**/*.rs` and fail if `pin!(` appears inside a `kio::wait(...)` body (a single-line `git grep` in `sh/text.sh` cannot catch multiline closures).
   - Scan balanced `size_of::<...>()` calls (handling nested generics like `size_of::<Foo<Bar>>()`) across `rs/**/*.rs` and fail on hardcoded nonzero byte budgets in both comparison form (`size_of::<T>() == N`, `< N`, `<= N` with `N >= 1`) and macro assertion form (`assert_eq!(size_of::<T>(), N)` or `assert_eq!(N, size_of::<T>())`), while permitting structural zero-overhead checks (`== 0`, `assert_eq!(size_of::<T>(), 0)`, `size_of::<A>() == size_of::<B>()`) and an explicit inline exemption marker (`// size-of-abi: <reason>`) for the two existing non-struct-budget checks (`rs/kuic-sock/src/udp/fuzz.rs:287` `libc::cmsghdr == 16` and `rs/kuic/src/bloom_token_log.rs:308`).
3. **Promote `#[expect]` lints to `deny` and prevent workspace-lint drift**:
   - Change `allow_attributes` and `allow_attributes_without_reason` from `"warn"` to `"deny"` in root `Cargo.toml` and in the five crates that declare custom `[lints]` sections (`rs/kio/Cargo.toml`, `rs/kixel-net/Cargo.toml`, `rs/kongest/Cargo.toml`, `rs/kuic/Cargo.toml`, `rs/moq-net/Cargo.toml`). Zero non-UI `#[allow(` hits exist today (`rs/kio/macros/tests/ui/` trybuild fixtures are standalone test crates).
   - Extend `sh/rs/arch.py` (with tests in `sh/rs/arch.test.py`):
     - Require every workspace member (except `workspace-hack`) to either set `[lints] workspace = true` or declare every key in `[workspace.lints.clippy]` at the same or stricter level, so custom `unexpected_cfgs` crates can never silently drop a workspace clippy deny.
     - Extend `verus_sync()` beyond `kio` and `moq-net` to validate `rs/kongest/verify/Cargo.toml` and `rs/moq-relay/verify/Cargo.toml` (`vstd` version matches the other Verus manifests and `lib.path` exists), and fail if any crate whose `src/` contains `verus_spec`, `verus!`, or `proof!` lacks a `just rs verify` entry.
     - Forbid external `moq_net::Version` branching (`.is_lite()`, `version.as_str() ==`, `version.to_string() ==`) in non-test production code (`src/` excluding `#[cfg(test)]`, `test.rs`, `tests.rs`, `test/`, `tests/`) outside `rs/moq-net/` and `rs/moq-net-tests/`, with a narrow two-file allowlist for the two existing relay handshake ALPN filters (`rs/moq-relay/src/websocket.rs:249` and `rs/moq-relay/src/cluster/beside.rs:59`) so integration tests that build protocol-specific fixtures (`refusals.rs`, `stalled_reader.rs`, `max_age.rs`) remain unaffected and zero public API changes are needed.
4. **Pin `Driver` drop semantics and delete superseded prose**:
   - Add a deterministic unit test in `rs/moq-net` proving that dropping `Session` while `Driver` is alive terminates `Driver` promptly (encoding `rs/moq-net/AGENTS.md:14`).
   - Delete the now-enforced clauses from `rs/AGENTS.md` (L21 `select!`/`tokio::sync`/`pin!`, L25 `size_of`) and `rs/moq-net/AGENTS.md` (L14) if still present.
5. Verify with `python3 sh/rs/arch.test.py`, `python3 sh/quest-tasks.test.py`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Trim root and nested AGENTS.md, REVIEW.md, RELEASE.md, and CONTRIBUTING.md](/quest/0.22.x/agent-prose/trim-instructions.md) - parallel prose cleanup
- [Enforce JS polling-interval and external version-branching Biome GritQL rules](/quest/0.22.x/agent-prose/js-lint-ratchets.md) - JS counterpart checks
