/** A ponyfill for the WHATWG [`WebSocketStream`][spec] API.
 *
 * `WebSocketStream` exposes a WebSocket as a pair of streams -
 * `{ readable, writable }` - with backpressure on the writable. It currently
 * ships only in Chromium. This module wraps a plain `WebSocket` to present the
 * same surface (`opened`, `closed`, `close()`), applying write backpressure by
 * polling `bufferedAmount` against a configurable high-water mark.
 *
 * Note: a ponyfill can only *approximate* backpressure via `bufferedAmount`;
 * the native API observes the real send buffer. When the native API is present,
 * prefer it via {@link openWebSocketStream}.
 *
 * [spec]: https://github.com/ricea/websocketstream-explainer
 */

import { Duration, sleep } from "@moq/clock";

/** The data yielded by the readable / accepted by the writable. */
export type WebSocketStreamData = Uint8Array | string;

/** Resolved value of {@link WebSocketStreamLike.opened}. */
export interface WebSocketStreamOpenEvent {
	/** The messages the peer sends. */
	readable: ReadableStream<WebSocketStreamData>;
	/** The messages to send to the peer. */
	writable: WritableStream<WebSocketStreamData>;
	/** The extensions the server selected. */
	extensions: string;
	/** The subprotocol the server selected, or empty. */
	protocol: string;
}

/** Resolved value of {@link WebSocketStreamLike.closed}. */
export interface WebSocketStreamCloseEvent {
	/** The close code the connection ended with. */
	closeCode: number;
	/** The close reason the connection ended with. */
	reason: string;
}

/** Argument to {@link WebSocketStreamLike.close}. */
export interface WebSocketStreamCloseInfo {
	/** The close code to send. */
	closeCode?: number;
	/** The close reason to send. */
	reason?: string;
}

/** The common shape implemented by both the native API and this ponyfill. */
export interface WebSocketStreamLike {
	/** The URL the socket connected to. */
	readonly url: string;
	/** Resolves with the streams once the handshake completes. */
	readonly opened: Promise<WebSocketStreamOpenEvent>;
	/** Resolves once the connection closes. */
	readonly closed: Promise<WebSocketStreamCloseEvent>;
	/** Close the connection, with an optional code and reason. */
	close(closeInfo?: WebSocketStreamCloseInfo): void;
	/** Ponyfill-only: resize the write-backpressure high-water mark at runtime.
	 *  Absent on the native API, which sizes its own send buffer - callers should treat it as optional. */
	setHighWaterMark?(bytes: number): void;
}

/** A {@link WebSocketStreamOpenEvent} whose binary messages may also arrive as
 *  `ArrayBuffer`, as Chromium's native API yields them. */
interface TransportOpenEvent extends Omit<WebSocketStreamOpenEvent, "readable"> {
	readable: ReadableStream<WebSocketStreamData | ArrayBuffer>;
}

/** What a session runs over: any {@link WebSocketStreamLike}, or the native API, whose
 *  chunks the session's read loop normalizes rather than a stream piped in between. */
export interface Transport extends Omit<WebSocketStreamLike, "opened"> {
	readonly opened: Promise<TransportOpenEvent>;
}

interface NativeWebSocketStreamLike {
	readonly url: string;
	readonly opened: Promise<TransportOpenEvent>;
	// Optional fields, as the spec's dictionary declares them. Deno's declarations name
	// the code `code`, though its runtime reads and reports `closeCode`.
	readonly closed: Promise<WebSocketStreamCloseInfo>;
	close(closeInfo?: WebSocketStreamCloseInfo): void;
}

type NativeWebSocketStreamConstructor = new (
	url: string,
	options?: Pick<WebSocketStreamOptions, "protocols" | "signal">,
) => NativeWebSocketStreamLike;

/** The slice of the `WebSocket` API this ponyfill relies on, satisfied by Node's `ws`.
 *  The platform `WebSocket` (browser, Deno, Bun) is accepted as itself. */
