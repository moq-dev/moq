/** Why a link closed. Codes below `0x40` are the protocol's; the rest are the application's. */
export const CloseCode = {
	/** A clean close. */
	NoError: 0x0,
	/** The closing end failed. */
	InternalError: 0x1,
	/** The peer may not use the link, or no longer the way it does. */
	Unauthorized: 0x2,
	/** The peer broke the protocol. */
	ProtocolViolation: 0x3,
	/** The peer made the closing end hold more than it allows. */
	TooManyRequests: 0x7,
	/** The peer outstayed a GOAWAY. */
	GoawayTimeout: 0x10,
	/** The peer left a control message unsent or unread for too long. */
	ControlMessageTimeout: 0x11,
	/** The credential could not be read. */
	MalformedCredential: 0x16,
	/** The credential expired, so a fresh one may do. */
	ExpiredCredential: 0x18,
	/** The closing end lacks what the peer needs. */
	NotSupported: 0x30,
} as const;

/** Why one stream was reset or stopped, a separate registry from {@link CloseCode}. */
export const ResetCode = {
	/** The resetting end failed. */
	InternalError: 0x0,
	/** The resetting end no longer wants the stream. */
	Cancelled: 0x1,
	/** The link is closing, or one on the way did. */
	SessionClosed: 0x3,
	/** The resetting end does not know the stream's type, or runs no service for it. */
	NotSupported: 0x30,
	/** A grant that covered the stream no longer does. */
	Unauthorized: 0x3b,
} as const;

function hex(code: number): string {
	return `0x${code.toString(16)}`;
}

/** The link closed, or cannot carry what was asked of it. */
export class LinkError extends Error {
	/** Why, a {@link CloseCode} or a code of the application's. */
	readonly code: number;
	/** What the closing end said of it. */
	readonly reason: string;

	constructor(code: number, reason = "", options?: ErrorOptions) {
		super(`link closed: ${hex(code)}${reason && ` ${reason}`}`, options);
		this.name = "LinkError";
		this.code = code;
		this.reason = reason;
	}
}

/**
 * One stream was reset or stopped. Pass one to a tunnel's `abort` or `cancel` to choose the code the
 * peer hears; any other reason sends {@link ResetCode | ResetCode.Cancelled}.
 */
export class ResetError extends Error {
	/** Why, a {@link ResetCode} or a code of the application's. */
	readonly code: number;

	constructor(code: number, message = "stream reset", options?: ErrorOptions) {
		super(`${message}: ${hex(code)}`, options);
		this.name = "ResetError";
		this.code = code;
	}
}

/** The peer broke the protocol, which closes the link. */
export function violation(reason: string): LinkError {
	return new LinkError(CloseCode.ProtocolViolation, reason);
}

/** The code the peer gave when it reset or stopped a stream, or undefined for any other failure. */
export function streamCode(err: unknown): number | undefined {
	if (typeof err !== "object" || err === null || !("streamErrorCode" in err)) return undefined;
	const { streamErrorCode: code } = err;
	return typeof code === "number" ? code : undefined;
}

/** What an application hears of a failed stream: a link that closed under it reads as such. */
export function toReset(err: unknown, message?: string): ResetError {
	if (err instanceof ResetError) return err;
	return new ResetError(streamCode(err) ?? ResetCode.SessionClosed, message, { cause: err });
}

/** The code to reset a stream with for an application's `reason`. */
export function resetCode(reason: unknown): number {
	return reason instanceof ResetError ? reason.code : (streamCode(reason) ?? ResetCode.Cancelled);
}

/**
 * The reason to hand a transport's `abort` or `cancel` so that `code` goes on the wire. A browser
 * reads it only from its own `WebTransportError`, whose constructor took one dictionary at first.
 */
export function transportReason(code: number): Error {
	const message = `stream reset: ${hex(code)}`;
	type Legacy = new (init: { message: string; streamErrorCode: number }) => Error;
	const Native = globalThis.WebTransportError as (typeof WebTransportError & Legacy) | undefined;
	if (!Native) return Object.assign(new Error(message), { source: "stream", streamErrorCode: code });
	try {
		return new Native(message, { source: "stream", streamErrorCode: code });
	} catch (err) {
		if (!(err instanceof TypeError)) throw err;
		return new Native({ message, streamErrorCode: code });
	}
}
