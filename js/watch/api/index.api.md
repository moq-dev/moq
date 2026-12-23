# `@moq/watch`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Bandwidth } from "@moq/net";
import { BufferedRanges } from "@moq/hang/container";
import { Catalog } from "@moq/msf";
import { Duration } from "@moq/clock";
import { Echo } from "@moq/hang";
import { Effect } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Origin } from "@moq/net";
import { Path } from "@moq/net";
import { Readonlys } from "@moq/signals";
import { Root } from "@moq/hang/catalog";
import { TextConfig } from "@moq/hang/catalog";
import { ThumbnailBox } from "@moq/hang/catalog";
import { ThumbnailConfig } from "@moq/hang/catalog";
import { VideoConfig } from "@moq/hang/catalog";
import { Wall } from "@moq/clock";

export namespace Audio {
	export class Decoder {
		constructor(props: Audio.DecoderProps);
		close(): void;
		readonly in: Readonlys<Audio.DecoderInput>;
		readonly out: Readonlys<Audio.DecoderOutput>;
		reset(): void;
		readonly source: Audio.Source;
		readonly sync: Sync;
	}
	export type DecoderInput = {
		enabled: Getter<boolean>;
		priority: Getter<number>;
	};
	export type DecoderOutput = {
		buffered: Getter<BufferedRanges>;
		context: Getter<AudioContext | undefined>;
		ended: Getter<boolean>;
		error: Getter<Error | undefined>;
		jitter?: Getter<Duration | undefined>;
		root: Getter<AudioNode | undefined>;
		sampleRate: Getter<number | undefined>;
		stalled: Getter<boolean>;
		stats: Getter<Audio.Stats | undefined>;
		timestamp: Getter<Duration | undefined>;
	};
	export type DecoderProps = Inputs<Audio.DecoderInput> & {
		source: Audio.Source;
		sync: Sync;
	};
	export class Emitter {
		constructor(props: Audio.EmitterProps);
		close(): void;
		readonly decoder: Audio.Decoder;
		readonly in: Readonlys<Audio.EmitterInput>;
		readonly out: Readonlys<Audio.EmitterOutput>;
	}
	export type EmitterInput = {
		muted: Getter<boolean>;
		paused: Getter<boolean>;
		volume: Getter<number>;
	};
	export type EmitterOutput = {
		enabled: Getter<boolean>;
	};
	export type EmitterProps = Inputs<Audio.EmitterInput> & {
		decoder: Audio.Decoder;
	};
	export class Source {
		constructor(props?: Audio.SourceProps);
		close(): void;
		readonly in: Readonlys<Audio.SourceInput>;
		readonly out: Readonlys<Audio.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Getter<Broadcast | undefined>;
		target: Getter<Audio.Target | undefined>;
	};
	export type SourceOutput = {
		available: Getter<Record<string, AudioConfig>>;
		catalog: Getter<import("@moq/hang/catalog").Audio | undefined>;
		config: Getter<AudioConfig | undefined>;
		error: Getter<Error | undefined>;
		track: Getter<string | undefined>;
	};
	export type SourceProps = Inputs<Audio.SourceInput>;
	export interface Stats {
		accelerated: Duration;
		arrival?: {
			timestamp: Duration;
			wall: Wall;
		};
		bytes: number;
		errors: number;
		frames: number;
		late: number;
		skips: number;
		stalled: Duration;
		stalls: number;
		trimmed: Duration;
		underruns: number;
	}
	export type Target = {
		lang?: string;
		name?: string;
	};
}

export class Broadcast {
	constructor(props?: BroadcastProps);
	close(): void;
	readonly in: Readonlys<BroadcastInput>;
	include(effect: Effect, id: string): Broadcast;
	readonly out: Readonlys<BroadcastOutput>;
	relativeBroadcast(effect: Effect, rel: Path.Relative | undefined): import("@moq/net").Broadcast.Consumer | undefined;
}

export type BroadcastInput = {
	catalog: Getter<Root | undefined>;
	catalogFormat: Getter<CatalogFormat | undefined>;
	enabled: Getter<boolean>;
	follow: Getter<boolean>;
	name: Getter<Path.Valid>;
	origin: Getter<Origin.Reader | undefined>;
};

export type BroadcastOutput = {
	active: Getter<import("@moq/net").Broadcast.Consumer | undefined>;
	catalog: Getter<Root | undefined>;
	error: Getter<Error | undefined>;
	status: Getter<Status>;
};

export type BroadcastProps = Inputs<BroadcastInput>;

export { BufferedRange } from "@moq/hang/container";

export { BufferedRanges } from "@moq/hang/container";

export const CATALOG_FORMATS: readonly ["hang", "msf", "manual"];

export type CatalogFormat = typeof CATALOG_FORMATS[number];

export * as Clock from "@moq/clock";

export type Delay = Duration | "auto" | "instant";

export interface Fanout<T> {
	subscribe(effect: Effect, queue?: number): ReadableStream<T>;
}

export * as Hang from "@moq/hang";

export type Mode = "dvr" | "live";

export * as Msf from "@moq/msf";

export * as Net from "@moq/net";

export class Player {
	constructor(props?: PlayerProps);
	readonly audio: Audio.Decoder;
	readonly broadcast: Broadcast;
	close(): void;
	readonly emitter: Audio.Emitter;
	feedback(): Record<string, Echo.RenditionInput>;
	readonly in: Readonlys<Omit<PlayerInput, "audio" | "text" | "video" | "viewer">> & { readonly [K in "audio" | "text" | "video" | "viewer"]: Readonlys<PlayerInput[K]> };
	readonly out: Readonlys<PlayerOutput>;
	readonly renderer: Video.Renderer;
	reset(): void;
	seek(timestamp: Duration): void;
	readonly sync: Sync;
	readonly text: Text.Source;
	readonly textRenderer: Text.Renderer;
	readonly video: Video.Decoder;
}

