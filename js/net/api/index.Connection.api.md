# `@moq/net` `Connection`

```ts
import { Duration } from "@moq/clock";
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";
import { Instant } from "@moq/clock";
import { Signal } from "@moq/signals";

export namespace Connection {
	export interface AcceptProps {
		consume?: Origin.Producer;
		cost?: Origin.Cost;
		implementation?: string;
		publish?: Origin.Consumer;
		signal?: AbortSignal;
		timeout?: Duration | null;
		transport: Connection.WebTransportLike;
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
		value: ArrayBuffer | ArrayBufferView<ArrayBuffer> | string;
	}
	export type ConnectProps = {
		auth?: Auth.Handle;
		consume?: Origin.Producer;
		cost?: Origin.Cost;
		implementation?: string;
		publish?: Origin.Consumer;
		signal?: AbortSignal;
		timeout?: Duration | null;
		url: URL;
		viewers?: Bandwidth.Viewers;
	} & ({
		setupToken: Connection.SetupToken;
		tokens?: never;
		urlAuth?: never;
	} | {
		setupToken?: never;
		tokens?: readonly string[];
		urlAuth?: boolean;
	}) & ({
		transport: Connection.WebTransportLike;
		urlAuth?: never;
		versions?: never;
		websocket?: never;
		webtransport?: never;
	} | {
		transport?: never;
		versions?: readonly string[];
	}) & ({
		websocket?: Connection.WebSocketProps | false;
		webtransport?: Connection.WebTransportProps;
	} | {
		websocket?: Connection.WebSocketProps;
		webtransport?: Connection.WebTransportProps | false;
	});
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
		minRtt?: Duration;
		rtt?: Duration;
	}
	export type Props = {
		enabled?: Signal<boolean> | boolean;
		signal?: never;
		transport?: never;
		url?: URL | Signal<URL | undefined>;
		versions?: Signal<readonly string[] | undefined> | readonly string[];
	} & ({
		backoff?: Connection.Backoff;
		consume?: Origin.Producer;
		cost?: Origin.Cost;
		goaway?: Connection.Handover;
		publish?: Origin.Consumer;
		share?: false;
		timeout?: Duration | null;
		tokens?: Connection.Dials | Signal<readonly string[]> | readonly string[];
		urlAuth?: boolean;
	} | {
		backoff?: never;
		consume?: never;
		cost?: never;
		goaway?: never;
		publish?: never;
		share: true;
		timeout?: never;
		tokens?: never;
		urlAuth?: never;
		websocket?: never;
		webtransport?: never;
	}) & ({
		websocket?: Connection.WebSocketProps | false;
		webtransport?: Connection.WebTransportProps;
	} | {
		websocket?: Connection.WebSocketProps;
		webtransport?: Connection.WebTransportProps | false;
	});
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
		consumeBroadcast(path: Path.Valid | string): Broadcast.Consumer;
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
		minRtt?: Duration;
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
		idleTimeout?: Duration | null;
		maxStreams?: number;
		receiveWindow?: number;
		streamReceiveWindow?: number;
		url?: URL;
	}
	export interface WebTransportLike {
		close(info?: {
			closeCode?: number;
			reason?: string;
		}): void;
		readonly closed: Promise<{
			closeCode?: number;
			reason?: string;
		}>;
		createBidirectionalStream(options?: {
			sendOrder?: number;
			waitUntilAvailable?: boolean;
		}): Promise<{
			readonly readable: ReadableStream<Uint8Array>;
			readonly writable: WritableStream<Uint8Array>;
		}>;
		createUnidirectionalStream(options?: {
			sendOrder?: number;
			waitUntilAvailable?: boolean;
		}): Promise<WritableStream<Uint8Array>>;
		readonly datagrams: {
			createWritable?(options?: {
				sendOrder?: number;
			}): WritableStream<Uint8Array> & {
				sendOrder?: number;
			};
			readonly maxDatagramSize: number;
			readonly readable: ReadableStream<Uint8Array>;
			readonly writable?: WritableStream<Uint8Array>;
		};
		getStats?(): Promise<object>;
		readonly incomingBidirectionalStreams: ReadableStream<{
			readonly readable: ReadableStream<Uint8Array>;
			readonly writable: WritableStream<Uint8Array>;
		}>;
		readonly incomingUnidirectionalStreams: ReadableStream<ReadableStream<Uint8Array>>;
		readonly protocol?: string;
		readonly ready: Promise<void>;
	}
	export interface WebTransportProps {
		allowPooling?: boolean;
		congestionControl?: "default" | "low-latency" | "throughput";
		requireUnreliable?: boolean;
		serverCertificate?: ArrayBuffer | ArrayBufferView<ArrayBuffer> | string;
		serverCertificateHashes?: Connection.CertificateHash[];
	}
}
```
