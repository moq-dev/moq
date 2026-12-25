import { afterEach, beforeEach, expect, test } from "bun:test";
import { StreamError as QmuxStreamError } from "@moq/qmux";
import {
	busy,
	controlTimeout,
	Dropped,
	FrameTooLarge,
	fromClose,
	fromTransport,
	GroupTooLarge,
	Lagged,
	NotFound,
	ProtocolViolation,
	Retry,
	reason,
	retry,
	SessionCode,
	SessionError,
	StreamCode,
	StreamError,
	TimestampMismatch,
	toStreamCode,
	toTransport,
} from "./error.ts";
import { Version } from "./ietf/version.ts";
import { TimeoutError } from "./util/timeout.ts";

// Stand-in for the current WebTransportError constructor, which the test runtime may not define.
class FakeWebTransportError extends Error {
	readonly source: string;
	readonly streamErrorCode: number | null;

	constructor(message?: string, options?: { source?: string; streamErrorCode?: number | null }) {
		super(message ?? "");
		this.name = "WebTransportError";
		this.source = options?.source ?? "stream";
		this.streamErrorCode = options?.streamErrorCode ?? null;
	}
}

// Chromium still implements the previous constructor shape even though the current DOM types
// expose `(message, options)`. This strict stand-in reproduces Chromium rejecting a string where
// it expects WebTransportErrorInit.
class LegacyFakeWebTransportError extends Error {
	static standardAttempts = 0;

	readonly source = "stream";
	readonly streamErrorCode: number | null;

	constructor(init: { message?: string; streamErrorCode?: number | null }) {
		if (typeof init !== "object" || init === null) {
			LegacyFakeWebTransportError.standardAttempts += 1;
			throw new TypeError("The provided value is not of type 'WebTransportErrorInit'");
		}
		super(init.message ?? "");
		this.name = "WebTransportError";
		this.streamErrorCode = init.streamErrorCode ?? null;
	}
}

/** The old positional shape, kept so the existing cases stay readable. */
function fake(source: string, streamErrorCode: number | null, message = ""): FakeWebTransportError {
	return new FakeWebTransportError(message, { source, streamErrorCode });
}

const globals = globalThis as { WebTransportError?: unknown };
let originalWebTransportError: unknown;

beforeEach(() => {
	// Force `instanceof WebTransportError` in reason() to match our stand-in.
	originalWebTransportError = globals.WebTransportError;
	globals.WebTransportError = FakeWebTransportError;
});

afterEach(() => {
	globals.WebTransportError = originalWebTransportError;
});

test("fromTransport: a stream reset keeps the peer's code verbatim", () => {
	const src = fake("stream", 2);
	const err = fromTransport(src);
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.DeliveryTimeout);
	expect(err.message).toBe("remote error: 2");
	// The original error stays reachable for logging.
	expect(err.cause).toBe(src);
});

// Both registries assign 2, to UNAUTHORIZED and DELIVERY_TIMEOUT respectively. Distinct
// classes and branded code types keep callers from reading either against the wrong table.
test("the error type names the registry the code came from", () => {
	const stream = fromTransport(fake("stream", 2)) as StreamError;
	const session = fromClose({ closeCode: 2, reason: "unauthorized" });

	expect(stream).toBeInstanceOf(StreamError);
	expect(session).toBeInstanceOf(SessionError);
	expect(Number(stream.code)).toBe(Number(session?.code));
});

test("a code only moq-transport defines keeps its number", () => {
	for (const code of [0x4, 0x6, 0x8, 0x13, 0x17, 0x19, 0x1b]) {
		expect(Number(fromClose({ closeCode: code })?.code)).toBe(code);
		expect(Object.values(SessionCode) as number[]).not.toContain(code);
	}
});

