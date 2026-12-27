# @moq/browser

[@moq/watch](../watch) and [@moq/publish](../publish) bundle this private workspace package's
code, styles and declarations into their builds. The root entry provides self-hosted assets,
the LGPL libav WebCodecs polyfill, Web Audio gesture handling and engine detection.

Import the UI and video subpaths directly to keep libav and `@moq/hang` out of their import graphs.
`@moq/browser/ui` provides the support banner, control buttons, stats cards, graphs and formatters.
Use `@moq/browser/ui/dom` for just the DOM helpers and `@moq/browser/ui/stats.css` for card styles.

## Video

Draw Media over QUIC video frames into a canvas through WebGPU where the browser supports external
textures, with a Canvas2D fallback elsewhere. The renderer is shared by `@moq/watch` and the
`@moq/publish` preview.

```ts
import * as Video from "@moq/browser/video";
import { Signal } from "@moq/signals";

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

`backend: "auto"` picks the API once per canvas, before touching it. Every renderer on the page
draws through one shared GPU device, probed when first needed and again after a failed probe or a
loss. Closing a renderer releases its canvas and frames but leaves the device for other renderers.
Each bundle compiles its own pipeline so different versions can use different shaders.

If a lost device cannot be replaced, `out.error` reports an `InvalidStateError` until the
`canvas` input gets a fresh canvas. An explicit `"webgpu"` where WebGPU is unavailable reports
a `NotSupportedError`. The Rust counterpart is [`moq-video`](https://crates.io/crates/moq-video).

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](../../LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](../../LICENSE-MIT) or http://opensource.org/licenses/MIT)
