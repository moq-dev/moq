# `@moq/hang/container`

```ts
import { Duration } from "@moq/clock";
import { Getter } from "@moq/signals";
import { GetterInit } from "@moq/signals";
import { Instant } from "@moq/clock";
import { Time } from "@moq/net";
import { Track } from "@moq/net";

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

export const MAX_AGE: Duration;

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
