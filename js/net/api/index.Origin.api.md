# `@moq/net` `Origin`

```ts
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Prefixes } from "@moq/net/prefix";

export namespace Origin {
	export class Claim {
		[Symbol.dispose](): void;
		announce(): void;
		get announced(): boolean;
		close(): void;
		get identity(): Identity.Valid;
		requested(): AsyncIterableIterator<Origin.Request>;
		setAuth(auth?: Auth.Credential): void;
		setCost(cost: Origin.Cost): void;
		withdraw(): void;
	}
	export class Consumer implements Origin.Reader {
		announced(prefix?: Path.Valid, options?: Announce.Options): Announce.Consumer;
		get closed(): GetPromise<Error | null>;
		get discovery(): Getter<boolean | undefined>;
		follow(path: Path.Valid, options?: Origin.FollowOptions): Origin.Following;
		request(path: Path.Valid, options?: Origin.RequestOptions): Origin.Requesting;
		routes(prefix?: Path.Valid, options?: Announce.Options): Announce.Routes;
	}
	export type Cost = bigint;
	export interface FollowOptions {
		identity?: Identity.Valid;
	}
	export class Following {
		readonly active: Getter<Broadcast.Consumer | undefined>;
		close(): void;
		readonly closed: GetPromise<Error | null>;
		readonly path: Path.Valid;
		readonly synced: Getter<boolean>;
	}
	export type Incarnation = {
		readonly [brand]: true;
	};
	export class Producer implements Origin.Table {
		constructor(options?: Origin.ProducerOptions);
		announced(prefix?: Path.Valid, options?: Announce.Options): Announce.Consumer;
		claim(prefix: Path.Valid, options?: Origin.RouteOptions): Origin.Claim;
		close(abort?: Error): void;
		get closed(): GetPromise<Error | null>;
		consume(): Origin.Consumer;
		get discovery(): Getter<boolean | undefined>;
		follow(path: Path.Valid, options?: Origin.FollowOptions): Origin.Following;
		request(path: Path.Valid, options?: Origin.RequestOptions): Origin.Requesting;
		route(path: Path.Valid, options?: Origin.RouteOptions): Origin.Route;
		routes(prefix?: Path.Valid, options?: Announce.Options): Announce.Routes;
		scope(root: Path.Valid, prefixes: Prefixes): Origin.Producer;
		scopeExact(root: Path.Valid, paths: Iterable<Path.Valid>): Origin.Producer;
		withPriority(priority: number): Origin.Producer;
	}
	export interface ProducerOptions {
		standby?: boolean;
	}
	export interface Reader {
		announced(prefix?: Path.Valid, options?: Announce.Options): Announce.Consumer;
		readonly closed: GetPromise<Error | null>;
		readonly discovery: Getter<boolean | undefined>;
		follow(path: Path.Valid, options?: Origin.FollowOptions): Origin.Following;
		request(path: Path.Valid, options?: Origin.RequestOptions): Origin.Requesting;
		routes?(prefix?: Path.Valid, options?: Announce.Options): Announce.Routes;
	}
	export class Request {
		readonly path: Path.Valid;
		reject(err: Error): void;
		route(options?: Origin.RouteOptions): Origin.Route;
		serve(source: Broadcast.Consumer | Broadcast.Producer): void;
		unwanted(): Promise<void>;
	}
	export interface RequestOptions {
		identity?: Identity.Valid;
	}
	export class Requesting {
		readonly active: Getter<Broadcast.Consumer | undefined>;
		broadcast(): Promise<Broadcast.Consumer>;
		close(): void;
		readonly closed: GetPromise<Error | null>;
		readonly path: Path.Valid;
	}
	export class Route {
		[Symbol.dispose](): void;
		announce(): void;
		get announced(): boolean;
		readonly broadcast: Broadcast.Producer;
		close(): void;
		get identity(): Identity.Valid;
		setAuth(auth?: Auth.Credential): void;
		setCost(cost: Origin.Cost): void;
		withdraw(): void;
	}
	export interface RouteInfo {
		readonly available: boolean;
		readonly cost: Origin.Cost;
		readonly draining: boolean;
		readonly identity: Identity.Valid;
		readonly incarnation?: Origin.Incarnation;
	}
	export interface RouteOptions {
		auth?: Auth.Credential;
		cost?: Origin.Cost;
		hidden?: boolean;
		identity?: {
			epoch: bigint;
			id: Identity.Valid;
		};
	}
	export interface Table extends Origin.Reader {
		claim(prefix: Path.Valid, options?: Origin.RouteOptions): Origin.Claim;
		route(path: Path.Valid, options?: Origin.RouteOptions): Origin.Route;
	}
}
```
