# [S] Make concurrent @moq/libav builds safe in one checkout

## Goal

Overlapping `bun run --cwd js/libav build` (or `bun install` postinstall) invocations sharing one checkout serialize safely behind an OS-backed lock and stage into a private `.tmp/` directory so concurrent writers never collide on deleting, copying, or chmodding `js/libav/dist/` and readers never observe an incomplete package.

Non-goals: changing the published `@moq/libav` package contents or public API.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11627](https://github.com/moq-dev/moq/issues/11627)):
- ✅ Add OS-backed locking and atomic staging under `.tmp/` in `js/libav/build.ts` as a quest so direct `bun install`/`build` calls are concurrency-safe (rejected: relying only on `sh/js/install.py`'s `.tmp/bun-install.lock`; keeping it as an inline fix in PR `#11639`).

Guidance:

- Culprit: [moq-dev/moq#6243](https://github.com/moq-dev/moq/pull/6243) removed `js/libav/dist/` and copied/chmodded into it in place without locking or staging.
- Use an OS-backed lock under the ignored root `.tmp/` (such as `fcntl.flock` via `python3` on Unix, matching `sh/js/install.py`, with a no-op on Windows) so process crashes release the lock automatically with no hand-rolled PID-file or stale-lock race.
- Keep lock, staging (`libav-stage-*`), backup (`libav-old-*`), and source-identity stamp (`libav-source`, keyed by Nix store path or npm tarball integrity) files under `.tmp/` so nothing untracked lands in `js/libav/` or perturbs `sh/js/install.py`'s `git ls-files` fingerprint.
- If `dist/` is already populated and matches the resolved source key, leave `dist/` untouched in place (zero swap window for concurrent readers and no redundant copy/chmod).
- Otherwise populate a private stage directory, `chmod` it writable (`0o755`/`0o644`) before touching `dist/`, swap into `dist/` with rollback on failure, and write the stamp only after the swap succeeds.
- Propagate `nix build` failure exit codes by throwing and setting `process.exitCode` after `finally` cleanup runs (never `process.exit` inside the locked/staged region).
- Verify with deterministic concurrency/failure unit tests and two concurrent `bun run --cwd js/libav build` invocations in one checkout whose resulting `js/libav/dist/` matches `js/libav/result` byte-for-byte.

Public API: none. Wire: none.

## Closes

- [#11627](https://github.com/moq-dev/moq/issues/11627)