export interface WebSocketLike {
	/** How binary messages arrive; set to `arraybuffer`. */
	binaryType: string;
	/** Absent on some server-side implementations; only used to report
	 *  {@link WebSocketStreamLike.url} for an adopted socket. */
	readonly url?: string;
	/** Bytes queued to send but not yet sent. */
	readonly bufferedAmount: number;
	/** The connection state, as the `WebSocket` constants number it. */
	readonly readyState: number;
	/** The subprotocol the server selected, or empty. */
	readonly protocol: string;
	/** The extensions the server selected. */
	readonly extensions: string;
	/** Queue a message to send. */
	send(data: string | ArrayBufferLike | ArrayBufferView): void;
	/** Close the connection, with an optional code and reason. */
	close(code?: number, reason?: string): void;
	/** Called once the handshake completes. */
	onopen: ((ev: unknown) => void) | null;
	/** Called with each message received. */
	onmessage:
		| ((ev: {
				/** The message payload. */
				data: unknown;
		  }) => void)
		| null;
	/** Called when the connection fails. */
	onerror: ((ev: unknown) => void) | null;
	/** Called once the connection closes. */
	onclose:
		| ((ev: {
				/** The close code, if the peer sent one. */
				code?: number;
				/** The close reason, if the peer sent one. */
				reason?: string;
		  }) => void)
		| null;
}

/** A socket the ponyfill can wrap. The platform `WebSocket` types its event handlers
 *  too precisely to fit {@link WebSocketLike}, so it is named on its own. */
export type Socket = WebSocketLike | WebSocket;

/** Constructor for a {@link WebSocketLike} (e.g. the global `WebSocket` or `ws`). */
export type WebSocketConstructor = new (url: string, protocols?: string | string[]) => WebSocketLike;

export interface WebSocketStreamOptions {
	/** Subprotocols to advertise via `Sec-WebSocket-Protocol`. */
	protocols?: string[];
	/** Abort the connection. */
	signal?: AbortSignal;
	/** Ponyfill-only: the `WebSocket` implementation to use. Defaults to
	 *  `globalThis.WebSocket`. Pass Node's `ws` when there is no global. */
	webSocket?: WebSocketConstructor;
	/** Ponyfill-only: write backpressure kicks in once `bufferedAmount` exceeds
	 *  this many bytes. Defaults to 64 KiB. */
	highWaterMark?: number;
}

const OPEN = 1;
const CLOSED = 3;
const DEFAULT_HIGH_WATER_MARK = 64 * 1024;

/** WebSocket close codes outside 1000 / 3000–4999 are rejected by `close()`. */
function validCloseCode(code: number | undefined): code is number {
	return code !== undefined && (code === 1000 || (code >= 3000 && code <= 4999));
}

/** Keep the useful part of an implementation-specific WebSocket failure, passing each piece through `clean`. */
function websocketErrorDetail(
	value: unknown,
	clean: (text: string) => string,
	seen = new Set<unknown>(),
	depth = 0,
): string | undefined {
	if (value === undefined || value === null || depth > 8) return undefined;
	if (typeof value === "string") return value ? clean(value) : undefined;
	if (typeof value === "number" || typeof value === "bigint") return String(value);
	if ((typeof value !== "object" && typeof value !== "function") || seen.has(value)) return undefined;
	seen.add(value);

	const error = value as { message?: unknown; code?: unknown; cause?: unknown };
	const message = typeof error.message === "string" && error.message ? clean(error.message) : undefined;
	const code =
		typeof error.code === "string" || typeof error.code === "number" || typeof error.code === "bigint"
			? clean(String(error.code))
			: undefined;
	const own = message && code && !message.includes(code) ? `${message} (${code})` : (message ?? code);
	const cause = websocketErrorDetail(error.cause, clean, seen, depth + 1);
	if (!cause || cause === own || own?.includes(cause)) return own;
	return own ? `${own} (${cause})` : cause;
}

/** Reduce URLs that implementations include in failures to their origins.
 *
 *  Implementations may print a URL as the caller spelled it, spaces included, so only a closing
 *  quote reliably ends one. All that follows an unquoted URL goes with it. */
