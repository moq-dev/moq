# `@moq/watch`

```ts
import { Bandwidth } from "@moq/net";
import { Catalog } from "@moq/msf";
import { Connection } from "@moq/net";
import { Duration } from "@moq/clock";
import { Echo } from "@moq/hang";
import { Effect } from "@moq/signals";
import { Getter } from "@moq/signals";
import { GetterInit } from "@moq/signals";
import { Health } from "@moq/hang";
import { Inputs } from "@moq/signals";
import { Origin } from "@moq/net";
import { Path } from "@moq/net";
import { Readonlys } from "@moq/signals";
import { Root } from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { SignalInputs } from "@moq/signals";
import { Wall } from "@moq/clock";

export class Broadcast extends BroadcastReader implements Readonly<BroadcastControls> {
	constructor(props: BroadcastProps);
	readonly catalog: Signal<Root | undefined>;
	readonly catalogFormat: Signal<CatalogFormat | undefined>;
	readonly enabled: Signal<boolean>;
	readonly follow: Signal<boolean>;
	readonly name: Signal<Path.Valid>;
}

export type BroadcastControls = {
	catalog: Signal<Root | undefined>;
	catalogFormat: Signal<CatalogFormat | undefined>;
	enabled: Signal<boolean>;
	follow: Signal<boolean>;
	name: Signal<Path.Valid>;
};

export type BroadcastInput = {
	broadcast: Getter<import("@moq/net").Broadcast.Consumer | undefined>;
	origin: Getter<Origin.Reader | undefined>;
};

export type BroadcastOutput = {
	active: Getter<import("@moq/net").Broadcast.Consumer | undefined>;
	catalog: Getter<Root | undefined>;
	error: Getter<Error | undefined>;
	status: Getter<Status>;
};

export type BroadcastProps = (FromBroadcast & SignalInputs<Omit<BroadcastControls, "follow" | "name">> & {
	follow?: never;
	name?: never;
} | (FromConnection | FromOrigin) & SignalInputs<BroadcastControls>) & {};

export class BroadcastReader {
	protected constructor(wiring?: never);
	close(): void;
	readonly enabled: Getter<boolean>;
	readonly in: Readonlys<BroadcastInput>;
	include(effect: Effect, id: string): BroadcastReader;
	readonly out: Readonlys<BroadcastOutput>;
	readonly path: Getter<Path.Valid>;
}

export { BufferedRange } from "@moq/hang/container";

export { BufferedRanges } from "@moq/hang/container";

export const CATALOG_FORMATS: readonly ["hang", "msf", "manual"];

export type CatalogFormat = typeof CATALOG_FORMATS[number];

export * as Clock from "@moq/clock";

export type Delay = Duration | "auto" | "instant" | {
	max?: Duration;
	min?: Duration;
};

export interface Fanout<T> {
	subscribe(effect: Effect, queue?: number): ReadableStream<T>;
}

export type FromBroadcast = {
	broadcast: GetterInit<import("@moq/net").Broadcast.Consumer | undefined>;
	connection?: never;
	origin?: never;
};

export type FromConnection = {
	broadcast?: never;
	connection: GetterInit<Connection | undefined>;
	origin?: never;
};

export type FromOrigin = {
	broadcast?: never;
	connection?: never;
	origin: GetterInit<Origin.Reader | undefined>;
};

export * as Hang from "@moq/hang";

export type Mode = "dvr" | "live";

export * as Msf from "@moq/msf";

export * as Net from "@moq/net";

export class Player {
	constructor(props: PlayerProps);
	readonly audio: Audio.Decoder;
	readonly broadcast: Broadcast;
	close(): void;
	readonly controls: Readonly<PlayerControls>;
	readonly emitter: Audio.Emitter;
	feedback(): Record<string, Echo.RenditionInput>;
	readonly in: Readonlys<PlayerInput>;
	readonly out: Readonlys<PlayerOutput>;
	readonly renderer: Video.Renderer;
	reset(): void;
	seek(timestamp: Duration | Wall): void;
	readonly sync: Sync;
	readonly text: Text.Source;
	readonly textRenderer: Text.Renderer;
	readonly video: Video.Decoder;
}

export type PlayerAudio = {
	muted: Signal<boolean>;
	pan: Signal<number | undefined>;
	priority: Signal<number>;
	target: Signal<Audio.Target | undefined>;
	volume: Signal<number>;
};

export type PlayerAudioQuality = {
	acceleratedMs: number;
	bitrateBps?: number;
	bufferedMs: number;
	bytes: number;
	channels?: number;
	codec?: string;
	errors: number;
	frames: number;
	jitterMs?: number;
	late: number;
	rendition?: string;
	sampleRate?: number;
	skips: number;
	stalledMs: number;
	stalls: number;
	trimmedMs: number;
	underruns: number;
};

export type PlayerControls = {
	archive: Signal<Path.Valid | undefined>;
	audio: Readonly<PlayerAudio>;
	catalog: Signal<Root | undefined>;
	catalogFormat: Signal<CatalogFormat | undefined>;
	delay: Signal<Delay>;
	enabled: Signal<boolean>;
	follow: Signal<boolean>;
	lookahead: Signal<Duration>;
	mode: Signal<Mode>;
	name: Signal<Path.Valid>;
	paused: Signal<boolean>;
	speed: Signal<number>;
	stretch: Signal<Duration>;
	text: Readonly<PlayerText>;
	video: Readonly<PlayerVideo>;
	viewer: Readonly<PlayerViewer>;
};

export type PlayerInput = {
	broadcast: Getter<import("@moq/net").Broadcast.Consumer | undefined>;
	connection: Getter<Connection | undefined>;
	origin: Getter<Origin.Reader | undefined>;
	timeline: Getter<Timeline | undefined>;
	viewers: Getter<Viewers | undefined>;
};

export type PlayerOutput = {
	broadcast: Getter<BroadcastReader>;
	grant: Getter<number | undefined>;
	quality: Getter<PlayerQuality>;
	state: Getter<PlayerState>;
};

export type PlayerProps = FromBroadcast & {
	archive?: never;
	follow?: never;
	name?: never;
	viewers?: GetterInit<Viewers | undefined>;
} & Omit<PlayerSettings, "archive" | "follow" | "name"> | FromConnection & {
	viewers?: never;
} & PlayerSettings | FromOrigin & {
	viewers?: GetterInit<Viewers | undefined>;
} & PlayerSettings;

export type PlayerQuality = {
	audio?: PlayerAudioQuality;
	avSkewMs?: number;
	delayMs: number;
	evidence: PlayerQualityEvidence;
	startupMs?: number;
	transport?: {
		estimatedRecvBps?: number;
		grantBps?: number;
		rttMs?: number;
		transport?: Connection.Transport;
	};
	verdict: Health.Verdict;
	video?: PlayerVideoQuality;
};

export type PlayerQualityEvidence = {
	renditions: Record<string, Health.Evidence[]>;
	transport: Health.Evidence[];
};

export type PlayerSecondaryError = {
	codecs?: string[];
	kind: "failed" | "unsupported";
	message: string;
	source: "audio" | "video";
};

export type PlayerSettings = SignalInputs<Omit<PlayerControls, "audio" | "text" | "video" | "viewer">> & { [K in "audio" | "text" | "video" | "viewer"]?: SignalInputs<PlayerControls[K]> } & {
	timeline?: GetterInit<Timeline | undefined>;
};

export type PlayerState = {
	audioBlocked: boolean;
	cause?: "decoder" | "evicted" | "network";
	kind: "buffering";
	live: boolean;
	secondaryError?: PlayerSecondaryError;
	videoHidden?: "offscreen" | "tab";
} | {
	kind: "connecting";
	paused: boolean;
	retry?: {
		message: string;
	};
} | {
	kind: "failed";
	message: string;
	paused: boolean;
	source: "audio" | "broadcast" | "catalog" | "connection" | "renderer" | "video";
} | {
	kind: "idle";
	paused: boolean;
	reason: "disabled" | "no-url";
} | {
	kind: "loading";
	paused: boolean;
} | {
	kind: "offline";
	paused: boolean;
} | {
	kind: "paused";
	live: boolean;
	secondaryError?: PlayerSecondaryError;
} | {
	audioBlocked: boolean;
	kind: "playing";
	live: boolean;
	secondaryError?: PlayerSecondaryError;
	videoHidden?: "offscreen" | "tab";
} | {
	codecs?: string[];
	kind: "unsupported";
	message: string;
	paused: boolean;
	reason: "audio" | "catalog" | "video";
};

export type PlayerText = {
	container: Signal<HTMLElement | undefined>;
	target: Signal<string | undefined>;
};

export type PlayerVideo = {
	backend: Signal<Video.Backend>;
	canvas: Signal<Video.Canvas | undefined>;
	priority: Signal<number>;
	target: Signal<Video.Target | undefined>;
	visible: Signal<Video.Visible>;
};

export type PlayerVideoQuality = {
	bitrateBps?: number;
	bufferedMs: number;
	bytes: number;
	codec?: string;
	errors: number;
	fps?: number;
	frames: number;
	height?: number;
	late: number;
	rendition?: string;
	stalledMs: number;
	stalls: number;
	width?: number;
};

export type PlayerViewer = {
	max: Signal<number | undefined>;
};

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
	clock: Getter<import("@moq/hang/catalog").Clock | null | undefined>;
	delay: Getter<Delay>;
	lookahead: Getter<Duration>;
	mode: Getter<Mode>;
	stretch: Getter<Duration>;
	timeline: Getter<Timeline | undefined>;
};

export type SyncOutput = {
	buffered: Getter<boolean>;
	delay: Getter<Duration>;
	instant: Getter<boolean>;
	maxDelay: Getter<Duration>;
	timeline: Getter<TimelineState>;
	timestamp: Getter<Duration | undefined>;
};

export type SyncProps = Inputs<SyncInput>;

export class Timeline {
	constructor(props?: TimelineProps);
	close(): void;
	readonly in: Readonlys<TimelineInput>;
}

export type TimelineDelay = Duration | "auto";

export type TimelineInput = {
	cap: Getter<Duration>;
	delay: Getter<TimelineDelay>;
};

export type TimelineProps = Inputs<TimelineInput>;

export type TimelineState = {
	error?: Error;
	kind: "apart";
} | {
	kind: "joined";
} | {
	kind: "none";
};

export type Viewers = Pick<Bandwidth.Viewers, "watch">;

export function assets(url: URL | string): void;

export function latestFrame(effect: Effect, frames: Getter<Fanout<VideoFrame> | undefined> | Fanout<VideoFrame>): Getter<VideoFrame | undefined>;

export function toHang(msf: Catalog, base?: Path.Valid): Root;
```
