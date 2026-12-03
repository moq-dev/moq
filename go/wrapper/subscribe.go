package moq

import (
	"context"
	"iter"

	ffi "moq.dev/moq-ffi/moq"
	"moq.dev/moq/internal/bridge"
)

// BroadcastConsumer reads tracks from a broadcast.
type BroadcastConsumer struct {
	inner *ffi.MoqBroadcastConsumer
}

// Closed blocks until the broadcast ends: its publisher closed it, or every producer
// left. Cancelling ctx stops waiting.
func (b *BroadcastConsumer) Closed(ctx context.Context) error {
	return b.inner.Closed(ctx)
}

// SubscribeTrack subscribes to a track, receiving arbitrary byte payloads.
// subscription tunes delivery priority, group range, and staleness; pass nil for defaults.
func (b *BroadcastConsumer) SubscribeTrack(
	ctx context.Context,
	name string,
	subscription *Subscription,
) (*TrackConsumer, error) {
	sub, err := subscriptionFFI(subscription)
	if err != nil {
		return nil, err
	}
	inner, err := b.inner.SubscribeTrack(ctx, name, sub)
	if err != nil {
		return nil, err
	}
	return &TrackConsumer{inner: inner}, nil
}

// SubscribeMeta subscribes to a track's metadata: its groups and each frame's header,
// without the payload. It is a subscription of its own beside any SubscribeTrack of the same
// track; to read the payload after all, subscribe to the track from the group reached.
// subscription works as in SubscribeTrack.
func (b *BroadcastConsumer) SubscribeMeta(
	ctx context.Context,
	name string,
	subscription *Subscription,
) (*MetaConsumer, error) {
	sub, err := subscriptionFFI(subscription)
	if err != nil {
		return nil, err
	}
	inner, err := b.inner.SubscribeMeta(ctx, name, sub)
	if err != nil {
		return nil, err
	}
	return &MetaConsumer{inner: inner}, nil
}

// FetchGroup fetches one complete group by track name and group start
// without holding a live subscription.
func (b *BroadcastConsumer) FetchGroup(
	ctx context.Context,
	name string,
	start uint64,
	options *FetchGroupOptions,
) (*GroupConsumer, error) {
	inner, err := b.inner.FetchGroup(ctx, name, start, options)
	if err != nil {
		return nil, err
	}
	return &GroupConsumer{inner: inner}, nil
}

// GroupConsumer is a stream of raw frames within a single group.
type GroupConsumer struct {
	inner *ffi.MoqGroupConsumer
}

// Start is this group's start within the track.
func (g *GroupConsumer) Start() uint64 {
	return g.inner.Start()
}

// ReadFrame returns the next raw frame, or (nil, nil) when the group ends.
func (g *GroupConsumer) ReadFrame(ctx context.Context) (*Frame, error) {
	return bridge.Call(ctx, nil, g.inner.ReadFrame)
}

// All ranges over raw frames until the group ends or the loop breaks.
func (g *GroupConsumer) All(ctx context.Context) iter.Seq2[*Frame, error] {
	return bridge.Seq(ctx, g.inner.Cancel, g.ReadFrame)
}

// Cancel stops the stream.
func (g *GroupConsumer) Cancel() {
	g.inner.Cancel()
}

// TrackConsumer is a stream of groups from a track. Each group is itself a
// stream of raw frames.
type TrackConsumer struct {
	inner *ffi.MoqTrackConsumer
}

// RecvGroup returns the next group in arrival order (possibly out of start order),
// or (nil, nil) when the track ends. Groups already held come in the
// subscription's group order, newest first unless it asks ascending. Prefer this
// for live, latency-sensitive consumption.
func (t *TrackConsumer) RecvGroup(ctx context.Context) (*GroupConsumer, error) {
	return t.group(ctx, t.inner.RecvGroup)
}

// NextGroup returns the next group in start order, skipping forward if
// behind, or (nil, nil) when the track ends. Prefer this when order matters
// more than latency. Shares the ordered cursor with ReadFrame: a group one
// method has already taken is not returned by the other.
func (t *TrackConsumer) NextGroup(ctx context.Context) (*GroupConsumer, error) {
	return t.group(ctx, t.inner.NextGroup)
}

func (t *TrackConsumer) group(ctx context.Context, next func(context.Context) (**ffi.MoqGroupConsumer, error)) (*GroupConsumer, error) {
	res, err := bridge.CallHandle(ctx, nil, func(ctx context.Context) (*ffi.MoqGroupConsumer, error) {
		res, err := next(ctx)
		if err != nil || res == nil {
			return nil, err
		}
		return *res, nil
	})
	if err != nil || res == nil {
		return nil, err
	}
	return &GroupConsumer{inner: res}, nil
}

