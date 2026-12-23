# [XS] Take kodecs-v4l's damaged-frame skipping patch release

## Goal

`moq-video` bumps `kodecs-v4l` to the early patch release that skips camera frames flagged `V4L2_BUF_FLAG_ERROR`, so USB cameras running under kernels with `uvcvideo` `nodrop=1` stop publishing torn or half-grey pictures without waiting for the `m2` V4L2 API redesign.

Non-goals: public API changes, new camera features, or removing raw ioctls (handled once the breaking `kodecs-v4l` redesign ships).

## Plan

Per [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) (`quest/m1/kodecs-v4l-damaged-frames.md` upstream), skipping and counting `V4L2_BUF_FLAG_ERROR` frames lands as an additive patch release on `kodecs-v4l` ahead of the `m2` capture/M2M redesign.

- Bump `kodecs-v4l` in `Cargo.toml`, `Cargo.lock`, and `rs/Cargo.nix` to the patch release that includes `quest/m1/kodecs-v4l-damaged-frames.md`.
- Check `rs/moq-video/src/capture/v4l2.rs` against the new patch release (log or trace the damaged-frame count if helpful, with no public API change).
- Verify `cargo test -p moq-video --features capture,v4l2` passes on Linux.

Public API: none. Wire: none.

## Hosts

- linux - V4L2 camera capture is Linux-only

## Waiting

- moq-dev/kodecs: a `kodecs-v4l` patch release after `0.3.2` skips and counts damaged frames. Check: `quest/m1/kodecs-v4l-damaged-frames.md` is gone from `moq-dev/kodecs`'s `main`, and crates.io lists a version after `0.3.2`.

## Related

- [moq-dev/moq#13220](https://github.com/moq-dev/moq/issues/13220) - tracking issue for adopting redesigned kodecs APIs
- [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) - upstream API redesign plan
