package moq

import (
	"errors"
	"slices"

	ffi "moq.dev/moq-ffi/moq"
)

// Error is the error type returned across the FFI boundary. Compare against the
// sentinels below with errors.Is, or use one of the Is* helpers for the common
// cases.
type Error = ffi.MoqError

// Error sentinels re-exported from the ffi layer without the MoqError prefix, so
// callers can errors.Is against them without importing moq.dev/moq-ffi directly.
// These mirror the variants of the native error enum; transparent variants
// (Protocol, Media, ...) wrap a lower-level error whose detail survives in the
// message.
var (
	// ErrProtocol matches a session or stream protocol error; inspect ProtocolErrorOf for the code.
	ErrProtocol = ffi.ErrMoqErrorProtocol
	// ErrTransport matches a QUIC/WebTransport connection failure, not a protocol code.
	ErrTransport = ffi.ErrMoqErrorTransport
	// ErrInternal matches a local failure without a protocol code.
	ErrInternal = ffi.ErrMoqErrorInternal
	// ErrMedia matches a media error from the hang layer, such as a malformed catalog or container.
	ErrMedia = ffi.ErrMoqErrorMedia
	// ErrMux matches a muxing or demuxing failure from moq-mux.
	ErrMux = ffi.ErrMoqErrorMux
	// ErrJSONTrack matches a JSON track encoding or decoding failure.
	ErrJSONTrack = ffi.ErrMoqErrorJsonTrack
	// ErrAudio matches a raw-audio encode or decode failure.
	ErrAudio = ffi.ErrMoqErrorAudio
	// ErrVideo matches a raw-video encode or decode failure.
	ErrVideo = ffi.ErrMoqErrorVideo
	// ErrURL matches a malformed URL passed when connecting or publishing.
	ErrURL = ffi.ErrMoqErrorUrl
	// ErrTimeOverflow matches a timestamp value or scale outside the supported range, or a zero scale.
	ErrTimeOverflow = ffi.ErrMoqErrorTimeOverflow
	// ErrLogLevel matches an unparseable log level string passed to LogLevel.
	ErrLogLevel = ffi.ErrMoqErrorLogLevel
	// ErrTask matches a panic in an owned background native task; cancellation is ErrCancelled.
	ErrTask = ffi.ErrMoqErrorTask
	// ErrJSON matches malformed JSON passed through the FFI API.
	ErrJSON = ffi.ErrMoqErrorJson
	// ErrCancelled is returned when an operation is cancelled, e.g. via a cancelled context; IsShutdown treats it as a graceful stop.
	ErrCancelled = ffi.ErrMoqErrorCancelled
	// ErrClosed is returned when the session or stream has closed; IsShutdown treats it as a graceful stop.
	ErrClosed = ffi.ErrMoqErrorClosed
	// ErrDropped is returned when a producer was released without finishing, so the content is incomplete.
	ErrDropped = ffi.ErrMoqErrorDropped
	// ErrBusy is returned when a call races an in-flight call on the same handle, such as a second video Write before the first returns.
	ErrBusy = ffi.ErrMoqErrorBusy
	// ErrConnect is returned when establishing a client session fails for now. A dial that can
	// never work matches no sentinel: RetryOf answers RetryNever.
	ErrConnect = ffi.ErrMoqErrorConnect
	// ErrBind is returned when the server fails to bind its listening address.
	ErrBind = ffi.ErrMoqErrorBind
	// ErrAlreadyResponded is returned when a request is used after it was accepted or rejected.
	ErrAlreadyResponded = ffi.ErrMoqErrorAlreadyResponded
	// ErrCodec is returned when codec configuration or bitstream parsing fails.
	ErrCodec = ffi.ErrMoqErrorCodec
	// ErrUnauthorized is returned when the relay rejects the session with HTTP 401.
	ErrUnauthorized = ffi.ErrMoqErrorUnauthorized
	// ErrForbidden is returned when the relay rejects the session with HTTP 403.
	ErrForbidden = ffi.ErrMoqErrorForbidden
	// ErrExpired is returned when a request is refused because its authorization token expired.
	ErrExpired = ffi.ErrMoqErrorExpired
	// ErrNotFound is returned when the requested track or group is not available.
	ErrNotFound = ffi.ErrMoqErrorNotFound
	// ErrUnsupported is returned when the requested operation is not supported by this build or peer, however it is asked for.
	ErrUnsupported = ffi.ErrMoqErrorUnsupported
	// ErrUnsupportedConfig is returned when media setup refuses a rendition or decoder output.
	ErrUnsupportedConfig = ffi.ErrMoqErrorUnsupportedConfig
	// ErrAlreadyCommitted is returned when a track already reading one way (arrival order, start order, or a typed reader) is asked to read another; subscribe again for a second cursor.
	ErrAlreadyCommitted = ffi.ErrMoqErrorAlreadyCommitted
	// ErrInvalidIdentity is returned when an identity is empty or longer than 256 UTF-8 bytes.
	ErrInvalidIdentity = ffi.ErrMoqErrorInvalidIdentity
	// ErrInvalidPrefix is returned when a path prefix has an empty segment, a malformed escape, too many segments, or a "*".
	ErrInvalidPrefix = ffi.ErrMoqErrorInvalidPrefix
	// ErrUnresolvableBroadcast is returned when a referenced sibling broadcast cannot be resolved without an origin.
	ErrUnresolvableBroadcast = ffi.ErrMoqErrorUnresolvableBroadcast
	// ErrUnsupportedCatalog is returned when a catalog needs a newer moq-hang draft than this build reads; upgrade to read it.
	ErrUnsupportedCatalog = ffi.ErrMoqErrorUnsupportedCatalog
	// ErrLog is returned when installing or configuring the native log subscriber fails.
	ErrLog = ffi.ErrMoqErrorLog
	// ErrConfig is returned when Dial or Listen is given a value the native side cannot use.
	ErrConfig = ffi.ErrMoqErrorConfig
	// ErrOutOfRange is returned when a number is outside the range the call accepts, such as viewer ceilings summing above 2^53 - 1.
	ErrOutOfRange = ffi.ErrMoqErrorOutOfRange
)

