<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/video

Draw [Media over QUIC](https://moq.dev) video frames into a canvas, through WebGPU where the
browser can render a `VideoFrame` with it and Canvas2D everywhere else. `@moq/watch` and the
`@moq/publish` preview render through it.

It is a private workspace package, never published: each of those two packages bundles it into its
own build, like [@moq/ui](../ui), and re-exports its `Backend` and `Canvas` types.

```ts
import { Signal } from "@moq/signals";
import * as Video from "@moq/video";

const frame = new Signal<VideoFrame | undefined>(undefined);
const renderer = new Video.Renderer({
	canvas: document.querySelector("canvas") ?? undefined,
	frame,
	display: { width: 1280, height: 720 },
	presentation: { rotation: 0, flip: false },
	backend: "auto", // or "webgpu" or "2d"
});

// Each new frame paints on the next animation frame. The renderer clones what it keeps.
frame.set(decoded);
```

`backend: "auto"` picks the API once per canvas, before touching it, and logs which one it
picked. Every renderer on the page draws through one shared GPU device, probed when first needed
and again only after a failed probe or a loss; closing a renderer releases its canvas and frames
but leaves the device for the others. A lost device is
replaced for every renderer; with no replacement, drawing stops and `out.error` is an
`InvalidStateError` until the `canvas` input gets a fresh canvas. An explicit `"webgpu"` where it
is missing reports a `NotSupportedError`.

The Rust twin is [`moq-video`](https://crates.io/crates/moq-video).
