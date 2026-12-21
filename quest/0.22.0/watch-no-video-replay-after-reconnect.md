# [M] Prevent video replay after WebTransport reconnect or relay GOAWAY

## Goal

`@moq/watch` never paints already-rendered video after a WebTransport reconnect or relay `GOAWAY` while still decoding GOP preroll frames for references, with tests asserting full painted-frame order across recovery; check native `rs/moq-watch` for the same path and fix it too if affected.

## Plan

Imported 2026-12-20 from [#12727](https://github.com/moq-dev/moq/issues/12727).

Observed on `91ef0d8b7e` with continuous 30 fps camera over WebTransport: severing the viewer's link or draining relay A via `GOAWAY` onto relay B caused `@moq/watch` to paint 5..45 previously rendered frames backwards (VP9 1467 ms back, VP8 134 ms back, AV1 899 ms back) before advancing again.

Steps:
- Trace reconnect and relay-drain resubscription through `js/watch/src/video/source.ts`, `decoder.ts` (`#start`, `#resume`, `#resetPending`, `Recovery`), and `renderer.ts` to find why preroll frames from the re-fetched GOP reach the canvas instead of being decoded-only up to the already-painted timestamp.
- Enforce a non-regressing presentation floor across reconnect/resubscription on a continuous timeline so GOP keyframes and reference frames still decode while already-painted timestamps are dropped before painting, without breaking genuine publisher timeline restarts or new broadcasts.
- Add tests asserting strict forward painted-frame order across the entire reconnect and relay-drain recovery window (including preroll decoding of earlier GOP frames), not just the post-settle tail.
- Audit the corresponding native path in `rs/moq-watch/src/video/decode.rs` (`floor` / `buffers`) and `frames.rs`: fix and test it in the same PR if reconnect/resubscription can paint already-presented frames, or document why it is unaffected in PR validation.

Public API: none. Wire: none.

## Closes

- [#12727](https://github.com/moq-dev/moq/issues/12727)
