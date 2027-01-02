# [S] Consolidate rattle/moq_host test binaries and speed up rattle/lite08_cases tests

## Goal

Cut `just rattle-rust` debug compile+test wall and CPU time to <=90s on a leaf edit (down from 2m24s debug compile on `rattle/moq_host` alone + 33.5s test runtime in `rattle/lite08_cases`) by collapsing `rattle/moq_host/tests/`'s 21 separate integration test binaries into one integration test crate and profiling/fixing the slowest test cases in `rattle/lite08_cases/tests/`.

Non-goals: weakening any Rattle parity, protocol, or failover assertion; moving `rattle-rust --release` async (tracked in [ci-10m-main-queue-tiering.md](/quest/0.22.0/ci-10m-main-queue-tiering.md)); fixing `rattle/build.rs` `mbx` path mapping (already open in `#15301` / [rattle-shared-build-mbx-cache.md](/quest/0.23/rattle-shared-build-mbx-cache.md)).

## Plan

Decided 2027-01-02 (maintainer, `/quest-plan` for `kixel-ai/quest#3220` 10-minute merge ceiling): ✅ attack the root compile/link and test-runtime bottlenecks inside `rattle/moq_host` and `rattle/lite08_cases` directly alongside moving `--release` async.

### Measured baseline (post-#15291, Queue job `165021558457`, 2027-01-02)

- `debug moq_host`: **2m24s compile** (`Starting 289 tests across 21 binaries`) + **1.75s run**. `rattle/moq_host/tests/` currently has 21 top-level `.rs` files (`asks.rs`, `behind.rs`, `cast.rs`, `crossing.rs`, `ext.rs`, `failover.rs`, `governor.rs`, `hostile.rs`, `interop.rs`, `late.rs`, `list.rs`, `lists.rs`, `local.rs`, `locks.rs`, `pairs.rs`, `reach.rs`, `relay.rs`, `rings.rs`, `times.rs`, `track.rs`, `vectors.rs`), so Cargo compiles and links 21 separate binaries against the monolithic generated `rattle-moq-host` crate (peaking ~4.5 GiB RSS per rustc).
- `debug lite08_cases` + `release lite08_cases`: **1m15s debug compile**, **1m14s release compile**, and **33.48s test runtime** across 67 tests (vs 0.4–1.8s for `moq_host`, `parity`, `live_cases`, `cache_cases`, `lite07_cases`).
- Other harnesses (`route_cases` 60s debug, `ietf_cases` 49s debug, `lite07_cases` 44s debug, `bridge_cases` 30s debug) should also be audited for multi-binary `tests/*.rs` fan-out.

### Implementation steps

1. **Collapse `rattle/moq_host/tests/*.rs` into one integration test crate**:
   - Move the 21 `rattle/moq_host/tests/*.rs` files into a single integration test target (`rattle/moq_host/tests/it/main.rs` declaring `mod asks; mod behind; ...` alongside existing `far/` and `net/` helper modules), keeping every test function and assertion intact so `cargo nextest` runs the exact same 289 tests from 1 binary instead of 21.
   - Check the other 8 harnesses under `rattle/*_cases/tests/` (`ietf_cases`, `lite07_cases`, `lite08_cases`, `bridge_cases`, `route_cases`, `cache_cases`, `live_cases`, `parity`) and apply the same single-binary consolidation wherever a harness links >=4 separate integration binaries.
2. **Profile and speed up `rattle/lite08_cases` tests (33.5s)**:
   - Run `cargo nextest run --manifest-path rattle/lite08_cases/Cargo.toml` (debug and release) and rank the slowest individual tests across `flows.rs`, `model.rs`, `translated.rs`, and `violations.rs`.
   - Fix root causes (e.g., redundant heavy setup, excessive unoptimized loop counts, or quadratic assertions in test helpers) without dropping coverage or weakening invariants.
3. **Re-check `sh/rattle-rust.sh` concurrency (`slots`)**:
   - Measure peak RSS and wall time of `rattle/moq_host` after single-binary consolidation; if peak RSS drops enough and `slots=2` leaves cores idle on 64-core queue runners / multi-core dev hosts, tune `slots` based on measured memory/CPU limits (citing measurements).
4. **Verify**:
   - Report paired before/after compile time, test time, peak RSS, and test count (`289` in `moq_host`, `67` in `lite08_cases`) for `just rattle-rust`.
   - Confirm `sh/quest-tasks.test.py` (`fixture!` scanning after `#15288`'s `.rglob("*.rs")`), `just rattle`, `just rattle-rust`, and `just ci` pass.

Public API: none. Wire: none.

## Related

- [Cap main merges at 10 minutes by moving heavy strict checks async](/quest/0.22.0/ci-10m-main-queue-tiering.md) - moves `rattle-rust --release` and `live_cases` bench async
- [Cache Rattle harnesses' shared build logic across checkouts in mbx](/quest/0.23/rattle-shared-build-mbx-cache.md) - open PR #15301 fixing `rattle/build.rs` `mbx` caching
- [kixel-ai/quest#3220](https://github.com/kixel-ai/quest/pull/3220) - 10-minute merge ceiling and worth-it compute vision update
