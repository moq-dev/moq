import { Clock, Instant } from "@moq/clock";
import {
	ConnectTimeout,
	closeReason,
	ProtocolViolation,
	type SessionCode,
	SessionError,
	StreamCode,
	StreamCredit,
	StreamError,
	sessionClosed,
	streamCode,
} from "../error.ts";
import { SubscribeRefused } from "../ietf/error.ts";
import type { Session } from "./session.ts";
import { type Transport, transportOf } from "./transport.ts";

/** A plain-data entry in a connection's diagnostic timeline. @public */
export interface Event {
	/** Monotonic milliseconds since the local clock's origin. */
	at: number;
	/** One-based dial number, including failed attempts. A draining session keeps its number. */
	sequence: number;
	/** What happened on this dial or session. */
	kind:
		| "connect_failed"
		| "session_closed"
		| "goaway"
		| "handover"
		| "fallback"
		| "credit_stall"
		| "stream_reset"
		| "announce_ended"
		| "session_failed"
		| "retry_timeout"
		| "probe_failed"
		| "request_failed";
	/** Session termination code, when known. */
	sessionCode?: SessionCode;
	/** Stream reset code, in a separate registry from session codes. */
	streamCode?: StreamCode;
	/** Short context, possibly including untrusted peer text. */
	reason: string;
	/** The selected transport, once known. */
	transport?: Transport;
}

/** Read-only diagnostics for the current connection loop. @public */
export interface Handle {
	/** Copy the latest 64 events, oldest first. Safe to serialize as JSON or send to a worker. */
	snapshot(): Event[];
}

const CAPACITY = 64;

// One session close can fail every in-flight request. Ignore both the transport
// failure and the session error that sessionCause resolves it to.
function routine(stream: unknown, code: StreamCode | undefined): boolean {
	return code === StreamCode.Cancel || sessionClosed(stream) || stream instanceof SessionError;
}

/** One history shared by pooled handles. A URL change leaves old writers on the old history. @internal */
export class History implements Handle {
	// Close callbacks can outlive the scope that installed this clock.
	readonly clock = Clock.current();
	readonly #events: Event[] = [];
	#next = 0;

	push(event: Event): void {
		this.#events[this.#next] = event;
		this.#next = (this.#next + 1) % CAPACITY;
	}

	snapshot(): Event[] {
		const start = this.#events.length === CAPACITY ? this.#next : 0;
		return this.#events.map((_, i) => ({ ...this.#events[(start + i) % CAPACITY] }));
	}
}

/** A recorder belongs to one attempt, even if a successor dials before it closes. @internal */
export class Attempt {
	readonly #history: History;
	readonly #sequence: number;
	#transport?: Transport;

	constructor(history: History, sequence: number) {
		this.#history = history;
		this.#sequence = sequence;
	}

	attach(quic: WebTransport): void {
		this.#transport = transportOf(quic);
		attempts.set(quic, this);
	}

	observe(session: Session): void {
		void session.draining.then(({ uri }) =>
			this.record("goaway", uri ? "peer requested redirect" : "peer requested restart"),
		);
		void session.closed.then((err) => this.record("session_closed", err ? "transport closed" : "clean close", err));
	}

	preempt(order: number, waiting: number): void {
		this.#history.push({
			...this.#event("stream_reset", `preempted send order ${order} for ${waiting}`),
			streamCode: StreamCode.TooFarBehind,
		});
	}

	#event(kind: Event["kind"], context: string): Event {
		const event: Event = {
			at: this.#history.clock.now().since(Instant.ZERO).asMillis(),
			sequence: this.#sequence,
			kind,
			reason: context,
		};
		if (this.#transport) event.transport = this.#transport;
		return event;
	}

	record(kind: Event["kind"], context: string, cause?: unknown): void {
		const stream = cause instanceof ProtocolViolation ? cause.cause : cause;
		const code = stream instanceof StreamError ? stream.code : streamCode(stream);
		if (kind === "stream_reset" && routine(stream, code)) return;
		const event = this.#event(kind === "stream_reset" && code === undefined ? "request_failed" : kind, context);
		// Never copy arbitrary transport or signer errors, which can include credential-bearing URLs.
		if (cause instanceof SessionError || cause instanceof ProtocolViolation) {
			event.sessionCode = cause.code;
			event.reason = closeReason(cause.message);
		} else if (cause instanceof ConnectTimeout) {
			event.reason = cause.message;
		} else if (cause instanceof SubscribeRefused) {
			event.reason = `${context}: ${cause.condition}`;
		} else if (cause instanceof StreamCredit) {
			event.reason = `${context}: StreamCredit`;
		} else if (cause instanceof TypeError) {
			event.reason = `${context}: TypeError`;
		} else if (kind === "connect_failed" && cause instanceof Error && cause.cause instanceof AggregateError) {
			event.reason = "no transport connected";
		}
		if (code !== undefined) event.streamCode = code;
		this.#history.push(event);
	}
}

// A one-shot session has no reconnect loop and needs no history.
const attempts = new WeakMap<WebTransport, Attempt>();

/** @internal */
export function diagnosticsOf(quic: WebTransport | undefined): Attempt | undefined {
	return quic && attempts.get(quic);
}

/** Record a failure for a reconnect loop, with sparse output for one-shot sessions. @internal */
export function recordOrDebug(
	quic: WebTransport | undefined,
	kind: Event["kind"],
	context: string,
	cause?: unknown,
): void {
	const attempt = diagnosticsOf(quic);
	if (attempt) {
		attempt.record(kind, context, cause);
		return;
	}
	const stream = cause instanceof ProtocolViolation ? cause.cause : cause;
	const code = stream instanceof StreamError ? stream.code : streamCode(stream);
	if (kind === "stream_reset" && routine(stream, code)) return;
	console.debug(context, cause);
}