test("retry separates a failed delivery from a verdict", () => {
	for (const err of [
		new SessionError(SessionCode.Unauthorized),
		new SessionError(0x4 as SessionCode),
		new StreamError(StreamCode.SessionClosed),
		new StreamError(StreamCode.Cancel),
		new StreamError(StreamCode.ControlTimeout),
		new Dropped(),
		Object.assign(new Error("closed"), { source: "session" }),
	]) {
		expect([err.message, retry(err)]).toEqual([err.message, Retry.Same]);
	}
	// What a request asks of a busy peer's session is no different from any other close.
	const over = new SessionError(SessionCode.TooManyRequests);
	expect([retry(over), busy(over)]).toEqual([Retry.Same, true]);
	for (const code of [SessionCode.Unauthorized, SessionCode.MalformedAuthToken, SessionCode.Expired]) {
		expect(busy(new SessionError(code))).toBe(false);
	}
	// The stream registry reads 0x7 as something else.
	expect(busy(new StreamError(0x7 as StreamCode))).toBe(false);
	expect(busy(null)).toBe(false);
	expect(retry(new StreamError(StreamCode.Unroutable))).toBe(Retry.Reroute);
	for (const err of [
		new NotFound("broadcast"),
		new StreamError(StreamCode.Unauthorized),
		new StreamError(StreamCode.MalformedTrack),
		new StreamError(0x22 as StreamCode),
		new Error("malformed"),
		"thrown",
	]) {
		expect([String(err), retry(err)]).toEqual([String(err), Retry.Never]);
	}
});

test("the code types reject the other registry", () => {
	new StreamError(StreamCode.DeliveryTimeout);
	new SessionError(SessionCode.Unauthorized);
	new StreamError(StreamCode.app(0));
	new SessionError(SessionCode.app(0));

	// @ts-expect-error A session error cannot carry a stream code.
	new SessionError(StreamCode.DeliveryTimeout);
	// @ts-expect-error A stream error cannot carry a session code.
	new StreamError(SessionCode.Unauthorized);
	// @ts-expect-error Raw numbers have not been decoded against either registry.
	new StreamError(2);

	const mutateRegistry = () => {
		// @ts-expect-error Registry constants are readonly.
		SessionCode.Cancel = SessionCode.app(0);
		// @ts-expect-error Registry constants are readonly.
		StreamCode.Cancel = StreamCode.app(0);
	};
	expect(mutateRegistry).toBeDefined();
});

test("application codes are 0-based and sent past the library's range", () => {
	expect(Number(StreamCode.app(0))).toBe(64);
	expect(Number(SessionCode.app(0xffff))).toBe(0xffff + 64);

	for (const code of [0x10000, 1.5, -1, Number.NaN]) {
		expect(() => StreamCode.app(code)).toThrow(RangeError);
		expect(() => SessionCode.app(code)).toThrow(RangeError);
	}
});

test("code registries cannot be mutated at runtime", () => {
	expect(Object.isFrozen(SessionCode)).toBe(true);
	expect(Object.isFrozen(StreamCode)).toBe(true);
	expect(() => Object.assign(SessionCode, { Cancel: SessionCode.app(0) })).toThrow(TypeError);
	expect(() => Object.assign(StreamCode, { Cancel: StreamCode.app(0) })).toThrow(TypeError);
});

test("fromTransport: code 0 is a code like any other", () => {
	// 0 is what a transport sends for a stream dropped with no code of its own. What it
	// means is up to the peer, so it gets no special treatment here.
	expect((fromTransport(fake("stream", 0)) as StreamError).code).toBe(StreamCode.Internal);
});

test("fromTransport: decodes a fallback error with no WebTransportError global", () => {
	// The WebSocket fallback runs where the browser has no WebTransport, so the decode must
	// read the fields rather than the class.
	globals.WebTransportError = undefined;
	const err = fromTransport({ source: "stream", streamErrorCode: 31, message: "" });
	expect(err).toBeInstanceOf(StreamError);
	expect(Number((err as StreamError).code)).toBe(31);
});

test("fromTransport: a session failure has no stream code, so it passes through", () => {
	const src = fake("session", null, "connection lost");
	expect(fromTransport(src)).toBe(src);
});

test("fromTransport: a local error passes through and a non-error is coerced", () => {
	// Our own messages are better than a code, so they survive untouched.
	const src = new Error("unexpected end of stream");
	expect(fromTransport(src)).toBe(src);
	expect(fromTransport("nope").message).toBe("nope");
});

test("reason: plain Error keeps its message", () => {
	expect(reason(new Error("boom"))).toBe("boom");
});

test("reason: non-Error value is stringified", () => {
	expect(reason("nope")).toBe("nope");
});

test("reason: empty message falls back to the type name", () => {
	// Safari's WebTransportError.message is always blank; the reason must never be empty.
	expect(reason(new Error(""))).toBe("Error");
});

test("reason: WebTransportError with a blank message surfaces source and code", () => {
	// The Safari case from the bug report: a RESET_STREAM with no message.
	expect(reason(fake("stream", 0))).toBe("WebTransportError: source=stream code=0");
});

