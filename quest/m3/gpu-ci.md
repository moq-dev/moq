# [M] NVIDIA tests gate the merge queue on real hardware

## Goal

The NVDEC, NVENC, and CUDA tests gate the merge queue on real NVIDIA
hardware instead of passing without a GPU on hosted runners, and a local
`just rs nvidia` runs them against the host driver instead of silently
skipping inside the Nix shell.

## Plan

- Why they skip: the driver libraries are loaded at runtime (`libcuda` by
  cudarc, `libnvidia-encode` and `libnvcuvid` by kodecs-nvenc, a crates.io
  dependency from moq-dev/kodecs), and the tests return early when they are
  missing (`hw_available` in `rs/moq-video/src/decode/backend/nvdec.rs`). The
  Nix shell's loader path lacks Ubuntu's `/usr/lib/x86_64-linux-gnu`.
- Select every test that needs the GPU, not only names containing `nvdec`,
  `nvenc`, or `cuda`. Find them by
  their driver probes (`hw_available`, `driver_libs_present`, `Api::get` and
  friends in `moq-video`, and `hardware_available` in
  `moq-transcode`, whose `live_multi_rung_hardware` and
  `end_to_end_hardware` pass on Linux without a GPU). Recommendation: follow the
  existing `#[ignore = "requires ..."]` convention (as `frame/vulkan_test.rs`
  does) and put them in `nvidia` test modules, so hosted CI reports them
  ignored instead of passed and one filter, `--run-ignored only -E
  'test(/::nvidia::/)'`, selects them all without the other ignored hardware
  tests (Android, D3D11, PipeWire). Inside that selection a missing GPU fails
  the test instead of returning early. Keep the no-driver tests
  (`missing_driver_errors_instead_of_panicking`) outside it.
- `just rs nvidia`, a one-line recipe over `sh/rs/nvidia.sh` (which replaced
  `sh/rs/vulkan-cuda.sh`): symlink only the host's NVIDIA driver libraries
  (from `/run/opengl-driver/lib` on NixOS, else the directory `ldconfig` gives
  `libcuda.so.1`) into a private directory, put that on `LD_LIBRARY_PATH`,
  point the Vulkan loader at the host NVIDIA ICD manifest, and run that
  selection. Off NixOS the driver libraries carry no RUNPATH, so the Vulkan
  driver's X11 dependencies and glvnd's libEGL (which it starts through) come
  from nixpkgs, built against the shell's libc, pointed at the host's NVIDIA
  EGL vendor manifest.
  Fail when anything is missing, including a driver dependency the shell
  cannot load, instead of skipping.