// ReadFrame reads the first raw frame of the next group, or (nil, nil)
// when the track ends. Convenient for one-frame-per-group tracks. Completed
// empty groups are skipped, and so are failed ones; a nil frame is track EOF,
// not an empty group. An error means the track itself ended with one, or
// [ErrAlreadyCommitted] once this track was read with RecvGroup.
func (t *TrackConsumer) ReadFrame(ctx context.Context) (*Frame, error) {
	return bridge.Call(ctx, nil, t.inner.ReadFrame)
}

// Info returns the publisher-side track properties learned during subscription.
func (t *TrackConsumer) Info() TrackInfo {
	return trackInfoFromFFI(t.inner.Info())
}

// Update changes this subscriber's delivery preferences. It fails on a
// negative delay, or a range time the track can't serve.
func (t *TrackConsumer) Update(subscription Subscription) error {
	sub, err := subscription.ffi()
	if err != nil {
		return err
	}
	return t.inner.Update(sub)
}

// Refresh asks the publisher for a group newer than the newest held, and
// returns once the request is sent. It is judged by the track's TrackRefresh:
// sent once the newest group is old enough, when whatever serves the track
// reads it (the session forwarding it upstream, or a local publisher blocked in
// TrackDemand.Refresh). Concurrent calls share one request and all return when
// it is sent. Cancelling ctx before then withdraws this call's request. It
// returns at once when there is nothing to send, or when a newer group lands
// first. The new group arrives through the normal reads, such as NextGroup.
func (t *TrackConsumer) Refresh(ctx context.Context) error {
	return bridge.CallErr(ctx, nil, t.inner.Refresh)
}

// Groups ranges over groups in start order.
func (t *TrackConsumer) Groups(ctx context.Context) iter.Seq2[*GroupConsumer, error] {
	return bridge.Seq(ctx, t.inner.Cancel, t.NextGroup)
}

// GroupsAsArrived ranges over groups in arrival order, including
// out-of-order deliveries. Groups already held come in the subscription's
// order, newest first unless it asks ascending, as RecvGroup returns them.
func (t *TrackConsumer) GroupsAsArrived(ctx context.Context) iter.Seq2[*GroupConsumer, error] {
	return bridge.Seq(ctx, t.inner.Cancel, t.RecvGroup)
}

// Cancel stops the stream.
func (t *TrackConsumer) Cancel() {
	t.inner.Cancel()
}

// MetaConsumer is a metadata subscription: a stream of groups from a track, each a stream of
// frame headers without their payloads.
type MetaConsumer struct {
	inner *ffi.MoqMetaConsumer
}

// RecvGroup returns the next group in arrival order, as TrackConsumer.RecvGroup does, or
// (nil, nil) when the track ends.
func (m *MetaConsumer) RecvGroup(ctx context.Context) (*MetaGroup, error) {
	res, err := bridge.CallHandle(ctx, nil, func(ctx context.Context) (*ffi.MoqMetaGroup, error) {
		res, err := m.inner.RecvGroup(ctx)
		if err != nil || res == nil {
			return nil, err
		}
		return *res, nil
	})
	if err != nil || res == nil {
		return nil, err
	}
	return &MetaGroup{inner: res}, nil
}

// Info returns the publisher-side track properties learned during subscription.
func (m *MetaConsumer) Info() TrackInfo {
	return trackInfoFromFFI(m.inner.Info())
}

// Update changes this subscriber's delivery preferences, as TrackConsumer.Update does.
func (m *MetaConsumer) Update(subscription Subscription) error {
	sub, err := subscription.ffi()
	if err != nil {
		return err
	}
	return m.inner.Update(sub)
}

// GroupsAsArrived ranges over groups in arrival order, as RecvGroup returns them.
func (m *MetaConsumer) GroupsAsArrived(ctx context.Context) iter.Seq2[*MetaGroup, error] {
	return bridge.Seq(ctx, m.inner.Cancel, m.RecvGroup)
}

// Cancel stops the stream.
func (m *MetaConsumer) Cancel() {
	m.inner.Cancel()
}

// MetaGroup is a stream of frame headers within a single group of a metadata subscription.
type MetaGroup struct {
	inner *ffi.MoqMetaGroup
}

// Start is this group's start within the track.
func (g *MetaGroup) Start() uint64 {
	return g.inner.Start()
}

// Index is the index of the next frame this reader returns.
func (g *MetaGroup) Index() uint64 {
	return g.inner.Index()
}

// NextHeader returns the next frame's header, or (nil, nil) when the group ends.
func (g *MetaGroup) NextHeader(ctx context.Context) (*FrameHeader, error) {
	return bridge.Call(ctx, nil, g.inner.NextHeader)
}

// All ranges over frame headers until the group ends or the loop breaks.
func (g *MetaGroup) All(ctx context.Context) iter.Seq2[*FrameHeader, error] {
	return bridge.Seq(ctx, g.inner.Cancel, g.NextHeader)
}

// Cancel stops the stream.
func (g *MetaGroup) Cancel() {
	g.inner.Cancel()
}
