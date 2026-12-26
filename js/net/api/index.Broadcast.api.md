# `@moq/net` `Broadcast`

```ts
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";

export namespace Broadcast {
	export class Consumer {
		protected constructor(shared?: never);
		clone(): Broadcast.Consumer;
		close(): void;
		get closed(): GetPromise<null>;
		datagrams(name: string): Datagram.Consumer;
		get identity(): Identity.Valid | undefined;
		get incarnation(): Origin.Incarnation | undefined;
		meta(name: string): Meta.Consumer;
		get path(): Path.Valid;
		track(name: string): Track.Consumer;
		tracks(): Broadcast.Tracks;
	}
	export class Demand {
		readonly closed: GetPromise<null>;
		readonly wanted: Getter<boolean>;
	}
	export type Kind = "datagrams" | "track";
	export type Listed = {
		info: Datagram.Info;
		type: "datagrams";
	} | {
		info: Track.Info;
		type: "track";
	};
	export class Producer {
		constructor();
		close(): void;
		get closed(): GetPromise<null>;
		consume(): Broadcast.Consumer;
		createDatagrams(name: string, info?: Partial<Datagram.Info>): Datagram.Producer | undefined;
		createTrack(name: string, info?: Track.InfoInit): Track.Producer | undefined;
		demand(): Broadcast.Demand;
		demandWhere(filter: (name: string) => boolean): Broadcast.Demand;
		removeTrack(name: string): void;
		requests(): Broadcast.Requests;
		serveMeta(): void;
		track(name: string): Track.Consumer;
	}
	export class Requests {
		[Symbol.dispose](): void;
		close(): void;
		requestedTrack(): Promise<Track.Request | undefined>;
	}
	export class Tracks {
		[Symbol.asyncIterator](): AsyncGenerator<Broadcast.TracksEvent, void, undefined>;
		close(): void;
		next(): Promise<Broadcast.TracksEvent | undefined>;
	}
	export type TracksEvent = {
		kind: "added";
		name: string;
	} & Broadcast.Listed | {
		kind: "finished";
		name: string;
		type: Broadcast.Kind;
	} | {
		kind: "removed";
		name: string;
		type: Broadcast.Kind;
	} | {
		kind: "synced";
	};
}
```