test("reason: WebTransportError omits a null stream error code", () => {
	expect(reason(fake("session", null))).toBe("WebTransportError: source=session");
});

test("reason: WebTransportError keeps a populated message and appends details", () => {
	expect(reason(fake("stream", 42, "Received RESET_STREAM."))).toBe("Received RESET_STREAM. (source=stream code=42)");
});

test("reason: a decoded remote error names its code", () => {
	expect(reason(new StreamError(StreamCode.TooFarBehind))).toBe("remote error: 5");
});

test("fromClose: a clean close is null, a coded close keeps its code", () => {
	expect(fromClose({ closeCode: SessionCode.Cancel, reason: "" })).toBeNull();
	// A missing code is what a transport reports for a close with no code of its own.
	expect(fromClose({})).toBeNull();

	const err = fromClose({ closeCode: SessionCode.Unauthorized, reason: "unauthorized" });
	expect(err).toBeInstanceOf(SessionError);
	expect(err?.code).toBe(SessionCode.Unauthorized);
	expect(err?.message).toBe("remote error: 2 (unauthorized)");

	expect(fromClose({ closeCode: SessionCode.GoawayTimeout })?.message).toBe("remote error: 16");
});

// The two registries are wire contracts (draft-lcurley-moq-lite, Error Codes). Encoder and
// decoder share these constants, so only a spec table catches a renumbering.
test("session codes match the draft's Session Error Codes table", () => {
	const { app: _session, ...sessionCodes } = SessionCode;
	expect(sessionCodes as Record<string, number>).toEqual({
		Cancel: 0x0,
		Internal: 0x1,
		Unauthorized: 0x2,
		ProtocolViolation: 0x3,
		TooManyRequests: 0x7,
		GoawayTimeout: 0x10,
		Timeout: 0x11,
		Version: 0x15,
		MalformedAuthToken: 0x16,
		Expired: 0x18,
		Unsupported: 0x30,
	});
});

test("stream codes match the draft's Stream Error Codes table", () => {
	const { app: _stream, ...streamCodes } = StreamCode;
	expect(streamCodes as Record<string, number>).toEqual({
		Internal: 0x0,
		Cancel: 0x1,
		DeliveryTimeout: 0x2,
		SessionClosed: 0x3,
		GoingAway: 0x4,
		TooFarBehind: 0x5,
		MalformedTrack: 0x12,
		NotSupported: 0x30,
		ControlTimeout: 0x31,
		GroupTooLarge: 0x32,
		NotFound: 0x33,
		Old: 0x34,
		Evicted: 0x35,
		Unroutable: 0x36,
		WrongSize: 0x37,
		FrameTooLarge: 0x38,
		TimestampMismatch: 0x39,
		Skip: 0x3a,
		Unauthorized: 0x3b,
	});
});

test("the code tables keep their registry ranges", () => {
	// Session codes retain moq-transport assignments below 32; Lite owns 48-63.
	for (const code of Object.values(SessionCode)) {
		if (typeof code !== "number") continue;
		if (code === SessionCode.Unsupported) {
			expect(code).toBeGreaterThanOrEqual(48);
			expect(code).toBeLessThan(64);
		} else {
			expect(code).toBeLessThan(32);
		}
	}

	// The stream table adds moq-lite's own 48-63 assignments. 32-47 is reserved and
	// carries nothing, so no code sits there.
	const assignedLite: StreamCode[] = [
		StreamCode.NotSupported,
		StreamCode.ControlTimeout,
		StreamCode.GroupTooLarge,
		StreamCode.NotFound,
		StreamCode.Old,
		StreamCode.Evicted,
		StreamCode.Unroutable,
		StreamCode.WrongSize,
		StreamCode.FrameTooLarge,
		StreamCode.TimestampMismatch,
		StreamCode.Skip,
		StreamCode.Unauthorized,
	];
	for (const code of Object.values(StreamCode)) {
		if (typeof code !== "number") continue;
		if (assignedLite.includes(code)) {
			expect(code).toBeGreaterThanOrEqual(48);
			expect(code).toBeLessThan(64);
		} else {
			expect(code).toBeLessThan(32);
		}
	}
	// The spaces are disjoint: 0 ends a session cleanly but fails a stream.
	expect(Number(SessionCode.Cancel)).not.toBe(Number(StreamCode.Cancel));
});

