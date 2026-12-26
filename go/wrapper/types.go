package moq

import (
	ffi "moq.dev/moq-ffi/moq"
)

// Record, enum, and small object types re-exported from the ffi layer without the Moq prefix.
// These are plain data, so type aliases are exact: a moq.Position is an
// ffi.MoqPosition, constructible and comparable across the boundary.
type (
	// CongestionControl is the congestion control algorithm for a QUIC connection. Build one with
	// KBRCongestionControl, BBRCongestionControl, CubicCongestionControl, or UnlimitedCongestionControl; a new algorithm
	// joins as a new builder named after it.
	CongestionControl = ffi.MoqCongestionControl
	// ErrorScope is whether a protocol code is from the session or stream registry.
	ErrorScope = ffi.MoqErrorScope
	// FetchGroupOptions configures a single FetchGroup call.
	FetchGroupOptions = ffi.MoqFetchGroupOptions
	// ProtocolKind is a recognized protocol kind, or App / Unknown when the code is not named.
	ProtocolKind = ffi.MoqProtocolKind
	// OriginConfig configures a new origin, such as its maximum cache size in bytes.
	OriginConfig = ffi.MoqOriginConfig
	// RouteInfo is the read-only facts on a received route: the Identity of the stream it serves (routes with one identity are one continuous stream), its static production and link cost (lower wins), and whether a usable path reaches it (Available).
	RouteInfo = ffi.MoqRouteInfo
	// StableIdentity pairs a continuous stream with its publisher epoch. Build one with
	// NewStableIdentity rather than a struct literal, which can leave Id nil.
	StableIdentity = ffi.MoqStableIdentity
	// Identity names one continuous stream at a path. Compare two with Eq: a session mints one
	// for a route whose wire carries none, and it differs from a named identity with the same Text.
	Identity = ffi.MoqIdentity
	// Announce is a route over a prefix: the origin-relative Prefix and the RouteInfo
	// serving it. It carries no broadcast; resolve a path with [OriginConsumer.Request].
	Announce = ffi.MoqAnnounce
	// AnnounceEvent is what an AnnounceConsumer yields: AnnounceEventPresent, AnnounceEventAbsent,
	// or AnnounceEventUnknown.
	// Another publisher identity taking a path over keeps it present; see it with [OriginConsumer.Follow].
	AnnounceEvent = ffi.MoqAnnounceEvent
	// AnnounceEventPresent reports a route now covering a path that was absent; it may arrive unavailable.
	AnnounceEventPresent = ffi.MoqAnnounceEventPresent
	// AnnounceEventAbsent reports that no route covers a path any more, whether its origin withdrew it
	// or this side let go of it, carrying its last route.
	AnnounceEventAbsent = ffi.MoqAnnounceEventAbsent
	// AnnounceEventUnknown is an event this version of the package cannot name yet; skip it.
	AnnounceEventUnknown = ffi.MoqAnnounceEventUnknown
	// Range is a span of a track to deliver: from the group containing Start through the group
	// containing End, each an Unscaled Timestamp in the track's timescale (a scaled one is
	// refused). Every start is the first frame of its group, and every end includes its whole
	// group. A nil Start is no start, which the subscription's Delay places: a stated Min is a
	// live join that far behind the live edge (zero is the latest group), and an unstated one
	// reaches back as far as Max allows. A nil End keeps following the live edge. Priority is
	// how urgently its groups go out, higher first, and Order which of them comes first, nil for
	// newest first. Before moq-lite-07 the publisher sends every range at the highest priority
	// any asks, newest first.
	Range = ffi.MoqRange
	// Order is which of a range's groups comes first, as the publisher sends them and
	// RecvGroup returns those held. Before moq-lite-07 the publisher sends newest first whatever
	// this asks.
	Order = ffi.MoqOrder
	// Compression is how a track's frames are compressed on the wire. Build one with
	// DeflateCompression, and compare a received one by Name; a new compression joins as a
	// new builder.
	Compression = ffi.MoqCompression
	// Position is a location within a track: a group start and a frame index in it.
	Position = ffi.MoqPosition
	// IdleTimeouts is the idle timeout each transport uses while QUICConfig.IdleTimeout is nil.
	IdleTimeouts = ffi.MoqIdleTimeouts
)

// Order values: which group comes first, as the publisher sends them and RecvGroup returns
// those held.
const (
	// OrderAscending sends the oldest first, draining a backlog in start order.
	OrderAscending = ffi.MoqOrderAscending
	// OrderDescending sends the newest first, so congestion sheds the backlog rather than the live edge.
	OrderDescending = ffi.MoqOrderDescending
)

// DeflateCompression makes each group one DEFLATE stream, which suits small, repetitive frames like JSON.
func DeflateCompression() *Compression {
	return ffi.MoqCompressionDeflate()
}

// KBRCongestionControl is KBR, the default: BBR v3 that also steps down when a lossless
// capacity drop builds a queue.
func KBRCongestionControl() *CongestionControl {
	return ffi.MoqCongestionControlKbr()
}

// BBRCongestionControl is BBR v3 without KBR's step-down: it keeps queues short and the send
// rate steady.
func BBRCongestionControl() *CongestionControl {
	return ffi.MoqCongestionControlBbr()
}

// CubicCongestionControl is CUBIC: it chases throughput, so the send rate sawtooths.
func CubicCongestionControl() *CongestionControl {
	return ffi.MoqCongestionControlCubic()
}

// UnlimitedCongestionControl runs no congestion control and no pacing, for tests and controlled links.
func UnlimitedCongestionControl() *CongestionControl {
	return ffi.MoqCongestionControlUnlimited()
}

