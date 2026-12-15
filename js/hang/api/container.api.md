# `@moq/hang/container`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Format as Format_1 } from "@moq/hang/container";
import { Net } from "@moq/hang";
import { Signals } from "@moq/hang";
import { VideoConfig } from "@moq/hang/catalog";

export interface BufferedRange {
	end: Net.Clock.Duration;
	start: Net.Clock.Duration;
}

export type BufferedRanges = BufferedRange[];

export class Consumer {
	constructor(track: Net.Track.Subscriber, props: ConsumerProps);
	readonly buffered: Signals.Getter<BufferedRanges>;
	close(): void;
	readonly finished: Signals.Getter<boolean>;
	next(): Promise<Read | undefined>;
	readonly spread: Signals.Getter<Net.Clock.Duration>;
}

export interface ConsumerProps {
	delay?: Signals.GetterInit<Delay>;
	format: Format;
	ordered?: Net.Track.Ordered;
	predecessor?: Consumer;
	warmup?: Net.Clock.Duration;
}

export namespace Cts {
	export class Format implements Format_1 {
		constructor(config: AudioConfig | VideoConfig | "audio" | "data" | "video");
		decode(frame: Uint8Array, timestamp: Net.Time.Timestamp): Frame[];
		end(frame: Frame): Net.Clock.Duration | undefined;
		readonly kind: "audio" | "data" | "video";
	}
}

export const DELAY_MAX: Net.Clock.Duration;

export interface Delay {
	max?: Net.Clock.Duration | null;
	min?: Net.Clock.Duration | null;
}

export interface Format {
	decode(payload: Uint8Array, timestamp: Net.Time.Timestamp): Frame[];
	end?(frame: Frame): Net.Clock.Duration | undefined;
	readonly kind?: "audio" | "data" | "video";
}

export interface Frame {
	duration?: Net.Clock.Duration;
	keyframe: boolean;
	payload: Uint8Array;
	timestamp: Net.Clock.Duration;
}

export const JOIN: Net.Clock.Duration;

export namespace Legacy {
	export { BufferedRange };
	export { BufferedRanges };
	export interface Finished {}
	export class Format implements Format_1 {
		constructor(config: AudioConfig | VideoConfig | "audio" | "data" | "video");
		decode(frame: Uint8Array): Frame[];
		end(frame: Frame): Net.Clock.Duration | undefined;
		finishGroup(group: Net.Group.Producer, end?: Net.Clock.Duration): void;
		readonly kind: "audio" | "data" | "video";
	}
	export { Frame };
	export class Producer {
		constructor(track: Net.Track.Producer, format: Legacy.Format);
		close(): void;
		cut(end?: Net.Clock.Duration): void;
		discontinuity(endpoint?: Net.Clock.Duration): void;
		encode(data: Uint8Array | Legacy.Source, pts: Net.Clock.Duration, keyframe: boolean): void;
		finish(): Legacy.Finished;
	}
	export interface Source {
		byteLength: number;
		copyTo(buffer: Uint8Array): void;
	}
	export function encodeFrame(source: Uint8Array | Legacy.Source, timestamp: Net.Clock.Duration): Uint8Array;
	export function packetDuration(config: AudioConfig): ((payload: Uint8Array) => Net.Clock.Duration | undefined) | undefined;
}

export namespace Loc {
	export class Format implements Format_1 {
		constructor(kind?: "audio" | "data" | "video");
		constructor(config: AudioConfig | VideoConfig);
		decode(frame: Uint8Array): import("@moq/hang/container").Frame[];
		end(frame: import("@moq/hang/container").Frame): Net.Clock.Duration | undefined;
		readonly kind: "audio" | "data" | "video";
	}
	export interface Frame {
		payload: Uint8Array;
		timescale?: Net.Time.Timescale;
		timestamp: number;
	}
	export function decode(buf: Uint8Array): Loc.Frame;
	export function encode(frame: Loc.Frame): Uint8Array;
}

export const MAX_AGE: Net.Clock.Duration;

export namespace Raw {
	export class Format implements Format_1 {
		constructor(config: AudioConfig | VideoConfig | "audio" | "data" | "video");
		decode(frame: Uint8Array, timestamp: Net.Time.Timestamp): Frame[];
		end(frame: Frame): Net.Clock.Duration | undefined;
		readonly kind: "audio" | "data" | "video";
	}
}

export type Read = {
	end: Net.Clock.Duration;
	group: bigint;
	kind: "end";
} | {
	frame: ReceivedFrame;
	group: bigint;
	kind: "frame";
} | {
	duration: Net.Clock.Duration;
	kind: "gap";
	timestamp: Net.Clock.Duration;
};

export interface ReceivedFrame extends Frame {
	arrival: Net.Clock.Instant;
}

export type TrackInfoOptions = {
	maxAge?: Net.Clock.Duration | null;
	priority: number;
};

export function mergeBufferedRanges(a: BufferedRanges, b: BufferedRanges): BufferedRanges;

export function subscription(delay: Delay, subscription?: Net.Track.Subscription): Net.Track.Subscription;

export function trackInfo(options: TrackInfoOptions): Net.Track.InfoInit;

export function update(delay: Delay, current: Net.Track.Subscription, asked?: Net.Track.Subscription): Net.Track.Subscription;
```
