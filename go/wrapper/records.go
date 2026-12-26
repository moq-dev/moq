package moq

import (
	"fmt"
	"math"
	"math/bits"
	"time"

	ffi "moq.dev/moq-ffi/moq"
	"moq.dev/moq/internal/bridge"
)

// Timestamp is an exact media time: Value units at Scale units per second, with Value
// at most 2^61 - 1 and Scale non-zero and at most 2^62 - 1. A read carries the track's
// scale, so a tick such as 90 kHz survives a read and republish exactly.
//
// A scale-less track has no time, so there Scale is nil and Value is the frame's group key
// (a datagram's key); build one with Unscaled. The zero Timestamp is Unscaled(0).
// Scale is a pointer, so == compares its address: compare two with reflect.DeepEqual.
type Timestamp = ffi.MoqTimestamp

// Unscaled is the scale-less timestamp at group key key, or a datagram's key.
func Unscaled(key uint64) Timestamp {
	return Timestamp{Value: key}
}

// TimestampFromScale is value units at scale units per second; a write refuses one past
// the bounds above with ErrTimeOverflow.
func TimestampFromScale(value, scale uint64) Timestamp {
	return Timestamp{Value: value, Scale: &scale}
}

// TimestampFromDuration converts d exactly, at nanosecond scale, refusing a negative d.
func TimestampFromDuration(d time.Duration) (Timestamp, error) {
	if d < 0 {
		return Timestamp{}, fmt.Errorf("negative timestamp: %v", d)
	}
	return TimestampFromScale(uint64(d), uint64(time.Second)), nil
}

// TimestampToDuration converts t to a time.Duration, rounded down to a whole
// nanosecond, saturating past time.Duration's ~292 years. It fails on an unscaled
// timestamp, which has no time, and on a zero Scale, which no read returns.
func TimestampToDuration(t Timestamp) (time.Duration, error) {
	if t.Scale == nil {
		return 0, fmt.Errorf("unscaled timestamp #%d has no time", t.Value)
	}
	scale := *t.Scale
	if scale == 0 {
		return 0, fmt.Errorf("timestamp with a zero scale")
	}
	hi, lo := bits.Mul64(t.Value, uint64(time.Second))
	if hi >= scale {
		return time.Duration(math.MaxInt64), nil
	}
	ns, _ := bits.Div64(hi, lo, scale)
	if ns > math.MaxInt64 {
		return time.Duration(math.MaxInt64), nil
	}
	return time.Duration(ns), nil
}

// Frame is a raw track frame: a payload and its presentation timestamp, on both publish
// and receive. On a scale-less track the timestamp is Unscaled at the frame's group key.
type Frame = ffi.MoqFrame

// FrameHeader is a frame's header without its payload, as a metadata subscription reads it:
// the declared payload Size in bytes (0 for an empty frame) and its Timestamp (Unscaled at
// the frame's group key on a scale-less track).
type FrameHeader = ffi.MoqFrameHeader

// Datagram is a best-effort track datagram: its timestamp key (a bare Unscaled key on a
// scale-less track) and payload.
type Datagram = ffi.MoqDatagram

// DatagramInfo fixes a datagram track's publisher priority and optional timestamp scale.
type DatagramInfo = ffi.MoqDatagramInfo

