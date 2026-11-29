# `@moq/video`

```ts
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";

export type Backend = "auto" | "webgpu" | "2d";

export type Canvas = HTMLCanvasElement | OffscreenCanvas;

export type Dimensions = {
	height: number;
	width: number;
};

export type Presentation = {
	flip?: boolean;
	interlaced?: boolean;
	rotation?: number;
};

export class Renderer {
	constructor(props?: RendererProps);
	close(): void;
	readonly in: Readonlys<RendererInput>;
	readonly out: Readonlys<RendererOutput>;
}

export type RendererInput = {
	backend: Getter<Backend>;
	canvas: Getter<Canvas | undefined>;
	display: Getter<Dimensions | undefined>;
	frame: Getter<VideoFrame | undefined>;
	presentation: Getter<Presentation | undefined>;
};

export type RendererOutput = {
	error: Getter<Error | undefined>;
	frame: Getter<VideoFrame | undefined>;
};

export type RendererProps = Inputs<RendererInput>;

export function rotateDimensions(dimensions: Dimensions, rotation?: number): Dimensions;
```