- `just rs gpu` (added by #4975) detects the host's GPU vendors and runs
  each one's ignored tests. `just rs nvidia` is its NVIDIA branch, not a
  second detector.
- The selection includes the `vulkan_cuda_` external-image tests in
  `rs/moq-video/src/frame/cuda_test.rs`, which have never run on hardware.
  `vulkan_cuda_auto_external_encode` must pass its per-plane pixel checks
  against the CPU reference for both renditions, RGBA and BGRA, through
  NVENC and CUDA external-image import (the verification #4975 deferred here).
- Merge queue: the queue runs `nix develop --command just rs nvidia`, a recipe
  and not a script path, like every other workflow step, on the
  `public-nvidia` runner decided below. Scope it like the other queue jobs: run when
  the queue's diff touches moq-video or what it depends on.
  Read-only `permissions`, never `pull_request`.
- Decided 2026-10-20 (maintainer): GPU tests gate in the merge queue on the
  NVIDIA card, because they gate correctness, not trends. (Its runner
  registration is superseded below.)
- Decided 2026-11-15 (maintainer, /quest-complete): ✅ (a) a sandboxed runner
  container on the CI host, like `nixos`'s existing runner containers, with
  the NVIDIA device nodes and the host driver's libraries bound in, as
  [GPU runners](/quest/m3/video-quality/gpu-runners.md) plans for the quality
  job (rejected: (b) a VFIO-passthrough VM from `github-runner-vm`, which
  conflicts with the [CI epic](/quest/0.22.0/ci/README.md)'s choice of kernel
  sandboxing over a VM). The container-over-VM choice still holds; the
  2026-12-06 entry replaces only which runner it is.
- Decided 2026-11-30 (maintainer, /quest-run,
  https://github.com/moq-dev/moq/pull/10004#issuecomment-7270073808): kaapi,
  kodecs-nvenc, and kodecs-v4l move to moq-dev/kodecs in m2 with their hardware tests
  marked `#[ignore = "requires ..."]`. The same NVIDIA runner
  class then admits kodecs's queue job too, and kodecs's merge queue
  un-ignores and runs kodecs-nvenc's NVENC tests on it.
  Its NVIDIA card does not cover kaapi's VA-API tests, which need an Intel
  or AMD render node; they gate once a runner provides one. kodecs-v4l's V4L2 tests
  need no GPU: they run on kodecs's hosted nightly against the kernel's
  `vivid` camera (moq-dev/kodecs's `.github/workflows/nightly.yml`, where a missing vivid node fails the run).
- Moved 2026-11-30 ([kodecs-nvenc](https://github.com/moq-dev/kodecs/pull/12)):
  moq-nvenc's three NVENC session tests left with it for kodecs as kodecs-nvenc's
  `safe::session::tests::{start_session_refuses_held_frames,
  failed_submission_releases_the_session,
  pictures_after_end_of_stream_are_rejected_with_their_buffers}`, ignored
  there and panicking without a device; they passed on the CI host's RTX 3070
  Ti with `--include-ignored` and `LD_LIBRARY_PATH=/run/opengl-driver/lib`.
  kodecs's merge queue doesn't run them yet, since its `just ci` skips ignored
  tests. moq-video's NVENC, NVDEC, and CUDA tests stay here.
- Found 2026-11-30 on the CI host's RTX 3070 Ti (driver 580): moq-video's
  20 NVIDIA tests (`--features nvidia,openh264`, filter
  `test(/nvenc|nvdec|cuda/)`) pass except `nvdec_to_nvenc_zero_copy`, which
  fails with `NVENC loader call failed: IncompatibleClientKey` when nextest
  runs it beside the other NVENC tests and passes alone, on `main` too. Find
  the root cause (likely a concurrent-session limit or a loader race) before
  the job gates, rather than serializing the tests to hide it.
- Decided 2026-12-06 (maintainer, `/quest-run`): the NVIDIA tests gate in
  the merge queue on kixel-ai/dotfiles' generic `public-nvidia` runner class
  on `nixos` (`moq-dev` group `public-nvidia`, labels `public-nvidia` and
  `nixos`), a sandboxed `public`-class container (`ci-slot` guest, not a VM) on the
  host's shared public Nix store with the NVIDIA device nodes and driver
  libraries bound in. Its group admits only
  allowlisted `@refs/heads/main` workflows (dotfiles'
  `nixos/modules/ci-nvidia-workflows.nix`), so this quest's queue job lives in
  a reusable workflow that `queue.yml` calls at `@main`, as it does
  `queue-build.yml`, and that file is the one allowlisted; kodecs's NVENC queue job uses the same class. This replaces
  the 2026-10-20 and 2026-11-15 choices of a runner registered only to this
  repository (rejected: GitHub's paid NVIDIA runners nightly; a moq-only
  self-hosted runner). dotfiles' `quest/m0/runner-classes/nixos-slots.md`
  brings the class up.

- Decided 2026-12-07 (maintainer, `/quest-import` of [#11060](https://github.com/moq-dev/moq/issues/11060), carrying forward retired `dotfiles` `nixos-slots.md` checks from `kixel-ai/dotfiles#720`): ✅ before turning the NVIDIA merge-queue job into a required gate, verify and record (1) `mq-nvidia`'s first real workflow job after `kixel-ai/dotfiles#707` allowlists the reusable workflow, and (2) that the full NVIDIA test suite passes on `mq-nvidia` while both `kixel.ai` nightly and the CARLA demo container are active concurrently on `nixos` (confirming VRAM and concurrent GPU load coexistence alongside `kixel-ai/dotfiles#738`'s NVENC session-cap patch; rejected: a separate quest).

Public API: none. Wire: none.

## Waiting

- Maintainer (action): once the caller in `queue.yml` is on `main`, record
  the checks decided above: `mq-nvidia`'s first real merge-group job, and the
  full `just rs nvidia` suite passing on it while the `kixel.ai` nightly and
  the CARLA demo run on `nixos`. Then add `NVIDIA gate / Tests` (GitHub
  Actions) to the `main` ruleset's required status checks beside
  `Merge queue / CI`, and dispatch `gh workflow run queue-pr.yml -f sha=<head>`
  for each open main PR whose head predates the placeholder; check a new main
  PR shows the context skipped and a moq-video merge group runs it on
  `public-nvidia`.

## Closes

- [#11060](https://github.com/moq-dev/moq/issues/11060)

## Related

- [Video hardware validation](/quest/parked/video-hardware.md) - hardware paths nothing runs yet
- [Video quality hardware rows](/quest/m3/video-quality/hardware.md) - the nightly quality job; its `nixos` row runs on `public-nvidia` once [GPU runners](/quest/m3/video-quality/gpu-runners.md) allowlists the video-quality workflow
