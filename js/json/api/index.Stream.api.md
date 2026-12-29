# `@moq/json` `Stream`

```ts
import { Time } from "@moq/net";
import { Timed } from "@moq/net";
import { Track } from "@moq/net";

export namespace Stream {
	export interface Config<T = unknown> {
		schema?: Schema<T>;
	}
	export namespace Consumer {
		export type Config<T> = Stream.Config<T> & {
			subscription?: Track.Subscription;
			track: Pick<Track.Consumer, "subscribe">;
		};
	}
	export class Consumer<T> {
		constructor(config: Stream.Consumer.Config<T>);
		[Symbol.asyncIterator](): AsyncIterator<Timed<T>>;
		close(): void;
		info(): Promise<Track.Info | undefined>;
		next(): Promise<Timed<T> | undefined>;
		update(subscription: Track.Subscription): void;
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
```
