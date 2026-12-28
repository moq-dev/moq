# `@moq/watch` `Video`

```ts
import { BufferedRanges } from "@moq/hang/container";
import { Duration } from "@moq/clock";
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";
import { VideoConfig } from "@moq/hang/catalog";
import { Wall } from "@moq/clock";

export namespace Video {
	export type Backend = "2d" | "auto" | "webgpu";
	export type Canvas = HTMLCanvasElement | OffscreenCanvas;
	export class Decoder {
		constructor(props: Video.DecoderProps);
		close(): void;
		readonly frames: Fanout<VideoFrame>;
		readonly in: Readonlys<Video.DecoderInput>;
		readonly out: Readonlys<Video.DecoderOutput>;
		readonly source: Video.Source;
		readonly sync: Sync;
	}
	export type DecoderInput = {
		enabled: Getter<boolean>;
		priority: Getter<number>;
	};
	export type DecoderOutput = {
		buffered: Getter<BufferedRanges>;
		display: Getter<undefined | {
			height: number;
			width: number;
		}>;
		ended: Getter<boolean>;
		error: Getter<Error | undefined>;
		stalled: Getter<boolean>;
		stats: Getter<Video.Stats | undefined>;
		timestamp: Getter<Duration | undefined>;
	};
	export type DecoderProps = Inputs<Video.DecoderInput> & {
		source: Video.Source;
		sync: Sync;
	};
	export class Renderer {
		constructor(props: Video.RendererProps);
		close(): void;
		readonly decoder: Video.Decoder;
		readonly in: Readonlys<Video.RendererInput>;
		readonly out: Readonlys<Video.RendererOutput>;
	}
	export type RendererInput = {
		backend: Getter<Video.Backend>;
		canvas: Getter<Video.Canvas | undefined>;
		visible: Getter<Video.Visible>;
	};
	export type RendererOutput = {
		error: Getter<Error | undefined>;
		timestamp: Getter<Duration | undefined>;
		visible: Getter<boolean>;
	};
	export type RendererProps = Inputs<Video.RendererInput> & {
		decoder: Video.Decoder;
	};
	export class Source {
		constructor(props?: Video.SourceProps);
		close(): void;
		readonly in: Readonlys<Video.SourceInput>;
		readonly out: Readonlys<Video.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Getter<BroadcastReader | undefined>;
		rate: Getter<number | undefined>;
		target: Getter<Video.Target | undefined>;
	};
	export type SourceOutput = {
		available: Getter<Record<string, VideoConfig>>;
		catalog: Getter<import("@moq/hang/catalog").Video | undefined>;
		config: Getter<VideoConfig | undefined>;
		error: Getter<Error | undefined>;
		track: Getter<string | undefined>;
	};
	export type SourceProps = Inputs<Video.SourceInput>;
	export interface Stats {
		arrival?: {
			timestamp: Duration;
			wall: Wall;
		};
		bytes: number;
		errors: number;
		frames: number;
		late: number;
		stalled: Duration;
		stalls: number;
	}
	export type Target = {
		bitrate?: number;
		height?: number;
		name?: string;
		pixels?: number;
		width?: number;
	};
	export type Visible = "always" | "never" | string & {};
}
```
