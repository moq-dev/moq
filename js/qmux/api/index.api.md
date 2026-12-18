# `@moq/qmux`

```ts
import { Duration } from "@moq/clock";

export interface AcceptOptions extends Pick<SessionOptions, "config" | "sendBufferSize"> {
	protocol?: string;
}

export interface BidirectionalStream {
	readonly readable: ReceiveStream;
	readonly writable: SendStream;
}

export interface CloseInfo {
	closeCode?: number;
	reason?: string;
}

export interface Config {
	handshakeTimeout?: Duration | null;
	idleTimeout?: Duration | null;
	maxDatagramFrameSize?: null | number;
	maxRecordSize?: number;
	maxStreams?: number;
	receiveWindow?: number;
	streamReceiveWindow?: number;
}

export interface Datagrams {
	incomingHighWaterMark: number;
	incomingMaxAge: null | number;
	readonly maxDatagramSize: number;
	outgoingHighWaterMark: number;
	outgoingMaxAge: null | number;
	readonly readable: ReadableStream<Uint8Array>;
	readonly writable: WritableStream<Uint8Array>;
}

export interface ReceiveStream extends ReadableStream<Uint8Array> {
	readonly resetSignal: AbortSignal;
}

export interface SendStream extends WritableStream<Uint8Array> {
	getStats(): Promise<SendStreamStats>;
	readonly reliableReset: boolean;
	resetAt(offset: number, reason?: unknown): void;
	sendOrder: number;
}

export interface SendStreamOptions {
	sendOrder?: number;
	waitUntilAvailable?: boolean;
}

export interface SendStreamStats {
	bytesAcknowledged: number;
	bytesSent: number;
	bytesWritten: number;
}

export class Session {
	constructor(source: URL | WebSocket | WebSocketLike | WebSocketStreamLike | string, options?: SessionOptions);
	static accept(socket: WebSocket | WebSocketLike | WebSocketStreamLike, options?: AcceptOptions): Session;
	close(info?: CloseInfo): void;
	readonly closed: Promise<CloseInfo>;
	get congestionControl(): "default";
	createBidirectionalStream(options?: SendStreamOptions): Promise<BidirectionalStream>;
	createUnidirectionalStream(options?: SendStreamOptions): Promise<SendStream>;
	get datagrams(): Datagrams;
	getStats(): Promise<{
		creditStalled?: Duration;
		creditStalls?: number;
		datagrams: {};
	}>;
	readonly incomingBidirectionalStreams: ReadableStream<BidirectionalStream>;
	readonly incomingUnidirectionalStreams: ReadableStream<ReceiveStream>;
	get probes(): boolean;
	get protocol(): string;
	readonly ready: Promise<void>;
	get reliability(): "reliable-only";
	setSendBufferSize(bytes: number): void;
	get stale(): boolean;
	staleChanged(): Promise<void>;
	readonly transport: "websocket";
}

export class SessionError extends Error {
	constructor(message: string, options?: {
		cause?: unknown;
	});
	readonly source: "session";
	readonly streamErrorCode: null;
}

export interface SessionOptions {
	config?: Config;
	protocols?: string[];
	requireProtocol?: boolean;
	requireUnreliable?: boolean;
	sendBufferSize?: number;
	serverCertificateHashes?: readonly unknown[];
	versions?: Record<string, Version | Version[] | null>;
}

export class StreamError extends Error {
	constructor(code: number, message?: string);
	readonly source: "stream";
	readonly streamErrorCode: number;
}

export type Version = "qmux-00" | "qmux-01" | "qmux-02";

export interface WebSocketLike {
	binaryType: string;
	readonly bufferedAmount: number;
	close(code?: number, reason?: string): void;
	readonly extensions: string;
	onclose: ((ev: {
		code?: number;
		reason?: string;
	}) => void) | null;
	onerror: ((ev: unknown) => void) | null;
	onmessage: ((ev: {
		data: unknown;
	}) => void) | null;
	onopen: ((ev: unknown) => void) | null;
	readonly protocol: string;
	readonly readyState: number;
	send(data: ArrayBufferLike | ArrayBufferView | string): void;
	readonly url?: string;
}

export interface WebSocketStreamCloseEvent {
	closeCode: number;
	reason: string;
}

export interface WebSocketStreamCloseInfo {
	closeCode?: number;
	reason?: string;
}

export type WebSocketStreamData = Uint8Array | string;

export interface WebSocketStreamLike {
	close(closeInfo?: WebSocketStreamCloseInfo): void;
	readonly closed: Promise<WebSocketStreamCloseEvent>;
	readonly opened: Promise<WebSocketStreamOpenEvent>;
	setHighWaterMark?(bytes: number): void;
	readonly url: string;
}

export interface WebSocketStreamOpenEvent {
	extensions: string;
	protocol: string;
	readable: ReadableStream<WebSocketStreamData>;
	writable: WritableStream<WebSocketStreamData>;
}

export function selectSubprotocol(offered: null | readonly string[] | string | undefined, options?: Pick<SessionOptions, "protocols" | "requireProtocol" | "versions">): string | undefined;
```
