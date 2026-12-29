package moq_test

import (
	"context"
	"errors"
	"testing"

	"moq.dev/moq"
)

// Updating a reservation to zero leaves the remote subscription intact.
func TestReservationUpdateReleasesSubscribedTrack(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()
	relay := startRelay(t, ctx, "127.0.0.1:0")
	defer relay.server.Close()
	dial := func() *moq.Client {
		t.Helper()
		client, err := moq.Dial(ctx, "https://"+relay.addr, moq.ClientConfig{
			TLS:  moq.ClientTLS{Insecure: true},
			Once: true,
		})
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = client.Close() })
		return client
	}
	publisher := dial()
	subscriber := dial()
	route, err := publisher.Route("live", moq.RouteOptions{Hidden: true})
	if err != nil {
		t.Fatal(err)
	}
	defer route.Cancel()
	broadcast := route.Broadcast()
	defer broadcast.Close()

	track, err := broadcast.PublishTrack("encoder", timedInfo())
	if err != nil {
		t.Fatal(err)
	}
	defer track.Close()
	announced, err := subscriber.Announced(moq.AnnounceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer announced.Cancel()
	if err := route.Announce(); err != nil {
		t.Fatal(err)
	}
	awaitAnnouncement(t, ctx, announced, "live")
	remote, err := subscriber.Request(ctx, "live", nil)
	if err != nil {
		t.Fatal(err)
	}

	consumer, err := remote.SubscribeTrackOrdered(ctx, "encoder", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer consumer.Cancel()
	demand, err := track.Demand()
	if err != nil {
		t.Fatal(err)
	}
	defer demand.Cancel()

	frameThroughRelay := func(timestamp moq.Timestamp, payload string) {
		t.Helper()
		if err := track.WriteFrame(moq.Frame{Payload: []byte(payload), Timestamp: timestamp}); err != nil {
			t.Fatal(err)
		}
		frame, err := consumer.ReadFrame(ctx)
		if err != nil || frame == nil || string(frame.Payload) != payload {
			t.Fatalf("frame %q: frame=%+v err=%v", payload, frame, err)
		}
	}

	frameThroughRelay(ts(0), "before release")
	retired := publisher.Session().Allocator().Reserve(demand, 1_000_000)
	defer retired.Cancel()
	retired.Update(0)
	frameThroughRelay(ts(1), "after release")
	if !demand.Wanted() {
		t.Fatal("release ended the track subscription")
	}

	retired.Cancel()
	if got := retired.Rate(); got != nil {
		t.Fatalf("rate after cancel = %d, want nil", *got)
	}
}

// Viewers are wired through the session: watch, update, override the target,
// and release a viewer without disturbing the registry. The moq-ffi tests
// cover how the estimate divides.
func TestViewersWatchUpdateAndClose(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()
	relay := startRelay(t, ctx, "127.0.0.1:0")
	defer relay.server.Close()
	client, err := moq.Dial(ctx, "https://"+relay.addr, moq.ClientConfig{
		TLS:  moq.ClientTLS{Insecure: true},
		Once: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()

	viewers := client.Session().Viewers()
	first, err := viewers.Watch(4_000_000)
	if err != nil {
		t.Fatal(err)
	}
	second, err := viewers.Watch(1_000_000)
	if err != nil {
		t.Fatal(err)
	}
	// Whether QUIC has a receive estimate yet varies, but a slice never exceeds its ceiling.
	if rate := second.Rate(); rate != nil && *rate > 1_000_000 {
		t.Fatalf("rate = %d, above its 1000000 ceiling", *rate)
	}
	if err := second.Update(500_000); err != nil {
		t.Fatal(err)
	}
	if rate := second.Rate(); rate != nil && *rate > 500_000 {
		t.Fatalf("rate = %d, above its 500000 ceiling", *rate)
	}
	zero := uint64(0)
	if err := viewers.SetTarget(&zero); err != nil {
		t.Fatal(err)
	}
	if err := viewers.SetTarget(nil); err != nil {
		t.Fatal(err)
	}
	// Past what a PROBE target carries: refused.
	if _, err := viewers.Watch(1 << 53); !errors.Is(err, moq.ErrOutOfRange) {
		t.Fatalf("Watch(2^53) = %v, want ErrOutOfRange", err)
	}

	// Closing one viewer leaves the others and the registry usable.
	second.Close()
	if err := first.Update(2_000_000); err != nil {
		t.Fatal(err)
	}
	if rate := first.Rate(); rate != nil && *rate > 2_000_000 {
		t.Fatalf("rate = %d, above its 2000000 ceiling", *rate)
	}
	// Cancel ends the claim while the handle lives on, until Close.
	first.Cancel()
	if err := first.Update(1); !errors.Is(err, moq.ErrCancelled) {
		t.Fatalf("Update after Cancel = %v, want ErrCancelled", err)
	}
	first.Close()
	last, err := client.Session().Viewers().Watch(1)
	if err != nil {
		t.Fatal(err)
	}
	last.Close()
}
