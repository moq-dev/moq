import { Duration, sleep } from "@moq/clock";
import type { SendSink } from "./scheduler.ts";

/** The slice of the `WebSocket` API QMux relies on. The platform `WebSocket` (browser, Node, Deno,
 *  Bun) and Node's `ws` both fit it without a cast. */
export interface WebSocketLike {
	/** How binary messages arrive; set to `arraybuffer`. */
	binaryType: string;
	/** URL of the socket, absent on some server-side implementations. */
	readonly url?: string;
	/** Bytes queued to send but not yet sent. */
	readonly bufferedAmount: number;
	/** The connection state, as the `WebSocket` constants number it. */
	readonly readyState: number;
	/** The subprotocol the server selected, or empty. */
	readonly protocol: string;
	/** The extensions the server selected. */
	readonly extensions: string;
	/** Queue a binary message to send. QMux sends nothing else, and never bytes over shared memory. */
	send(data: Uint8Array<ArrayBuffer>): void;
	/** Close the connection, with an optional code and reason. */
	close(code?: number, reason?: string): void;
	// Each handler is typed as a method, whose parameter TypeScript compares bivariantly: a platform
	// `WebSocket` types it by its own event class, which `strictFunctionTypes` would otherwise refuse.
	/** Called once the handshake completes. */
	onopen: { handle(ev: unknown): void }["handle"] | null;
	/** Called with each message received. */
	onmessage:
		| {
				handle(ev: {
					/** The message payload. */
					data: unknown;
				}): void;
		  }["handle"]
		| null;
	/** Called when the connection fails. */
	onerror: { handle(ev: unknown): void }["handle"] | null;
	/** Called once the connection closes. */
	onclose:
		| {
				handle(ev: {
					/** The close code, if the peer sent one. */
					code?: number;
					/** The close reason, if the peer sent one. */
					reason?: string;
				}): void;
		  }["handle"]
		| null;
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

export function websocketError(event: unknown, url = ""): Error {
	const socketEvent = event as { error?: unknown; message?: unknown } | null | undefined;
	const cause = socketEvent?.error;
	const describe = (clean: (text: string) => string) =>
		websocketErrorDetail(cause, clean) ?? websocketErrorDetail(socketEvent?.message, clean);
	const rawDetail = describe((text) => text);
	const detail = describe((text) => sanitizeWebSocketDetail(text, url));
	const message = detail ? `WebSocket connection error: ${detail}` : "WebSocket connection error";
	const safeCause = cause !== undefined && rawDetail !== detail ? new Error(detail ?? message) : cause;
	return new Error(message, safeCause !== undefined ? { cause: safeCause } : undefined);
}

export function websocketCloseError(code = 1006, reason = ""): Error {
	return new Error(`Connection closed: ${code}${reason ? ` ${reason}` : ""}`);
}

export const OPEN = 1;
export const CLOSED = 3;

// WebSocket has no drain event. Poll only while over the mark, and also check
// on incoming messages, newly queued work, and changes to the mark.
const POLL = Duration.millis(4);

/** The platform refuses a view over shared memory. */
function sendable(bytes: Uint8Array): Uint8Array<ArrayBuffer> {
	return bytes.buffer instanceof ArrayBuffer ? (bytes as Uint8Array<ArrayBuffer>) : new Uint8Array(bytes);
}

/** In a hidden Chromium tab even a short main-thread timer can take a second.
 * A dedicated worker can still deliver a delayed task. Only request one tick
 * at a time, even when the peer stops reading entirely. */
function hiddenTimer(): Worker | null {
	const source = "onmessage = ({data}) => setTimeout(() => postMessage(null), data)";
	const url = URL.createObjectURL(new Blob([source], { type: "text/javascript" }));
	try {
		return new Worker(url);
	} catch {
		// Trusted Types or the page's worker-src policy may forbid blob URLs.
		return null;
	} finally {
		URL.revokeObjectURL(url);
	}
}

export class WebSocketSink implements SendSink {
	readonly #ws: WebSocketLike;
	#mark: number;
	#error?: Error;
	#waiting?: PromiseWithResolvers<void>;
	#timer?: AbortController;
	#worker?: Worker | null;
	#tickPending = false;

	constructor(ws: WebSocketLike, highWaterMark: number) {
		this.#ws = ws;
		this.#mark = highWaterMark;
	}

	setHighWaterMark(bytes: number): void {
		this.#mark = bytes;
		this.wake();
	}

	wantsMore(): boolean {
		return !this.#error && this.#ws.readyState === OPEN && this.#ws.bufferedAmount <= this.#mark;
	}

	ready(): Promise<void> | undefined {
		if (this.wantsMore()) return;
		if (this.#error) return Promise.reject(this.#error);
		if (!this.#waiting) {
			this.#waiting = Promise.withResolvers<void>();
			this.#poll();
		}
		return this.#waiting.promise;
	}

	#poll(): void {
		// CLOSING still delivers onclose with the peer's code and reason.
		if (this.#ws.readyState !== OPEN) return;
		if (this.#tickPending) return;
		if (globalThis.document?.hidden && typeof Worker !== "undefined") {
			if (this.#worker === undefined) this.#worker = hiddenTimer();
			const worker = this.#worker;
			if (worker) {
				this.#tickPending = true;
				worker.onmessage = () => {
					this.#tickPending = false;
					this.#check();
				};
				// Some browsers report a blocked worker asynchronously. Keep
				// the clock and event wakeups available on restrictive pages.
				worker.onerror = () => {
					worker.terminate();
					this.#worker = null;
					this.#tickPending = false;
					this.#check();
				};
				worker.postMessage(POLL.asMillis());
				return;
			}
		}
		const timer = new AbortController();
		this.#timer = timer;
		// A foreground timer already armed when the tab hides is throttled too.
		const tick = () => {
			if (timer.signal.aborted) return;
			timer.abort();
			this.#check();
		};
		globalThis.document?.addEventListener("visibilitychange", tick, { signal: timer.signal });
		void sleep(POLL, { signal: timer.signal }).then(tick, () => {});
	}

	#check(): void {
		this.wake();
		if (this.#waiting) this.#poll();
	}

	wake(): void {
		if (!this.#waiting || !this.wantsMore()) return;
		this.#waiting.resolve();
		this.#waiting = undefined;
		this.#timer?.abort();
		this.#timer = undefined;
	}

	write(bytes: Uint8Array): void | Promise<void> {
		if (this.#error) throw this.#error;
		// The socket can enter CLOSING between ready() resolving and the writer
		// resuming. Don't acknowledge what send() would silently discard.
		if (this.#ws.readyState !== OPEN) return this.ready();
		try {
			this.#ws.send(sendable(bytes));
		} catch (err) {
			this.fail(err instanceof Error ? err : new Error(String(err)));
			throw this.#error;
		}
	}

	flush(): Promise<void> {
		// send() synchronously transfers the bytes to WebSocket, which drains
		// its own queue before a local close.
		if (this.#error) return Promise.reject(this.#error);
		return Promise.resolve();
	}

	fail(error: Error): void {
		this.#error ??= error;
		this.#timer?.abort();
		this.#worker?.terminate();
		this.#waiting?.reject(this.#error);
		this.#waiting = undefined;
	}
}
