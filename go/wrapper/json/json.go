// Package json publishes and consumes JSON tracks, mirroring the moq-json crate.
//
// Each type wraps a track from package moq: a producer takes over a
// [moq.TrackProducer] (the snapshot and stream producers also advertise it in
// their broadcast's catalog, which has no window mode), and a consumer takes
// over a [moq.TrackConsumer] that has not read a group yet. The track can come
// from a request as well as by name. Compression is the track's: publish JSON
// with [moq.TrackInfo] Compression set, and a consumer reads it with no option of
// its own. Every write (a snapshot update, a stream append, a window push or
// pop) takes a timestamp on the broadcast clock, the epoch every track in the
// broadcast shares (read it with media.CatalogProducer.Now), so the track needs
// a [moq.TrackInfo] Timescale; one without is refused. Import it under an alias next to encoding/json:
//
//	import moqjson "moq.dev/moq/json"
package json

import (
	"context"
	stdjson "encoding/json"
	"fmt"
	"iter"
	"sync"
	"time"

	"moq.dev/moq"
	ffi "moq.dev/moq-ffi/moq"
	"moq.dev/moq/internal/bridge"
)

// SnapshotOptions configures a lossy latest-value JSON producer.
type SnapshotOptions struct {
	// Deltas encodes updates as merge-patch deltas against the group's snapshot. Nil
	// enables them, matching the other bindings; a pointer to false publishes every
	// update as a full snapshot in its own group. With deltas on, give the track a
	// refresh ratio so a joiner past it gets the value restated in a fresh group.
	Deltas *bool
}

// deltas resolves the configured switch. Go has no field defaults, so this restates the
// `#[uniffi(default = true)]` on moq-ffi's MoqJsonSnapshotConfig (itself pinned to
// moq-json's default by a Rust test).
func (o SnapshotOptions) deltas() bool {
	return o.Deltas == nil || *o.Deltas
}

// WindowOptions configures a sliding-window JSON producer.
type WindowOptions struct {
	// CheckpointRecords bounds the records retained and restated when a group rolls,
	// for a window that is never popped: a reader that keeps up still sees every
	// record, while a later joiner gets a WindowEventSkip for the older ones. Nil restates
	// the whole window; zero is refused.
	CheckpointRecords *uint64
}

// SnapshotProducer publishes a JSON value as lossy latest state.
type SnapshotProducer struct {
	inner *ffi.MoqJsonSnapshotProducer
}

// NewSnapshotProducer publishes track as a lossy latest-value JSON track, advertised in
// broadcast's catalog until it finishes. It takes over track, whose handle is closed
// afterward, and fails if the catalog already carries the track's name or track has no
// timescale.
func NewSnapshotProducer(broadcast *moq.BroadcastProducer, track *moq.TrackProducer, options SnapshotOptions) (*SnapshotProducer, error) {
	inner, err := ffi.NewMoqJsonSnapshotProducer(
		bridge.BroadcastProducer(broadcast),
		bridge.TrackProducer(track),
		ffi.MoqJsonSnapshotConfig{Deltas: options.deltas()},
	)
	if err != nil {
		return nil, err
	}
	return &SnapshotProducer{inner: inner}, nil
}

// Update publishes value at timestamp on the broadcast clock.
// It is a no-op when unchanged.
func (p *SnapshotProducer) Update(value any, timestamp moq.Timestamp) error {
	encoded, err := stdjson.Marshal(value)
	if err != nil {
		return err
	}
	return p.inner.Update(string(encoded), timestamp)
}

// Demand returns a watch-only handle to whether the track has subscribers.
func (p *SnapshotProducer) Demand() (*moq.TrackDemand, error) {
	inner, err := p.inner.Demand()
	if err != nil {
		return nil, err
	}
	return bridge.TrackDemand(inner).(*moq.TrackDemand), nil
}

// Close releases the producer on the calling goroutine without finishing its track: a
// track nobody wants ends cleanly, and a reader that joined since is served by the next
// request for it while a request handler is live. The producer is unusable afterwards.
func (p *SnapshotProducer) Close() { p.inner.Destroy() }

// Finish closes the snapshot track.
func (p *SnapshotProducer) Finish() error {
	return p.inner.Finish()
}

// StreamProducer publishes an ordered lossless log of JSON records.
type StreamProducer struct {
	inner *ffi.MoqJsonStreamProducer
}

