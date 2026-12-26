# `@moq/net` `Group`

```ts
import { GetPromise } from "@moq/signals";
import { Instant } from "@moq/clock";

export namespace Group {
	export class Consumer {
		close(): void;
		get closed(): GetPromise<Error | null>;
		get created(): Instant;
		get done(): boolean;
		get end(): bigint | undefined;
		get frameCount(): number;
		nextFrame(): Promise<Frame.Consumer | undefined>;
		readFrame(): Promise<Group.Frame | undefined>;
		readFrameIndex(options?: Group.ReadOptions): Promise<undefined | {
			index: number;
		} & Group.Frame>;
		readable(): Promise<void>;
		readonly start: bigint;
		tryReadFrame(): Group.Frame | undefined;
		tryReadFrameIndex(): undefined | {
			index: number;
		} & Group.Frame;
	}
	export interface Finished {
		readonly closed: GetPromise<Error | null>;
		consume(): Group.Consumer;
		readonly start: bigint;
	}
	export interface Frame {
		created?: Instant;
		payload: Uint8Array;
		timestamp: Time.Timestamp;
	}
	export interface Info {
		start: bigint;
	}
	export class Producer {
		constructor(start: bigint);
		abort(): void;
		get closed(): GetPromise<Error | null>;
		consume(): Group.Consumer;
		createFrame(info: Frame.Info): Frame.Producer;
		finish(): Group.Finished;
		finishAt(end: bigint): Group.Finished;
		skip(): void;
		readonly start: bigint;
		writeFrame(frame: Group.Frame): void;
		writeHeader(info: Frame.Info): void;
	}
	export interface ReadOptions {
		from?: number;
	}
}
```
