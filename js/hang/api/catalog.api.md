# `@moq/hang/catalog`

```ts
import { $ZodLooseShape } from "zod/v4/core";
import { $brand } from "zod/mini";
import { Broadcast } from "@moq/net";
import { Duration } from "@moq/clock";
import { Path } from "@moq/net";
import { Timed } from "@moq/net";
import { Wall } from "@moq/clock";
import { ZodMiniObject } from "zod/mini";
import { ZodMiniType } from "zod/mini";
import { output } from "zod/mini";

export const Audio: {
	ranked: (renditions: Record<string, AudioConfig>) => [string, AudioConfig][];
	rankedAt: (renditions: Record<string, AudioConfig>, playhead: WindowTimestamp) => [string, AudioConfig][];
};

export type Audio = {
	renditions: Record<string, AudioConfig>;
};

export type AudioConfig = {
	autoselect?: boolean | undefined;
	bitrate?: U53 | undefined;
	broadcast?: RelativeBroadcast | undefined;
	codec: string;
	container: Container;
	delay?: U53 | undefined;
	description?: Hex | undefined;
	enabled?: boolean | undefined;
	end?: U53 | undefined;
	jitter?: U53 | undefined;
	label?: string | undefined;
	lang?: string | undefined;
	layout?: string | undefined;
	numberOfChannels: U53;
	preference?: number | undefined;
	sampleRate: U53;
	start?: U53 | undefined;
	timescale?: U53 | undefined;
	track?: string | undefined;
	warmup?: U53 | undefined;
};

export const AudioConfigSchema: ZodMiniType<AudioConfig>;

export const AudioSchema: ZodMiniType<Audio>;

export type Binary = {
	tracks: Record<string, BinaryConfig>;
};

export type BinaryConfig = {
	[key: string]: unknown;
	bitrate?: U53 | undefined;
	broadcast?: RelativeBroadcast | undefined;
	delay?: U53 | undefined;
	end?: U53 | undefined;
	jitter?: U53 | undefined;
	mime?: string | undefined;
	mode: Mode;
	start?: U53 | undefined;
	timescale?: U53 | undefined;
	track?: string | undefined;
};

export const BinaryConfigSchema: ZodMiniType<BinaryConfig>;

export const BinarySchema: ZodMiniType<Binary>;

export type Clock = {
	timescale: number;
	wall: U53;
};

export const ClockSchema: ZodMiniType<Clock>;

export type CmafContainer = Extract<Container, {
	kind: "cmaf";
}>;

export type Color = {
	contentLight?: undefined | {
		maxCll: number;
		maxFall: number;
	};
	mastering?: undefined | {
		blue: {
			x: number;
			y: number;
		};
		green: {
			x: number;
			y: number;
		};
		maxLuminance: number;
		minLuminance: number;
		red: {
			x: number;
			y: number;
		};
		white: {
			x: number;
			y: number;
		};
	};
	matrix?: U8 | undefined;
	primaries?: U8 | undefined;
	range?: "full" | "limited" | undefined;
	transfer?: U8 | undefined;
};

export const ColorSchema: ZodMiniType<Color>;

export type Container = {
	init: string;
	kind: "cmaf";
} | {
	kind: "cts";
} | {
	kind: "legacy";
} | {
	kind: "loc";
} | {
	kind: "raw";
} | {
	kind: "unknown";
	raw: {
		[key: string]: unknown;
		kind: string;
	};
};

export const ContainerSchema: ZodMiniType<Container>;

export const DEFAULT_FORMAT: Format;

export const DEFAULT_TIMESCALE: 1000;

export class DuplicateRendition extends Error {
	constructor(id: string);
	readonly id: string;
}

export type Echo = {
	path: RelativeBroadcast;
};

export const EchoSchema: ZodMiniType<Echo>;

export class EscapingBroadcast extends Error {
	constructor(broadcast: RelativeBroadcast);
	readonly broadcast: RelativeBroadcast;
}

export const FORMATS: readonly ["hang", "msf"];

export type Format = typeof FORMATS[number];

export const Hex: {
	fromBytes: (bytes: Uint8Array) => Hex;
	toBytes: (hex: string) => Uint8Array<ArrayBuffer>;
};

export type Hex = string;

export type Include = {
	broadcast: RelativeBroadcast;
};

export const IncludeSchema: ZodMiniType<Include>;

export type Json = {
	tracks: Record<string, JsonConfig>;
};

export type JsonConfig = {
	[key: string]: unknown;
	bitrate?: U53 | undefined;
	broadcast?: RelativeBroadcast | undefined;
	delay?: U53 | undefined;
	end?: U53 | undefined;
	jitter?: U53 | undefined;
	mode: Mode;
	schema?: string | undefined;
	start?: U53 | undefined;
	timescale?: U53 | undefined;
	track?: string | undefined;
};

export const JsonConfigSchema: ZodMiniType<JsonConfig>;

export const JsonSchema: ZodMiniType<Json>;

export type KnownMode = "snapshot" | "stream";

export const MOQ_EPOCH_UNIX_MILLIS: 1577836800000;

export type Mode = string;

export const ModeSchema: ZodMiniType<Mode, Mode>;

export const Orientation: {
	of: (width: number, height: number) => "landscape" | "portrait" | undefined;
};

export type Orientation = NonNullable<ReturnType<typeof Orientation.__type.of.__type>>;

export const PRIORITY: {
	readonly audio: 80;
	readonly catalog: 100;
	readonly text: 90;
	readonly video: 60;
};

export type PassthroughTrack = {
	[key: string]: unknown;
	pcrPid?: number | undefined;
	randomAccess: boolean;
	track: string;
};

export const PassthroughTrackSchema: ZodMiniType<PassthroughTrack>;

export type Projection = {
	fov?: number | undefined;
	kind: "equirectangular";
} | {
	kind: "rectilinear";
} | {
	kind: "unknown";
	raw: {
		[key: string]: unknown;
		kind: string;
	};
};

export const ProjectionSchema: ZodMiniType<Projection>;

export type RelativeBroadcast = string & {
	__brand: "Relative";
};

export type Root = {
	[key: string]: unknown;
	audio?: Audio | undefined;
	binary?: Binary | undefined;
	echo?: Echo | undefined;
	include?: Record<string, Include> | undefined;
	json?: Json | undefined;
	mpegts?: undefined | {
		[key: string]: unknown;
		passthrough?: PassthroughTrack | undefined;
	};
	stats?: Stats | undefined;
	sync?: Timeline | undefined;
	text?: Text | undefined;
	thumbnail?: Thumbnail | undefined;
	version?: number | undefined;
	video?: Video | undefined;
};

export const RootSchema: ZodMiniType<Root>;

export interface Skipped {
	audio: Record<string, number>;
	binary: Record<string, number>;
	include: Record<string, number>;
	json: Record<string, number>;
	text: Record<string, number>;
	thumbnail: Record<string, number>;
	version: number;
	video: Record<string, number>;
}

export type Stats = {
	track: string;
};

export const StatsSchema: ZodMiniType<Stats, Stats>;

export const TRACK: "catalog.json";

export type Text = {
	renditions: Record<string, TextConfig>;
};

export type TextConfig = {
	broadcast?: RelativeBroadcast | undefined;
	channel?: string | undefined;
	container: Container;
	delay?: U53 | undefined;
	end?: U53 | undefined;
	format: string;
	jitter?: U53 | undefined;
	label?: string | undefined;
	lang?: string | undefined;
	role: TextRole;
	start?: U53 | undefined;
	timescale?: U53 | undefined;
	track?: string | undefined;
};

export const TextConfigSchema: ZodMiniType<TextConfig>;

export const TextFormatSchema: ZodMiniType<string, string>;

export type TextRole = string;

export const TextRoleSchema: ZodMiniType<TextRole, TextRole>;

export const TextSchema: ZodMiniType<Text>;

export const Thumbnail: {
	select: (renditions: Record<string, ThumbnailConfig> | undefined, box: ThumbnailBox | undefined, supported: (mime: string) => boolean) => [string, ThumbnailConfig] | undefined;
};

export type Thumbnail = {
	renditions: Record<string, ThumbnailConfig>;
};

export type ThumbnailBox = {
	height?: number;
	width?: number;
};

export type ThumbnailConfig = {
	broadcast?: RelativeBroadcast | undefined;
	height: U53;
	mime: string;
	track?: string | undefined;
	width: U53;
};

export const ThumbnailConfigSchema: ZodMiniType<ThumbnailConfig>;

export const ThumbnailSchema: ZodMiniType<Thumbnail>;

export type Timeline = {
	clock?: Clock | undefined;
	interval?: U53 | undefined;
};

export const TimelineSchema: ZodMiniType<Timeline>;

export class TooLarge extends Error {
	constructor(limit: number);
	readonly limit: number;
}

export class TooManyIncludes extends Error {
	constructor(limit: number);
	readonly limit: number;
}

export class TooManyRenditions extends Error {
	constructor(limit: number);
	readonly limit: number;
}

export type Transcript = {
	end: number;
	entities?: undefined | {
		confidence?: number | undefined;
		label: string;
		value: string;
		words: {
			end: number;
			start: number;
		};
	}[];
	final: boolean;
	id: number;
	lang?: string | undefined;
	speaker?: number | undefined;
	start: number;
	text: string;
	words?: undefined | {
		confidence?: number | undefined;
		end: number;
		speaker?: number | undefined;
		start: number;
		text: string;
	}[];
};

export const TranscriptSchema: ZodMiniType<Transcript, Transcript>;

export type U53 = number & $brand<"u53">;

export type U8 = number & $brand<"u8">;

export const UnknownContainerSchema: ZodMiniType<Extract<Container, {
	kind: "unknown";
}>>;

export class UnsupportedVersion extends Error {
	constructor(version: number);
	readonly version: number;
}

export const VERSION: 4;

export const Video: {
	expectedBitrate: (config: VideoConfig) => number | undefined;
	orientation: (section: Video, config: VideoConfig) => "landscape" | "portrait" | undefined;
	ranked: (renditions: Record<string, VideoConfig>) => [string, VideoConfig][];
	rankedAt: (renditions: Record<string, VideoConfig>, playhead: WindowTimestamp) => [string, VideoConfig][];
	typicalBitrate: (pixels: number, framerate: number, codec: string) => number;
};

export type Video = {
	display?: undefined | {
		height: U53;
		width: U53;
	};
	flip?: boolean | undefined;
	renditions: Record<string, VideoConfig>;
	rotation?: number | undefined;
};

export type VideoConfig = {
	bitrate?: U53 | undefined;
	broadcast?: RelativeBroadcast | undefined;
	codec: string;
	codedHeight?: U53 | undefined;
	codedWidth?: U53 | undefined;
	color?: Color | undefined;
	container: Container;
	delay?: U53 | undefined;
	description?: Hex | undefined;
	displayAspectHeight?: U53 | undefined;
	displayAspectWidth?: U53 | undefined;
	enabled?: boolean | undefined;
	end?: U53 | undefined;
	framerate?: number | undefined;
	interlaced?: boolean | undefined;
	jitter?: U53 | undefined;
	label?: string | undefined;
	optimizeForLatency?: boolean | undefined;
	preference?: number | undefined;
	projection?: Projection | undefined;
	reorder?: U8 | undefined;
	start?: U53 | undefined;
	stereo?: string | undefined;
	timescale?: U53 | undefined;
	track?: string | undefined;
};

export const VideoConfigSchema: ZodMiniType<VideoConfig>;

export const VideoSchema: ZodMiniType<Video>;

export type WatchConfig = {
	delay?: Duration;
};

export type WindowTimestamp = {
	timescale: number;
	value: number;
};

export function checkRenditions(root: Root): Root;

export function checkResolvable(root: Root, base: Path.Valid): Root;

export function containerSupported(container: Container): boolean;

export function contains(config: {
	end?: U53;
	start?: U53;
	timescale?: number;
}, timestamp: WindowTimestamp): boolean;

export function detectFormat(name: string): Format | undefined;

export function encode(root: Root): Root;

export function extend<S extends $ZodLooseShape>(sections: S): ZodMiniType<Root & output<ZodMiniObject<S>>>;

export function micros(value: U53 | undefined, timescale?: number): number | undefined;

export function modeSupported(mode: Mode): mode is KnownMode;

export function skipped(root: Root): Skipped | undefined;

export function track(config: {
	track?: string;
}, id: string): string;

export function u53(value: number): U53;

export function u8(value: number): U8;

export function wallClockTime(clock: Clock, pts: number, ptsTimescale: number): Wall;

export function watch(broadcast: Broadcast.Consumer, config?: WatchConfig): AsyncIterable<Timed<Root>>;
```
