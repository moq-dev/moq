# [S] moq-v4l moves to kodecs as k4l

## Goal

`rs/moq-v4l` lives in moq-dev/kodecs as `k4l`, with its history, published
on crates.io with a trusted publisher. moq-video depends on `k4l` by version,
and `moq-v4l` gets a final pointer release.

## Plan

Agent decisions (2026-11-29, /quest-plan):

- Move with history (`git filter-repo --path rs/moq-v4l`), keep the
  checked-in kernel bindings, and restart at `0.1.0`.
- Decided 2026-11-30 (maintainer, /quest-run,
  https://github.com/moq-dev/moq/pull/10004#issuecomment-7270073808): ✅ move
  in m2 with k4l's V4L2 hardware tests (those needing a `vivid` device) marked `#[ignore = "requires ..."]`, since no
  moq-dev GPU runner exists yet; [GPU CI](/quest/m3/gpu-ci.md) registers its
  runner for kodecs later and un-ignores them (rejected: pull GPU CI into m2;
  hold the hardware moves past the 0.22 cut). That last step does not apply
  to k4l: its tests need no GPU, so GPU CI leaves them ignored, and the
  hosted nightly below keeps selecting them as ignored tests.
- Its V4L2 tests (`tests::vivid` in `src/io/mmap/stream.rs`) already carry
  `#[ignore = "needs the vivid kernel module"]` and need no GPU: moq's
  Nightly `rs v4l2` job runs them on a hosted runner after loading the
  kernel's virtual camera. Carry that coverage with the crate: add a kodecs
  nightly workflow on a hosted runner (kodecs is public, and nothing waits on
  a nightly) that loads `vivid` the way `.github/workflows/nightly.yml` does
  and runs `--run-ignored only -E 'test(/::tests::vivid::/)'` through a
  kodecs `just` recipe with `CI_STRICT=1` set, as moq's Nightly sets it, so a
  missing capture or output node fails the run instead of passing early. Here, drop only the `moq-v4l` line from
  `rs/justfile`'s `v4l2` recipe; its moq-video line and the Nightly
  `rs v4l2` job stay.
- The [vendor sync's v4l child](/quest/m3/vendor-sync/v4l.md) moves to
  kodecs's quest tree; delete it here, carrying its Plan over.

Public API: `moq-v4l` is replaced by `k4l`, with the same API under the new
crate name. Wire: none.

## Required

- [kodecs repository](/quest/m2/kodecs/repo.md) - somewhere to publish k4l from