// NewStreamProducer publishes track as a lossless append-log JSON track, advertised in
// broadcast's catalog until it finishes. It takes over track, whose handle is closed
// afterward, and fails if the catalog already carries the track's name or track has no
// timescale.
func NewStreamProducer(broadcast *moq.BroadcastProducer, track *moq.TrackProducer) (*StreamProducer, error) {
	inner, err := ffi.NewMoqJsonStreamProducer(bridge.BroadcastProducer(broadcast), bridge.TrackProducer(track))
	if err != nil {
		return nil, err
	}
	return &StreamProducer{inner: inner}, nil
}

// Append adds one JSON record at timestamp on the broadcast clock.
func (p *StreamProducer) Append(value any, timestamp moq.Timestamp) error {
	encoded, err := stdjson.Marshal(value)
	if err != nil {
		return err
	}
	return p.inner.Append(string(encoded), timestamp)
}

// Demand returns a watch-only handle to whether the track has subscribers.
func (p *StreamProducer) Demand() (*moq.TrackDemand, error) {
	inner, err := p.inner.Demand()
	if err != nil {
		return nil, err
	}
	return bridge.TrackDemand(inner).(*moq.TrackDemand), nil
}

// Close releases the producer on the calling goroutine without finishing its track: a
// track nobody wants ends cleanly, and a reader that joined since is served by the next
// request for it while a request handler is live. Once it appended a record, that reader
// reads Dropped instead, since another producer could not continue its log. The producer is
// unusable afterwards.
func (p *StreamProducer) Close() { p.inner.Destroy() }

// Finish closes the stream track.
func (p *StreamProducer) Finish() error {
	return p.inner.Finish()
}

// Timed is a JSON value and the timestamp of the frame that carried it.
type Timed struct {
	// Value is the JSON document.
	Value stdjson.RawMessage
	// Timestamp is on the broadcast clock, or moq.Unscaled at the frame's group key on a
	// scale-less track.
	Timestamp moq.Timestamp
}

func timed(value *ffi.MoqJsonValue) *Timed {
	if value == nil {
		return nil
	}
	return &Timed{Value: stdjson.RawMessage(value.Value), Timestamp: value.Timestamp}
}

// SnapshotConsumer receives each reconstructed JSON state.
type SnapshotConsumer struct {
	inner *ffi.MoqJsonSnapshotConsumer
	state *snapshotState
}

// Copies of a SnapshotConsumer share its subscription and its delivery state.
type snapshotState struct {
	mu sync.Mutex
	// Cancel clears cursor so a read already returning cannot publish a position.
	cursor *snapshotCursor
}

type snapshotCursor struct {
	position *moq.Position
}

// SnapshotConsumerOptions configures a snapshot consumer's subscription.
type SnapshotConsumerOptions struct {
	// Priority is the subscription's delivery priority, higher first, as
	// moq.Range.Priority.
	Priority int8
	// Delay is the reader's playout delay behind the live edge, the subscription's
	// Delay.Min and Delay.Max. Zero skips a snapshot the moment a newer one arrives. A
	// reader that holds each snapshot until media reaches its timestamp sets its delay, so
	// a superseded snapshot it may still need stays deliverable that long and Next yields it.
	Delay time.Duration
}

// NewSnapshotConsumer subscribes to the track named name on broadcast and reads it as a
// lossy latest-value JSON track. The consumer owns its subscription, at the options'
// priority and delay; a read waits for it to resolve and fails if it cannot.
func NewSnapshotConsumer(broadcast *moq.BroadcastConsumer, name string, options SnapshotConsumerOptions) (*SnapshotConsumer, error) {
	if err := bridge.NonNegative(&options.Delay, "snapshot delay"); err != nil {
		return nil, err
	}
	config := ffi.MoqJsonSnapshotConsumerConfig{Priority: options.Priority, Delay: options.Delay}
	inner, err := ffi.NewMoqJsonSnapshotConsumer(bridge.BroadcastConsumer(broadcast), name, &config)
	if err != nil {
		return nil, err
	}
	return &SnapshotConsumer{inner: inner, state: &snapshotState{cursor: &snapshotCursor{}}}, nil
}

// Position returns the group and frame of the newest state yielded, or nil before a yield or after cancellation.
func (c *SnapshotConsumer) Position() *moq.Position {
	c.state.mu.Lock()
	defer c.state.mu.Unlock()
	cursor := c.state.cursor
	if cursor == nil || cursor.position == nil {
		return nil
	}
	position := *cursor.position
	return &position
}

