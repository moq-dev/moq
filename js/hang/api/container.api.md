# `@moq/hang/container`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Duration } from "@moq/clock";
import { Format as Format_1 } from "@moq/hang/container";
import { Getter } from "@moq/signals";
import { GetterInit } from "@moq/signals";
import { Group } from "@moq/net";
import { Instant } from "@moq/clock";
import { Time } from "@moq/net";
import { Track } from "@moq/net";
import { VideoConfig } from "@moq/hang/catalog";

export interface BufferedRange {
	end: Duration;
	start: Duration;
}

export type BufferedRanges = BufferedRange[];

export class Consumer {
	constructor(track: Track.Subscriber, props: ConsumerProps);
	readonly buffered: Getter<BufferedRanges>;
	close(): void;
	readonly finished: Getter<boolean>;
	next(): Promise<Read | undefined>;
	readonly spread: Getter<Duration>;
}

export interface ConsumerProps {
	delay?: GetterInit<Delay>;
	format: Format;
	ordered?: Track.Ordered;
	predecessor?: Consumer;
	warmup?: Duration;
}

export namespace Cts {
	export class Format implements Format_1 {
		constructor(config: AudioConfig | VideoConfig | "audio" | "data" | "video");
		decode(frame: Uint8Array, timestamp: Time.Timestamp): Frame[];
		end(frame: Frame): Duration | undefined;
		readonly kind: "audio" | "data" | "video";
	}
}

export const DELAY_MAX: Duration;

export interface Delay {
	max?: Duration | null;
	min?: Duration | null;
}

export interface Format {
	decode(payload: Uint8Array, timestamp: Time.Timestamp): Frame[];
	end?(frame: Frame): Duration | undefined;
	readonly kind?: "audio" | "data" | "video";
}

export interface Frame {
	duration?: Duration;
	keyframe: boolean;
	payload: Uint8Array;
	timestamp: Duration;
}

export const JOIN: Duration;

export namespace Legacy {
	export { BufferedRange };
	export { BufferedRanges };
	export interface Finished {}
	export class Format implements Format_1 {
		constructor(config: AudioConfig | VideoConfig | "audio" | "data" | "video");
		decode(frame: Uint8Array): Frame[];
		end(frame: Frame): Duration | undefined;
		finishGroup(group: Group.Producer, end?: Duration): void;
		readonly kind: "audio" | "data" | "video";
	}
	export { Frame };
	export class Producer {
		constructor(track: Track.Producer, format: Legacy.Format);
		close(): void;
		cut(end?: Duration): void;
		discontinuity(endpoint?: Duration): void;
		encode(data: Uint8Array | Legacy.Source, pts: Duration, keyframe: boolean): void;
		finish(): Legacy.Finished;
	}
	export interface Source {
		byteLength: number;
		copyTo(buffer: Uint8Array): void;
	}
	export function encodeFrame(source: Uint8Array | Legacy.Source, timestamp: Duration): Uint8Array;
	export function packetDuration(config: AudioConfig): ((payload: Uint8Array) => Duration | undefined) | undefined;
}

export namespace Loc {
	export class Format implements Format_1 {
		constructor(kind?: "audio" | "data" | "video");
		constructor(config: AudioConfig | VideoConfig);
		decode(frame: Uint8Array): import("@moq/hang/container").Frame[];
		end(frame: import("@moq/hang/container").Frame): Duration | undefined;
		readonly kind: "audio" | "data" | "video";
	}
	export interface Frame {
		payload: Uint8Array;
		timescale?: Time.Timescale;
		timestamp: number;
	}
	export function decode(buf: Uint8Array): Loc.Frame;
	export function encode(frame: Loc.Frame): Uint8Array;
}

export const MAX_AGE: Duration;

export namespace Raw {
	export class Format implements Format_1 {
		constructor(config: AudioConfig | VideoConfig | "audio" | "data" | "video");
		decode(frame: Uint8Array, timestamp: Time.Timestamp): Frame[];
		end(frame: Frame): Duration | undefined;
		readonly kind: "audio" | "data" | "video";
	}
}

export type Read = {
	end: Duration;
	group: bigint;
	kind: "end";
} | {
	frame: ReceivedFrame;
	group: bigint;
	kind: "frame";
} | {
	duration: Duration;
	kind: "gap";
	timestamp: Duration;
};

export interface ReceivedFrame extends Frame {
	arrival: Instant;
}

export type TrackInfoOptions = {
	maxAge?: Duration | null;
	priority: number;
};

export function mergeBufferedRanges(a: BufferedRanges, b: BufferedRanges): BufferedRanges;

export function subscription(delay: Delay, subscription?: Track.Subscription): Track.Subscription;

export function trackInfo(options: TrackInfoOptions): Track.InfoInit;

export function update(delay: Delay, current: Track.Subscription, asked?: Track.Subscription): Track.Subscription;
```
