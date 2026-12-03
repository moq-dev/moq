# [M] moq-vaapi moves to kodecs as kodecs-vaapi

## Goal

`rs/moq-vaapi` lives in moq-dev/kodecs as `kodecs-vaapi`, with its history,
published on crates.io with a trusted publisher. moq-video and moq-transcode
depend on `kodecs-vaapi` by version, `moq-vaapi` gets a final pointer release, and
the old moq-dev/vaapi repository is archived with a README pointing at kodecs-vaapi.

## Plan

Decided 2026-12-01 (maintainer, /quest-run,
https://github.com/moq-dev/moq/pull/10054#issuecomment-7297615254): ✅ the
crate is named `kodecs-vaapi` and restarts at 0.1.0 (rejected: `kaapi`).

During the move, drop the positional encoder config constructor and use the
existing config literal in the moq-video backend and crate tests. Naming
width, height, fps, bitrate and GOP at each call prevents swapping adjacent
integer arguments. [Maintainer decision](https://github.com/moq-dev/moq/pull/10380#issuecomment-7362170249)

Agent decisions (2026-11-29, /quest-plan):

- Move after kodecs-h264 and kodecs-h265 land, so kodecs-vaapi arrives using them instead of
  carrying its cros-codecs parsers.
- Move with history (`git filter-repo --path rs/moq-vaapi`), keep
  `bindgen.sh` and the checked-in bindings, and restart at `0.1.0`.
- The crate-level VA-API hardware tests move with it. So does the
  2026-11-08 follow-up in [VA-API renderer tests](/quest/m4/vaapi-render-tests.md)
  that marks `rs/moq-vaapi`'s early-returning tests `#[ignore]`: carry it into
  kodecs's quest tree and remove it from `vaapi-render-tests.md`, leaving that quest to moq-video's
  renderer and backend tests and moq-transcode's.
- Decided 2026-11-30 (maintainer, /quest-run,
  https://github.com/moq-dev/moq/pull/10004#issuecomment-7270073808): ✅ move
  in m2 with the crate-level VA-API hardware tests marked `#[ignore = "requires ..."]`, since no
  moq-dev GPU runner exists yet; [GPU CI](/quest/m3/gpu-ci.md) registers its
  runner for kodecs later and un-ignores them (rejected: pull GPU CI into m2;
  hold the hardware moves past the 0.22 cut). GPU CI's runner is NVIDIA only,
  so these tests gate once a runner with an Intel or AMD render node exists.
- The shrink-bindgen and upstream-sync quests move to
  kodecs's quest tree; delete them here, carrying their Plans over.
- [h265-min-width](/quest/m3/h265-min-width.md), if still open, stays here
  when the fix is in moq-video, or moves when it is in kodecs-vaapi.
- moq-dev/vaapi still receives automated quest bumps; archive it so they stop.
- kodecs-vaapi is a new crate name, so its first version is the
  maintainer's manual publish ([the epic](/quest/m2/kodecs/README.md) has the
  steps), and moq-video's and moq-transcode's switch to it waits for that
  publish (2026-12-01, [#10163](https://github.com/moq-dev/moq/issues/10163)).

Callers migrate from `moq-vaapi` to `kodecs-vaapi` and replace encoder
`Config::new(...)` with a struct literal. The move preserves the wire format.

## Waiting

- moq-dev/kodecs: land the history-preserving move and publish `kodecs-vaapi` 0.1.0. Check with `cargo info kodecs-vaapi@0.1.0` before switching the workspace dependencies and retiring the old package.