export type PlayerInput = {
	audio: {
		muted: Getter<boolean>;
		priority: Getter<number>;
		target: Getter<Audio.Target | undefined>;
		volume: Getter<number>;
	};
	catalog: Getter<Root | undefined>;
	catalogFormat: Getter<CatalogFormat | undefined>;
	delay: Getter<Delay>;
	enabled: Getter<boolean>;
	follow: Getter<boolean>;
	lookahead: Getter<Duration>;
	mode?: Getter<Mode>;
	name: Getter<Path.Valid>;
	origin: Getter<Origin.Reader | undefined>;
	paused: Getter<boolean>;
	speed?: Getter<number>;
	stretch: Getter<Duration>;
	text: {
		container: Getter<HTMLElement | undefined>;
		target: Getter<string | undefined>;
	};
	video: {
		backend: Getter<Video.Backend>;
		canvas: Getter<Video.Canvas | undefined>;
		priority: Getter<number>;
		target: Getter<Video.Target | undefined>;
		visible: Getter<Video.Visible>;
	};
	viewer: {
		max: Getter<number | undefined>;
		viewers: Getter<Pick<Bandwidth.Viewers, "watch"> | undefined>;
	};
};

export type PlayerOutput = {
	grant: Getter<number | undefined>;
};

export type PlayerProps = Inputs<Omit<PlayerInput, "audio" | "text" | "video" | "viewer">> & { [K in "audio" | "text" | "video" | "viewer"]?: Inputs<PlayerInput[K]> };

export * as Signals from "@moq/signals";

export type Status = "connecting" | "error" | "live" | "loading" | "offline" | "unsupported";

export class Sync {
	constructor(props?: SyncProps);
	close(): void;
	readonly in: Readonlys<SyncInput>;
	now(): Duration | undefined;
	readonly out: Readonlys<SyncOutput>;
	reset(): void;
	seek(timestamp: Duration): void;
	wait(timestamp: Duration, signal?: AbortSignal): Promise<boolean>;
}

export type SyncInput = {
	delay: Getter<Delay>;
	lookahead: Getter<Duration>;
	mode?: Getter<Mode>;
	stretch: Getter<Duration>;
};

export type SyncOutput = {
	buffered: Getter<boolean>;
	delay: Getter<Duration>;
	instant: Getter<boolean>;
	maxDelay: Getter<Duration>;
	timestamp: Getter<Duration | undefined>;
};

export type SyncProps = Inputs<SyncInput>;

export namespace Text {
	export class Renderer {
		constructor(props: Text.RendererProps);
		close(): void;
		readonly in: Readonlys<Text.RendererInput>;
		readonly source: Text.Source;
		readonly sync: Sync;
	}
	export type RendererInput = {
		container: Getter<HTMLElement | undefined>;
		enabled: Getter<boolean>;
	};
	export type RendererProps = Inputs<Text.RendererInput> & {
		source: Text.Source;
		sync: Sync;
	};
	export class Source {
		constructor(props?: Text.SourceProps);
		close(): void;
		readonly in: Readonlys<Text.SourceInput>;
		readonly out: Readonlys<Text.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Getter<Broadcast | undefined>;
		target: Getter<string | undefined>;
	};
	export type SourceOutput = {
		available: Getter<Record<string, TextConfig>>;
		catalog: Getter<import("@moq/hang/catalog").Text | undefined>;
		config: Getter<TextConfig | undefined>;
		track: Getter<string | undefined>;
	};
	export type SourceProps = Inputs<Text.SourceInput>;
	export function renderable(config: TextConfig): boolean;
}

export namespace Thumbnail {
	export class Reader {
		constructor(props: Thumbnail.ReaderProps);
		close(): void;
		readonly in: Readonlys<Thumbnail.ReaderInput>;
		readonly out: Readonlys<Thumbnail.ReaderOutput>;
		readonly source: Thumbnail.Source;
	}
	export type ReaderInput = {
		enabled: Getter<boolean>;
	};
	export type ReaderOutput = {
		error: Getter<Error | undefined>;
		image: Getter<Blob | undefined>;
	};
	export type ReaderProps = Inputs<Thumbnail.ReaderInput> & {
		source: Thumbnail.Source;
	};
	export class Source {
		constructor(props?: Thumbnail.SourceProps);
		close(): void;
		readonly in: Readonlys<Thumbnail.SourceInput>;
		readonly out: Readonlys<Thumbnail.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Getter<Broadcast | undefined>;
		target: Getter<ThumbnailBox | undefined>;
	};
	export type SourceOutput = {
		available: Getter<Record<string, ThumbnailConfig>>;
		catalog: Getter<import("@moq/hang/catalog").Thumbnail | undefined>;
		config: Getter<ThumbnailConfig | undefined>;
		error: Getter<Error | undefined>;
		track: Getter<string | undefined>;
	};
	export type SourceProps = Inputs<Thumbnail.SourceInput>;
}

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
		broadcast: Getter<Broadcast | undefined>;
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

export function assets(url: URL | string): void;

export function latestFrame(effect: Effect, frames: Getter<Fanout<VideoFrame> | undefined> | Fanout<VideoFrame>): Getter<VideoFrame | undefined>;

export function toHang(msf: Catalog, base?: Path.Valid): Root;
```
