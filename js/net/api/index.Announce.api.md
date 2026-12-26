# `@moq/net` `Announce`

```ts
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";

export namespace Announce {
	export interface Announce {
		prefix: Path.Valid;
		route: Origin.RouteInfo;
	}
	export class Consumer {
		[Symbol.asyncIterator](): AsyncGenerator<Announce.Event, void, undefined>;
		close(): void;
		get closed(): GetPromise<Error | null>;
		next(): Promise<Announce.Event | undefined>;
		get synced(): Getter<boolean>;
	}
	export type Event = {
		kind: "absent" | "present";
	} & Announce.Announce;
	export interface Options {
		covering?: boolean;
		hidden?: boolean;
	}
	export type RouteEvent = {
		kind: "end" | "offline" | "restart" | "start" | "update";
	} & Announce.Announce;
	export class Routes {
		[Symbol.asyncIterator](): AsyncGenerator<Announce.RouteEvent, void, undefined>;
		close(): void;
		get closed(): GetPromise<Error | null>;
		next(): Promise<Announce.RouteEvent | undefined>;
		get synced(): Getter<boolean>;
	}
}
```
