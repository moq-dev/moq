# `@moq/json` `Window`

```ts
import { Time } from "@moq/net";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";

export namespace Window {
	export interface Config<T = unknown> {
		checkpointRecords?: number;
		ops?: boolean;
		schema?: Schema<T>;
	}
	export namespace Consumer {
		export type Config<T = unknown> = Window.Decoder.Config<T> & {
			subscription?: Track.Subscription;
			track: Pick<Track.Consumer, "subscribe">;
		};
	}
	export class Consumer<T> {
		constructor(config: Window.Consumer.Config<T>);
		[Symbol.asyncIterator](): AsyncIterator<Timed<Window.Event<T>>>;
		close(): void;
		get end(): number;
		info(): Promise<Track.Info | undefined>;
		next(): Promise<Timed<Window.Event<T>> | undefined>;
		get offset(): number;
		get range(): Window.Span;
		update(subscription: Track.Subscription): void;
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
		constructor(config?: Window.Config<T>);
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
		checkpoint: {
			index: number;
			records: T[];
		};
	} | {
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
		export type Config<T = unknown> = Window.Config<T> & {
			track: Track.Producer;
		};
	}
	export class Producer<T> {
		constructor(config: Window.Producer.Config<T>);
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
```
