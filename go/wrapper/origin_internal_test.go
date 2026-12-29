package moq

import (
	"context"
	"errors"
	"runtime"
	"testing"
	"time"
)

// An OriginProducer has no Close: the collector ends its origin by finalizing
// the last owner, even while a consumer made from it is in use. Destroying the
// handle is what that finalizer does, so this pins the behavior the doc comment
// warns about without waiting on the collector.
func TestOriginEndsWithItsProducer(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	origin := NewOriginProducer()
	consumer := origin.Consume()
	announced, err := consumer.Announced(AnnounceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer announced.Cancel()

	origin.inner.Destroy()

	// The teardown runs on the origin's driver; the cursor ending is its signal.
	update, err := announced.Next(ctx)
	if update != nil || err != nil {
		t.Fatalf("Next = (%v, %v), want the end of the stream", update, err)
	}
	if _, err := consumer.Request(ctx, "live", nil); !errors.Is(err, ErrClosed) {
		t.Fatalf("Request err = %v, want ErrClosed", err)
	}
}

// A prefix Route owns its origin: once the collector finalizes the last
// OriginProducer, the route still serves and a consumer made earlier still
// resolves through it.
func TestRouteKeepsTheOrigin(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	origin := NewOriginProducer()
	dynamic, err := origin.Claim("", RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer dynamic.Cancel()
	consumer := origin.Consume()

	origin.inner.Destroy()

	type result struct {
		broadcast *BroadcastConsumer
		err       error
	}
	requested := make(chan result, 1)
	go func() {
		broadcast, err := consumer.Request(ctx, "live", nil)
		requested <- result{broadcast: broadcast, err: err}
	}()

	request, err := dynamic.Requested(ctx)
	if err != nil || request == nil {
		t.Fatalf("Requested = (%v, %v), want a request", request, err)
	}
	served, err := request.Route(RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = served.broadcast.Close() }()

	var res result
	select {
	case res = <-requested:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if res.err != nil {
		t.Fatalf("Request err = %v, want the served broadcast", res.err)
	}
}

// Releasing a route, which is what its finalizer does, retracts nothing while
// its broadcast is held. Closing the broadcast does.
func TestReleasingARouteKeepsItsBroadcastAnnounced(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	origin := NewOriginProducer()
	consumer := origin.Consume()
	route, err := origin.Route("live", RouteOptions{})
	if err != nil {
		t.Fatal(err)
	}
	broadcast := route.Broadcast()
	if route.Broadcast() != broadcast {
		t.Fatal("Broadcast must return the same producer on every call")
	}
	route.inner.Destroy()

	if _, err := consumer.Request(ctx, "live", nil); err != nil {
		t.Fatalf("Request = %v, want the broadcast still announced", err)
	}
	if _, err := broadcast.PublishTrack("data", nil); err != nil {
		t.Fatalf("PublishTrack = %v, want the broadcast still open", err)
	}
	if err := broadcast.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := consumer.Request(ctx, "live", nil); err == nil {
		t.Fatal("a closed broadcast must be unroutable")
	}
}

// The collector finalizing a route and its broadcast takes nothing offline
// under a track still writing (#12937).
func TestATrackSurvivesItsCollectedRoute(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	origin := NewOriginProducer()
	defer runtime.KeepAlive(origin)
	consumer := origin.Consume()

	// A helper that returns only the track, as a publisher does.
	collected := make(chan struct{})
	start := func() *TrackProducer {
		route, err := origin.Route("live", RouteOptions{})
		if err != nil {
			t.Fatal(err)
		}
		track, err := route.Broadcast().PublishTrack("data", nil)
		if err != nil {
			t.Fatal(err)
		}
		runtime.SetFinalizer(route, func(*Route) { close(collected) })
		return track
	}
	track := start()
	collectUntil(ctx, t, collected)
	// The wrapper's finalizer kept the native handles it names for a later cycle. Finalizers run
	// one at a time, so theirs ran once an object left to each of the next two cycles got its own.
	for range 2 {
		type sentinel struct{ done chan struct{} }
		done := make(chan struct{})
		runtime.SetFinalizer(&sentinel{done}, func(s *sentinel) { close(s.done) })
		collectUntil(ctx, t, done)
	}

	live, err := consumer.Request(ctx, "live", nil)
	if err != nil {
		t.Fatalf("Request = %v, want the track's broadcast", err)
	}
	reader, err := live.SubscribeTrackOrdered(ctx, "data", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Cancel()
	group, err := track.AppendGroup(Frame{Payload: []byte("hello"), Timestamp: Unscaled(0)})
	if err != nil {
		t.Fatal(err)
	}
	if err := group.FinishAt(1); err != nil {
		t.Fatal(err)
	}
	frame, err := reader.ReadFrame(ctx)
	if err != nil || frame == nil || string(frame.Payload) != "hello" {
		t.Fatalf("ReadFrame = (%v, %v), want hello", frame, err)
	}

	// It was the last handle publishing, so releasing it retracts the route.
	track.Close()
	if _, err := consumer.Request(ctx, "live", nil); err == nil {
		t.Fatal("the route outlived its last publishing handle")
	}
}

// collectUntil runs the collector until a finalizer closes done.
func collectUntil(ctx context.Context, t *testing.T, done <-chan struct{}) {
	t.Helper()
	for {
		runtime.GC()
		select {
		case <-done:
			return
		case <-ctx.Done():
			t.Fatal("the collector never ran the finalizer")
		case <-time.After(time.Millisecond):
		}
	}
}
