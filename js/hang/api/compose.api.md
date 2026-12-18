# `@moq/hang/compose`

```ts
import { $ZodTypeInternals } from "zod/v4/core";
import { $strict } from "zod/v4/core";
import { Broadcast } from "@moq/net";
import { Duration } from "@moq/clock";
import { Path } from "@moq/net";
import { RelativeBroadcast } from "@moq/hang/catalog";
import { Time } from "@moq/net";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";
import { ZodMiniArray } from "zod/mini";
import { ZodMiniBoolean } from "zod/mini";
import { ZodMiniCustom } from "zod/mini";
import { ZodMiniDefault } from "zod/mini";
import { ZodMiniEnum } from "zod/mini";
import { ZodMiniNumber } from "zod/mini";
import { ZodMiniObject } from "zod/mini";
import { ZodMiniOptional } from "zod/mini";
import { ZodMiniPipe } from "zod/mini";
import { ZodMiniString } from "zod/mini";
import { ZodMiniTransform } from "zod/mini";
import { ZodMiniType } from "zod/mini";
import { input } from "zod/mini";
import { output } from "zod/mini";

export type Compose = output<typeof ComposeSchema>;

export type ComposeInput = input<typeof ComposeSchema>;

export const ComposeSchema: ZodMiniObject<{
	layouts: ZodMiniDefault<ZodMiniArray<ZodMiniObject<{
		canvas: ZodMiniObject<{
			height: ZodMiniNumber<number>;
			width: ZodMiniNumber<number>;
		}, $strict>;
		pictures: ZodMiniDefault<ZodMiniArray<ZodMiniObject<{
			crop: ZodMiniDefault<ZodMiniObject<{
				bottom: ZodMiniDefault<ZodMiniNumber<number>>;
				left: ZodMiniDefault<ZodMiniNumber<number>>;
				right: ZodMiniDefault<ZodMiniNumber<number>>;
				top: ZodMiniDefault<ZodMiniNumber<number>>;
			}, $strict>>;
			keyframes: ZodMiniDefault<ZodMiniArray<ZodMiniObject<{
				at: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Duration, number>>;
				crop: ZodMiniOptional<ZodMiniObject<{
					bottom: ZodMiniDefault<ZodMiniNumber<number>>;
					left: ZodMiniDefault<ZodMiniNumber<number>>;
					right: ZodMiniDefault<ZodMiniNumber<number>>;
					top: ZodMiniDefault<ZodMiniNumber<number>>;
				}, $strict>>;
				ease: ZodMiniDefault<ZodMiniEnum<{
					in: "in";
					in_out: "in_out";
					linear: "linear";
					out: "out";
				}>>;
				height: ZodMiniDefault<ZodMiniNumber<number>>;
				opacity: ZodMiniDefault<ZodMiniNumber<number>>;
				width: ZodMiniDefault<ZodMiniNumber<number>>;
				x: ZodMiniDefault<ZodMiniNumber<number>>;
				y: ZodMiniDefault<ZodMiniNumber<number>>;
			}, $strict>>>;
			opacity: ZodMiniDefault<ZodMiniNumber<number>>;
			rect: ZodMiniObject<{
				height: ZodMiniNumber<number>;
				width: ZodMiniNumber<number>;
				x: ZodMiniNumber<number>;
				y: ZodMiniNumber<number>;
			}, $strict>;
			source: ZodMiniString<string>;
			visible: ZodMiniDefault<ZodMiniBoolean<boolean>>;
		}, $strict>>>;
	}, $strict>>>;
	sources: ZodMiniDefault<ZodMiniPipe<ZodMiniCustom<Record<string, {
		broadcast: string;
		offset?: number | undefined;
		priority?: number | undefined;
		sound?: undefined | {
			delay?: number | undefined;
			gain: number;
			muted?: boolean | undefined;
			pan?: number | undefined;
		};
		toggle?: boolean | undefined;
	}>, Record<string, {
		broadcast: string;
		offset?: number | undefined;
		priority?: number | undefined;
		sound?: undefined | {
			delay?: number | undefined;
			gain: number;
			muted?: boolean | undefined;
			pan?: number | undefined;
		};
		toggle?: boolean | undefined;
	}>>, ZodMiniTransform<Record<string, {
		broadcast: RelativeBroadcast;
		offset: number;
		priority: number;
		sound?: undefined | {
			delay: Duration;
			gain: number;
			muted: boolean;
			pan: number;
		};
		toggle: boolean;
	}>, Record<string, {
		broadcast: string;
		offset?: number | undefined;
		priority?: number | undefined;
		sound?: undefined | {
			delay?: number | undefined;
			gain: number;
			muted?: boolean | undefined;
			pan?: number | undefined;
		};
		toggle?: boolean | undefined;
	}>>>>;
	start: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Time.Timestamp, number>>;
}, $strict>;

export class Consumer {
	constructor(broadcast: Broadcast.Consumer, config: ConsumerConfig);
	[Symbol.asyncIterator](): AsyncIterator<Timed<Compose>>;
	close(): void;
	next(): Promise<Timed<Compose> | undefined>;
}

export type ConsumerConfig = {
	delay: Duration;
};

export type Crop = output<typeof CropSchema>;

export const CropSchema: ZodMiniObject<{
	bottom: ZodMiniDefault<ZodMiniNumber<number>>;
	left: ZodMiniDefault<ZodMiniNumber<number>>;
	right: ZodMiniDefault<ZodMiniNumber<number>>;
	top: ZodMiniDefault<ZodMiniNumber<number>>;
}, $strict>;

export type Ease = output<typeof EaseSchema>;

export const EaseSchema: ZodMiniEnum<{
	in: "in";
	in_out: "in_out";
	linear: "linear";
	out: "out";
}>;

export type Keyframe = output<typeof KeyframeSchema>;

export const KeyframeSchema: ZodMiniObject<{
	at: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Duration, number>>;
	crop: ZodMiniOptional<ZodMiniObject<{
		bottom: ZodMiniDefault<ZodMiniNumber<number>>;
		left: ZodMiniDefault<ZodMiniNumber<number>>;
		right: ZodMiniDefault<ZodMiniNumber<number>>;
		top: ZodMiniDefault<ZodMiniNumber<number>>;
	}, $strict>>;
	ease: ZodMiniDefault<ZodMiniEnum<{
		in: "in";
		in_out: "in_out";
		linear: "linear";
		out: "out";
	}>>;
	height: ZodMiniDefault<ZodMiniNumber<number>>;
	opacity: ZodMiniDefault<ZodMiniNumber<number>>;
	width: ZodMiniDefault<ZodMiniNumber<number>>;
	x: ZodMiniDefault<ZodMiniNumber<number>>;
	y: ZodMiniDefault<ZodMiniNumber<number>>;
}, $strict>;

export type Layout = output<typeof LayoutSchema>;

export const LayoutSchema: ZodMiniObject<{
	canvas: ZodMiniObject<{
		height: ZodMiniNumber<number>;
		width: ZodMiniNumber<number>;
	}, $strict>;
	pictures: ZodMiniDefault<ZodMiniArray<ZodMiniObject<{
		crop: ZodMiniDefault<ZodMiniObject<{
			bottom: ZodMiniDefault<ZodMiniNumber<number>>;
			left: ZodMiniDefault<ZodMiniNumber<number>>;
			right: ZodMiniDefault<ZodMiniNumber<number>>;
			top: ZodMiniDefault<ZodMiniNumber<number>>;
		}, $strict>>;
		keyframes: ZodMiniDefault<ZodMiniArray<ZodMiniObject<{
			at: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Duration, number>>;
			crop: ZodMiniOptional<ZodMiniObject<{
				bottom: ZodMiniDefault<ZodMiniNumber<number>>;
				left: ZodMiniDefault<ZodMiniNumber<number>>;
				right: ZodMiniDefault<ZodMiniNumber<number>>;
				top: ZodMiniDefault<ZodMiniNumber<number>>;
			}, $strict>>;
			ease: ZodMiniDefault<ZodMiniEnum<{
				in: "in";
				in_out: "in_out";
				linear: "linear";
				out: "out";
			}>>;
			height: ZodMiniDefault<ZodMiniNumber<number>>;
			opacity: ZodMiniDefault<ZodMiniNumber<number>>;
			width: ZodMiniDefault<ZodMiniNumber<number>>;
			x: ZodMiniDefault<ZodMiniNumber<number>>;
			y: ZodMiniDefault<ZodMiniNumber<number>>;
		}, $strict>>>;
		opacity: ZodMiniDefault<ZodMiniNumber<number>>;
		rect: ZodMiniObject<{
			height: ZodMiniNumber<number>;
			width: ZodMiniNumber<number>;
			x: ZodMiniNumber<number>;
			y: ZodMiniNumber<number>;
		}, $strict>;
		source: ZodMiniString<string>;
		visible: ZodMiniDefault<ZodMiniBoolean<boolean>>;
	}, $strict>>>;
}, $strict>;

export type Picture = output<typeof PictureSchema>;

export const PictureSchema: ZodMiniObject<{
	crop: ZodMiniDefault<ZodMiniObject<{
		bottom: ZodMiniDefault<ZodMiniNumber<number>>;
		left: ZodMiniDefault<ZodMiniNumber<number>>;
		right: ZodMiniDefault<ZodMiniNumber<number>>;
		top: ZodMiniDefault<ZodMiniNumber<number>>;
	}, $strict>>;
	keyframes: ZodMiniDefault<ZodMiniArray<ZodMiniObject<{
		at: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Duration, number>>;
		crop: ZodMiniOptional<ZodMiniObject<{
			bottom: ZodMiniDefault<ZodMiniNumber<number>>;
			left: ZodMiniDefault<ZodMiniNumber<number>>;
			right: ZodMiniDefault<ZodMiniNumber<number>>;
			top: ZodMiniDefault<ZodMiniNumber<number>>;
		}, $strict>>;
		ease: ZodMiniDefault<ZodMiniEnum<{
			in: "in";
			in_out: "in_out";
			linear: "linear";
			out: "out";
		}>>;
		height: ZodMiniDefault<ZodMiniNumber<number>>;
		opacity: ZodMiniDefault<ZodMiniNumber<number>>;
		width: ZodMiniDefault<ZodMiniNumber<number>>;
		x: ZodMiniDefault<ZodMiniNumber<number>>;
		y: ZodMiniDefault<ZodMiniNumber<number>>;
	}, $strict>>>;
	opacity: ZodMiniDefault<ZodMiniNumber<number>>;
	rect: ZodMiniObject<{
		height: ZodMiniNumber<number>;
		width: ZodMiniNumber<number>;
		x: ZodMiniNumber<number>;
		y: ZodMiniNumber<number>;
	}, $strict>;
	source: ZodMiniString<string>;
	visible: ZodMiniDefault<ZodMiniBoolean<boolean>>;
}, $strict>;

export class Producer {
	constructor(track: Track.Producer);
	close(): void;
	finish(): void;
	update(compose: Compose, at: Time.Timestamp): void;
}

export type Rect = output<typeof RectSchema>;

export const RectSchema: ZodMiniObject<{
	height: ZodMiniNumber<number>;
	width: ZodMiniNumber<number>;
	x: ZodMiniNumber<number>;
	y: ZodMiniNumber<number>;
}, $strict>;

export const SUFFIX: ".compose";

export type Size = output<typeof SizeSchema>;

export const SizeSchema: ZodMiniObject<{
	height: ZodMiniNumber<number>;
	width: ZodMiniNumber<number>;
}, $strict>;

export type Sound = output<typeof SoundSchema>;

export const SoundSchema: ZodMiniObject<{
	delay: ZodMiniDefault<ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Duration, number>>>;
	gain: ZodMiniNumber<number>;
	muted: ZodMiniDefault<ZodMiniBoolean<boolean>>;
	pan: ZodMiniDefault<ZodMiniNumber<number>>;
}, $strict>;

export type Source = output<typeof SourceSchema>;

export const SourceSchema: ZodMiniObject<{
	broadcast: ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>;
	offset: ZodMiniDefault<ZodMiniNumber<number>>;
	priority: ZodMiniDefault<ZodMiniNumber<number>>;
	sound: ZodMiniOptional<ZodMiniObject<{
		delay: ZodMiniDefault<ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Duration, number>>>;
		gain: ZodMiniNumber<number>;
		muted: ZodMiniDefault<ZodMiniBoolean<boolean>>;
		pan: ZodMiniDefault<ZodMiniNumber<number>>;
	}, $strict>>;
	toggle: ZodMiniDefault<ZodMiniBoolean<boolean>>;
}, $strict>;

export const TRACK: "compose.json";

export class UnsupportedVersion extends Error {
	constructor(version: number);
	readonly version: number;
}

export class Untimed extends Error {
	constructor();
}

export const VERSION: 1;

export function checkResolvable(compose: Compose, base: Path.Valid): Compose;

export function decode(value: unknown): Compose;

export function encode(compose: Compose): unknown;

export function isCompose(path: Path.Valid): boolean;

export function selectLayout(layouts: readonly Layout[], viewport?: Size): number | undefined;

export function trackInfo(): Track.InfoInit;
```
