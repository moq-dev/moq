package moq_test

import (
	"context"
	"errors"
	"testing"
	"time"

	"moq.dev/moq"
)

// A Closed that times out ends only its wait: on both ends the session still delivers a frame.
func TestClosedTimeoutKeepsTheSession(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	origin := newOrigin(t)
	server := must(moq.Listen(ctx, moq.ServerConfig{Bind: "127.0.0.1:0", TLS: moq.ServerTLS{Generate: []string{"localhost"}}, Publish: origin}))(t)
	defer server.Close()
	_, broadcast := newRoute(t, origin, "live", moq.RouteOptions{})
	track := must(broadcast.PublishTrack("data", timedInfo()))(t)

	type accepted struct {
		session *moq.Session
		err     error
	}
	accepts := make(chan accepted, 1)
	go func() {
		req, err := server.Accept(ctx)
		if err == nil && req == nil {
			err = errors.New("server stopped")
		}
		if err != nil {
			accepts <- accepted{err: err}
			return
		}
		session, err := req.Accept(ctx, nil, nil)
		accepts <- accepted{session, err}
	}()

	client := must(moq.Dial(ctx, "https://"+server.LocalAddr(), moq.ClientConfig{TLS: moq.ClientTLS{Insecure: true}, Once: true}))(t)
	defer client.Close()
	peer := <-accepts
	if peer.err != nil {
		t.Fatal(peer.err)
	}
	defer peer.session.Cancel(0)

	for name, session := range map[string]*moq.Session{"client": client.Session(), "server": peer.session} {
		wait, stop := context.WithTimeout(ctx, 50*time.Millisecond)
		err := session.Closed(wait)
		stop()
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("%s Closed = %v, want DeadlineExceeded", name, err)
		}
	}

	consumer := must(must(client.Request(ctx, "live", nil))(t).SubscribeTrackOrdered(ctx, "data", nil))(t)
	defer consumer.Cancel()
	if err := track.WriteFrame(moq.Frame{Payload: []byte("alive"), Timestamp: ts(1_000)}); err != nil {
		t.Fatal(err)
	}
	frame := must(consumer.ReadFrame(ctx))(t)
	if frame == nil || string(frame.Payload) != "alive" {
		t.Fatalf("frame = %+v, want payload=alive", frame)
	}
}

// Ending Serve's ctx disconnects its clients and returns once they are gone.
func TestServeCancelClosesSessions(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), testTimeout)
	defer cancel()

	server := must(moq.Listen(ctx, moq.ServerConfig{Bind: "127.0.0.1:0", TLS: moq.ServerTLS{Generate: []string{"localhost"}}}))(t)
	defer server.Close()
	serveCtx, stop := context.WithCancel(ctx)
	defer stop()
	served := make(chan error, 1)
	go func() { served <- server.Serve(serveCtx) }()

	client := must(moq.Dial(ctx, "https://"+server.LocalAddr(), moq.ClientConfig{TLS: moq.ClientTLS{Insecure: true}, Once: true}))(t)
	defer client.Close()

	stop()
	if err := client.Session().Closed(ctx); err == nil || ctx.Err() != nil {
		t.Fatalf("client Closed = %v, want the server's close", err)
	}
	select {
	case err := <-served:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("Serve = %v, want Canceled", err)
		}
	case <-ctx.Done():
		t.Fatal("Serve did not return")
	}
}
