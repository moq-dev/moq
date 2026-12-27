# `@moq/net` `Track`

```ts
import { Duration } from "@moq/clock";
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Instant } from "@moq/clock";

export namespace Track {
	export type Compression = "deflate" | "none";
	export class Consumer {
		fetchGroup(key: bigint, options?: Track.FetchGroupOptions): Promise<Group.Consumer>;
		info(options?: Track.InfoOptions): Promise<Track.Info>;
		readonly name: string;
		subscribe(options?: Track.Subscription): Track.Subscriber;
	}
	export class Demand {
		get closed(): GetPromise<Error | null>;
		readonly name: string;
		get refresh(): Getter<boolean>;
		get wanted(): Getter<boolean>;
	}
	export interface FetchGroupOptions {
		frameLimit?: number;
		priority?: number;
		signal?: AbortSignal;
	}
	export class FillGroups {
		[Symbol.dispose](): void;
		accept(start: bigint, info?: Track.Info): Group.Producer | undefined;
		close(): void;
		dropGroups(start: bigint, end: bigint): void;
		readonly end: bigint;
		readonly floor: bigint;
		frameStart(key: bigint): number;
		isWanted(key: bigint): boolean;
		get maxDelay(): Duration | null;
		get order(): Track.Order;
		get priority(): number;
		refuseGroups(start: bigint, end: bigint, error: Error): void;
		readonly start: bigint;
		unwanted(key: bigint): Promise<void>;
		wanted(): bigint | undefined;
		wantedChanged(): Promise<bigint | undefined>;
	}
	export interface Finished {
		close(): void;
		readonly closed: GetPromise<Error | null>;
		info(): Promise<Track.Info>;
		readonly name: string;
		requests(): Track.Requests;
		subscribe(options?: Track.Subscription): Track.Subscriber;
	}
	export interface Info {
		compression: Track.Compression;
		maxAge: Duration | null;
		priority: number;
		refresh: Track.Refresh;
		timescale: Time.Timescale | null;
	}
	export interface InfoInit extends Partial<Omit<Track.Info, "refresh">> {
		maxAge?: Duration | null;
		refresh?: Partial<Track.Refresh>;
	}
	export interface InfoOptions {
		signal?: AbortSignal;
	}
	export type Item = {
		end: bigint;
		error: Error;
		group?: never;
		kind: "gap";
		landed?: Instant;
		start: bigint;
	} | {
		group: Group.Consumer;
		kind: "group";
	};
	export interface Live {
		max?: Duration | null;
		min: Duration | null;
	}
	export type Order = "ascending" | "descending";
	export class Ordered {
		answered(): Promise<Track.Position | undefined>;
		close(abort?: Error): void;
		get closed(): GetPromise<Error | null>;
		finished(): Promise<Track.Position>;
		floor(): bigint | undefined;
		info(): Promise<Track.Info>;
		isSkipped(start: bigint, end: bigint): boolean;
		largest(): Promise<Track.Position | undefined>;
		readonly name: string;
		nextGroup(): Promise<Group.Consumer | undefined>;
		nextItem(): Promise<Track.Item | undefined>;
		nextSkip(): Promise<Track.Skip | undefined>;
		readFrame(): Promise<undefined | {
			frame: number;
			group: bigint;
		} & Group.Frame>;
		refresh(options?: Track.RefreshOptions): Promise<void>;
		get subscription(): Getter<Track.Subscription | undefined>;
		tryNextGroup(): Group.Consumer | undefined;
		tryNextItem(): Track.Item | undefined;
		tryNextSkip(): Track.Skip | undefined;
		update(options: Track.Subscription): void;
	}
	export interface Position {
		frame: number;
		group: bigint;
	}
	export class Producer {
		constructor(name: string, info: Track.InfoInit);
		appendFrame(info: Frame.Info): Frame.Producer;
		appendGroup(frame: Group.Frame): Group.Producer;
		appendHeader(info: Frame.Info): Group.Producer;
		close(): void;
		get closed(): GetPromise<Error | null>;
		demand(): Track.Demand;
		finish(): Track.Finished;
		finishAt(end: Track.Position): void;
		info(): Promise<Track.Info>;
		largest(): Track.Position | undefined;
		readonly name: string;
		get priority(): number;
		requests(): Track.Requests;
		subscribe(options?: Track.Subscription): Track.Subscriber;
		get subscription(): Getter<Track.Subscription | undefined>;
		get timescale(): Time.Timescale | null | undefined;
		writeFrame(frame: Group.Frame): void;
	}
	export interface Range {
		end?: bigint;
		order?: Track.Order;
		priority?: number;
		start?: Track.Start;
	}
	export interface Refresh {
		interval: Duration | null;
		ratio: null | number;
	}
	export interface RefreshOptions {
		signal?: AbortSignal;
	}
	export class Request {
		accept(info?: Track.InfoInit): Track.Producer;
		demand(): Track.Demand;
		readonly meta: boolean;
		readonly name: string;
		get priority(): number;
		reject(err: Error): void;
		requests(): Track.Requests;
		get subscription(): Readonly<Track.Subscription>;
	}
	export class Requests {
		[Symbol.dispose](): void;
		close(): void;
		createFrame(info: Frame.Info): Frame.Producer;
		createGroup(frame: Group.Frame): Group.Producer;
		createHeader(info: Frame.Info): Group.Producer;
		dropGroups(start: bigint, end: bigint): void;
		get name(): string;
		requestedFill(): Promise<Track.FillGroups | undefined>;
		skipGroups(start: bigint, end: bigint): void;
	}
	export interface Skip {
		end: bigint;
		start: bigint;
	}
	export type Start = bigint | {
		live: Track.Live;
	};
	export class Subscriber {
		answered(): Promise<Track.Position | undefined>;
		close(abort?: Error): void;
		get closed(): GetPromise<Error | null>;
		finished(): Promise<Track.Position>;
		floor(): bigint | undefined;
		info(): Promise<Track.Info>;
		isSkipped(start: bigint, end: bigint): boolean;
		largest(): Promise<Track.Position | undefined>;
		readonly name: string;
		ordered(): Track.Ordered;
		recvGroup(): Promise<Group.Consumer | undefined>;
		refresh(options?: Track.RefreshOptions): Promise<void>;
		get subscription(): Getter<Track.Subscription | undefined>;
		update(options: Track.Subscription): void;
	}
	export const Subscription: {
		default(): Track.Subscription;
	};
	export interface Subscription {
		ranges?: Track.Range[];
	}
	export function rescale(info: {
		timescale?: Time.Timescale | null;
	}, timestamp: Time.Timestamp): Time.Timestamp;
	export function rescaleIn(info: {
		timescale?: Time.Timescale | null;
	}, timestamp: Time.Timestamp, key: bigint): Time.Timestamp;
}
```