// Delay is how far behind the live edge a subscriber or decoder plays: where it starts, and
// how late it may fall. The zero Delay is moq-net's default, no Min and a zero Max, which
// starts at the newest group and never waits for an older one.
type Delay struct {
	// Min is the target latency: the playout or jitter-buffer delay held behind the live edge,
	// or nil to leave it unstated. Once stated, zero included, a Range with no Start is a live
	// join that far behind the live edge; unstated, such a range reaches back as far as Max
	// allows, and a decoder starts it as zero. A range with a Start ignores it, and a missing
	// group is given up by Max alone. A Min past Max starts a live join no further back than the
	// group covering the point Max behind the live edge, since the publisher serves no older
	// group. No subscription carries it.
	//
	// Deprecated: state only Max. Delivery, a max delay and an order, replaces Delay in 0.23.
	Min *time.Duration
	// Max is how far a non-latest group may fall behind the live edge before a read stops waiting for
	// it. One already here is still returned, though a media reader passes over it too. Zero never
	// waits behind a newer group; a larger value tolerates that much reordering. With no range Start
	// and a nil Min, join this far behind live, or read from the oldest cached group with
	// MaxUnlimited. A range with a Start is history, delivered in full.
	Max time.Duration
	// MaxUnlimited ignores Max and sets no subscriber limit, leaving the publisher's max age
	// alone to bound it.
	MaxUnlimited bool
}

func (d Delay) ffi() (ffi.MoqDelay, error) {
	out := ffi.MoqDelay{Min: d.Min}
	if !d.MaxUnlimited {
		out.Max = &d.Max
	}
	if err := bridge.NonNegative(out.Min, "min delay"); err != nil {
		return out, err
	}
	return out, bridge.NonNegative(out.Max, "max delay")
}

func delayFromFFI(d ffi.MoqDelay) Delay {
	out := Delay{Min: d.Min, MaxUnlimited: d.Max == nil}
	if d.Max != nil {
		out.Max = *d.Max
	}
	return out
}

// Subscription holds subscriber-side delivery preferences: the Delay (where a range with no
// start begins and how late a non-latest group may fall before a read stops waiting for it) and the ranges
// of the track to deliver, each with its own priority and order (nil for one Range with no
// start at priority 0, while an empty non-nil slice asks for nothing). With nil ranges,
// media readers request buffered or historical groups oldest first, including decoder
// warmup. Live-edge joins and ordinary track subscriptions default to newest first.
//
// The zero Subscription is moq-net's defaults, the same as DefaultSubscription.
type Subscription struct {
	Delay  Delay
	Ranges []Range
}

// DefaultSubscription returns moq-net's defaults, whose zero Delay (no Min, a zero Max) starts
// at the newest group and never waits for an older one. A nil *Subscription means the same.
func DefaultSubscription() Subscription {
	d := ffi.MoqSubscriptionDefaults()
	var ranges []Range
	if d.Ranges != nil {
		ranges = *d.Ranges
	}
	return Subscription{Delay: delayFromFFI(d.Delay), Ranges: ranges}
}

func (s Subscription) ffi() (ffi.MoqSubscription, error) {
	var ranges *[]ffi.MoqRange
	if s.Ranges != nil {
		ranges = &s.Ranges
	}
	delay, err := s.Delay.ffi()
	return ffi.MoqSubscription{
		Delay:  delay,
		Ranges: ranges,
	}, err
}

func subscriptionFFI(s *Subscription) (*ffi.MoqSubscription, error) {
	if s == nil {
		return nil, nil
	}
	out, err := s.ffi()
	return &out, err
}

// TrackRefresh says when a subscriber asks a track's publisher for a new group,
// which TrackDemand.Refresh reports. The zero value asks for nothing.
//
// A track opting in starts each group with an independent frame (a keyframe or a
// snapshot), so a new group is something the publisher can make on request.
type TrackRefresh struct {
	// Ratio is how many times its first frame a group's later bytes may grow before
	// a joining subscriber asks for a new group. Zero asks on any join once a frame
	// follows the first; nil leaves joins to Interval alone.
	Ratio *uint32
	// Interval is how long after the newest group arrived a request may ask for
	// another, or nil for no wait. It caps how often the publisher makes groups
	// however many subscribers ask.
	Interval *time.Duration
}

