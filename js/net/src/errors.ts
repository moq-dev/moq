/**
 * Session and stream error types, and what to do after one.
 *
 * @module
 */
export {
	ConnectTimeout,
	Dropped,
	FrameTooLarge,
	GroupTooLarge,
	NotFound,
	ProtocolViolation,
	RefusedRedirect,
	Retry,
	retry,
	Session,
	Skipped,
	Stream,
	StreamCredit,
	type StreamOptions,
	TimestampMismatch,
	TooFarBehind,
} from "./error.ts";
