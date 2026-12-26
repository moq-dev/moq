# `@moq/watch`

```ts
import { Bandwidth } from "@moq/net";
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
import { Wall } from "@moq/clock";

export class Broadcast {
	constructor(props?: BroadcastProps);
	close(): void;
	readonly in: Readonlys<BroadcastInput>;
	include(effect: Effect, id: string): Broadcast;
	readonly out: Readonlys<BroadcastOutput>;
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
	seek(timestamp: Duration | Wall): void;
	readonly sync: Sync;
	readonly text: Text.Source;
	readonly textRenderer: Text.Renderer;
	readonly video: Video.Decoder;
}

export type PlayerInput = {
	archive?: Getter<Path.Valid | undefined>;
	audio: {
		muted: Getter<boolean>;
		pan?: Getter<number | undefined>;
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
	broadcast?: Getter<Broadcast>;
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

export function assets(url: URL | string): void;

export function latestFrame(effect: Effect, frames: Getter<Fanout<VideoFrame> | undefined> | Fanout<VideoFrame>): Getter<VideoFrame | undefined>;

export function toHang(msf: Catalog, base?: Path.Valid): Root;
```
