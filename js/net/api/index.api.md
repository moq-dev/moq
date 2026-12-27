# `@moq/net`

```ts
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Signal } from "@moq/signals";

export * as Clock from "@moq/clock";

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
	readonly diagnostics: Connection.Diagnostics;
	enabled: Signal<boolean>;
	readonly error: Getter<Error | undefined>;
	readonly failure: Getter<Error | undefined>;
	static readonly isWebTransportSupported: () => boolean;
	readonly liveness: Getter<Connection.Liveness | undefined>;
	readonly origin: Getter<Origin.Table | undefined>;
	readonly probe: Getter<Connection.Probe | undefined>;
	readonly reconnects: Getter<number>;
	retry(): void;
	readonly sample: Getter<Connection.Sample | undefined>;
	stats(): Promise<Connection.Stats | undefined>;
	readonly status: Getter<Connection.Status>;
	readonly transport: Getter<Connection.Transport | undefined>;
	url: Signal<URL | undefined>;
	readonly version: Getter<string | undefined>;
	versions: Signal<readonly string[] | undefined>;
	readonly viewers: Getter<Pick<Bandwidth.Viewers, "setTarget" | "target" | "watch"> | undefined>;
	watch(token: string): Getter<Connection.TokenStatus>;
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

export interface Timed<T> {
	at: Time.Timestamp;
	value: T;
}

export function extractJwt(input: URL | string): string | undefined;

export function redactUrl(input: URL | string): string;
```
