# [M] Native video delay target estimation in moq-video

## Goal

Expose the shared jitter estimator as a supported public Rust API in `moq_mux::estimate`. Native video estimates its delay by default, matching browser playback. Keep existing APIs compatible and the wire format unchanged.

## Plan

- ✅ [Maintainer decision](https://github.com/moq-dev/moq/pull/11831#issuecomment-7714894006) supersedes the original visibility requirement. Share public `Mode` and `Target` between audio and video. Use `Instant` for arrivals and `Duration` for media times and delays. Keep histogram internals private.
- Default `moq_video::decode::Options::estimate` to true and expose `Consumer::delay()`. Feed the measured target into `moq_mux::Sync`.
- Replace the fixed auto fallback in `moq play` with the larger audio or video target. Preserve the histogram across same-path switches and retain the local decode lead under auto. Honor fixed delays literally.
- Remove the video caveat from the jitter guide. Test variable arrivals, shared playback timing and the public estimator against browser fixtures. Verify additive API changes with `just api-diff --deny`.

## Closes

- [#11072](https://github.com/moq-dev/moq/issues/11072)