// IsShutdown reports whether err is the expected result of a graceful shutdown
// (Cancelled or Closed) rather than an actual failure. It's the value to check
// when a stream ends because its consumer was cancelled or the session closed.
func IsShutdown(err error) bool {
	if native, ok := nativeError(err); ok {
		return ffi.MoqErrorIsShutdown(native)
	}
	return isSentinel(err, ErrCancelled, ErrClosed)
}

// IsAuth reports whether err is an authentication/authorization failure
// (HTTP 401/403, an expired or malformed token, a protocol Unauthorized or
// Expired session close, or a track revocation). Retrying without new
// credentials won't help, so surface these rather than reconnect.
func IsAuth(err error) bool {
	if native, ok := nativeError(err); ok {
		return ffi.MoqErrorIsAuth(native)
	}
	return isSentinel(err, ErrUnauthorized, ErrForbidden, ErrExpired)
}

// Retry is what to do after a request failed, as RetryOf answers it.
type Retry = ffi.MoqRetry

// Retry values.
const (
	// RetrySame: the source failed to deliver rather than judging the request (its connection
	// dropped, its session ended, or it is going away), so asking it again may succeed.
	RetrySame = ffi.MoqRetrySame
	// RetryReroute: the source lost its route to the content, so only another route continues it.
	RetryReroute = ffi.MoqRetryReroute
	// RetryNever: the answer judged the request or what it carried (refused, not found,
	// malformed, or a local mistake), so it repeats on every attempt.
	RetryNever = ffi.MoqRetryNever
)

// RetryOf reports what to do after a request failed with err, or false if err
// is not a moq error. It judges the request, not the session: a session
// closed with any code answers RetrySame, so check IsAuth before reconnecting.
func RetryOf(err error) (Retry, bool) {
	if native, ok := nativeError(err); ok {
		return ffi.MoqErrorRetry(native), true
	}
	switch {
	case isSentinel(err, retrySameSentinels...):
		return RetrySame, true
	case isSentinel(err, retryNeverSentinels...):
		return RetryNever, true
	default:
		return 0, false
	}
}

// retrySameSentinels and retryNeverSentinels split every exported sentinel by the answer
// moq-ffi gives its native error. ErrProtocol carries no code to judge, so it is never retried.
var (
	retrySameSentinels = []error{
		ErrTransport, ErrConnect, ErrBusy, ErrClosed, ErrDropped, ErrCancelled,
	}
	retryNeverSentinels = []error{
		ErrProtocol, ErrInternal, ErrMedia, ErrMux, ErrJSONTrack, ErrAudio, ErrVideo, ErrURL,
		ErrTimeOverflow, ErrLogLevel, ErrTask, ErrJSON, ErrBind, ErrAlreadyResponded, ErrCodec,
		ErrUnauthorized, ErrForbidden, ErrExpired, ErrNotFound, ErrUnsupported,
		ErrUnsupportedConfig, ErrAlreadyCommitted, ErrInvalidIdentity, ErrInvalidPrefix,
		ErrUnresolvableBroadcast, ErrUnsupportedCatalog, ErrLog, ErrConfig, ErrOutOfRange,
	}
)

// isSentinel reports whether err is or wraps one of the bare sentinels, which hold no native
// error for moq-ffi to classify.
func isSentinel(err error, sentinels ...error) bool {
	// errors.Is panics unwrapping a nil *ffi.MoqError.
	var native *ffi.MoqError
	if errors.As(err, &native) {
		return false
	}
	return slices.ContainsFunc(sentinels, func(sentinel error) bool {
		return errors.Is(err, sentinel)
	})
}

// nativeError finds the error moq-ffi returned in err's chain, for moq-ffi to classify.
func nativeError(err error) (*ffi.MoqError, bool) {
	var native *ffi.MoqError
	return native, errors.As(err, &native) && native != nil
}

// ProtocolError is a protocol failure carrying the peer's session or stream code.
type ProtocolError struct {
	// Scope is whether Code is from the session or stream registry.
	Scope ErrorScope
	// Code is the integer on the wire, kept verbatim. Don't re-derive it from Kind: App and
	// Unknown each cover many codes, and the same kind is a different integer in each scope.
	Code uint32
	// Kind is the known kind when Code is recognized, otherwise ProtocolKindApp or ProtocolKindUnknown.
	Kind ProtocolKind
	// Message is a human-readable reason, for logs. Don't parse it.
	Message string
}

// ProtocolErrorOf reports the structured protocol failure, if err is one.
func ProtocolErrorOf(err error) (ProtocolError, bool) {
	var proto *ffi.MoqErrorProtocol
	if !errors.As(err, &proto) || proto == nil {
		return ProtocolError{}, false
	}
	d := proto.Details
	return ProtocolError{Scope: d.Scope, Code: d.Code, Kind: d.Kind, Message: d.Message}, true
}
