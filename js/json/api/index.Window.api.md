# `@moq/json` `Window`

```ts
import { Time } from "@moq/net";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";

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
```