// Next returns the next state in order, or nil when the track ends. It skips
// every group a newer one supersedes.
func (c *SnapshotConsumer) Next(ctx context.Context) (*Timed, error) {
	return c.read(ctx, false)
}

// Latest skips to the newest state, or waits for one; nil when the track ends.
// Skipped states are gone, and Next continues after this one.
func (c *SnapshotConsumer) Latest(ctx context.Context) (*Timed, error) {
	return c.read(ctx, true)
}

func (c *SnapshotConsumer) read(ctx context.Context, latest bool) (*Timed, error) {
	snapshot, err := bridge.Call(ctx, nil, func(ctx context.Context) (*ffi.MoqJsonSnapshot, error) {
		return c.inner.Read(ctx, latest)
	})
	if err != nil || snapshot == nil {
		return nil, err
	}
	c.state.mu.Lock()
	if cursor := c.state.cursor; cursor != nil {
		last, next := cursor.position, snapshot.Position
		if last == nil || next.Group > last.Group || (next.Group == last.Group && next.Frame > last.Frame) {
			cursor.position = &next
		}
	}
	c.state.mu.Unlock()
	return timed(&snapshot.Value), nil
}

// All ranges over each JSON state until the track ends.
func (c *SnapshotConsumer) All(ctx context.Context) iter.Seq2[*Timed, error] {
	return bridge.Seq(ctx, c.Cancel, c.Next)
}

// Cancel stops current and future reads.
func (c *SnapshotConsumer) Cancel() {
	c.state.mu.Lock()
	c.state.cursor = nil
	c.state.mu.Unlock()
	c.inner.Cancel()
}

// StreamConsumer receives every JSON record in order.
type StreamConsumer struct {
	inner *ffi.MoqJsonStreamConsumer
}

// NewStreamConsumer reads track as a lossless append-log JSON track. It takes over
// track, whose handle is closed afterward, and fails if track has already read a group.
func NewStreamConsumer(track *moq.TrackConsumer) (*StreamConsumer, error) {
	inner, err := ffi.NewMoqJsonStreamConsumer(bridge.TrackConsumer(track))
	if err != nil {
		return nil, err
	}
	return &StreamConsumer{inner: inner}, nil
}

// Next returns the next JSON record, or nil when the track ends.
func (c *StreamConsumer) Next(ctx context.Context) (*Timed, error) {
	value, err := bridge.Call(ctx, nil, c.inner.Next)
	return timed(value), err
}

// All ranges over every JSON record until the track ends.
func (c *StreamConsumer) All(ctx context.Context) iter.Seq2[*Timed, error] {
	return bridge.Seq(ctx, c.inner.Cancel, c.Next)
}

// Cancel stops current and future reads.
func (c *StreamConsumer) Cancel() {
	c.inner.Cancel()
}

// WindowProducer publishes a sliding window of JSON records, pushed at the back
// and popped from the front.
type WindowProducer struct {
	inner *ffi.MoqJsonWindowProducer
}

// NewWindowProducer publishes track as a JSON window track. The window rolls to
// new groups that restate the records it retains, so a reader can join at any
// point; give the track a refresh ratio so a joiner past it gets a fresh group.
// It takes over track, whose handle is closed afterward, and fails if track has
// no timescale. It is not advertised in the catalog, which has no window mode.
func NewWindowProducer(track *moq.TrackProducer, options WindowOptions) (*WindowProducer, error) {
	inner, err := ffi.NewMoqJsonWindowProducer(
		bridge.TrackProducer(track),
		ffi.MoqJsonWindowConfig{CheckpointRecords: options.CheckpointRecords},
	)
	if err != nil {
		return nil, err
	}
	return &WindowProducer{inner: inner}, nil
}

// Push appends one JSON record at timestamp on the broadcast clock.
func (p *WindowProducer) Push(value any, timestamp moq.Timestamp) error {
	encoded, err := stdjson.Marshal(value)
	if err != nil {
		return err
	}
	return p.inner.Push(string(encoded), timestamp)
}

// Pop drops count records from the front of the window, clamped to what it holds,
// at timestamp on the broadcast clock.
func (p *WindowProducer) Pop(count uint64, timestamp moq.Timestamp) error {
	return p.inner.Pop(count, timestamp)
}

