# `@moq/publish`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Connection } from "@moq/net";
import { Duration } from "@moq/clock";
import { Effect } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Origin } from "@moq/net";
import { Path } from "@moq/net";
import { Readonlys } from "@moq/signals";
import { Root } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { Stats } from "@moq/hang";
import { TextConfig } from "@moq/hang/catalog";
import { Track } from "@moq/net";
import { VideoConfig } from "@moq/hang/catalog";

export class Broadcast {
	constructor(props?: BroadcastProps);
	static readonly CATALOG_TRACK: "catalog.json";
	audio(name: string): Rendition<AudioConfig>;
	readonly catalog: CatalogProducer;
	close(): void;
	readonly in: Readonlys<BroadcastInput>;
	readonly out: Readonlys<BroadcastOutput>;
	text(name: string): Rendition<TextConfig>;
	video(name: string): Rendition<VideoConfig>;
}

export type BroadcastInput = {
	announce: Getter<boolean>;
	display: Getter<undefined | {
		height: number;
		width: number;
	}>;
	echoPath: Getter<Path.Relative | undefined>;
	enabled: Getter<boolean>;
	flip: Getter<boolean>;
	maxAge: Getter<Duration | null | undefined>;
	name: Getter<Path.Valid>;
	onDemand: Getter<OnDemand>;
	origin: Getter<Origin.Table | undefined>;
	probe: Getter<Connection.Probe | undefined>;
	rotation: Getter<number>;
	sample: Getter<Connection.Sample | undefined>;
	stats: Getter<boolean>;
	thumbnail?: Getter<boolean>;
	transport?: Getter<Connection.Transport | undefined>;
};

export type BroadcastOutput = {
	active: Getter<import("@moq/net").Broadcast.Producer | undefined>;
	join: Getter<Duration | undefined>;
	renditions?: Getter<ReadonlyMap<string, RenditionInfo>>;
};

export type BroadcastProps = Inputs<BroadcastInput>;

export interface CatalogProducer {
	mutate(fn: (catalog: Root) => void): void;
}

export * as Clock from "@moq/clock";

export interface Fanout<T> {
	subscribe(effect: Effect, queue?: number): ReadableStream<T>;
}

export * as Hang from "@moq/hang";

export type Kind = "audio" | "text" | "video";

export * as Net from "@moq/net";

export type OnDemand = "all" | "off" | "retain";

export class Rendition<Config> {
	close(): void;
	readonly config: Signal<Config | undefined>;
	readonly join: Signal<Duration | undefined>;
	readonly kind: Kind;
	readonly name: string;
	readonly stats: Signal<undefined | {
		bitrate?: null | number | undefined;
		bytes?: number | undefined;
		frames?: number | undefined;
		keyframes?: number | undefined;
		skipped?: number | undefined;
	}>;
	readonly track: Getter<Track.Producer | undefined>;
}

export type RenditionInfo = { [K in Kind]: {
	readonly config: Getter<undefined | {
		audio: AudioConfig;
		text: TextConfig;
		video: VideoConfig;
	}[K]>;
	readonly kind: K;
	readonly name: string;
	readonly stats: Getter<Stats.RenditionInput | undefined>;
} }[Kind];

export * as Signals from "@moq/signals";

export function assets(url: URL | string): void;

export function latestFrame(effect: Effect, frames: Fanout<VideoFrame> | Getter<Fanout<VideoFrame> | undefined>): Getter<VideoFrame | undefined>;
```
