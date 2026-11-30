# [M] moq-nvenc moves to kodecs as nvenk

## Goal

`rs/moq-nvenc` lives in moq-dev/kodecs as `nvenk`, with its history,
published on crates.io with a trusted publisher. moq-video depends on `nvenk`
by version, and `moq-nvenc` gets a final pointer release.

## Plan

Agent decisions (2026-11-29, /quest-plan):

- Move with history (`git filter-repo --path rs/moq-nvenc`) and restart at
  `0.1.0`.
- nvenk's own NVENC tests move with it; moq-video's NVENC and NVDEC backend
  tests stay here under [GPU CI](/quest/m3/gpu-ci.md). Update that quest's
  Plan for whichever tests left.
- Decided 2026-11-30 (maintainer, /quest-run,
  https://github.com/moq-dev/moq/pull/10004#issuecomment-7270073808): ✅ move
  in m2 with nvenk's NVENC hardware tests marked `#[ignore = "requires ..."]`, since no
  moq-dev GPU runner exists yet; [GPU CI](/quest/m3/gpu-ci.md) registers its
  runner for kodecs later and un-ignores them (rejected: pull GPU CI into m2;
  hold the hardware moves past the 0.22 cut).
- The [vendor sync's nvenc child](/quest/m3/vendor-sync/nvenc.md) moves to
  kodecs's quest tree; delete it here, carrying its Plan over.
- [nvenc-cuda-arrays](/quest/m5/nvenc-cuda-arrays.md) spans moq-video and the
  bindings, so it stays here; update its paths to nvenk.
- In the six months to 2026-11-29, 29 of moq-nvenc's 37 commits also changed
  moq-video. Those now land in nvenk first and reach moq-video through the
  automated bump.

Public API: `moq-nvenc` is replaced by `nvenk`, with the same API under the
new crate name. Wire: none.

## Required

- [kodecs repository](/quest/m2/kodecs/repo.md) - somewhere to publish nvenk from
