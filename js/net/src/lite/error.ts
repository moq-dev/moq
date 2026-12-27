import { recordOrDebug } from "../connection/diagnostics.ts";
import { closeReason, ProtocolViolation, StreamCode, StreamError } from "../error.ts";
import { isDecodeError } from "../util/decode_error.ts";

// Control handlers share AUTH's session-close policy; data readers never call this. Pass only an
// error from this session's own input: a served track's error may carry another session's verdict.
export function closeViolation(quic: WebTransport, cause: unknown): ProtocolViolation | undefined {
	const err =
		isDecodeError(cause) && !(cause instanceof ProtocolViolation)
			? new ProtocolViolation("invalid control encoding", { cause })
			: cause;
	if (!(err instanceof ProtocolViolation)) return undefined;
	recordOrDebug(quic, "session_failed", "protocol violation", err);
	quic.close({ closeCode: err.code, reason: closeReason(err.message) });
	return err;
}

/** Refuse an unnegotiated stream without closing the session. */
export function unsupported(what: string): StreamError {
	return new StreamError(StreamCode.NotSupported, { message: `${what} is not supported on this session` });
}
