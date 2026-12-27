# [S] Make moq-cli file recording tail deterministic across paused time

## Goal

Make `play::file::test::a_file_holds_every_rendition_played` and its shared `climb`/`record_within` fixture in `rs/moq-cli/src/play/file/test.rs` (including `a_disabled_rendition_sizes_the_file`) deterministic across paused Tokio time and `spawn_blocking` file writing so every expected tail frame (`320000`, `360000`) and the EOF seal reach disk regardless of host scheduling, checking first whether frames are genuinely dropped in `moq-watch` or `rs/moq-cli/src/play/file.rs` before changing test synchronization.

Non-goals: adding sleeps, retries, or looser tail assertions; running tests serially or removing real writer concurrency; changing public APIs or wire behavior.

## Plan

Imported 2026-12-27 from [#14404](https://github.com/moq-dev/moq/issues/14404) (observed once in `cargo test -p moq-cli --features transcode,capture --bins` on a busy host during [#14398](https://github.com/moq-dev/moq/pull/14398): `play::file::test::a_file_holds_every_rendition_played` panicked at `rs/moq-cli/src/play/file/test.rs:344:5` with `the tail was cut`: `left: Number(280000), right: 360000`, writing 8 pictures after `low -> high -> low` while 375 isolated runs and nextest passed).

Decided 2026-12-27 (afk, /quest-afk): fold [#14404](https://github.com/moq-dev/moq/issues/14404) into `test-flakes-10` as one `[S]` quest covering the shared `climb`/`record_within` fixture (`a_file_holds_every_rendition_played` and `a_disabled_rendition_sizes_the_file`), requiring a production frame-drop check in `moq-watch` and `play/file.rs` before replacing the hand-advanced clock loop in `record_within` (rejected: lengthening `DELAY * 2` sleeps or relaxing the `360000` tail assertion, which violates `test-flakes-10` rules and would mask real rendition-switch drops).

### Code context

- `rs/moq-cli/src/play/file/test.rs:287-357` (`record_within`): builds `moq_watch::Player::test` with `DELAY = 100 ms` (`:207`) and runs `tokio::join!(record(...), publish(origin))` inside a `tokio::select! { biased; ... }` whose second arm loops `tokio::time::advance(Duration::from_millis(1)).await; tokio::task::yield_now().await;` (`:322-331`) because `Writers::run` runs on a real `spawn_blocking` thread that blocks Tokio's paused-time auto-advance. After `play` finishes, `:343-348` asserts `frames.last()["pts"] == 360000` (`(PICTURES - 1) * FRAME_DURATION`, `9 * 40_000` us) and verifies the Y4M picture count matches the metrics lines.
- `rs/moq-cli/src/play/file/test.rs:443-543` (`a_file_holds_every_rendition_played`, `a_disabled_rendition_sizes_the_file`, `climb`): publishes 10 keyframes (`0..=360000` us at 40 ms spacing) across `low` (320x180), `high` (1280x720), and `tall`, switches bandwidth `SCARCE -> PLENTY` at index 3 (`120000`) and `PLENTY -> SCARCE` at index 6 (`240000`), sleeps `DELAY * 2`, finishes every rendition and the catalog, and sleeps `DELAY * 2`. The failing run stopped at `280000` (index 7), missing `320000` (index 8) and `360000` (index 9) immediately after the index-6 `high -> low` switch.
- `rs/moq-cli/src/play/file.rs:306-349` (`record`): spawns `Writers::run(queued)` on `tokio::task::spawn_blocking`, drives `Presenting::run` (`:462-560`), drains via `presenting.drain().await` (`:563-591`), drops `presenting` (closing `writes`), awaits `writing`, and runs `writers.finish(manifest)` on `spawn_blocking`. `Presenting::run` exits on `Status::Offline && finished` (from `finishes(online, ...)` observing catalog finish) or `frames.next()` returning `None`.

### Approach

1. **Check for genuine production frame drops before changing test synchronization**: trace `climb` (`low -> high -> low`) through `moq-watch`'s rendition switch at index 6 (`240000`), `Presenting::run`, and `Presenting::drain` (`rs/moq-cli/src/play/file.rs:462-591`), injecting deterministic delays into the `spawn_blocking` writer or switch/decode tasks rather than loading the host CPU. Establish whether `320000` and `360000` are:
   - dropped inside `moq-watch` during the `high -> low` switch or track finish (for example, a switch cancelling pending groups or reporting `Status::Offline` before tail pictures leave the player queue);
   - dropped in `rs/moq-cli/src/play/file.rs` (`Presenting::run` exiting on `Status::Offline && finished` before `frames` drains, or drop/close ordering before `presenting.drain()`); or
   - cut because `record_within`'s unconditional `advance(1ms) + yield_now()` loop races ahead of `spawn_blocking` / player work under host scheduling, advancing virtual time past `DELAY * 2` and finishing the renditions and catalog before the player finishes switching and presenting the tail.
2. **Fix the confirmed cause**:
   - If `moq-watch` or `rs/moq-cli/src/play/file.rs` drops frames, fix the production path first and add a deterministic failing test that reproduces the drop before the fix.
   - Replace the wall-scheduling race in `record_within` / `climb` with deterministic synchronization across paused Tokio time and the real `spawn_blocking` writer thread (for example, synchronizing clock advances and finish/EOF boundaries with an explicit writer/presenting completion watermark rather than assuming one `yield_now()` per 1 ms lets the blocking thread and switch catch up).
3. **Lock in schedule coverage and clear diagnostics**: keep real `spawn_blocking` concurrency and exercise `low -> high -> low` in both `a_file_holds_every_rendition_played` and `a_disabled_rendition_sizes_the_file` under both a delayed writer thread and a writer that finishes before/after paused clock advances. Assert every expected frame (`0..=360000`, including `320000` and `360000`), the `[LOW, HIGH, LOW]` size progression, manifest count, and Y4M EOF seal, with failure messages that distinguish a missing frame, a late frame cut by `record_within`, and playback stopping at a rendition switch.
4. **Verify**: run `quest gate cargo test -p moq-cli --features transcode,capture --bins` and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14404](https://github.com/moq-dev/moq/issues/14404)
