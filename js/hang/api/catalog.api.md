# `@moq/hang/catalog`

```ts
import { $ZodTypeInternals } from "zod/v4/core";
import { $brand } from "zod/mini";
import { $loose } from "zod/v4/core";
import { $strip } from "zod/v4/core";
import { Broadcast } from "@moq/net";
import { Duration } from "@moq/clock";
import { Path } from "@moq/net";
import { Timed } from "@moq/net";
import { Wall } from "@moq/clock";
import { ZodMiniArray } from "zod/mini";
import { ZodMiniBase64 } from "zod/mini";
import { ZodMiniBoolean } from "zod/mini";
import { ZodMiniCustom } from "zod/mini";
import { ZodMiniDefault } from "zod/mini";
import { ZodMiniDiscriminatedUnion } from "zod/mini";
import { ZodMiniEnum } from "zod/mini";
import { ZodMiniInt } from "zod/mini";
import { ZodMiniInt32 } from "zod/mini";
import { ZodMiniLiteral } from "zod/mini";
import { ZodMiniNumber } from "zod/mini";
import { ZodMiniObject } from "zod/mini";
import { ZodMiniOptional } from "zod/mini";
import { ZodMiniPipe } from "zod/mini";
import { ZodMiniString } from "zod/mini";
import { ZodMiniTransform } from "zod/mini";
import { ZodMiniType } from "zod/mini";
import { ZodMiniUnion } from "zod/mini";
import { infer } from "zod/mini";

export namespace Aac {
	export interface Config {
		coreSampleRate: number;
		frameSamples?: 1024 | 960;
		numberOfChannels: number;
		sampleRate: number;
	}
	export const SAMPLE_RATES: readonly number[];
	export function audioSpecificConfig(sampleRate: number, channelCount: number): Uint8Array;
	export function objectType(codec: string): 2 | 29 | 5 | undefined;
	export function parseConfig(asc: Uint8Array): Aac.Config | undefined;
	export function pickRate(rate: number): number;
	export function supportsRate(rate: number): boolean;
}

export const Audio: {
	ranked: (renditions: Record<string, AudioConfig>) => [string, AudioConfig][];
};

export type Audio = infer<typeof AudioSchema>;

export type AudioConfig = infer<typeof AudioConfigSchema>;

export const AudioConfigSchema: ZodMiniObject<{
	bitrate: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	broadcast: ZodMiniOptional<ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>>;
	codec: ZodMiniString<string>;
	container: ZodMiniDefault<ZodMiniUnion<readonly [ZodMiniDiscriminatedUnion<[ZodMiniObject<{
		kind: ZodMiniLiteral<"legacy">;
	}, $strip>, ZodMiniObject<{
		init: ZodMiniBase64;
		kind: ZodMiniLiteral<"cmaf">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"loc">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"raw">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"cts">;
	}, $strip>], "kind">, ZodMiniPipe<ZodMiniObject<{
		kind: ZodMiniString<string>;
	}, $loose>, ZodMiniTransform<{
		kind: "unknown";
		raw: {
			[x: string]: unknown;
			kind: string;
		};
	}, {
		[x: string]: unknown;
		kind: string;
	}>>]>>;
	delay: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	description: ZodMiniOptional<ZodMiniType<string, string, $ZodTypeInternals<string, string>>>;
	enabled: ZodMiniOptional<ZodMiniBoolean<boolean>>;
	jitter: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	label: ZodMiniOptional<ZodMiniString<string>>;
	lang: ZodMiniOptional<ZodMiniString<string>>;
	layout: ZodMiniOptional<ZodMiniString<string>>;
	numberOfChannels: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
	sampleRate: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
	track: ZodMiniOptional<ZodMiniString<string>>;
	warmup: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
}, $strip>;

export const AudioSchema: ZodMiniObject<{
	renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
		bitrate?: U53 | undefined;
		broadcast?: RelativeBroadcast | undefined;
		codec: string;
		container: {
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
				[x: string]: unknown;
				kind: string;
			};
		};
		delay?: U53 | undefined;
		description?: string | undefined;
		enabled?: boolean | undefined;
		jitter?: U53 | undefined;
		label?: string | undefined;
		lang?: string | undefined;
		layout?: string | undefined;
		numberOfChannels: U53;
		sampleRate: U53;
		track?: string | undefined;
		warmup?: U53 | undefined;
	}>, Record<string, unknown>>>;
}, $strip>;

export type Binary = infer<typeof BinarySchema>;

export type BinaryConfig = infer<typeof BinaryConfigSchema>;

export const BinaryConfigSchema: ZodMiniObject<{
	bitrate: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	broadcast: ZodMiniOptional<ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>>;
	delay: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	jitter: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	mime: ZodMiniOptional<ZodMiniString<string>>;
	mode: ZodMiniString<string>;
	track: ZodMiniOptional<ZodMiniString<string>>;
}, $loose>;

export const BinarySchema: ZodMiniObject<{
	tracks: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
		[x: string]: unknown;
		bitrate?: U53 | undefined;
		broadcast?: RelativeBroadcast | undefined;
		delay?: U53 | undefined;
		jitter?: U53 | undefined;
		mime?: string | undefined;
		mode: string;
		track?: string | undefined;
	}>, Record<string, unknown>>>;
}, $strip>;

export type Clock = infer<typeof ClockSchema>;

export const ClockSchema: ZodMiniObject<{
	timescale: ZodMiniDefault<ZodMiniNumber<number>>;
	wall: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
}, $strip>;

export type CmafContainer = Extract<Container, {
	kind: "cmaf";
}>;

export type Color = infer<typeof ColorSchema>;

export const ColorSchema: ZodMiniObject<{
	contentLight: ZodMiniOptional<ZodMiniObject<{
		maxCll: ZodMiniNumber<number>;
		maxFall: ZodMiniNumber<number>;
	}, $strip>>;
	mastering: ZodMiniOptional<ZodMiniObject<{
		blue: ZodMiniObject<{
			x: ZodMiniNumber<number>;
			y: ZodMiniNumber<number>;
		}, $strip>;
		green: ZodMiniObject<{
			x: ZodMiniNumber<number>;
			y: ZodMiniNumber<number>;
		}, $strip>;
		maxLuminance: ZodMiniNumber<number>;
		minLuminance: ZodMiniNumber<number>;
		red: ZodMiniObject<{
			x: ZodMiniNumber<number>;
			y: ZodMiniNumber<number>;
		}, $strip>;
		white: ZodMiniObject<{
			x: ZodMiniNumber<number>;
			y: ZodMiniNumber<number>;
		}, $strip>;
	}, $strip>>;
	matrix: ZodMiniOptional<ZodMiniType<U8, number, $ZodTypeInternals<U8, number>>>;
	primaries: ZodMiniOptional<ZodMiniType<U8, number, $ZodTypeInternals<U8, number>>>;
	range: ZodMiniOptional<ZodMiniEnum<{
		full: "full";
		limited: "limited";
	}>>;
	transfer: ZodMiniOptional<ZodMiniType<U8, number, $ZodTypeInternals<U8, number>>>;
}, $strip>;

export type Container = infer<typeof ContainerSchema>;

export const ContainerSchema: ZodMiniDefault<ZodMiniUnion<readonly [ZodMiniDiscriminatedUnion<[ZodMiniObject<{
	kind: ZodMiniLiteral<"legacy">;
}, $strip>, ZodMiniObject<{
	init: ZodMiniBase64;
	kind: ZodMiniLiteral<"cmaf">;
}, $strip>, ZodMiniObject<{
	kind: ZodMiniLiteral<"loc">;
}, $strip>, ZodMiniObject<{
	kind: ZodMiniLiteral<"raw">;
}, $strip>, ZodMiniObject<{
	kind: ZodMiniLiteral<"cts">;
}, $strip>], "kind">, ZodMiniPipe<ZodMiniObject<{
	kind: ZodMiniString<string>;
}, $loose>, ZodMiniTransform<{
	kind: "unknown";
	raw: {
		[x: string]: unknown;
		kind: string;
	};
}, {
	[x: string]: unknown;
	kind: string;
}>>]>>;

export const DEFAULT_FORMAT: Format;

export class DuplicateRendition extends Error {
	constructor(id: string);
	readonly id: string;
}

export type Echo = infer<typeof EchoSchema>;

export const EchoSchema: ZodMiniObject<{
	path: ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>;
}, $strip>;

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

export type Include = infer<typeof IncludeSchema>;

export const IncludeSchema: ZodMiniObject<{
	broadcast: ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>;
}, $strip>;

export type Json = infer<typeof JsonSchema>;

export type JsonConfig = infer<typeof JsonConfigSchema>;

export const JsonConfigSchema: ZodMiniObject<{
	bitrate: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	broadcast: ZodMiniOptional<ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>>;
	delay: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	jitter: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	mode: ZodMiniString<string>;
	schema: ZodMiniOptional<ZodMiniString<string>>;
	track: ZodMiniOptional<ZodMiniString<string>>;
}, $loose>;

export const JsonSchema: ZodMiniObject<{
	tracks: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
		[x: string]: unknown;
		bitrate?: U53 | undefined;
		broadcast?: RelativeBroadcast | undefined;
		delay?: U53 | undefined;
		jitter?: U53 | undefined;
		mode: string;
		schema?: string | undefined;
		track?: string | undefined;
	}>, Record<string, unknown>>>;
}, $strip>;

export type KnownMode = "snapshot" | "stream";

export const MOQ_EPOCH_UNIX_MILLIS: 1577836800000;

export type Mode = infer<typeof ModeSchema>;

export const ModeSchema: ZodMiniString<string>;

export namespace Opus {
	export const DEFAULT_SAMPLE_RATE: 48000;
	export const SAMPLE_RATES: readonly number[];
	export const WARMUP: 80;
	export function channelCount(description: Uint8Array): number;
	export function packetSamples(packet: Uint8Array): number | undefined;
	export function pickRate(rate: number): number;
	export function preSkip(description: Uint8Array): number;
	export function supportsRate(rate: number): boolean;
	export function toDOps(description: Uint8Array): Uint8Array;
}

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

export type PassthroughTrack = infer<typeof PassthroughTrackSchema>;

export const PassthroughTrackSchema: ZodMiniObject<{
	pcrPid: ZodMiniOptional<ZodMiniNumber<number>>;
	randomAccess: ZodMiniDefault<ZodMiniBoolean<boolean>>;
	track: ZodMiniString<string>;
}, $loose>;

export type Projection = infer<typeof ProjectionSchema>;

export const ProjectionSchema: ZodMiniUnion<readonly [ZodMiniDiscriminatedUnion<[ZodMiniObject<{
	kind: ZodMiniLiteral<"rectilinear">;
}, $strip>, ZodMiniObject<{
	fov: ZodMiniOptional<ZodMiniNumber<number>>;
	kind: ZodMiniLiteral<"equirectangular">;
}, $strip>], "kind">, ZodMiniPipe<ZodMiniObject<{
	kind: ZodMiniString<string>;
}, $loose>, ZodMiniTransform<{
	kind: "unknown";
	raw: {
		[x: string]: unknown;
		kind: string;
	};
}, {
	[x: string]: unknown;
	kind: string;
}>>]>;

export type RelativeBroadcast = string & {
	__brand: "Relative";
};

export type Root = infer<typeof RootSchema>;

export const RootSchema: ZodMiniObject<{
	audio: ZodMiniOptional<ZodMiniObject<{
		renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			bitrate?: U53 | undefined;
			broadcast?: RelativeBroadcast | undefined;
			codec: string;
			container: {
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
					[x: string]: unknown;
					kind: string;
				};
			};
			delay?: U53 | undefined;
			description?: string | undefined;
			enabled?: boolean | undefined;
			jitter?: U53 | undefined;
			label?: string | undefined;
			lang?: string | undefined;
			layout?: string | undefined;
			numberOfChannels: U53;
			sampleRate: U53;
			track?: string | undefined;
			warmup?: U53 | undefined;
		}>, Record<string, unknown>>>;
	}, $strip>>;
	binary: ZodMiniOptional<ZodMiniObject<{
		tracks: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			[x: string]: unknown;
			bitrate?: U53 | undefined;
			broadcast?: RelativeBroadcast | undefined;
			delay?: U53 | undefined;
			jitter?: U53 | undefined;
			mime?: string | undefined;
			mode: string;
			track?: string | undefined;
		}>, Record<string, unknown>>>;
	}, $strip>>;
	echo: ZodMiniOptional<ZodMiniObject<{
		path: ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>;
	}, $strip>>;
	include: ZodMiniOptional<ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
		broadcast: RelativeBroadcast;
	}>, Record<string, unknown>>>>;
	json: ZodMiniOptional<ZodMiniObject<{
		tracks: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			[x: string]: unknown;
			bitrate?: U53 | undefined;
			broadcast?: RelativeBroadcast | undefined;
			delay?: U53 | undefined;
			jitter?: U53 | undefined;
			mode: string;
			schema?: string | undefined;
			track?: string | undefined;
		}>, Record<string, unknown>>>;
	}, $strip>>;
	mpegts: ZodMiniOptional<ZodMiniObject<{
		passthrough: ZodMiniOptional<ZodMiniObject<{
			pcrPid: ZodMiniOptional<ZodMiniNumber<number>>;
			randomAccess: ZodMiniDefault<ZodMiniBoolean<boolean>>;
			track: ZodMiniString<string>;
		}, $loose>>;
	}, $loose>>;
	stats: ZodMiniOptional<ZodMiniObject<{
		track: ZodMiniString<string>;
	}, $strip>>;
	sync: ZodMiniOptional<ZodMiniObject<{
		clock: ZodMiniOptional<ZodMiniObject<{
			timescale: ZodMiniDefault<ZodMiniNumber<number>>;
			wall: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
		}, $strip>>;
		interval: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	}, $strip>>;
	text: ZodMiniOptional<ZodMiniObject<{
		renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			broadcast?: RelativeBroadcast | undefined;
			channel?: string | undefined;
			container: {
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
					[x: string]: unknown;
					kind: string;
				};
			};
			delay?: U53 | undefined;
			format: string;
			jitter?: U53 | undefined;
			label?: string | undefined;
			lang?: string | undefined;
			role: string;
			track?: string | undefined;
		}>, Record<string, unknown>>>;
	}, $strip>>;
	thumbnail: ZodMiniOptional<ZodMiniObject<{
		renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			broadcast?: RelativeBroadcast | undefined;
			height: U53;
			mime: string;
			track?: string | undefined;
			width: U53;
		}>, Record<string, unknown>>>;
	}, $strip>>;
	version: ZodMiniOptional<ZodMiniNumber<number>>;
	video: ZodMiniOptional<ZodMiniObject<{
		display: ZodMiniOptional<ZodMiniObject<{
			height: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
			width: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
		}, $strip>>;
		flip: ZodMiniOptional<ZodMiniBoolean<boolean>>;
		renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			bitrate?: U53 | undefined;
			broadcast?: RelativeBroadcast | undefined;
			codec: string;
			codedHeight?: U53 | undefined;
			codedWidth?: U53 | undefined;
			color?: undefined | {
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
			container: {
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
					[x: string]: unknown;
					kind: string;
				};
			};
			delay?: U53 | undefined;
			description?: string | undefined;
			displayAspectHeight?: U53 | undefined;
			displayAspectWidth?: U53 | undefined;
			enabled?: boolean | undefined;
			framerate?: number | undefined;
			interlaced?: boolean | undefined;
			jitter?: U53 | undefined;
			label?: string | undefined;
			optimizeForLatency?: boolean | undefined;
			preference?: number | undefined;
			projection?: undefined | {
				fov?: number | undefined;
				kind: "equirectangular";
			} | {
				kind: "rectilinear";
			} | {
				kind: "unknown";
				raw: {
					[x: string]: unknown;
					kind: string;
				};
			};
			reorder?: U8 | undefined;
			stereo?: string | undefined;
			track?: string | undefined;
		}>, Record<string, unknown>>>;
		rotation: ZodMiniOptional<ZodMiniNumber<number>>;
	}, $strip>>;
}, $loose>;

export interface Skipped {
	audio: Record<string, number>;
	binary: Record<string, number>;
	include: Record<string, number>;
	json: Record<string, number>;
	text: Record<string, number>;
	thumbnail?: Record<string, number>;
	version: number;
	video: Record<string, number>;
}

export type Stats = infer<typeof StatsSchema>;

export const StatsSchema: ZodMiniObject<{
	track: ZodMiniString<string>;
}, $strip>;

export const TRACK: "catalog.json";

export type Text = infer<typeof TextSchema>;

export type TextConfig = infer<typeof TextConfigSchema>;

export const TextConfigSchema: ZodMiniObject<{
	broadcast: ZodMiniOptional<ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>>;
	channel: ZodMiniOptional<ZodMiniString<string>>;
	container: ZodMiniDefault<ZodMiniUnion<readonly [ZodMiniDiscriminatedUnion<[ZodMiniObject<{
		kind: ZodMiniLiteral<"legacy">;
	}, $strip>, ZodMiniObject<{
		init: ZodMiniBase64;
		kind: ZodMiniLiteral<"cmaf">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"loc">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"raw">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"cts">;
	}, $strip>], "kind">, ZodMiniPipe<ZodMiniObject<{
		kind: ZodMiniString<string>;
	}, $loose>, ZodMiniTransform<{
		kind: "unknown";
		raw: {
			[x: string]: unknown;
			kind: string;
		};
	}, {
		[x: string]: unknown;
		kind: string;
	}>>]>>;
	delay: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	format: ZodMiniString<string>;
	jitter: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	label: ZodMiniOptional<ZodMiniString<string>>;
	lang: ZodMiniOptional<ZodMiniString<string>>;
	role: ZodMiniDefault<ZodMiniString<string>>;
	track: ZodMiniOptional<ZodMiniString<string>>;
}, $strip>;

export const TextFormatSchema: ZodMiniString<string>;

export type TextRole = infer<typeof TextRoleSchema>;

export const TextRoleSchema: ZodMiniString<string>;

export const TextSchema: ZodMiniObject<{
	renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
		broadcast?: RelativeBroadcast | undefined;
		channel?: string | undefined;
		container: {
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
				[x: string]: unknown;
				kind: string;
			};
		};
		delay?: U53 | undefined;
		format: string;
		jitter?: U53 | undefined;
		label?: string | undefined;
		lang?: string | undefined;
		role: string;
		track?: string | undefined;
	}>, Record<string, unknown>>>;
}, $strip>;

export const Thumbnail: {
	select: (renditions: Record<string, ThumbnailConfig> | undefined, box: ThumbnailBox | undefined, supported: (mime: string) => boolean) => [string, ThumbnailConfig] | undefined;
};

export type Thumbnail = infer<typeof ThumbnailSchema>;

export type ThumbnailBox = {
	height?: number;
	width?: number;
};

export type ThumbnailConfig = infer<typeof ThumbnailConfigSchema>;

export const ThumbnailConfigSchema: ZodMiniObject<{
	broadcast: ZodMiniOptional<ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>>;
	height: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
	mime: ZodMiniString<string>;
	track: ZodMiniOptional<ZodMiniString<string>>;
	width: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
}, $strip>;

export const ThumbnailSchema: ZodMiniObject<{
	renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
		broadcast?: RelativeBroadcast | undefined;
		height: U53;
		mime: string;
		track?: string | undefined;
		width: U53;
	}>, Record<string, unknown>>>;
}, $strip>;

export type Timeline = infer<typeof TimelineSchema>;

export const TimelineSchema: ZodMiniObject<{
	clock: ZodMiniOptional<ZodMiniObject<{
		timescale: ZodMiniDefault<ZodMiniNumber<number>>;
		wall: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
	}, $strip>>;
	interval: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
}, $strip>;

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

export type Transcript = infer<typeof TranscriptSchema>;

export const TranscriptSchema: ZodMiniObject<{
	end: ZodMiniNumber<number>;
	entities: ZodMiniOptional<ZodMiniArray<ZodMiniObject<{
		confidence: ZodMiniOptional<ZodMiniNumber<number>>;
		label: ZodMiniString<string>;
		value: ZodMiniString<string>;
		words: ZodMiniObject<{
			end: ZodMiniInt;
			start: ZodMiniInt;
		}, $strip>;
	}, $strip>>>;
	final: ZodMiniBoolean<boolean>;
	id: ZodMiniInt;
	lang: ZodMiniOptional<ZodMiniString<string>>;
	speaker: ZodMiniOptional<ZodMiniInt>;
	start: ZodMiniNumber<number>;
	text: ZodMiniString<string>;
	words: ZodMiniOptional<ZodMiniArray<ZodMiniObject<{
		confidence: ZodMiniOptional<ZodMiniNumber<number>>;
		end: ZodMiniNumber<number>;
		speaker: ZodMiniOptional<ZodMiniInt>;
		start: ZodMiniNumber<number>;
		text: ZodMiniString<string>;
	}, $strip>>>;
}, $strip>;

export type U53 = number & $brand<"u53">;

export type U8 = number & $brand<"u8">;

export const UnknownContainerSchema: ZodMiniPipe<ZodMiniObject<{
	kind: ZodMiniString<string>;
}, $loose>, ZodMiniTransform<{
	kind: "unknown";
	raw: {
		[x: string]: unknown;
		kind: string;
	};
}, {
	[x: string]: unknown;
	kind: string;
}>>;

export class UnsupportedVersion extends Error {
	constructor(version: number);
	readonly version: number;
}

export const VERSION: 4;

export const Video: {
	expectedBitrate: (config: VideoConfig) => number | undefined;
	orientation: (section: {
		display?: {
			height: U53;
			width: U53;
		};
		flip?: boolean;
		renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			bitrate?: U53 | undefined;
			broadcast?: RelativeBroadcast | undefined;
			codec: string;
			codedHeight?: U53 | undefined;
			codedWidth?: U53 | undefined;
			color?: undefined | {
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
			container: {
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
					[x: string]: unknown;
					kind: string;
				};
			};
			delay?: U53 | undefined;
			description?: string | undefined;
			displayAspectHeight?: U53 | undefined;
			displayAspectWidth?: U53 | undefined;
			enabled?: boolean | undefined;
			framerate?: number | undefined;
			interlaced?: boolean | undefined;
			jitter?: U53 | undefined;
			label?: string | undefined;
			optimizeForLatency?: boolean | undefined;
			preference?: number | undefined;
			projection?: undefined | {
				fov?: number | undefined;
				kind: "equirectangular";
			} | {
				kind: "rectilinear";
			} | {
				kind: "unknown";
				raw: {
					[x: string]: unknown;
					kind: string;
				};
			};
			reorder?: U8 | undefined;
			stereo?: string | undefined;
			track?: string | undefined;
		}>, Record<string, unknown>>>;
		rotation?: number;
	}, config: VideoConfig) => "landscape" | "portrait" | undefined;
	ranked: (renditions: Record<string, VideoConfig>) => [string, VideoConfig][];
	typicalBitrate: (pixels: number, framerate: number, codec: string) => number;
};

export type Video = infer<typeof VideoSchema>;

export type VideoConfig = infer<typeof VideoConfigSchema>;

export const VideoConfigSchema: ZodMiniObject<{
	bitrate: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	broadcast: ZodMiniOptional<ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>>;
	codec: ZodMiniString<string>;
	codedHeight: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	codedWidth: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	color: ZodMiniOptional<ZodMiniObject<{
		contentLight: ZodMiniOptional<ZodMiniObject<{
			maxCll: ZodMiniNumber<number>;
			maxFall: ZodMiniNumber<number>;
		}, $strip>>;
		mastering: ZodMiniOptional<ZodMiniObject<{
			blue: ZodMiniObject<{
				x: ZodMiniNumber<number>;
				y: ZodMiniNumber<number>;
			}, $strip>;
			green: ZodMiniObject<{
				x: ZodMiniNumber<number>;
				y: ZodMiniNumber<number>;
			}, $strip>;
			maxLuminance: ZodMiniNumber<number>;
			minLuminance: ZodMiniNumber<number>;
			red: ZodMiniObject<{
				x: ZodMiniNumber<number>;
				y: ZodMiniNumber<number>;
			}, $strip>;
			white: ZodMiniObject<{
				x: ZodMiniNumber<number>;
				y: ZodMiniNumber<number>;
			}, $strip>;
		}, $strip>>;
		matrix: ZodMiniOptional<ZodMiniType<U8, number, $ZodTypeInternals<U8, number>>>;
		primaries: ZodMiniOptional<ZodMiniType<U8, number, $ZodTypeInternals<U8, number>>>;
		range: ZodMiniOptional<ZodMiniEnum<{
			full: "full";
			limited: "limited";
		}>>;
		transfer: ZodMiniOptional<ZodMiniType<U8, number, $ZodTypeInternals<U8, number>>>;
	}, $strip>>;
	container: ZodMiniDefault<ZodMiniUnion<readonly [ZodMiniDiscriminatedUnion<[ZodMiniObject<{
		kind: ZodMiniLiteral<"legacy">;
	}, $strip>, ZodMiniObject<{
		init: ZodMiniBase64;
		kind: ZodMiniLiteral<"cmaf">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"loc">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"raw">;
	}, $strip>, ZodMiniObject<{
		kind: ZodMiniLiteral<"cts">;
	}, $strip>], "kind">, ZodMiniPipe<ZodMiniObject<{
		kind: ZodMiniString<string>;
	}, $loose>, ZodMiniTransform<{
		kind: "unknown";
		raw: {
			[x: string]: unknown;
			kind: string;
		};
	}, {
		[x: string]: unknown;
		kind: string;
	}>>]>>;
	delay: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	description: ZodMiniOptional<ZodMiniType<string, string, $ZodTypeInternals<string, string>>>;
	displayAspectHeight: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	displayAspectWidth: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	enabled: ZodMiniOptional<ZodMiniBoolean<boolean>>;
	framerate: ZodMiniOptional<ZodMiniNumber<number>>;
	interlaced: ZodMiniOptional<ZodMiniBoolean<boolean>>;
	jitter: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<U53 | undefined, U53>>>;
	label: ZodMiniOptional<ZodMiniString<string>>;
	optimizeForLatency: ZodMiniOptional<ZodMiniBoolean<boolean>>;
	preference: ZodMiniOptional<ZodMiniInt32>;
	projection: ZodMiniOptional<ZodMiniUnion<readonly [ZodMiniDiscriminatedUnion<[ZodMiniObject<{
		kind: ZodMiniLiteral<"rectilinear">;
	}, $strip>, ZodMiniObject<{
		fov: ZodMiniOptional<ZodMiniNumber<number>>;
		kind: ZodMiniLiteral<"equirectangular">;
	}, $strip>], "kind">, ZodMiniPipe<ZodMiniObject<{
		kind: ZodMiniString<string>;
	}, $loose>, ZodMiniTransform<{
		kind: "unknown";
		raw: {
			[x: string]: unknown;
			kind: string;
		};
	}, {
		[x: string]: unknown;
		kind: string;
	}>>]>>;
	reorder: ZodMiniOptional<ZodMiniType<U8, number, $ZodTypeInternals<U8, number>>>;
	stereo: ZodMiniOptional<ZodMiniString<string>>;
	track: ZodMiniOptional<ZodMiniString<string>>;
}, $strip>;

export const VideoSchema: ZodMiniObject<{
	display: ZodMiniOptional<ZodMiniObject<{
		height: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
		width: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
	}, $strip>>;
	flip: ZodMiniOptional<ZodMiniBoolean<boolean>>;
	renditions: ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
		bitrate?: U53 | undefined;
		broadcast?: RelativeBroadcast | undefined;
		codec: string;
		codedHeight?: U53 | undefined;
		codedWidth?: U53 | undefined;
		color?: undefined | {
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
		container: {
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
				[x: string]: unknown;
				kind: string;
			};
		};
		delay?: U53 | undefined;
		description?: string | undefined;
		displayAspectHeight?: U53 | undefined;
		displayAspectWidth?: U53 | undefined;
		enabled?: boolean | undefined;
		framerate?: number | undefined;
		interlaced?: boolean | undefined;
		jitter?: U53 | undefined;
		label?: string | undefined;
		optimizeForLatency?: boolean | undefined;
		preference?: number | undefined;
		projection?: undefined | {
			fov?: number | undefined;
			kind: "equirectangular";
		} | {
			kind: "rectilinear";
		} | {
			kind: "unknown";
			raw: {
				[x: string]: unknown;
				kind: string;
			};
		};
		reorder?: U8 | undefined;
		stereo?: string | undefined;
		track?: string | undefined;
	}>, Record<string, unknown>>>;
	rotation: ZodMiniOptional<ZodMiniNumber<number>>;
}, $strip>;

export type WatchConfig = {
	delay?: Duration;
};

export function checkRenditions(root: Root): Root;

export function checkResolvable(root: Root, base: Path.Valid): Root;

export function containerSupported(container: Container): boolean;

export function detectFormat(name: string): Format | undefined;

export function encode(root: Root): Root;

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
