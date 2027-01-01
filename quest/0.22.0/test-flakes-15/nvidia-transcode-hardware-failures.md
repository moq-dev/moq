# [M] Fix intermittent NVIDIA moq-transcode hardware test failures

## Goal

`just rs nvidia` passes reliably on `nixos`'s `public-nvidia` runner with
`moq-transcode`'s `tests::nvidia::*` suite fixed at its root cause (never by
raising timeouts or adding retries) and its test helpers surfacing
`Transcoder::run()` and codec/rung errors instead of `Moq(Dropped)` or opaque
`Stream(Internal)`.

## Plan

`NVIDIA` (`.github/workflows/queue-nvidia.yml`) is currently a non-gating
post-land suite on `main` (not yet in `release-gate` per
[release checks](/quest/0.24/release-checks.md) and
[GPU CI](/quest/0.24/gpu-ci.md)), so under the flake routing rule in
[quest/README.md](/quest/README.md) this opens `test-flakes-15` in `0.22.0`
rather than blocking cuts in `0`.

Observed active failures on `main` ([#15143](https://github.com/moq-dev/moq/issues/15143);
intervening green run
[53109687352](https://github.com/moq-dev/moq/actions/runs/53109687352) on
`621782fe55` skipped `NVIDIA tests` with `affected=false`):

1. Run [53103976720](https://github.com/moq-dev/moq/actions/runs/53103976720)
   (`b99afccf28`, 2027-01-01 07:00Z): `0 passed, 3 failed` (fail-fast). All
   three concurrent tests (`moq-transcode`
   `tests::nvidia::{deinterlace_mislabelled_hardware, deinterlace_1080i_before_scaling, end_to_end_hardware}`,
   `rs/moq-transcode/src/tests/hardware.rs:89-133`) panicked at
   `rs/moq-transcode/src/tests.rs:246:42` (`await_timed`:
   `catalogs.next().await.unwrap()`) with `Err(Moq(Dropped))` after
   ~1.73-1.77 s because `Transcoder::run()` exited early and dropped the output
   broadcast without surfacing its error.
2. Run [53152341037](https://github.com/moq-dev/moq/actions/runs/53152341037)
   (`5f49b11250`, 2027-01-01 14:32Z, current `main` HEAD): `2 passed, 1 failed`
   (fail-fast). Both `deinterlace_*` tests passed, while `end_to_end_hardware`
   panicked at `rs/moq-transcode/src/tests.rs:405:73` (`fetch_rung`:
   `run.rung("video/120p").fetch_group(0, None).await.unwrap()`) with
   `Err(Stream(Internal))` (mapped from a transcode/codec error at
   `rs/moq-transcode/src/rung.rs:838`, where `spawn_fill` at
   `rs/moq-transcode/src/rung.rs:738-740` only logs `tracing::warn!`).
3. Last actually executed green run:
   [53072095779](https://github.com/moq-dev/moq/actions/runs/53072095779)
   (`07b6e01cb3`, 2027-01-01 01:53Z).

Steps:

1. **Surface the swallowed transcoder and codec errors in test helpers**:
   - Update `deinterlace::verify`
     (`rs/moq-transcode/src/tests/deinterlace.rs:75-88`) and
     `Running::serving` / `Running::until` / `await_timed`
     (`rs/moq-transcode/src/tests.rs:200-252`) so that when `catalogs.next()`
     yields an error or `None`, the helper joins the `Transcoder::run()` task
     and panics with the underlying `Result<RunOutcome, Error>` (or task panic)
     rather than `Moq(Dropped)`.
   - Surface codec/rung fetch failure detail for `fetch_rung`
     (`rs/moq-transcode/src/tests.rs:395-415`, `rs/moq-transcode/src/rung.rs:738-740`
     and `rs/moq-transcode/src/rung.rs:834-840`), e.g. via test-side error or
     tracing capture, so failures report the underlying CUDA/NVDEC/NVENC or
     transcoder error instead of opaque `Stream(Internal)` without changing
     production wire error mapping or adding public API.
   - Add a deterministic software unit test verifying that a failing
     `Transcoder::run()` surfaces its error instead of `Moq(Dropped)`.

2. **Reproduce on `nixos` (`public-nvidia`) with GPU telemetry**:
   - Run `just rs nvidia` (`sh/rs/nvidia.sh:92-95`, `NEXTEST_TEST_THREADS=4`)
     directly on `nixos` (8 GB RTX 3070 Ti shared with the CARLA demo container
     and `kixel.ai` nightly per [#13536](https://github.com/moq-dev/moq/issues/13536),
     [#13652](https://github.com/moq-dev/moq/pull/13652), and
     [GPU CI](/quest/0.24/gpu-ci.md)) while recording `nvidia-smi` memory,
     compute/encoder process, and NVENC session telemetry.
   - Check `.config/nextest.toml:88-105` as part of the diagnosis: `nvenc`
     (`max-threads = 8`) lists `end_to_end_hardware`, `live_multi_rung_hardware`,
     and `live_warm_pooled_hardware`, but currently omits
     `deinterlace_mislabelled_hardware` and `deinterlace_1080i_before_scaling`
     (`rs/moq-transcode/src/tests/hardware.rs:104-133`), even though both open
     NVDEC and NVENC sessions.

3. **Fix the verified root cause** (never by raising timeouts or adding
   retries):
   - Distinguish GPU VRAM or NVENC-session exhaustion under 4-wide concurrency
     plus co-resident GPU load from a CUDA/NVDEC/NVENC resource-cleanup leak or
     a `moq-transcode` / `moq-video` codec bug using the surfaced error and
     `nvidia-smi` evidence.
   - Fix cleanly at the cause: repair any resource-cleanup or codec bug
     directly, and/or bound GPU hardware test concurrency and `nvenc` test-group
     membership in `sh/rs/nvidia.sh` and `.config/nextest.toml` grounded in
     measured per-test VRAM and session budgets on `nixos`.

4. **Verify**:
   - Confirm repeated clean passes of `just rs nvidia` on `nixos` with the
     surfaced error diagnostics intact.
   - Run `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - must reproduce and verify on nixos with real NVIDIA GPU

## Closes

- [#15143](https://github.com/moq-dev/moq/issues/15143)

## Related

- [NVIDIA tests run post-land on main and gate releases on real hardware](/quest/0.24/gpu-ci.md) - shares nixos RTX 3070 Ti runner and tracks promoting NVIDIA to release-gate
