# `@moq/net` `Meta`

```ts
import { Instant } from "@moq/clock";

export namespace Meta {
	export class Consumer {
		readonly name: string;
		subscribe(options?: Track.Subscription): Meta.Subscriber;
	}
	export class Group {
		close(): void;
		get end(): bigint | undefined;
		finished(): Promise<number>;
		get index(): number;
		nextHeader(): Promise<Frame.Info | undefined>;
		readonly start: bigint;
	}
	export type Item = {
		end: bigint;
		error: Error;
		group?: never;
		kind: "gap";
		landed?: Instant;
		start: bigint;
	} | {
		group: Meta.Group;
		kind: "group";
	};
	export class Ordered {
		close(abort?: Error): void;
		isSkipped(start: bigint, end: bigint): boolean;
		largest(): Promise<Track.Position | undefined>;
		nextGroup(): Promise<Meta.Group | undefined>;
		nextItem(): Promise<Meta.Item | undefined>;
		nextSkip(): Promise<Track.Skip | undefined>;
	}
	export class Subscriber {
		close(abort?: Error): void;
		finished(): Promise<Track.Position>;
		info(): Promise<Track.Info>;
		ordered(): Meta.Ordered;
		recvGroup(): Promise<Meta.Group | undefined>;
		update(options: Track.Subscription): void;
	}
}
```
