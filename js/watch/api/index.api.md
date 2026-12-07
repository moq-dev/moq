# `@moq/watch`

```ts
import { Catalog } from "@moq/msf";

export namespace Audio {
	export class Decoder {
		constructor(props: Audio.DecoderProps);
		close(): void;
		readonly in: Signals.Readonlys<Audio.DecoderInput>;
		readonly out: Signals.Readonlys<Audio.DecoderOutput>;
		reset(): void;
		readonly source: Audio.Source;
		readonly sync: Sync;
	}
	export type DecoderInput = {
		enabled: Signals.Getter<boolean>;
		priority: Signals.Getter<number>;
	};
	export type DecoderOutput = {
		buffered: Signals.Getter<BufferedRanges>;
		context: Signals.Getter<AudioContext | undefined>;
		ended: Signals.Getter<boolean>;
		error: Signals.Getter<Error | undefined>;
		root: Signals.Getter<AudioNode | undefined>;
		sampleRate: Signals.Getter<number | undefined>;
		stalled: Signals.Getter<boolean>;
		stats: Signals.Getter<Audio.Stats | undefined>;
		timestamp: Signals.Getter<Clock.Duration | undefined>;
	};
	export type DecoderProps = Signals.Inputs<Audio.DecoderInput> & {
		source: Audio.Source;
		sync: Sync;
	};
	export class Emitter {
		constructor(props: Audio.EmitterProps);
		close(): void;
		readonly decoder: Audio.Decoder;
		readonly in: Signals.Readonlys<Audio.EmitterInput>;
		readonly out: Signals.Readonlys<Audio.EmitterOutput>;
	}
	export type EmitterInput = {
		muted: Signals.Getter<boolean>;
		paused: Signals.Getter<boolean>;
		volume: Signals.Getter<number>;
	};
	export type EmitterOutput = {
		enabled: Signals.Getter<boolean>;
	};
	export type EmitterProps = Signals.Inputs<Audio.EmitterInput> & {
		decoder: Audio.Decoder;
	};
	export class Source {
		constructor(props?: Audio.SourceProps);
		close(): void;
		readonly in: Signals.Readonlys<Audio.SourceInput>;
		readonly out: Signals.Readonlys<Audio.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Signals.Getter<Broadcast | undefined>;
		target: Signals.Getter<Audio.Target | undefined>;
	};
	export type SourceOutput = {
		available: Signals.Getter<Record<string, Hang.Catalog.AudioConfig>>;
		catalog: Signals.Getter<Hang.Catalog.Audio | undefined>;
		config: Signals.Getter<Hang.Catalog.AudioConfig | undefined>;
		error: Signals.Getter<Error | undefined>;
		track: Signals.Getter<string | undefined>;
	};
	export type SourceProps = Signals.Inputs<Audio.SourceInput>;
	export interface Stats {
		accelerated: Clock.Duration;
		arrival?: {
			timestamp: Clock.Duration;
			wall: Clock.Wall;
		};
		bytes: number;
		errors: number;
		frames: number;
		late: number;
		skips: number;
		stalled: Clock.Duration;
		stalls: number;
		trimmed: Clock.Duration;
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
	readonly in: Signals.Readonlys<BroadcastInput>;
	include(effect: Signals.Effect, id: string): Broadcast;
	readonly out: Signals.Readonlys<BroadcastOutput>;
}

export type BroadcastInput = {
	catalog: Signals.Getter<Hang.Catalog.Root | undefined>;
	catalogFormat: Signals.Getter<CatalogFormat | undefined>;
	enabled: Signals.Getter<boolean>;
	follow: Signals.Getter<boolean>;
	name: Signals.Getter<Net.Path.Valid>;
	origin: Signals.Getter<Net.Origin.Reader | undefined>;
};

export type BroadcastOutput = {
	active: Signals.Getter<Net.Broadcast.Consumer | undefined>;
	catalog: Signals.Getter<Hang.Catalog.Root | undefined>;
	error: Signals.Getter<Error | undefined>;
	status: Signals.Getter<Status>;
};

export type BroadcastProps = Signals.Inputs<BroadcastInput>;

export { BufferedRange } from "@moq/hang/container";

export { BufferedRanges } from "@moq/hang/container";

export const CATALOG_FORMATS: readonly ["hang", "msf", "manual"];

export type CatalogFormat = typeof CATALOG_FORMATS[number];

export * as Clock from "@moq/clock";

export type Delay = Clock.Duration | "auto" | "instant";

export * as Hang from "@moq/hang";

export * as Net from "@moq/net";

export class Player {
	constructor(props?: PlayerProps);
	readonly audio: Audio.Decoder;
	readonly broadcast: Broadcast;
	close(): void;
	readonly emitter: Audio.Emitter;
	readonly in: Signals.Readonlys<Omit<PlayerInput, "audio" | "text" | "video" | "viewer">> & { readonly [K in "audio" | "text" | "video" | "viewer"]: Signals.Readonlys<PlayerInput[K]> };
	readonly renderer: Video.Renderer;
	reset(): void;
	readonly sync: Sync;
	readonly text: Text.Source;
	readonly textRenderer: Text.Renderer;
	readonly video: Video.Decoder;
}

export type PlayerInput = {
	audio: {
		muted: Signals.Getter<boolean>;
		priority: Signals.Getter<number>;
		target: Signals.Getter<Audio.Target | undefined>;
		volume: Signals.Getter<number>;
	};
	catalog: Signals.Getter<Hang.Catalog.Root | undefined>;
	catalogFormat: Signals.Getter<CatalogFormat | undefined>;
	delay: Signals.Getter<Delay>;
	enabled: Signals.Getter<boolean>;
	follow: Signals.Getter<boolean>;
	lookahead: Signals.Getter<Clock.Duration>;
	name: Signals.Getter<Net.Path.Valid>;
	origin: Signals.Getter<Net.Origin.Reader | undefined>;
	paused: Signals.Getter<boolean>;
	stretch: Signals.Getter<Clock.Duration>;
	text: {
		container: Signals.Getter<HTMLElement | undefined>;
		target: Signals.Getter<string | undefined>;
	};
	timeline: Signals.Getter<Timeline | undefined>;
	video: {
		backend: Signals.Getter<Video.Backend>;
		canvas: Signals.Getter<Video.Canvas | undefined>;
		priority: Signals.Getter<number>;
		target: Signals.Getter<Video.Target | undefined>;
		visible: Signals.Getter<Video.Visible>;
	};
	viewer: {
		max: Signals.Getter<number | undefined>;
		viewers: Signals.Getter<Pick<Net.Bandwidth.Viewers, "watch"> | undefined>;
	};
};

export type PlayerProps = Signals.Inputs<Omit<PlayerInput, "audio" | "text" | "video" | "viewer">> & { [K in "audio" | "text" | "video" | "viewer"]?: Signals.Inputs<PlayerInput[K]> };

export * as Signals from "@moq/signals";

export type Status = "connecting" | "error" | "live" | "loading" | "offline" | "unsupported";

export class Sync {
	constructor(props?: SyncProps);
	close(): void;
	readonly in: Signals.Readonlys<SyncInput>;
	now(): Clock.Duration | undefined;
	readonly out: Signals.Readonlys<SyncOutput>;
	reset(): void;
}

export type SyncInput = {
	clock: Signals.Getter<Hang.Catalog.Clock | null | undefined>;
	delay: Signals.Getter<Delay>;
	lookahead: Signals.Getter<Clock.Duration>;
	stretch: Signals.Getter<Clock.Duration>;
	timeline: Signals.Getter<Timeline | undefined>;
};

export type SyncOutput = {
	buffered: Signals.Getter<boolean>;
	delay: Signals.Getter<Clock.Duration>;
	instant: Signals.Getter<boolean>;
	maxDelay: Signals.Getter<Clock.Duration>;
	timeline: Signals.Getter<TimelineState>;
	timestamp: Signals.Getter<Clock.Duration | undefined>;
};

export type SyncProps = Signals.Inputs<SyncInput>;

export namespace Text {
	export class Renderer {
		constructor(props: Text.RendererProps);
		close(): void;
		readonly in: Signals.Readonlys<Text.RendererInput>;
		readonly source: Text.Source;
		readonly sync: Sync;
	}
	export type RendererInput = {
		container: Signals.Getter<HTMLElement | undefined>;
		enabled: Signals.Getter<boolean>;
	};
	export type RendererProps = Signals.Inputs<Text.RendererInput> & {
		source: Text.Source;
		sync: Sync;
	};
	export class Source {
		constructor(props?: Text.SourceProps);
		close(): void;
		readonly in: Signals.Readonlys<Text.SourceInput>;
		readonly out: Signals.Readonlys<Text.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Signals.Getter<Broadcast | undefined>;
		target: Signals.Getter<string | undefined>;
	};
	export type SourceOutput = {
		available: Signals.Getter<Record<string, Hang.Catalog.TextConfig>>;
		catalog: Signals.Getter<Hang.Catalog.Text | undefined>;
		config: Signals.Getter<Hang.Catalog.TextConfig | undefined>;
		track: Signals.Getter<string | undefined>;
	};
	export type SourceProps = Signals.Inputs<Text.SourceInput>;
	export function renderable(config: Hang.Catalog.TextConfig): boolean;
}

export class Timeline {
	constructor(props?: TimelineProps);
	close(): void;
	readonly in: Signals.Readonlys<TimelineInput>;
}

export type TimelineDelay = Clock.Duration | "auto";

export type TimelineInput = {
	cap: Signals.Getter<Clock.Duration>;
	delay: Signals.Getter<TimelineDelay>;
};

export type TimelineProps = Signals.Inputs<TimelineInput>;

export type TimelineState = {
	error?: Error;
	kind: "apart";
} | {
	kind: "joined";
} | {
	kind: "none";
};

export namespace Video {
	export type Backend = "2d" | "auto" | "webgpu";
	export type Canvas = HTMLCanvasElement | OffscreenCanvas;
	export class Decoder {
		constructor(props: Video.DecoderProps);
		close(): void;
		readonly in: Signals.Readonlys<Video.DecoderInput>;
		readonly out: Signals.Readonlys<Video.DecoderOutput>;
		readonly source: Video.Source;
		readonly sync: Sync;
	}
	export type DecoderInput = {
		enabled: Signals.Getter<boolean>;
		priority: Signals.Getter<number>;
	};
	export type DecoderOutput = {
		buffered: Signals.Getter<BufferedRanges>;
		display: Signals.Getter<undefined | {
			height: number;
			width: number;
		}>;
		ended: Signals.Getter<boolean>;
		error: Signals.Getter<Error | undefined>;
		stalled: Signals.Getter<boolean>;
		stats: Signals.Getter<Video.Stats | undefined>;
		timestamp: Signals.Getter<Clock.Duration | undefined>;
	};
	export type DecoderProps = Signals.Inputs<Video.DecoderInput> & {
		source: Video.Source;
		sync: Sync;
	};
	export class Renderer {
		constructor(props: Video.RendererProps);
		close(): void;
		readonly decoder: Video.Decoder;
		readonly in: Signals.Readonlys<Video.RendererInput>;
		readonly out: Signals.Readonlys<Video.RendererOutput>;
	}
	export type RendererInput = {
		backend: Signals.Getter<Video.Backend>;
		canvas: Signals.Getter<Video.Canvas | undefined>;
		visible: Signals.Getter<Video.Visible>;
	};
	export type RendererOutput = {
		error: Signals.Getter<Error | undefined>;
		timestamp: Signals.Getter<Clock.Duration | undefined>;
		visible: Signals.Getter<boolean>;
	};
	export type RendererProps = Signals.Inputs<Video.RendererInput> & {
		decoder: Video.Decoder;
	};
	export class Source {
		constructor(props?: Video.SourceProps);
		close(): void;
		readonly in: Signals.Readonlys<Video.SourceInput>;
		readonly out: Signals.Readonlys<Video.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Signals.Getter<Broadcast | undefined>;
		rate: Signals.Getter<number | undefined>;
		target: Signals.Getter<Video.Target | undefined>;
	};
	export type SourceOutput = {
		available: Signals.Getter<Record<string, Hang.Catalog.VideoConfig>>;
		catalog: Signals.Getter<Hang.Catalog.Video | undefined>;
		config: Signals.Getter<Hang.Catalog.VideoConfig | undefined>;
		error: Signals.Getter<Error | undefined>;
		track: Signals.Getter<string | undefined>;
	};
	export type SourceProps = Signals.Inputs<Video.SourceInput>;
	export interface Stats {
		arrival?: {
			timestamp: Clock.Duration;
			wall: Clock.Wall;
		};
		bytes: number;
		errors: number;
		frames: number;
		late: number;
		stalled: Clock.Duration;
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

export function toHang(msf: Catalog, base?: Net.Path.Valid): Hang.Catalog.Root;
```
