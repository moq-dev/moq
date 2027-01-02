# [M] Remove interop reload retries, test sleep polls, and JS load-average throttling

## Goal

Eliminate verified non-DoS test and harness workarounds: wire cross-matrix publisher readiness signaling across `test/interop/` (Rust CLI, Go, Python, JS, moxygen) so `test/interop/clients/js/driver.ts` deletes its silent mid-timeout `page.reload()` retry and readiness polling sleeps, replace `test/audio-quality/clients/js/record.ts:97`'s unexplained `sleep(2000)` settle wait and `js/watch/src/wait-for.test-util.ts:23-29`'s 1 ms `setTimeout` poll with event-driven waits, and remove `sh/js/workspace.py`'s load-average half-CPU throttle once slow Bun tests are fast (while preserving cross-process worker/FD bounding in `SlotPool`).

Non-goals: removing legitimate playback/skew measurement windows (`test/interop/clients/js/playback-speed/main.ts:188`, `sync-wall/main.ts:125,138`, or `test/audio-quality/clients/js/record.ts:117-122`'s trace-drain loop); removing cross-process FD/worker bounds needed to avoid macOS's 256-FD limit (`sh/js/workspace.py:386`); rewriting legacy `js/net` internals deleted by [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md); fixing the specific `test-flakes-16` CPU regressions themselves (tracked in [test-flakes-16](/quest/0.22.0/test-flakes-16/README.md)); migrating `bench/relay.sh` onto `--ready-file` (split into [harness-use-relay-ready-file.md](/quest/0.23.x/harness-use-relay-ready-file.md)).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ eliminate verified interop page-reload retries, unexplained settle sleeps, 1 ms polling loops, and load-average JS test throttling at their root causes while keeping real measurement windows and macOS FD safety bounds intact.

### Verified baseline

- **`test/interop/clients/js/driver.ts:7-9, 55, 107, 154-165, 274`**: Silently invokes `await page.reload({ waitUntil: "load" })` halfway through a 20 s startup deadline (`Date.now() - start > timeoutMs / 2`) because external non-JS interop publishers (Rust CLI, Go, Python, moxygen) lack a readiness signal, masking startup/announcement races alongside `POLL_INTERVAL_MS` sleep loops.
- **`test/audio-quality/clients/js/record.ts:97`**: Unexplained `await sleep(2000)` settle wait after catalog arrival (separate from the tool's intentional 35 s recording drain loop at `:117-122`).
- **`js/watch/src/wait-for.test-util.ts:23-29`**: Uses a `setTimeout(check, 1)` 1 ms wall-clock polling loop with a 1,000 ms deadline instead of reactive/event notification or manual-clock flush hooks.
- **`sh/js/workspace.py:190-226, 380-475`**: Caps Bun parallelism via `base = max(1, min(8, worker_budget(), cpus // 2))` and dynamic load-average pressure throttling specifically to prevent CPU queuing from stretching tests near Bun's 5 s timeout (`:471-474`), on top of cross-process `SlotPool` FD/worker bounding (`:386`, protecting macOS's 256-FD limit when `quest test` runs multiple packages concurrently).

### Approach

1. **Cross-matrix publisher readiness in `test/interop/`**:
   - Have the interop runner wait for explicit publisher-ready / broadcast-announced readiness across all matrix publishers (Rust CLI, Go, Python, JS, moxygen; e.g. waiting on the relay's live announcement state or publisher readiness marker before launching subscribers), then delete `driver.ts:154-165`'s mid-timeout `page.reload()` retry and readiness sleep loops (fixing any real startup race that surfaces).
2. **Replace settle sleep & 1 ms mock poll**:
   - Remove `test/audio-quality/clients/js/record.ts:97`'s `await sleep(2000)` by awaiting the actual track/decoder/recording-ready signal (keeping `:117-122`'s 35 s trace drain untouched).
   - Replace `js/watch/src/wait-for.test-util.ts:23-29`'s `setTimeout(check, 1)` loop with signal/event subscription or explicit manual-clock flush hooks in its test mocks.
3. **Remove `sh/js/workspace.py`'s load-average half-CPU throttle while keeping FD safety**:
   - Once [test-flakes-16](/quest/0.22.0/test-flakes-16/README.md) brings slow Bun tests well under 5 s, remove the `cpus // 2` + load-average throttling crutch in `sh/js/workspace.py:199-215` while explicitly preserving cross-process worker/FD admission control (`SlotPool` / macOS 256-FD protection), measuring before/after `just js test` wall time.
4. **Verify**: Run `just js test`, `just test interop --changed origin/main`, `just gh test`, and `just ci`, verifying zero flakes across repeated full-concurrency runs with no retries or raised timeouts.

Public API: none. Wire: none.

## Related

- [Quarantined tests hold up under load](/quest/0.22.0/test-flakes-16/README.md) - fixes the underlying slow Bun tests that motivated `sh/js/workspace.py`'s half-CPU load throttle
- [Migrate bench and test harnesses to moq-relay --ready-file and ephemeral ports](/quest/0.23.x/harness-use-relay-ready-file.md) - sibling relay harness readiness quest
