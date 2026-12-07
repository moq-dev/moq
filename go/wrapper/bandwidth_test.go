package moq_test

import (
	"context"
	"errors"
	"math"
	"runtime"
	"testing"

	"moq.dev/moq"
)

// Retaining the old handle models a replacement before collection.
// Update(0) must hand back its share even while both handles and subscribers live.
func TestReservationUpdateReleasesSubscribedTrack(t *testing.T) {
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
	// Grant assertions use a live QUIC estimate, but need no traffic or probing.
	bandwidth := client.Session().Allocator()
	broadcast, err := moq.NewBroadcastProducer()
	if err != nil {
		t.Fatal(err)
	}
	defer broadcast.Close()

	reserve := func(name string, priority int8, ceiling uint64) (*moq.TrackDemand, *moq.Reservation) {
		t.Helper()
		track, err := broadcast.PublishTrack(name, &moq.TrackInfo{Priority: priority})
		if err != nil {
			t.Fatal(err)
		}
		consumer, err := track.Consume(nil)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(consumer.Cancel)
		// TrackDemand is weak, so keep the producer for the whole test.
		t.Cleanup(func() { runtime.KeepAlive(track) })
		demand, err := track.Demand()
		if err != nil {
			t.Fatal(err)
		}
		return demand, bandwidth.Reserve(demand, ceiling)
	}
	rate := func(reservation *moq.Reservation, want uint64) {
		t.Helper()
		got := reservation.Rate()
		if got == nil {
			t.Fatalf("rate unavailable, want %d", want)
		}
		if *got != want {
			t.Fatalf("rate = %d, want %d", *got, want)
		}
	}

	demand, retired := reserve("encoder", 1, math.MaxUint64)
	_, sibling := reserve("sibling", 0, 1)
	replacement := bandwidth.Reserve(demand, 1)
	// Even a retained predecessor must relinquish the allocation explicitly.
	// Priority makes this independent of the live estimate's exact value.
	rate(sibling, 0)
	retired.Update(0)
	rate(retired, 0)
	rate(replacement, 1)
	rate(sibling, 1)

	// Zero is reversible and repeated release is harmless.
	retired.Update(math.MaxUint64)
	rate(sibling, 0)
	retired.Update(0)
	retired.Update(0)
	rate(sibling, 1)
	if !demand.Wanted() {
		t.Fatal("release ended the track subscription")
	}

	// Cancel returns the slice to its siblings without waiting for the handle.
	replacement.Cancel()
	if got := replacement.Rate(); got != nil {
		t.Fatalf("rate after cancel = %d, want nil", *got)
	}
	runtime.KeepAlive(retired)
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
