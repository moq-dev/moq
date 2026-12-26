# `@moq/publish` `Preview`

```ts
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";

export namespace Preview {
	export type Backend = "2d" | "auto" | "webgpu";
	export type Canvas = HTMLCanvasElement | OffscreenCanvas;
	export type Mode = "encoded" | "none" | "source";
	export class Renderer {
		constructor(props?: Preview.RendererProps);
		close(): void;
		readonly in: Readonlys<Preview.RendererInput>;
		readonly out: Readonlys<Preview.RendererOutput>;
	}
	export type RendererInput = {
		backend: Getter<Preview.Backend>;
		canvas: Getter<Preview.Canvas | undefined>;
		display: Getter<undefined | {
			height: number;
			width: number;
		}>;
		enabled: Getter<boolean>;
		encoder: Getter<Video.Encoder | undefined>;
		flip: Getter<boolean>;
		frames: Getter<Fanout<VideoFrame> | undefined>;
		mode: Getter<Preview.Mode>;
		rotation: Getter<number>;
	};
	export type RendererOutput = {
		error: Getter<Error | undefined>;
	};
	export type RendererProps = Inputs<Preview.RendererInput>;
}
```
