# [S] Shard slow cache_oracle and kixel-net fuzz tests

## Goal

Partition `moq-net`'s `cache_oracle::found_bugs_stay_fixed` (108 sequential cases × 2 subprocess spawns, run twice on `moq-net` changes since `#14816`) and `kixel-net`'s `fuzz::tests::tunnels` (500 sequential 300-byte inputs) into parallel `#[test]` shards so every test finishes well below nextest's 30 s slow / 60 s kill limit (`.config/nextest.toml:15`) on loaded shared hosts while preserving full 108-case + `RECOVERY` coverage and 500-input fuzz coverage.

Non-goals: raising `.config/nextest.toml`'s `slow-timeout`, dropping any corpus vector or `RECOVERY` branch assertion, or reducing `kixel_tunnels` fuzz input coverage.

## Plan

### Evidence

- `rs/moq-net/tests/integration/cache_oracle/mod.rs:209-246` runs all 108 JSON scripts in `vectors/cache-oracle/cases/` sequentially inside one `#[test] fn found_bugs_stay_fixed()`, spawning two fresh subprocesses per script via `Replay::run`. Since `#14816` (`78f97a587d`), `sh/rs/select.sh:436-439` runs it a second time under `KIO_SIM_SEED=1759502628 KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random`, causing `just check` to hit nextest's 60 s kill limit on busy shared hosts.
- Exact-name test filters referencing `cache_oracle::found_bugs_stay_fixed` live in:
  - `sh/rs/select.sh:436-439`
  - `sh/rs/select.test.py:108, 551-552`
  - `test/cache-oracle.sh:25-28`
- `rs/kixel-net/src/fuzz/tests.rs:61-64` runs `fn tunnels() { run("kixel_tunnels", 500, 300); }` serially in a single `#[test]`, making it the other slow single-test bottleneck under host load.

### Steps

1. **Shard `cache_oracle::found_bugs_stay_fixed` (`rs/moq-net/tests/integration/cache_oracle/mod.rs:209-246`)**:
   - Split the sorted `vectors/cache-oracle/cases/` corpus into 4–8 deterministic `#[test]` shards under a shared module prefix (for example `cache_oracle::found_bugs_stay_fixed::shard_0..N`) so nextest runs them in parallel.
   - Preserve `KNOWN` accounting (rejecting any stale `KNOWN` entry that matches no corpus file across the whole directory) and keep `RECOVERY` coverage verification (`mod.rs:245`, `coverage.verify()`) intact (do not drop `coverage.verify()`). If `RECOVERY` sites span cases across shards, assert the deterministic set of `RECOVERY` sites owned by each shard (or ensure a compact shard/inventory check verifies all 10 `RECOVERY` sites together) so every branch remains enforced.
2. **Update every test filter together**:
   - Update `sh/rs/select.sh:436-439`, `sh/rs/select.test.py:108, 551-552`, and `test/cache-oracle.sh:25-28` together to select the sharded module prefix (for example `test(/^cache_oracle::found_bugs_stay_fixed::/)`), confirming no other script filters on the old exact name.
3. **Shard `kixel-net` `fuzz::tests::tunnels` (`rs/kixel-net/src/fuzz/tests.rs:61-64`)**:
   - Check briefly whether avoidable per-input overhead explains its runtime; fix any obvious hot spot, and partition the 500 random seeds across 2–4 deterministic seed-range `#[test]` functions (covering committed regressions and static seeds once) so total coverage stays identical while per-test wall time drops well under 30 s.
4. **Do NOT raise `.config/nextest.toml` `slow-timeout`.**

### Verification

- Run `just rs fast moq-net 'test(cache_oracle)'` and `just rs fast kixel-net 'test(fuzz::tests)'`, confirming every shard runs in parallel well below nextest's 30 s slow threshold and all 108 cases + `RECOVERY` sites + 500 `kixel_tunnels` inputs execute.
- Run `python3 sh/rs/select.test.py` (or `just gh test`) and verify `test/cache-oracle.sh` selects every `found_bugs_stay_fixed` shard.
- Run `just ci`.

Public API: none. Wire: none.

## Closes

- [#14745](https://github.com/moq-dev/moq/issues/14745)

## Related

- [Fix Nightly cache_oracle warm-relay breaches on main](/quest/0/nightly-cache-oracle-warm-relay.md) - adds regression corpus vectors to `vectors/cache-oracle/cases/`
