# [M] Fix Nightly media TSan moq-ffi worker leak and two timeouts

## Goal

Fix `moq-ffi` runtime teardown and test/runtime lifecycle under `just rs tsan media` so `a_minted_identity_pins_request_and_follow` exits without a TSan `moq-ffi-worker` thread leak, and `a_pending_connect_blocks_no_other_on_its_client` and `a_credential_is_answered_over_auth_and_cancelled_while_held` pass without timing out or being marked leaky by nextest.

Non-goals: raising `TIMEOUT` in `rs/moq-ffi/src/test.rs`, adding retries, suppressing thread leaks in `sh/rs/tsan.supp`, or excluding `moq-ffi` tests from `sh/rs/tsan.sh`.

## Plan

Imported 2026-12-20 from [moq-dev/moq#12773](https://github.com/moq-dev/moq/issues/12773) (active red Nightly release-check failure in [run 50628006375](https://github.com/moq-dev/moq/actions/runs/50628006375/job/156220204900)). Placed in `0` per [questline](/quest/README.md) because `Tests (rs tsan media)` is a release-check member in [release-checks.md](/quest/0.22.0/ci/release-checks.md) (and [nightly/README.md](/quest/0.22.0/ci/nightly/README.md) carries `## Waiting` and `## Required`, which would block children placed beneath it).

Observed failures in `Tests (rs tsan media)` (`sh/rs/tsan.sh:72`, running `nextest` on `-p moq-ffi -p moq-transcode --lib` at default concurrency):

- `a_minted_identity_pins_request_and_follow` (`rs/moq-ffi/src/test.rs:7625-7694`) passed its assertions, then TSan reported a finished `moq-ffi-worker` thread leak (`rs/moq-ffi/src/ffi.rs:101-141,160-187`). `RUNTIME` is a process-wide `OnceLock<Runtime>` (`ffi.rs:18`) spawning `moq-ffi-worker` Tokio workers and a `moq-ffi` owner thread whose `shutdown()` joins them (`ffi.rs:160-187`), whereas these unit tests return without calling `moq_ffi_shutdown()`.
- `a_pending_connect_blocks_no_other_on_its_client` (`rs/moq-ffi/src/test.rs:8782-8836`) timed out at `server.listen()` (`test.rs:8791`).
- `a_credential_is_answered_over_auth_and_cancelled_while_held` (`rs/moq-ffi/src/test.rs:10805-10862`) timed out at `connect` (`token_client` at `test.rs:10694`).
- Nextest marked all three leaky; only the first produced a TSan leak report.

Approach:

1. Reproduce under `just rs tsan media` on Linux x86_64 (using a 4-vCPU `taskset` pin to mirror the hosted Nightly runner; never load host CPU).
2. Diagnose why `moq-ffi-worker` triggers a TSan finished-thread leak and nextest `LEAK` status on process exit in `rs/moq-ffi/src/ffi.rs` / `rs/moq-ffi/src/test.rs` (comparing against [moq-dev/moq#8112](https://github.com/moq-dev/moq/pull/8112), which joined `moq-ffi`'s runtime before exit for TSan unit tests), and fix runtime/test teardown so worker threads are joined cleanly without suppressing leaks.
3. Diagnose why `server.listen()` and `connect` miss the 10 s `TIMEOUT` under `just rs tsan media`: determine whether concurrent `moq-ffi` nextest processes oversubscribe the 4-vCPU runner under TSan (as `rs tsan relay` did before [moq-dev/moq#12564](https://github.com/moq-dev/moq/pull/12564)) or whether a runtime/driver stall exists, and fix the demonstrated root cause without relaxing deadlines.
4. Verify repeated runs of `just rs tsan media` pass cleanly with zero timeouts, zero TSan reports, and zero nextest `LEAK` statuses.

Public API: none. Wire: none.

## Hosts

- linux - `sh/rs/tsan.sh` runs Linux x86_64 TSan
- x86_64 - reproduces the hosted x86_64 TSan runner behavior

## Closes

- [#12773](https://github.com/moq-dev/moq/issues/12773)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes `Tests (rs tsan media)` as a release-gating member
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - Nightly triage tracking this failure
