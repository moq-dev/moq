# [L] Consolidate tests in moq-audio, moq-video, moq-transcode, and moq-gst

## Goal

Cut ~32k LoC of redundant media/pipeline unit tests across `rs/moq-audio` (18.0k), `rs/moq-video` (26.0k), `rs/moq-transcode` (10.5k), and `rs/moq-gst` (9.9k, 1.43x prod) by consolidating repetitive codec, pixel-format, ring, ladder, and GStreamer session permutations into parameterized property and pipeline tests.

Non-goals: weakening hardware GPU/capture/playback tests (`just rs gpu`, `nvidia`, `macos-test`, `windows-test`, `render-sw`, `audio-devices`, `v4l2`, `x11-cursor`), any `klaw` history model (`moq-audio/src/decode/consumer/history.rs` declared at `consumer.rs:5227`, `moq-video/src/decode/consumer/test/history.rs`, `moq-video/src/decode/backend/reorder/history.rs`), `audio-properties` (including `audio_properties_native_clicks` at `rs/moq-audio/src/ring/test.rs:1329`), or `video-quality`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ include the 9-crate wave (split across two PRs) using direct behavioral/property consolidation with zero `cargo-mutants`.

Approach by crate:

1. **`rs/moq-audio`, `rs/moq-video`, `rs/moq-transcode`** (-25.5k LoC from 54,493L):
   - `rs/moq-audio`: prune `src/decode/consumer.rs:1663-5225` (`mod tests`, ~3,560L overlapping `history.rs` `klaw` model; **keep `#[cfg(test)] mod history;` at `:5227`**), `src/encode/producer.rs:1311-3817` (2,507L), `src/ring/test.rs` (1,396L/43 tests), and `src/playout/tests.rs` (1,541L). Note that `differential.rs` (`audio-properties`) drains the ring every write with correction, comfort noise, and latency off (`differential.rs:52-66`) and does NOT cover ring state transitions; therefore **keep `audio_properties_native_clicks` (`src/ring/test.rs:1329`)** and write a replacement ring/playout property test that explicitly models and asserts stalls/underruns, overflow, declared-end tail drain, joins, comfort noise, and clock catch-up/correction **before** deleting any unit tests from `ring/test.rs` or `playout/tests.rs`.
   - `rs/moq-video`: prune repetitive pixel-conversion and encoder/decoder permutation tables in `src/frame.rs`'s test blocks (`L3014-3179` and `L3182-4051`, ~1,035L; never touch production Apple/Vulkan/CUDA/D3D11 modules at `L1696-3013`, and keep `external_dmabuf_tests` at `L4054-4093`), `src/encode/capture/tests.rs` (2,076L), `src/encode/encoder.rs:1029-2727` (1,699L), and `src/decode/consumer/test.rs` (1,550L, preserving `history.rs` and `reorder/history.rs` `klaw` models) onto **1 parameterized pixel/codec round-trip property test** (preserving all `#[ignore]` GPU/platform/capture tests).
   - `rs/moq-transcode`: consolidate `src/lib.rs:382-2635` (2,254L), `src/rung/test.rs` (1,427L), and `src/catalog/test.rs` (1,391L) onto **1 multi-rung transcode & budget behavioral test** + catalog table test.
2. **`rs/moq-gst`** (-6.5k LoC from 9,860L):
   - Prune `src/source/imp/session_tests.rs` (3,822L/61 tests, including `std::thread::sleep` at `:33`), `src/sink/imp.rs:1630-3585` (1,956L), `tests/element.rs` (1,638L), and `src/sink/pad/test.rs` (1,397L) that re-test `moq-net`/`hang` catalog/subscription semantics.
   - Keep **1 GStreamer pad/caps/state-transition/EOS/reconnect pipeline test** covering actual GStreamer integration contracts.
3. **Move `oxideav` deep PRNG loops out of PR unit runs & apply 30-day empirical `"good tests"` guardrails**:
   - The three randomized PRNG hostile-decode loops in `rs/moq-audio/src/decode/backend/oxideav_aac/test.rs` (`survives_hostile_configs` `:143`, 8.10 s / 3,000 rounds; `survives_hostile_access_units` `:63`, 7.04 s / 200 x `VECTORS`) and `oxideav/test.rs:294` (`survives_hostile_syncframes`, 4.17 s / 400 x `VECTORS`) burn **19.31 slot-s** in default PR runs. **First** add a dedicated `fuzz/fuzz_targets/moq-audio/` decode target or an `#[ignore]` nightly sweep wired into `sh/gh/nightly.sh` to keep deep mutated-input coverage running continuously; only then lower the default unit-test PRNG loop counts (scaling `survives_hostile_configs`'s `opened > 100` check at `oxideav_aac/test.rs:189` proportionally to the reduced round count so mutated-config coverage stays real). Treat deterministic `refuses_an_oversized_or_flooded_access_unit` (`oxideav_aac/test.rs:123`, 2.96 s, no PRNG rounds) separately: keep its oversized-packet and flooded-SCE assertions intact (relying on `opt-level = 3` for `oxideav-*` in [dev-profile-windows-and-js-install](/quest/0.22.0/dev-velocity/dev-profile-windows-and-js-install.md) or trimming only redundant fixture repetition while covering stereo, surround, and HE-AAC).
   - **Empirical `"good tests"` guardrails (KEEP)**: preserve `moq-gst::element::a_failed_first_connect_errors_without_retrying` (caught a real regression in `merge_group` Queue CI), `moq-audio`'s `decode::conformance::*` and `encode::producer::tests::interval::*` invariants, and `moq-transcode`'s `feed::test::*`, `decoded::test::the_last_handle_releases_the_picture_and_decode` & `decoded::test::a_handle_gone_before_the_ladder_binds_holds_nothing` (no live handle holds a decoded picture or keeps decode active), and `pipeline::tests::an_unprobeable_rung_leaves_the_rest_of_the_ladder` (caught bugs in `desktop` sessions).
4. **Validation**: run `just ci` (and `just rs capture-test`), reporting per-crate before/after test LoC, test count, runtime, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Gateway and GStreamer tests stop waiting on real time](/quest/0.24/strict-tests/media.md) - complementary GStreamer timing cleanup