// ParseIdentity names an identity with text, failing with ErrInvalidIdentity when it is empty or longer than 256 UTF-8 bytes.
func ParseIdentity(text string) (*Identity, error) {
	return ffi.MoqIdentityParse(text)
}

// NewStableIdentity pairs the stream id with the publisher's epoch, which the caller raises on each restart. It panics if id is nil.
func NewStableIdentity(id *Identity, epoch uint64) StableIdentity {
	if id == nil {
		panic("moq: NewStableIdentity with a nil identity")
	}
	return StableIdentity{Id: id, Epoch: epoch}
}

// Versions lists the protocol versions offered by default, most preferred
// first, spelled the way ClientConfig.Versions takes them.
func Versions() []string {
	return ffi.MoqVersions()
}

// IdleTimeoutDefaults reports the default idle timeouts for QUIC and QMux
// (including WebSocket), for display while QUICConfig.IdleTimeout is nil.
func IdleTimeoutDefaults() IdleTimeouts {
	return ffi.MoqIdleTimeoutDefaults()
}

// LogLevel sets the native log level (e.g. "info", "debug"), once per process.
// Errors are logged until it is called. Logs go to stderr, and the RUST_LOG
// environment variable overrides the level: RUST_LOG=off logs nothing.
func LogLevel(level string) error {
	return ffi.MoqLogLevel(level)
}

// Protocol registries and recognized kinds carried by a ProtocolError.
const (
	// ErrorScopeSession identifies a session close code.
	ErrorScopeSession = ffi.MoqErrorScopeSession
	// ErrorScopeStream identifies a stream reset code.
	ErrorScopeStream = ffi.MoqErrorScopeStream
	// ProtocolKindCancel identifies cancel.
	ProtocolKindCancel = ffi.MoqProtocolKindCancel
	// ProtocolKindInternal identifies internal.
	ProtocolKindInternal = ffi.MoqProtocolKindInternal
	// ProtocolKindUnauthorized identifies unauthorized.
	ProtocolKindUnauthorized = ffi.MoqProtocolKindUnauthorized
	// ProtocolKindExpired identifies an expired authorization token.
	ProtocolKindExpired = ffi.MoqProtocolKindExpired
	// ProtocolKindProtocolViolation identifies protocol violation.
	ProtocolKindProtocolViolation = ffi.MoqProtocolKindProtocolViolation
	// ProtocolKindGoawayTimeout identifies goaway timeout.
	ProtocolKindGoawayTimeout = ffi.MoqProtocolKindGoawayTimeout
	// ProtocolKindTimeout identifies timeout.
	ProtocolKindTimeout = ffi.MoqProtocolKindTimeout
	// ProtocolKindVersion identifies version.
	ProtocolKindVersion = ffi.MoqProtocolKindVersion
	// ProtocolKindDeliveryTimeout identifies delivery timeout.
	ProtocolKindDeliveryTimeout = ffi.MoqProtocolKindDeliveryTimeout
	// ProtocolKindGoingAway identifies going away.
	ProtocolKindGoingAway = ffi.MoqProtocolKindGoingAway
	// ProtocolKindTooFarBehind identifies too far behind.
	ProtocolKindTooFarBehind = ffi.MoqProtocolKindTooFarBehind
	// ProtocolKindMalformedTrack identifies malformed track.
	ProtocolKindMalformedTrack = ffi.MoqProtocolKindMalformedTrack
	// ProtocolKindNotFound identifies not found.
	ProtocolKindNotFound = ffi.MoqProtocolKindNotFound
	// ProtocolKindUnroutable identifies unroutable.
	ProtocolKindUnroutable = ffi.MoqProtocolKindUnroutable
	// ProtocolKindOld identifies old.
	ProtocolKindOld = ffi.MoqProtocolKindOld
	// ProtocolKindEvicted identifies evicted.
	ProtocolKindEvicted = ffi.MoqProtocolKindEvicted
	// ProtocolKindWrongSize identifies wrong size.
	ProtocolKindWrongSize = ffi.MoqProtocolKindWrongSize
	// ProtocolKindFrameTooLarge identifies frame too large.
	ProtocolKindFrameTooLarge = ffi.MoqProtocolKindFrameTooLarge
	// ProtocolKindTimestampMismatch identifies timestamp mismatch.
	ProtocolKindTimestampMismatch = ffi.MoqProtocolKindTimestampMismatch
	// ProtocolKindApp identifies app.
	ProtocolKindApp = ffi.MoqProtocolKindApp
	// ProtocolKindUnknown identifies unknown.
	ProtocolKindUnknown = ffi.MoqProtocolKindUnknown
	// ProtocolKindTooManyRequests identifies an exceeded session request cap.
	ProtocolKindTooManyRequests = ffi.MoqProtocolKindTooManyRequests
	// ProtocolKindMalformedAuthToken identifies an unparseable authorization token.
	ProtocolKindMalformedAuthToken = ffi.MoqProtocolKindMalformedAuthToken
	// ProtocolKindUnsupported identifies a requested feature, token, or grant the peer cannot support (session or stream).
	ProtocolKindUnsupported = ffi.MoqProtocolKindUnsupported
	// ProtocolKindControlTimeout identifies a control request that took too long to answer (stream only).
	ProtocolKindControlTimeout = ffi.MoqProtocolKindControlTimeout
	// ProtocolKindGroupTooLarge identifies a group a peer aborted because it could not make room for it.
	ProtocolKindGroupTooLarge = ffi.MoqProtocolKindGroupTooLarge
	// ProtocolKindSkip identifies a publisher declaring that no group will ever exist at these starts.
	ProtocolKindSkip = ffi.MoqProtocolKindSkip
)
