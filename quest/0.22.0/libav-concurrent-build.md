# [S] Make concurrent @moq/libav builds safe in one checkout

## Goal

On Unix, overlapping `bun run --cwd js/libav build` (or `bun install` postinstall) invocations sharing one checkout serialize safely behind an OS-backed lock; all platforms stage into a private `.tmp/` directory before updating `js/libav/dist/` so concurrent Unix writers never collide on deleting, copying, or chmodding `js/libav/dist/`, identical-source invocations leave `dist/` untouched for concurrent readers, and builds never expose a partially copied or read-only `dist/`.

Non-goals: changing the published `@moq/libav` package contents or public API, or parallelizing native Windows builds (native Windows recipes run sequentially, matching `sh/js/install.py`).

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11627](https://github.com/moq-dev/moq/issues/11627)):
- ✅ Add OS-backed locking and atomic staging under `.tmp/` in `js/libav/build.ts` as a quest so direct `bun install`/`build` calls are concurrency-safe (rejected: relying only on `sh/js/install.py`'s `.tmp/bun-install.lock`; keeping it as an inline fix in PR `#11639`).

Guidance:

- Culprit: [moq-dev/moq#6243](https://github.com/moq-dev/moq/pull/6243) removed `js/libav/dist/` and copied/chmodded into it in place without locking or staging.
- Use an OS-backed lock under the ignored root `.tmp/` on Unix (`fcntl.flock` via `python3`, matching `sh/js/install.py`; native Windows recipes run sequentially with no lock) so process crashes release the lock automatically with no hand-rolled PID-file or stale-lock race.
- Keep lock, staging (`libav-stage-*`), backup (`libav-old-*`), and source-identity stamp (`libav-source`, keyed by Nix store path or npm tarball integrity) files under `.tmp/` so nothing untracked lands in `js/libav/` or perturbs `sh/js/install.py`'s `git ls-files` fingerprint.
- If `dist/` is already populated and `.tmp/libav-source` matches the resolved source key, leave `dist/` untouched in place (zero swap window for concurrent readers and no redundant copy/chmod).
- Otherwise populate a private stage directory, `chmod` it writable (`0o755`/`0o644`) before touching `dist/`, remove `.tmp/libav-source` before swapping so a crash across the swap can never leave a stale stamp misidentifying the installed `dist/`, swap into `dist/` with rollback on failure, and write `.tmp/libav-source` only after the swap succeeds. (Like `sh/js/install.py`, concurrent readers are supported across identical inputs; changed-source swaps minimize the replacement window to directory renames and never expose a partially copied or read-only `dist/`.)
- Propagate `nix build` failure exit codes by throwing and setting `process.exitCode` after `finally` cleanup runs (never `process.exit` inside the locked/staged region).
- Verify with deterministic concurrency/failure unit tests and two concurrent `bun run --cwd js/libav build` invocations in one checkout whose resulting `js/libav/dist/` matches `js/libav/result` byte-for-byte.

Public API: none. Wire: none.

## Closes

- [#11627](https://github.com/moq-dev/moq/issues/11627)