test("fromTransport: decodes a real qmux stream reset", () => {
	// The WebSocket fallback's actual error type, not a stand-in: this is the contract the
	// fallback path depends on, and it only holds from @moq/qmux 0.3.2 on. Before that, qmux
	// formatted the code into an Error message and this silently decoded nothing.
	const err = fromTransport(new QmuxStreamError(2, "RESET_STREAM"));
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.DeliveryTimeout);
});

// The transports read the reset code off a WebTransportError's `streamErrorCode` and send 0
// for anything else. 0 is INTERNAL_ERROR, so cancelling with a bare Error tells the peer we
// failed: every routine unsubscribe would land as a publisher-side error rather than a cancel.
test("toTransport: carries a code the transports will actually send", () => {
	const reason = toTransport(StreamCode.Cancel, "cancel");
	expect((reason as unknown as { source: string }).source).toBe("stream");
	expect((reason as unknown as { streamErrorCode: number }).streamErrorCode).toBe(StreamCode.Cancel);

	// A plain Error carries nothing, which is what makes the mistake silent.
	expect(fromTransport(new Error("cancel"))).not.toBeInstanceOf(StreamError);

	// Round trip: what we send is what a peer decodes.
	const decoded = fromTransport(reason);
	expect(decoded).toBeInstanceOf(StreamError);
	expect((decoded as StreamError).code).toBe(StreamCode.Cancel);
	expect((decoded as StreamError).code).not.toBe(StreamCode.Internal);
});

test("toTransport: supports Chromium's single-dictionary constructor", () => {
	globals.WebTransportError = LegacyFakeWebTransportError;
	const reason = toTransport(StreamCode.Cancel, "cancel");
	expect(reason).toBeInstanceOf(LegacyFakeWebTransportError);
	expect(reason.message).toBe("cancel");
	expect((reason as LegacyFakeWebTransportError).streamErrorCode).toBe(StreamCode.Cancel);

	// Remember the constructor shape so routine stream cancellation does not throw every time.
	toTransport(StreamCode.Cancel, "cancel again");
	expect(LegacyFakeWebTransportError.standardAttempts).toBe(1);
});

// Without the global, the fallback must still produce the shape qmux and fromTransport read.
test("toTransport: works with no WebTransportError global", () => {
	globals.WebTransportError = undefined;
	const decoded = fromTransport(toTransport(StreamCode.TooFarBehind, "lagged"));
	expect((decoded as StreamError).code).toBe(StreamCode.TooFarBehind);
});

// The whole point of the pair: a condition raised here goes out as its own code, and comes back
// at the peer as the same condition. Without it every local error is 0 (INTERNAL_ERROR), so a
// lagging reader or an unknown broadcast reads as a crash on the sender's side.
test("toStreamCode: a local condition maps to the code the peer can act on", () => {
	expect(toStreamCode(new Lagged())).toBe(StreamCode.TooFarBehind);
	expect(toStreamCode(new FrameTooLarge())).toBe(StreamCode.FrameTooLarge);
	expect(toStreamCode(new GroupTooLarge())).toBe(StreamCode.GroupTooLarge);
	expect(toStreamCode(new NotFound("broadcast x"))).toBe(StreamCode.NotFound);
	expect(toStreamCode(new TimeoutError("too slow"))).toBe(StreamCode.DeliveryTimeout);
	// Session-scoped: the peer learns which rule it broke from the session close.
	expect(toStreamCode(new ProtocolViolation("bad hop"))).toBe(StreamCode.SessionClosed);

	// A peer's code is forwarded verbatim, which is what keeps a relay from flattening it.
	expect(toStreamCode(new StreamError(StreamCode.GoingAway))).toBe(StreamCode.GoingAway);
	expect(toStreamCode(new StreamError(StreamCode.app(6)))).toBe(StreamCode.app(6));

	// Anything else already means 0.
	expect(toStreamCode(new Error("boom"))).toBe(StreamCode.Internal);
	// A session's close reaching a stream came from the route it was served through. Its code is
	// not forwarded: the registries are disjoint (session 0x4 is a stream GOING_AWAY).
	expect(toStreamCode(new SessionError(SessionCode.GoawayTimeout))).toBe(StreamCode.Unroutable);
	// An application code means the same in both registries, so the source's own error survives.
	expect(toStreamCode(new SessionError(SessionCode.app(6)))).toBe(StreamCode.app(6));
	// So is a session that failed at the transport, with no close code: its route is gone.
	expect(toStreamCode(Object.assign(new Error("connection lost"), { source: "session" }))).toBe(
		StreamCode.Unroutable,
	);
});

