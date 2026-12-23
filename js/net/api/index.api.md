# `@moq/net`

```ts
import { Duration } from "@moq/clock";
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Instant } from "@moq/clock";
import { Prefixes } from "@moq/net/prefix";
import { Signal } from "@moq/signals";
import { Wall } from "@moq/clock";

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

export namespace Auth {
	export interface Credential {
		readonly answered: PromiseLike<void>;
		close(): void;
		readonly closed: GetPromise<Error | null>;
		readonly grant: Getter<Auth.Grant | undefined>;
	}
	export class Duplicate extends Error {
		constructor(message?: string);
	}
	export interface Grant {
		expires?: Wall;
		publish: Prefixes;
		subscribe: Prefixes;
	}
	export class Handle {
		constructor();
		abort(err?: Error): void;
		add(token: Uint8Array | string): Auth.Credential;
		get grant(): Getter<Auth.Grant | undefined>;
	}
	export class Unsupported extends Error {
		constructor(message?: string);
		readonly code: SessionCode;
	}
}

export namespace Bandwidth {
	export class Allocator implements Bandwidth.Handle {
		constructor(estimate?: Getter<number | undefined>);
		static capped(uplink: Bandwidth.Handle, cap: Bandwidth.Handle): Bandwidth.Handle;
		close(): void;
		static lowest(allocators: Iterable<Bandwidth.Handle>): Bandwidth.Handle;
		reserve(track: Track.Demand, max: number): Bandwidth.Reservation;
		static unlimited(): Bandwidth.Allocator;
	}
	export interface Handle {
		reserve(track: Track.Demand, max: number): Bandwidth.Reservation;
	}
	export class Reservation implements Disposable {
		[Symbol.dispose](): void;
		close(): void;
		peek(): number | undefined;
		get rate(): Getter<number | undefined>;
		update(max: number): void;
	}
	export class Viewer implements Disposable {
		[Symbol.dispose](): void;
		close(): void;
		peek(): number | undefined;
		get rate(): Getter<number | undefined>;
		update(max: number): void;
	}
	export class Viewers {
		constructor(estimate?: Getter<number | undefined>);
		static readonly MAX_TARGET: number;
		close(): void;
		setTarget(target: number | undefined): void;
		readonly target: Getter<number>;
		watch(max: number): Bandwidth.Viewer;
	}
}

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
		timestamps(name: string): Meta.Consumer;
		track(name: string): Track.Consumer;
		tracks(): Broadcast.Tracks;
		tracksWith(_options: Broadcast.TracksOptions): Broadcast.TracksUpdateCursor;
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
		serveTimestamps(): void;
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
	export type TracksOptions = {
		resync: true;
	};
	export type TracksUpdate = Broadcast.TracksEvent | {
		kind: "incomplete";
	};
	export class TracksUpdateCursor {
		[Symbol.asyncIterator](): AsyncGenerator<Broadcast.TracksUpdate, void, undefined>;
		close(): void;
		next(): Promise<Broadcast.TracksUpdate | undefined>;
	}
}

export * as Clock from "@moq/clock";

export namespace Connection {
	export interface AcceptProps {
		consume?: Origin.Producer;
		cost?: Origin.Cost;
		implementation?: string;
		publish?: Origin.Consumer;
		signal?: AbortSignal;
		timeout?: Duration | null;
		transport: WebTransport;
		url: URL;
		versions?: readonly string[];
	}
	export type Backoff = {
		healthy?: Duration;
		initial?: Duration;
		max?: Duration | null;
		multiplier?: number;
		timeout?: Duration | null;
	};
	export interface CertificateHash {
		algorithm?: "sha-256";
		value: BufferSource | string;
	}
	export interface ConnectProps {
		auth?: Auth.Handle;
		consume?: Origin.Producer;
		cost?: Origin.Cost;
		implementation?: string;
		publish?: Origin.Consumer;
		setupToken?: Connection.SetupToken;
		signal?: AbortSignal;
		timeout?: Duration | null;
		tokens?: readonly string[];
		transport?: WebTransport;
		url: URL;
		urlAuth?: boolean;
		versions?: readonly string[];
		viewers?: Bandwidth.Viewers;
		websocket?: Connection.WebSocketProps;
		webtransport?: Connection.WebTransportProps;
	}
	export class Dial {
		fail(err: Error): void;
		readonly failure?: Error;
		present(tokens: readonly string[]): void;
		readonly signal: AbortSignal;
		readonly url: URL;
	}
	export let Dials: typeof Connection.Dials;
	export class Dials {
		constructor();
		next(): Promise<Connection.Dial | undefined>;
	}
	export interface Goaway {
		readonly timeout?: Duration;
		readonly uri: string;
	}
	export interface Handover {
		handover?: Duration;
		redirect?: Connection.Redirect;
	}
	export type Liveness = "live" | "stale";
	export interface Probe {
		estimatedRecvRate?: number;
		rtt?: Duration;
	}
	export interface Props {
		backoff?: Connection.Backoff;
		consume?: Origin.Producer;
		cost?: Origin.Cost;
		enabled?: Signal<boolean> | boolean;
		goaway?: Connection.Handover;
		publish?: Origin.Consumer;
		share?: boolean;
		signal?: never;
		timeout?: Duration | null;
		tokens?: Connection.Dials | Signal<readonly string[]> | readonly string[];
		transport?: never;
		url?: URL | Signal<URL | undefined>;
		urlAuth?: boolean;
		versions?: Signal<readonly string[] | undefined> | readonly string[];
		websocket?: Connection.WebSocketProps;
		webtransport?: Connection.WebTransportProps;
	}
	export type Redirect = "follow" | "ignore" | "same-host";
	export interface Sample extends Connection.Stats {
		at: Instant;
	}
	export interface Session {
		abort(): void;
		announced(prefix?: Path.Valid, options?: Announce.Options): Announce.Consumer;
		readonly auth: Auth.Handle;
		close(): Promise<void>;
		readonly closed: GetPromise<Error | null>;
		consumeBroadcast?(path: Path.Valid | string): Broadcast.Consumer;
		readonly draining: GetPromise<Connection.Goaway>;
		readonly liveness: Getter<Connection.Liveness> | undefined;
		readonly peerImplementation: Promise<string | undefined>;
		readonly probe: Getter<Connection.Probe>;
		stats(): Promise<Connection.Stats>;
		readonly transport: Connection.Transport;
		readonly url: URL;
		readonly version: string;
	}
	export interface SetupToken {
		kind: bigint;
		value: Uint8Array;
	}
	export interface Stats {
		bytesLost?: number;
		bytesReceived?: number;
		bytesSent?: number;
		creditStalled?: Duration;
		creditStalls?: number;
		datagramsUnrouted?: number;
		estimatedSendRate?: number;
		packetsLost?: number;
		packetsReceived?: number;
		packetsSent?: number;
		rtt?: Duration;
	}
	export type Status = "connected" | "connecting" | "disconnected";
	export interface TokenStatus {
		readonly grant: Auth.Grant | undefined;
		readonly verdict: Error | null | undefined;
	}
	export type Transport = "websocket" | "webtransport";
	export interface WebSocketProps {
		delay?: Duration;
		enabled?: boolean;
		idleTimeout?: Duration | null;
		maxStreams?: number;
		receiveWindow?: number;
		streamReceiveWindow?: number;
		url?: URL;
	}
	export interface WebTransportProps extends Omit<WebTransportOptions, "protocols" | "serverCertificateHashes"> {
		enabled?: boolean;
		serverCertificate?: BufferSource | string;
		serverCertificateHashes?: Connection.CertificateHash[];
	}
}

export class Connection {
	constructor(props?: Connection.Props);
	static readonly accept: ({ ... }: Connection.AcceptProps) => Promise<Connection.Session>;
	readonly allocator: Getter<Bandwidth.Handle | undefined>;
	announced(prefix?: Path.Valid, options?: Announce.Options): Announce.Consumer;
	answered(): Promise<void>;
	readonly auth: Getter<Auth.Handle | undefined>;
	static readonly certificateHash: (cert: BufferSource | string) => Promise<Uint8Array<ArrayBuffer>>;
	static readonly checkVersions: (versions: readonly string[]) => string[];
	close(abort?: Error): void;
	get closed(): GetPromise<Error | null>;
	static readonly connect: (props: Connection.ConnectProps) => Promise<Connection.Session>;
	consumeBroadcast(path: Path.Valid | string): Broadcast.Consumer | undefined;
	enabled: Signal<boolean>;
	readonly error: Getter<Error | undefined>;
	readonly failure: Getter<Error | undefined>;
	static readonly isWebTransportSupported: () => boolean;
	readonly liveness: Getter<Connection.Liveness | undefined>;
	readonly origin: Getter<Origin.Table | undefined>;
	readonly probe: Getter<Connection.Probe | undefined>;
	retry(): void;
	readonly sample: Getter<Connection.Sample | undefined>;
	stats(): Promise<Connection.Stats | undefined>;
	readonly status: Getter<Connection.Status>;
	readonly transport: Getter<Connection.Transport | undefined>;
	url: Signal<URL | undefined>;
	versions: Signal<readonly string[] | undefined>;
	readonly viewers: Getter<Pick<Bandwidth.Viewers, "setTarget" | "target" | "watch"> | undefined>;
	watch(token: string): Getter<Connection.TokenStatus>;
}

export namespace Datagram {
	export class Consumer {
		clone(): Datagram.Consumer;
		close(error?: Error): void;
		info(): Promise<Datagram.Info>;
		readonly name: string;
		get priority(): number;
		recv(): Promise<Datagram.Datagram | undefined>;
		setPriority(value: number): void;
	}
	export interface Datagram {
		payload: Uint8Array;
		timestamp: Time.Timestamp;
	}
	export interface Info {
		priority: number;
		timescale: Time.Timescale | null;
	}
	export class Producer {
		constructor(name: string, properties: Partial<Datagram.Info>);
		close(): void;
		get closed(): GetPromise<Error | null>;
		consume(): Datagram.Consumer;
		finish(): void;
		info(): Promise<Datagram.Info>;
		readonly name: string;
		get priority(): Getter<number | undefined>;
		write(datagram: Datagram.Datagram): void;
	}
}

export namespace Errors {
	export class ConnectTimeout extends Error {
		constructor(timeout: Duration);
		readonly timeout: Duration;
	}
	export class Dropped extends Error {
		constructor(message?: string);
	}
	export class FrameTooLarge extends Errors.Stream {
		constructor(options?: {
			cause?: unknown;
		});
	}
	export class GroupTooLarge extends Errors.Stream {
		constructor(options?: {
			cause?: unknown;
		});
	}
	export class NotFound extends Errors.Stream {
		constructor(what: string, options?: {
			cause?: unknown;
		});
	}
	export class ProtocolViolation extends Error {
		constructor(message: string, options?: {
			cause?: unknown;
			code?: SessionCode;
		});
		readonly code: SessionCode;
	}
	export class RefusedRedirect extends Error {
		constructor(reason: string);
	}
	export const Retry: Readonly<{
		readonly Never: "never";
		readonly Reroute: "reroute";
		readonly Same: "same";
	}>;
	export type Retry = typeof Errors.Retry[keyof typeof Errors.Retry];
	export class Session extends Error {
		constructor(code: SessionCode, options?: {
			cause?: unknown;
			reason?: string;
		});
		readonly code: SessionCode;
	}
	export class Skipped extends Error {
		constructor(start: bigint);
		readonly start: bigint;
	}
	export class Stream extends Error {
		constructor(code: StreamCode, options?: Errors.StreamOptions);
		readonly code: StreamCode;
	}
	export class StreamCredit extends Error {
		constructor();
	}
	export interface StreamOptions {
		cause?: unknown;
		message?: string;
		reason?: string;
	}
	export class TimestampMismatch extends Errors.Stream {
		constructor(options?: {
			cause?: unknown;
		});
	}
	export class TooFarBehind extends Errors.Stream {
		constructor(options?: {
			cause?: unknown;
		});
	}
	export function retry(err: unknown): Errors.Retry;
}

export namespace Frame {
	export class Consumer {
		get created(): Instant | undefined;
		readonly index: number;
		readAll(): Promise<Uint8Array>;
		readChunk(): Promise<Uint8Array | undefined>;
		readonly size: number;
		readonly timestamp: Time.Timestamp;
	}
	export interface Info {
		size: number;
		timestamp: Time.Timestamp;
	}
	export class Producer {
		abort(): void;
		finish(): Group.Producer;
		get remaining(): number;
		readonly size: number;
		readonly timestamp: Time.Timestamp;
		write(chunk: Uint8Array): void;
	}
}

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
		writeTimestamp(timestamp: Time.Timestamp): void;
	}
	export interface ReadOptions {
		from?: number;
	}
}

export namespace Identity {
	export interface Minted {
		get text(): string;
		toString(): string;
	}
	export type Named = string & {
		readonly _brand: "identity";
	};
	export type Valid = Identity.Minted | Identity.Named;
	export function isMinted(identity: Identity.Valid): identity is Identity.Minted;
	export function parse(text: string): Identity.Named;
	export function random(): Identity.Named;
	export function text(identity: Identity.Valid): string;
}

export namespace Meta {
	export class Consumer {
		readonly name: string;
		subscribe(options?: Track.Subscription): Meta.Subscriber;
	}
	export interface Frame {
		size: number | undefined;
		timestamp: Frame.Info["timestamp"];
	}
	export class Group {
		close(): void;
		get end(): bigint | undefined;
		finished(): Promise<number>;
		get index(): number;
		nextFrame(): Promise<Meta.Frame | undefined>;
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

export namespace Path {
	export { InvalidPrefix } from "@moq/net/prefix";
	export { Prefix } from "@moq/net/prefix";
	export { Prefixes } from "@moq/net/prefix";
	export type Relative = string & {
		__brand: "Relative";
	};
	export type Valid = string & {
		__brand: "Name";
	};
	export function empty(): Path.Valid;
	export { escape } from "@moq/net/prefix";
	export function from(...paths: string[]): Path.Valid;
	export function hasPrefix(prefix: Path.Valid, path: Path.Valid): boolean;
	export function head(path: Path.Valid, n: number): Path.Valid | undefined;
	export function join(path: Path.Valid, other: Path.Valid): Path.Valid;
	export function normalizeRelative(rel: string): Path.Relative;
	export function parts(path: Path.Valid): string[];
	export function relative(target: Path.Valid, base: Path.Valid): Path.Relative | undefined;
	export function resolve(base: Path.Valid, rel: Path.Relative): Path.Valid;
	export function stripPrefix(prefix: Path.Valid, path: Path.Valid): Path.Valid | null;
	export function tryJoin(path: Path.Valid, other: Path.Valid): Path.Valid | undefined;
	export function tryResolve(base: Path.Valid, rel: Path.Relative): Path.Valid | undefined;
	export { unescape } from "@moq/net/prefix";
}

export const SessionCode: Readonly<{
	readonly Cancel: SessionCode;
	readonly Expired: SessionCode;
	readonly GoawayTimeout: SessionCode;
	readonly Internal: SessionCode;
	readonly MalformedAuthToken: SessionCode;
	readonly ProtocolViolation: SessionCode;
	readonly Timeout: SessionCode;
	readonly TooManyRequests: SessionCode;
	readonly Unauthorized: SessionCode;
	readonly Unsupported: SessionCode;
	readonly Version: SessionCode;
	readonly app: (code: number) => SessionCode;
}>;

export type SessionCode = number & {
	readonly [SESSION_CODE]: true;
};

export * as Signals from "@moq/signals";

export const StreamCode: Readonly<{
	readonly Cancel: StreamCode;
	readonly ControlTimeout: StreamCode;
	readonly DeliveryTimeout: StreamCode;
	readonly Evicted: StreamCode;
	readonly FrameTooLarge: StreamCode;
	readonly GoingAway: StreamCode;
	readonly GroupTooLarge: StreamCode;
	readonly Internal: StreamCode;
	readonly MalformedTrack: StreamCode;
	readonly NotFound: StreamCode;
	readonly NotSupported: StreamCode;
	readonly Old: StreamCode;
	readonly SessionClosed: StreamCode;
	readonly Skip: StreamCode;
	readonly TimestampMismatch: StreamCode;
	readonly TooFarBehind: StreamCode;
	readonly Unauthorized: StreamCode;
	readonly Unroutable: StreamCode;
	readonly WrongSize: StreamCode;
	readonly app: (code: number) => StreamCode;
}>;

export type StreamCode = number & {
	readonly [STREAM_CODE]: true;
};

export namespace Time {
	export const Timescale: ((unitsPerSecond: number) => Time.Timescale) & {
		MICRO: Time.Timescale;
		MILLI: Time.Timescale;
		NANO: Time.Timescale;
		SECOND: Time.Timescale;
	};
	export type Timescale = number & {
		readonly _brand: "timescale";
	};
	export class Timestamp {
		constructor(value: number, scale: Time.Timescale);
		as(scale: Time.Timescale): number;
		asMicros(): number;
		asMillis(): number;
		asNanos(): number;
		asSecs(): number;
		static fromMicros(us: number): Time.Timestamp;
		static fromMillis(ms: number): Time.Timestamp;
		static fromNanos(ns: number): Time.Timestamp;
		static fromSecs(secs: number): Time.Timestamp;
		isBefore(other: Time.Timestamp): boolean;
		static now(): Time.Timestamp;
		readonly scale: Time.Timescale | undefined;
		static unscaled(key: bigint | number): Time.Timestamp;
		readonly value: number;
	}
}

export interface Timed<T> {
	at: Time.Timestamp;
	value: T;
}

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
		appendMetadata(start: Time.Timestamp): Group.Producer;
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
		createMetadata(start: Time.Timestamp): Group.Producer;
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

export namespace Varint {
	export function decode(buf: Uint8Array): [number, Uint8Array];
	export function decodeBigInt(buf: Uint8Array): [bigint, Uint8Array];
	export function encode(v: bigint | number): Uint8Array;
}
```
