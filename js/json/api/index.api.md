# `@moq/json`

```ts
import { Duration } from "@moq/clock";
import { Time } from "@moq/net";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";
import { ZodMiniType } from "zod/mini";

export class DuplicateKey extends Error {
	constructor();
}

export class MissingSnapshot extends Error {
	constructor();
}

export namespace Snapshot {
	export interface Config<T> {
		deltas?: boolean;
		initial?: T;
		maxGroupBytes?: number;
		schema?: ZodMiniType<T>;
	}
	export namespace Consumer {
		export type Config<T> = Pick<Snapshot.Config<T>, "schema"> & {
			delay?: Duration;
			priority?: number;
			track: Pick<Track.Consumer, "subscribe">;
		};
	}
	export class Consumer<T> {
		constructor(config: Snapshot.Consumer.Config<T>);
		[Symbol.asyncIterator](): AsyncIterator<Timed<T>>;
		close(): void;
		latest(): Promise<Timed<T> | undefined>;
		next(): Promise<Timed<T> | undefined>;
		get position(): Readonly<Track.Position> | undefined;
	}
	export class Decoder<T> {
		constructor(config?: Pick<Snapshot.Config<T>, "schema">);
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
	export interface Finished {}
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
		abort(err: Error): void;
		cut(): void;
		finish(): Snapshot.Finished;
		mutate(fn: (value: T) => void, at: Time.Timestamp): void;
		update(value: T, at: Time.Timestamp): void;
	}
}

export namespace Stream {
	export interface Config<T = unknown> {
		schema?: ZodMiniType<T>;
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
		encode(value: T): Stream.Pending;
	}
	export interface Finished {}
	export interface Pending {
		commit(): void;
		payload: Uint8Array;
	}
	export namespace Producer {
		export type Config<T> = Stream.Config<T> & {
			track: Track.Producer;
		};
	}
	export class Producer<T> {
		constructor(config: Stream.Producer.Config<T>);
		abort(err: Error): void;
		append(value: T, at: Time.Timestamp): void;
		finish(): Stream.Finished;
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
			schema?: ZodMiniType<T>;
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
		push: {
			index: number;
			value: T;
		};
	} | {
		pop: Window.Span;
	} | {
		skip: Window.Span;
	};
	export interface Finished<T> {
		abort(err: Error): void;
		readonly end: number;
		readonly offset: number;
		readonly range: Window.Span;
		readonly window: T[];
	}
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
		abort(err: Error): void;
		cut(): void;
		get end(): number;
		finish(): Window.Finished<T>;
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
