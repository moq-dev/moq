# [S] Eliminate wall-clock linger race in moq-cli short-import test

## Goal

Eliminate the 5 s wall-clock linger race in `integration::import::a_short_import_drains_its_media_to_a_waiting_subscriber` so the test passes deterministically under load without raising `LINGER`, weakening finished-broadcast drain coverage, or changing production `moq_mux::Linger` semantics.

## Plan

In `rs/moq-cli/src/integration/import.rs:14,127-199`, `a_short_import_drains_its_media_to_a_waiting_subscriber` writes `SHORT` and immediately closes stdin (`import.rs:155-156`), which starts `moq_mux::Linger` with real-time `LINGER = "5s"` in `rs/moq-cli/src/publish.rs:1611-1616`. Under host load, the 5 s real-time linger can expire (`session closed`) before the subscriber reads the catalog and subscribes to the video track (`import.rs:186` panics with `Stream(Unroutable)`).

Constraints (following [test-flakes-10](/quest/0.22.0/test-flakes-10/README.md) and the fixed-linger design in [moq-dev/moq#6636](https://github.com/moq-dev/moq/pull/6636)):

- Do **not** raise `LINGER` (e.g., to 30 s) or add retries/sleeps.
- Do **not** change production `moq_mux::Linger` (`rs/moq-mux/src/linger.rs:20-52`) to wait for a subscriber handshake or retain finished broadcasts unboundedly; fixed-duration linger is intentional so abandoned finished broadcasts cannot leak retention.
- Keep coverage that a short finished import serves its media tracks after EOF to a subscriber requesting media after reading the final catalog.

Approach:

1. Reproduce the failure mode deterministically without loading host CPU (e.g., by delaying the subscriber's track subscription past `LINGER` in a local probe) to confirm the exact sequence.
2. Remove the wall-clock race in `rs/moq-cli/src/integration/import.rs:127-199`:
   - Prefer moving the post-EOF linger-drain assertion to a deterministic paused-clock (`#[tokio::test(start_paused = true)]` or `kio::clock::Manual`) in-process test of `moq-cli`'s publish/import path (mirroring `rs/moq-mux/src/linger.rs:124-147`) covering attach-before-EOF, attach-after-EOF within linger, and expiry past linger with an absent subscriber; and/or
   - If keeping the subprocess CLI test for end-to-end `moq import --linger` wiring (note `import_delivers_the_catalog_finish_at_eof` at `import.rs:51-118` already exercises the subprocess boundary), add a deterministic readiness barrier so the subscriber has connected and observed the announce/catalog (or synchronized before EOF) before closing stdin triggers the linger window, ensuring no real-time deadline can race subprocess startup or handshake.
3. Verify the test passes reliably with `just rs fast moq-cli import` across repeated runs and that bounded linger expiry remains verified.

Public API: none. Wire: none.

## Closes

- [#14611](https://github.com/moq-dev/moq/issues/14611)
