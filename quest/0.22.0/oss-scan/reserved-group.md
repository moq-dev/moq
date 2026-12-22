# [S] Keep the reserved group key out of the model

## Goal

A SUBSCRIBE placed at the reserved group key is answered as an empty range that follows the live edge, and never affects other viewers of the track.

## Plan

From the 2026-12-15 security scan (ANT-2026-BOVZ0TSX).

`Bounds::new` in `rs/moq-net/src/lite/publisher.rs` places the reserved key like any other, and answering it then fails to encode. Convert it once, at the wire-to-model boundary. It must still follow the live edge, or an older peer sees a protocol violation. Check `js/net` for parity. Public API: none. Wire: none; the draft already reserves the key.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-BOVZ0TSX.
```