function sanitizeWebSocketDetail(detail: string, source: string): string {
	// An adopted socket may not know its URL.
	let fallback = "[redacted URL]";
	try {
		fallback = new URL(source).origin;
	} catch {}

	return detail.replace(
		/(['"`])((?:wss?|https?):\/\/[\s\S]*)\1(?!\w)|(?:wss?|https?):\/\/[\s\S]*/gi,
		(value: string, quote = "", url = value) => {
			let origin = fallback;
			// With a space before the path, prose and userinfo look alike, so no host is certain.
			if (/^\w+:\/\/[^\s/?#\\]+(?:[/?#\\]|$)/.test(url)) {
				try {
					origin = new URL(url).origin;
				} catch {}
			}
			return `${quote}${origin}${quote}`;
		},
	);
}

/** Describe a close using the same details for opened, closed, and write failures. */
function websocketCloseError({ closeCode, reason }: WebSocketStreamCloseEvent): Error {
	const detail = reason ? ` (code ${closeCode}: ${reason})` : ` (code ${closeCode})`;
	return new Error(`WebSocket closed${detail}`);
}

/** Resolve once `bufferedAmount` drains below the mark (write backpressure).
 *  The mark is read live via `highWaterMark()` on every check, so a runtime
 *  resize (see {@link WebSocketStream.setHighWaterMark}) takes effect mid-drain.
 *  Returns `undefined` synchronously when there's already room - no microtask
 *  on the hot path. */
function drain(
	ws: Socket,
	highWaterMark: () => number,
	rejectAfterClose: () => Promise<never>,
): Promise<void> | undefined {
	if (ws.bufferedAmount <= highWaterMark()) return undefined;
	return (async () => {
		while (ws.bufferedAmount > highWaterMark()) {
			// The socket closed mid-write: reject so the failure propagates rather
			// than resolving the write as if it had succeeded.
			if (ws.readyState !== OPEN) return rejectAfterClose();
			await sleep(Duration.millis(10));
		}
	})();
}

/** The bytes `chunk` adds to `bufferedAmount`. */
function byteLength(chunk: WebSocketStreamData): number {
	return typeof chunk === "string" ? new TextEncoder().encode(chunk).byteLength : chunk.byteLength;
}

/** The platform `WebSocket.send` refuses a view over shared memory, so copy one out. */
function sendable(chunk: WebSocketStreamData): string | Uint8Array<ArrayBuffer> {
	if (typeof chunk === "string" || chunk.buffer instanceof ArrayBuffer)
		return chunk as string | Uint8Array<ArrayBuffer>;
	return new Uint8Array(chunk);
}

/** A `WebSocketStream` implemented over a plain `WebSocket`. */
export class WebSocketStream implements WebSocketStreamLike {
	readonly url: string;
	readonly opened: Promise<WebSocketStreamOpenEvent>;
	readonly closed: Promise<WebSocketStreamCloseEvent>;
	#ws: Socket;
	#highWaterMark: number;

	/** Dial `url`, or wrap a socket you already have (see {@link WebSocketStream.adopt}). */
	constructor(source: string | Socket, options: WebSocketStreamOptions = {}) {
		let ws: Socket;
		if (typeof source === "string") {
			const Ctor = options.webSocket ?? (globalThis as { WebSocket?: WebSocketConstructor }).WebSocket;
			if (!Ctor) {
				throw new Error("No WebSocket implementation found; pass options.webSocket");
			}
			ws = new Ctor(source, options.protocols);
			this.url = source;
		} else {
			ws = source;
			this.url = source.url ?? "";
		}
		ws.binaryType = "arraybuffer";
		this.#ws = ws;
		this.#highWaterMark = Math.max(1, Math.floor(options.highWaterMark ?? DEFAULT_HIGH_WATER_MARK));

		const opened = Promise.withResolvers<WebSocketStreamOpenEvent>();
		const closed = Promise.withResolvers<WebSocketStreamCloseEvent>();
		this.opened = opened.promise;
		this.closed = closed.promise;
		// Avoid unhandled-rejection noise if a caller only awaits `closed`.
		this.opened.catch(() => {});
		// Give consumers the peer's close code and reason before a failed write can end their session.
		const rejectAfterClose = () =>
			closed.promise.then((close) => {
				throw websocketCloseError(close);
			});

		// The socket's lifecycle: once `closed`, every half has been settled with `error`.
		let state: { kind: "live" } | { kind: "closed"; error: Error } = { kind: "live" };
		// Removes the abort listener once the socket ends, so a long-lived signal
		// doesn't keep every closed socket reachable.
		const cleanup = new AbortController();

		// Cleared once the readable ends, since a closing socket still delivers frames
		// already in flight and enqueueing into a closed controller throws.
		let controller: ReadableStreamDefaultController<WebSocketStreamData> | undefined;
		let writer: WritableStreamDefaultController | undefined;
		const readable = new ReadableStream<WebSocketStreamData>({
			start: (c) => {
				controller = c;
			},
			cancel: () => {
				controller = undefined;
				ws.close();
			},
		});

		// Bytes written to the writable but not yet handed to the socket, and each queued
		// chunk's size as measured on entry, since a resizable buffer can change it later.
		let queued = 0;
		const sizes: number[] = [];
		const writable = new WritableStream<WebSocketStreamData>(
			{
				start: (c) => {
					writer = c;
				},
				write: (chunk) => {
					queued -= sizes.shift() ?? 0;
					if (state.kind === "closed") throw state.error;
					// In CLOSING, send() silently drops data before onclose reports the peer's reason.
					if (ws.readyState !== OPEN) return rejectAfterClose();
					ws.send(sendable(chunk));
					return drain(ws, () => this.#highWaterMark, rejectAfterClose);
				},
				// A WebSocket has no half-close, so closing/aborting the writable closes
				// the whole socket. Without this, `writer.close()` would leave it open.
				close: () => ws.close(),
				abort: () => ws.close(),
			},
			{
				// A chunk counts only when it takes the backlog past the mark, so `desiredSize`
				// reaches 0 only once the socket is behind. Counting every chunk would report
				// backpressure for each write in flight, however small the backlog.
				highWaterMark: 1,
				// The DOM typing admits `undefined`, which a WebSocket can't send.
				size: (chunk) => {
					if (chunk === undefined) throw new TypeError("WebSocketStream cannot send undefined");
					const size = byteLength(chunk);
					sizes.push(size);
					queued += size;
					return ws.bufferedAmount + queued > this.#highWaterMark ? 1 : 0;
				},
			},
		);

		ws.onopen = () => {
			opened.resolve({ readable, writable, extensions: ws.extensions, protocol: ws.protocol });
		};
		ws.onmessage = (event: { data: unknown }) => {
			const data = event.data;
			if (typeof data === "string") {
				controller?.enqueue(data);
			} else if (data instanceof ArrayBuffer) {
				controller?.enqueue(new Uint8Array(data));
			} else if (ArrayBuffer.isView(data)) {
				const view = data as ArrayBufferView;
				controller?.enqueue(new Uint8Array(view.buffer, view.byteOffset, view.byteLength));
			}
		};
		// Settle every half at once. `error` errors the readable; a clean close ends it.
		// `closed` resolves only from a close event, which follows any error.
		const finish = (error: Error, clean: boolean, close?: WebSocketStreamCloseEvent) => {
			const first = state.kind === "live";
			if (first) {
				state = { kind: "closed", error };
				cleanup.abort();
				opened.reject(error);
				try {
					if (clean) controller?.close();
					else controller?.error(error);
				} catch {}
				controller = undefined;
			}
			// `closed` settles before the writable errors, so a consumer racing both
			// sees the close code and reason first.
			if (close) closed.resolve(close);
			if (first) writer?.error(error);
		};

		ws.onerror = (event: unknown) => {
			const socketEvent = event as { error?: unknown; message?: unknown } | null | undefined;
			const cause = socketEvent?.error;
			const describe = (clean: (text: string) => string) =>
				websocketErrorDetail(cause, clean) ?? websocketErrorDetail(socketEvent?.message, clean);
			const rawDetail = describe((text) => text);
			const detail = describe((text) => sanitizeWebSocketDetail(text, this.url));
			const message = detail ? `WebSocket connection error: ${detail}` : "WebSocket connection error";
			const safeCause = cause !== undefined && rawDetail !== detail ? new Error(detail ?? message) : cause;
			finish(new Error(message, safeCause !== undefined ? { cause: safeCause } : undefined), false);
		};
		ws.onclose = (event: { code?: number; reason?: string }) => {
			const close = { closeCode: event.code ?? 1006, reason: event.reason ?? "" };
			finish(websocketCloseError(close), true, close);
		};

		// An adopted socket may already have finished (or missed) its handshake, in
		// which case `onopen`/`onclose` will never fire - settle from readyState.
		// A CLOSING socket still fires `onclose`, which carries the real code and reason.
		if (ws.readyState === OPEN) {
			opened.resolve({ readable, writable, extensions: ws.extensions, protocol: ws.protocol });
		} else if (ws.readyState === CLOSED) {
			finish(new Error("WebSocket is already closed"), true, { closeCode: 1006, reason: "" });
		}

		const { signal } = options;
		if (signal) {
			if (signal.aborted) ws.close();
			else if (state.kind === "live")
				signal.addEventListener("abort", () => ws.close(), { signal: cleanup.signal });
		}
	}

	/** Wrap a socket that already exists - typically one a server accepted from an
	 *  HTTP upgrade (`Deno.upgradeWebSocket`, `ws`, ...), where there is no URL to
	 *  dial and the handshake (including subprotocol selection) is already done.
	 *
	 *  Ownership transfers: this overwrites the socket's `onopen`/`onmessage`/
	 *  `onerror`/`onclose` handlers, so adopt it before anything else reads from
	 *  it - messages delivered before adoption are dropped by the platform, not
	 *  buffered. A socket that is already open resolves {@link opened} without
	 *  waiting for an `onopen` that has already fired (or was never going to).
	 *
	 *  `options.protocols` and `options.webSocket` are ignored; the socket exists. */
	static adopt(ws: Socket, options: Pick<WebSocketStreamOptions, "highWaterMark" | "signal"> = {}) {
		return new WebSocketStream(ws, options);
	}

	close(closeInfo: WebSocketStreamCloseInfo = {}): void {
		if (validCloseCode(closeInfo.closeCode)) {
			this.#ws.close(closeInfo.closeCode, closeInfo.reason);
		} else {
			// A reason can't be sent without a valid code, so drop both.
			this.#ws.close();
		}
	}

	/** The current write-backpressure high-water mark, in bytes. */
	get highWaterMark(): number {
		return this.#highWaterMark;
	}

	/** Resize the write-backpressure high-water mark at runtime (bytes).
	 *
	 * Set this to roughly the bandwidth-delay product (RTT × estimated
	 * throughput): large enough to keep the socket busy, small enough that
	 * queued bytes can still be reprioritized rather than committed to the OS
	 * send buffer. Takes effect immediately, including for an in-progress drain.
	 * Clamped to a minimum of 1 byte. */
	setHighWaterMark(bytes: number): void {
		this.#highWaterMark = Math.max(1, Math.floor(bytes));
	}
}

/** Open a `WebSocketStream`, preferring the native API when available and
 *  falling back to the {@link WebSocketStream} ponyfill otherwise. Passing
 *  `options.webSocket` forces the ponyfill (the native API can't use an injected
 *  socket). */
export function openWebSocketStream(url: string | URL, options: WebSocketStreamOptions = {}): Transport {
	const href = typeof url === "string" ? url : url.toString();
	const Native = (globalThis as { WebSocketStream?: NativeWebSocketStreamConstructor }).WebSocketStream;
	if (Native && !options.webSocket) {
		const native = new Native(href, { protocols: options.protocols, signal: options.signal });
		return {
			url: native.url,
			opened: native.opened,
			closed: native.closed.then((info) => ({
				closeCode: info.closeCode ?? 1006,
				reason: info.reason ?? "",
			})),
			close: (closeInfo) => native.close(closeInfo),
		};
	}
	return new WebSocketStream(href, options);
}