// A control request that outlived its deadline is not late content. It carries its own code so a
// peer can tell "you never answered" from "your content arrived too late".
test("toStreamCode: a control timeout keeps its own code", () => {
	const timeout = controlTimeout(new TimeoutError("subscribe timed out after 10000ms waiting for SUBSCRIBE_OK"));
	expect(timeout).toBeInstanceOf(StreamError);
	expect(timeout.code).toBe(StreamCode.ControlTimeout);
	expect(timeout.message).toBe("subscribe timed out after 10000ms waiting for SUBSCRIBE_OK");

	// On moq-lite the reset says CONTROL_TIMEOUT.
	expect(toStreamCode(timeout)).toBe(StreamCode.ControlTimeout);

	// The moq-transport registry has no value for it, so every draft reads it as INTERNAL_ERROR.
	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
		expect(toStreamCode(timeout, { version })).toBe(StreamCode.Internal);
	}

	// A bare TimeoutError still means delivery: only the control timers build the above.
	expect(toStreamCode(new TimeoutError("content arrived late"))).toBe(StreamCode.DeliveryTimeout);
});

test("toStreamCode and fromTransport agree on what a code means", () => {
	// Every registered code survives the round trip, so a relay decoding and re-encoding one
	// cannot change what the next hop reads.
	for (const code of [
		StreamCode.Internal,
		StreamCode.Cancel,
		StreamCode.DeliveryTimeout,
		StreamCode.SessionClosed,
		StreamCode.GoingAway,
		StreamCode.TooFarBehind,
		StreamCode.MalformedTrack,
		StreamCode.ControlTimeout,
		StreamCode.GroupTooLarge,
		StreamCode.NotFound,
		StreamCode.Old,
		StreamCode.Evicted,
		StreamCode.Unroutable,
		StreamCode.WrongSize,
		StreamCode.FrameTooLarge,
		StreamCode.Unauthorized,
		StreamCode.app(6),
	]) {
		expect(toStreamCode(fromTransport(toTransport(code, "reset")))).toBe(code);
	}

	// A gap is one class whichever side it happened on, so a `catch` needs only one check.
	expect(fromTransport(toTransport(StreamCode.TooFarBehind, "lagged"))).toBeInstanceOf(Lagged);
	expect(new Lagged()).toBeInstanceOf(StreamError);
	expect(fromTransport(toTransport(StreamCode.FrameTooLarge, "oversized"))).toBeInstanceOf(FrameTooLarge);
	expect(new FrameTooLarge()).toBeInstanceOf(StreamError);
	expect(fromTransport(toTransport(StreamCode.GroupTooLarge, "overflow"))).toBeInstanceOf(GroupTooLarge);
	expect(new GroupTooLarge()).toBeInstanceOf(StreamError);
	expect(fromTransport(toTransport(StreamCode.TimestampMismatch, "mismatch"))).toBeInstanceOf(TimestampMismatch);
	const missing = toTransport(StreamCode.NotFound, "missing");
	expect(fromTransport(missing)).toBeInstanceOf(NotFound);
	expect(fromTransport(missing).cause).toBe(missing);
	// The drafts do not assign 0x33, so there it is no NotFound.
	expect(fromTransport(missing, { version: Version.DRAFT_22 })).not.toBeInstanceOf(NotFound);

	// The values the four codes were sent from before they were assigned stay reserved:
	// a peer still emitting one is not read as anything.
	for (const code of [0x21, 0x24, 0x25, 0x26]) {
		const err = fromTransport(toTransport(code as StreamCode, "stale"));
		expect(err).toBeInstanceOf(StreamError);
		expect(err).not.toBeInstanceOf(FrameTooLarge);
		expect(Number((err as StreamError).code)).toBe(code);
	}
});

test("toStreamCode: lite-only codes do not reach an IETF peer", () => {
	for (const code of [
		StreamCode.ControlTimeout,
		StreamCode.NotFound,
		StreamCode.Old,
		StreamCode.Evicted,
		StreamCode.GroupTooLarge,
		StreamCode.Unroutable,
		StreamCode.WrongSize,
		StreamCode.FrameTooLarge,
	]) {
		expect(toStreamCode(new StreamError(code), { version: Version.DRAFT_22 })).toBe(StreamCode.Internal);
	}
});
