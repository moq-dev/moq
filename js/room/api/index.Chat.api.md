# `@moq/room` `Chat`

```ts
import { Broadcast } from "@moq/net";
import { Duration } from "@moq/clock";
import { Timed } from "@moq/json";
import { Track } from "@moq/net";
import { Window } from "@moq/json";

export namespace Chat {
	export class Consumer {
		constructor(track: Track.Consumer, subscription?: Track.Subscription);
		close(): void;
		next(): Promise<Timed<Chat.Event> | undefined>;
		static subscribe(broadcast: Broadcast.Consumer): Chat.Consumer;
	}
	export type Event = Window.Event<string>;
	export const HISTORY: Duration;
	export const PRIORITY: 10;
	export class Producer {
		constructor(track: Track.Producer);
		close(): void;
		static create(broadcast: Broadcast.Producer): Chat.Producer;
		expire(): void;
		send(text: string): void;
	}
	export const TRACK: "chat";
	export function info(): Pick<Track.Info, "priority" | "timescale">;
}
```
