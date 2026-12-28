# `@moq/publish`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Bandwidth } from "@moq/net";
import { Connection } from "@moq/net";
import { Duration } from "@moq/clock";
import { Effect } from "@moq/signals";
import { Getter } from "@moq/signals";
import { GetterInit } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Origin } from "@moq/net";
import { Path } from "@moq/net";
import { Readonlys } from "@moq/signals";
import { Root } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { SignalInputs } from "@moq/signals";
import { Stats } from "@moq/hang";
import { TextConfig } from "@moq/hang/catalog";
import { Track } from "@moq/net";
import { VideoConfig } from "@moq/hang/catalog";

export class Broadcast implements Readonly<BroadcastControls> {
	constructor(props: BroadcastProps);
	static readonly CATALOG_TRACK: "catalog.json";
	readonly announce: Signal<boolean>;
	audio(name: string): Rendition<AudioConfig>;
	readonly catalog: CatalogProducer;
	close(): void;
	readonly echoPath: Signal<Path.Relative | undefined>;
	readonly enabled: Signal<boolean>;
	readonly flip: Signal<boolean>;
	readonly in: Readonlys<BroadcastInput>;
	readonly maxAge: Signal<Duration | null | undefined>;
	readonly name: Signal<Path.Valid>;
	readonly onDemand: Signal<OnDemand>;
	readonly out: Readonlys<BroadcastOutput>;
	readonly stats: Signal<boolean>;
	text(name: string): Rendition<TextConfig>;
	readonly thumbnail: Signal<boolean>;
	video(name: string): Rendition<VideoConfig>;
}

export type BroadcastControls = {
	announce: Signal<boolean>;
	echoPath: Signal<Path.Relative | undefined>;
	enabled: Signal<boolean>;
	flip: Signal<boolean>;
	maxAge: Signal<Duration | null | undefined>;
	name: Signal<Path.Valid>;
	onDemand: Signal<OnDemand>;
	stats: Signal<boolean>;
	thumbnail: Signal<boolean>;
};

export type BroadcastInput = DestinationInput & {
	display: Getter<undefined | {
		height: number;
		width: number;
	}>;
	rotation: Getter<number>;
};

export type BroadcastOutput = {
	active: Getter<import("@moq/net").Broadcast.Producer | undefined>;
	error: Getter<Error | undefined>;
	join: Getter<Duration | undefined>;
	renditions: Getter<ReadonlyMap<string, RenditionInfo>>;
};

export type BroadcastProps = Destination & Inputs<Omit<BroadcastInput, keyof DestinationInput>> & SignalInputs<BroadcastControls>;

export interface CatalogProducer {
	mutate(fn: (catalog: Root) => void): void;
}

export * as Clock from "@moq/clock";

export type Destination = {
	connection: GetterInit<Connection | undefined>;
} & { [K in keyof DestinationInput]?: never } | {
	connection?: never;
	origin: GetterInit<Origin.Table | undefined>;
} & Inputs<Omit<DestinationInput, "origin">>;

export type DestinationInput = {
	bandwidth: Getter<Bandwidth.Handle | undefined>;
	origin: Getter<Origin.Table | undefined>;
	probe: Getter<Connection.Probe | undefined>;
	sample: Getter<Connection.Sample | undefined>;
	transport: Getter<Connection.Transport | undefined>;
};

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
	readonly error: Getter<Error | undefined>;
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
	readonly error: Getter<Error | undefined>;
	readonly kind: K;
	readonly name: string;
	readonly stats: Getter<Stats.RenditionInput | undefined>;
} }[Kind];

export * as Signals from "@moq/signals";

export function assets(url: URL | string): void;

export function latestFrame(effect: Effect, frames: Fanout<VideoFrame> | Getter<Fanout<VideoFrame> | undefined>): Getter<VideoFrame | undefined>;
```
