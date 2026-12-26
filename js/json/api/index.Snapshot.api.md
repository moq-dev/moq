# `@moq/json` `Snapshot`

```ts
import { Duration } from "@moq/clock";
import { Time } from "@moq/net";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";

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
```