// Cut closes the open group, so the next edit opens one restating the retained
// window. It is a no-op when no group is open. Cut at a natural boundary, such as
// the end of an utterance.
func (p *WindowProducer) Cut() error {
	return p.inner.Cut()
}

// Demand returns a watch-only handle to whether the track has subscribers.
func (p *WindowProducer) Demand() (*moq.TrackDemand, error) {
	inner, err := p.inner.Demand()
	if err != nil {
		return nil, err
	}
	return bridge.TrackDemand(inner).(*moq.TrackDemand), nil
}

// Close releases the producer on the calling goroutine without finishing its track: a
// track nobody wants ends cleanly, and a reader that joined since is served by the next
// request for it while a request handler is live. Once it pushed a record, that reader
// reads Dropped instead, since another producer would number its records afresh. The
// producer is unusable afterwards.
func (p *WindowProducer) Close() { p.inner.Destroy() }

// Finish closes the window track.
func (p *WindowProducer) Finish() error {
	return p.inner.Finish()
}

// WindowEvent is one change to a window: a WindowEventPush, WindowEventPop, or WindowEventSkip.
type WindowEvent interface {
	windowEvent()
}

// WindowEventPush is a record joining the window at its absolute index.
type WindowEventPush struct {
	// Index is the record's absolute index.
	Index uint64
	// Value is the JSON document.
	Value stdjson.RawMessage
}

// WindowEventPop is the records in [Start, End) leaving the window.
type WindowEventPop struct {
	// Start is the first index popped.
	Start uint64
	// End is one past the last index popped.
	End uint64
}

// WindowEventSkip is the records in [Start, End) that will never be delivered: they
// were pushed and dropped while this reader was behind, or fell outside the
// producer's checkpoint when it joined.
type WindowEventSkip struct {
	// Start is the first index skipped.
	Start uint64
	// End is one past the last index skipped.
	End uint64
}

func (WindowEventPush) windowEvent() {}
func (WindowEventPop) windowEvent()  {}
func (WindowEventSkip) windowEvent() {}

// WindowTimed is a window change and the timestamp of the frame that carried it.
type WindowTimed struct {
	// Event is the change to the window.
	Event WindowEvent
	// Timestamp is on the broadcast clock, or moq.Unscaled at the frame's group key on a
	// scale-less track. A record first learned of from a group's restatement carries that
	// frame's time, not its original push time.
	Timestamp moq.Timestamp
}

func windowTimed(value *ffi.MoqJsonWindowTimed) (*WindowTimed, error) {
	if value == nil {
		return nil, nil
	}
	out := &WindowTimed{Timestamp: value.Timestamp}
	switch event := value.Event.(type) {
	case ffi.MoqJsonWindowEventPush:
		out.Event = WindowEventPush{Index: event.Index, Value: stdjson.RawMessage(event.Value)}
	case ffi.MoqJsonWindowEventPop:
		out.Event = WindowEventPop{Start: event.Start, End: event.End}
	case ffi.MoqJsonWindowEventSkip:
		out.Event = WindowEventSkip{Start: event.Start, End: event.End}
	default:
		return nil, fmt.Errorf("unknown window event: %T", event)
	}
	return out, nil
}

// WindowConsumer receives each change to a JSON window in order.
type WindowConsumer struct {
	inner *ffi.MoqJsonWindowConsumer
}

// NewWindowConsumer reads track as a JSON window track. It takes over track,
// whose handle is closed afterward, and fails if track has already read a group.
func NewWindowConsumer(track *moq.TrackConsumer) (*WindowConsumer, error) {
	inner, err := ffi.NewMoqJsonWindowConsumer(bridge.TrackConsumer(track))
	if err != nil {
		return nil, err
	}
	return &WindowConsumer{inner: inner}, nil
}

// Next returns the next change to the window, or nil when the track ends. Group
// rolls never surface.
func (c *WindowConsumer) Next(ctx context.Context) (*WindowTimed, error) {
	value, err := bridge.Call(ctx, nil, c.inner.Next)
	if err != nil {
		return nil, err
	}
	return windowTimed(value)
}

// All ranges over every change to the window until the track ends.
func (c *WindowConsumer) All(ctx context.Context) iter.Seq2[*WindowTimed, error] {
	return bridge.Seq(ctx, c.inner.Cancel, c.Next)
}

// Cancel stops current and future reads.
func (c *WindowConsumer) Cancel() {
	c.inner.Cancel()
}