// TrackInfo holds publisher-side track properties: priority, how long a
// superseded group stays fresh, when a subscriber asks for a new group, and the
// timescale in ticks per second (nil means untimed on both publish and receive).
// Priority is higher first; the zero Priority is the midpoint a nil TrackInfo
// uses. Compression compresses each group on the wire to peers that support it,
// nil sending frames as written; readers always see the original frames.
type TrackInfo struct {
	Priority int8
	// MaxAge is how long a superseded group stays fresh. Zero, the default, serves
	// only the live edge.
	MaxAge time.Duration
	// MaxAgeUnlimited ignores MaxAge and sets no publisher limit, leaving only the
	// cache to bound how long a superseded group is served: the ffi record's null MaxAge.
	MaxAgeUnlimited bool
	Refresh         TrackRefresh
	Timescale       *uint64
	Compression     *Compression
}

func trackInfoFFI(info *TrackInfo) (*ffi.MoqTrackInfo, error) {
	if info == nil {
		return nil, nil
	}
	out := &ffi.MoqTrackInfo{
		Priority: info.Priority,
		Refresh: ffi.MoqTrackRefresh{
			Ratio:    info.Refresh.Ratio,
			Interval: info.Refresh.Interval,
		},
		Timescale:   info.Timescale,
		Compression: optional(info.Compression),
	}
	if !info.MaxAgeUnlimited {
		out.MaxAge = &info.MaxAge
	}
	if err := bridge.NonNegative(out.MaxAge, "max age"); err != nil {
		return nil, err
	}
	return out, bridge.NonNegative(info.Refresh.Interval, "refresh interval")
}

func trackInfoFromFFI(info ffi.MoqTrackInfo) TrackInfo {
	out := TrackInfo{
		Priority:        info.Priority,
		MaxAgeUnlimited: info.MaxAge == nil,
		Refresh: TrackRefresh{
			Ratio:    info.Refresh.Ratio,
			Interval: info.Refresh.Interval,
		},
		Timescale: info.Timescale,
	}
	if info.MaxAge != nil {
		out.MaxAge = *info.MaxAge
	}
	if info.Compression != nil {
		out.Compression = *info.Compression
	}
	return out
}

// ConnectionStats holds transport metrics for a session (RTT, bandwidth, byte
// and packet counters); each field is nil when unreported.
type ConnectionStats struct {
	RTT                  *time.Duration
	EstimatedSendRateBps *uint64
	BytesSent            *uint64
	BytesReceived        *uint64
	BytesLost            *uint64
	PacketsSent          *uint64
	PacketsReceived      *uint64
	PacketsLost          *uint64
	// Version is the negotiated protocol version, spelled like ClientConfig.Versions.
	Version *string
	// DatagramsUnrouted counts datagrams received for a subscription with no datagram
	// track; nil on a version without datagrams.
	DatagramsUnrouted *uint64
}

func connectionStatsFromFFI(s ffi.MoqConnectionStats) ConnectionStats {
	return ConnectionStats{
		RTT:                  s.Rtt,
		EstimatedSendRateBps: s.EstimatedSendRateBps,
		BytesSent:            s.BytesSent,
		BytesReceived:        s.BytesReceived,
		BytesLost:            s.BytesLost,
		PacketsSent:          s.PacketsSent,
		PacketsReceived:      s.PacketsReceived,
		PacketsLost:          s.PacketsLost,
		Version:              s.Version,
		DatagramsUnrouted:    s.DatagramsUnrouted,
	}
}

// Grant is what the peer lets this side do, in this side's own paths. Each prefix
// covers its path and everything beneath it. An empty list grants nothing in that
// direction; the empty prefix "" grants everything.
type Grant struct {
	// Publish lists the broadcast prefixes this side may publish to the peer.
	Publish []string
	// Subscribe lists the broadcast prefixes this side may subscribe to from the peer.
	Subscribe []string
	// Expires is how long until the grant lapses, measured when it was read, or nil for never.
	Expires *time.Duration
}

func grantFromFFI(g *ffi.MoqGrant) *Grant {
	if g == nil {
		return nil
	}
	return &Grant{Publish: g.Publish, Subscribe: g.Subscribe, Expires: g.Expires}
}
