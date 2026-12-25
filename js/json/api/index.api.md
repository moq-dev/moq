# `@moq/json`

```ts
import { Duration } from "@moq/clock";
import { Time } from "@moq/net";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";

export class DuplicateKey extends Error {
	constructor();
}

export class MissingSnapshot extends Error {
	constructor();
}

export interface Schema<T> {
	parse(value: unknown): T;
}

export namespace Snapshot {
	export interface Config<T> {
		deltas?: boolean;
		initial?: T;
		maxGroupBytes?: number;
		schema?: Schema<T>;
	}
	export namespace Consumer {
		export type Config<T> = Pick<Snapshot.Config<T>, "schema"> & {
			delay?: Duration;
			maxSize?: number;
			priority?: number;
			track: Pick<Track.Consumer, "subscribe">;
		};
		export type Delay = {
			max: Duration;
			min: Duration;
		};
	}
	export class Consumer<T> {
		constructor(config: Snapshot.Consumer.Config<T>);
		[Symbol.asyncIterator](): AsyncIterator<Timed<T>>;
		close(): void;
		info(): Promise<Track.Info | undefined>;
		latest(): Promise<Timed<T> | undefined>;
		next(): Promise<Timed<T> | undefined>;
		setDelay(delay: Snapshot.Consumer.Delay): void;
	}
	export class Decoder<T> {
		constructor(config?: Pick<Snapshot.Config<T>, "schema"> & {
			maxSize?: number;
		});
		decode(): T | undefined;
		delta(payload: Uint8Array): void;
		snapshot(payload: Uint8Array): void;
		get value(): unknown;
	}
	export interface Encoded {
		keyframe: boolean;
		payload: Uint8Array;
	}
	export class Encoder<T> {
		constructor(config?: Snapshot.Config<T>);
		reset(): void;
		snapshot(): Snapshot.Pending | undefined;
		update(value: T): Snapshot.Pending | undefined;
		get value(): T | undefined;
	}
	export { MissingSnapshot };
	export interface Pending extends Snapshot.Encoded {
		commit(): void;
	}
	export namespace Producer {
		export type Config<T> = Snapshot.Config<T> & {
			track: Track.Producer;
		};
	}
	export class Producer<T> {
		constructor(config: Snapshot.Producer.Config<T>);
		close(): void;
		cut(): void;
		finish(): void;
		mutate(fn: (value: T) => void, at: Time.Timestamp): void;
		update(value: T, at: Time.Timestamp): void;
	}
}

export namespace Stream {
	export interface Config<T = unknown> {
		schema?: Schema<T>;
	}
	export namespace Consumer {
		export type Config<T> = Stream.Config<T> & {
			track: Track.Subscriber;
		};
	}
	export class Consumer<T> {
		constructor(config: Stream.Consumer.Config<T>);
		[Symbol.asyncIterator](): AsyncIterator<Timed<T>>;
		close(): void;
		next(): Promise<Timed<T> | undefined>;
	}
	export class Decoder<T> {
		constructor(config?: Stream.Config<T>);
		decode(payload: Uint8Array): T;
	}
	export class Encoder<T> {
		constructor(config?: Stream.Config<T>);
		encode(value: T): Uint8Array;
	}
	export namespace Producer {
		export type Config<T> = Stream.Config<T> & {
			track: Track.Producer;
		};
	}
	export class Producer<T> {
		constructor(config: Stream.Producer.Config<T>);
		append(value: T, at: Time.Timestamp): void;
		close(): void;
		finish(): void;
	}
	export class Rolled extends Error {
		constructor();
	}
}

export namespace Window {
	export interface Config {
		checkpointRecords?: number;
		ops?: boolean;
	}
	export namespace Consumer {
		export type Config<T = unknown> = Window.Decoder.Config<T> & {
			track: Track.Subscriber;
		};
	}
	export class Consumer<T> {
		constructor(config: Window.Consumer.Config<T>);
		[Symbol.asyncIterator](): AsyncIterator<Timed<Window.Event<T>>>;
		close(): void;
		get end(): number;
		next(): Promise<Timed<Window.Event<T>> | undefined>;
		get offset(): number;
		get range(): Window.Span;
	}
	export namespace Decoder {
		export interface Config<T> {
			schema?: Schema<T>;
		}
	}
	export class Decoder<T> {
		constructor(config?: Window.Decoder.Config<T>);
		get end(): number;
		group(): Window.Group;
		next(): Window.Event<T> | undefined;
		get offset(): number;
		get range(): Window.Span;
	}
	export interface Encoded {
		keyframe: boolean;
		payload: Uint8Array;
	}
	export class Encoder<T> {
		constructor(config?: Window.Config);
		get end(): number;
		get offset(): number;
		pop(count: number): Window.Pending | undefined;
		push(value: T): Window.Pending;
		get range(): Window.Span;
		reset(): void;
		snapshot(): Window.Pending;
		get window(): T[];
	}
	export type Event<T> = {
		pop: Window.Span;
	} | {
		push: {
			index: number;
			value: T;
		};
	} | {
		skip: Window.Span;
	};
	export interface Group {
		decode(payload: Uint8Array): void;
	}
	export interface Pending extends Window.Encoded {
		commit(): void;
	}
	export namespace Producer {
		export type Config = Window.Config & {
			track: Track.Producer;
		};
	}
	export class Producer<T> {
		constructor(config: Window.Producer.Config);
		close(): void;
		cut(): void;
		get end(): number;
		finish(): void;
		get offset(): number;
		pop(count: number, at: Time.Timestamp): void;
		push(value: T, at: Time.Timestamp): void;
		get range(): Window.Span;
		get window(): T[];
	}
	export interface Span {
		end: number;
		start: number;
	}
}

export function deepEqual(a: unknown, b: unknown): boolean;

export function next(track: Track.Producer, at: Time.Timestamp): Time.Timestamp;
```
